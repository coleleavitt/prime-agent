//! Dropped-tool-call recovery (upstream #2530, TS `tool-intent-recovery.ts`):
//! the eligibility rule for a reply that reported a tool call and delivered
//! none, and the hidden model-facing row the one retry turn carries. The
//! agent loop owns the once-per-run bound and the tool-choice override; the
//! embedding that owns the queue/goal/autonomous policy installs the hook.

/// The custom type of the hidden recovery row.
pub const TOOL_INTENT_RECOVERY_CUSTOM_TYPE: &str = "tool_intent_recovery";

/// The recovery row's model-facing text (TS `createToolIntentRecoveryMessage`).
pub const TOOL_INTENT_RECOVERY_TEXT: &str = "Your previous reply ended before it was complete. If you were about to call a tool, call it now within the user's existing instructions and permissions; otherwise finish the reply. Do not repeat the preamble.";

/// The hidden (`display: false`) recovery row the retry turn delivers.
///
/// # Panics
///
/// Never in practice: a plain custom message always serializes.
#[must_use]
pub fn tool_intent_recovery_row(timestamp: u64) -> pa_agent::types::AgentMessage {
    let custom = pa_types::session::CustomMessage {
        custom_type: TOOL_INTENT_RECOVERY_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(TOOL_INTENT_RECOVERY_TEXT.to_string()),
        display: false,
        details: None,
        timestamp,
        rest: serde_json::Map::default(),
    };
    pa_agent::types::AgentMessage::Custom(pa_agent::types::CustomAgentMessage {
        role: "custom".to_string(),
        payload: serde_json::to_value(&custom).expect("recovery row payload serializes"),
    })
}

/// Whether `message` is a finish eligible for the one retry (TS
/// `isDroppedToolCallStop`): no delivered tool call, and either `toolUse`
/// (any model) or `length` on a model whose catalog compat sets
/// `retryOnTruncatedToolCall`. A plain `stop` never qualifies.
#[must_use]
pub fn is_dropped_tool_call_stop(
    message: &pa_agent::types::AssistantMessage,
    model: Option<&pa_types::ai::Model>,
) -> bool {
    if !message.tool_calls().is_empty() {
        return false;
    }
    match message.stop_reason {
        pa_agent::types::StopReason::ToolUse => true,
        pa_agent::types::StopReason::Length => model.is_some_and(retries_on_truncated_tool_call),
        pa_agent::types::StopReason::Stop
        | pa_agent::types::StopReason::Error
        | pa_agent::types::StopReason::Aborted => false,
    }
}

fn retries_on_truncated_tool_call(model: &pa_types::ai::Model) -> bool {
    model.api == "openai-completions"
        && model.compat.as_ref().is_some_and(|compat| {
            compat.raw.get("retryOnTruncatedToolCall") == Some(&serde_json::Value::Bool(true))
        })
}
