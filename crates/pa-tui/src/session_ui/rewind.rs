//! `/rewind` and Esc Esc: the picker over the session's prompts and the
//! restore it confirms (the daemon's `get_rewind_checkpoints` / `rewind`,
//! capability `rewind`).

use super::{
    AgentView,
    DaemonCommand,
    Duration,
    KeyEvent,
    Map,
    Result,
    SessionUi,
    UI_REQUEST_TIMEOUT_MS,
    Value,
    key_event_to_id,
};
use crate::rewind_selector::{
    RewindCheckpoint,
    RewindOption,
    RewindSelector,
    RewindSelectorAction,
};

/// The daemon capability behind `/rewind`.
const REWIND_CAPABILITY: &str = "rewind";

impl SessionUi {
    /// Open the `/rewind` picker; a daemon without it gets the `/tree`
    /// selector, the closest navigation it has.
    pub(super) async fn open_rewind_or_tree(&mut self, view: &mut AgentView) -> Result<()> {
        if !self.client.supports_server_capability(REWIND_CAPABILITY) {
            return self.open_tree_selector(view, None).await;
        }
        let data = match self
            .bounded_request(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                DaemonCommand::GetRewindCheckpoints {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    rest: Map::default(),
                },
            )
            .await
        {
            Ok(data) => data,
            Err(error) => {
                self.note(&format!("rewind unavailable: {error:#}"), view);
                return Ok(());
            }
        };
        view.rewind_selector = Some(RewindSelector::new(RewindCheckpoint::from_response(&data)));
        self.dirty = true;
        Ok(())
    }

    /// One key press while the picker is open.
    pub(super) async fn handle_rewind_selector_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let action = {
            let Some(selector) = view.rewind_selector.as_mut() else {
                return Ok(());
            };
            let kb = view.editor.keybindings();
            selector.handle_key(kb, &id)
        };
        match action {
            RewindSelectorAction::None => {}
            RewindSelectorAction::Cancel => view.rewind_selector = None,
            RewindSelectorAction::Rewind { entry_id, option } => {
                view.rewind_selector = None;
                self.rewind(&entry_id, option, view).await?;
            }
        }
        self.dirty = true;
        Ok(())
    }

    async fn rewind(
        &mut self,
        entry_id: &str,
        option: RewindOption,
        view: &mut AgentView,
    ) -> Result<()> {
        let (restore_code, restore_conversation, summarize) = match option {
            RewindOption::Both => (true, true, false),
            RewindOption::Conversation => (false, true, false),
            RewindOption::Code => (true, false, false),
            RewindOption::Summarize => (false, false, true),
            RewindOption::Nevermind => return Ok(()),
        };
        if summarize {
            self.note("Summarizing\u{2026}", view);
        }
        let result = self
            .bounded_request(
                // A summary is a model call, like a tree move's.
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS * 3),
                DaemonCommand::Rewind {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    entry_id: entry_id.to_string(),
                    restore_code: Some(restore_code),
                    restore_conversation: Some(restore_conversation),
                    summarize: Some(summarize),
                    custom_instructions: None,
                    force: None,
                    rest: Map::default(),
                },
            )
            .await;
        let data = match result {
            Ok(data) => data,
            Err(error) => {
                self.note(&format!("{error:#}"), view);
                return Ok(());
            }
        };
        if let Some(conversation) = data.get("conversation") {
            if conversation.get("aborted").and_then(Value::as_bool) == Some(true) {
                self.note("Summarization cancelled", view);
                return Ok(());
            }
            self.rebuild_transcript(view).await;
            // Claude Code puts the prompt back in the input to edit and resend.
            let prompt = conversation
                .get("editorText")
                .and_then(Value::as_str)
                .filter(|_| restore_conversation);
            restore_editor_after_move(view, prompt, conversation);
        }
        // One status row: a later note replaces an earlier one.
        let notes = rewind_notes(&data, restore_conversation, summarize);
        if !notes.is_empty() {
            self.note(&notes.join("; "), view);
        }
        self.dirty = true;
        Ok(())
    }
}

/// The editor after a conversation move: the moved-over `prompt` when the
/// editor is empty, then the input the user had queued on the abandoned
/// branch (the daemon's `restoredQueuedText`, absent from older daemons)
/// below whatever the editor holds.
pub(super) fn restore_editor_after_move(view: &mut AgentView, prompt: Option<&str>, data: &Value) {
    let mut text = view.editor.get_text();
    if let Some(prompt) = prompt
        && text.trim().is_empty()
    {
        text = prompt.to_string();
    }
    if let Some(queued) = data
        .get("restoredQueuedText")
        .and_then(Value::as_str)
        .filter(|queued| !queued.trim().is_empty())
    {
        text = if text.trim().is_empty() {
            queued.to_string()
        } else {
            format!("{}\n\n{queued}", text.trim_end())
        };
    }
    if text != view.editor.get_text() {
        view.editor.set_text(&text);
    }
}

/// The status lines a finished rewind leaves: what the code restore did
/// (and skipped, with why), then the conversation's move.
pub(super) fn rewind_notes(data: &Value, conversation: bool, summarize: bool) -> Vec<String> {
    let mut notes = Vec::new();
    let paths = |code: &Value, key: &str| -> usize {
        code.get(key).and_then(Value::as_array).map_or(0, Vec::len)
    };
    if let Some(code) = data.get("code") {
        let changed = paths(code, "restored") + paths(code, "deleted");
        notes.push(match changed {
            0 => "The code has not changed (nothing was restored)".to_string(),
            1 => "Restored the code: 1 file".to_string(),
            count => format!("Restored the code: {count} files"),
        });
        for skipped in code
            .get("skipped")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let path = skipped.get("path").and_then(Value::as_str).unwrap_or("?");
            let reason = skipped.get("reason").and_then(Value::as_str).unwrap_or("");
            notes.push(format!("Skipped {path}: {reason}"));
        }
    }
    if let Some(error) = data.get("codeError").and_then(Value::as_str) {
        notes.push(format!("Failed to restore the code: {error}"));
    }
    if data.get("conversation").is_some() {
        notes.push(if summarize {
            "Summarized the conversation from the selected point".to_string()
        } else if conversation {
            "Restored the conversation to before the selected message".to_string()
        } else {
            "Moved to the selected point".to_string()
        });
    }
    // The harness step of a conversation rewind (absent from older daemons
    // and when the rewound turns refined nothing).
    if let Some(harness) = data.get("harness") {
        let refinements = |count: usize| {
            if count == 1 {
                "1 refinement".to_string()
            } else {
                format!("{count} refinements")
            }
        };
        let rolled_back = paths(harness, "rolledBack");
        if rolled_back > 0 {
            notes.push(format!(
                "Rolled back {} from the rewound turns",
                refinements(rolled_back)
            ));
        }
        let kept = paths(harness, "kept");
        if kept > 0 {
            let mut reasons: Vec<&str> = Vec::new();
            for reason in harness
                .get("kept")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|kept| kept.get("reason").and_then(Value::as_str))
            {
                if !reasons.contains(&reason) {
                    reasons.push(reason);
                }
            }
            notes.push(format!(
                "Kept {} ({})",
                refinements(kept),
                reasons.join("; ")
            ));
        }
        if let Some(error) = harness.get("error").and_then(Value::as_str) {
            notes.push(format!("Refinements not rolled back: {error}"));
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::rewind_notes;

    #[test]
    fn a_rewind_notes_the_refinements_it_rolled_back_and_kept() {
        let data = json!({
            "conversation": {},
            "harness": {
                "rolledBack": [{ "id": "refine_1", "summary": "s", "scope": "local", "edits": 1 }],
                "kept": [
                    { "id": "refine_2", "summary": "s", "scope": "global", "reason": "global" },
                    { "id": "refine_3", "summary": "s", "scope": "global", "reason": "global" },
                ],
            },
        });
        assert_eq!(
            rewind_notes(&data, /*conversation*/ true, /*summarize*/ false),
            vec![
                "Restored the conversation to before the selected message".to_string(),
                "Rolled back 1 refinement from the rewound turns".to_string(),
                "Kept 2 refinements (global)".to_string(),
            ]
        );
    }
}
