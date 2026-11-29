//! Wire types of the REPL runtime protocol (version 6).
//!
//! Requests are newline-delimited JSON objects written to the kernel's stdin; events
//! arrive as newline-delimited JSON objects on the runtime's private protocol dup of
//! fd 1. See `prime-agent-runtime/src/rlm/repl.md`.

use serde_json::{Value, json};

use crate::kernel::shared::{KernelSentAgentMessage, parse_sent_agent_message};

/// Protocol version the manager speaks; the runtime announces its own in the
/// `ready` event and the handshake must match exactly. Version 4 adds the
/// advisory `host_cancel` event (see `Event::HostCancel`). Version 5 marks the
/// runtime that needs its host to serve `bash.*` and `computer_use.*` (with
/// `harness.*`, `mcp.session.*`, `factory.*`): `bash()` and computer use are
/// thin clients of the host, so a host and runtime on either side of it
/// cannot work together and the handshake refuses the pair. Version 6 adds the
/// `detach` request (see `Request::Detach`): an older runtime would answer it
/// with a protocol error, so the pair must agree.
pub const REPL_PROTOCOL_VERSION: u64 = 6;

/// One request frame.
#[derive(Debug, Clone)]
pub enum Request {
    Execute {
        code: String,
    },
    Interrupt,
    /// Move the running cell to the background: the runtime answers its
    /// execute at once with a "moved, not interrupted" result and keeps the
    /// cell running; a `cell.completed` host request reports its outcome.
    /// Applied on the runtime's loop thread and only while fresh, so a cell
    /// that blocks the loop stays put (the host then interrupts instead).
    Detach,
    HostReply {
        data: Value,
    },
    Snapshot {
        path: String,
        manifest_path: String,
        max_bytes: u64,
        max_variable_bytes: u64,
        prune_oversized: bool,
        /// The runtime's serialization budget: once spent, the remaining names keep their
        /// previous records and come back as `stale`. Optional on the wire; a runtime that
        /// predates it ignores the field.
        budget_ms: Option<u64>,
    },
    Restore {
        path: String,
        /// The snapshot's own byte caps bound the restore's record reads: a corrupt or sparse
        /// snapshot file cannot force a huge allocation.
        max_bytes: u64,
        max_variable_bytes: u64,
    },
    ListNames,
    McpStatus {
        servers: Vec<String>,
        timeout_ms: u64,
    },
    Shutdown,
}

impl Request {
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Request::Execute { .. } => "execute",
            Request::Interrupt => "interrupt",
            Request::Detach => "detach",
            Request::HostReply { .. } => "host_reply",
            Request::Snapshot { .. } => "snapshot",
            Request::Restore { .. } => "restore",
            Request::ListNames => "list_names",
            Request::McpStatus { .. } => "mcp_status",
            Request::Shutdown => "shutdown",
        }
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Request::Execute { code } => json!({ "type": "execute", "code": code }),
            Request::Interrupt => json!({ "type": "interrupt" }),
            Request::Detach => json!({ "type": "detach" }),
            Request::HostReply { data } => json!({ "type": "host_reply", "data": data }),
            Request::Snapshot {
                path,
                manifest_path,
                max_bytes,
                max_variable_bytes,
                prune_oversized,
                budget_ms,
            } => {
                let mut frame = json!({
                    "type": "snapshot",
                    "path": path,
                    "manifest_path": manifest_path,
                    "max_bytes": max_bytes,
                    "max_variable_bytes": max_variable_bytes,
                    "prune_oversized": prune_oversized,
                });
                if let Some(budget_ms) = budget_ms {
                    frame["budget_ms"] = json!(budget_ms);
                }
                frame
            }
            Request::Restore {
                path,
                max_bytes,
                max_variable_bytes,
            } => json!({
                "type": "restore",
                "path": path,
                "max_bytes": max_bytes,
                "max_variable_bytes": max_variable_bytes,
            }),
            Request::ListNames => json!({ "type": "list_names" }),
            Request::McpStatus {
                servers,
                timeout_ms,
            } => json!({
                "type": "mcp_status",
                "servers": servers,
                "timeout_ms": timeout_ms,
            }),
            Request::Shutdown => json!({ "type": "shutdown" }),
        }
    }
}

/// One parsed event frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Ready {
        protocol: i64,
    },
    Stdout {
        id: Option<String>,
        text: String,
    },
    Stderr {
        id: Option<String>,
        text: String,
    },
    Result {
        id: String,
        text: String,
    },
    Display {
        id: Option<String>,
        data: Value,
    },
    HostRequest {
        id: String,
        data: Value,
        /// The runtime's `kernel.host_request` span: the host's handling
        /// span is its child.
        traceparent: Option<String>,
    },
    Error {
        id: Option<String>,
        ename: String,
        evalue: String,
        traceback: Vec<String>,
    },
    Done {
        id: String,
        fields: Value,
    },
    /// One kernel span lifecycle event (`span_start`/`span_end`); telemetry only.
    Trace {
        fields: Value,
    },
    /// Cancellation of an in-flight host request. Advisory: it fires the
    /// handler's `host_request_cancellation` token, and the host still sends
    /// the terminal `host_reply` for that id after settlement.
    HostCancel {
        id: String,
    },
}

impl Event {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Event::Ready { .. } => "ready",
            Event::Stdout { .. } => "stdout",
            Event::Stderr { .. } => "stderr",
            Event::Result { .. } => "result",
            Event::Display { .. } => "display",
            Event::HostRequest { .. } => "host_request",
            Event::Error { .. } => "error",
            Event::Done { .. } => "done",
            Event::Trace { .. } => "trace",
            Event::HostCancel { .. } => "host_cancel",
        }
    }
}

/// Parse one protocol line into an event, or explain why the frame is invalid.
///
/// `done` and `host_request` route strictly by non-empty string id: silently
/// dropping an id-less one would leave the awaiting request unsettled forever.
///
/// # Errors
///
/// Returns a human-readable error string when the line is not valid JSON, not a
/// JSON object, names an unknown event, or frames an id-less frame.
pub fn parse_event(line: &str) -> Result<Event, String> {
    let mut value: Value = serde_json::from_str(line)
        .map_err(|_| format!("unparseable protocol line: {}", clip(line)))?;
    // `display` and `host_request` carry bulk `data` payloads (attachments, agent messages); move
    // the field out of the parsed map instead of deep-cloning it out of `value` below. Other kinds
    // and non-object lines keep `Null`.
    let data = match value.as_object_mut() {
        Some(map)
            if matches!(
                map.get("event").and_then(Value::as_str),
                Some("display" | "host_request")
            ) =>
        {
            map.remove("data").unwrap_or(Value::Null)
        }
        _ => Value::Null,
    };
    let obj = value
        .as_object()
        .ok_or_else(|| format!("non-object protocol line: {}", clip(line)))?;
    let kind = obj
        .get("event")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("unknown protocol event: {}", clip(line)))?;
    let known = matches!(
        kind,
        "ready"
            | "stdout"
            | "stderr"
            | "result"
            | "display"
            | "host_request"
            | "error"
            | "done"
            | "trace"
            | "host_cancel"
    );
    if !known {
        return Err(format!("unknown protocol event: {}", clip(line)));
    }
    let id =
        |key: &str| -> Option<String> { obj.get(key).and_then(Value::as_str).map(str::to_string) };
    match kind {
        "ready" => Ok(Event::Ready {
            protocol: obj.get("protocol").and_then(Value::as_i64).unwrap_or(-1),
        }),
        "stdout" | "stderr" => {
            let id = id("id");
            let text = obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Ok(if kind == "stdout" {
                Event::Stdout { id, text }
            } else {
                Event::Stderr { id, text }
            })
        }
        "result" => {
            let id = id("id").ok_or_else(|| format!("result frame without id: {}", clip(line)))?;
            let text = obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Ok(Event::Result { id, text })
        }
        "display" => Ok(Event::Display { id: id("id"), data }),
        "host_request" => {
            let rid =
                id("id").ok_or_else(|| format!("host_request frame without id: {}", clip(line)))?;
            Ok(Event::HostRequest {
                id: rid,
                data,
                traceparent: id(pa_types::trace_context::TRACEPARENT_FIELD),
            })
        }
        "error" => Ok(Event::Error {
            id: id("id"),
            ename: obj
                .get("ename")
                .and_then(Value::as_str)
                .unwrap_or("Error")
                .to_string(),
            evalue: obj
                .get("evalue")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            traceback: obj
                .get("traceback")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        }),
        "done" => {
            let id = id("id").ok_or_else(|| format!("done frame without id: {}", clip(line)))?;
            Ok(Event::Done { id, fields: value })
        }
        "trace" => Ok(Event::Trace { fields: value }),
        "host_cancel" => {
            let id =
                id("id").ok_or_else(|| format!("host_cancel frame without id: {}", clip(line)))?;
            Ok(Event::HostCancel { id })
        }
        _ => unreachable!("kind validated above"),
    }
}

fn clip(line: &str) -> &str {
    match line.char_indices().nth(200).map(|(i, _)| i) {
        Some(i) => &line[..i],
        None => line,
    }
}

/// A late agent-message display payload observed outside its owning cell.
#[must_use]
pub fn late_sent_agent_message(id: Option<&str>, data: &Value) -> Option<KernelSentAgentMessage> {
    let payload = data.get(crate::kernel::shared::AGENT_MESSAGE_DISPLAY_MIME)?;
    let message = parse_sent_agent_message(payload)?;
    id?;
    Some(message)
}
