//! The transcript overlay's jump back into the main transcript: scroll to one chat entry, and
//! highlight a search match inside it when the overlay was searching.

use super::AgentView;

impl AgentView {
    /// The absolute rows chat entry `entry` occupies in the rendered transcript (the current
    /// detail mode), or `None` before the first layout or past the loaded entries.
    pub(crate) fn entry_row_range(&mut self, entry: usize) -> Option<std::ops::Range<usize>> {
        if self.layout_width == 0 || entry >= self.chat.len() {
            return None;
        }
        self.resolve_sparse_geometry();
        let layout = crate::image_component::with_fullscreen_image_fallback(|| {
            self.layout_pass(self.layout_width)
        });
        Some(layout.entry_start(entry)..layout.entry_start(entry + 1))
    }

    /// Scroll so chat entry `entry` starts a third of the way down the window; `query`, when it
    /// shows on one of the entry's rendered rows, is highlighted there like a `/search` match.
    /// Returns the highlighted row.
    pub(crate) fn reveal_entry(&mut self, entry: usize, query: Option<&str>) -> Option<usize> {
        let range = self.entry_row_range(entry)?;
        if let Some(query) = query
            && let Some(row) = self
                .search_transcript(query)
                .into_iter()
                .find(|row| range.contains(row))
        {
            self.reveal_search_match(row, query);
            return Some(row);
        }
        self.clear_search_highlight();
        let top = range.start.saturating_sub(self.window_rows / 3);
        self.scroll_top = top.min(self.last_max_scroll);
        self.following = self.scroll_top >= self.last_max_scroll;
        None
    }
}
