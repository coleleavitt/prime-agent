//! Anthropic Messages conversion: content blocks, messages, and tools.

use serde_json::{Map, Value, json};

use crate::providers::anthropic::{CacheControl, get_anthropic_compat, to_claude_code_name};
use crate::types::{
    AssistantContent,
    Context,
    Message,
    Model,
    StopReason,
    Tool,
    UserMessageContent,
    UserOrToolContent,
};
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;

pub(crate) fn normalize_tool_call_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

pub(crate) fn convert_content_blocks(content: &[UserOrToolContent]) -> Value {
    let has_images = content
        .iter()
        .any(|block| matches!(block, UserOrToolContent::Image(_)));
    if !has_images {
        let text = content
            .iter()
            .map(|block| match crate::types::user_block_payload(block) {
                crate::types::UserBlockPayload::Text(text) => text.to_string(),
                crate::types::UserBlockPayload::Image { data, .. } => data.to_string(),
                crate::types::UserBlockPayload::Opaque(json) => json,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return json!(sanitize_surrogates(&text));
    }
    let mut blocks: Vec<Value> = content
        .iter()
        .map(|block| match crate::types::user_block_payload(block) {
            crate::types::UserBlockPayload::Text(text) => json!({
                "type": "text",
                "text": sanitize_surrogates(text),
            }),
            crate::types::UserBlockPayload::Image { data, mime_type } => json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": mime_type,
                    "data": data,
                },
            }),
            crate::types::UserBlockPayload::Opaque(json) => json!({
                "type": "text",
                "text": sanitize_surrogates(&json),
            }),
        })
        .collect();
    let has_text = blocks
        .iter()
        .any(|block| block.get("type").and_then(|value| value.as_str()) == Some("text"));
    if !has_text {
        blocks.insert(0, json!({ "type": "text", "text": "(see attached image)" }));
    }
    json!(blocks)
}

#[expect(
    clippy::too_many_lines,
    reason = "long by design: mirrors the provider's stream shape"
)]
pub fn convert_messages(
    context: &Context,
    model: &Model,
    is_oauth_token: bool,
    cache_control: Option<&CacheControl>,
) -> Vec<Value> {
    let mut params: Vec<Value> = Vec::new();
    let requires_thinking_signature = get_anthropic_compat(model).requires_thinking_signature;
    let transformed = crate::providers::transform_messages::transform_messages_with_normalizer(
        &context.messages,
        model,
        &|id, _model, _source| Some(normalize_tool_call_id(id)),
    );

    let mut index = 0usize;
    while index < transformed.len() {
        let msg = &transformed[index];
        match msg {
            Message::User(user) => match &user.content {
                UserMessageContent::Text(text) => {
                    if !text.trim().is_empty() {
                        params.push(json!({
                            "role": "user",
                            "content": sanitize_surrogates(text),
                        }));
                    }
                }
                UserMessageContent::Blocks(blocks) => {
                    let converted: Vec<Value> = blocks
                        .iter()
                        .map(|item| match crate::types::user_block_payload(item) {
                            crate::types::UserBlockPayload::Text(text) => json!({
                                "type": "text",
                                "text": sanitize_surrogates(text),
                            }),
                            crate::types::UserBlockPayload::Image { data, mime_type } => json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": mime_type,
                                    "data": data,
                                },
                            }),
                            crate::types::UserBlockPayload::Opaque(json) => json!({
                                "type": "text",
                                "text": sanitize_surrogates(&json),
                            }),
                        })
                        .collect();
                    let filtered: Vec<Value> = converted
                        .into_iter()
                        .filter(|block| {
                            if block.get("type").and_then(|value| value.as_str()) == Some("text") {
                                block["text"]
                                    .as_str()
                                    .is_some_and(|text| !text.trim().is_empty())
                            } else {
                                true
                            }
                        })
                        .collect();
                    if filtered.is_empty() {
                        index += 1;
                        continue;
                    }
                    params.push(json!({
                        "role": "user",
                        "content": filtered,
                    }));
                }
            },
            Message::Assistant(assistant) => {
                let mut blocks: Vec<Value> = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            if text.text.trim().is_empty() {
                                continue;
                            }
                            blocks.push(json!({
                                "type": "text",
                                "text": sanitize_surrogates(&text.text),
                            }));
                        }
                        AssistantContent::Thinking(thinking) => {
                            if thinking.redacted.unwrap_or(false) {
                                blocks.push(json!({
                                    "type": "redacted_thinking",
                                    "data": thinking.thinking_signature.clone().unwrap_or_default(),
                                }));
                                continue;
                            }
                            // Omitted thinking still carries a signature needed on the next turn.
                            let signature = thinking.thinking_signature.as_deref().unwrap_or("");
                            if thinking.thinking.trim().is_empty() && signature.trim().is_empty() {
                                continue;
                            }
                            // Unsigned thinking comes from an Anthropic-compatible endpoint that
                            // never signs (MiMo, Kimi, DeepSeek), or from a Claude turn that hit
                            // `max_tokens` before the signature arrived. (Aborted and errored turns
                            // never get here: the transform step drops them, and turns thinking
                            // from another model into text.) It is never replayed as `text`: the
                            // model reads that as its own earlier reply and starts echoing its
                            // reasoning (discussion #3391). Non-signing endpoints expect their
                            // reasoning passed back, so it replays as an unsigned `thinking`
                            // block; Claude rejects a thinking block without a valid signature, so
                            // there it is dropped.
                            if signature.trim().is_empty() {
                                if !requires_thinking_signature {
                                    blocks.push(json!({
                                        "type": "thinking",
                                        "thinking": sanitize_surrogates(&thinking.thinking),
                                    }));
                                }
                                continue;
                            }
                            blocks.push(json!({
                                "type": "thinking",
                                "thinking": sanitize_surrogates(&thinking.thinking),
                                "signature": signature,
                            }));
                        }
                        AssistantContent::ToolCall(tool_call) => {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": tool_call.id,
                                "name": if is_oauth_token {
                                    to_claude_code_name(&tool_call.name)
                                } else {
                                    tool_call.name.clone()
                                },
                                "input": Value::Object(tool_call.arguments.clone()),
                            }));
                        }
                    }
                }
                if blocks.is_empty() {
                    index += 1;
                    continue;
                }
                params.push(json!({
                    "role": "assistant",
                    "content": blocks,
                }));
            }
            Message::ToolResult(_tool_result) => {
                // Collect all consecutive toolResult messages into one user turn.
                let mut tool_results: Vec<Value> = Vec::new();
                let mut j = index;
                while j < transformed.len() {
                    let Message::ToolResult(result) = &transformed[j] else {
                        break;
                    };
                    tool_results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": result.tool_call_id,
                        "content": convert_content_blocks(&result.content),
                        "is_error": result.is_error,
                    }));
                    j += 1;
                }
                index = j;
                params.push(json!({
                    "role": "user",
                    "content": tool_results,
                }));
                continue;
            }
        }
        index += 1;
    }

    // Two history breakpoints: the last user message (written this request), and the end of the
    // previous request (the last user message before the final assistant turn), so a long tool
    // burst still reads the prefix the previous request wrote even past the ~20-block lookback.
    // With the tools and system breakpoints that makes four, Anthropic's maximum.
    if let Some(cache_control) = cache_control
        && params
            .last()
            .is_some_and(|last| last.get("role").and_then(Value::as_str) == Some("user"))
    {
        let last_user = params.len() - 1;
        let previous_end = params[..last_user]
            .iter()
            .rposition(|msg| msg.get("role").and_then(Value::as_str) == Some("assistant"))
            .and_then(|assistant| {
                params[..assistant]
                    .iter()
                    .rposition(|msg| msg.get("role").and_then(Value::as_str) == Some("user"))
            });
        if let Some(previous_end) = previous_end {
            mark_last_block(&mut params[previous_end], cache_control);
        }
        mark_last_block(&mut params[last_user], cache_control);
    }

    params
}

fn mark_last_block(message: &mut Value, cache_control: &CacheControl) {
    let content = &mut message["content"];
    if let Value::String(text) = content {
        *content = json!([{ "type": "text", "text": text.clone() }]);
    }
    if let Value::Array(blocks) = content
        && let Some(Value::Object(block)) = blocks.last_mut()
    {
        block.insert("cache_control".into(), cache_control.to_json());
    }
}

pub fn convert_tools(
    tools: &[Tool],
    is_oauth_token: bool,
    supports_eager_tool_input_streaming: bool,
    cache_control: Option<&CacheControl>,
) -> Vec<Value> {
    tools
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            let mut entry = Map::new();
            entry.insert(
                "name".into(),
                json!(if is_oauth_token {
                    to_claude_code_name(&tool.name)
                } else {
                    tool.name.clone()
                }),
            );
            entry.insert("description".into(), json!(tool.description));
            if supports_eager_tool_input_streaming {
                entry.insert("eager_input_streaming".into(), json!(true));
            }
            entry.insert(
                "input_schema".into(),
                json!({
                    "type": "object",
                    "properties": tool.parameters.get("properties").cloned().unwrap_or_else(|| json!({})),
                    "required": tool.parameters.get("required").cloned().unwrap_or_else(|| json!([])),
                }),
            );
            if let Some(cache_control) = cache_control
                && index == tools.len() - 1 {
                    entry.insert("cache_control".into(), cache_control.to_json());
                }
            Value::Object(entry)
        })
        .collect()
}

pub(crate) fn map_stop_reason(reason: &str) -> Result<StopReason, String> {
    match reason {
        "end_turn" | "pause_turn" | "stop_sequence" => Ok(StopReason::Stop),
        "max_tokens" => Ok(StopReason::Length),
        "tool_use" => Ok(StopReason::ToolUse),
        "refusal" | "sensitive" => Ok(StopReason::Error),
        other => Err(format!("Unhandled stop reason: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models_generated::get_models;
    use crate::providers::anthropic::params::build_params;

    fn count_markers(value: &Value) -> usize {
        match value {
            Value::Object(map) => {
                usize::from(map.contains_key("cache_control"))
                    + map.values().map(count_markers).sum::<usize>()
            }
            Value::Array(items) => items.iter().map(count_markers).sum(),
            _ => 0,
        }
    }

    fn assistant(content: &Value, stop_reason: &str) -> Value {
        json!({
            "role": "assistant",
            "content": content,
            "api": "anthropic-messages",
            "provider": "anthropic",
            "model": "claude",
            "usage": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 }
            },
            "stopReason": stop_reason,
            "timestamp": 1,
        })
    }

    fn context() -> Context {
        serde_json::from_value(json!({
            "systemPrompt": "be helpful",
            "tools": [
                { "name": "read", "description": "read a file", "parameters": { "type": "object", "properties": {} } },
                { "name": "write", "description": "write a file", "parameters": { "type": "object", "properties": {} } },
            ],
            "messages": [
                { "role": "user", "content": "first question", "timestamp": 1 },
                assistant(&json!([{ "type": "text", "text": "answer" }]), "stop"),
                { "role": "user", "content": "second question", "timestamp": 2 },
                assistant(&json!([{ "type": "toolCall", "id": "call_1", "name": "read", "arguments": {} }]), "toolUse"),
                {
                    "role": "toolResult", "toolCallId": "call_1", "toolName": "read",
                    "content": [{ "type": "text", "text": "file body" }], "isError": false, "timestamp": 3
                },
            ],
        }))
        .expect("fixture context")
    }

    #[test]
    fn full_request_stays_within_four_breakpoints() {
        let model = get_models("anthropic")[0];
        let cache_control = CacheControl { ttl: None };
        for oauth in [false, true] {
            let params = build_params(model, &context(), oauth, None, Some(&cache_control));
            assert_eq!(count_markers(&params), 4, "oauth={oauth}: {params}");
        }
    }

    #[test]
    fn previous_request_end_and_last_user_are_marked() {
        let model = get_models("anthropic")[0];
        let messages =
            convert_messages(&context(), model, false, Some(&CacheControl { ttl: None }));
        let marked: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(_, msg)| count_markers(msg) > 0)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(marked, vec![2, messages.len() - 1]);
        let previous_end = &messages[2]["content"];
        assert_eq!(previous_end[0]["text"], "second question");
        assert!(previous_end[0].get("cache_control").is_some());
    }

    #[test]
    fn no_cache_control_means_no_breakpoints() {
        let model = get_models("anthropic")[0];
        for oauth in [false, true] {
            assert_eq!(
                count_markers(&build_params(model, &context(), oauth, None, None)),
                0
            );
        }
    }
}
