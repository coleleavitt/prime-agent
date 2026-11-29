//! The `<workspace_recall>` block: a witness report as at most
//! [`RECALL_BLOCK_MAX_BYTES`] of model-facing text, byte-identical to the
//! TS product's rendering.

use crate::claims::{ClaimStatus, ClaimVerdict};
use crate::witness::RecallWitnessReport;

pub const RECALL_BLOCK_MAX_BYTES: usize = 2048;
pub const RECALL_MAX_LISTED_PATHS: usize = 20;

const OPEN_TAG: &str = "<workspace_recall>";
const CLOSE_TAG: &str = "</workspace_recall>";

#[derive(Debug, Clone, Copy)]
struct RenderLimits {
    listed_paths: usize,
    path_chars: usize,
    command_chars: usize,
    listed_claims: usize,
}

/// Paths and commands come from the filesystem and the model; escape
/// anything that could end a line or the block early (JSON string escapes,
/// plus `<`/`>`), then elide the middle past `max_chars` UTF-16 units.
fn display_text(text: &str, max_chars: usize) -> String {
    let json = serde_json::to_string(text).unwrap_or_default();
    let escaped = json[1..json.len() - 1]
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    let units: Vec<u16> = escaped.encode_utf16().collect();
    if units.len() <= max_chars {
        return escaped;
    }
    let keep = max_chars.saturating_sub(3).max(1);
    let head = keep.div_ceil(2);
    let tail = keep - head;
    format!(
        "{}...{}",
        String::from_utf16_lossy(&units[..head]),
        String::from_utf16_lossy(&units[units.len() - tail..])
    )
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn short_head(head: Option<&String>) -> String {
    head.map_or_else(
        || "no commit".to_string(),
        |head| head.chars().take(12).collect(),
    )
}

fn path_list(label: &str, paths: &[String], limits: RenderLimits) -> Vec<String> {
    if paths.is_empty() {
        return vec![format!("{label}: none.")];
    }
    let shown = &paths[..paths.len().min(limits.listed_paths)];
    let mut lines = vec![format!("{label} ({}):", paths.len())];
    lines.extend(
        shown
            .iter()
            .map(|path| format!("  {}", display_text(path, limits.path_chars))),
    );
    if paths.len() > shown.len() {
        lines.push(format!("  +{} more", paths.len() - shown.len()));
    }
    lines
}

fn claim_line(verdict: &ClaimVerdict, limits: RenderLimits) -> String {
    let command = display_text(&verdict.claim.command, limits.command_chars);
    let outcome = format!(
        "`{command}` exited {} at {}",
        verdict.claim.exit_code,
        display_text(&verdict.claim.at, 40)
    );
    match &verdict.status {
        ClaimStatus::Current => format!("- CURRENT: {outcome}"),
        ClaimStatus::Expired { reason } => format!(
            "- EXPIRED ({}): {outcome}",
            display_text(reason, limits.path_chars)
        ),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one pass over the TS renderer, kept together for review against it"
)]
fn render_with_limits(report: &RecallWitnessReport, limits: RenderLimits) -> String {
    let mut lines = vec![
        OPEN_TAG.to_string(),
        format!(
            "Recomputed against the workspace mark written {}. Digests only: nothing below is a cached answer.",
            display_text(&report.mark_written_at, 40)
        ),
        if report.head_moved {
            format!(
                "HEAD moved: {} -> {}.",
                short_head(report.mark_head.as_ref()),
                short_head(report.head.as_ref())
            )
        } else {
            format!("HEAD unchanged at {}.", short_head(report.head.as_ref()))
        },
    ];
    if report.tracked_tree_changed {
        lines.push("The index (tracked tree) changed since the mark.".to_string());
    }
    match &report.changed_unknown_reason {
        None => {
            if report.changed.is_empty() && report.uncompared_count > 0 {
                lines.push(format!(
                    "Changed: none detected ({} could not be compared).",
                    plural(report.uncompared_count, "path")
                ));
            } else {
                lines.extend(path_list("Changed", &report.changed, limits));
            }
        }
        Some(reason) => {
            lines.push(format!(
                "Changed: unknown \u{2014} {}.",
                display_text(reason, limits.path_chars)
            ));
            if !report.changed.is_empty() {
                lines.extend(path_list(
                    "Changed among compared paths",
                    &report.changed,
                    limits,
                ));
            }
        }
    }
    lines.push(match report.unchanged_count {
        None => format!(
            "Unchanged since the mark: not reported, because {}.",
            report
                .unchanged_unknown_reason
                .as_deref()
                .unwrap_or("the comparison is incomplete")
        ),
        Some(count) => {
            format!("{count} unchanged since the mark (unverifiable paths are never counted).")
        }
    });
    let unrecorded = report
        .uncompared_count
        .saturating_sub(report.unverifiable.len() + report.unhashed_tagged);
    let unrecorded_up_to = report.unrecorded_up_to.unwrap_or(0);
    if !report.unverifiable.is_empty() || (report.uncompared_count == 0 && unrecorded_up_to == 0) {
        lines.extend(path_list("Unverifiable", &report.unverifiable, limits));
    }
    if report.unhashed_tagged > 0 {
        lines.push(format!(
            "Unverifiable, not listed: {}, too many to hash or list.",
            plural(
                report.unhashed_tagged,
                "skip-worktree or assume-unchanged path"
            )
        ));
    }
    if unrecorded > 0 && unrecorded_up_to > 0 {
        lines.push(format!(
            "Unverifiable, not listed: {} the mark left unrecorded (up to {unrecorded_up_to}; some may be among the listed paths).",
            plural(unrecorded, "path")
        ));
    } else if unrecorded > 0 {
        lines.push(format!(
            "Unverifiable, not listed: {} the mark left unrecorded.",
            plural(unrecorded, "path")
        ));
    } else if unrecorded_up_to > 0 {
        lines.push(format!(
            "Unverifiable, not listed: up to {} the mark left unrecorded (some may be among the listed paths).",
            plural(unrecorded_up_to, "path")
        ));
    }
    if !report.claims.is_empty() {
        lines.push("Build claims (re-run an EXPIRED one before relying on it):".to_string());
        let shown = report.claims.len().min(limits.listed_claims);
        lines.extend(
            report
                .claims
                .iter()
                .rev()
                .take(shown)
                .map(|verdict| claim_line(verdict, limits)),
        );
        if report.claims.len() > shown {
            lines.push(format!("- +{} more", report.claims.len() - shown));
        }
    }
    lines.push(CLOSE_TAG.to_string());
    lines.join("\n")
}

/// The `<workspace_recall>` block for a witness report, never longer than
/// `max_bytes` UTF-8 bytes.
#[must_use]
pub fn render_recall_block(report: &RecallWitnessReport, max_bytes: usize) -> String {
    let mut limits = RenderLimits {
        listed_paths: RECALL_MAX_LISTED_PATHS,
        path_chars: 160,
        command_chars: 160,
        listed_claims: 8,
    };
    for _ in 0..24 {
        let text = render_with_limits(report, limits);
        if text.len() <= max_bytes {
            return text;
        }
        if limits.listed_paths > 2 {
            limits.listed_paths /= 2;
        } else if limits.path_chars > 40 {
            limits.path_chars /= 2;
        } else if limits.command_chars > 40 {
            limits.command_chars /= 2;
        } else if limits.listed_claims > 1 {
            limits.listed_claims /= 2;
        } else if limits.listed_paths > 0 {
            limits.listed_paths = 0;
        } else {
            break;
        }
    }
    let current = report
        .claims
        .iter()
        .filter(|verdict| verdict.status == ClaimStatus::Current)
        .count();
    let changed = if report.changed_unknown_reason.is_none() {
        report.changed.len().to_string()
    } else {
        "unknown".to_string()
    };
    let up_to = match report.unrecorded_up_to {
        Some(up_to) if up_to > 0 => format!(" (up to {up_to} unrecorded)"),
        Some(_) | None => String::new(),
    };
    let unchanged = report
        .unchanged_count
        .map_or_else(|| "not reported".to_string(), |count| count.to_string());
    let minimal = [
        OPEN_TAG.to_string(),
        format!(
            "Recomputed against the workspace mark written {}.",
            display_text(&report.mark_written_at, 40)
        ),
        if report.head_moved {
            "HEAD moved.".to_string()
        } else {
            "HEAD unchanged.".to_string()
        },
        format!(
            "Changed: {changed}. Unverifiable: {}{up_to}. Unchanged: {unchanged}.",
            report.uncompared_count
        ),
        format!(
            "Build claims: {current} CURRENT, {} EXPIRED.",
            report.claims.len() - current
        ),
        CLOSE_TAG.to_string(),
    ]
    .join("\n");
    if minimal.len() <= max_bytes {
        minimal
    } else {
        format!("{OPEN_TAG}\n{CLOSE_TAG}")
    }
}
