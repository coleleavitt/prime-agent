//! A history too large for the summarizer model's window is summarized in
//! chunks that each fit it: each call reads one chunk and the summary so far
//! (magic-context's historian folds bounded ranges the same way). The
//! 2026-11-21 session switched from a 1M to a 200k model and its overflow
//! compaction sent the whole 423k-token history in one request, which the
//! provider refused; the compaction meant to rescue the session failed for
//! the same reason the session did.
//!
//! Sizes are the chars/4 estimate (`compaction::estimate_tokens`), which
//! undercounts code and JSON, so a request is held to [`WINDOW_SHARE`] of
//! the window.

use pa_types::ai::{AssistantContentBlock, UserContent, UserContentBlock};
use pa_types::session::AgentMessage;

use crate::session_engine::compaction::estimate_tokens;

/// The share of the summarizer's window one request may fill by estimate.
const WINDOW_SHARE: (u64, u64) = (3, 4);
/// Room kept for the prompt text around the conversation (instructions,
/// tags) besides the system prompt the caller counts.
const PROMPT_HEADROOM: u64 = 4_000;
/// The smallest chunk worth a call: below it the window cannot hold the
/// summary so far and any history, and chunking cannot help.
const MIN_CHUNK_TOKENS: u64 = 4_000;
/// The marker left where an oversized text was cut.
const ELIDED: &str = "\n[... cut to fit the summarizer's context window ...]\n";

/// The conversation tokens one chunk may hold for a summarizer whose window
/// is `window`, given the request's fixed parts: the system prompt, the
/// completion budget (twice: the reply, and the summary so far that the
/// next call carries, which is bounded by it) and the recent-state anchor.
/// `None` when the window is unknown or too small to chunk into.
pub(crate) fn chunk_budget(window: u64, fixed: u64, completion: u64) -> Option<u64> {
    let usable = window.checked_mul(WINDOW_SHARE.0)? / WINDOW_SHARE.1;
    let budget = usable
        .checked_sub(fixed)?
        .checked_sub(completion.saturating_mul(2))?
        .checked_sub(PROMPT_HEADROOM)?;
    (budget >= MIN_CHUNK_TOKENS).then_some(budget)
}

/// Whether a single request of `estimate` tokens fits `window`.
pub(crate) fn fits(window: u64, estimate: u64) -> bool {
    window == 0 || estimate <= window.saturating_mul(WINDOW_SHARE.0) / WINDOW_SHARE.1
}

/// `history` in order, split into chunks of at most `budget` estimated
/// tokens. A chunk ends before a message that would overflow it; a message
/// larger than `budget` alone has its texts cut to fit and is a chunk of its
/// own. A chunk never ends between a tool call and its result when the pair
/// fits, so the serialized `#N` pairing stays inside one call.
pub(crate) fn history_chunks(history: &[AgentMessage], budget: u64) -> Vec<Vec<AgentMessage>> {
    let mut chunks: Vec<Vec<AgentMessage>> = Vec::new();
    let mut current: Vec<AgentMessage> = Vec::new();
    let mut current_tokens = 0u64;
    for message in history {
        let message = if estimate_tokens(message) > budget {
            shrink(message, budget)
        } else {
            message.clone()
        };
        let tokens = estimate_tokens(&message);
        if !current.is_empty() && current_tokens + tokens > budget {
            // Keep a trailing tool call with its result: move the call
            // into the next chunk when the pair fits there.
            let carry = matches!(message, AgentMessage::ToolResult(_))
                && matches!(current.last(), Some(AgentMessage::Assistant(_)))
                && current.len() > 1
                && current.last().map_or(0, estimate_tokens) + tokens <= budget;
            let carried = carry.then(|| current.pop()).flatten();
            chunks.push(std::mem::take(&mut current));
            current_tokens = 0;
            if let Some(call) = carried {
                current_tokens += estimate_tokens(&call);
                current.push(call);
            }
        }
        current_tokens += tokens;
        current.push(message);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// `text` cut to at most `max_chars` characters: its head and tail around a
/// marker.
fn cut(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(ELIDED.chars().count());
    let head = keep * 2 / 3;
    let tail = keep - head;
    let mut out: String = text.chars().take(head).collect();
    out.push_str(ELIDED);
    out.extend(text.chars().skip(count - tail));
    out
}

fn cut_blocks(blocks: &mut [UserContentBlock], max_chars: usize) {
    for block in blocks {
        if let UserContentBlock::Text(text) = block {
            text.text = cut(&text.text, max_chars);
        }
    }
}

fn cut_content(content: &mut UserContent, max_chars: usize) {
    match content {
        UserContent::Text(text) => *text = cut(text, max_chars),
        UserContent::Blocks(blocks) => cut_blocks(blocks, max_chars),
    }
}

/// `message` with every text cut so the whole fits `budget` tokens: each of
/// its texts gets an equal share of the budget's characters.
fn shrink(message: &AgentMessage, budget: u64) -> AgentMessage {
    let mut message = message.clone();
    let texts = match &message {
        AgentMessage::User(user) => content_texts(&user.content),
        AgentMessage::Custom(custom) => content_texts(&custom.content),
        AgentMessage::ToolResult(result) => block_texts(&result.content),
        AgentMessage::Assistant(assistant) => assistant.content.len(),
        AgentMessage::BashExecution(_) => 2,
        AgentMessage::BranchSummary(_) | AgentMessage::CompactionSummary(_) => 1,
    };
    let chars = usize::try_from(budget.saturating_mul(4)).unwrap_or(usize::MAX);
    let max_chars = (chars / texts.max(1)).max(ELIDED.len() * 2);
    match &mut message {
        AgentMessage::User(user) => cut_content(&mut user.content, max_chars),
        AgentMessage::Custom(custom) => cut_content(&mut custom.content, max_chars),
        AgentMessage::ToolResult(result) => cut_blocks(&mut result.content, max_chars),
        AgentMessage::Assistant(assistant) => {
            for block in &mut assistant.content {
                match block {
                    AssistantContentBlock::Text(text) => text.text = cut(&text.text, max_chars),
                    AssistantContentBlock::Thinking(thinking) => {
                        thinking.thinking = cut(&thinking.thinking, max_chars);
                    }
                    AssistantContentBlock::ToolCall(_) => {}
                }
            }
        }
        AgentMessage::BashExecution(bash) => {
            bash.command = cut(&bash.command, max_chars);
            bash.output = cut(&bash.output, max_chars);
        }
        AgentMessage::BranchSummary(summary) => summary.summary = cut(&summary.summary, max_chars),
        AgentMessage::CompactionSummary(summary) => {
            summary.summary = cut(&summary.summary, max_chars);
        }
    }
    message
}

fn content_texts(content: &UserContent) -> usize {
    match content {
        UserContent::Text(_) => 1,
        UserContent::Blocks(blocks) => block_texts(blocks),
    }
}

fn block_texts(blocks: &[UserContentBlock]) -> usize {
    blocks
        .iter()
        .filter(|block| matches!(block, UserContentBlock::Text(_)))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> AgentMessage {
        serde_json::from_value(serde_json::json!({
            "role": "user", "content": text, "timestamp": 1
        }))
        .expect("a user message")
    }

    fn tool_result(text: &str) -> AgentMessage {
        serde_json::from_value(serde_json::json!({
            "role": "toolResult", "toolCallId": "c1", "toolName": "bash",
            "content": [{ "type": "text", "text": text }], "isError": false, "timestamp": 1
        }))
        .expect("a tool result")
    }

    fn call() -> AgentMessage {
        serde_json::from_value(serde_json::json!({
            "role": "assistant",
            "content": [{ "type": "toolCall", "id": "c1", "name": "bash", "arguments": {} }],
            "api": "anthropic-messages", "provider": "anthropic", "model": "m",
            "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                       "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } },
            "stopReason": "toolUse", "timestamp": 1
        }))
        .expect("an assistant tool call")
    }

    #[test]
    fn the_budget_leaves_room_for_the_fixed_parts_and_refuses_a_tiny_window() {
        // 200k window: 150k usable, less 10k fixed, 2 * 13k completion, 4k.
        assert_eq!(chunk_budget(200_000, 10_000, 13_000), Some(110_000));
        assert_eq!(chunk_budget(20_000, 10_000, 13_000), None);
        assert_eq!(chunk_budget(0, 0, 0), None);
        assert!(fits(200_000, 150_000));
        assert!(!fits(200_000, 150_001));
        assert!(fits(0, u64::MAX), "an unknown window never chunks");
    }

    #[test]
    fn chunks_keep_order_stay_under_budget_and_lose_nothing() {
        let history: Vec<AgentMessage> = (0..40).map(|n| user(&"x".repeat(400 + n))).collect();
        let chunks = history_chunks(&history, 1_000);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.iter().map(estimate_tokens).sum::<u64>() <= 1_000);
        }
        assert_eq!(
            chunks.concat(),
            history,
            "every message, in order, unchanged"
        );
    }

    #[test]
    fn an_oversized_message_is_cut_to_fit_alone() {
        let huge = tool_result(&format!("{}{}", "a".repeat(50_000), "z".repeat(50_000)));
        let chunks = history_chunks(&[user("go"), huge], 5_000);
        assert_eq!(chunks.len(), 2);
        let cut = &chunks[1][0];
        assert!(estimate_tokens(cut) <= 5_000);
        let AgentMessage::ToolResult(result) = cut else {
            panic!("the tool result stays a tool result")
        };
        let UserContentBlock::Text(text) = &result.content[0] else {
            panic!("text")
        };
        assert!(text.text.starts_with('a') && text.text.ends_with('z'));
        assert!(text.text.contains("cut to fit"));
    }

    #[test]
    fn a_tool_call_moves_to_the_chunk_of_its_result() {
        let history = vec![
            user(&"u".repeat(3_000)),
            call(),
            tool_result(&"r".repeat(1_500)),
        ];
        let chunks = history_chunks(&history, 1_000);
        let last = chunks.last().expect("chunks");
        assert!(matches!(last[0], AgentMessage::Assistant(_)));
        assert!(matches!(last[1], AgentMessage::ToolResult(_)));
        assert_eq!(chunks.concat(), history);
    }
}
