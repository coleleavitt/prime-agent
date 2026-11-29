//! The child-side half of RLM usage attribution: splitting one child's
//! session rows into per-origin batches (the engine-side producer owns the rest).
//!
//! Origin labels: the task prompt is the spawn kickoff row (`spawn_task`);
//! user rows are `direct_user`; `error`/`aborted` fold nowhere. Billed
//! non-message rows (compactions, side calls) take the origin of the turn they
//! follow.

use pa_types::ai::Usage;
use pa_types::session::ChildUsageOrigin;

use crate::session_store::SessionEntry;

/// Whether one row is a `message` entry of the given role.
fn message_role(entry: &SessionEntry, role: &str) -> bool {
    entry.type_ == "message"
        && entry
            .fields
            .get("message")
            .and_then(|message| message.get("role"))
            .and_then(serde_json::Value::as_str)
            == Some(role)
}

/// The nearest preceding user or agent-session message row labels a completion's origin; non-agent
/// custom rows and plain user rows label `direct_user`. The rows the harness adds to a turn
/// (`context_rows::JOURNALED_TURN_ROW_TYPES`) follow the turn's input row and label nothing.
fn child_usage_origin(entries: &[SessionEntry], assistant_index: usize) -> ChildUsageOrigin {
    for index in (0..assistant_index).rev() {
        let entry = &entries[index];
        if message_role(entry, "user") {
            return ChildUsageOrigin::DirectUser;
        }
        if entry.type_ != "custom_message" {
            continue;
        }
        let custom_type = entry
            .fields
            .get("customType")
            .and_then(serde_json::Value::as_str);
        if custom_type
            .is_some_and(pa_core::session_engine::context_rows::is_journaled_turn_row_type)
        {
            continue;
        }
        let is_agent_message = custom_type
            == Some(pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE);
        let message_id = entry
            .fields
            .get("details")
            .and_then(|details| details.get("id"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        return if is_agent_message && message_id.starts_with("spawn:") {
            ChildUsageOrigin::SpawnTask
        } else if is_agent_message {
            ChildUsageOrigin::AgentMessage
        } else {
            ChildUsageOrigin::DirectUser
        };
    }
    ChildUsageOrigin::DirectUser
}

/// One child assistant row's foldable usage: `message` rows with the assistant role and a
/// non-error, non-aborted stop reason (TS folds the child's `message_end` completions only).
fn assistant_usage(entry: &SessionEntry) -> Option<Usage> {
    if entry.type_ != "message" {
        return None;
    }
    let message = entry.fields.get("message")?;
    if message.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
        return None;
    }
    match message
        .get("stopReason")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
    {
        "error" | "aborted" => return None,
        _ => {}
    }
    message
        .get("usage")
        .cloned()
        .and_then(|usage| serde_json::from_value(usage).ok())
}

/// A grandchild's attribution row whose target an earlier window already billed: that read
/// carried only the attributions present then, so this row's own `childUsage` is still unbilled
/// (returned with the target's index, whose turn labels the origin). An attribution into a
/// target inside the window bills nothing itself: the open's fold already put every
/// attribution in the file into the target's usage.
fn late_attribution(
    entries: &[SessionEntry],
    from: usize,
    entry: &SessionEntry,
) -> Option<(Usage, usize)> {
    if entry.type_ != "child_usage_attributed" {
        return None;
    }
    let target_id = entry.fields.get("targetId")?.as_str()?;
    let target = entries
        .iter()
        .take(from)
        .rposition(|row| row.id == target_id)?;
    // A late row must use the same target eligibility as an in-window folded completion.
    assistant_usage(&entries[target])?;
    let usage = serde_json::from_value(entry.fields.get("childUsage")?.clone()).ok()?;
    Some((usage, target))
}

/// The per-origin usage delta of rows `[from..]`, in first-seen origin order, plus the next cursor:
/// every parsed row is consumed, attributed or not, so the walk never rescans.
pub(crate) fn child_usage_batches(
    entries: &[SessionEntry],
    from: usize,
) -> (Vec<(ChildUsageOrigin, Usage)>, usize) {
    let mut batches: Vec<(ChildUsageOrigin, Usage)> = Vec::new();
    for (index, entry) in entries.iter().enumerate().skip(from) {
        // Keep a late attribution's original target origin; compactions,
        // branch summaries, and side calls bill at their own row's origin.
        let billed = late_attribution(entries, from, entry).or_else(|| {
            assistant_usage(entry)
                .or_else(|| crate::session_usage::billed_store_row(entry).map(|row| row.usage))
                .map(|usage| (usage, index))
        });
        let Some((usage, origin_row)) = billed else {
            continue;
        };
        let origin = child_usage_origin(entries, origin_row);
        match batches.iter_mut().find(|(origin_, _)| *origin_ == origin) {
            Some((_, total)) => {
                pa_core::session_engine::rlm_usage::add_assistant_usage(total, &usage);
            }
            None => batches.push((origin, usage)),
        }
    }
    (batches, entries.len())
}
