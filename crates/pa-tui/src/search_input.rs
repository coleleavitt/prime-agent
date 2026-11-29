//! The single-line search input behind the inline menu panel (TS
//! `packages/tui/src/components/input.ts`): value, cursor, undo stack, and an
//! Emacs-style kill ring, dispatched through the shared keybinding manager.

use crate::keybindings::KeybindingsManager;

/// The single-line search input (TS `Input`): value, cursor, undo stack,
/// and an Emacs-style kill ring. Dispatch happens through the shared
/// keybinding manager; the model selector owns when keys reach it.
#[derive(Debug, Clone)]
pub(crate) struct SearchInput {
    value: String,
    /// Cursor position in characters.
    cursor: usize,
    undo_stack: Vec<(String, usize)>,
    kill_ring: Vec<String>,
    last_action: LastAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LastAction {
    #[default]
    None,
    Kill,
    Yank,
    TypeWord,
}

impl SearchInput {
    pub(crate) fn new() -> Self {
        SearchInput {
            value: String::new(),
            cursor: 0,
            undo_stack: Vec::new(),
            kill_ring: Vec::new(),
            last_action: LastAction::None,
        }
    }

    pub(crate) fn value(&self) -> &str {
        &self.value
    }

    pub(crate) fn cursor(&self) -> usize {
        self.cursor
    }

    /// Prefill a fresh filter from a typed partial (`/model <partial>` + Tab): the value lands
    /// whole and the caret sits at its end. Unlike `set_value`, which only clamps a caret already
    /// placed inside the value.
    pub(crate) fn prefill(&mut self, value: &str) {
        self.value = value.to_string();
        self.cursor = self.value.chars().count();
    }

    fn chars(&self) -> Vec<char> {
        self.value.chars().collect()
    }

    fn push_undo(&mut self) {
        self.undo_stack.push((self.value.clone(), self.cursor));
    }

    fn was_kill(&self) -> bool {
        self.last_action == LastAction::Kill
    }

    fn kill_push(&mut self, text: String, prepend: bool, accumulate: bool) {
        if text.is_empty() {
            return;
        }
        if accumulate && !self.kill_ring.is_empty() {
            let last = self.kill_ring.pop().expect("checked non-empty");
            self.kill_ring
                .push(if prepend { text + &last } else { last + &text });
        } else {
            self.kill_ring.push(text);
        }
    }

    /// One key id (TS `Input.handleInput`, printable + edit bindings).
    pub(crate) fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) {
        if kb.matches(key, "tui.editor.undo") {
            if let Some((value, cursor)) = self.undo_stack.pop() {
                self.value = value;
                self.cursor = cursor;
                self.last_action = LastAction::None;
            }
            return;
        }
        if kb.matches(key, "tui.editor.deleteCharBackward") {
            // TS `handleBackspace`: delete one whole grapheme cluster.
            self.last_action = LastAction::None;
            if self.cursor > 0 {
                self.push_undo();
                let mut boundary = 0usize;
                for end in self.grapheme_ends() {
                    if end < self.cursor {
                        boundary = end;
                    } else {
                        break;
                    }
                }
                let chars = self.chars();
                self.value = chars[..boundary]
                    .iter()
                    .chain(chars[self.cursor..].iter())
                    .collect();
                self.cursor = boundary;
            }
            return;
        }
        if kb.matches(key, "tui.editor.deleteCharForward") {
            // TS `handleForwardDelete`: delete one whole grapheme cluster.
            self.last_action = LastAction::None;
            if let Some(end) = self.grapheme_ends().into_iter().find(|e| *e > self.cursor) {
                self.push_undo();
                let chars = self.chars();
                self.value = chars[..self.cursor]
                    .iter()
                    .chain(chars[end..].iter())
                    .collect();
            }
            return;
        }
        if kb.matches(key, "tui.editor.deleteWordBackward") {
            self.delete_word_backward();
            return;
        }
        if kb.matches(key, "tui.editor.deleteWordForward") {
            self.delete_word_forward();
            return;
        }
        if kb.matches(key, "tui.editor.deleteToLineStart") {
            if self.cursor == 0 {
                return;
            }
            self.push_undo();
            let deleted: String = self.chars()[..self.cursor].iter().collect();
            self.kill_push(deleted, true, self.was_kill());
            self.last_action = LastAction::Kill;
            self.value = self.chars()[self.cursor..].iter().collect();
            self.cursor = 0;
            return;
        }
        if kb.matches(key, "tui.editor.deleteToLineEnd") {
            if self.cursor >= self.chars().len() {
                return;
            }
            self.push_undo();
            let deleted: String = self.chars()[self.cursor..].iter().collect();
            self.kill_push(deleted, false, self.was_kill());
            self.last_action = LastAction::Kill;
            self.value = self.chars()[..self.cursor].iter().collect();
            return;
        }
        if kb.matches(key, "tui.editor.yank") {
            let Some(text) = self.kill_ring.last().cloned() else {
                return;
            };
            self.push_undo();
            self.insert_at_cursor(&text);
            self.last_action = LastAction::Yank;
            return;
        }
        if kb.matches(key, "tui.editor.yankPop") {
            if self.last_action != LastAction::Yank || self.kill_ring.len() <= 1 {
                return;
            }
            self.push_undo();
            let prev = self.kill_ring.last().cloned().unwrap_or_default();
            self.delete_before_cursor(prev.chars().count());
            // Rotate the ring, then paste the next-oldest entry.
            if let Some(last) = self.kill_ring.pop() {
                self.kill_ring.insert(0, last);
            }
            let text = self.kill_ring.last().cloned().unwrap_or_default();
            self.insert_at_cursor(&text);
            self.last_action = LastAction::Yank;
            return;
        }
        if kb.matches(key, "tui.editor.cursorLeft") {
            self.last_action = LastAction::None;
            // TS `cursorLeft`: move over one whole grapheme cluster.
            let mut boundary = 0usize;
            for end in self.grapheme_ends() {
                if end < self.cursor {
                    boundary = end;
                } else {
                    break;
                }
            }
            self.cursor = boundary;
            return;
        }
        if kb.matches(key, "tui.editor.cursorRight") {
            self.last_action = LastAction::None;
            // TS `cursorRight`: advance over one whole grapheme cluster.
            if let Some(end) = self.grapheme_ends().into_iter().find(|e| *e > self.cursor) {
                self.cursor = end;
            }
            return;
        }
        if kb.matches(key, "tui.editor.cursorLineStart") {
            self.last_action = LastAction::None;
            self.cursor = 0;
            return;
        }
        if kb.matches(key, "tui.editor.cursorLineEnd") {
            self.last_action = LastAction::None;
            self.cursor = self.chars().len();
            return;
        }
        if kb.matches(key, "tui.editor.cursorWordLeft") {
            self.last_action = LastAction::None;
            self.move_word_backward();
            return;
        }
        if kb.matches(key, "tui.editor.cursorWordRight") {
            self.last_action = LastAction::None;
            self.move_word_forward();
            return;
        }
        // Regular character input (TS `Input.handleInput`'s printable arm):
        // TS reads the raw space byte; the port gets the `space` key id,
        // which `decode_printable` maps back.
        if let Some(character) =
            crate::editor::decode_printable(key).and_then(|text| text.chars().next())
        {
            self.push_type_undo(character);
            self.insert_at_cursor(&character.to_string());
        }
    }

    /// A whole-word paste (bracketed paste, newlines stripped like TS).
    /// Control bytes never reach the value — the editor's `handle_paste`
    /// filters them — so an ESC/OSC sequence riding a paste cannot be
    /// stored in the query and re-emitted to the terminal on the next
    /// render of the field.
    pub(crate) fn paste(&mut self, text: &str) {
        let mut clean = text.replace(['\r', '\n'], "");
        clean = clean.replace('\t', "    ");
        clean = clean.chars().filter(|c| !c.is_control()).collect();
        // A payload that filters to nothing (control-only bytes, empty
        // bracketed paste) changes nothing: no undo step is pushed, so
        // the next undo still undoes the typing (the editor's
        // `handle_paste` rule).
        if clean.is_empty() {
            return;
        }
        self.last_action = LastAction::None;
        self.push_undo();
        self.insert_at_cursor(&clean);
    }

    fn push_type_undo(&mut self, character: char) {
        if crate::width::is_whitespace_char(character) || self.last_action != LastAction::TypeWord {
            self.push_undo();
        }
        self.last_action = LastAction::TypeWord;
    }

    fn insert_at_cursor(&mut self, text: &str) {
        let chars = self.chars();
        let mut value: String = chars[..self.cursor].iter().collect();
        value.push_str(text);
        value.extend(chars[self.cursor..].iter());
        self.value = value;
        self.cursor += text.chars().count();
    }

    fn delete_before_cursor(&mut self, count: usize) {
        let chars = self.chars();
        let delete_from = self.cursor.saturating_sub(count);
        self.value = chars[..delete_from]
            .iter()
            .chain(chars[self.cursor..].iter())
            .collect();
        self.cursor = delete_from;
    }

    fn delete_word_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let was_kill = self.was_kill();
        self.push_undo();
        let old_cursor = self.cursor;
        self.move_word_backward();
        let delete_from = self.cursor;
        self.cursor = old_cursor;
        let deleted: String = self.chars()[delete_from..self.cursor].iter().collect();
        self.kill_push(deleted, true, was_kill);
        self.last_action = LastAction::Kill;
        self.delete_before_cursor(self.cursor - delete_from);
    }

    fn delete_word_forward(&mut self) {
        if self.cursor >= self.chars().len() {
            return;
        }
        let was_kill = self.was_kill();
        self.push_undo();
        let old_cursor = self.cursor;
        self.move_word_forward();
        let delete_to = self.cursor;
        self.cursor = old_cursor;
        let deleted: String = self.chars()[self.cursor..delete_to].iter().collect();
        self.kill_push(deleted, false, was_kill);
        self.last_action = LastAction::Kill;
        let chars = self.chars();
        self.value = chars[..self.cursor]
            .iter()
            .chain(chars[delete_to..].iter())
            .collect();
    }

    /// Word-boundary walk (`moveWordBackwards`): pop the trailing whitespace graphemes of the
    /// before-cursor slice, then the punctuation or word run in front of them. The slice is
    /// segmented standalone, like TS, so a mid-cluster cursor classifies the partial cluster the
    /// same way TS does.
    fn move_word_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before: String = self.chars()[..self.cursor].iter().collect();
        self.cursor = word_walk_start(&before);
    }

    /// Word-boundary walk forward, grapheme by grapheme.
    fn move_word_forward(&mut self) {
        let ends = self.grapheme_ends();
        let mut idx = ends.partition_point(|e| *e <= self.cursor);
        while idx < ends.len() && self.grapheme_is_ws(idx) {
            idx += 1;
        }
        if idx == ends.len() {
            self.cursor = ends.last().copied().unwrap_or(self.cursor);
            return;
        }
        let punctuation_run = self.grapheme_is_punct(idx);
        while idx < ends.len() {
            if punctuation_run {
                if !self.grapheme_is_punct(idx) {
                    break;
                }
            } else if self.grapheme_is_ws(idx) || self.grapheme_is_punct(idx) {
                break;
            }
            idx += 1;
        }
        self.cursor = if idx == 0 { 0 } else { ends[idx - 1] };
    }

    /// Char offsets where each grapheme cluster of the value ends, in order.
    fn grapheme_ends(&self) -> Vec<usize> {
        use unicode_segmentation::UnicodeSegmentation;
        let mut end = 0usize;
        self.value
            .graphemes(true)
            .map(|g| {
                end += g.chars().count();
                end
            })
            .collect()
    }

    /// The `idx`-th grapheme cluster (a full segment, not one char).
    fn grapheme_at(&self, idx: usize) -> String {
        use unicode_segmentation::UnicodeSegmentation;
        self.value
            .graphemes(true)
            .nth(idx)
            .expect("index within the value")
            .to_string()
    }

    fn grapheme_is_ws(&self, idx: usize) -> bool {
        self.grapheme_at(idx).chars().any(is_ws)
    }

    fn grapheme_is_punct(&self, idx: usize) -> bool {
        self.grapheme_at(idx).chars().any(is_punct)
    }
}

fn is_ws(c: char) -> bool {
    crate::width::is_whitespace_char(c)
}

fn is_punct(c: char) -> bool {
    crate::width::is_punctuation_char(c)
}

/// The word walk TS `moveWordBackwards` runs on a before-cursor slice:
/// the char index where the run in front of the trailing whitespace
/// starts, the last grapheme's class deciding whether the run is
/// punctuation or word characters. The slice is segmented standalone,
/// exactly like the TS original, so the run starts at the grapheme that
/// ends the slice; an all-whitespace slice walks to 0. Shared by the
/// search input's cursor walk and the plain-string word deletes that
/// hold the caret at the slice's end.
pub(crate) fn word_walk_start(text: &str) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    let mut graphemes: Vec<&str> = text.graphemes(true).collect();
    while graphemes.last().is_some_and(|g| g.chars().any(is_ws)) {
        graphemes.pop();
    }
    let Some(last) = graphemes.last().copied() else {
        return 0;
    };
    let punctuation_run = last.chars().any(is_punct);
    while let Some(g) = graphemes.last().copied() {
        if punctuation_run {
            if !g.chars().any(is_punct) {
                break;
            }
        } else if g.chars().any(is_ws) || g.chars().any(is_punct) {
            break;
        }
        graphemes.pop();
    }
    graphemes.iter().map(|g| g.chars().count()).sum()
}
