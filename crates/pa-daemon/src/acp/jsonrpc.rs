//! Line-delimited JSON-RPC 2.0 framing for the ACP stdio transport: one
//! JSON object per line; requests carry `method` + `params` + `id`,
//! responses exactly one of `result` / `error`, notifications omit `id`.
//! Parse failures answer with the JSON-RPC error codes so a client never
//! sees a dropped line.

use serde_json::{Value, json};

/// The request could not be parsed as JSON.
pub const PARSE_ERROR: i64 = -32700;
/// The JSON is valid but not a JSON-RPC message.
pub const INVALID_REQUEST: i64 = -32600;
/// The method is not part of the served ACP surface.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// The method exists but a parameter failed validation.
pub const INVALID_PARAMS: i64 = -32602;
/// A handler failed while processing the request.
pub const INTERNAL_ERROR: i64 = -32603;

/// One incoming frame off the stdio stream.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

/// Parse one line into an incoming message. `Err` carries the error
/// response value to write back (JSON-RPC requires an answer even for
/// malformed input, with `id: null` when unknowable).
pub fn parse_line(line: &str) -> Result<Incoming, Value> {
    let trimmed = line.trim();
    let bad_request = || error_response(&Value::Null, INVALID_REQUEST, "Invalid Request", None);
    let value: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => {
            return Err(error_response(
                &Value::Null,
                PARSE_ERROR,
                "Parse error",
                None,
            ));
        }
    };
    let Value::Object(object) = value else {
        return Err(bad_request());
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(bad_request());
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        // A bare response (no method) is client traffic; it is not an error,
        // but it is also not a message the server can act on.
        return Err(bad_request());
    };
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    match object.get("id") {
        Some(Value::Null) | None => Ok(Incoming::Notification {
            method: method.to_string(),
            params,
        }),
        Some(id) => Ok(Incoming::Request {
            id: id.clone(),
            method: method.to_string(),
            params,
        }),
    }
}

/// A successful response frame.
pub fn response(id: &Value, result: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// An error response frame. `data` rides under the error object.
pub fn error_response(id: &Value, code: i64, message: &str, data: Option<&Value>) -> Value {
    let error = match data {
        Some(data) => json!({ "code": code, "message": message, "data": data }),
        None => json!({ "code": code, "message": message }),
    };
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

/// A notification frame (no id, no response expected).
pub fn notification(method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}
