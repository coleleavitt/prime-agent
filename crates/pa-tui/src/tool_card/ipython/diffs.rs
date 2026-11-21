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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn theme(mode: ColorMode) -> Theme {
        Theme::builtin("prime", mode)
    }

    /// The expanded diff rows of one edit (the summary line dropped).
    fn rows(path: &str, diff: &str, theme: &Theme, width: usize) -> Vec<Line> {
        let mut out = RowOutput::paint();
        render_diffs(
            &mut out,
            &[json!({ "path": path, "diff": diff })],
            false,
            true,
            theme,
            width,
        );
        let mut count = RowOutput::count();
        render_diffs(
            &mut count,
            &[json!({ "path": path, "diff": diff })],
            false,
            true,
            theme,
            width,
        );
        let RowOutput::Paint(lines) = out else {
            unreachable!("a paint sink")
        };
        assert_eq!(count.len(), lines.len(), "count and paint agree");
        lines.into_iter().skip(1).collect()
    }

    /// The code spans of a row: after the indent and gutter, before the padding.
    fn code_spans(row: &Line) -> Vec<Span> {
        let mut spans = row[2..].to_vec();
        if spans
            .last()
            .is_some_and(|span| span.content.trim().is_empty())
        {
            spans.pop();
        }
        spans
    }

    fn text(spans: &[Span]) -> String {
        spans.iter().map(|span| span.content.as_str()).collect()
    }

    #[test]
    fn known_language_rows_get_syntax_colors_over_the_row_background() {
        let theme = theme(ColorMode::TrueColor);
        let lines = rows(
            "src/lib.rs",
            "-10 let x = 1;\n+10 let x = \"two\"; // note",
            &theme,
            60,
        );
        let added = code_spans(&lines[1]);
        assert_eq!(text(&added), "let x = \"two\"; // note");
        let colors: std::collections::BTreeSet<String> = added
            .iter()
            .filter_map(|span| span.style.fg.map(|fg| format!("{fg:?}")))
            .collect();
        assert!(
            colors.len() >= 3,
            "keyword, string, comment colors: {colors:?}"
        );
        let keyword = theme.fg_style(ThemeColor::SyntaxKeyword).fg;
        assert_eq!(added[0].style.fg, keyword);
        let bg = theme.bg_style(ThemeBg::ToolDiffAddedBg).bg;
        assert!(lines[1].iter().skip(1).all(|span| span.style.bg == bg));
        let removed_bg = theme.bg_style(ThemeBg::ToolDiffRemovedBg).bg;
        assert!(
            lines[0]
                .iter()
                .skip(1)
                .all(|span| span.style.bg == removed_bg)
        );
        // The gutter keeps its marker color.
        assert_eq!(
            lines[1][1].style,
            theme
                .fg_style(ThemeColor::ToolDiffAdded)
                .patch(theme.bg_style(ThemeBg::ToolDiffAddedBg))
        );
    }

    #[test]
    fn unknown_language_rows_render_in_the_single_code_color() {
        let theme = theme(ColorMode::TrueColor);
        let width = 20;
        let lines = rows("notes.txt", "+3 let x = 1;\n    ...", &theme, width);
        let bg = theme.bg_style(ThemeBg::ToolDiffAddedBg);
        let panel = theme.bg_style(ThemeBg::ToolPanelBg);
        let code = theme.fg_style(ThemeColor::MdCodeBlock);
        assert_eq!(
            lines,
            vec![
                vec![
                    Span::raw(" "),
                    Span::styled(" 3 + ", theme.fg_style(ThemeColor::ToolDiffAdded).patch(bg)),
                    Span::styled("let x = 1;", code.patch(bg)),
                    Span::styled(" ".repeat(width - 1 - 5 - 10), bg),
                ],
                vec![
                    Span::raw(" "),
                    Span::styled(
                        "      ",
                        theme.fg_style(ThemeColor::ToolDiffContext).patch(panel)
                    ),
                    Span::styled("...", code.patch(panel)),
                    Span::styled(" ".repeat(width - 1 - 6 - 3), panel),
                ],
            ]
        );
    }

    #[test]
    fn a_block_comment_opened_on_a_context_row_colors_the_following_rows() {
        let theme = theme(ColorMode::TrueColor);
        let comment = theme.fg_style(ThemeColor::SyntaxComment).fg;
        let lines = rows(
            "main.c",
            " 1 int a; /* open\n-2 old text\n+2 new text\n 3 close */ int b;",
            &theme,
            60,
        );
        for row in &lines[1..3] {
            let spans = code_spans(row);
            assert!(!spans.is_empty());
            assert!(
                spans.iter().all(|span| span.style.fg == comment),
                "{spans:?}"
            );
        }
        let last = code_spans(&lines[3]);
        assert_eq!(last[0].content, "close */");
        assert_eq!(last[0].style.fg, comment);
        assert!(last.iter().any(|span| span.style.fg != comment));
    }

    #[test]
    fn the_old_and_new_sides_highlight_as_separate_streams() {
        let theme = theme(ColorMode::TrueColor);
        let comment = theme.fg_style(ThemeColor::SyntaxComment).fg;
        // The comment opens only on the new side; the removed row after it is code.
        let lines = rows("a.ts", "+1 /* new\n-1 const x = 1;\n 2 */", &theme, 60);
        let removed = code_spans(&lines[1]);
        assert_eq!(removed[0].content, "const");
        assert_eq!(
            removed[0].style.fg,
            theme.fg_style(ThemeColor::SyntaxKeyword).fg
        );
        assert!(
            code_spans(&lines[2])
                .iter()
                .all(|span| span.style.fg == comment)
        );
    }

    #[test]
    fn a_skip_row_ends_the_hunk() {
        let theme = theme(ColorMode::TrueColor);
        let comment = theme.fg_style(ThemeColor::SyntaxComment).fg;
        let lines = rows("a.rs", " 1 /* open\n    ...\n 9 let y = 2;", &theme, 60);
        let after = code_spans(&lines[2]);
        assert_eq!(after[0].content, "let");
        assert_ne!(after[0].style.fg, comment);
    }

    #[test]
    fn oversized_hunks_and_256_color_markers_keep_single_colors() {
        let truecolor = theme(ColorMode::TrueColor);
        let code = truecolor.fg_style(ThemeColor::MdCodeBlock).fg;
        let long = format!("+1 let s = \"{}\";", "x".repeat(MAX_LINE_BYTES));
        let lines = rows("a.rs", &long, &truecolor, 40);
        assert!(
            lines
                .iter()
                .flat_map(|row| row[2..].iter())
                .all(|span| { span.content.trim().is_empty() || span.style.fg == code })
        );

        let limited = theme(ColorMode::Color256);
        let lines = rows("a.rs", "+1 let x = 1;\n 2 let y = 2;", &limited, 40);
        let added = code_spans(&lines[0]);
        assert_eq!(
            added,
            vec![Span::styled(
                "let x = 1;",
                limited
                    .fg_style(ThemeColor::ToolDiffAdded)
                    .patch(limited.bg_style(ThemeBg::ToolPanelBg))
            )]
        );
        // Context rows still get syntax colors.
        let context = code_spans(&lines[1]);
        assert_eq!(
            context[0].style.fg,
            limited.fg_style(ThemeColor::SyntaxKeyword).fg
        );
    }
}
