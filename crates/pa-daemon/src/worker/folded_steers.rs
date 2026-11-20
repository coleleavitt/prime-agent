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

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        message: &str,
        after: Option<&str>,
        admitted: Option<&str>,
    ) -> WorkerFoldedSteerRecord {
        WorkerFoldedSteerRecord {
            item: WorkerQueueItemRecord {
                message: message.to_string(),
                priority: None,
                preview: None,
                custom_message: None,
                queue_key: None,
                queue_visible: true,
                policy: "queued".to_string(),
                agent_message: None,
                forced_batch: false,
                images: Vec::new(),
            },
            after_entry_id: after.map(str::to_string),
            admitted_text: admitted.map(str::to_string),
        }
    }

    fn user_row(store: &mut SessionFile, text: &str) -> String {
        store.append_message(&serde_json::json!({
            "role": "user",
            "content": [{ "type": "text", "text": text }],
            "timestamp": 1,
        }))
    }

    /// One row consumes one record, matched after the record's anchor by its admitted
    /// text; a row before the anchor or an identical text already claimed does not.
    #[test]
    fn the_transcript_row_after_the_anchor_consumes_one_record() {
        let mut store = SessionFile::create("/tmp", None, 0);
        user_row(&mut store, "again");
        let anchor = user_row(&mut store, "hi");
        user_row(&mut store, "again");
        user_row(&mut store, "expanded skill body");
        let left = unconsumed_after_restart(
            vec![
                record("again", Some(&anchor), None),
                record("again", Some(&anchor), None),
                record("/skill", Some(&anchor), Some("expanded skill body")),
                record("unread", Some(&anchor), Some("unread")),
            ],
            Some(&store),
        );
        let texts: Vec<&str> = left.iter().map(|item| item.message.as_str()).collect();
        assert_eq!(texts, ["again", "unread"]);
    }

    #[test]
    fn without_a_store_every_record_is_requeued() {
        let left = unconsumed_after_restart(vec![record("a", None, None)], None);
        assert_eq!(left.len(), 1);
    }
}
