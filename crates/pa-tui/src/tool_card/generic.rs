//! Generic tool-panel rendering and count-only geometry share one preview traversal.

use super::ToolCallCard;
use super::layout::{RowOutput, panel_content_width};
use crate::chat::Detail;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

#[must_use]
pub fn render(
    card: &ToolCallCard,
    frame: usize,
    detail: Detail,
    theme: &Theme,
    width: usize,
    show_images: bool,
) -> Vec<Line> {
    let mut out = RowOutput::paint();
    traverse(card, detail, theme, width, show_images, &mut out);
    out.panel(card, frame, theme, width);
    out.into_lines()
}

pub(crate) fn count(
    card: &ToolCallCard,
    frame: usize,
    detail: Detail,
    theme: &Theme,
    width: usize,
    show_images: bool,
) -> usize {
    let mut out = RowOutput::count();
    traverse(card, detail, theme, width, show_images, &mut out);
    out.panel(card, frame, theme, width);
    out.len()
}

fn traverse(
    card: &ToolCallCard,
    detail: Detail,
    theme: &Theme,
    width: usize,
    show_images: bool,
    out: &mut RowOutput,
) {
    let content_width = panel_content_width(width);
    let args = serde_json::to_string_pretty(&card.args).unwrap_or_default();
    let output = card.result.as_ref().map(|r| r.text_output(show_images));
    if !args.is_empty() {
        fallback_preview(
            &args,
            detail.tool_output_expanded(),
            theme,
            content_width,
            out,
        );
    }
    if let Some(output) = output.as_deref().filter(|o| !o.is_empty()) {
        if out.len() > 0 {
            out.blank();
        }
        fallback_preview(
            output,
            detail.tool_output_expanded(),
            theme,
            content_width,
            out,
        );
    }
    out.images(card.result.as_ref(), show_images, theme);
    // The live timer (operator feature 2026-10-03): while the call runs,
    // the panel carries the same `Elapsed x.xs` row the bash panel shows,
    // ticking on the loader spinner's repaints. The settled card keeps
    // its exact TS shape — the fallback panel renders no duration row —
    // so the tick retires with the call.
    if super::live_started(card).is_some() {
        super::duration_row(card, theme, content_width, out);
    }
}

/// Preview the first three source lines, not the first three wrapped rows.
fn fallback_preview(
    text: &str,
    expanded: bool,
    theme: &Theme,
    content_width: usize,
    out: &mut RowOutput,
) {
    let tool_output = theme.fg_style(ThemeColor::ToolOutput);
    if expanded {
        out.wrapped_text(text, tool_output, content_width);
        return;
    }
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() <= 3 {
        out.wrapped_text(text, tool_output, content_width);
        return;
    }
    out.wrapped_text(&lines[..3].join("\n"), tool_output, content_width);
    out.push(|| {
        vec![Span::styled(
            format!("\u{2026} {} more lines", lines.len() - 3),
            theme.fg_style(ThemeColor::Dim),
        )]
    });
}
