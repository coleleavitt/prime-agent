//! Edit diffs in the cell card: one `╰─ <path> +N -M` summary line per edited file, always
//! shown (`+N -M (bash)` for a file a `bash()` command changed, and one `… and N more files
//! changed` row for the command's files not listed), and the numbered diff rows when edit
//! diffs are expanded. Each `details.diffs` entry
//! carries pa-core's edit-tool diff text, so the card only splits it into rows.
//!
//! Syntax colors (Codex's `diff_render`): when a highlighter knows the file's language
//! (picked from the path), each hunk -- a run of numbered rows between `...` skip rows -- is
//! highlighted as two text streams, the old file (context and removed rows) and the new file
//! (context and added rows), so a block comment or multi-line string opened on one row colors
//! the rows after it and neither side's state leaks into the other. Context rows take the new
//! stream's colors. The row backgrounds and gutters stay as they are; rows that carry a
//! single marker color instead of a background (256-color terminals' added and removed rows)
//! keep it. Unknown languages and hunks past [`MAX_HUNK_BYTES`] / [`MAX_HUNK_ROWS`] /
//! [`MAX_LINE_BYTES`] keep the single code color. The card's rows are cached by the view
//! while the card is settled, so this runs once per card layout, not per frame.

use super::{Line, RowOutput, Span, Theme, ThemeColor, Value};
use crate::theme::{ColorMode, ThemeBg};
use crate::tool_card::highlight::{Language, SyntaxPalette};
use crate::width::{
    line_width,
    str_width,
    truncate_line,
    truncate_to_width,
    wrap_line,
    wrapped_line_count,
};

const SUMMARY_PREFIX: &str = "    \u{2570}\u{2500} ";
const DIFF_INDENT: &str = " ";
/// The summary line's mark for a change a `bash()` command made.
const BASH_LABEL: &str = " (bash)";
/// The largest hunk stream (bytes of joined row text) that gets syntax colors.
const MAX_HUNK_BYTES: usize = 64 * 1024;
/// The most rows a highlighted hunk may have.
const MAX_HUNK_ROWS: usize = 2_000;
/// A hunk with a longer row (minified code, data) keeps the single code color.
const MAX_LINE_BYTES: usize = 4 * 1024;

/// Edits grouped by path (and source) in first-seen order, after a spacer row when code is
/// shown. A `bash()` command's changes (`source: "bash"`) name their source on the summary
/// line, and the files counted in their `moreFiles` entries close the list in one row.
pub(super) fn render_diffs(
    lines: &mut RowOutput,
    diffs: &[Value],
    has_code: bool,
    expanded: bool,
    theme: &Theme,
    width: usize,
) {
    let mut by_path: Vec<(&str, bool, Vec<&str>)> = Vec::new();
    let mut more_files = 0u64;
    for entry in diffs {
        let bash = entry.get("source").and_then(Value::as_str) == Some("bash");
        if bash && let Some(more) = entry.get("moreFiles").and_then(Value::as_u64) {
            more_files = more_files.saturating_add(more);
        }
        let (Some(path), Some(diff)) = (
            entry.get("path").and_then(Value::as_str),
            entry.get("diff").and_then(Value::as_str),
        ) else {
            continue;
        };
        match by_path
            .iter_mut()
            .find(|(seen, seen_bash, _)| *seen == path && *seen_bash == bash)
        {
            Some((_, _, edits)) => edits.push(diff),
            None => by_path.push((path, bash, vec![diff])),
        }
    }
    if by_path.is_empty() && more_files == 0 {
        return;
    }
    if has_code {
        lines.push(|| vec![Span::raw(" ")]);
    }
    for (path, bash, edits) in &by_path {
        render_file(lines, path, *bash, edits, expanded, theme, width);
    }
    if more_files > 0 {
        lines.push(|| more_files_line(more_files, theme, width));
    }
}

/// `╰─ … and N more files changed`: the bash changes not listed one by one.
fn more_files_line(count: u64, theme: &Theme, width: usize) -> Line {
    let dim = theme.fg_style(ThemeColor::Dim);
    let noun = if count == 1 { "file" } else { "files" };
    let row: Line = vec![
        Span::styled(SUMMARY_PREFIX, dim),
        Span::styled(
            format!("\u{2026} and {count} more {noun} changed"),
            theme.fg_style(ThemeColor::Muted),
        ),
    ];
    truncate_line(&row, width.max(1), "")
}

/// The summary line, then (expanded) each edit's rows with a `⋮` separator between edits.
fn render_file(
    lines: &mut RowOutput,
    path: &str,
    bash: bool,
    edits: &[&str],
    expanded: bool,
    theme: &Theme,
    width: usize,
) {
    let (mut added, mut removed) = (0usize, 0usize);
    for line in edits.iter().flat_map(|diff| diff.split('\n')) {
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    lines.push(|| summary_line(path, added, removed, bash, theme, width));
    if !expanded {
        return;
    }
    let language = Language::from_path(path);
    let indent = if width > 1 { DIFF_INDENT } else { "" };
    let content_width = width.saturating_sub(indent.len()).max(1);
    for (index, diff) in edits.iter().enumerate() {
        if index > 0 {
            lines.push(|| {
                let mut row: Line = vec![Span::raw(indent)];
                row.extend(diff_separator(theme, content_width));
                truncate_line(&row, width, "")
            });
        }
        diff_rows(lines, diff, indent, content_width, language, theme);
    }
}

/// The raw path, truncated with `…` so the counts (and a bash change's ` (bash)` label) stay
/// visible.
fn summary_line(
    path: &str,
    added: usize,
    removed: usize,
    bash: bool,
    theme: &Theme,
    width: usize,
) -> Line {
    let dim = theme.fg_style(ThemeColor::Dim);
    let added = format!("+{added}");
    let removed = format!("-{removed}");
    let label = if bash { BASH_LABEL } else { "" };
    let counts_width = 1 + str_width(&added) + 1 + str_width(&removed) + str_width(label);
    let width = width.max(1);
    let available = width
        .saturating_sub(str_width(SUMMARY_PREFIX) + counts_width)
        .max(1);
    let row: Line = vec![
        Span::styled(SUMMARY_PREFIX, dim),
        Span::styled(
            truncate_to_width(path, available, "\u{2026}"),
            theme.fg_style(ThemeColor::Muted),
        ),
        Span::styled(" ", dim),
        Span::styled(added, theme.fg_style(ThemeColor::ToolDiffAdded)),
        Span::raw(" "),
        Span::styled(removed, theme.fg_style(ThemeColor::ToolDiffRemoved)),
        Span::styled(label, dim),
    ];
    truncate_line(&row, width, "")
}

fn diff_separator(theme: &Theme, width: usize) -> Line {
    let bg = theme.bg_style(ThemeBg::ToolPanelBg);
    let marker = " \u{22ee}";
    vec![
        Span::styled(
            marker,
            theme.fg_style(ThemeColor::ToolDiffContext).patch(bg),
        ),
        Span::styled(" ".repeat(width.saturating_sub(str_width(marker))), bg),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Added,
    Removed,
    Context,
}

/// One diff line: kind, gutter, the text (tabs expanded), and whether it carries a line
/// number (skip rows and unparsed lines do not, and end a hunk).
struct DiffRow {
    kind: RowKind,
    gutter: String,
    text: String,
    numbered: bool,
}

/// Lines have the form `{prefix}{number:>w} {text}`; skip rows put spaces in the number
/// column and `...` as text. Anything else renders whole as context behind a blank gutter.
fn split_row(line: &str) -> DiffRow {
    let (kind, gutter, text, numbered) =
        split_numbered(line).unwrap_or((RowKind::Context, " ".to_string(), line, false));
    DiffRow {
        kind,
        gutter,
        text: text.replace('\t', "   "),
        numbered,
    }
}

fn split_numbered(line: &str) -> Option<(RowKind, String, &str, bool)> {
    let kind = match line.bytes().next()? {
        b'+' => RowKind::Added,
        b'-' => RowKind::Removed,
        b' ' => RowKind::Context,
        _ => return None,
    };
    let (prefix, rest) = line.split_at(1);
    let pad = rest.len() - rest.trim_start_matches(' ').len();
    let digits = rest[pad..].bytes().take_while(u8::is_ascii_digit).count();
    let split = if digits == 0 {
        pad.checked_sub(1)?
    } else {
        pad + digits
    };
    let (number, text) = rest.split_at(split);
    Some((
        kind,
        format!(" {number} {prefix} "),
        text.strip_prefix(' ')?,
        digits > 0,
    ))
}

/// Each row's syntax-colored text, `None` where the row keeps the single code color.
fn highlighted_rows(rows: &[DiffRow], language: Language, theme: &Theme) -> Vec<Option<Line>> {
    let palette = SyntaxPalette::from_theme(theme);
    let mut out: Vec<Option<Line>> = Vec::with_capacity(rows.len());
    let mut start = 0usize;
    while start < rows.len() {
        if !rows[start].numbered {
            out.push(None);
            start += 1;
            continue;
        }
        let end = rows[start..]
            .iter()
            .position(|row| !row.numbered)
            .map_or(rows.len(), |n| start + n);
        out.extend(highlight_hunk(&rows[start..end], language, &palette));
        start = end;
    }
    out
}

/// One hunk's rows: the old stream colors removed rows, the new stream added and context rows.
fn highlight_hunk(
    hunk: &[DiffRow],
    language: Language,
    palette: &SyntaxPalette,
) -> Vec<Option<Line>> {
    let bytes: usize = hunk.iter().map(|row| row.text.len() + 1).sum();
    if hunk.len() > MAX_HUNK_ROWS
        || bytes > MAX_HUNK_BYTES
        || hunk.iter().any(|row| row.text.len() > MAX_LINE_BYTES)
    {
        return vec![None; hunk.len()];
    }
    let stream = |skip: RowKind| -> Vec<Line> {
        let text = hunk
            .iter()
            .filter(|row| row.kind != skip)
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        language.highlight(&text, palette)
    };
    let mut old = stream(RowKind::Added).into_iter();
    let mut new = stream(RowKind::Removed).into_iter();
    hunk.iter()
        .map(|row| match row.kind {
            RowKind::Removed => old.next(),
            RowKind::Added => new.next(),
            RowKind::Context => {
                old.next();
                new.next()
            }
        })
        .collect()
}

/// Row background, gutter color, and the text color that replaces syntax colors when the
/// terminal lacks truecolor (changed rows are then marked by text color, not background).
fn row_colors(kind: RowKind, truecolor: bool) -> (ThemeBg, ThemeColor, Option<ThemeColor>) {
    let (block, color) = match kind {
        RowKind::Added => (ThemeBg::ToolDiffAddedBg, ThemeColor::ToolDiffAdded),
        RowKind::Removed => (ThemeBg::ToolDiffRemovedBg, ThemeColor::ToolDiffRemoved),
        RowKind::Context => return (ThemeBg::ToolPanelBg, ThemeColor::ToolDiffContext, None),
    };
    if truecolor {
        (block, color, None)
    } else {
        (ThemeBg::ToolPanelBg, color, Some(color))
    }
}

/// Full-width rows: the gutter, then the text wrapped onto blank-gutter continuation rows.
fn diff_rows(
    lines: &mut RowOutput,
    diff: &str,
    indent: &'static str,
    width: usize,
    language: Option<Language>,
    theme: &Theme,
) {
    let truecolor = theme.mode == ColorMode::TrueColor;
    let rows: Vec<DiffRow> = diff.split('\n').map(split_row).collect();
    let mut highlighted = match language {
        Some(language) => highlighted_rows(&rows, language, theme),
        None => Vec::new(),
    }
    .into_iter();
    for DiffRow {
        kind, gutter, text, ..
    } in rows
    {
        let colored = highlighted.next().flatten();
        let (bg, gutter_color, text_color) = row_colors(kind, truecolor);
        let content: Line = match text_color {
            Some(color) => vec![Span::styled(text, theme.fg_style(color))],
            None if text.is_empty() => Vec::new(),
            None => colored.unwrap_or_else(|| {
                vec![Span::styled(text, theme.fg_style(ThemeColor::MdCodeBlock))]
            }),
        };
        let gutter_width = str_width(&gutter);
        let content_width = width.saturating_sub(gutter_width).max(1);
        if lines.is_counting() {
            lines.add_count(wrapped_line_count(&content, content_width).max(1));
            continue;
        }
        let bg = theme.bg_style(bg);
        let mut rows = wrap_line(&content, content_width);
        if rows.is_empty() {
            rows.push(Vec::new());
        }
        for (index, row) in rows.into_iter().enumerate() {
            let lead = if index == 0 {
                Span::styled(gutter.clone(), theme.fg_style(gutter_color).patch(bg))
            } else {
                Span::styled(" ".repeat(gutter_width), bg)
            };
            let mut line: Line = vec![lead];
            line.extend(
                row.into_iter()
                    .map(|span| Span::styled(span.content, span.style.patch(bg))),
            );
            let mut line = truncate_line(&line, width, "");
            let pad = width.saturating_sub(line_width(&line));
            if pad > 0 {
                line.push(Span::styled(" ".repeat(pad), bg));
            }
            lines.push(|| {
                let mut out: Line = vec![Span::raw(indent)];
                out.extend(line);
                out
            });
        }
    }
}
