//! The delivery seam's request-id keyed receiver inbox journal: the
//! durable binding of one cross-boundary request id to its delivery
//! (the target selector, the source, the message) and to the receipt the
//! receiver once admitted. Two phases, exactly like the responder's
//! [`crate::cloud_family::FamilyResultLog`]: `admit` durably records the
//! delivery parameters BEFORE any delivery, `record_receipt` durably
//! records the receiver-admitted receipt after the target answered. The
//! lookup reconciles both crash gaps through the same record: a receipt
//! answers the delivery truth without re-delivering, and an
//! admitted-without-receipt record is safe to re-drive because the
//! receiver inbox is itself idempotent by request id
//! (`cloud_inbox_admission` in the worker recovery journal).
//!
//! The retention window matches the family request outbox's record cap,
//! so every replayable request finds its journal state.

use std::collections::VecDeque;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use pa_types::daemon::cloud::CloudAgentMessageReceipt;
use serde_json::{Value, json};

use super::log::Admission;
use super::{DEFAULT_OUTBOX_RECORDS, IncomingCloudMessage};

/// One durably-admitted delivery slot: the request id plus its delivery
/// parameters, and the receiver-admitted receipt once one exists.
struct InboxSlot {
    request_id: String,
    target_selector: String,
    from_remote_session_id: String,
    message: String,
    receipt: Option<CloudAgentMessageReceipt>,
}

/// The delivery seam's two-phase receiver inbox journal.
pub struct CloudInboxLog {
    path: PathBuf,
    slots: VecDeque<InboxSlot>,
    max_remembered: usize,
    // A failed append may have left complete unsynced bytes. No later
    // append or compaction can advance past them until a fresh synced open.
    quarantined: bool,
}

/// How a journal file's unparsable lines classified: a crash-torn
/// trailing append (repairable) or mid-file corruption (fail closed —
/// history is never silently dropped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalTail {
    /// Every line parses (or the file is absent).
    Clean,
    /// The unparsable lines form a contiguous run at the end of the
    /// file — the torn tail of one interrupted append.
    TornTail,
    /// An unparsable line sits before a valid one: real corruption.
    MidFile,
}

/// One cloud family journal file's valid line texts plus its corruption
/// verdict: the unified read every cloud journal loader goes through
/// (the shared-tail contract with the worker journal in
/// [`crate::journal`]). The valid ORIGINAL line strings are retained so
/// the repair rewrite preserves them byte-for-byte.
pub(crate) fn load_journal_lines(path: &Path) -> Result<(Vec<String>, JournalTail)> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), JournalTail::Clean));
        }
        Err(error) => return Err(anyhow::anyhow!("read journal {}: {error}", path.display())),
    };
    parse_journal_lines(&contents, path)
}

/// Parse the journal bytes into their valid lines and the tail verdict
/// (the parse half of [`load_journal_lines`], shared with callers that
/// read through a pinned directory handle).
///
/// # Errors
///
/// Returns an error when a complete delimited record has invalid UTF-8.
pub(crate) fn parse_journal_lines(
    contents: &[u8],
    context: &Path,
) -> Result<(Vec<String>, JournalTail)> {
    let (complete, fragment) = crate::journal::split_ndjson_boundaries(contents);
    let mut valid = Vec::new();
    let mut tail = JournalTail::Clean;
    let mut malformed_seen = false;
    for line in complete {
        if line.is_empty() {
            continue;
        }
        // A complete delimited record with non-UTF-8 bytes is corruption,
        // not the interrupted UTF-8 character in an undelimited tail.
        let text = std::str::from_utf8(line).map_err(|error| {
            anyhow!(
                "journal {} has invalid delimited UTF-8: {error}",
                context.display()
            )
        })?;
        if serde_json::from_str::<Value>(text).is_ok() {
            if malformed_seen {
                tail = JournalTail::MidFile;
                malformed_seen = false;
            } else {
                valid.push(text.to_string());
            }
        } else if malformed_seen {
            tail = JournalTail::MidFile;
            malformed_seen = false;
        } else {
            malformed_seen = true;
        }
    }
    if let Some(fragment) = fragment {
        let text = std::str::from_utf8(fragment).ok();
        if let Some(text) = text.filter(|line| serde_json::from_str::<Value>(line).is_ok()) {
            if malformed_seen {
                tail = JournalTail::MidFile;
            } else {
                // JSON closed but newline was lost: keep and re-delimit
                // before the next append can glue a second record onto it.
                valid.push(text.to_string());
                tail = JournalTail::TornTail;
            }
        } else if malformed_seen {
            tail = JournalTail::MidFile;
        } else {
            malformed_seen = true;
        }
    }
    if tail == JournalTail::Clean && malformed_seen {
        tail = JournalTail::TornTail;
    }
    Ok((valid, tail))
}

/// Repair a crash-torn trailing append: rewrite the journal with exactly
/// its valid lines (the original bytes, in order), durably, BEFORE any
/// subsequent append can glue a record onto the unparsable fragment.
///
/// # Errors
///
/// Returns an error when the rewrite cannot be written or renamed.
pub(crate) fn repair_torn_tail(path: &Path, valid_lines: &[String]) -> Result<()> {
    let mut records = Vec::with_capacity(valid_lines.len());
    for line in valid_lines {
        records.push(
            serde_json::from_str::<Value>(line)
                .map_err(|error| anyhow::anyhow!("repair parse: {error}"))?,
        );
    }
    crate::journal::rewrite_records(path, &records, crate::journal::Finalize::Synced)
}

impl CloudInboxLog {
    /// Open (or create) the inbox journal at `path`, replaying the
    /// admitted requests and their recorded receipts. A crash-torn
    /// trailing append is REPAIRED (truncated to its valid records)
    /// before any append can glue onto it; mid-file corruption fails
    /// closed.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent directory cannot be created,
    /// the file is corrupted mid-file, or the repair rewrite fails.
    pub fn open(path: &Path) -> Result<Self> {
        crate::journal::ensure_private_journal_parent(path)?;
        crate::journal::validate_private_journal_parent(path)?;
        crate::journal::validate_journal_file(path)?;
        match fs::File::open(path) {
            Ok(file) => {
                file.sync_all().with_context(|| {
                    format!("sync cloud inbox {} before replay", path.display())
                })?;
                crate::journal::validate_journal_file(path)?;
                #[cfg(unix)]
                {
                    fs::File::open(path.parent().context("cloud inbox has no parent")?)?
                        .sync_all()?;
                    let opened = file.metadata()?;
                    let current = fs::symlink_metadata(path)?;
                    anyhow::ensure!(
                        (opened.dev(), opened.ino()) == (current.dev(), current.ino()),
                        "cloud inbox {} was replaced during replay sync",
                        path.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("open cloud inbox {}", path.display()));
            }
        }
        // Private from its first write (the creation mode); a file left at
        // the umask-default mode moves to a fresh private inode HERE.
        #[cfg(unix)]
        crate::journal::ensure_private_journal_file(path)?;
        let (valid_lines, tail) = load_journal_lines(path)?;
        match tail {
            JournalTail::Clean => {}
            JournalTail::TornTail => repair_torn_tail(path, &valid_lines)?,
            JournalTail::MidFile => {
                return Err(anyhow::anyhow!(
                    "cloud inbox journal {} is corrupted mid-file; refusing to rewrite history",
                    path.display()
                ));
            }
        }
        let mut log = Self {
            path: path.to_path_buf(),
            slots: VecDeque::new(),
            max_remembered: DEFAULT_OUTBOX_RECORDS,
            quarantined: false,
        };
        log.load_lines(&valid_lines);
        Ok(log)
    }

    /// The receiver-admitted receipt for `request_id`, when one is
    /// recorded.
    #[must_use]
    pub fn receipt(&self, request_id: &str) -> Option<CloudAgentMessageReceipt> {
        self.slot(request_id).and_then(|slot| slot.receipt.clone())
    }

    /// The durably-admitted delivery parameters for `request_id` — the
    /// re-drive input when a crash interrupted the first handling.
    #[must_use]
    pub fn admission(&self, request_id: &str) -> Option<IncomingCloudMessage> {
        self.slot(request_id).map(|slot| IncomingCloudMessage {
            request_id: slot.request_id.clone(),
            from_remote_session_id: slot.from_remote_session_id.clone(),
            target_selector: slot.target_selector.clone(),
            message: slot.message.clone(),
        })
    }

    /// Durably admit one cross-boundary delivery BEFORE it is attempted:
    /// the append is fsync'd before `First` is returned.
    ///
    /// # Errors
    ///
    /// Returns an error when the durable admission append fails.
    pub fn admit(&mut self, message: &IncomingCloudMessage) -> Result<Admission> {
        anyhow::ensure!(
            !self.quarantined,
            "cloud inbox quarantined after failed append"
        );
        if self.slot(&message.request_id).is_some() {
            return Ok(Admission::Already);
        }
        if let Err(error) = crate::journal::append_record(
            &self.path,
            &json!({
                "version": 1,
                "type": "admitted",
                "requestId": message.request_id,
                "targetSelector": message.target_selector,
                "fromRemoteSessionId": message.from_remote_session_id,
                "message": message.message,
            }),
        ) {
            self.quarantined = true;
            return Err(error);
        }
        #[cfg(unix)]
        if let Err(error) =
            fs::File::open(self.path.parent().context("cloud inbox has no parent")?)?.sync_all()
        {
            self.quarantined = true;
            return Err(error).context("sync cloud inbox directory after admission");
        }
        self.push_slot(InboxSlot {
            request_id: message.request_id.clone(),
            target_selector: message.target_selector.clone(),
            from_remote_session_id: message.from_remote_session_id.clone(),
            message: message.message.clone(),
            receipt: None,
        });
        Ok(Admission::First)
    }

    /// Durably record the receiver-admitted receipt for an admitted
    /// request. First writer wins: an id that already has a receipt is a
    /// no-op.
    ///
    /// # Errors
    ///
    /// Returns an error when the request was never admitted or the
    /// durable receipt append fails.
    pub fn record_receipt(
        &mut self,
        request_id: &str,
        receipt: CloudAgentMessageReceipt,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.quarantined,
            "cloud inbox quarantined after failed append"
        );
        let Some(index) = self
            .slots
            .iter()
            .rposition(|slot| slot.request_id == request_id)
        else {
            return Err(anyhow!(
                "cannot record a receipt before admitting {request_id}"
            ));
        };
        if self.slots[index].receipt.is_some() {
            return Ok(());
        }
        if let Err(error) = crate::journal::append_record(
            &self.path,
            &json!({
                "version": 1,
                "type": "receipt",
                "requestId": request_id,
                "receipt": receipt,
            }),
        ) {
            self.quarantined = true;
            return Err(error).context("append the inbox receipt record");
        }
        self.slots[index].receipt = Some(receipt);
        Ok(())
    }

    fn slot(&self, request_id: &str) -> Option<&InboxSlot> {
        self.slots
            .iter()
            .rev()
            .find(|slot| slot.request_id == request_id)
    }

    fn push_slot(&mut self, slot: InboxSlot) {
        self.slots.push_back(slot);
        while self.slots.len() > self.max_remembered {
            self.slots.pop_front();
            self.compact();
        }
    }

    /// Rewrite the journal to the live window, durably (temp file, fsync,
    /// rename). Admits without receipts survive compaction as admits, so
    /// a compact can never strand an uncertain request.
    fn compact(&mut self) {
        let records: Vec<Value> = self
            .slots
            .iter()
            .flat_map(|slot| {
                let admitted = json!({
                    "version": 1,
                    "type": "admitted",
                    "requestId": slot.request_id,
                    "targetSelector": slot.target_selector,
                    "fromRemoteSessionId": slot.from_remote_session_id,
                    "message": slot.message,
                });
                let receipt = slot.receipt.as_ref().map(|receipt| {
                    json!({
                        "version": 1,
                        "type": "receipt",
                        "requestId": slot.request_id,
                        "receipt": receipt,
                    })
                });
                std::iter::once(admitted).chain(receipt)
            })
            .collect();
        let _ =
            crate::journal::rewrite_records(&self.path, &records, crate::journal::Finalize::Synced);
    }

    fn load_lines(&mut self, valid_lines: &[String]) {
        for line in valid_lines {
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                // A crash may leave only the final append truncated.
                continue;
            };
            if record.get("version").and_then(Value::as_u64) != Some(1) {
                continue;
            }
            let Some(request_id) = record.get("requestId").and_then(Value::as_str) else {
                continue;
            };
            match record.get("type").and_then(Value::as_str) {
                Some("admitted") => {
                    if self.slot(request_id).is_none() {
                        self.push_slot(InboxSlot {
                            request_id: request_id.to_string(),
                            target_selector: record
                                .get("targetSelector")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            from_remote_session_id: record
                                .get("fromRemoteSessionId")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            message: record
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            receipt: None,
                        });
                    }
                }
                Some("receipt") => {
                    let Ok(receipt) = serde_json::from_value::<CloudAgentMessageReceipt>(
                        record.get("receipt").cloned().unwrap_or(Value::Null),
                    ) else {
                        continue;
                    };
                    if let Some(slot) = self
                        .slots
                        .iter_mut()
                        .rev()
                        .find(|slot| slot.request_id == request_id)
                    {
                        slot.receipt.get_or_insert(receipt);
                    }
                }
                _ => {}
            }
        }
    }
}
