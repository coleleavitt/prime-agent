//! Ctrl+R reverse search through prompt history (codex's history search,
//! `chat_composer_history.rs`): type part of an earlier prompt and step through
//! the ones that contain it, newest first, instead of pressing Up many times.
//!
//! While a search is open the editor shows the current match and the header
//! above it shows the query. Ctrl+R or Up steps to an older match, Down to a
//! newer one, typing and Backspace change the query, Enter keeps the match in
//! the editor (it is not sent), Esc puts the draft back. Any other key keeps
//! the match and then does what it always does.

use super::Editor;

/// One open search: the query, the history indices that match it (newest
/// first), the match shown, and the draft to restore on Esc.
#[derive(Debug, Clone, Default)]
pub(crate) struct HistorySearch {
    query: String,
    matches: Vec<usize>,
    at: usize,
    draft: String,
}

/// The binding that opens a search and steps to an older match.
pub(crate) const HISTORY_SEARCH_BINDING: &str = "tui.editor.historySearch";

impl Editor {
    /// Whether a history search holds the editor.
    #[must_use]
    pub fn is_history_search_active(&self) -> bool {
        self.history_search.is_some()
    }

    /// The header line while a search is open: the query and where the match
    /// sits among the matches.
    #[must_use]
    pub fn history_search_status(&self) -> Option<String> {
        let search = self.history_search.as_ref()?;
        let position = if search.matches.is_empty() {
            if search.query.is_empty() {
                "type to search".to_string()
            } else {
                "no match".to_string()
            }
        } else {
            format!("{}/{}", search.at + 1, search.matches.len())
        };
        Some(format!(
            "history search: {}  \u{00b7} {position} \u{00b7} ctrl+r/up older \u{00b7} down newer \u{00b7} enter keeps \u{00b7} esc cancels",
            if search.query.is_empty() {
                "_"
            } else {
                &search.query
            }
        ))
    }

    /// Open a search over the history, keeping the current draft for Esc.
    pub(crate) fn start_history_search(&mut self) {
        let draft = self.get_text();
        self.history_search = Some(HistorySearch {
            draft,
            ..HistorySearch::default()
        });
        self.refresh_history_search();
    }

    /// Recompute the matches for the query and show the newest one; an empty
    /// query matches every entry.
    fn refresh_history_search(&mut self) {
        let Some(search) = self.history_search.as_mut() else {
            return;
        };
        let needle = search.query.to_lowercase();
        search.matches = self
            .history
            .iter()
            .enumerate()
            .filter(|(_, entry)| needle.is_empty() || entry.to_lowercase().contains(&needle))
            .map(|(index, _)| index)
            .collect();
        search.at = 0;
        self.show_history_match();
    }

    /// Put the current match in the editor (the draft when nothing matches).
    fn show_history_match(&mut self) {
        let Some(search) = self.history_search.as_ref() else {
            return;
        };
        let text = match search.matches.get(search.at) {
            Some(index) => self.history[*index].clone(),
            None => search.draft.clone(),
        };
        self.set_text_internal(&text);
    }

    fn step_history_match(&mut self, older: bool) {
        let Some(search) = self.history_search.as_mut() else {
            return;
        };
        if older && search.at + 1 < search.matches.len() {
            search.at += 1;
        } else if !older && search.at > 0 {
            search.at -= 1;
        }
        self.show_history_match();
    }

    /// End the search: keep the match in the editor (`keep`), or restore the draft.
    pub(crate) fn finish_history_search(&mut self, keep: bool) {
        let Some(search) = self.history_search.take() else {
            return;
        };
        if !keep {
            self.set_text_internal(&search.draft);
        }
        self.history_index = -1;
    }

    /// A key while a search is open. `true` when the search took it; `false`
    /// after it kept the match and closed, so the key runs as usual.
    pub fn handle_history_search_key(&mut self, input: &str) -> bool {
        if self.history_search.is_none() {
            return false;
        }
        if self.keybindings.matches(input, HISTORY_SEARCH_BINDING)
            || self.keybindings.matches(input, "tui.editor.cursorUp")
        {
            self.step_history_match(true);
            return true;
        }
        if self.keybindings.matches(input, "tui.editor.cursorDown") {
            self.step_history_match(false);
            return true;
        }
        if input == "escape" {
            self.finish_history_search(false);
            return true;
        }
        if self.keybindings.matches(input, "tui.input.submit") {
            self.finish_history_search(true);
            return true;
        }
        if self
            .keybindings
            .matches(input, "tui.editor.deleteCharBackward")
        {
            if let Some(search) = self.history_search.as_mut() {
                search.query.pop();
            }
            self.refresh_history_search();
            return true;
        }
        if let Some(printable) = super::text_utils::decode_printable(input) {
            if let Some(search) = self.history_search.as_mut() {
                search.query.push_str(&printable);
            }
            self.refresh_history_search();
            return true;
        }
        self.finish_history_search(true);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor() -> Editor {
        let mut editor = Editor::new();
        editor.seed_history(&[
            "fix the flaky test in cache_touch".to_string(),
            "run the gates".to_string(),
            "fix clippy in pa-tui".to_string(),
        ]);
        editor
    }

    fn typed(editor: &mut Editor, text: &str) {
        for ch in text.chars() {
            assert!(editor.handle_history_search_key(&ch.to_string()));
        }
    }

    #[test]
    fn ctrl_r_finds_and_steps_through_matching_prompts() {
        let mut editor = editor();
        editor.set_text("my draft");
        editor.handle_input("ctrl+r");
        assert!(editor.is_history_search_active());
        typed(&mut editor, "fix");
        assert_eq!(editor.get_text(), "fix the flaky test in cache_touch");
        assert!(editor.history_search_status().unwrap().contains("1/2"));
        assert!(editor.handle_history_search_key("ctrl+r"));
        assert_eq!(editor.get_text(), "fix clippy in pa-tui");
        assert!(editor.handle_history_search_key("down"));
        assert_eq!(editor.get_text(), "fix the flaky test in cache_touch");
        // Enter keeps the match without sending it.
        assert!(editor.handle_history_search_key("enter"));
        assert!(!editor.is_history_search_active());
        assert_eq!(editor.get_text(), "fix the flaky test in cache_touch");
    }

    #[test]
    fn escape_restores_the_draft_and_backspace_widens() {
        let mut editor = editor();
        editor.set_text("my draft");
        editor.handle_input("ctrl+r");
        typed(&mut editor, "gatesx");
        assert!(editor.history_search_status().unwrap().contains("no match"));
        assert_eq!(editor.get_text(), "my draft");
        assert!(editor.handle_history_search_key("backspace"));
        assert_eq!(editor.get_text(), "run the gates");
        assert!(editor.handle_history_search_key("escape"));
        assert_eq!(editor.get_text(), "my draft");
    }

    #[test]
    fn another_key_keeps_the_match_and_runs() {
        let mut editor = editor();
        editor.handle_input("ctrl+r");
        typed(&mut editor, "run");
        assert!(!editor.handle_history_search_key("ctrl+a"));
        assert!(!editor.is_history_search_active());
        assert_eq!(editor.get_text(), "run the gates");
    }
}
