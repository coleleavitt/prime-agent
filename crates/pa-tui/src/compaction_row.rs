//! Compaction feedback rows: the `◆ Context compacted` transcript row
//! with its collapsed summary, and the live `Compacting context...`
//! loader that replaces the working loader while a compaction runs.

use crate::info_commands::grouped;
use crate::theme::{Theme, ThemeColor};
use crate::width::{str_width, truncate_line, wrap_text};
use crate::{Line, Span};

/// Why a compaction runs (TS `CompactionOutcomeReason` on the wire events).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionReason {
    /// `/compact` (the session-command path).
    Manual,
    /// The model requested compaction at a turn boundary.
    Requested,
    /// Auto-compaction after a context overflow.
    Overflow,
    /// Auto-compaction at the context-usage threshold.
    Threshold,
}

impl CompactionReason {
    /// Parse the wire `reason` field (unknown values fall back to
    /// `manual`).
    #[must_use]
    pub fn parse(reason: &str) -> Self {
        match reason {
            "requested" => CompactionReason::Requested,
            "overflow" => CompactionReason::Overflow,
            "threshold" => CompactionReason::Threshold,
            _ => CompactionReason::Manual,
        }
    }

    /// The loader label: `focus` is the truncated custom instructions,
    /// `cancel_hint` the resolved `app.clear` key text.
    #[must_use]
    pub fn loader_label(self, focus: Option<&str>, cancel_hint: &str) -> String {
        let focus = focus
            .map(|focus| format!(" (focus: {focus})"))
            .unwrap_or_default();
        let label = match self {
            CompactionReason::Manual => format!("Compacting context{focus}..."),
            CompactionReason::Requested => {
                format!("Agent requested compaction, compacting context{focus}...")
            }
            CompactionReason::Overflow => {
                "Context overflow detected, Auto-compacting...".to_string()
            }
            CompactionReason::Threshold => "Auto-compacting...".to_string(),
        };
        format!("{label} ({cancel_hint} to cancel)")
    }
}

/// The live compaction loader (TS `autoCompactionLoader`): owns the status
/// area from `compaction_start` to `compaction_end`.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionState {
    /// Why the compaction runs (the wire event's `reason`).
    pub reason: CompactionReason,
    /// `/compact <instructions>` focus text (truncated for the label).
    pub custom_instructions: Option<String>,
    /// The summary as the compaction model generates it: one `compaction_summary_delta`
    /// append per event, from `compaction_start` to the `compaction_end` that resolves the
    /// block into the durable row. Empty until the first delta arrives.
    pub summary: String,
}

/// The compaction loader rows (both muted): `["", spinner + message]` with the reason
/// text, the custom instructions truncated to 60 columns, and the resolved `app.clear` cancel hint.
#[must_use]
pub fn render_compaction_loader(
    state: &CompactionState,
    frame: usize,
    cancel_hint: &str,
    theme: &Theme,
    width: usize,
) -> Vec<Line> {
    let muted = theme.fg_style(ThemeColor::Muted);
    let spinner = super::chat::LOADER_FRAMES[frame % super::chat::LOADER_FRAMES.len()];
    let focus = state
        .custom_instructions
        .as_deref()
        .filter(|instructions| !instructions.is_empty())
        .map(|instructions| {
            let truncated =
                truncate_line(&vec![Span::raw(instructions.to_string())], 60, "\u{2026}");
            truncated
                .iter()
                .map(|span| span.content.as_str())
                .collect::<String>()
        });
    let label = state.reason.loader_label(focus.as_deref(), cancel_hint);
    let mut row: Line = vec![Span::styled(
        " ".to_string(),
        ratatui::style::Style::default(),
    )];
    row.push(Span::styled(spinner.to_string(), muted));
    // The gap between the spinner and the label is unstyled (TS's row resets the pen
    // between the two muted runs) — a styled space would merge into one SGR run and
    // change the emitted frame.
    row.push(Span::raw(" ".to_string()));
    row.push(Span::styled(label, muted));
    let used: usize = row.iter().map(|span| str_width(&span.content)).sum();
    if used < width {
        row.push(Span::styled(
            " ".repeat(width - used),
            ratatui::style::Style::default(),
        ));
    }
    vec![Vec::new(), row]
}

/// The most wrapped rows the live streamed block renders: the block follows the generation
/// (a scrolling tail of the newest text), so a long summary never outgrows the status area.
pub const STREAM_BLOCK_MAX_ROWS: usize = 8;

/// The live streamed-summary block under the compaction loader: the expanded view (`all`)
/// renders the accumulated text, one `compaction_summary_delta` append at a time, nested on
/// the branch grammar; a settled `compaction_end` clears the block.
pub fn render_compaction_stream(
    state: &CompactionState,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> Vec<Line> {
    if !expanded || state.summary.trim().is_empty() {
        return Vec::new();
    }
    let body = theme.fg_style(ThemeColor::RefinementSummary);
    let content_width = crate::branch::branch_content_width(width);
    // Re-wrapping the whole growing summary on every delta would be quadratic work;
    // wrapping a tail window is exact — a clamped window wraps to at least cap + 1
    // rows, so only the window's first row can be a partial cut, and it scrolls out.
    let window = (STREAM_BLOCK_MAX_ROWS + 1) * (content_width + 1);
    let total_chars = state.summary.chars().count();
    let clamped = total_chars > window;
    let text = if clamped {
        state
            .summary
            .chars()
            .skip(total_chars - window)
            .collect::<String>()
    } else {
        state.summary.clone()
    };
    let wrapped = crate::width::wrap_text(&text, content_width);
    // The marker must reflect dropped CONTENT, not the kept row count: the scalar window
    // bounds Unicode scalars while rows bound display columns, so a combining-mark-heavy
    // suffix can clamp yet wrap to fewer rows than the cap.
    let truncated = clamped || wrapped.len() > STREAM_BLOCK_MAX_ROWS;
    let rows_to_paint = wrapped.len().saturating_sub(STREAM_BLOCK_MAX_ROWS)..;
    let mut painted: Vec<Line> = Vec::new();
    for (offset, line) in wrapped[rows_to_paint].iter().enumerate() {
        let mut row: Line = Vec::new();
        if truncated && offset == 0 {
            // The ellipsis marks the cut on the oldest kept row: its two columns come out
            // of that row's own content, sliced to `content_width - 2` first.
            row.push(Span::styled(
                "\u{2026} ".to_string(),
                theme.fg_style(ThemeColor::Dim),
            ));
            row.extend(crate::width::slice_line_by_column(
                &line
                    .iter()
                    .map(|span| Span::styled(span.content.clone(), body))
                    .collect::<Line>(),
                0,
                content_width.saturating_sub(2),
            ));
        } else {
            row.extend(
                line.iter()
                    .map(|span| Span::styled(span.content.clone(), body)),
            );
        }
        crate::hyperlinks::strip_osc8(&mut row);
        painted.push(row);
    }
    crate::branch::branch_rows(painted, theme)
        .into_iter()
        .map(|row| {
            // The branch prefix alone can outgrow a tiny viewport, so
            // clip before padding (the expanded summary's own rule).
            let row = crate::width::truncate_line(&row, width, "");
            crate::chat::pad_to(row, width, ratatui::style::Style::default())
        })
        .collect()
}

/// The `◆ Context compacted` transcript row: the header, the dim metadata on the header
/// row when expanded, then the summary. Collapsed: the whitespace-collapsed `EventSummary`,
/// capped at two lines. Expanded: the full markdown summary under the branch gutter.
#[must_use]
pub fn render_compaction_summary(
    summary: &str,
    tokens_before: u64,
    custom_instructions: Option<&str>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> Vec<Line> {
    let mut rows = SummaryRows::Paint(Vec::new());
    visit_summary(
        summary,
        tokens_before,
        custom_instructions,
        expanded,
        theme,
        width,
        &mut rows,
    );
    match rows {
        SummaryRows::Paint(output) => output,
        SummaryRows::Count(_) => unreachable!("paint sink"),
    }
}

pub(crate) fn count_compaction_summary(
    summary: &str,
    tokens_before: u64,
    custom_instructions: Option<&str>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> usize {
    let mut rows = SummaryRows::Count(0);
    visit_summary(
        summary,
        tokens_before,
        custom_instructions,
        expanded,
        theme,
        width,
        &mut rows,
    );
    match rows {
        SummaryRows::Count(count) => count,
        SummaryRows::Paint(_) => unreachable!("count sink"),
    }
}

enum SummaryRows {
    Paint(Vec<Line>),
    Count(usize),
}

impl SummaryRows {
    /// The `Text(spans, 1, 0)` header row set: spans wrapped at `width - 2`,
    /// one margin column, padded to the full width with the default style.
    fn header(&mut self, line: &Line, width: usize) {
        match self {
            Self::Paint(output) => {
                output.extend(crate::custom_message::render::text_rows(line, width));
            }
            Self::Count(count) => {
                *count += crate::custom_message::geometry::text_row_count(line, width);
            }
        }
    }
}

fn visit_summary(
    summary: &str,
    tokens_before: u64,
    custom_instructions: Option<&str>,
    expanded: bool,
    theme: &Theme,
    width: usize,
    rows: &mut SummaryRows,
) {
    let header = theme.fg_style(ThemeColor::RefinementHeader);
    let body = theme.fg_style(ThemeColor::RefinementSummary);
    let dim = theme.fg_style(ThemeColor::Dim);
    let summary = if summary.trim().is_empty() {
        "No summary was recorded for this compaction."
    } else {
        summary
    };
    let focus = custom_instructions
        .filter(|instructions| !instructions.is_empty())
        .map(|instructions| format!(" \u{b7} focus: {instructions}"))
        .unwrap_or_default();
    let mut line: Line = vec![Span::styled("\u{25c6} Context compacted", header)];
    if expanded {
        line.push(Span::styled(
            format!(
                " \u{b7} Compacted from {} tokens{focus}",
                grouped(tokens_before)
            ),
            dim,
        ));
    }
    rows.header(&line, width);
    if !expanded {
        let collapsed = summary.split_whitespace().collect::<Vec<_>>().join(" ");
        match rows {
            SummaryRows::Paint(output) => {
                output.extend(collapsed_summary_rows(&collapsed, body, width));
            }
            SummaryRows::Count(count) => {
                *count +=
                    crate::width::wrapped_text_count(&collapsed, width.saturating_sub(1).max(1))
                        .min(2);
            }
        }
        return;
    }
    // The expanded view: the raw summary through the markdown renderer (untrimmed — the
    // final paragraph row keeps its trailing space) under the branch grammar: the first
    // markdown row carries the dim gutter, every row after the matching indent.
    let mut md = crate::markdown::MarkdownStyle::from_theme(theme);
    md.body = body;
    match rows {
        SummaryRows::Count(count) => {
            *count += crate::branch::branch_markdown_count(summary, &md, width);
        }
        SummaryRows::Paint(output) => {
            output.extend(crate::branch::branch_markdown(summary, &md, theme, width));
        }
    }
}

/// The collapsed summary: whitespace collapsed, wrapped at `width - 1`,
/// capped at two lines with the ellipsis on the second.
fn collapsed_summary_rows(summary: &str, style: ratatui::style::Style, width: usize) -> Vec<Line> {
    let content_width = width.saturating_sub(1).max(1);
    let wrapped = wrap_text(summary, content_width);
    let mut lines: Vec<String> = wrapped
        .iter()
        .map(|line| {
            line.iter()
                .map(|span| span.content.as_str())
                .collect::<String>()
        })
        .collect();
    if lines.len() > 2 {
        lines.truncate(2);
        let second = vec![Span::raw(format!("{} \u{2026}", lines[1]))];
        let truncated = truncate_line(&second, content_width, "\u{2026}");
        lines[1] = truncated
            .iter()
            .map(|span| span.content.as_str())
            .collect::<String>();
    }
    lines
        .into_iter()
        .map(|line| {
            crate::chat::pad_to(
                vec![Span::styled(
                    format!(" {}", crate::hyperlinks::strip_osc8_content(&line)),
                    style,
                )],
                width,
                ratatui::style::Style::default(),
            )
        })
        .collect()
}
