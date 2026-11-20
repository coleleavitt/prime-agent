//! The session side of the full-transcript overlay: open it (`app.transcript.search`,
//! `app.transcript.select`), route its keys and wheel, and carry out what a key asks for — the
//! jump into the main transcript or the copy through the clipboard chain.

use super::{AgentView, KeyEvent, Result, SessionUi, key_event_to_id};
use crate::transcript_overlay::{OverlayAction, OverlayPhase, TranscriptOverlay};

impl SessionUi {
    /// Open the overlay in `phase`, focused on the last chat entry the window shows.
    pub(super) fn open_transcript_overlay(&mut self, phase: OverlayPhase, view: &mut AgentView) {
        view.editor.cancel_autocomplete();
        let focus = match phase {
            OverlayPhase::Select => view.visible_entries().map(|(_, last)| last),
            // A search starts from the end of the transcript (the newest text first).
            OverlayPhase::SearchInput | OverlayPhase::Browse => None,
        };
        match TranscriptOverlay::open(&view.chat, phase, focus) {
            Some(overlay) => view.transcript_overlay = Some(overlay),
            None => self.toast("The transcript has no text yet", view),
        }
        self.dirty = true;
    }

    /// One key while the overlay owns the frame.
    pub(super) fn handle_transcript_overlay_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let Some(overlay) = view.transcript_overlay.as_mut() else {
            return Ok(());
        };
        let action = overlay.handle_key(&id, view.editor.keybindings());
        self.dirty = true;
        match action {
            OverlayAction::None => {}
            OverlayAction::Close => view.transcript_overlay = None,
            OverlayAction::Jump { entry, query } => {
                view.transcript_overlay = None;
                if view.reveal_entry(entry, query.as_deref()).is_some() {
                    // F3 / Shift+F3 keep walking the same search in the main transcript.
                    self.search_query = query;
                }
            }
            OverlayAction::Copy(text) => {
                view.transcript_overlay = None;
                // The overlay copies Markdown source (`transcript_overlay::copy`).
                self.copy_markdown(&text, "selection", view);
            }
            OverlayAction::EmptyCopy => self.toast("Nothing to copy on those lines", view),
        }
        Ok(())
    }

    /// One wheel step while the overlay is open; `true` when the overlay took it.
    pub(super) fn transcript_overlay_wheel(&mut self, delta: isize, view: &mut AgentView) -> bool {
        let Some(overlay) = view.transcript_overlay.as_mut() else {
            return false;
        };
        overlay.wheel(delta * 3);
        self.dirty = true;
        true
    }
}
