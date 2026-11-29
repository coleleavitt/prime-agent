//! Folded user steers survive a worker crash (`docs/tla-lifecycle.md`, `SteerFold_crash`).
//!
//! The fold takes a steer out of the steering lane and hands it to the running turn;
//! until a model call reads it, it exists only in the agent's memory (an abort parks it
//! there). So every user steer the fold takes stays journaled as a folded record
//! (`queue_snapshot.folded`) with the session entry it was folded after, until a settled
//! run leaves the agent with no queued rows, or a graceful stop hands the agent's unread
//! steers back to the lane. A relaunched worker re-queues each folded record its
//! transcript does not show as a user row after that entry, so a crash neither drops nor
//! repeats one; the transcript row is the commit.

use super::queue::QueuedItem;
use super::session_core::SessionCore;
use crate::journal::{WorkerFoldedSteerRecord, WorkerQueueItemRecord};
use crate::session_store::{SessionEntry, SessionFile};

/// A user steer the fold took, journaled until it is consumed.
pub(crate) struct UnconsumedSteer {
    /// The fold's ticket ([`super::steer_fold::WorkerSteeringFold`]).
    pub(crate) ticket: u64,
    pub(crate) record: WorkerFoldedSteerRecord,
}

/// Whether a taken item is a user steer (not a host notice or an agent message, which
/// join as their own rows and are not parked with the user's input).
pub(crate) fn is_user_steer(item: &QueuedItem) -> bool {
    item.custom_message.is_none() && item.agent_message.is_none()
}

/// The newest session entry: the row of a steer folded now can only follow it.
pub(crate) fn fold_anchor(core: &SessionCore) -> Option<String> {
    core.store
        .as_ref()
        .and_then(|store| store.entries().last())
        .map(|entry| entry.id.clone())
}

/// The folded records the next queue snapshot carries.
pub(crate) fn folded_records(core: &SessionCore) -> Vec<WorkerFoldedSteerRecord> {
    core.steer_fold
        .unconsumed
        .iter()
        .map(|steer| steer.record.clone())
        .collect()
}

/// The text of a persisted user message row.
fn user_row_text(entry: &SessionEntry) -> Option<String> {
    if entry.type_ != "message" {
        return None;
    }
    let message = entry.fields.get("message")?;
    if message.get("role").and_then(serde_json::Value::as_str) != Some("user") {
        return None;
    }
    match message.get("content")? {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Array(parts) => Some(
            parts
                .iter()
                .filter(|part| part.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

/// The folded records a relaunched worker re-queues: each one whose user row the
/// transcript does not hold after the entry it was folded after (one row per record, in
/// fold order). A record whose anchor is outside the loaded entries is matched against
/// all of them. Without a store nothing was persisted, so every record is re-queued.
pub(crate) fn unconsumed_after_restart(
    folded: Vec<WorkerFoldedSteerRecord>,
    store: Option<&SessionFile>,
) -> Vec<WorkerQueueItemRecord> {
    let entries = store.map_or(&[][..], SessionFile::entries);
    let mut claimed = vec![false; entries.len()];
    folded
        .into_iter()
        .filter_map(|record| {
            let start = record
                .after_entry_id
                .as_deref()
                .and_then(|anchor| entries.iter().position(|entry| entry.id == anchor))
                .map_or(0, |anchor| anchor + 1);
            let text = record
                .admitted_text
                .as_deref()
                .unwrap_or(&record.item.message);
            let consumed = (start..entries.len()).find(|&index| {
                !claimed[index] && user_row_text(&entries[index]).as_deref() == Some(text)
            });
            match consumed {
                Some(index) => {
                    claimed[index] = true;
                    None
                }
                None => Some(record.item),
            }
        })
        .collect()
}
