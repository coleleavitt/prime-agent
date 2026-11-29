//! GFM table rendering for the chat markdown (TS `markdown.ts renderTable`): pipe tables with a
//! header row, an alignment/delimiter row, and data rows, sized so every column fits the available
//! width.

use ratatui::style::Style;

use crate::markdown::{MarkdownStyle, render_inline, wrap_spans, wrapped_span_count};
use crate::width::str_width;
use crate::{Line, Span};

/// A parsed pipe table: header cells, data rows (normalized to the header width like marked's
/// `splitCells`), and the raw source lines (the too-narrow fallback re-renders them).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Table {
    pub header: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub raw: Vec<String>,
}

/// Split one table row into cells on unescaped pipes (marked `splitCells`): leading/trailing
/// pipes drop their empty edge cell, cells are trimmed, `\|` unescapes. With `expected`,
/// rows are truncated or padded to the header count.
fn split_cells(row: &str, expected: Option<usize>) -> Vec<String> {
    let mut cells: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut escaped = false;
    for ch in row.chars() {
        match ch {
            '\\' if !escaped => {
                escaped = true;
                cell.push(ch);
            }
            '|' if !escaped => {
                cells.push(std::mem::take(&mut cell));
            }
            _ => {
                escaped = false;
                cell.push(ch);
            }
        }
    }
    cells.push(cell);
    // marked drops the first/last cell only when it trims to empty, i.e. a leading/trailing pipe.
    if cells.len() > 1 && cells[0].trim().is_empty() {
        cells.remove(0);
    }
    if matches!(cells.last(), Some(last) if last.trim().is_empty()) && cells.len() > 1 {
        cells.pop();
    }
    let mut cells: Vec<String> = cells
        .into_iter()
        .map(|c| c.trim().replace("\\|", "|"))
        .collect();
    if let Some(expected) = expected {
        if cells.len() > expected {
            cells.truncate(expected);
        }
        while cells.len() < expected {
            cells.push(String::new());
        }
    }
    cells
}

/// The number of delimiter cells when the line is a table delimiter row: one or more `:?-+:?` cells
/// separated by pipes, and the row must carry a pipe or colon (marked's `tableDelimiter` test keeps
/// plain `---` setext rules out).
fn delimiter_columns(line: &str) -> Option<usize> {
    let trimmed = line.trim();
    if trimmed.is_empty() || !(trimmed.contains('|') || trimmed.contains(':')) {
        return None;
    }
    let body = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let body = body.strip_suffix('|').unwrap_or(body);
    let cells: Vec<&str> = body.split('|').collect();
    let valid = cells.iter().all(|cell| {
        let cell = cell.trim();
        let dashes = cell.trim_matches(':');
        !dashes.is_empty() && dashes.chars().all(|c| c == '-')
    });
    valid.then_some(cells.len())
}

/// True when `header_line` followed by `next_line` starts a table (marked's `table` rule):
/// a non-blank header row whose cell count equals the delimiter row's.
pub(crate) fn is_table_start(header_line: &str, next_line: Option<&&str>) -> bool {
    let Some(next) = next_line else {
        return false;
    };
    let Some(delimiter_cols) = delimiter_columns(next) else {
        return false;
    };
    let header_cols = split_cells(header_line, None).len();
    header_cols == delimiter_cols
}

/// True when a line ends a table body (marked stops rows at blank lines and
/// at other block starts: fences, headings, hr, quotes, lists).
fn ends_table(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    let heading = trimmed.starts_with('#')
        && (trimmed.len() == 1 || trimmed[1..].starts_with(char::is_whitespace));
    trimmed.starts_with("```")
        || heading
        || trimmed.starts_with('>')
        || crate::markdown::is_hr(trimmed)
        || crate::markdown::list_marker(trimmed).is_some()
}

/// Parse a table block starting at `lines[*index]`: consumes the header, delimiter, and
/// body rows, and advances `index` past them.
pub(crate) fn parse_table_block(lines: &[&str], index: &mut usize) -> Table {
    let header = split_cells(lines[*index], None);
    let num_cols = header.len();
    let mut raw = vec![lines[*index].to_string(), lines[*index + 1].to_string()];
    *index += 2;
    let mut rows: Vec<Vec<String>> = Vec::new();
    while *index < lines.len() && !ends_table(lines[*index]) {
        rows.push(split_cells(lines[*index], Some(num_cols)));
        raw.push(lines[*index].to_string());
        *index += 1;
    }
    Table { header, rows, raw }
}

struct TableLayout {
    header_spans: Vec<Line>,
    row_spans: Vec<Vec<Line>>,
    column_widths: Vec<usize>,
}

fn table_layout(
    header: &[String],
    rows: &[Vec<String>],
    width: usize,
    style: &MarkdownStyle,
) -> Option<TableLayout> {
    let num_cols = header.len();
    let border_overhead = 3 * num_cols + 1;
    let available_for_cells = width.saturating_sub(border_overhead);
    if num_cols == 0 || available_for_cells < num_cols {
        return None;
    }
    let max_unbroken_word_width = 30usize;

    // Render each cell's inline content once; measure natural and minimum-word widths from it.
    let header_spans: Vec<Line> = header
        .iter()
        .map(|cell| render_inline(cell, style))
        .collect();
    let mut natural: Vec<usize> = header_spans.iter().map(spans_width).collect();
    let mut min_word: Vec<usize> = header_spans
        .iter()
        .map(|s| longest_word_width(s, max_unbroken_word_width))
        .collect();
    let row_spans: Vec<Vec<Line>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| render_inline(cell, style)).collect())
        .collect();
    for row in &row_spans {
        for (col, spans) in row.iter().enumerate() {
            natural[col] = natural[col].max(spans_width(spans));
            min_word[col] = min_word[col].max(longest_word_width(spans, max_unbroken_word_width));
        }
    }

    // Minimum column widths: the longest unbroken word per column, capped at 30. When the minimums
    // overflow the space available, redistribute proportionally to the words' growth potential.
    let mut min_widths = min_word.clone();
    if min_widths.iter().sum::<usize>() > available_for_cells {
        min_widths = vec![1; num_cols];
        let remaining = available_for_cells.saturating_sub(num_cols);
        if remaining > 0 {
            let total_weight: usize = min_word.iter().copied().map(|w| w.saturating_sub(1)).sum();
            let mut allocated = 0usize;
            for col in 0..num_cols {
                let weight = min_word[col].saturating_sub(1);
                let growth = (weight * remaining).checked_div(total_weight).unwrap_or(0);
                min_widths[col] += growth;
                allocated += growth;
            }
            let mut leftover = remaining.saturating_sub(allocated);
            let mut col = 0;
            while leftover > 0 && col < num_cols {
                min_widths[col] += 1;
                leftover -= 1;
                col += 1;
            }
        }
    }
    let min_cells_width: usize = min_widths.iter().sum();

    let total_natural_width = natural.iter().sum::<usize>() + border_overhead;
    let mut column_widths: Vec<usize>;
    if total_natural_width <= width {
        column_widths = natural
            .iter()
            .zip(&min_widths)
            .map(|(&natural, &min)| natural.max(min))
            .collect();
    } else {
        let total_grow_potential: usize = natural
            .iter()
            .zip(&min_widths)
            .map(|(&natural, &min)| natural.saturating_sub(min))
            .sum();
        let extra_width = available_for_cells.saturating_sub(min_cells_width);
        column_widths = min_widths
            .iter()
            .zip(&natural)
            .map(|(&min, &natural)| {
                let delta = natural.saturating_sub(min);
                let grow = (delta * extra_width)
                    .checked_div(total_grow_potential)
                    .unwrap_or(0);
                min + grow
            })
            .collect();
        // Distribute rounding remainder to columns still below natural.
        let mut remaining = available_for_cells.saturating_sub(column_widths.iter().sum::<usize>());
        loop {
            let mut grew = false;
            for col in 0..num_cols {
                if remaining == 0 {
                    break;
                }
                if column_widths[col] < natural[col] {
                    column_widths[col] += 1;
                    remaining -= 1;
                    grew = true;
                }
            }
            if !grew || remaining == 0 {
                break;
            }
        }
    }

    Some(TableLayout {
        header_spans,
        row_spans,
        column_widths,
    })
}

/// Count table rows without constructing wrapped cells, padding, or borders.
pub(crate) fn count_table(
    header: &[String],
    rows: &[Vec<String>],
    raw: &[String],
    width: usize,
    style: &MarkdownStyle,
) -> usize {
    if header.is_empty() {
        return 0;
    }
    let Some(layout) = table_layout(header, rows, width, style) else {
        return raw
            .iter()
            .map(|line| wrapped_span_count(&[Span::raw(line.clone())], width))
            .sum();
    };
    let content_rows: usize = std::iter::once(&layout.header_spans)
        .chain(&layout.row_spans)
        .map(|row| {
            row.iter()
                .zip(&layout.column_widths)
                .map(|(spans, &width)| wrapped_span_count(spans, width.max(1)).max(1))
                .max()
                .unwrap_or(0)
        })
        .sum();
    content_rows + 3 + rows.len().saturating_sub(1)
}

/// Render the table (TS `renderTable`): compute per-column widths from the natural cell widths and
/// the longest unbroken word (capped at 30), wrap cells that overflow their column, pad every cell
/// to the column width. Too small for a stable table: fall back to the raw markdown.
pub(crate) fn render_table(
    header: &[String],
    rows: &[Vec<String>],
    raw: &[String],
    width: usize,
    style: &MarkdownStyle,
    out: &mut Vec<Line>,
) {
    if header.is_empty() {
        return;
    }
    let Some(TableLayout {
        header_spans,
        row_spans,
        column_widths,
    }) = table_layout(header, rows, width, style)
    else {
        // The narrow fallback preserves the raw markdown without styling.
        for raw_line in raw {
            wrap_spans(&[Span::raw(raw_line.clone())], width, out);
        }
        return;
    };

    let dashes = |w: usize| "─".repeat(w);
    let join = |left: char, mid: char, right: char| -> String {
        let inner: Vec<String> = column_widths.iter().map(|&w| dashes(w)).collect();
        format!("{left}─{}─{right}", inner.join(&format!("─{mid}─")))
    };
    out.push(vec![Span::raw(join('┌', '┬', '┐'))]);

    // Header row: TS `renderTable` wraps every header cell in `theme.bold(...)`
    // (padding included); data rows stay unstyled.
    let bold = Style::default().add_modifier(style.bold);
    let header_cells: Vec<Vec<Line>> = header_spans
        .iter()
        .zip(&column_widths)
        .map(|(spans, &width)| wrap_cell(spans, width))
        .collect();
    let header_lines = header_cells.iter().map(Vec::len).max().unwrap_or(0);
    for line_idx in 0..header_lines {
        let mut row: Line = vec![Span::raw("│ ")];
        for (col, cell) in header_cells.iter().enumerate() {
            if col > 0 {
                row.push(Span::raw(" │ "));
            }
            let text = cell.get(line_idx).cloned().unwrap_or_default();
            let pad = column_widths[col].saturating_sub(spans_width(&text));
            row.extend(text.iter().cloned().map(|mut s| {
                s.style = s.style.add_modifier(style.bold);
                s
            }));
            if pad > 0 {
                row.push(Span::styled(" ".repeat(pad), bold));
            }
        }
        row.push(Span::raw(" │"));
        out.push(row);
    }

    let separator = join('├', '┼', '┤');
    out.push(vec![Span::raw(separator.clone())]);

    for (row_idx, row) in row_spans.iter().enumerate() {
        let cells: Vec<Vec<Line>> = row
            .iter()
            .zip(&column_widths)
            .map(|(spans, &width)| wrap_cell(spans, width))
            .collect();
        let row_lines = cells.iter().map(Vec::len).max().unwrap_or(0);
        for line_idx in 0..row_lines {
            let mut row_line: Line = vec![Span::raw("│ ")];
            for (col, cell) in cells.iter().enumerate() {
                if col > 0 {
                    row_line.push(Span::raw(" │ "));
                }
                let text = cell.get(line_idx).cloned().unwrap_or_default();
                let pad = column_widths[col].saturating_sub(spans_width(&text));
                row_line.extend(text);
                if pad > 0 {
                    row_line.push(Span::raw(" ".repeat(pad)));
                }
            }
            row_line.push(Span::raw(" │"));
            out.push(row_line);
        }
        if row_idx + 1 < row_spans.len() {
            out.push(vec![Span::raw(separator.clone())]);
        }
    }

    out.push(vec![Span::raw(join('└', '┴', '┘'))]);
}

/// Wrap a cell's spans to its column width (TS `wrapCellText`, which
/// delegates to the ANSI-aware wrapTextWithAnsi).
fn wrap_cell(spans: &Line, width: usize) -> Vec<Line> {
    let mut wrapped: Vec<Line> = Vec::new();
    wrap_spans(spans, width.max(1), &mut wrapped);
    if wrapped.is_empty() {
        wrapped.push(Vec::new());
    }
    wrapped
}

/// The visible width of one line of spans.
fn spans_width(spans: &Line) -> usize {
    spans.iter().map(|s| str_width(&s.content)).sum()
}

/// The longest word width in rendered spans, capped (TS `getLongestWordWidth`: words split
/// on whitespace across the whole cell text; escape sequences measure zero width).
fn longest_word_width(spans: &Line, max_width: usize) -> usize {
    let text: String = spans.iter().map(|s| s.content.as_str()).collect();
    let mut longest = 0usize;
    for word in text.split_whitespace() {
        longest = longest.max(str_width(word));
    }
    longest.min(max_width).max(1)
}
