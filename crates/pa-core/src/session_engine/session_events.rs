//! The TS `session_event` wire shape of one agent-loop event: one
//! serializer, one source of truth (shared by the json print stream's
//! per-line events and the RPC mode's forwarded session events).

use pa_agent::stream::AssistantMessageEvent;
use pa_agent::types::AgentEvent;

use super::provider_adapter::json_round_trip;

/// The wire shape of one streaming delta (the TS `AssistantMessageEvent` as the daemon
/// wire carries it: `partial` dropped — the event's `message` field already carries it).
/// Terminal `start`/`done`/`error` events never ride a `message_update`, so they map to `None`.
#[must_use]
pub fn assistant_message_event_json(event: &AssistantMessageEvent) -> Option<serde_json::Value> {
    use pa_agent::stream::AssistantMessageEvent as StreamEvent;
    Some(match event {
        StreamEvent::TextStart { content_index, .. } => serde_json::json!({
            "type": "text_start",
            "contentIndex": content_index,
        }),
        StreamEvent::TextDelta {
            content_index,
            delta,
            ..
        } => serde_json::json!({
            "type": "text_delta",
            "contentIndex": content_index,
            "delta": delta,
        }),
        StreamEvent::TextEnd {
            content_index,
            content,
            ..
        } => serde_json::json!({
            "type": "text_end",
            "contentIndex": content_index,
            "content": content,
        }),
        StreamEvent::ThinkingStart { content_index, .. } => serde_json::json!({
            "type": "thinking_start",
            "contentIndex": content_index,
        }),
        StreamEvent::ThinkingDelta {
            content_index,
            delta,
            ..
        } => serde_json::json!({
            "type": "thinking_delta",
            "contentIndex": content_index,
            "delta": delta,
        }),
        StreamEvent::ThinkingEnd {
            content_index,
            partial,
            ..
        } => serde_json::json!({
            "type": "thinking_end",
            "contentIndex": content_index,
            "content": thinking_block_text(partial, *content_index),
        }),
        StreamEvent::ToolCallStart { content_index, .. } => serde_json::json!({
            "type": "toolcall_start",
            "contentIndex": content_index,
        }),
        StreamEvent::ToolCallDelta {
            content_index,
            delta,
            ..
        } => serde_json::json!({
            "type": "toolcall_delta",
            "contentIndex": content_index,
            "delta": delta,
        }),
        StreamEvent::ToolCallEnd {
            content_index,
            tool_call,
            ..
        } => {
            // The TS tool-call block carries its `type: "toolCall"` tag in
            // the event payload.
            let mut value = serde_json::json!({
                "type": "toolCall",
                "id": tool_call.id,
                "name": tool_call.name,
                "arguments": tool_call.arguments,
            });
            if let Some(signature) = &tool_call.thought_signature {
                value["thoughtSignature"] = serde_json::json!(signature);
            }
            serde_json::json!({
                "type": "toolcall_end",
                "contentIndex": content_index,
                "toolCall": value,
            })
        }
        StreamEvent::Start { .. } | StreamEvent::Done { .. } | StreamEvent::Error { .. } => {
            return None;
        }
    })
}

/// The thinking text of one partial message block (the loop's thinking-end event drops
/// the content; the partial still carries the accumulated text).
fn thinking_block_text(
    partial: &pa_agent::types::AssistantMessage,
    content_index: usize,
) -> String {
    partial
        .content
        .get(content_index)
        .map(|block| match block {
            pa_agent::types::AssistantContent::Thinking(thinking) => thinking.thinking.clone(),
            _ => String::new(),
        })
        .unwrap_or_default()
}

/// Serialize one loop event to the TS `session_event` wire shape.
pub fn agent_event_json(event: &AgentEvent) -> Option<serde_json::Value> {
    fn message_value(value: &pa_agent::types::AgentMessage) -> serde_json::Value {
        serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
    }
    let value = match event {
        AgentEvent::AgentStart => serde_json::json!({ "type": "agent_start" }),
        AgentEvent::AgentEnd { messages } => serde_json::json!({
            "type": "agent_end",
            "messages": messages.iter().map(message_value).collect::<Vec<_>>(),
        }),
        AgentEvent::TurnStart => serde_json::json!({ "type": "turn_start" }),
        AgentEvent::TurnEnd {
            message,
            tool_results,
        } => serde_json::json!({
            "type": "turn_end",
            "message": message_value(message),
            "toolResults": tool_results.iter().map(|r| json_round_trip(r).unwrap_or(serde_json::Value::Null)).collect::<Vec<_>>(),
        }),
        AgentEvent::MessageStart { message: m } => serde_json::json!({
            "type": "message_start",
            "message": message_value(m),
        }),
        AgentEvent::MessageUpdate {
            message,
            assistant_message_event,
        } => {
            // The TS wire carries the slimmed delta event (the daemon drops
            // the nested `partial` copy; `message` already carries it).
            let delta = assistant_message_event_json(assistant_message_event)?;
            serde_json::json!({
                "type": "message_update",
                "message": message_value(message),
                "assistantMessageEvent": delta,
            })
        }
        AgentEvent::MessageEnd { message: m } => serde_json::json!({
            "type": "message_end",
            "message": message_value(m),
        }),
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => serde_json::json!({
            "type": "tool_execution_start",
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "args": args,
        }),
        AgentEvent::ToolExecutionProgress {
            tool_call_id,
            tool_name,
            elapsed_ms,
        } => serde_json::json!({
            "type": "tool_execution_progress",
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "elapsedMs": elapsed_ms,
        }),
        AgentEvent::ToolExecutionUpdate {
            tool_call_id,
            tool_name,
            args,
            partial_result,
        } => serde_json::json!({
            "type": "tool_execution_update",
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "args": args,
            "partialResult": json_round_trip(partial_result).unwrap_or(serde_json::Value::Null),
        }),
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            is_error,
        } => serde_json::json!({
            "type": "tool_execution_end",
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "result": json_round_trip(result).unwrap_or(serde_json::Value::Null),
            "isError": is_error,
        }),
    };
    Some(value)
}
