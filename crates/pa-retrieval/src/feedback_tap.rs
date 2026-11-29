//! Read the tail of `refinement_history.jsonl` and emit retrieval
//! feedback signals.
//!
//! The retrieval tick ([`crate::tick`]) calls [`FeedbackTap::drain`] once
//! per agent stop. It:
//!
//! 1. Opens `~/.prime/agent/harness/refinement_history.jsonl`.
//! 2. Skips over records already processed (tracked by byte offset on a
//!    sidecar `feedback_tap.cursor` file — crash-safe, no parsing).
//! 3. Parses each new record into `crate::signal::RefinementRecord`.
//! 4. Reads the current `harness_state.json` for each memory entry's
//!    `targetsFingerprints` so the RAVO extractor can match them.
//! 5. Runs `crate::signal::extract_signals` and returns the
//!    emitted [`crate::Signal`]s to the caller (the tick loops
//!    them back into the reranker's feedback method).

use std::io;
use std::path::{Path, PathBuf};

use pa_core::refinement::history_log::read_history_tail;
use pa_ledger::HARNESS_STATE_FILE_NAME;
use serde::Deserialize;

use crate::signal::{AppliedEditView, RefinementRecord, Signal, extract_signals};

/// Where the cursor file lives relative to the harness dir.
pub const FEEDBACK_TAP_CURSOR_NAME: &str = "feedback_tap.cursor";

/// Where the local-history cursor lives. Separate from the global one
/// so each file advances independently (local-only sessions might
/// append while a global-heavy session is quiet, and vice versa).
pub const FEEDBACK_TAP_LOCAL_CURSOR_NAME: &str = "feedback_tap_local.cursor";

/// A tap over both the global and the local refinement-history JSONLs.
/// A single call to [`FeedbackTap::drain`] drains BOTH files behind
/// independent byte cursors — the signal-extraction logic is identical,
/// so a local rejection that carries a `failure:<fp>` reaches the
/// retrieval learning loop the same way a global one does.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_field_names,
    reason = "the four files the tap reads and advances, each named for what it is"
)]
pub struct FeedbackTap {
    /// The global jsonl (admits and rejections of global-scope refinements).
    pub history_path: PathBuf,
    /// Sidecar cursor for the global file.
    pub cursor_path: PathBuf,
    /// The local-scope JSONL mirror written by
    /// `pa_core::refinement::append_local_refinement`. Carries every
    /// per-session admit/reject so the tap sees them; the authoritative
    /// audit still lives in the session jsonl as a custom entry, this
    /// is just the machine-readable mirror.
    pub local_history_path: PathBuf,
    /// Sidecar cursor for the local mirror.
    pub local_cursor_path: PathBuf,
    /// The `harness_state.json` beside the history file.
    pub harness_state_path: PathBuf,
}

impl FeedbackTap {
    /// Build a tap over the harness dir at `harness_dir`
    /// (typically `~/.prime/agent/harness/`).
    #[must_use]
    pub fn new(harness_dir: &Path) -> Self {
        Self {
            history_path: harness_dir.join("refinement_history.jsonl"),
            cursor_path: harness_dir.join(FEEDBACK_TAP_CURSOR_NAME),
            local_history_path: harness_dir.join("local_refinement_history.jsonl"),
            local_cursor_path: harness_dir.join(FEEDBACK_TAP_LOCAL_CURSOR_NAME),
            harness_state_path: harness_dir.join(HARNESS_STATE_FILE_NAME),
        }
    }

    /// Read every record after the last-known cursor (across BOTH the
    /// global and local history files) and return the retrieval
    /// signals they imply. Advances each file's cursor independently
    /// on success. Any malformed record is logged (via `tracing`) and
    /// skipped; the cursor still advances so a single bad line never
    /// jams the tap.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] on a read/cursor-write failure. A missing
    /// file is NOT an error (either the global or the local can be
    /// absent on a fresh account; the tap returns the other file's
    /// signals, or an empty vec when both are absent).
    pub fn drain(&self) -> io::Result<Vec<Signal>> {
        let targeting = load_memory_targeting(&self.harness_state_path);
        let mut records = Vec::new();

        append_new_records_from(&self.history_path, &self.cursor_path, &mut records)?;
        append_new_records_from(
            &self.local_history_path,
            &self.local_cursor_path,
            &mut records,
        )?;

        Ok(extract_signals(records, &targeting))
    }
}

/// Read `history_path` (and its rotated `.1` after a rotation) past the
/// cursor at `cursor_path`, parse each line into a `RefinementRecord`,
/// append to `out`, and advance the cursor past the complete lines read. A
/// missing `history_path` is a no-op. A malformed record STILL advances the
/// cursor: the line is skipped and would be skipped again on the next drain.
fn append_new_records_from(
    history_path: &Path,
    cursor_path: &Path,
    out: &mut Vec<RefinementRecord>,
) -> io::Result<()> {
    let tail = read_history_tail(history_path, cursor_path)?;
    for line in tail.lines() {
        match serde_json::from_slice::<RawRecord>(line) {
            Ok(raw) => out.push(raw.into_record()),
            Err(err) => tracing::warn!(
                target: "pa_ledger::feedback_tap",
                path = %history_path.display(),
                %err,
                line_bytes = line.len(),
                "skipping malformed refinement_history line"
            ),
        }
    }
    tail.commit()
}

/// The subset of a `RefinementResult` on-disk record the signal extractor
/// needs. serde ignores every other field.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRecord {
    #[serde(default)]
    rejection_cause: Option<String>,
    #[serde(default)]
    ravo: RawRavo,
    #[serde(default)]
    applied_edits: Vec<RawEdit>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRavo {
    #[serde(default)]
    missed_criteria: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEdit {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    content: String,
}

impl RawRecord {
    fn into_record(self) -> RefinementRecord {
        RefinementRecord {
            missed_criteria: self.ravo.missed_criteria,
            rejection_cause: self.rejection_cause,
            applied_edits: self
                .applied_edits
                .into_iter()
                .map(|e| AppliedEditView {
                    id: e.id,
                    title: e.title,
                    content: e.content,
                })
                .collect(),
        }
    }
}

/// Load `(memory_id, Vec<fingerprint>)` from `harness_state.json`'s
/// memory entries. On any read/parse error returns an empty Vec.
fn load_memory_targeting(path: &Path) -> Vec<(String, Vec<String>)> {
    let Some(bytes) = pa_core::refinement::read_harness_document_text(path)
        .ok()
        .flatten()
        .map(String::into_bytes)
    else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };
    let memories = value
        .get("entries")
        .and_then(|e| e.get("memory"))
        .and_then(|m| m.as_object());
    let Some(memories) = memories else {
        return Vec::new();
    };
    memories
        .iter()
        .filter_map(|(id, entry)| {
            let fps = entry
                .get("targetsFingerprints")
                .and_then(|v| v.as_array())?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect::<Vec<_>>();
            if fps.is_empty() {
                None
            } else {
                Some((id.clone(), fps))
            }
        })
        .collect()
}
