//! The branch row grammar for expanded content: the first content row of an expansion
//! hangs off its event's header row on a dim `\u{2570}\u{2500} ` gutter, and every following
//! row sits at the four-column continuation indent. One sanctioned divergence from the
//! TS `guttered` layout: the gutter hangs off the first non-blank row, not row 0.

use crate::{Line, Span};

/// The branch gutter: a dim `\u{2570}\u{2500} ` on the first content row
/// hanging off the event's header row.
pub(crate) const BRANCH_GUTTER: &str = "\u{2570}\u{2500} ";

/// The continuation indent: three plain spaces (the gutter's width) on
/// every row after the first.
pub(crate) const BRANCH_CONTINUATION: &str = "   ";

/// The full continuation prefix: four plain spaces a continuation row
/// (or a full-width diff block) starts its content at.
pub(crate) const BRANCH_INDENT: &str = "    ";

/// The content width under the branch: the full width minus the one-column
/// chat margin and the three-column gutter.
pub(crate) fn branch_content_width(width: usize) -> usize {
    width.saturating_sub(4).max(1)
}

/// Prefix already-wrapped rows with the branch grammar: the first row
/// that carries content gets the dim gutter, every other row the
/// continuation indent, both after the one-column chat margin.
pub(crate) fn branch_rows(lines: Vec<Line>, theme: &crate::theme::Theme) -> Vec<Line> {
    let dim = theme.fg_style(crate::theme::ThemeColor::Dim);
    // `render_markdown` can emit leading empty rows, so the gutter must hang off the
    // first row that carries content, not the vector's first row.
    let mut first_content = true;
    lines
        .into_iter()
        .map(|mut line| {
            let use_gutter =
                first_content && line.iter().any(|span| !span.content.trim().is_empty());
            if use_gutter {
                first_content = false;
            }
            let mut row: Line = vec![Span::raw(" ")];
            if use_gutter {
                row.push(Span::styled(BRANCH_GUTTER.to_string(), dim));
            } else {
                row.push(Span::raw(BRANCH_CONTINUATION.to_string()));
            }
            row.append(&mut line);
            row
        })
        .collect()
}

/// Split a line on embedded newlines, keeping each piece's span styles (a
/// newline inside a span ends the current row; the next piece starts a new
/// one).
pub(crate) fn split_line_on_newlines(line: &Line) -> Vec<Line> {
    let mut rows: Vec<Line> = Vec::new();
    let mut current: Line = Vec::new();
    for span in line {
        let mut pieces = span.content.as_str().split('\n');
        let first = pieces.next().unwrap_or_default();
        current.push(Span::styled(first.to_string(), span.style));
        for piece in pieces {
            rows.push(std::mem::take(&mut current));
            current.push(Span::styled(piece.to_string(), span.style));
        }
    }
    rows.push(current);
    rows
}

/// One branch-indented block over pre-styled spans: empty content renders nothing;
/// otherwise each newline-joined source line wraps at the branch content width, the
/// first rendered content row carries the dim gutter, the rest the continuation indent.
pub(crate) fn branch_block(line: &Line, theme: &crate::theme::Theme, width: usize) -> Vec<Line> {
    let flat: String = line.iter().map(|span| span.content.as_str()).collect();
    if flat.trim().is_empty() {
        return Vec::new();
    }
    let content_width = branch_content_width(width);
    let mut wrapped: Vec<Line> = Vec::new();
    for source in split_line_on_newlines(line) {
        wrapped.extend(crate::width::wrap_line(&source, content_width));
    }
    branch_rows(wrapped, theme)
        .into_iter()
        .map(|row| crate::width::truncate_line(&row, width, ""))
        .collect()
}

/// The row count of [`branch_block`]: the emptiness gate plus the wrapped row count
/// at the branch content width (newlines split like the paint path).
pub(crate) fn branch_block_count(text: &str, width: usize) -> usize {
    if text.trim().is_empty() {
        return 0;
    }
    crate::width::wrapped_text_count(text, branch_content_width(width))
}

/// Markdown under the branch: `text` renders at the branch content width, the rows
/// take the branch grammar (gutter on the first non-blank row), and every row clips
/// to the full width.
pub(crate) fn branch_markdown(
    text: &str,
    style: &crate::markdown::MarkdownStyle,
    theme: &crate::theme::Theme,
    width: usize,
) -> Vec<Line> {
    branch_rows(
        crate::markdown::render_markdown(text, branch_content_width(width), style),
        theme,
    )
    .into_iter()
    .map(|row| crate::width::truncate_line(&row, width, ""))
    .collect()
}

/// The row count of [`branch_markdown`].
pub(crate) fn branch_markdown_count(
    text: &str,
    style: &crate::markdown::MarkdownStyle,
    width: usize,
) -> usize {
    crate::markdown::markdown_row_count(text, branch_content_width(width), style)
}
