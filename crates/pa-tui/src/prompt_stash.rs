//! Client-owned prompt stash store: the per-session editor-draft stash one TUI process shares
//! across its chat views. A draft left on a session switch belongs to the session it was typed in —
//! the store keeps it keyed by the session's stable id, and a chat that reopens the session puts it
//! back, queuing a new head in front of an unrestored draft so a chain of switches never drops an
//! older draft.

use std::collections::HashMap;

use crate::editor::EditorPasteSnapshot;
use crate::image_load::LoadedImage;

/// One stashed editor draft: the marker text plus the collapsed-paste and image registries its
/// markers reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptStash {
    pub text: String,
    /// The collapsed pastes the text's markers reference: without it a restored
    /// draft's paste markers would stay literal instead of expanding on submit.
    pub paste_snapshot: Option<EditorPasteSnapshot>,
    /// The referenced images, in marker order, keyed by marker id.
    pub images: Vec<(u64, LoadedImage)>,
    /// The auto-stash of a session switch: restored into the editor the next
    /// time the session's chat opens.
    pub restore_on_open: bool,
}

/// One session's stash state: the head draft plus the drafts queued behind it. Only the head
/// restores on open; a restore pops it and promotes the queue's next draft to the head.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PromptStashState {
    pub stash: Option<PromptStash>,
    pub queued_stashes: Vec<PromptStash>,
}

impl PromptStashState {
    /// Whether the state holds no draft at all (the release condition).
    pub(crate) fn is_empty(&self) -> bool {
        self.stash.is_none() && self.queued_stashes.is_empty()
    }

    /// Stash `draft` as the session's head: an existing unrestored head (and
    /// its queue) lines up behind it, keeping its own restore semantics.
    pub fn stash_draft_head(&mut self, draft: PromptStash) {
        let mut ordered = Vec::with_capacity(self.queued_stashes.len() + 1);
        if let Some(existing) = self.stash.take() {
            ordered.push(existing);
        }
        ordered.append(&mut self.queued_stashes);
        self.stash = Some(draft);
        self.queued_stashes = ordered;
    }

    /// Take the head draft whatever its restore semantics, promoting the
    /// next queued draft to the head (TS `restorePromptStashIfEditorEmpty`
    /// with the default `stash` argument — the manual `app.prompt.stash`
    /// arm and the post-submit restore: the key or an admitted submit
    /// returns whatever draft the session holds, manual or auto). The
    /// caller owns the editor-empty condition.
    pub fn take_head(&mut self) -> Option<PromptStash> {
        let head = self.stash.take();
        self.stash = if self.queued_stashes.is_empty() {
            None
        } else {
            Some(self.queued_stashes.remove(0))
        };
        head
    }

    /// Take the head draft when it is a restore-on-open auto-stash (a manual stash never lands on
    /// an open or a switch — only its own key restores it), promoting the next queued draft. The
    /// caller owns the editor-empty condition.
    pub fn take_head_restore_on_open(&mut self) -> Option<PromptStash> {
        if !self
            .stash
            .as_ref()
            .is_some_and(|stash| stash.restore_on_open)
        {
            return None;
        }
        self.take_head()
    }
}

/// The per-process store: each chat binds the state of the session it renders; a binding that ends
/// up empty releases with it. Entry identity is the map slot, so a release can only drop the state
/// the binding created.
#[derive(Debug, Default)]
pub struct PromptStashStore {
    states: HashMap<String, PromptStashState>,
}

impl PromptStashStore {
    /// The state of `session_id`, created empty on first touch.
    pub(crate) fn for_session(&mut self, session_id: &str) -> &mut PromptStashState {
        self.states.entry(session_id.to_string()).or_default()
    }

    /// Release `session_id` when its state is empty; a session holding drafts
    /// keeps them for the next view that binds it.
    pub(crate) fn release(&mut self, session_id: &str) {
        if self
            .states
            .get(session_id)
            .is_some_and(PromptStashState::is_empty)
        {
            self.states.remove(session_id);
        }
    }
}
