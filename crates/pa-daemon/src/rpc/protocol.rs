//! The RPC protocol wire types: the JSONL commands the TS `modes/rpc`
//! surface accepts on stdin and the responses it answers on stdout.
//! Response `data` distinguishes an absent key (TS `success(id, command)`)
//! from a JSON `null`, which the TS client treats differently.

use serde_json::{Map, Value, json};

/// The RPC response data channel: absent (key omitted) or present (possibly JSON null).
#[derive(Debug, Clone, PartialEq)]
pub enum ResponseData {
    Absent,
    Present(Value),
}

impl From<Value> for ResponseData {
    fn from(value: Value) -> Self {
        ResponseData::Present(value)
    }
}

/// A success response in the TS key order (`id`, `type`, `command`, `success`, `data`): `id` and
/// `data` are omitted when absent, exactly like the TS object literals under `JSON.stringify`.
#[must_use]
pub fn success(id: Option<&Value>, command: &str, data: ResponseData) -> Value {
    let mut object = Map::new();
    if let Some(id) = id {
        object.insert("id".to_string(), id.clone());
    }
    object.insert("type".to_string(), json!("response"));
    object.insert("command".to_string(), json!(command));
    object.insert("success".to_string(), json!(true));
    if let ResponseData::Present(data) = data {
        object.insert("data".to_string(), data);
    }
    Value::Object(object)
}

/// An error response: `id` echoed when the command carried one, the TS error text under `error`.
#[must_use]
pub fn error(id: Option<&Value>, command: &str, message: &str) -> Value {
    let mut object = Map::new();
    if let Some(id) = id {
        object.insert("id".to_string(), id.clone());
    }
    object.insert("type".to_string(), json!("response"));
    object.insert("command".to_string(), json!(command));
    object.insert("success".to_string(), json!(false));
    object.insert("error".to_string(), json!(message));
    Value::Object(object)
}

/// One parsed inbound command: the echo `id`, the `type`, and the raw
/// payload (every handler reads its fields from it, TS-loose).
#[derive(Debug, Clone)]
pub struct RpcCommand {
    pub id: Option<Value>,
    pub command: String,
    pub payload: Value,
}

/// What one stdin line parsed into.
#[derive(Debug, Clone)]
pub enum ParsedLine {
    Command(RpcCommand),
    /// The frame failed the JSON or shape parse: the protocol error response to answer with.
    ParseError(Value),
}

/// Parse one stdin line the way the TS `handleInputLine` does.
#[must_use]
pub fn parse_line(line: &str) -> ParsedLine {
    let trimmed = line.trim();
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(parse_error) => {
            return ParsedLine::ParseError(error(
                None,
                "parse",
                &format!("Failed to parse command: {parse_error}"),
            ));
        }
    };
    let Value::Object(object) = parsed else {
        return ParsedLine::ParseError(error(
            None,
            "parse",
            "Invalid command: expected an object with a string type",
        ));
    };
    let command = match object.get("type") {
        Some(Value::String(command)) => command.clone(),
        _ => {
            return ParsedLine::ParseError(error(
                None,
                "parse",
                "Invalid command: expected an object with a string type",
            ));
        }
    };
    ParsedLine::Command(RpcCommand {
        id: object.get("id").cloned().filter(|id| !id.is_null()),
        command,
        payload: Value::Object(object),
    })
}

/// The image attachment of a prompt-family command (TS `ImageContent`: `{type: "image", data,
/// mimeType}`); entries without payload data or a mime type are dropped, not failed.
pub fn command_images(payload: &Value) -> Vec<pa_agent::types::ImageContent> {
    let Some(images) = payload.get("images").and_then(Value::as_array) else {
        return Vec::new();
    };
    images
        .iter()
        .filter_map(|image| {
            if image.get("type").and_then(Value::as_str) != Some("image") {
                return None;
            }
            let data = image.get("data").and_then(Value::as_str)?;
            let mime_type = image.get("mimeType").and_then(Value::as_str)?;
            Some(pa_agent::types::ImageContent {
                data: data.to_string(),
                mime_type: mime_type.to_string(),
            })
        })
        .collect()
}

/// The `streamingBehavior` of a prompt command: `"steer"` or `"followUp"`.
pub fn command_streaming_behavior(
    payload: &Value,
) -> Option<pa_core::session_engine::StreamingBehavior> {
    match payload.get("streamingBehavior").and_then(Value::as_str) {
        Some("steer") => Some(pa_core::session_engine::StreamingBehavior::Steer),
        Some("followUp") => Some(pa_core::session_engine::StreamingBehavior::FollowUp),
        _ => None,
    }
}
