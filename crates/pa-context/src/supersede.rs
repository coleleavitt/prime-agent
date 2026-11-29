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
