//! The inline menu panel: the ONE menu component every picker and completion surface renders
//! through — the bordered search field, the `›`-marker menu rows with right-aligned trailing
//! segments, the shared truncate/pad budgeting, and the status rows every menu frame shares.

use ratatui::style::Style;

use crate::theme::{Theme, ThemeColor};
use crate::width::{str_width, truncate_line};
use crate::{Line, Span};

const FIELD_PROMPT: &str = "> ";

/// One right-aligned trailing segment of a menu row, muted by default or themed by the surface's
/// status vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MenuSegment<'a> {
    pub text: &'a str,
    pub color: Option<ThemeColor>,
}

impl<'a> MenuSegment<'a> {
    pub fn muted(text: &'a str) -> Self {
        Self { text, color: None }
    }

    pub fn themed(color: ThemeColor, text: &'a str) -> Self {
        Self {
            text,
            color: Some(color),
        }
    }
}

/// Trailing segments are joined with `" · "` and shrink from the front when the row is too narrow.
fn reduce_trailing_segments<'a>(
    segments: &[MenuSegment<'a>],
    budget: usize,
) -> Vec<MenuSegment<'a>> {
    let mut current: Vec<MenuSegment> = segments
        .iter()
        .copied()
        .filter(|segment| !segment.text.is_empty())
        .collect();
    while current.len() > 1 && str_width(&segments_text(&current)) > budget {
        current.remove(0);
    }
    current
}

fn segments_text(segments: &[MenuSegment<'_>]) -> String {
    segments
        .iter()
        .map(|segment| segment.text)
        .collect::<Vec<&str>>()
        .join(" · ")
}

/// Rendered width of a trailing cluster at the given row width, mirroring how the row degrades and
/// truncates it.
pub(crate) fn trailing_width(segments: &[MenuSegment<'_>], width: usize) -> usize {
    let inner_width = width.saturating_sub(2).max(1);
    let budget = inner_width.saturating_sub(5).max(1);
    let reduced = reduce_trailing_segments(segments, budget);
    if reduced.is_empty() {
        return 0;
    }
    str_width(&segments_text(&reduced)).min(budget)
}

/// Render the trailing cluster: segments joined with `" · "`, shrunk from the front and truncated
/// to the row's trailing budget.
pub(crate) fn trailing_spans(
    theme: &Theme,
    segments: &[MenuSegment<'_>],
    inner_width: usize,
) -> Line {
    let budget = inner_width.saturating_sub(5).max(1);
    let reduced = reduce_trailing_segments(segments, budget);
    if reduced.is_empty() {
        return Vec::new();
    }
    let mut line: Line = Vec::with_capacity(reduced.len() * 2);
    for (index, segment) in reduced.iter().enumerate() {
        if index > 0 {
            line.push(theme.fg_span(ThemeColor::Muted, " \u{b7} ".to_string()));
        }
        match segment.color {
            Some(color) => line.push(theme.fg_span(color, segment.text)),
            None => line.push(theme.fg_span(ThemeColor::Muted, segment.text)),
        }
    }
    truncate_line(&line, budget, "\u{2026}")
}

/// One inline menu row: the `›` marker, the primary cell, a filler gap, and the trailing cluster
/// flush to the right edge; selected rows carry the soft selection background.
pub(crate) fn menu_row(
    theme: &Theme,
    width: usize,
    primary: Line,
    trailing: &[MenuSegment<'_>],
    selected: bool,
) -> Line {
    // The trailing cell leaves a two-column gap after the primary cell.
    let inner_width = width.saturating_sub(2).max(1);
    let trailing = trailing_spans(theme, trailing, inner_width);
    let trailing_width = crate::width::spans_width(&trailing);
    let gap = if trailing_width > 0 { 2 } else { 0 };
    let primary_width = inner_width.saturating_sub(trailing_width + gap).max(1);
    let mut primary = primary;
    if selected {
        primary = primary
            .into_iter()
            .map(|mut span| {
                span.style = span.style.add_modifier(ratatui::style::Modifier::BOLD);
                span
            })
            .collect();
    }
    let primary = truncate_line(&primary, primary_width, "\u{2026}");
    let filler_width = inner_width
        .saturating_sub(crate::width::spans_width(&primary))
        .saturating_sub(trailing_width);
    let mut row: Line = Vec::with_capacity(primary.len() + trailing.len() + 4);
    row.push(Span::raw(if selected { "\u{203a}" } else { " " }));
    row.push(Span::raw(" "));
    row.extend(primary);
    if filler_width > 0 {
        row.push(Span::raw(" ".repeat(filler_width)));
    }
    row.extend(trailing);
    finish_menu_row(theme, &row, width, selected)
}

/// The shared row finish: truncate to the width, pad so the selection band spans the row, and patch
/// the soft selection background.
fn finish_menu_row(theme: &Theme, row: &Line, width: usize, selected: bool) -> Line {
    let mut row = truncate_line(row, width, "");
    let used = crate::width::spans_width(&row);
    if used < width {
        row.push(Span::raw(" ".repeat(width - used)));
    }
    if selected {
        let style = theme.soft_selection_style();
        row = row
            .into_iter()
            .map(|mut span| {
                span.style = span.style.patch(style);
                span
            })
            .collect();
    }
    row
}

/// One plain-text cell truncated and padded to its column budget by display width: wide glyphs
/// never overflow into the next column; no ellipsis — the tables stay aligned.
pub(crate) fn plain_cell(text: &str, width: usize) -> String {
    crate::width::pad_cell(text, width)
}

/// Non-newline control characters become spaces, so ANSI/OSC sequences in daemon- or
/// process-supplied text can never execute terminal control operations; newlines stay for the
/// wraps.
pub(crate) fn scrub_controls(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect::<String>()
}

/// The status-dot vocabulary (operator directive 2026-09-23, TS `subagent-summary-line`'s counts
/// box): the filled circle rides the live states, the half circle the waiting ones, the open circle
/// the dead ones; the surface's word rides beside the glyph.
pub(crate) fn status_dot(status: &str) -> (&'static str, ThemeColor) {
    match status {
        "running" | "active" => ("\u{25cf}", ThemeColor::Success),
        "idle" | "paused" => ("\u{25d0}", ThemeColor::Warning),
        _ => ("\u{25cb}", ThemeColor::Dim),
    }
}

pub(crate) const HUG_TRAILING: usize = 6;

pub(crate) const MIN_HUG_WIDTH: usize = 30;

/// The selected row's wash width: the content plus a little trailing pad,
/// floored at [`MIN_HUG_WIDTH`] and capped at the pane width.
pub(crate) fn hug_width(content_width: usize, width: usize) -> usize {
    (content_width + HUG_TRAILING).max(MIN_HUG_WIDTH).min(width)
}

/// One hug row: the content truncated to the pane, the selected row padded to its band width and
/// painted over the hug only with the style the CALLER passes — the activity surfaces pass the ONE
/// shared selection style (operator's 2026-09-28 consistency rule).
pub(crate) fn hug_row(
    row: &Line,
    content_width: usize,
    selected: bool,
    width: usize,
    style: Style,
) -> Line {
    let mut row = truncate_line(row, width, "");
    if !selected {
        return row;
    }
    let used = crate::width::spans_width(&row);
    let hug = hug_width(content_width, width);
    if used < hug {
        row.push(Span::raw(" ".repeat(hug - used)));
    }
    row.into_iter()
        .map(|mut span| {
            span.style = span.style.patch(style);
            span
        })
        .collect()
}

/// The selected row's wash spans the full frame width (the agents-view treatment, the operator's
/// 2026-09-24 "table fills the width" ruling). The full-width mirror of [`hug_row`]: the selected
/// row pads to the frame width and paints the CALLER's style.
pub(crate) fn fill_row(row: &Line, selected: bool, width: usize, style: Style) -> Line {
    let mut row = truncate_line(row, width, "");
    if !selected {
        return row;
    }
    let used = crate::width::spans_width(&row);
    if used < width {
        row.push(Span::raw(" ".repeat(width - used)));
    }
    row.into_iter()
        .map(|mut span| {
            span.style = span.style.patch(style);
            span
        })
        .collect()
}

/// The full-width horizontal rule: the subtle border grammar every menu bar carries.
pub(crate) fn rule_row(theme: &Theme, width: usize) -> Line {
    vec![theme.fg_span(ThemeColor::BorderMuted, "\u{2500}".repeat(width.max(1)))]
}

/// The inline search field: a full-width border rule, the field row, a border rule; an empty field
/// shows the dim placeholder with the caret on its first cell when focused.
pub(crate) fn search_field_lines(
    theme: &Theme,
    width: usize,
    value: &str,
    cursor: usize,
    focused: bool,
    placeholder: &str,
) -> Vec<Line> {
    let field = render_input_field(theme, width, value, cursor, focused, placeholder);
    vec![rule_row(theme, width), field, rule_row(theme, width)]
}

fn render_input_field(
    theme: &Theme,
    width: usize,
    value: &str,
    cursor: usize,
    focused: bool,
    placeholder: &str,
) -> Line {
    let input_width = width.saturating_sub(2).max(1);
    let mut line: Line = vec![Span::raw(" "), Span::raw(FIELD_PROMPT)];
    if value.is_empty() {
        if focused {
            // The empty input renders its caret (a reversed space) with the dim
            // placeholder trailing it, so the field keeps the rows' left edge.
            line.push(Span::styled(
                " ".to_string(),
                ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::REVERSED),
            ));
            line.push(theme.fg_span(ThemeColor::Dim, placeholder));
        } else {
            line.push(theme.fg_span(ThemeColor::Dim, placeholder));
        }
    } else {
        line.extend(input_render(theme, input_width, value, cursor, focused));
    }
    let mut line = truncate_line(&line, width, "");
    let used = crate::width::spans_width(&line);
    if used < width {
        line.push(Span::raw(" ".repeat(width - used)));
    }
    line
}

/// The login dialog's paste field (inline + plain, the `> ` prompt kept): one full-width row with
/// the prompt, no enclosing rules — the rules read as clutter inside the login panel.
pub(crate) fn login_field_row(
    theme: &Theme,
    width: usize,
    value: &str,
    cursor: usize,
    focused: bool,
    placeholder: &str,
) -> Line {
    render_input_field(theme, width, value, cursor, focused, placeholder)
}

/// The prompt-less field row (no `> ` prompt — the onboarding picker marks selection with its own
/// caret): one full-width line for surfaces that own their selection language.
pub(crate) fn search_field_plain_row(
    theme: &Theme,
    width: usize,
    value: &str,
    cursor: usize,
    focused: bool,
    placeholder: &str,
) -> Line {
    let input_width = width.saturating_sub(2).max(1);
    let mut line: Line = vec![Span::raw(" ")];
    if value.is_empty() {
        // The caret sits on the first placeholder character, so the field keeps the text's left
        // edge.
        let mut characters = placeholder.chars();
        match characters.next() {
            Some(first) if focused => {
                line.push(Span::styled(
                    first.to_string(),
                    ratatui::style::Style::default()
                        .add_modifier(ratatui::style::Modifier::REVERSED),
                ));
                line.push(theme.fg_span(ThemeColor::Dim, characters.as_str()));
            }
            _ => line.push(theme.fg_span(ThemeColor::Dim, placeholder)),
        }
    } else {
        line.extend(input_render(theme, input_width, value, cursor, focused));
    }
    let mut line = truncate_line(&line, width, "");
    let used = crate::width::spans_width(&line);
    if used < width {
        line.push(Span::raw(" ".repeat(width - used)));
    }
    line
}

/// One input render (TS `Input.render`): the visible slice of the value with
/// the caret (a reversed cell) at the cursor. Callers draw the prompt.
pub(crate) fn input_render(
    theme: &Theme,
    width: usize,
    value: &str,
    cursor: usize,
    focused: bool,
) -> Line {
    let _ = theme;
    let available_width = width.saturating_sub(FIELD_PROMPT.len());
    if available_width == 0 {
        return vec![Span::raw(FIELD_PROMPT)];
    }
    let cursor = cursor.min(value.chars().count());
    let total_width = str_width(value);
    let (visible, cursor_display) = if total_width < available_width {
        (value.to_string(), cursor)
    } else {
        let scroll_width = if cursor == value.chars().count() {
            available_width.saturating_sub(1)
        } else {
            available_width
        };
        let cursor_col = str_width(&value.chars().take(cursor).collect::<String>());
        let start_col = if cursor_col < scroll_width / 2 {
            0
        } else if cursor_col > total_width.saturating_sub(scroll_width / 2) {
            total_width.saturating_sub(scroll_width)
        } else {
            cursor_col.saturating_sub(scroll_width / 2)
        };
        scroll_window(value, start_col, scroll_width, cursor_col)
    };
    let chars: Vec<char> = visible.chars().collect();
    let before: String = chars[..cursor_display.min(chars.len())].iter().collect();
    let at = chars.get(cursor_display).copied().unwrap_or(' ');
    let after: String = if cursor_display < chars.len() {
        chars[cursor_display + 1..].iter().collect()
    } else {
        String::new()
    };
    let mut line = vec![Span::raw(before)];
    if focused {
        line.push(Span::styled(
            at.to_string(),
            ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::REVERSED),
        ));
    } else {
        line.push(Span::raw(at.to_string()));
    }
    if !after.is_empty() {
        line.push(Span::raw(after));
    }
    line
}

/// The input's visible window (TS `String.prototype.slice` is column-based): the window starts at
/// the first character reaching the display-column offset — a wide character straddling the left
/// edge renders whole, never split. ASCII content reduces to the plain character slice.
fn scroll_window(
    value: &str,
    start_col: usize,
    width_cols: usize,
    cursor_col: usize,
) -> (String, usize) {
    let mut window = String::new();
    let mut caret = 0usize;
    let mut col = 0usize;
    for character in value.chars() {
        let character_width = str_width(&character.to_string());
        if window.is_empty() {
            if col + character_width <= start_col {
                col += character_width;
                continue;
            }
        } else if col >= start_col + width_cols {
            break;
        }
        if col < cursor_col {
            caret += 1;
        }
        window.push(character);
        col += character_width;
    }
    (window, caret)
}

/// The inline list's visible-row count (one row per item, no list padding,
/// one scroll-indicator row when the window cannot show everything).
pub(crate) fn menu_list_layout(
    viewport_rows: Option<usize>,
    preferred: usize,
    total: usize,
    reserved: usize,
    scroll_rows: usize,
) -> usize {
    let Some(rows) = viewport_rows else {
        return preferred;
    };
    let capacity = |extra: usize| rows.saturating_sub(reserved + extra);
    let without_scroll = capacity(0).min(preferred).max(1);
    let extra = if total > without_scroll {
        scroll_rows
    } else {
        0
    };
    if extra > 0 {
        capacity(extra).min(preferred).max(1)
    } else {
        without_scroll
    }
}

/// The scroll-indicator status row: the selection's position in the full list, ` (n/m)` muted,
/// aligned with the rows' inner column. Like every status row, it truncates to the frame width, so
/// a narrow overlay never spills past its dock.
pub(crate) fn scroll_row(theme: &Theme, width: usize, position: usize, total: usize) -> Line {
    let line = vec![theme.fg_span(ThemeColor::Muted, format!("  ({position}/{total})"))];
    truncate_line(&line, width, "")
}

/// The no-match status row: `  {message}` muted, aligned with the rows'
/// inner column, shown when a filter empties the list.
pub(crate) fn no_match_row(theme: &Theme, width: usize, message: &str) -> Line {
    let line = vec![
        Span::raw("  "),
        theme.fg_span(ThemeColor::Muted, message.to_string()),
    ];
    truncate_line(&line, width, "")
}

/// The key-hint status row: ` {hint}` dim, truncated to the frame width; each surface composes its
/// own hint text.
pub(crate) fn hint_row(theme: &Theme, width: usize, hint: &str) -> Line {
    let line = vec![
        Span::raw(" "),
        theme.fg_span(ThemeColor::Dim, hint.to_string()),
    ];
    truncate_line(&line, width, "")
}

/// One hint segment: the resolved bindings' labels joined with `/` plus the action; an unconfigured
/// binding omits the action.
pub(crate) fn key_hint(
    kb: &crate::keybindings::KeybindingsManager,
    bindings: &[&str],
    action: &str,
) -> Option<String> {
    let labels: Vec<String> = bindings
        .iter()
        .filter_map(|binding| kb.first_key(binding))
        .map(|key| crate::keybindings::format_key_text(&key))
        .collect();
    if labels.is_empty() {
        return None;
    }
    Some(format!("{} {action}", labels.join("/")))
}

/// One detail-block row: the selected item's metadata under the list,
/// truncated to the frame width and padded to the full row.
pub(crate) fn detail_row(theme: &Theme, width: usize, content: &Line) -> Line {
    let _ = theme;
    let mut line = truncate_line(content, width, "\u{2026}");
    let used = crate::width::spans_width(&line);
    if used < width {
        line.push(Span::raw(" ".repeat(width - used)));
    }
    line
}

/// A pane's header block (the bash and heartbeats views): a muted separator rule, then the title
/// row with the status counts trailing flush right, an optional muted subtitle, and a blank line.
pub(crate) fn pane_header_lines(
    theme: &Theme,
    width: usize,
    title: &str,
    counts: &[(ThemeColor, String)],
    subtitle: Option<&str>,
) -> Vec<Line> {
    let mut title_row = vec![
        Span::raw("  "),
        theme.fg_span(ThemeColor::Text, title.to_string()),
    ];
    if !counts.is_empty() {
        let joined_width = counts
            .iter()
            .map(|(_, text)| str_width(text) + 3)
            .sum::<usize>()
            .saturating_sub(3);
        let gap = width
            .saturating_sub(2 + title.chars().count() + 2 + joined_width)
            .max(2);
        title_row.push(Span::raw(" ".repeat(gap)));
        for (index, (color, text)) in counts.iter().enumerate() {
            if index > 0 {
                title_row.push(theme.fg_span(ThemeColor::Muted, " \u{b7} ".to_string()));
            }
            title_row.push(theme.fg_span(*color, text.clone()));
        }
    }
    let mut lines = vec![rule_row(theme, width), truncate_line(&title_row, width, "")];
    if let Some(subtitle) = subtitle
        && !subtitle.is_empty()
    {
        let line = vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Muted, subtitle.to_string()),
        ];
        lines.push(truncate_line(&line, width, ""));
    }
    lines.push(Vec::new());
    lines
}

/// A pane's hint row: `  {hint}` dim, truncated to the frame width.
pub(crate) fn pane_hint_line(theme: &Theme, width: usize, hint: &str) -> Line {
    let line = vec![
        Span::raw("  "),
        theme.fg_span(ThemeColor::Dim, hint.to_string()),
    ];
    truncate_line(&line, width, "")
}

/// A pane's error row: `  Error: {message}` in the error color.
pub(crate) fn pane_error_line(theme: &Theme, width: usize, message: &str) -> Line {
    let line = vec![
        Span::raw("  "),
        theme.fg_span(ThemeColor::Error, format!("Error: {message}")),
    ];
    truncate_line(&line, width, "")
}
