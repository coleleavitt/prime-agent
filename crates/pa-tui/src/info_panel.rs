//! The read-only inline info panel (the operator's 2026-09-26 directive): the client info displays
//! (`/context`, `/session`, `/system-prompt`, `/logs`, `/changelog`, `/hotkeys`, the `/traces`
//! blocks, `/list`) render as the docked popup panel over the editor dock instead of flooding the
//! transcript. The content builders are unchanged, so only the mount point moves: ESC closes, focus
//! returns to the chat (TS renders these displays as chat rows; the panel is a deliberate,
//! operator-directed Rust delta). Scrollable, because the payloads are unbounded.

use crate::info_commands::ClientLine;
use crate::keybindings::KeybindingsManager;
use crate::menu_panel::{hint_row, menu_list_layout, scroll_row};
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

/// The panel's fixed frame rows outside the content window with a title: the rule, the title, the
/// blank under it, the key hint, and the trailing blank (the operator's 2026-09-24 spacing
/// directive: one blank rides under the hint, never a rule). Without a title the frame loses one
/// row.
const FIXED_FRAME_ROWS_WITH_TITLE: usize = 5;
const FIXED_FRAME_ROWS: usize = 4;

const SCROLL_INDICATOR_ROWS: usize = 1;

/// The panel's content: styled info rows or one markdown document.
#[derive(Debug, Clone, PartialEq)]
pub enum InfoContent {
    /// Info rows built by the [`crate::info_commands`] builders.
    Rows(Vec<ClientLine>),
    /// A markdown document (the `/hotkeys` guide, the `/changelog` entries).
    Markdown(String),
}

/// The content's laid-out rows at one render width: rebuilt when the terminal width changes
/// (the same width-keyed discipline as the transcript's entry layout).
#[derive(Debug, Clone, PartialEq)]
struct InfoLayout {
    width: usize,
    rows: Vec<Line>,
}

/// The outcome of one key press on the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoPanelAction {
    /// The key was consumed (scrolling, or an inert key on a read-only surface).
    None,
    /// Close the panel: ESC, the modal-back key, and the clear key all return focus to the chat.
    Close,
}

/// The read-only info panel: a scrollable document in the editor dock. The title is `None`
/// for content that carries its own header row. The row budget is the RENDER's parameter,
/// not open-time state: a terminal resized while the panel is open re-budgets the next
/// frame (a stale budget would front-crop the rule and title away).
#[derive(Debug, Clone, PartialEq)]
pub struct InfoPanel {
    title: Option<String>,
    content: InfoContent,
    /// The content window's first row (0 = the top of the document).
    scroll: usize,
    /// The content window's height from the last paint: the key loop's scroll math walks
    /// the same window the panel rendered (a render always precedes a key press).
    visible_rows: usize,
    layout: InfoLayout,
}

impl InfoPanel {
    #[must_use]
    pub fn new(title: Option<String>, content: InfoContent) -> Self {
        Self {
            title,
            content,
            scroll: 0,
            visible_rows: 0,
            layout: InfoLayout {
                width: 0,
                rows: Vec::new(),
            },
        }
    }

    /// The content's rendered-row count (post-wrap): scroll bounds and the indicator's denominator.
    fn content_rows(&self) -> usize {
        self.layout.rows.len()
    }

    /// Re-lay the content out when the render width changed: info rows re-wrap and
    /// markdown re-flows exactly like the chat display.
    fn ensure_layout(&mut self, theme: &Theme, width: usize, code_block_indent: &str) {
        if self.layout.width == width {
            return;
        }
        let rows = match &self.content {
            InfoContent::Rows(rows) => {
                let mut rendered = crate::info_commands::render_client_text(rows, theme, width);
                // The shared renderer's TS `Spacer(1)` leading blank is the transcript
                // mount's spacing; the panel's own blank under the title replaces it.
                rendered.remove(0);
                rendered
            }
            InfoContent::Markdown(text) => {
                let mut md = crate::markdown::MarkdownStyle::from_theme(theme);
                md.code_block_indent = code_block_indent.to_string();
                crate::chat::render_markdown_block(
                    text,
                    &md,
                    width,
                    &mut crate::markdown::MarkdownBlockCache::default(),
                )
            }
        };
        self.layout = InfoLayout { width, rows };
    }

    /// The content window's height inside the row budget: the frame's fixed rows plus the scroll
    /// indicator (when the window is partial) are reserved first, like the pickers' list layout.
    fn window_height(&self, viewport_rows: usize, total: usize) -> usize {
        let fixed = match self.title {
            Some(_) => FIXED_FRAME_ROWS_WITH_TITLE,
            None => FIXED_FRAME_ROWS,
        };
        menu_list_layout(
            Some(viewport_rows),
            viewport_rows,
            total,
            fixed,
            SCROLL_INDICATOR_ROWS,
        )
    }

    /// Clamp the scroll: the window never rides past the document's end (a re-layout can shrink
    /// it).
    fn clamp_scroll(&mut self) {
        let max = self.content_rows().saturating_sub(self.visible_rows.max(1));
        self.scroll = self.scroll.min(max);
    }

    /// Scroll by a signed row delta, clamped at the document's bounds (a saturating add keeps an
    /// unbounded jump like bottom safe).
    fn scroll_by(&mut self, delta: isize) {
        let max = self.content_rows().saturating_sub(self.visible_rows.max(1));
        self.scroll = (self.scroll as isize)
            .saturating_add(delta)
            .clamp(0, max as isize) as usize;
    }

    /// One key press on the read-only surface: the close keys dismiss, the navigation keys
    /// scroll (arrows by one row, page keys by the window), and every other key is consumed.
    pub fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) -> InfoPanelAction {
        if key == "ctrl+c"
            || kb.matches(key, "tui.select.cancel")
            || kb.matches(key, "app.modal.back")
            || kb.matches(key, "app.clear")
        {
            return InfoPanelAction::Close;
        }
        if kb.matches(key, "tui.select.up") {
            self.scroll_by(-1);
            return InfoPanelAction::None;
        }
        if kb.matches(key, "tui.select.down") {
            self.scroll_by(1);
            return InfoPanelAction::None;
        }
        if kb.matches(key, "tui.select.pageUp") || kb.matches(key, "tui.select.pageDown") {
            let delta = if kb.matches(key, "tui.select.pageDown") {
                self.visible_rows.max(1) as isize
            } else {
                -(self.visible_rows.max(1) as isize)
            };
            self.scroll_by(delta);
            return InfoPanelAction::None;
        }
        if kb.matches(key, "tui.select.top") {
            self.scroll = 0;
            return InfoPanelAction::None;
        }
        if kb.matches(key, "tui.select.bottom") {
            self.scroll_by(isize::MAX);
            return InfoPanelAction::None;
        }
        InfoPanelAction::None
    }

    /// Render the panel's frame at the CURRENT row budget. The frame never exceeds the budget (a
    /// too-short terminal degrades by truncation); a resized terminal re-budgets here.
    pub fn render(
        &mut self,
        theme: &Theme,
        width: usize,
        kb: &KeybindingsManager,
        code_block_indent: &str,
        viewport_rows: usize,
    ) -> Vec<Line> {
        self.ensure_layout(theme, width, code_block_indent);
        let total = self.content_rows();
        let visible = self.window_height(viewport_rows, total);
        self.visible_rows = visible;
        self.clamp_scroll();
        let end = (self.scroll + visible).min(total);
        let mut lines: Vec<Line> = Vec::with_capacity(FIXED_FRAME_ROWS_WITH_TITLE + visible + 1);
        lines.push(vec![
            theme.fg_span(ThemeColor::BorderMuted, "\u{2500}".repeat(width.max(1))),
        ]);
        if let Some(title) = &self.title {
            let title: Line = vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Text, title.clone()),
            ];
            lines.push(crate::width::truncate_line(&title, width, ""));
        }
        lines.push(Vec::new());
        lines.extend(self.layout.rows[self.scroll..end].iter().cloned());
        if end < total || self.scroll > 0 {
            lines.push(scroll_row(theme, width, self.scroll + 1, total));
        }
        lines.push(hint_row(theme, width, &hint_text(kb)));
        lines.push(Vec::new());
        lines.truncate(viewport_rows.max(1));
        lines
    }
}

/// The key-hint text: the scroll keys and the close key, the same vocabulary as the pickers'
/// hints. An unbound action is omitted — the hint never advertises a key the surface does
/// not handle. A user who unbinds `tui.select.cancel` loses the Esc close; the hint then
/// names the one close key that always works: Ctrl+C (hardwired in `handle_key`).
fn hint_text(kb: &KeybindingsManager) -> String {
    let scroll = crate::menu_panel::key_hint(kb, &["tui.select.up", "tui.select.down"], "scroll");
    let close = kb.first_key("tui.select.cancel").map_or_else(
        || "Ctrl+C".to_string(),
        |key| crate::keybindings::format_key_text(&key),
    );
    match scroll {
        Some(scroll) => format!("{scroll} \u{b7} {close} close"),
        None => format!("{close} close"),
    }
}
