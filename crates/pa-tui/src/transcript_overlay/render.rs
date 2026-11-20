//! The overlay's frame: a title row, the document body with a two-column gutter (bookmark and
//! cursor marks), the search or selection status row, and the key hint.

use ratatui::style::{Modifier, Style};

use super::document::LineRole;
use super::{OverlayPhase, TranscriptOverlay};
use crate::keybindings::KeybindingsManager;
use crate::theme::{Theme, ThemeBg, ThemeColor};
use crate::width::truncate_line;
use crate::{Line, Span};

/// The gutter columns left of the body text.
const GUTTER: usize = 2;
/// The frame rows outside the body: the title, the status row and the hint.
const CHROME_ROWS: usize = 3;

impl TranscriptOverlay {
    /// Compose exactly `height` rows of `width` columns.
    pub fn render(
        &mut self,
        theme: &Theme,
        width: usize,
        height: usize,
        kb: &KeybindingsManager,
    ) -> Vec<Line> {
        let body_width = width.saturating_sub(GUTTER).max(1);
        self.ensure_layout(body_width);
        self.view_rows = height.saturating_sub(CHROME_ROWS).max(1);
        self.place();
        self.scroll = self.scroll.min(self.max_scroll());
        if self.phase == OverlayPhase::Select {
            self.reveal_row(self.cursor);
        }
        let mut frame: Vec<Line> = Vec::with_capacity(height);
        frame.push(self.title_row(theme, width));
        for row in self.scroll..self.scroll + self.view_rows {
            frame.push(if row < self.rows.len() {
                self.body_row(theme, row, width)
            } else {
                Vec::new()
            });
        }
        frame.push(self.status_row(theme, width));
        frame.push(crate::menu_panel::hint_row(theme, width, &self.hint(kb)));
        frame.truncate(height.max(1));
        frame
    }

    fn title_row(&self, theme: &Theme, width: usize) -> Line {
        let mode = match self.phase {
            OverlayPhase::SearchInput | OverlayPhase::Browse => "search",
            OverlayPhase::Select => "select",
        };
        let position = if self.rows.is_empty() {
            String::new()
        } else {
            format!(
                "  {}/{}",
                (self.scroll + self.view_rows).min(self.rows.len()),
                self.rows.len()
            )
        };
        let line = vec![
            Span::raw(" "),
            theme.bold(theme.fg_span(ThemeColor::Accent, "Transcript")),
            theme.fg_span(ThemeColor::Dim, format!(" \u{b7} {mode}{position}")),
        ];
        truncate_line(&line, width, "")
    }

    fn body_row(&self, theme: &Theme, index: usize, width: usize) -> Line {
        let row = &self.rows[index];
        let first_of_line = index == 0 || self.rows[index - 1].line != row.line;
        let bookmark = if first_of_line && self.bookmarks.binary_search(&row.line).is_ok() {
            theme.fg_span(ThemeColor::Warning, "*")
        } else {
            Span::raw(" ")
        };
        let selecting = self.phase == OverlayPhase::Select;
        let cursor = if selecting && index == self.cursor {
            theme.fg_span(ThemeColor::Accent, "\u{258c}")
        } else {
            Span::raw(" ")
        };
        let role = self.doc.lines[row.line].role;
        let base = match role {
            LineRole::Title => theme
                .fg_style(ThemeColor::Accent)
                .add_modifier(Modifier::BOLD),
            LineRole::Code => theme.fg_style(ThemeColor::MdCodeBlock),
            LineRole::Prose | LineRole::Gap => theme.fg_style(ThemeColor::Text),
        };
        let in_selection = selecting && {
            let (from, to) = self.selected_lines();
            self.mark.is_some() && row.line >= from && row.line <= to
        };
        let base = if in_selection {
            base.patch(theme.bg_style(ThemeBg::SelectedBg))
        } else {
            base
        };
        let mut line: Line = vec![bookmark, cursor];
        line.extend(self.paint_matches(theme, index, base));
        if in_selection {
            line = crate::width::pad_line(line, width);
            for span in line.iter_mut().skip(2) {
                span.style = span.style.patch(theme.bg_style(ThemeBg::SelectedBg));
            }
        }
        truncate_line(&line, width, "")
    }

    /// The row's text in `base` style with the matches on it painted: the current match
    /// reversed, the others washed.
    fn paint_matches(&self, theme: &Theme, index: usize, base: Style) -> Vec<Span> {
        let row = &self.rows[index];
        let len = row.text.chars().count();
        let row_end = row.start + len;
        let ranges: Vec<(usize, usize, bool)> = self
            .matches
            .iter()
            .enumerate()
            .filter(|(_, m)| m.line == row.line && m.start < row_end && m.end > row.start)
            .map(|(position, m)| {
                (
                    m.start.saturating_sub(row.start),
                    (m.end - row.start).min(len),
                    Some(position) == self.current,
                )
            })
            .collect();
        if ranges.is_empty() {
            return vec![Span::styled(row.text.clone(), base)];
        }
        let current = base.add_modifier(Modifier::REVERSED | Modifier::BOLD);
        let other = base.patch(theme.soft_selection_style());
        let style_at = |column: usize| {
            ranges
                .iter()
                .find(|(start, end, _)| column >= *start && column < *end)
                .map_or(
                    base,
                    |(_, _, is_current)| {
                        if *is_current { current } else { other }
                    },
                )
        };
        let mut spans: Vec<Span> = Vec::new();
        for (column, c) in row.text.chars().enumerate() {
            let style = style_at(column);
            match spans.last_mut() {
                Some(span) if span.style == style => span.content.push(c),
                _ => spans.push(Span::styled(c.to_string(), style)),
            }
        }
        spans
    }

    fn status_row(&self, theme: &Theme, width: usize) -> Line {
        let line = match self.phase {
            OverlayPhase::SearchInput | OverlayPhase::Browse => {
                let typing = self.phase == OverlayPhase::SearchInput;
                let mut line = vec![
                    theme.fg_span(ThemeColor::Accent, " / "),
                    theme.fg_span(ThemeColor::Text, self.query.clone()),
                ];
                if typing {
                    line.push(Span::styled(
                        " ",
                        Style::default().add_modifier(Modifier::REVERSED),
                    ));
                }
                let (total, current) = self.match_status();
                let count = match (total, current) {
                    _ if self.query.trim().is_empty() => String::new(),
                    (0, _) => "  no matches".to_string(),
                    (total, Some(current)) => format!("  match {current}/{total}"),
                    (total, None) => format!("  {total} matches"),
                };
                line.push(theme.fg_span(ThemeColor::Dim, count));
                line
            }
            OverlayPhase::Select => {
                let (from, to) = self.selected_lines();
                let text = match self.mark {
                    Some(_) => format!(" {} lines marked", to - from + 1),
                    None => " no mark: the cursor's line copies".to_string(),
                };
                vec![theme.fg_span(ThemeColor::Text, text)]
            }
        };
        truncate_line(&line, width, "")
    }

    fn hint(&self, kb: &KeybindingsManager) -> String {
        let key = |id: &str, fallback: &str| {
            kb.first_key(id).map_or_else(
                || fallback.to_string(),
                |key| crate::keybindings::format_key_text(&key),
            )
        };
        let close = key("tui.select.cancel", "Ctrl+C");
        let confirm = key("tui.select.confirm", "Enter");
        match self.phase {
            OverlayPhase::SearchInput => format!(
                "type to search \u{b7} \u{2191}/\u{2193} match \u{b7} {confirm} jump \u{b7} Tab browse \u{b7} {close} close"
            ),
            OverlayPhase::Browse => format!(
                "n/N match \u{b7} / search \u{b7} m mark \u{b7} ' next mark \u{b7} v select \u{b7} {confirm} jump \u{b7} {close} close"
            ),
            OverlayPhase::Select => format!(
                "\u{2191}/\u{2193} move \u{b7} Space mark \u{b7} y/{confirm} copy \u{b7} / search \u{b7} {close} unmark/close"
            ),
        }
    }
}
