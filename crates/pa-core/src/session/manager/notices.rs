//! The durable terminal-notice concern (moved with its concern): the
//! strict keyed append of a child-run terminal notice row, the
//! consumption marker, and the file-backed unconsumed scan. The parent
//! session's JSONL is the only durable store for RLM child terminal
//! notices (the in-process child host's delivery contract); this module
//! supplies the strict arm the host's inbox needs - one durable row per
//! notice key, fsync on every path, and a consumption marker that only
//! lands after the assistant response it certifies is itself durable.
//!
//! Wire vocabulary (the engine mints the key before appending; the row
//! factories live in `session_engine::rlm_notices`):
//! - `notice.details["noticeKey"]`: the stable notice identity,
//!   `"<parent session id>:<child id>"` - idempotence, the scan, and the
//!   marker all key on it.
//! - `custom` row of type `notice_consumed`: the internal marker, no
//!   model-visible text, carrying the consumed keys in
//!   `data.noticeKeys`.
//!
//! Scans read the session FILE, never the in-memory index, and only
//! fully valid rows participate: a retained-only row (a write that
//! failed while the live index kept the entry) is not file-backed and
//! must not be replayed or counted consumed; an unterminated trailing
//! line is torn damage and is ignored until open-time repair drops it.

use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::Arc;

use pa_types::session::{CustomEntry, CustomMessage, CustomMessageEntry, FileEntry};

use super::{SessionManager, serialize_entry};
use crate::platform::sync_dir;

// The file-scan concern (the notice state parsed from the session
// file) lives in the child module at the same tree position
// (session::manager::notices::scan).
mod scan;
use scan::{
    FileNoticeScan,
    keyed_message_id,
    last_assistant_entry_id,
    notice_key_of,
    scan_notice_content,
};

// The durable-tail concern (file/truncation sync, pre-append tail
// hygiene, and the post-failure reconcile) lives in the child module
// at the same tree position (session::manager::notices::tail).
mod tail;
use tail::{ReconciledTail, ensure_clean_tail, poisoned_error, reconcile_tail, sync_file};

/// The `details` field carrying a terminal notice's stable key.
pub const NOTICE_KEY_FIELD: &str = "noticeKey";
/// The consumption-marker row's `customType`.
pub const NOTICE_CONSUMED_CUSTOM_TYPE: &str = "notice_consumed";
/// The consumption-marker row's `data` field holding the consumed keys.
pub const NOTICE_CONSUMED_KEYS_FIELD: &str = "noticeKeys";
/// The custom types that carry a terminal notice (TS
/// `createRlmChildTerminalNoticeMessage` / `createRlmChildFailureMessage`;
/// the canonical factories and constants live in
/// `session_engine::rlm_notices` - the durable store recognizes the same
/// wire vocabulary, so the two spellings must move together).
pub const TERMINAL_NOTICE_CUSTOM_TYPES: [&str; 2] =
    ["rlm_child_terminal_notice", "rlm_child_failure"];
/// The custom type of an agent-message reply row (the wire is TS
/// `agent_message`; the canonical factories live in
/// `session_engine::agent_messaging` - coordinated like
/// `TERMINAL_NOTICE_CUSTOM_TYPES`).
pub const AGENT_MESSAGE_CUSTOM_TYPE: &str = "agent_message";
/// The `details` field carrying an agent-message reply's stable id.
pub const AGENT_MESSAGE_KEY_FIELD: &str = "id";

/// One repair plus one retry of the same line - a second failure
/// surfaces instead of looping.
const APPEND_ATTEMPTS: u32 = 2;

impl SessionManager {
    /// The strict persisted-session precondition shared by every notice
    /// write: terminal notices are a durable-store obligation, so a
    /// non-persisted manager refuses instead of silently keeping a
    /// volatile row.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::Unsupported`] when the manager does not
    /// persist a session file.
    fn require_session_file(&self) -> io::Result<PathBuf> {
        if !self.persist {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "terminal notices require a persisted session",
            ));
        }
        self.session_file.clone().ok_or_else(|| {
            io::Error::new(
                ErrorKind::Unsupported,
                "terminal notices require a session file",
            )
        })
    }

    /// Parse the notice state from the durable file; a session file not
    /// created yet is an empty scan, not an error (a fresh session
    /// appends its first notice through the rewrite arm).
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the session file cannot be
    /// read.
    fn scan_notice_file(&self) -> io::Result<FileNoticeScan> {
        let Some(path) = &self.session_file else {
            return Ok(FileNoticeScan::default());
        };
        match std::fs::read_to_string(path) {
            Ok(content) => Ok(scan_notice_content(&content)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(FileNoticeScan::default()),
            Err(error) => Err(error),
        }
    }

    /// Fold a durably appended entry into the live index (the window
    /// mirror and the id/leaf maps - the same bookkeeping
    /// `append_entry` performs on success).
    fn index_appended_entry(&mut self, index: usize) {
        let entry = self.file_entries[index].clone();
        if let Some(window) = &mut self.window {
            window.append_entry(entry.clone());
        }
        if let Some(id) = entry.id().map(str::to_string) {
            self.by_id.insert(id.clone(), index);
            self.leaf_id = Some(id);
        }
    }

    /// The strict durable append both notice rows and consumption
    /// markers go through. Exactly one row per append: a deferred,
    /// missing, or poisoned writer forces the full rewrite (header +
    /// every buffered row + this row; atomic temp + `sync_all` +
    /// rename + directory fsync, which also heals a poisoned tail);
    /// a clean flushed file appends one complete synced line, with
    /// torn-tail reconciliation (truncate + retry the same line, or
    /// re-sync a fully landed line, or surface and poison the writer).
    /// The entry is indexed only once its bytes are durable.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when any stage of the durable
    /// append fails; the entry is not kept in the in-memory index. The
    /// one exception: a failed directory fsync after a landed rewrite
    /// keeps the row, which IS on disk, and lets the idempotent
    /// retry re-sync it.
    fn strict_append_entry(&mut self, entry: FileEntry) -> io::Result<String> {
        let path = self.require_session_file()?;
        let id = entry.id().unwrap_or_default().to_string();
        if self.window.is_some() && !self.flushed {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "windowed store holds deferred rows: hydrate before a strict notice append",
            ));
        }
        if self.window.is_none() && (!self.flushed || !path.exists() || self.write_poison.is_some())
        {
            // Wholesale rewrite arm. The atomic replace never leaves a
            // torn tail, so it is also the poison's heal path.
            self.file_entries.push(entry);
            let index = self.file_entries.len() - 1;
            if let Err(error) = self.try_rewrite_file() {
                // Nothing landed: the previous file is intact.
                self.file_entries.pop();
                return Err(error);
            }
            // The content is durable (temp + sync_all + rename): index
            // the landed row BEFORE confirming the rename's directory
            // entry, so a directory-fsync failure keeps the live
            // branch pointing at the row that is on disk. The pending
            // error surfaces, and the idempotent retry re-syncs the
            // existing row instead of rewriting it.
            self.index_appended_entry(index);
            path.parent().map_or(Ok(()), sync_dir)?;
            self.flushed = true;
            return Ok(id);
        }
        if let Some(error) = &self.write_poison {
            // A windowed store cannot heal through a rewrite.
            return Err(poisoned_error(error));
        }
        let mut line = serialize_entry(&entry).into_bytes();
        line.push(b'\n');
        let prior_len = ensure_clean_tail(&path)?;
        self.file_entries.push(entry);
        let mut attempts = 0;
        let append = loop {
            attempts += 1;
            let attempt = super::window::append_cached(&path, &line, self.append_ownership);
            match attempt {
                Ok(()) => break Ok(()),
                Err(error) => match reconcile_tail(&path, prior_len, &line) {
                    Ok(ReconciledTail::Complete) => {
                        tracing::debug!(
                            %error,
                            "append error after the line landed; re-synced it"
                        );
                        break Ok(());
                    }
                    Ok(ReconciledTail::Truncated) if attempts < APPEND_ATTEMPTS => {}
                    Ok(ReconciledTail::Truncated) => break Err(error),
                    Err(repair_error) => {
                        self.write_poison = Some(Arc::new(repair_error));
                        break Err(error);
                    }
                },
            }
        };
        if let Err(error) = append {
            self.file_entries.pop();
            return Err(error);
        }
        self.notify_persist_listeners();
        let index = self.file_entries.len() - 1;
        self.index_appended_entry(index);
        // The containing directory's entry must be durable before
        // success: an existing file does not prove it - the ordinary
        // first assistant/session_info rewrite creates the file without
        // a directory fsync. A pending directory sync keeps the landed
        // row indexed - it is on disk - and the idempotent retry
        // re-syncs the existing row instead of appending a second one.
        path.parent().map_or(Ok(()), sync_dir)?;
        Ok(id)
    }

    /// Append one terminal-notice custom row, idempotent by its stable
    /// notice key: the parent session's JSONL holds exactly one durable
    /// row per key even across retries and reopens. The row is forced
    /// to disk on every path (a fresh session's header and buffered
    /// first-turn rows ride the same rewrite), the write is fsynced,
    /// and the JSONL entry id - the stable row id - is returned. The
    /// engine mints `details.noticeKey`
    /// (`"<parent session id>:<child id>"`) before calling.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] when the notice is not a
    /// terminal-notice custom type or carries no non-empty
    /// `noticeKey`; [`ErrorKind::Unsupported`] on a non-persisted
    /// manager; and the underlying I/O error when the durable append
    /// fails (a poisoned writer fails fast until a rewrite heals it).
    pub fn append_terminal_notice(&mut self, notice: &CustomMessage) -> io::Result<String> {
        if !TERMINAL_NOTICE_CUSTOM_TYPES.contains(&notice.custom_type.as_str()) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "terminal notice requires a terminal custom type",
            ));
        }
        let key = notice_key_of(notice.details.as_ref())
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    "terminal notice requires a non-empty details.noticeKey",
                )
            })?
            .to_string();
        let scan = self.scan_notice_file()?;
        if let Some(row) = scan.notice_rows.iter().find(|row| row.key == key) {
            // Already durable on disk: confirm the landed bytes and hand
            // back the existing row id - never a second row.
            let path = self.require_session_file()?;
            sync_file(&path)?;
            path.parent().map_or(Ok(()), sync_dir)?;
            return Ok(row.entry_id.clone());
        }
        let base = self.next_base();
        let entry = FileEntry::CustomMessage {
            payload: CustomMessageEntry {
                custom_type: notice.custom_type.clone(),
                content: notice.content.clone(),
                details: notice.details.clone(),
                display: notice.display,
                rest: notice.rest.clone(),
            },
            base,
        };
        self.strict_append_entry(entry)
    }

    /// Append one durable agent-message reply row, idempotent by its
    /// stable `details.id`: the parent session's JSONL holds exactly
    /// one durable row per reply id even across retries and reopens, so
    /// a `DoneReplied` publication can require this primitive's
    /// success without duplicating the row the live turn's `MessageEnd`
    /// would persist (the subscriber recognizes the pre-synced
    /// `details.id` and skips the duplicate; ordinary custom behavior
    /// is preserved). The row rides the same strict arm as terminal
    /// notices - fresh rewrite carrying header + buffered rows,
    /// complete line + file fsync, containing-directory fsync,
    /// torn-tail reconcile - and the JSONL entry id, the stable row id,
    /// is returned.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] when the row is not the
    /// `agent_message` custom type or carries no non-empty
    /// `details.id`; [`ErrorKind::Unsupported`] on a non-persisted
    /// manager; and the underlying I/O error when the durable append
    /// fails (a poisoned writer fails fast until a rewrite heals it).
    pub fn append_agent_message(&mut self, message: &CustomMessage) -> io::Result<String> {
        if message.custom_type != AGENT_MESSAGE_CUSTOM_TYPE {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "agent message requires the agent_message custom type",
            ));
        }
        let key = keyed_message_id(message.details.as_ref(), AGENT_MESSAGE_KEY_FIELD)
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    "agent message requires a non-empty details.id",
                )
            })?
            .to_string();
        let scan = self.scan_notice_file()?;
        if let Some(entry_id) = scan.agent_message_ids.get(&key) {
            // Already durable on disk: confirm the landed bytes and hand
            // back the existing row id - never a second row.
            let path = self.require_session_file()?;
            sync_file(&path)?;
            path.parent().map_or(Ok(()), sync_dir)?;
            return Ok(entry_id.clone());
        }
        let base = self.next_base();
        let entry = FileEntry::CustomMessage {
            payload: CustomMessageEntry {
                custom_type: message.custom_type.clone(),
                content: message.content.clone(),
                details: message.details.clone(),
                display: message.display,
                rest: message.rest.clone(),
            },
            base,
        };
        self.strict_append_entry(entry)
    }

    /// The file-backed terminal notices no consumption marker covers,
    /// in file order: `(notice_key, notice)`, the notice reconstructed
    /// from the original JSONL row (the same conversion the context
    /// rebuild uses). Only fully valid file-backed rows participate - a
    /// retained-only row, a non-terminal custom type, or a torn
    /// unterminated line is not replayable.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the session file cannot be
    /// read - bind/recovery must NOT proceed as if nothing needed
    /// replay; only a session with no file yet yields an empty scan.
    pub fn unconsumed_terminal_notices(&self) -> io::Result<Vec<(String, CustomMessage)>> {
        let Some(path) = &self.session_file else {
            return Ok(Vec::new());
        };
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let scan = scan_notice_content(&content);
        Ok(scan
            .notice_rows
            .iter()
            .filter(|row| !scan.consumed_keys.contains(&row.key))
            .map(|row| (row.key.clone(), row.message.clone()))
            .collect())
    }

    /// Record that the given notice keys were carried into a parent
    /// model turn that produced a successful assistant response. The
    /// marker is the LAST durable write of that contract, so this
    /// method first strictly syncs the already-appended assistant row
    /// itself - rewriting (and directory-fsyncing) the whole session
    /// when the durable file does not end at that assistant row,
    /// including the buffered first-turn rows - and only then appends
    /// and syncs one marker row. The caller calls this after
    /// `append_message_retained` reported no write error; on any
    /// failure here the keys stay unconsumed and recovery replays the
    /// notices (at-least-once model delivery, exactly one durable
    /// notice).
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] when the session holds no
    /// assistant entry (the marker certifies an assistant response);
    /// [`ErrorKind::Unsupported`] on a non-persisted manager; and the
    /// underlying I/O error when the assistant sync or the marker
    /// append fails.
    pub fn append_notice_consumed(&mut self, notice_keys: &[String]) -> io::Result<()> {
        let path = self.require_session_file()?;
        let last_assistant = last_assistant_entry_id(&self.file_entries).ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                "notice consumption requires an assistant entry",
            )
        })?;
        // Strictly fsync the already-appended assistant row first: when
        // the durable file does not end at that assistant row (it was
        // retained-only, or the file vanished), one wholesale rewrite
        // lands it - and the buffered first-turn rows - atomically.
        let scan = self.scan_notice_file()?;
        let assistant_needs_rewrite = scan
            .last_assistant_id
            .as_deref()
            .is_none_or(|id| id != last_assistant.as_str());
        if assistant_needs_rewrite {
            if self.window.is_some() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "windowed store cannot rewrite a retained assistant row: hydrate first",
                ));
            }
            self.try_rewrite_file()?;
            path.parent().map_or(Ok(()), sync_dir)?;
            self.flushed = true;
        } else {
            sync_file(&path)?;
            if let Some(dir) = path.parent() {
                sync_dir(dir)?;
            }
        }
        // Idempotence: only keys without a durable marker land, each
        // once per call.
        let mut fresh: Vec<String> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for key in notice_keys {
            if key.is_empty() || scan.consumed_keys.contains(key) || !seen.insert(key) {
                continue;
            }
            fresh.push(key.clone());
        }
        if fresh.is_empty() {
            return Ok(());
        }
        let entry = FileEntry::Custom {
            payload: CustomEntry {
                custom_type: NOTICE_CONSUMED_CUSTOM_TYPE.to_string(),
                data: Some(serde_json::json!({ NOTICE_CONSUMED_KEYS_FIELD: fresh })),
                rest: serde_json::Map::default(),
            },
            base: self.next_base(),
        };
        self.strict_append_entry(entry).map(|_| ())
    }
}
