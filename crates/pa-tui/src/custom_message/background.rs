//! One row for every piece of background work that reports back: a shell
//! job (`async_bash_completion`), a cell moved to the background
//! (`background_cell_completed`) and a monitor's batch (`monitor_event`).
//! Each renders like a tool row, `✓ bash · <command> · exit 2 · 3m 12s`,
//! with the notice's body behind the expand toggle, so backgrounded work
//! reads the same as work that finished in the foreground.

use serde_json::Value;

use super::render::spacer;
use crate::chat::Detail;
use crate::theme::{Theme, ThemeColor};
use crate::width::truncate_line;
use crate::{Line, Span};

/// What ran in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundKind {
    Bash,
    Python,
    Monitor,
}

impl BackgroundKind {
    fn label(self) -> &'static str {
        match self {
            BackgroundKind::Bash => "bash",
            BackgroundKind::Python => "python",
            BackgroundKind::Monitor => "monitor",
        }
    }
}

/// How it ended, in the tool row's marks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundOutcome {
    /// `✓`: finished normally.
    Done,
    /// `✗` in the error color: a non-zero exit or an exception.
    Failed,
    /// `✗` in the warning color: ended by a signal or cancelled (an aborted
    /// tool's mark), not a failure of the work itself.
    Stopped,
    /// `•`: a monitor batch while the monitor runs on.
    Update,
}

/// One background completion row.
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundRow {
    pub kind: BackgroundKind,
    pub outcome: BackgroundOutcome,
    /// The command, the cell's first line, or the monitor's description.
    pub label: String,
    /// Short facts after the label: `exit 2`, `SIGTERM`, `3m 12s`, `4 lines`.
    pub facts: Vec<String>,
    /// The notice's body, shown when expanded.
    pub body: String,
}

/// The tool row's duration (`850ms`, `12.3s`), with minutes past one.
fn duration(ms: u64) -> String {
    if ms >= 60_000 {
        let seconds = ms / 1000;
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a duration under a minute is exact in an f64"
        )]
        crate::tool_card::ipython_details::format_duration(ms as f64)
    }
}

fn signal_name(signal: i64) -> String {
    match signal {
        1 => "SIGHUP".to_string(),
        2 => "SIGINT".to_string(),
        9 => "SIGKILL".to_string(),
        15 => "SIGTERM".to_string(),
        other => format!("signal {other}"),
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

/// The body without the notice's own `[bash-done …]` / `[cell-done …]` /
/// `[monitor …]` header line, which the row header replaces.
fn body_of(content: &str) -> String {
    match content.split_once('\n') {
        Some((head, rest)) if head.starts_with('[') => rest.trim_start_matches('\n').to_string(),
        None if content.starts_with('[') => String::new(),
        _ => content.to_string(),
    }
}

/// A shell job's row from its `async_bash_completion` details.
#[must_use]
pub fn bash_row(content: &str, details: &Value) -> BackgroundRow {
    let command = details.get("command").and_then(Value::as_str);
    let exit_code = details.get("exitCode").and_then(Value::as_i64);
    let mut facts = Vec::new();
    let outcome = match exit_code {
        Some(0) | None => BackgroundOutcome::Done,
        Some(code) if code < 0 => {
            facts.push(signal_name(-code));
            BackgroundOutcome::Stopped
        }
        Some(code) => {
            facts.push(format!("exit {code}"));
            BackgroundOutcome::Failed
        }
    };
    if let Some(ms) = details.get("durationMs").and_then(Value::as_u64) {
        facts.push(duration(ms));
    }
    BackgroundRow {
        kind: BackgroundKind::Bash,
        outcome,
        label: command.map_or_else(|| "background command".to_string(), first_line),
        facts,
        body: body_of(content),
    }
}

/// A background cell's row from its `background_cell_completed` details.
#[must_use]
pub fn cell_row(content: &str, details: &Value) -> BackgroundRow {
    let stopped = details.get("stopped").and_then(Value::as_bool) == Some(true);
    let mut facts = Vec::new();
    let outcome = match details.get("status").and_then(Value::as_str) {
        _ if stopped => {
            facts.push("cancelled".to_string());
            BackgroundOutcome::Stopped
        }
        Some("error") => {
            facts.push("error".to_string());
            BackgroundOutcome::Failed
        }
        _ => BackgroundOutcome::Done,
    };
    if let Some(ms) = details.get("durationMs").and_then(Value::as_u64) {
        facts.push(duration(ms));
    }
    BackgroundRow {
        kind: BackgroundKind::Python,
        outcome,
        label: details
            .get("code")
            .and_then(Value::as_str)
            .filter(|code| !code.is_empty())
            .map_or_else(|| "background cell".to_string(), first_line),
        facts,
        body: body_of(content),
    }
}

/// A monitor batch's row from its `monitor_event` details.
#[must_use]
pub fn monitor_row(content: &str, details: &Value) -> BackgroundRow {
    let lines = details
        .get("lines")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut facts = Vec::new();
    if lines > 0 {
        facts.push(format!(
            "{lines} {}",
            if lines == 1 { "line" } else { "lines" }
        ));
    }
    let end = details.get("end").filter(|end| end.is_object());
    let outcome = match end {
        None => BackgroundOutcome::Update,
        Some(end) => {
            let reason = end.get("reason").and_then(Value::as_str).unwrap_or("ended");
            let code = end
                .get("exitCode")
                .or_else(|| end.get("code"))
                .and_then(Value::as_i64);
            facts.push(match code {
                Some(code) => format!("{reason} {code}"),
                None => reason.to_string(),
            });
            match (reason, code) {
                ("failed" | "flooded", _) => BackgroundOutcome::Failed,
                ("exited", Some(code)) if code > 0 => BackgroundOutcome::Failed,
                ("stopped" | "expired", _) => BackgroundOutcome::Stopped,
                _ => BackgroundOutcome::Done,
            }
        }
    };
    BackgroundRow {
        kind: BackgroundKind::Monitor,
        outcome,
        label: details
            .get("description")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map_or_else(|| "monitor".to_string(), first_line),
        facts,
        body: body_of(content),
    }
}

/// The header: mark, kind, label and facts, joined like a tool row.
fn header(row: &BackgroundRow, theme: &Theme, width: usize) -> Line {
    let (mark, color) = match row.outcome {
        BackgroundOutcome::Done => ("\u{2713}", ThemeColor::Success),
        BackgroundOutcome::Failed => ("\u{2717}", ThemeColor::Error),
        BackgroundOutcome::Stopped => ("\u{2717}", ThemeColor::Warning),
        BackgroundOutcome::Update => ("\u{2022}", ThemeColor::Muted),
    };
    let dim = theme.fg_style(ThemeColor::Dim);
    let separator = || Span::styled(" \u{b7} ".to_string(), dim);
    let mut line: Line = vec![
        Span::raw(" "),
        Span::styled(mark.to_string(), theme.fg_style(color)),
        Span::raw(" "),
        Span::styled(
            row.kind.label().to_string(),
            theme.fg_style(ThemeColor::Muted),
        ),
    ];
    if !row.label.is_empty() {
        line.push(separator());
        line.push(Span::styled(row.label.clone(), dim));
    }
    for fact in &row.facts {
        line.push(separator());
        let style = match row.outcome {
            BackgroundOutcome::Failed => theme.fg_style(ThemeColor::Error),
            _ => theme.fg_style(ThemeColor::Muted),
        };
        line.push(Span::styled(fact.clone(), style));
    }
    truncate_line(&line, width, "\u{2026}")
}

/// The row: a blank line first when `leading`, the header, and the body
/// under the branch gutter when tool output is expanded.
pub(crate) fn render(
    row: &BackgroundRow,
    detail: Detail,
    theme: &Theme,
    width: usize,
    leading: bool,
) -> Vec<Line> {
    let mut out = Vec::new();
    if leading {
        out.push(spacer());
    }
    out.push(header(row, theme, width));
    if detail.tool_output_expanded() && !row.body.is_empty() {
        let mut body =
            crate::branch::branch_block(&vec![Span::raw(row.body.clone())], theme, width);
        body.iter_mut().for_each(crate::hyperlinks::strip_osc8);
        out.extend(body);
    }
    out
}

/// [`render`]'s row count.
pub(crate) fn row_count(row: &BackgroundRow, detail: Detail, width: usize, leading: bool) -> usize {
    usize::from(leading)
        + 1
        + if detail.tool_output_expanded() && !row.body.is_empty() {
            crate::branch::branch_block_count(&row.body, width)
        } else {
            0
        }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn theme() -> Theme {
        Theme::builtin("prime", crate::theme::ColorMode::TrueColor)
    }

    fn flat(line: &Line) -> String {
        line.iter().map(|span| span.content.as_str()).collect()
    }

    fn header_text(row: &BackgroundRow) -> String {
        flat(&render(row, Detail::Overview, &theme(), 120, false)[0])
    }

    #[test]
    fn a_shell_job_reads_like_a_tool_row() {
        let ok = bash_row(
            "[bash-done pid:7 exit:0]\n\nCommand: \"make\"",
            &json!({"pid": 7, "command": "make\nmake install", "exitCode": 0, "durationMs": 192_000}),
        );
        assert_eq!(header_text(&ok), " \u{2713} bash \u{b7} make \u{b7} 3m 12s");
        assert_eq!(ok.body, "Command: \"make\"");
        let failed = bash_row(
            "",
            &json!({"pid": 7, "command": "make", "exitCode": 2, "durationMs": 850}),
        );
        assert_eq!(failed.outcome, BackgroundOutcome::Failed);
        assert_eq!(
            header_text(&failed),
            " \u{2717} bash \u{b7} make \u{b7} exit 2 \u{b7} 850ms"
        );
        // A process ended by a signal is stopped, not failed.
        let killed = bash_row(
            "",
            &json!({"pid": 7, "command": "until done", "exitCode": -15}),
        );
        assert_eq!(killed.outcome, BackgroundOutcome::Stopped);
        assert_eq!(
            header_text(&killed),
            " \u{2717} bash \u{b7} until done \u{b7} SIGTERM"
        );
    }

    #[test]
    fn a_background_cell_names_its_code_and_run_time() {
        let row = cell_row(
            "[cell-done c7 ok] the background cell finished after 115.0s\n\nOutput:\n```\nbuilt\n```",
            &json!({"cellId": "c7", "status": "ok", "durationMs": 115_000, "code": "r = await bash('make')"}),
        );
        assert_eq!(
            header_text(&row),
            " \u{2713} python \u{b7} r = await bash('make') \u{b7} 1m 55s"
        );
        assert!(row.body.starts_with("Output:"), "{}", row.body);
        let cancelled = cell_row(
            "",
            &json!({"status": "error", "stopped": true, "durationMs": 2_000}),
        );
        assert_eq!(
            header_text(&cancelled),
            " \u{2717} python \u{b7} background cell \u{b7} cancelled \u{b7} 2.0s"
        );
        assert_eq!(
            cell_row("", &json!({"status": "error"})).outcome,
            BackgroundOutcome::Failed
        );
    }

    #[test]
    fn a_monitor_batch_is_an_update_until_it_ends() {
        let batch = monitor_row("", &json!({"description": "tail log", "lines": ["a", "b"]}));
        assert_eq!(
            header_text(&batch),
            " \u{2022} monitor \u{b7} tail log \u{b7} 2 lines"
        );
        let ended = monitor_row(
            "",
            &json!({"description": "tail log", "lines": [], "end": {"reason": "exited", "exitCode": 1}}),
        );
        assert_eq!(ended.outcome, BackgroundOutcome::Failed);
        assert_eq!(
            header_text(&ended),
            " \u{2717} monitor \u{b7} tail log \u{b7} exited 1"
        );
    }

    #[test]
    fn the_body_shows_only_when_expanded() {
        let row = bash_row(
            "[bash-done pid:7 exit:0]\n\nOutput: none",
            &json!({"command": "ls", "exitCode": 0}),
        );
        assert_eq!(render(&row, Detail::Overview, &theme(), 60, true).len(), 2);
        let expanded = render(&row, Detail::All, &theme(), 60, true);
        assert_eq!(expanded.len(), row_count(&row, Detail::All, 60, true));
        assert!(flat(&expanded[2]).contains("Output: none"));
    }
}
