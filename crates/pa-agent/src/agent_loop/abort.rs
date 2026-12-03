//! Abort and settlement helpers for the agent loop: the `raceWithAbort`
//! wrapper, `settlePostTurn`, `pollMessagesUnlessAborted`, and aborted
//! assistant-message construction.

use std::future::Future;

use super::{AgentLoopConfig, PollMessagesFn};
use crate::abort::{ABORT_ERROR_MESSAGE, AbortSignal, is_abort_error};
use crate::types::{AgentMessage, AssistantContent, AssistantMessage, StopReason};

pub(crate) async fn race_with_abort<T>(
    operation: impl Future<Output = anyhow::Result<T>>,
    signal: Option<&AbortSignal>,
) -> anyhow::Result<T> {
    match signal {
        None => operation.await,
        Some(signal) => crate::abort::race_with_abort(operation, signal)
            .await
            .and_then(|result| result),
    }
}

pub(crate) enum PostTurnResult<T> {
    Completed(T),
    Aborted,
}

/// Abort rejections collapse into `Aborted`; every other error propagates.
pub(crate) async fn settle_post_turn<T>(
    operation: impl Future<Output = anyhow::Result<T>>,
    signal: Option<&AbortSignal>,
) -> anyhow::Result<PostTurnResult<T>> {
    match operation.await {
        Ok(value) => Ok(PostTurnResult::Completed(value)),
        Err(error) => {
            if signal.is_some_and(AbortSignal::is_aborted) && is_abort_error(&error) {
                Ok(PostTurnResult::Aborted)
            } else {
                Err(error)
            }
        }
    }
}

pub(crate) async fn poll_messages_unless_aborted(
    poll: Option<&PollMessagesFn>,
    signal: Option<&AbortSignal>,
) -> anyhow::Result<Vec<AgentMessage>> {
    let Some(poll) = poll else {
        return Ok(Vec::new());
    };
    if signal.is_some_and(AbortSignal::is_aborted) {
        return Ok(Vec::new());
    }
    race_with_abort(poll(), signal).await
}

fn clone_assistant_content(content: &[AssistantContent]) -> Vec<AssistantContent> {
    content
        .iter()
        .map(|part| match part {
            // TS clones the arguments object per toolCall; Value::clone is a
            // full copy, which is at least as safe.
            AssistantContent::ToolCall(tool_call) => AssistantContent::ToolCall(tool_call.clone()),
            AssistantContent::Text(text) => AssistantContent::Text(text.clone()),
            AssistantContent::Thinking(thinking) => AssistantContent::Thinking(thinking.clone()),
        })
        .collect()
}

pub(crate) fn create_aborted_assistant_message(
    config: &AgentLoopConfig,
    partial_message: Option<&AssistantMessage>,
) -> AssistantMessage {
    match partial_message {
        Some(partial) => aborted_from_partial(partial),
        None => AssistantMessage {
            content: vec![AssistantContent::Text(crate::types::TextContent {
                text: String::new(),
                text_signature: None,
            })],
            api: config.model.api.clone(),
            provider: config.model.provider.clone(),
            model: config.model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: crate::types::Usage::zero(),
            stop_reason: StopReason::Aborted,
            stop_reason_raw: None,
            error_message: Some(ABORT_ERROR_MESSAGE.to_string()),
            timestamp: crate::now_ms(),
            discarded_usage: None,
        },
    }
}

/// The aborted message of a request that had started streaming: what arrived
/// so far, and the response identity and usage the provider reported before
/// the abort (the request's prompt tokens were billed whether or not it
/// finished).
fn aborted_from_partial(partial: &AssistantMessage) -> AssistantMessage {
    AssistantMessage {
        content: clone_assistant_content(&partial.content),
        api: partial.api.clone(),
        provider: partial.provider.clone(),
        model: partial.model.clone(),
        response_model: partial.response_model.clone(),
        response_id: partial.response_id.clone(),
        diagnostics: None,
        usage: partial.usage.clone(),
        stop_reason: StopReason::Aborted,
        stop_reason_raw: None,
        error_message: Some(ABORT_ERROR_MESSAGE.to_string()),
        timestamp: crate::now_ms(),
        discarded_usage: None,
    }
}

#[cfg(test)]
mod tests {
    use super::aborted_from_partial;
    use crate::types::{AssistantContent, AssistantMessage, StopReason, ThinkingContent, Usage};

    #[test]
    fn an_aborted_stream_keeps_its_usage_and_response_id() {
        let mut usage = Usage::zero();
        usage.input = 12;
        usage.cache_read = 3400;
        usage.cache_write = 56;
        usage.total_tokens = 3468;
        let partial = AssistantMessage {
            content: vec![AssistantContent::Thinking(ThinkingContent {
                thinking: "working".to_owned(),
                thinking_signature: None,
                redacted: None,
            })],
            api: "anthropic-messages".to_owned(),
            provider: "anthropic".to_owned(),
            model: "claude-opus-5-5".to_owned(),
            response_model: Some("claude-opus-5-5".to_owned()),
            response_id: Some("msg_1".to_owned()),
            diagnostics: None,
            usage,
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 1,
            discarded_usage: None,
        };
        let aborted = aborted_from_partial(&partial);
        assert_eq!(aborted.stop_reason, StopReason::Aborted);
        assert_eq!(aborted.usage.input, 12);
        assert_eq!(aborted.usage.cache_read, 3400);
        assert_eq!(aborted.usage.total_tokens, 3468);
        assert_eq!(aborted.response_id.as_deref(), Some("msg_1"));
        assert_eq!(aborted.content.len(), 1);
    }
}
