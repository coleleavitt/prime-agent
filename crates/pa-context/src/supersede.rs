//! Superseded tool outputs (magic-context's deduplication, widened from one
//! assistant message to the whole conversation): when the same tool runs
//! again with the same arguments (a file read twice, a command re-run),
//! only the newest output is current, so the older ones drop. Applied only
//! on a pass that already rewrites the cache, so it costs no rewrite of its
//! own.

use std::collections::{HashMap, HashSet};

use pa_agent::types::{AgentMessage, AssistantContent, Message};

/// The tags of tool outputs a later call with the same tool and arguments
/// superseded, oldest first. A group whose newest output is an error keeps
/// its older outputs (the last good one may be the one that matters), and
/// `protected` tags are never returned.
pub(crate) fn superseded(
    messages: &[AgentMessage],
    tags: &[Option<u32>],
    protected: &HashSet<u32>,
) -> Vec<u32> {
    let mut calls: HashMap<&str, String> = HashMap::new();
    for message in messages {
        if let AgentMessage::Standard(Message::Assistant(assistant)) = message {
            for content in &assistant.content {
                if let AssistantContent::ToolCall(call) = content {
                    calls.insert(
                        call.id.as_str(),
                        format!("{}\u{0}{}", call.name, call.arguments),
                    );
                }
            }
        }
    }
    // Per call fingerprint, its outputs in order: (tag, is_error).
    let mut groups: HashMap<&str, Vec<(u32, bool)>> = HashMap::new();
    for (message, tag) in messages.iter().zip(tags) {
        if let (AgentMessage::Standard(Message::ToolResult(result)), Some(tag)) = (message, tag)
            && let Some(fingerprint) = calls.get(result.tool_call_id.as_str())
        {
            groups
                .entry(fingerprint.as_str())
                .or_default()
                .push((*tag, result.is_error));
        }
    }
    let mut out: Vec<u32> = groups
        .into_values()
        .filter(|outputs| outputs.last().is_some_and(|(_, is_error)| !is_error))
        .flat_map(|outputs| {
            let older = outputs.len().saturating_sub(1);
            outputs.into_iter().take(older).map(|(tag, _)| tag)
        })
        .filter(|tag| !protected.contains(tag))
        .collect();
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use pa_agent::types::{ToolResultContent, ToolResultMessage};

    use super::*;
    use crate::message::tests::user;

    fn call(id: &str, code: &str, timestamp: i64) -> AgentMessage {
        let mut message = crate::message::tests::assistant("", Some(id), timestamp);
        if let AgentMessage::Standard(Message::Assistant(assistant)) = &mut message
            && let Some(AssistantContent::ToolCall(call)) = assistant.content.last_mut()
        {
            call.arguments = serde_json::json!({ "code": code });
        }
        message
    }

    fn result(id: &str, text: &str, is_error: bool, timestamp: i64) -> AgentMessage {
        AgentMessage::Standard(Message::ToolResult(ToolResultMessage {
            tool_call_id: id.to_string(),
            tool_name: "python_repl".to_string(),
            content: vec![ToolResultContent::text(text)],
            details: None,
            is_error,
            timestamp,
        }))
    }

    fn tags_of(messages: &[AgentMessage]) -> Vec<Option<u32>> {
        let mut next = 0;
        messages
            .iter()
            .map(|message| {
                matches!(
                    message,
                    AgentMessage::Standard(Message::User(_) | Message::ToolResult(_))
                )
                .then(|| {
                    next += 1;
                    next
                })
            })
            .collect()
    }

    /// A re-run keeps only its newest output; distinct calls, an error
    /// newest and protected tags keep theirs.
    #[test]
    fn only_the_newest_run_of_a_call_stays() {
        let messages = vec![
            user("task", 0), // 1
            call("a1", "cat('f.rs')", 1),
            result("a1", "v1", false, 2), // 2
            call("b1", "git_status()", 3),
            result("b1", "clean", false, 4), // 3
            call("a2", "cat('f.rs')", 5),
            result("a2", "v2", false, 6), // 4
            call("b2", "git_status()", 7),
            result("b2", "fatal", true, 8), // 5
            call("c1", "ls()", 9),
            result("c1", "x", false, 10), // 6
            call("a3", "cat('f.rs')", 11),
            result("a3", "v3", false, 12), // 7
        ];
        let tags = tags_of(&messages);
        assert_eq!(superseded(&messages, &tags, &HashSet::new()), [2, 4]);
        assert_eq!(
            superseded(&messages, &tags, &HashSet::from([4])),
            [2],
            "a protected tag stays"
        );
    }
}
