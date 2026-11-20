//! The inline render mode's view half (`docs/tui-inline-mode.md`): which chat entries are final
//! and committed to the terminal's native scrollback, and the live region composed below them.
//!
//! The committed entries are always a PREFIX of the chat: an entry commits once it and every
//! entry above it are final, so the scrollback reads in transcript order and nothing is written
//! twice. The paint half (escape sequences, cursor bookkeeping) is `crate::inline_mode`.

use ratatui::style::Modifier;

use super::AgentView;
use crate::Line;
use crate::chat::{ChatEntry, Detail};

/// A replay (a resize, a detail change, a transcript replacement) and the first commit of a
/// loaded history write at most this many rows: a terminal keeps a bounded scrollback, so rows
/// past it are dead work.
pub(crate) const REPLAY_MAX_ROWS: usize = 2_000;

/// The terminal geometry and detail level the committed rows were laid out at: a change re-lays
/// the whole scrollback out (a replay).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CommitKey {
    width: usize,
    height: usize,
    detail: Detail,
}

/// The scrollback bookkeeping of one inline surface.
#[derive(Debug, Default)]
pub(crate) struct InlineCommit {
    /// Chat entries `[0, committed)` are in the terminal's scrollback.
    committed: usize,
    key: Option<CommitKey>,
    /// The next batch clears the terminal (scrollback included) and re-commits from the top.
    clear: bool,
    /// Rows reached the scrollback since the last clear: only then does a replay owe a clear.
    emitted: bool,
}

impl InlineCommit {
    /// A fresh surface. `scrollback_owned`: an earlier inline surface of this process already
    /// wrote a transcript into the scrollback (a session switch through the agents view), so the
    /// first batch clears it instead of stacking a second transcript under it.
    pub(crate) fn new(scrollback_owned: bool) -> Self {
        Self {
            clear: scrollback_owned,
            emitted: scrollback_owned,
            ..Self::default()
        }
    }

    pub(crate) fn committed(&self) -> usize {
        self.committed
    }

    /// The chat's `range` was replaced by `inserted` entries. Rows already in the scrollback
    /// cannot move: entries spliced in above the committed boundary count as committed (they are
    /// never written), and the boundary follows the entries below it.
    fn note_splice(&mut self, range: std::ops::Range<usize>, inserted: usize) {
        if self.committed == 0 {
            return;
        }
        if range.end <= self.committed {
            self.committed = self.committed - range.len() + inserted;
        } else if range.start < self.committed {
            self.committed = range.start + inserted;
        }
    }

    /// The chat was cleared for a replacement transcript: it re-commits from its first entry,
    /// over a cleared terminal when anything reached the scrollback.
    fn note_clear(&mut self) {
        self.committed = 0;
        if self.emitted {
            self.clear = true;
        }
    }

    /// The chat shrank to `len` entries (the retry collapse pops its last entry).
    fn note_truncate(&mut self, len: usize) {
        self.committed = self.committed.min(len);
    }
}

/// One paint's scrollback work: optionally clear the terminal, then append these rows.
#[derive(Debug, Default)]
pub(crate) struct InlineBatch {
    pub(crate) clear: bool,
    pub(crate) rows: Vec<Line>,
}

/// The inline state an [`AgentView`] carries while the inline mode is on.
#[derive(Debug, Default)]
pub(crate) struct InlineState {
    pub(crate) commit: InlineCommit,
    pub(crate) painter: crate::inline_mode::InlinePainter,
    /// A fullscreen overlay (the transcript overlay, onboarding) holds the alternate screen.
    pub(crate) overlay: bool,
    /// The headless capture's model of the terminal scrollback (plain rows).
    pub(crate) headless_scrollback: Vec<String>,
}

/// Where the committed prefix may grow to: the first entry at or after `from` that is not final
/// stops it. An entry is final once later events cannot change its rows:
///
/// - a streaming assistant message, a queued or running tool card, a running bash card are not;
/// - the LAST entry is held while a turn runs (a retry pops it, a failure decorates it) and
///   while it is a status row (a back-to-back status rewrites it in place);
/// - in brief mode the running turn is held whole (a brief message collapses the turn's
///   earlier assistant text).
pub(super) fn commit_end(
    chat: &[ChatEntry],
    from: usize,
    turn_active: bool,
    held_turn_start: Option<usize>,
) -> usize {
    let mut end = from;
    while let Some(entry) = chat.get(end) {
        let last = end + 1 == chat.len();
        let settled = match entry {
            ChatEntry::Assistant(message) => !message.streaming,
            ChatEntry::Tool(card) => !matches!(
                crate::tool_card::panel_status(card),
                crate::tool_card::PanelStatus::Queued | crate::tool_card::PanelStatus::Running
            ),
            ChatEntry::BashExecution(card) => !card.running,
            ChatEntry::Status { .. } => !last,
            _ => true,
        };
        if !settled
            || (last && turn_active)
            || held_turn_start.is_some_and(|start| turn_active && end >= start)
        {
            break;
        }
        end += 1;
    }
    end
}

impl AgentView {
    /// Turn the inline render mode on for this view (`docs/tui-inline-mode.md`).
    pub(crate) fn enable_inline(&mut self, scrollback_owned: bool) {
        self.inline = Some(Box::new(InlineState {
            commit: InlineCommit::new(scrollback_owned),
            ..InlineState::default()
        }));
    }

    /// Whether this view renders inline.
    pub fn is_inline(&self) -> bool {
        self.inline.is_some()
    }

    pub(crate) fn inline_state(&mut self) -> Option<&mut InlineState> {
        self.inline.as_deref_mut()
    }

    /// The inline surface hands the whole screen to these (they take the alternate screen).
    pub(crate) fn inline_wants_fullscreen(&self) -> bool {
        self.onboarding.is_some() || self.transcript_overlay.is_some()
    }

    pub(super) fn inline_note_splice(&mut self, range: std::ops::Range<usize>, inserted: usize) {
        if let Some(state) = self.inline.as_deref_mut() {
            state.commit.note_splice(range, inserted);
        }
    }

    pub(super) fn inline_note_clear(&mut self) {
        if let Some(state) = self.inline.as_deref_mut() {
            state.commit.note_clear();
        }
    }

    pub(super) fn inline_note_truncate(&mut self) {
        let len = self.chat.len();
        if let Some(state) = self.inline.as_deref_mut() {
            state.commit.note_truncate(len);
        }
    }

    /// Whether a turn (or a compaction, or a retry episode) is running.
    fn inline_turn_active(&self) -> bool {
        self.working.is_some() || self.compaction.is_some() || self.retry.is_some()
    }

    /// The scrollback work this paint owes: the entries that became final since the last batch
    /// (all remaining entries with `force`, the exit's last commit), or the whole transcript over
    /// a cleared terminal after a replacement, a resize, or a detail change. Advances the
    /// committed boundary. `None` when the view is not inline.
    pub(crate) fn inline_commit_batch(
        &mut self,
        width: usize,
        height: usize,
        force: bool,
    ) -> Option<InlineBatch> {
        let key = CommitKey {
            width,
            height,
            detail: self.detail,
        };
        let turn_active = self.inline_turn_active();
        let held_turn_start = self.brief_mode.then(|| {
            self.chat
                .iter()
                .rposition(|entry| matches!(entry, ChatEntry::User { .. }))
                .map_or(0, |index| index + 1)
        });
        let state = self.inline.as_deref_mut()?;
        if state.commit.key.is_some_and(|old| old != key) && state.commit.committed > 0 {
            state.commit.committed = 0;
            state.commit.clear = true;
        }
        state.commit.key = Some(key);
        let clear = std::mem::take(&mut state.commit.clear);
        let from = state.commit.committed;
        let end = if force {
            self.chat.len()
        } else {
            commit_end(&self.chat, from, turn_active, held_turn_start)
        };
        let rows = crate::inline_image::with_text_fallback(|| {
            self.prepare_layout(width);
            self.inline_entry_rows(from, end, width, clear || from == 0)
        });
        let state = self.inline.as_deref_mut()?;
        state.commit.committed = end;
        if clear {
            state.commit.emitted = false;
        }
        if !rows.is_empty() {
            state.commit.emitted = true;
            crate::inline_mode::note_scrollback_owned();
        }
        Some(InlineBatch { clear, rows })
    }

    /// The rows of entries `[from, end)` as the fullscreen transcript lays them out (the splash
    /// leads when `from` is the first entry). `capped`: keep only the last [`REPLAY_MAX_ROWS`],
    /// rendering from the end so a long transcript pays only for what is written.
    fn inline_entry_rows(&self, from: usize, end: usize, width: usize, capped: bool) -> Vec<Line> {
        let limit = if capped { REPLAY_MAX_ROWS } else { usize::MAX };
        let mut blocks: Vec<Vec<Line>> = Vec::new();
        let mut total = 0usize;
        for index in (from..end).rev() {
            if total >= limit {
                break;
            }
            let preceded_by_tool = index > 0 && Self::is_compact_neighbor(&self.chat[index - 1]);
            let rows = self.render_entry(
                index,
                &self.chat[index],
                width,
                index == 0,
                preceded_by_tool,
            );
            total += rows.len();
            blocks.push(rows);
        }
        if from == 0 && end > 0 && total < limit {
            let splash = self.top_section_rows(width);
            total += splash.len();
            blocks.push(splash);
        }
        let mut rows: Vec<Line> = blocks.into_iter().rev().flatten().collect();
        if total > limit {
            rows.drain(..total - limit);
        }
        rows
    }

    /// The live region below the scrollback: the entries not yet committed, the loader, the
    /// action toasts, and the dock (or the picker/selector that replaces it), cropped from the
    /// top to `height` rows. Returns the rows and the hardware cursor within them.
    pub(crate) fn render_inline_live(
        &mut self,
        width: usize,
        height: usize,
    ) -> (Vec<Line>, Option<(usize, usize)>) {
        // No click surface exists inline (mouse tracking stays off): a stale fullscreen record
        // must never drive a click or the history window's paging.
        self.click.clear();
        let committed = self
            .inline
            .as_deref()
            .map_or(0, |state| state.commit.committed());
        let mut rows = crate::inline_image::with_text_fallback(|| {
            self.prepare_layout(width);
            let mut rows = Vec::new();
            if committed == 0 {
                rows.extend(self.top_section_rows(width));
            }
            for index in committed..self.chat.len() {
                let preceded_by_tool =
                    index > 0 && Self::is_compact_neighbor(&self.chat[index - 1]);
                rows.extend(self.render_entry(
                    index,
                    &self.chat[index],
                    width,
                    index == 0,
                    preceded_by_tool,
                ));
            }
            rows.extend(self.render_transcript_tail(width));
            rows
        });
        let style = self
            .theme
            .fg_style(crate::theme::ThemeColor::Accent)
            .add_modifier(Modifier::REVERSED);
        for toast in self.toasts.active(std::time::Instant::now()) {
            rows.push(vec![crate::Span::styled(format!(" {toast} "), style)]);
        }
        let dock_top = rows.len();
        let dock = self.compose_dock(width);
        rows.extend(dock);
        // OSC 133 prompt zones belong to the committed transcript: the live rows repaint every
        // frame and must not mark a prompt each time.
        for row in &mut rows {
            crate::osc133::strip(row);
        }
        let cropped = rows.len().saturating_sub(height);
        rows.drain(..cropped);
        let cursor = if self.dock_owns_cursor() {
            self.dock_cursor
                .and_then(|(row, col)| (dock_top + row).checked_sub(cropped).map(|row| (row, col)))
        } else {
            None
        };
        (rows, cursor)
    }
}

#[cfg(test)]
#[path = "inline_tests.rs"]
mod tests;
