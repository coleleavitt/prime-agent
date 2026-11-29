//! The `bash` tool-call card: the `$ command` call row, the output
//! (collapsed: the last five visual lines with an `... N earlier lines`
//! hint; expanded: everything), the truncation warning, and the live
//! `Took`/`Elapsed` duration row.

use serde_json::Value;

use super::layout::{RowOutput, panel_content_width};
use super::{ToolCallCard, ToolResultView};
use crate::chat::Detail;
use crate::code_preview::{CodePreviewLanguage, preview_bash_command};
use crate::theme::{Theme, ThemeColor};
use crate::width::{wrap_text, wrapped_text_count};
use crate::{Line, Span};

/// Collapsed preview length in visual lines (TS `BASH_PREVIEW_LINES`).
const BASH_PREVIEW_LINES: usize = 5;

#[must_use]
pub fn render(
    card: &ToolCallCard,
    frame: usize,
    detail: Detail,
    theme: &Theme,
    width: usize,
    show_images: bool,
) -> Vec<Line> {
    let mut rows = RowOutput::paint();
    visit(card, detail, theme, width, &mut rows);
    rows.images(card.result.as_ref(), show_images, theme);
    rows.panel(card, frame, theme, width);
    rows.into_lines()
}

pub(crate) fn count(
    card: &ToolCallCard,
    frame: usize,
    detail: Detail,
    theme: &Theme,
    width: usize,
    show_images: bool,
) -> usize {
    let mut rows = RowOutput::count();
    visit(card, detail, theme, width, &mut rows);
    rows.images(card.result.as_ref(), show_images, theme);
    rows.panel(card, frame, theme, width);
    rows.len()
}

fn visit(card: &ToolCallCard, detail: Detail, theme: &Theme, width: usize, rows: &mut RowOutput) {
    let content_width = panel_content_width(width);
    rows.wrapped_line(&format_bash_call(card, theme), content_width);
    if let Some(result) = &card.result {
        bash_result_rows(
            result,
            detail.tool_output_expanded(),
            theme,
            content_width,
            rows,
        );
    }
    // The live `Took`/`Elapsed` duration row: the shared emitter ticks
    // the running card's elapsed on every repaint (a running call has no
    // result rows yet, so the row is the card's only timing until the
    // streamed output arrives).
    super::duration_row(card, theme, content_width, rows);
}

/// The `$ command` call row (TS `formatBashCall`): dim, with the command
/// preview (a non-bash language prefixes its label) and the timeout suffix.
fn format_bash_call(card: &ToolCallCard, theme: &Theme) -> Line {
    let dim = theme.fg_style(ThemeColor::Dim);
    let error = theme.fg_style(ThemeColor::Error);
    let tool_output = theme.fg_style(ThemeColor::ToolOutput);
    let command = card.args.get("command");
    // `str(value)`: a missing or non-string command is invalid; a null or
    // empty string renders the `...` placeholder.
    let invalid = command.is_some_and(|value| !value.is_string());
    let command = command.and_then(Value::as_str);
    let mut row: Line = vec![Span::styled("$ ".to_string(), dim)];
    if invalid {
        row.push(Span::styled("[invalid arg]".to_string(), error));
    } else if command.unwrap_or_default().is_empty() {
        row.push(Span::styled("...".to_string(), tool_output));
    } else {
        let command = command.unwrap_or_default();
        let preview = preview_bash_command(command);
        let display = if preview.text.is_empty() {
            command.to_string()
        } else {
            match preview.language {
                CodePreviewLanguage::Bash => preview.text,
                CodePreviewLanguage::Python => format!("python: {}", preview.text),
            }
        };
        row.push(Span::styled(display, dim));
    }
    if let Some(timeout) = card.args.get("timeout").and_then(Value::as_f64) {
        row.push(Span::styled(format!(" (timeout {timeout:.0}s)"), dim));
    }
    row
}

/// The result rows (TS `rebuildBashResultRenderComponent`): output rows,
/// the truncation warning, the duration row.
fn bash_result_rows(
    result: &ToolResultView,
    expanded: bool,
    theme: &Theme,
    content_width: usize,
    rows: &mut RowOutput,
) {
    let tool_output = theme.fg_style(ThemeColor::ToolOutput);
    let output = result.text_output(true);
    let output = output.trim();
    if !output.is_empty() {
        rows.blank();
        if expanded {
            for line in output.split('\n') {
                rows.push(|| vec![Span::styled(line.to_string(), tool_output)]);
            }
        } else {
            let total: usize = output
                .split('\n')
                .map(|line| wrapped_text_count(line, content_width).max(1))
                .sum();
            let skipped = total.saturating_sub(BASH_PREVIEW_LINES);
            if skipped > 0 {
                rows.push(|| {
                    vec![Span::styled(
                        format!("... {skipped} earlier lines"),
                        theme.fg_style(ThemeColor::Dim),
                    )]
                });
            }
            if rows.is_counting() {
                rows.add_count(total.min(BASH_PREVIEW_LINES));
            } else {
                let mut remaining = skipped;
                for line in output.split('\n') {
                    let count = wrapped_text_count(line, content_width).max(1);
                    if remaining >= count {
                        remaining -= count;
                        continue;
                    }
                    let wrapped = wrap_text(line, content_width);
                    if wrapped.is_empty() {
                        rows.push(|| vec![Span::styled(String::new(), tool_output)]);
                    } else {
                        for row in wrapped.into_iter().skip(remaining) {
                            rows.push(|| {
                                vec![Span::styled(
                                    row.iter()
                                        .map(|span| span.content.as_str())
                                        .collect::<String>(),
                                    tool_output,
                                )]
                            });
                        }
                    }
                    remaining = 0;
                }
            }
        }
    }
    if let Some(warning) = truncation_warning(result) {
        rows.blank();
        rows.wrapped_text(&warning, theme.fg_style(ThemeColor::Warning), content_width);
    }
}

/// The truncation notice (`[Full output: ... . Truncated: ...]`, warning
/// color) when the engine cut the output or spilled it to a file.
fn truncation_warning(result: &ToolResultView) -> Option<String> {
    let details = result.details.as_object();
    let truncation = details.and_then(|d| d.get("truncation"));
    let full_output_path = details
        .and_then(|d| d.get("fullOutputPath"))
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty());
    let truncated =
        truncation.is_some_and(|t| t.get("truncated").and_then(Value::as_bool).unwrap_or(false));
    if !truncated && full_output_path.is_none() {
        return None;
    }
    let mut warnings: Vec<String> = Vec::new();
    if let Some(path) = full_output_path {
        warnings.push(format!("Full output: {path}"));
    }
    if truncated {
        let truncation = truncation.expect("checked");
        let output_lines = truncation.get("outputLines").and_then(Value::as_u64);
        let total_lines = truncation.get("totalLines").and_then(Value::as_u64);
        let truncated_by_lines = truncation
            .get("truncatedBy")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind == "lines");
        match (output_lines, total_lines) {
            (Some(output), Some(total)) if truncated_by_lines => {
                warnings.push(format!("Truncated: showing {output} of {total} lines"));
            }
            (Some(output), Some(_)) => {
                let max_bytes = truncation
                    .get("maxBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(super::DEFAULT_MAX_BYTES as u64)
                    as usize;
                warnings.push(format!(
                    "Truncated: {output} lines shown ({} limit)",
                    super::format_size(max_bytes)
                ));
            }
            _ => {}
        }
    }
    if warnings.is_empty() {
        return None;
    }
    Some(format!("[{}]", warnings.join(". ")))
}
