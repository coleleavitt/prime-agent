//! Custom-message row rendering: each component's row geometry and theme
//! colors. The refinement components live in the sibling `refinement`
//! module; compaction outcomes render through the chat status rows.

use ratatui::style::Style;

use super::{
    AGENT_MESSAGE_LABEL,
    AgentMessageDirection,
    AgentMessageRow,
    CustomPanelRow,
    TurnDurationRow,
};
use crate::chat::Detail;
use crate::markdown::MermaidMode;
use crate::theme::{Theme, ThemeColor};
use crate::width::{pad_line, str_width, truncate_line, wrap_line, wrap_text};
use crate::{Line, Span};

pub(crate) fn spacer() -> Line {
    Vec::new()
}

/// The bold `[<name>]` label shared by the skill card and the generic
/// custom panel.
pub(crate) fn custom_message_label(name: &str, theme: &Theme) -> Span {
    Span::styled(
        format!("[{name}]"),
        theme
            .fg_style(ThemeColor::CustomMessageLabel)
            .add_modifier(ratatui::style::Modifier::BOLD),
    )
}

/// A `Text(spans, 1, 0)` row set: content wrapped at `width - 2`, one margin
/// column, padded to the full width with the default style.
pub(crate) fn text_rows(spans: &Line, width: usize) -> Vec<Line> {
    let content_width = width.saturating_sub(2).max(1);
    let flat: String = spans.iter().map(|s| s.content.as_str()).collect();
    if flat.trim().is_empty() {
        return Vec::new();
    }
    wrap_line(spans, content_width)
        .into_iter()
        .map(|wrapped| {
            let mut row: Line = vec![Span::raw(" ")];
            row.extend(wrapped);
            pad_line(row, width)
        })
        .collect()
}

/// The `✉ <label> · <participant>` summary line, with sanctioned divergences from TS:
/// the `✉` mail envelope (Kevin directive 2026-09-24) renders green (operator directive
/// 2026-09-24), and the participant is the viewer-relative arrow plus the counterpart's
/// name (operator directive 2026-09-25).
pub(crate) fn agent_message_summary_line(
    direction: AgentMessageDirection,
    counterpart: &str,
    theme: &Theme,
) -> Line {
    let arrow = match direction {
        AgentMessageDirection::Received => "\u{2193}",
        AgentMessageDirection::Sent | AgentMessageDirection::Queued => "\u{2191}",
    };
    vec![
        Span::styled("\u{2709}".to_string(), theme.fg_style(ThemeColor::Success)),
        Span::raw(" "),
        Span::styled(
            AGENT_MESSAGE_LABEL.to_string(),
            theme.fg_style(ThemeColor::Muted),
        ),
        Span::styled(" \u{b7} ".to_string(), theme.fg_style(ThemeColor::Dim)),
        Span::styled(
            format!("{arrow} {counterpart}"),
            theme.fg_style(ThemeColor::Dim),
        ),
    ]
}

/// The received agent-message rows: a leading blank (spacing-driven), the summary header
/// (no body preview), and the `╰─`-guttered body when expanded.
pub(crate) fn render_agent_message(
    row: &AgentMessageRow,
    detail: Detail,
    theme: &Theme,
    width: usize,
    leading: bool,
    mermaid: MermaidMode,
) -> Vec<Line> {
    let mut out = Vec::new();
    if leading {
        out.push(spacer());
    }
    let header = agent_message_summary_line(row.direction, &row.counterpart, theme);
    out.extend(text_rows(&header, width));
    if detail.tool_output_expanded() {
        out.extend(agent_message_body(&row.message, theme, width, mermaid));
    }
    out
}

/// The body rows of a message with diagrams drawn into it (TS
/// `createMermaidTextRenderer`): prose re-wrapped at the body width, drawn rows as they
/// are, notices in their level's color. `None` when the mode is off or nothing was drawn —
/// the body keeps its plain rendering.
pub(crate) fn agent_body_diagram_rows(
    message: &str,
    theme: &Theme,
    width: usize,
    mermaid: MermaidMode,
) -> Option<Vec<Line>> {
    if !crate::diagram::mode_active(mermaid, false) {
        return None;
    }
    let text_width = super::geometry::agent_body_width(width);
    let segments = crate::diagram::text_segments(message, text_width)?;
    let palette = crate::markdown::MermaidPalette::from_theme(theme);
    let body = theme.fg_style(ThemeColor::CustomMessageText);
    let mut lines: Vec<Line> = Vec::new();
    for segment in segments {
        match segment {
            crate::diagram::TextSegment::Rows(rows) => lines.extend(
                rows.iter()
                    .map(|row| crate::markdown::drawn_spans(row, &palette, |_| body)),
            ),
            crate::diagram::TextSegment::Text(text_lines) => {
                for fragments in text_lines {
                    let line: Line = fragments
                        .into_iter()
                        .map(|(text, level)| {
                            let style = level.map_or(body, |level| {
                                crate::markdown::notice_style(level, &palette)
                            });
                            Span::styled(text, style)
                        })
                        .collect();
                    let wrapped = wrap_line(&line, text_width);
                    if wrapped.is_empty() {
                        lines.push(Vec::new());
                    }
                    lines.extend(wrapped);
                }
            }
        }
    }
    Some(lines)
}

/// Each source line wraps at `width - 4`: the first rendered line carries
/// the `╰─ ` gutter, the rest three spaces, all in `customMessageText` (diagram rows and
/// notices keep their own colors).
pub(crate) fn agent_message_body(
    message: &str,
    theme: &Theme,
    width: usize,
    mermaid: MermaidMode,
) -> Vec<Line> {
    let safe_width = width.max(1);
    let text_width = super::geometry::agent_body_width(width);
    let body = theme.fg_style(ThemeColor::CustomMessageText);
    let lines = agent_body_diagram_rows(message, theme, width, mermaid).unwrap_or_else(|| {
        let mut lines: Vec<Line> = Vec::new();
        for source in message.split('\n') {
            for mut line in wrap_text(source, text_width) {
                crate::hyperlinks::strip_osc8(&mut line);
                lines.push(
                    line.into_iter()
                        .map(|span| Span::styled(span.content, body))
                        .collect(),
                );
            }
        }
        lines
    });
    let mut lines = lines;
    if lines.is_empty() {
        lines.push(Vec::new());
    }
    let dim = theme.fg_style(ThemeColor::Dim);
    lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            // The first rendered line carries the dim `╰─ ` gutter,
            // continuation lines three unstyled spaces.
            let mut row: Line = vec![Span::raw(" ")];
            if index == 0 {
                row.push(Span::styled("\u{2570}\u{2500} ".to_string(), dim));
            } else {
                row.push(Span::raw("   "));
            }
            row.extend(line);
            truncate_line(&row, safe_width, "")
        })
        .collect()
}

/// Plain-text truncate with an explicit ellipsis.
pub(crate) fn truncate_text(text: &str, width: usize, ellipsis: &str) -> String {
    let line: Line = vec![Span::raw(text.to_string())];
    let truncated = truncate_line(&line, width, ellipsis);
    truncated
        .iter()
        .map(|s| s.content.as_str())
        .collect::<String>()
}

/// One `turn_duration` in-stream row, matching Claude Code 2.1.316's
/// `Kf` component (chunk-ah34pb7m.js:36): a dim two-cell gutter icon
/// plus `${verb} for ${duration} \u{00B7} done ${clock}` on a single
/// line. Clock segment is omitted when the host did not supply one.
pub(crate) fn render_turn_duration(
    row: &TurnDurationRow,
    theme: &Theme,
    width: usize,
) -> Vec<Line> {
    // U+273B (HEAVY TEARDROP-SPOKED ASTERISK) matches CC's "✨/✻"-style
    // dim gutter on the duration row; width-safe (one cell + trailing space).
    const GUTTER: &str = "\u{273B} ";
    let dim = theme.fg_style(ThemeColor::Dim);
    let text = if row.clock_text.is_empty() {
        format!("{} for {}", row.verb, row.duration_text)
    } else {
        format!(
            "{} for {} \u{00B7} done {}",
            row.verb, row.duration_text, row.clock_text
        )
    };
    let gutter_width = str_width(GUTTER);
    let content_budget = width.saturating_sub(gutter_width).max(1);
    let line: Line = vec![
        Span::styled(GUTTER.to_string(), dim),
        Span::styled(
            crate::width::truncate_to_width(&text, content_budget, "\u{2026}"),
            dim,
        ),
    ];
    vec![line]
}

/// Pad a rendered line to the full width with a base style.
pub(crate) fn pad_with(mut line: Line, width: usize, base: Style) -> Line {
    let used: usize = line.iter().map(|s| str_width(&s.content)).sum();
    if used < width {
        line.push(Span::styled(" ".repeat(width - used), base));
    }
    line
}

/// One generic custom row: a leading blank, the bold `[<customType>]` label, then the
/// always-shown markdown body in `customMessageText` under the branch gutter.
pub(crate) fn render_custom_panel(
    row: &CustomPanelRow,
    theme: &Theme,
    width: usize,
    mermaid: MermaidMode,
) -> Vec<Line> {
    let mut md = super::geometry::markdown_style(ThemeColor::CustomMessageText, theme);
    md.mermaid = Some(crate::markdown::MermaidRender {
        mode: mermaid,
        streaming: false,
    });
    let mut out = vec![spacer()];
    out.extend(text_rows(
        &vec![custom_message_label(&row.custom_type, theme)],
        width,
    ));
    // A preview the terminal can place: the label, then the reserved rows
    // the image goes over after the frame flush.
    let placed = row.image.as_deref().and_then(|preview| {
        crate::inline_image::image_block(&preview.image, width).map(|block| (preview, block))
    });
    if let Some((preview, block)) = placed {
        out.extend(crate::branch::branch_markdown(
            &preview.label,
            &md,
            theme,
            width,
        ));
        out.extend(crate::inline_image::image_block_rows(&preview.image, block));
        return out;
    }
    out.extend(crate::branch::branch_markdown(
        &row.content,
        &md,
        theme,
        width,
    ));
    out
}
