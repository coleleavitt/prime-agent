//! Durable thread-goal state: the read half of the `thread_goal_state`
//! persistence contract. The worker's session file is the one durable
//! store; the engine's in-memory branch is fresh on every build, so a
//! recovery rebuild rehydrates from the file's latest entry.

use pa_core::goals::{
    GOAL_STATE_CUSTOM_TYPE,
    GoalState,
    is_persisted_goal_state,
    normalize_goal_state,
};
use pa_types::session::FileEntry;
use serde_json::Value;

use crate::session_store::SessionFile;

/// The newest valid goal state along a loaded store's ACTIVE branch: the
/// same scan `SessionFile`'s loaded rows answer, so callers share one read.
pub(crate) fn goal_state_in_session_file(store: &SessionFile) -> Option<GoalState> {
    store
        .branch()
        .iter()
        .rev()
        .find_map(|entry| goal_state_from_raw(&entry.type_, &entry.fields))
}

/// The same scan over a moved branch's entries (a tree navigation that
/// lands before the first build re-seeds the session onto that branch;
/// the branch's own latest goal entry wins, faithful branch semantics).
pub(crate) fn goal_state_in_branch(entries: &[FileEntry]) -> Option<GoalState> {
    entries.iter().rev().find_map(|entry| match entry {
        FileEntry::Custom { payload, .. } => {
            let data = payload.data.clone().unwrap_or(Value::Null);
            (payload.custom_type == GOAL_STATE_CUSTOM_TYPE)
                .then(|| goal_state_from_value(&data))
                .flatten()
        }
        _ => None,
    })
}

/// Parse one persisted entry (raw store shape: `customType`/`data` fields)
/// into the normalized goal state, validating like the TS
/// `isPersistedGoalState` guard before parsing.
fn goal_state_from_raw(type_: &str, fields: &Value) -> Option<GoalState> {
    if type_ != "custom" {
        return None;
    }
    if fields.get("customType").and_then(Value::as_str) != Some(GOAL_STATE_CUSTOM_TYPE) {
        return None;
    }
    goal_state_from_value(fields.get("data").unwrap_or(&Value::Null))
}

fn goal_state_from_value(data: &Value) -> Option<GoalState> {
    if !is_persisted_goal_state(data) {
        return None;
    }
    let parsed: GoalState = serde_json::from_value(data.clone()).ok()?;
    Some(normalize_goal_state(parsed))
}
