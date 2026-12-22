//! The resumed-session kernel-state notice (`ipython_state_restored`): a resumed session
//! spawns a fresh kernel and the namespace snapshot revives the variables; the
//! provisioner's `on_restore` seam reports the outcome so the model is told BEFORE
//! the first turn. The fresh kernel owns nothing, so this notice never prunes.

use pa_types::session::CustomMessage;

use super::ipython_state::capped_names;
use crate::kernel::state_snapshot::{RestoreResult, SnapshotSkip};

pub const IPYTHON_STATE_RESTORED_CUSTOM_TYPE: &str = "ipython_state_restored";

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// The most names one restore-notice list spells out before `+N more`, and its byte budget: the
/// notice rides every restart, so a namespace of thousands of names must not cost thousands of
/// tokens (a 33k-character notice was observed before these caps).
const RESTORED_MAX_NAMES: usize = 200;
const RESTORED_MAX_BYTES: usize = 4_096;
/// The same for one reason group of the failed/skipped lists, and for each stale list.
const GROUP_MAX_NAMES: usize = 40;
const GROUP_MAX_BYTES: usize = 600;
const STALE_MAX_NAMES: usize = 40;
const STALE_MAX_BYTES: usize = 1_000;
/// Reason groups listed per section; the rest are counted.
const MAX_REASON_GROUPS: usize = 6;
/// A reason is cut to this many characters (exception text can run to 200).
const REASON_MAX_CHARS: usize = 120;

/// The notice text: the `[python-state-restored]` header, the revived-or-fresh line, the
/// names that did not come back (failed to revive, or never saved by the snapshot, grouped by
/// reason), the stale names, and the env/cwd reset line (a fresh kernel revives neither). Every
/// list is capped; the full set of live names is one `dir()` away.
#[must_use]
pub fn notice_content(result: &RestoreResult) -> String {
    let mut lines = vec!["[python-state-restored]".to_string(), String::new()];
    if result.restored.is_empty() {
        lines.push(
            "Your previous Python kernel state could not be revived; the kernel is starting fresh, so re-create any variables, imports, or loaded data you need.".to_string(),
        );
    } else {
        let (listed, omitted) =
            capped_names(&result.restored, RESTORED_MAX_NAMES, RESTORED_MAX_BYTES);
        let more = match omitted {
            0 => String::new(),
            omitted => format!(", +{omitted} more (run dir() for the full list)"),
        };
        lines.push(format!(
            "Your Python kernel state was revived from your previous session; {} names are available again: {listed}{more}.",
            result.restored.len()
        ));
    }
    let failed_names: Vec<&str> = result
        .failed
        .iter()
        .map(|skip| skip.name.as_str())
        .collect();
    if !result.failed.is_empty() {
        lines.push("These could not be restored and must be recreated if needed:".to_string());
        lines.extend(reason_groups(result.failed.iter()));
    }
    // A name the budget cut without an older record is reported with the stale lists below.
    let stale_names: Vec<&str> = result.stale.iter().map(|skip| skip.name.as_str()).collect();
    let not_saved = result.skipped.iter().filter(|skip| {
        !stale_names.contains(&skip.name.as_str())
            && !failed_names.contains(&skip.name.as_str())
            && !result.restored.contains(&skip.name)
    });
    let not_saved_lines = reason_groups(not_saved);
    if !not_saved_lines.is_empty() {
        lines.push(
            "These were live when the last snapshot was taken but could not be saved, so they are gone; recreate them if needed (open handles, sockets, running tasks and bash() jobs never survive a restart):"
                .to_string(),
        );
        lines.extend(not_saved_lines);
    }
    // A snapshot the time budget cut short: its stale names either kept an older value or
    // were never saved. The manifest lists them oldest first; the newest matter most.
    let (older, unsaved): (Vec<String>, Vec<String>) = result
        .stale
        .iter()
        .rev()
        .map(|skip| skip.name.clone())
        .filter(|name| !failed_names.contains(&name.as_str()))
        .partition(|name| result.restored.contains(name));
    if !older.is_empty() {
        lines.push(format!(
            "{} names were restored from an older snapshot and may be missing recent changes (newest first): {}.",
            older.len(),
            stale_list(&older)
        ));
    }
    if !unsaved.is_empty() {
        lines.push(format!(
            "{} names were not saved before this kernel started and must be recreated if needed (newest first): {}.",
            unsaved.len(),
            stale_list(&unsaved)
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

fn stale_list(names: &[String]) -> String {
    match capped_names(names, STALE_MAX_NAMES, STALE_MAX_BYTES) {
        (listed, 0) => listed,
        (listed, omitted) => format!("{listed}, +{omitted} more"),
    }
}

/// One `- reason: names` line per distinct reason (first-seen order), each list capped, at most
/// [`MAX_REASON_GROUPS`] lines plus a count of the names left out.
fn reason_groups<'a>(skips: impl Iterator<Item = &'a SnapshotSkip>) -> Vec<String> {
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    for skip in skips {
        match groups.iter_mut().find(|(reason, _)| *reason == skip.reason) {
            Some((_, names)) => names.push(skip.name.clone()),
            None => groups.push((skip.reason.as_str(), vec![skip.name.clone()])),
        }
    }
    let mut lines: Vec<String> = groups
        .iter()
        .take(MAX_REASON_GROUPS)
        .map(|(reason, names)| {
            let reason = if reason.is_empty() {
                "unknown reason"
            } else {
                reason
            };
            let reason: String = match reason.char_indices().nth(REASON_MAX_CHARS) {
                Some((cut, _)) => format!("{}...", &reason[..cut]),
                None => reason.to_string(),
            };
            let list = match capped_names(names, GROUP_MAX_NAMES, GROUP_MAX_BYTES) {
                (listed, 0) => listed,
                (listed, omitted) => format!("{listed}, +{omitted} more"),
            };
            format!("- {reason}: {list}")
        })
        .collect();
    let rest: usize = groups
        .iter()
        .skip(MAX_REASON_GROUPS)
        .map(|(_, names)| names.len())
        .sum();
    if rest > 0 {
        lines.push(format!("- {rest} more names for other reasons"));
    }
    lines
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

#[cfg(test)]
mod tests {
    use super::*;

    fn skip(name: &str, reason: &str) -> SnapshotSkip {
        SnapshotSkip {
            name: name.to_string(),
            reason: reason.to_string(),
        }
    }

    #[test]
    fn lists_names_the_snapshot_skipped_grouped_by_reason() {
        let lock = "TypeError: cannot pickle '_thread.lock' object";
        let result = RestoreResult {
            restored: vec!["_j".to_string(), "data".to_string()],
            skipped: vec![
                skip("job", lock),
                skip("jq", lock),
                skip("api_token", "secret-looking name; not persisted"),
                skip("late", "snapshot time budget ran out; not persisted"),
            ],
            stale: vec![skip("late", "snapshot time budget ran out; not persisted")],
            ..RestoreResult::default()
        };
        let text = notice_content(&result);
        assert!(
            text.contains("2 names are available again: _j, data."),
            "{text}"
        );
        assert!(text.contains(&format!("- {lock}: job, jq")), "{text}");
        assert!(
            text.contains("- secret-looking name; not persisted: api_token"),
            "{text}"
        );
        // A budget-cut name is reported once, with the stale lists.
        assert!(!text.contains("not persisted: late"), "{text}");
        assert!(
            text.contains("1 names were not saved before this kernel started"),
            "{text}"
        );
    }

    #[test]
    fn every_list_is_capped() {
        let names: Vec<String> = (0..3_000).map(|i| format!("variable_{i:05}")).collect();
        let result = RestoreResult {
            restored: names.clone(),
            failed: names[..500]
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    skip(
                        name,
                        &format!("ModuleNotFoundError: No module named 'm{}'", i % 20),
                    )
                })
                .collect(),
            skipped: (0..2_000)
                .map(|i| {
                    skip(
                        &format!("handle_{i}"),
                        "TypeError: cannot pickle 'socket' object",
                    )
                })
                .collect(),
            stale: names[1_000..2_500]
                .iter()
                .map(|name| {
                    skip(
                        name,
                        "snapshot time budget ran out; kept the previous snapshot's value",
                    )
                })
                .collect(),
            ..RestoreResult::default()
        };
        let text = notice_content(&result);
        assert!(text.len() < 12_000, "notice is {} bytes", text.len());
        assert!(text.contains("3000 names are available again"), "{text}");
        assert!(
            text.contains("more (run dir() for the full list)"),
            "{text}"
        );
        assert!(text.contains("more names for other reasons"), "{text}");
        assert!(
            text.contains("1500 names were restored from an older snapshot"),
            "{text}"
        );
        // Newest stale name first.
        assert!(
            text.contains("(newest first): variable_02499, variable_02498"),
            "{text}"
        );
    }

    #[test]
    fn a_failed_name_is_not_also_reported_stale_or_unsaved() {
        let result = RestoreResult {
            restored: vec!["a".to_string()],
            failed: vec![skip("thing", "ModuleNotFoundError: No module named 'x'")],
            skipped: vec![skip("thing", "unused")],
            stale: vec![skip(
                "thing",
                "could not be restored into this kernel; kept the saved record",
            )],
            ..RestoreResult::default()
        };
        let text = notice_content(&result);
        assert_eq!(text.matches("thing").count(), 1, "{text}");
    }
}
