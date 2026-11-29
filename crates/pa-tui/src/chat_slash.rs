//! Slash-command chat rows: the durable echo row session commands append
//! (`session_slash_command`): the `/name` token in `accent` and `@path` / `--flag` tokens
//! in `success` / `mdLink`. The outcome rows render in the status-row class instead
//! (operator ruling 2026-09-25: command output is system output, never user text).

use ratatui::style::Style;

use crate::theme::{Theme, ThemeBg};
use crate::width::str_width;
use crate::{Line, Span};

/// `Box(2,1)` content width: 2 columns of padding on each side, matching
/// the user-message block.
fn content_width(width: usize) -> usize {
    width.saturating_sub(4).max(1)
}

/// Every content span carries the block background, so a fg-only styled token cannot
/// open a transparent gap in the block.
fn block_row(spans: Line, bg: Style, width: usize) -> Line {
    let mut row: Line = vec![Span::styled("  ".to_string(), bg)];
    for mut span in spans {
        if let Some(color) = bg.bg {
            span.style = span.style.bg(color);
        }
        row.push(span);
    }
    let used: usize = row.iter().map(|s| str_width(&s.content)).sum();
    row.push(Span::styled(" ".repeat(width.saturating_sub(used)), bg));
    row
}

/// The command echo row: the full typed command, laid out like a user message. The
/// `/name` segment renders in `accent` (the whole text when the row is not a slash
/// command); `@path` and `--flag` tokens highlight in `success` and `mdLink`, a bare
/// `--` only for argument-taking commands; a wrapped token keeps its color on both halves.
#[must_use]
pub fn render_slash_command(text: &str, theme: &Theme, width: usize) -> Vec<Line> {
    let bg = theme.bg_style(ThemeBg::UserMessageBg);
    let paragraphs = source_paragraphs(text, theme);
    let mut rows = vec![vec![Span::styled(" ".repeat(width), bg)]];
    let mut wrapped_any = false;
    for paragraph in &paragraphs {
        for line in crate::width::wrap_line(paragraph, content_width(width)) {
            rows.push(block_row(line, bg, width));
            wrapped_any = true;
        }
    }
    if !wrapped_any {
        rows.push(block_row(Vec::new(), bg, width));
    }
    rows.push(vec![Span::styled(" ".repeat(width), bg)]);
    // Zone markers on the echo block; result rows render unmarked.
    if let Some(first) = rows.first_mut() {
        crate::osc133::mark_start(first);
    }
    if let Some(last) = rows.last_mut() {
        crate::osc133::mark_end(last);
    }
    rows
}

/// Styled source paragraphs shared by rendering and exact row measurement.
fn source_paragraphs(text: &str, theme: &Theme) -> Vec<Line> {
    // The accent and token spans over the typed text, default foreground
    // between them.
    let mut styled: Line = Vec::new();
    let mut offset = 0usize;
    for span in crate::prompt_highlight::slash_command_source_spans(text) {
        if span.start > offset {
            styled.push(Span::raw(crate::prompt_highlight::char_slice(
                text, offset, span.start,
            )));
        }
        styled.push(theme.fg(
            span.color,
            crate::prompt_highlight::char_slice(text, span.start, span.end),
        ));
        offset = span.end;
    }
    let total = text.chars().count();
    if offset < total {
        styled.push(Span::raw(crate::prompt_highlight::char_slice(
            text, offset, total,
        )));
    }
    // Wrap the styled line, splitting on the source newlines.
    let mut paragraphs: Vec<Line> = vec![Vec::new()];
    for span in &styled {
        for (index, part) in span.content.split('\n').enumerate() {
            if index > 0 {
                paragraphs.push(Vec::new());
            }
            if !part.is_empty() {
                paragraphs
                    .last_mut()
                    .expect("paragraph list starts non-empty")
                    .push(Span::styled(part, span.style));
            }
        }
    }
    paragraphs
}

pub(crate) fn slash_command_row_count(text: &str, theme: &Theme, width: usize) -> usize {
    2 + source_paragraphs(text, theme)
        .iter()
        .map(|paragraph| crate::width::wrapped_line_count(paragraph, content_width(width)))
        .sum::<usize>()
        .max(1)
}
