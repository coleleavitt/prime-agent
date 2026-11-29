//! The `!`/`!!` bash-from-chat shortcut: `!command` runs bash directly — no model turn —
//! and the output enters the session context (the daemon records the durable
//! `bashExecution` row); `!!command` runs the same way but stays excluded from the
//! context; a bare `!`/`!!` is never sent as a prompt.

use std::fmt::Write;
/// The tail-truncation budget shared with the bash tool: the last 2000 lines within 50KB
/// win, so a pane-mounted run cannot seed a follow-up with unbounded output.
const TAIL_MAX_LINES: usize = 2000;
pub(crate) const TAIL_MAX_BYTES: usize = 50 * 1024;

/// One `!`/`!!` submission: the command and whether the run is excluded
/// from the context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashShortcut {
    pub command: String,
    pub excluded: bool,
}

/// A submission routed through the bash shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BashBang {
    /// A bare `!`/`!!` with nothing after it: bash mode with nothing to
    /// run.
    Bare,
    /// A command to run through the user-bash slot.
    Run(BashShortcut),
}

/// The prompt prefix the editor renders in place of a leading `!`/`!!`, and how many
/// characters of the typed line stay hidden behind it (the leading whitespace plus the
/// prefix, one wider when the user typed its trailing space).
#[must_use]
pub fn bash_prompt_info(line: &str) -> Option<(&'static str, usize)> {
    let trimmed = line.trim_start();
    let leading = line.chars().count() - trimmed.chars().count();
    if trimmed.starts_with("!!") {
        let hidden = leading + if trimmed.starts_with("!! ") { 3 } else { 2 };
        Some(("!! ", hidden))
    } else if trimmed.starts_with('!') {
        let hidden = leading + if trimmed.starts_with("! ") { 2 } else { 1 };
        Some(("! ", hidden))
    } else {
        None
    }
}

/// Parse a submitted text through the bash shortcut. `None` for
/// submissions that do not start with `!`.
#[must_use]
pub fn parse_bash_bang(text: &str) -> Option<BashBang> {
    let rest = match text.strip_prefix("!!") {
        Some(rest) => rest,
        None if text.starts_with('!') => &text[1..],
        None => return None,
    };
    let command = rest.trim();
    if command.is_empty() {
        return Some(BashBang::Bare);
    }
    let excluded = text.starts_with("!!");
    Some(BashBang::Run(BashShortcut {
        command: command.to_string(),
        excluded,
    }))
}

/// Format bash output for the follow-up seed text: the fenced output (the fence outgrows
/// any backtick run in it), then the cancellation or exit-code suffix and the truncation notice.
#[must_use]
pub fn bash_output_to_text(
    output: &str,
    exit_code: Option<i64>,
    truncated: bool,
    full_output_path: Option<&str>,
) -> String {
    let mut text = if output.is_empty() {
        "(no output)".to_string()
    } else {
        let longest = output
            .match_indices('`')
            .map(|(start, _)| {
                output[start..]
                    .chars()
                    .take_while(|character| *character == '`')
                    .count()
            })
            .max()
            .unwrap_or(0);
        let fence = "`".repeat(longest.saturating_add(1).max(3));
        format!("{fence}\n{output}\n{fence}")
    };
    match exit_code {
        Some(code) if code != 0 => {
            let _ = write!(text, "\n\nCommand exited with code {code}");
        }
        _ => {}
    }
    if truncated {
        match full_output_path {
            Some(path) => {
                let _ = write!(text, "\n\n[Output truncated. Full output: {path}]");
            }
            None => text.push_str("\n\n[Output truncated.]"),
        }
    }
    text
}

/// The tail truncation applied to a run's raw output before seeding a follow-up: the
/// last `TAIL_MAX_LINES` lines within `TAIL_MAX_BYTES` win. The result depends only on
/// the input's last `TAIL_MAX_BYTES + 1` bytes (the bash card trims its stream to that).
#[must_use]
pub fn truncate_tail(content: &str) -> (String, bool) {
    let total_bytes = content.len();
    let lines: Vec<&str> = content.split('\n').collect();
    if lines.len() <= TAIL_MAX_LINES && total_bytes <= TAIL_MAX_BYTES {
        return (content.to_string(), false);
    }
    let mut collected: Vec<&str> = Vec::new();
    let mut used_bytes = 0usize;
    for line in lines.iter().rev() {
        if collected.len() >= TAIL_MAX_LINES {
            break;
        }
        let line_bytes = line.len() + usize::from(!collected.is_empty());
        if used_bytes + line_bytes > TAIL_MAX_BYTES {
            break;
        }
        collected.push(line);
        used_bytes += line_bytes;
    }
    collected.reverse();
    (collected.join("\n"), true)
}
