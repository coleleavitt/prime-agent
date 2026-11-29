//! Per-card expansion (the TS components' private `expanded`):
//! `toggled_cards` holds the indices whose card a click flipped away
//! from the conversation level (XOR), so new entries, rebuilds, and
//! the Ctrl+O reset need no code.

use super::AgentView;
use crate::chat::Detail;

impl AgentView {
    /// The detail one entry's card renders at: the conversation level,
    /// flipped for the entries a click toggled away from it. Exact for
    /// both sides: the never-toggled entries get `self.detail` (a click
    /// can only toggle the kinds `transcript_click_target` matches),
    /// and the card renderers read this `Detail` only through
    /// `tool_output_expanded()`. The level's other readers never see the
    /// flip: thinking blocks belong to rows no click can toggle, and the
    /// ipython card's edit diffs read the conversation level (`self.detail`)
    /// passed beside this one.
    #[must_use]
    pub(super) fn entry_detail(&self, index: usize) -> Detail {
        if self.toggled_cards.contains(&index) {
            if self.detail.tool_output_expanded() {
                Detail::Overview
            } else {
                Detail::All
            }
        } else {
            self.detail
        }
    }

    /// Toggle the clicked card's own expansion; the invalidation rides the in-place-mutation
    /// path, so a paused window keeps its absolute row while the clicked card grows or shrinks.
    pub(crate) fn toggle_card_expansion(&mut self, index: usize) {
        self.prepare_entry_mutation(index);
        if !self.toggled_cards.remove(&index) {
            self.toggled_cards.insert(index);
        }
        self.mark_entry_stale(index);
    }

    /// The Ctrl+O cycle (`app.tools.expand`, TS `toggleToolOutputExpansion` +
    /// `applyChatExpansion`): step the conversation level and reset every card to it — the
    /// flips are XOR-ed against the level. The stale-mark is required: a toggled entry's cache
    /// slot holds its flipped rows.
    pub(crate) fn cycle_detail(&mut self) {
        for index in std::mem::take(&mut self.toggled_cards) {
            self.mark_entry_stale(index);
        }
        self.detail = self.detail.next();
    }
}
