//! The full-transcript overlay (codex `transcript_view`): the loaded conversation as Markdown
//! source over the whole frame, with tool calls' code and complete output, so text the
//! collapsed transcript hides is searchable and copyable.
//!
//! Three phases share one document and one scroll:
//! - **Search input** (`app.transcript.search`): typing filters live, the current match is
//!   highlighted, Up/Down step between matches, Enter jumps the main transcript there, Esc
//!   closes, Tab hands the keys to browsing.
//! - **Browse**: `n`/`N` (or Down/Up) step matches, `/` types again, `m` toggles a bookmark,
//!   `'` jumps to the next bookmark, `v` starts a selection, Enter jumps, Esc closes.
//! - **Select** (`app.transcript.select`, codex `select_mode`/`copy_mode`): a line cursor moves
//!   by line (Up/Down, `j`/`k`), page and document end; Space or `v` sets the mark, moving
//!   extends the range, `y` or Enter copies it as Markdown ([`copy::markdown_copy`]) and closes,
//!   Esc drops the mark, then closes.
//!
//! The overlay is a client-side view over the rows the TUI already holds; it never asks the
//! daemon for anything.

mod copy;
mod document;
mod render;
mod search;
#[cfg(test)]
mod tests;

pub(crate) use copy::markdown_copy;
use document::{Document, Row};
use search::Match;

use crate::chat::ChatEntry;
use crate::keybindings::KeybindingsManager;

/// Which surface owns the keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayPhase {
    /// The search input takes printable keys.
    SearchInput,
    /// Single-letter commands over the matches and bookmarks.
    Browse,
    /// The keyboard line cursor and its mark.
    Select,
}

/// What a key asks the session to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayAction {
    /// The key was consumed inside the overlay.
    None,
    /// Close the overlay, leaving the main transcript where it was.
    Close,
    /// Close and scroll the main transcript to chat entry `entry`; `query` is the search to
    /// highlight there.
    Jump { entry: usize, query: Option<String> },
    /// Close and copy this text.
    Copy(String),
    /// Nothing to copy: the range held only titles or blank lines.
    EmptyCopy,
}

/// The overlay's state: the document snapshot taken at open, its wrapped rows at the last
/// painted width, the scroll, the search, the bookmarks and the selection.
#[derive(Debug, Clone)]
pub struct TranscriptOverlay {
    doc: Document,
    rows: Vec<Row>,
    rows_width: usize,
    /// The first visible row.
    scroll: usize,
    /// The body height from the last paint (page moves and centering use it).
    view_rows: usize,
    phase: OverlayPhase,
    query: String,
    matches: Vec<Match>,
    current: Option<usize>,
    /// Bookmarked document lines, ascending.
    bookmarks: Vec<usize>,
    /// The select cursor and mark, as document rows.
    cursor: usize,
    mark: Option<usize>,
    /// The document line the first layout brings into view (and puts the cursor on); the end
    /// of the document when `None`.
    focus_line: Option<usize>,
    /// The first paint placed the view.
    placed: bool,
}

impl TranscriptOverlay {
    /// Open over `entries` in `phase`, focused on chat entry `focus_entry` (the end of the
    /// transcript when `None`). `None` when no entry has text to show.
    #[must_use]
    pub fn open(
        entries: &[ChatEntry],
        phase: OverlayPhase,
        focus_entry: Option<usize>,
    ) -> Option<Self> {
        let doc = Document::build(entries);
        if doc.is_empty() {
            return None;
        }
        let focus_line = focus_entry.and_then(|entry| doc.entry_line(entry));
        Some(Self {
            doc,
            rows: Vec::new(),
            rows_width: 0,
            scroll: 0,
            view_rows: 0,
            phase,
            query: String::new(),
            matches: Vec::new(),
            current: None,
            bookmarks: Vec::new(),
            cursor: 0,
            mark: None,
            focus_line,
            placed: false,
        })
    }

    #[must_use]
    pub fn phase(&self) -> OverlayPhase {
        self.phase
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The match count and the current match's 1-based position.
    #[must_use]
    pub fn match_status(&self) -> (usize, Option<usize>) {
        (self.matches.len(), self.current.map(|index| index + 1))
    }

    /// Re-wrap the document for `width` columns, keeping the cursor, the mark and the scroll on
    /// the same document lines.
    fn ensure_layout(&mut self, width: usize) {
        if self.rows_width == width && !self.rows.is_empty() {
            return;
        }
        let line_of = |rows: &[Row], row: usize| rows.get(row).map(|r| r.line);
        let cursor_line = line_of(&self.rows, self.cursor);
        let mark_line = self.mark.and_then(|mark| line_of(&self.rows, mark));
        let scroll_line = line_of(&self.rows, self.scroll);
        self.rows = document::layout_rows(&self.doc, width);
        self.rows_width = width;
        if let Some(line) = cursor_line {
            self.cursor = self.first_row_of(line);
        }
        if let Some(line) = mark_line {
            self.mark = Some(self.first_row_of(line));
        }
        if let Some(line) = scroll_line {
            self.scroll = self.first_row_of(line);
        }
    }

    /// The first row of document line `line`.
    fn first_row_of(&self, line: usize) -> usize {
        self.rows
            .partition_point(|row| row.line < line)
            .min(self.rows.len().saturating_sub(1))
    }

    /// The row holding character `offset` of document line `line`.
    fn row_at(&self, line: usize, offset: usize) -> usize {
        let first = self.first_row_of(line);
        let mut row = first;
        while row + 1 < self.rows.len()
            && self.rows[row + 1].line == line
            && self.rows[row + 1].start <= offset
        {
            row += 1;
        }
        row
    }

    /// The first paint's placement: the current match when keys already searched, else the
    /// focus line (the cursor goes there too), else the end of the document.
    fn place(&mut self) {
        if self.placed || self.rows.is_empty() {
            return;
        }
        self.placed = true;
        let row = self
            .focus_line
            .map_or(self.rows.len() - 1, |line| self.first_row_of(line));
        self.cursor = row;
        self.scroll = row
            .saturating_sub(self.view_rows / 3)
            .min(self.max_scroll());
        if self.current.is_some() {
            self.reveal_current();
        }
    }

    fn max_scroll(&self) -> usize {
        self.rows.len().saturating_sub(self.view_rows.max(1))
    }

    fn scroll_by(&mut self, delta: isize) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(self.max_scroll());
    }

    /// Scroll so `row` sits a third of the way down the body, unless it is already visible.
    fn reveal_row(&mut self, row: usize) {
        let height = self.view_rows.max(1);
        if row >= self.scroll && row < self.scroll + height {
            return;
        }
        self.scroll = row.saturating_sub(height / 3).min(self.max_scroll());
    }

    /// The document line the browse commands act on: the current match's, else the top row's.
    fn focus_line(&self) -> usize {
        match self.phase {
            OverlayPhase::Select => self.rows.get(self.cursor).map_or(0, |row| row.line),
            OverlayPhase::SearchInput | OverlayPhase::Browse => self
                .current
                .and_then(|index| self.matches.get(index))
                .map(|m| m.line)
                .or_else(|| self.rows.get(self.scroll).map(|row| row.line))
                .unwrap_or(0),
        }
    }

    /// Recompute the matches for the edited query and land on the nearest one below the view's
    /// top.
    fn requery(&mut self) {
        let top_line = self.rows.get(self.scroll).map_or(0, |row| row.line);
        self.matches = search::find_matches(&self.doc.lines, &self.query);
        self.current = search::landing_match(&self.matches, top_line);
        self.reveal_current();
    }

    fn reveal_current(&mut self) {
        if let Some(found) = self
            .current
            .and_then(|index| self.matches.get(index))
            .copied()
        {
            let row = self.row_at(found.line, found.start);
            self.reveal_row(row);
        }
    }

    fn step(&mut self, forward: bool) {
        self.current = search::step_match(self.matches.len(), self.current, forward);
        self.reveal_current();
    }

    fn toggle_bookmark(&mut self) {
        let line = self.focus_line();
        match self.bookmarks.binary_search(&line) {
            Ok(index) => {
                self.bookmarks.remove(index);
            }
            Err(index) => self.bookmarks.insert(index, line),
        }
    }

    /// Jump to the bookmark after the focus line, wrapping to the first.
    fn next_bookmark(&mut self) {
        let line = self.focus_line();
        let Some(target) = self
            .bookmarks
            .iter()
            .find(|mark| **mark > line)
            .or_else(|| self.bookmarks.first())
            .copied()
        else {
            return;
        };
        let row = self.first_row_of(target);
        if self.phase == OverlayPhase::Select {
            self.cursor = row;
        } else {
            self.current = None;
        }
        self.scroll = row
            .saturating_sub(self.view_rows.max(1) / 3)
            .min(self.max_scroll());
    }

    fn move_cursor(&mut self, delta: isize) {
        let last = self.rows.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
        self.reveal_row(self.cursor);
    }

    /// Move the cursor by whole document lines (a wrapped line is one step).
    fn move_cursor_lines(&mut self, delta: isize) {
        let Some(line) = self.rows.get(self.cursor).map(|row| row.line) else {
            return;
        };
        let last = self.doc.lines.len().saturating_sub(1);
        self.cursor = self.first_row_of(line.saturating_add_signed(delta).min(last));
        self.reveal_row(self.cursor);
    }

    fn enter_select(&mut self) {
        self.phase = OverlayPhase::Select;
        self.cursor = self.first_row_of(self.focus_line());
        self.mark = None;
        self.reveal_row(self.cursor);
    }

    /// The chat entry the jump lands on and the search to highlight there.
    fn jump_action(&self) -> OverlayAction {
        let line = self.focus_line();
        let Some(entry) = self.doc.lines.get(line).map(|line| line.entry) else {
            return OverlayAction::Close;
        };
        let query = self
            .current
            .is_some()
            .then(|| self.query.trim().to_string())
            .filter(|query| !query.is_empty());
        OverlayAction::Jump { entry, query }
    }

    /// The selection as document lines: the mark to the cursor, else the cursor's line.
    fn selected_lines(&self) -> (usize, usize) {
        let line = |row: usize| self.rows.get(row).map_or(0, |r| r.line);
        let cursor = line(self.cursor);
        let mark = self.mark.map_or(cursor, line);
        (mark.min(cursor), mark.max(cursor))
    }

    fn copy_action(&self) -> OverlayAction {
        let (from, to) = self.selected_lines();
        let text = markdown_copy(&self.doc, from, to);
        if text.is_empty() {
            OverlayAction::EmptyCopy
        } else {
            OverlayAction::Copy(text)
        }
    }

    /// A bracketed paste: appended to the query while the search input is focused.
    pub fn paste(&mut self, text: &str) {
        if self.phase == OverlayPhase::SearchInput {
            self.query.push_str(&text.replace(['\n', '\r'], " "));
            self.requery();
        }
    }

    /// One mouse-wheel step.
    pub fn wheel(&mut self, delta: isize) {
        self.scroll_by(delta);
    }

    /// One key press, by key id.
    pub fn handle_key(&mut self, id: &str, kb: &KeybindingsManager) -> OverlayAction {
        let page = self.view_rows.max(1) as isize;
        if id == "ctrl+c" {
            return OverlayAction::Close;
        }
        // Scrolling works in every phase; in select mode it carries the cursor.
        let scroll = if kb.matches(id, "tui.select.pageUp") {
            Some(-page)
        } else if kb.matches(id, "tui.select.pageDown") {
            Some(page)
        } else if kb.matches(id, "tui.select.top") {
            Some(isize::MIN / 2)
        } else if kb.matches(id, "tui.select.bottom") {
            Some(isize::MAX / 2)
        } else {
            None
        };
        if let Some(delta) = scroll {
            if self.phase == OverlayPhase::Select {
                self.move_cursor(delta);
            } else {
                self.scroll_by(delta);
            }
            return OverlayAction::None;
        }
        match self.phase {
            OverlayPhase::SearchInput => self.search_input_key(id, kb),
            OverlayPhase::Browse => self.browse_key(id, kb),
            OverlayPhase::Select => self.select_key(id, kb),
        }
    }

    fn search_input_key(&mut self, id: &str, kb: &KeybindingsManager) -> OverlayAction {
        if kb.matches(id, "tui.select.cancel") {
            return OverlayAction::Close;
        }
        if kb.matches(id, "tui.select.confirm") {
            return self.jump_action();
        }
        if kb.matches(id, "tui.select.up") {
            self.step(false);
        } else if kb.matches(id, "tui.select.down") {
            self.step(true);
        } else if id == "tab" {
            self.phase = OverlayPhase::Browse;
        } else if id == "backspace" {
            self.query.pop();
            self.requery();
        } else if id == "ctrl+u" {
            self.query.clear();
            self.requery();
        } else if id == "space" {
            self.query.push(' ');
            self.requery();
        } else if let Some(c) = single_char(id) {
            self.query.push(c);
            self.requery();
        }
        OverlayAction::None
    }

    fn browse_key(&mut self, id: &str, kb: &KeybindingsManager) -> OverlayAction {
        if kb.matches(id, "tui.select.cancel") {
            return OverlayAction::Close;
        }
        if kb.matches(id, "tui.select.confirm") {
            return self.jump_action();
        }
        let searching = !self.matches.is_empty();
        match id {
            "n" => self.step(true),
            "N" => self.step(false),
            "/" => self.phase = OverlayPhase::SearchInput,
            "m" => self.toggle_bookmark(),
            "'" => self.next_bookmark(),
            "v" => self.enter_select(),
            _ if kb.matches(id, "tui.select.down") => {
                if searching {
                    self.step(true);
                } else {
                    self.scroll_by(1);
                }
            }
            _ if kb.matches(id, "tui.select.up") => {
                if searching {
                    self.step(false);
                } else {
                    self.scroll_by(-1);
                }
            }
            _ => {}
        }
        OverlayAction::None
    }

    fn select_key(&mut self, id: &str, kb: &KeybindingsManager) -> OverlayAction {
        if kb.matches(id, "tui.select.cancel") {
            if self.mark.take().is_some() {
                return OverlayAction::None;
            }
            return OverlayAction::Close;
        }
        if kb.matches(id, "tui.select.confirm") || id == "y" {
            return self.copy_action();
        }
        match id {
            "j" => self.move_cursor_lines(1),
            "k" => self.move_cursor_lines(-1),
            "g" => self.move_cursor(isize::MIN / 2),
            "G" => self.move_cursor(isize::MAX / 2),
            "space" | "v" => {
                self.mark = match self.mark {
                    Some(_) => None,
                    None => Some(self.cursor),
                };
            }
            "/" => {
                self.mark = None;
                self.phase = OverlayPhase::SearchInput;
            }
            "m" => self.toggle_bookmark(),
            "'" => self.next_bookmark(),
            _ if kb.matches(id, "tui.select.down") => self.move_cursor_lines(1),
            _ if kb.matches(id, "tui.select.up") => self.move_cursor_lines(-1),
            _ => {}
        }
        OverlayAction::None
    }
}

/// The printable character a one-character key id types.
fn single_char(id: &str) -> Option<char> {
    let mut chars = id.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_control() => Some(c),
        _ => None,
    }
}
