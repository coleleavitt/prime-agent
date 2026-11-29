//! The resumed-session kernel-state notice (`ipython_state_restored`): a resumed session
//! spawns a fresh kernel and the namespace snapshot revives the variables; the
//! provisioner's `on_restore` seam reports the outcome so the model is told BEFORE
//! the first turn. The fresh kernel owns nothing, so this notice never prunes.

use pa_types::session::CustomMessage;

use crate::kernel::state_snapshot::RestoreResult;

pub const IPYTHON_STATE_RESTORED_CUSTOM_TYPE: &str = "ipython_state_restored";

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// The notice text: the `[python-state-restored]` header, the
/// revived-or-fresh line, the failed-names disclosure, and the env/cwd
/// reset line (a fresh kernel revives neither).
#[must_use]
pub fn notice_content(result: &RestoreResult) -> String {
    let mut lines = vec!["[python-state-restored]".to_string(), String::new()];
    if result.restored.is_empty() {
        lines.push(
            "Your previous Python kernel state could not be revived; the kernel is starting fresh, so re-create any variables, imports, or loaded data you need.".to_string(),
        );
    } else {
        lines.push(format!(
            "Your Python kernel state was revived from your previous session. These names are available again: {}.",
            result.restored.join(", ")
        ));
    }
    if !result.failed.is_empty() {
        lines.push(format!(
            "These could not be restored and must be recreated if needed: {}.",
            result
                .failed
                .iter()
                .map(|skip| skip.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // A snapshot the time budget cut short: its stale names either kept an older value or
    // were never saved.
    let (older, unsaved): (Vec<&str>, Vec<&str>) = result
        .stale
        .iter()
        .map(|skip| skip.name.as_str())
        .partition(|name| result.restored.iter().any(|restored| restored == name));
    if !older.is_empty() {
        lines.push(format!(
            "These were restored from an older snapshot and may be missing recent changes: {}.",
            older.join(", ")
        ));
    }
    if !unsaved.is_empty() {
        lines.push(format!(
            "These were not saved before this kernel started and must be recreated if needed: {}.",
            unsaved.join(", ")
        ));
    }
    if result.capture_incomplete {
        lines.push(
            "The last state snapshot before this kernel started did not finish, so the revived state is older: re-create any variables, imports, or data you changed after it.".to_string(),
        );
    }
    lines.push(
        "The working directory and environment variables were reset to the session defaults; re-apply any os.chdir(...) or os.environ[...] changes you still need.".to_string(),
    );
    lines.join("\n")
}

/// The next-turn notice row: display true, `details.restored` flagging whether anything
/// revived; the row rides the next admitted turn, after its prompt.
#[must_use]
pub fn notice_message(result: &RestoreResult) -> CustomMessage {
    CustomMessage {
        custom_type: IPYTHON_STATE_RESTORED_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(notice_content(result)),
        display: true,
        details: Some(serde_json::json!({
            "restored": !result.restored.is_empty(),
        })),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// Park the notice for `result` in `rows`, replacing an earlier parked one: each restart
/// replaces the namespace again, so only the latest outcome is still true when the next
/// turn is admitted.
/// Returns whether it replaced an earlier parked notice.
pub fn park_notice(rows: &mut Vec<CustomMessage>, result: &RestoreResult) -> bool {
    let before = rows.len();
    rows.retain(|parked| parked.custom_type != IPYTHON_STATE_RESTORED_CUSTOM_TYPE);
    let replaced = rows.len() != before;
    rows.push(notice_message(result));
    replaced
}
