//! Context-usage estimation over raw message JSON, shared by crates that read session files in
//! different representations.

use serde_json::Value;

/// `totalTokens` when present, else the four-field sum (TS
/// `calculateContextTokens` over the raw usage object).
pub fn calculate_context_tokens(usage: &Value) -> u64 {
    usage
        .get("totalTokens")
        .and_then(Value::as_u64)
        .filter(|total| *total > 0)
        .unwrap_or_else(|| {
            usage
                .get("input")
                .and_then(Value::as_u64)
                .unwrap_or_default()
                + usage
                    .get("output")
                    .and_then(Value::as_u64)
                    .unwrap_or_default()
                + usage
                    .get("cacheRead")
                    .and_then(Value::as_u64)
                    .unwrap_or_default()
                + usage
                    .get("cacheWrite")
                    .and_then(Value::as_u64)
                    .unwrap_or_default()
        })
}

/// Assistant usage safe to read (TS `getAssistantUsage` skips aborted and error stops).
pub fn valid_assistant_usage(message: &Value) -> Option<Value> {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if let Some("aborted" | "error") = message.get("stopReason").and_then(Value::as_str) {
        return None;
    }
    message
        .get("usage")
        .cloned()
        .filter(|usage| !usage.is_null())
}

/// Chars/4 heuristic token estimate: text and thinking count, tool calls count their serialized
/// arguments, images count as 4800 chars.
pub fn estimate_tokens(message: &Value) -> u64 {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut chars = 0u64;
    match message.get("content") {
        Some(Value::String(text)) if role == "user" || role == "custom" || role == "toolResult" => {
            chars += text.chars().count() as u64;
        }
        Some(Value::Array(blocks)) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        chars += block
                            .get("text")
                            .and_then(Value::as_str)
                            .map_or(0, |text| text.chars().count() as u64);
                    }
                    Some("thinking") => {
                        chars += block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .map_or(0, |text| text.chars().count() as u64);
                    }
                    Some("toolCall") => {
                        chars += block
                            .get("name")
                            .and_then(Value::as_str)
                            .map_or(0, |name| name.chars().count() as u64);
                        if let Some(arguments) = block.get("arguments") {
                            chars += serde_json::to_string(arguments)
                                .map_or(0, |text| text.chars().count() as u64);
                        }
                    }
                    Some("image") => {
                        chars += 4800;
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    chars.div_ceil(4)
}
