//! Late (fire-and-forget) `agent_message.send` receipts: the persisted
//! custom entry plus the `python_repl` tool-result patch (TS
//! `IPYTHON_SENT_AGENT_MESSAGE_CUSTOM_ENTRY` handling in agent-session.ts).

use std::sync::Arc;

use pa_agent::agent::Agent;
use pa_agent::types::{AgentMessage, Message};
use pa_types::session::FileEntry;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::kernel::shared::{KernelSentAgentMessage, parse_sent_agent_message};
use crate::session::manager::SessionManager;
use crate::tools::ipython::sent_agent_message_json;

/// The persisted row for one receipt that landed after its cell's tool
/// result (TS `IPYTHON_SENT_AGENT_MESSAGE_CUSTOM_ENTRY`).
pub const IPYTHON_SENT_AGENT_MESSAGE_CUSTOM_TYPE: &str = "ipython_sent_agent_message";

/// One persisted receipt parsed off the session branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedSentAgentMessage {
    pub tool_call_id: String,
    pub message: KernelSentAgentMessage,
}

/// The custom-entry payload: `{ toolCallId, message }` with the TS wire
/// shape for the message.
#[must_use]
pub fn sent_agent_message_entry(tool_call_id: &str, message: &KernelSentAgentMessage) -> Value {
    json!({
        "toolCallId": tool_call_id,
        "message": sent_agent_message_json(message),
    })
}

/// Parse one persisted receipt payload; `None` on a malformed record.
#[must_use]
pub fn parse_persisted_sent_agent_message(payload: &Value) -> Option<PersistedSentAgentMessage> {
    let tool_call_id = payload.get("toolCallId")?.as_str()?;
    let message = parse_sent_agent_message(payload.get("message")?)?;
    Some(PersistedSentAgentMessage {
        tool_call_id: tool_call_id.to_string(),
        message,
    })
}

/// The receipts on session entries, oldest first.
#[must_use]
pub fn scan_sent_agent_message_entries<'a>(
    entries: impl IntoIterator<Item = &'a FileEntry>,
) -> Vec<PersistedSentAgentMessage> {
    entries
        .into_iter()
        .filter_map(|entry| match entry {
            FileEntry::Custom { payload, .. }
                if payload.custom_type == IPYTHON_SENT_AGENT_MESSAGE_CUSTOM_TYPE =>
            {
                payload
                    .data
                    .as_ref()
                    .and_then(parse_persisted_sent_agent_message)
            }
            _ => None,
        })
        .collect()
}

/// Patch one receipt onto a `python_repl` tool result's `sentAgentMessages`
/// details (TS `appendSentAgentMessageToToolResult`): `true` when the row
/// is the matching tool result, whether or not the receipt is new.
pub(crate) fn append_to_tool_result(
    row: &mut AgentMessage,
    tool_call_id: &str,
    sent: &KernelSentAgentMessage,
) -> bool {
    let AgentMessage::Standard(Message::ToolResult(result)) = row else {
        return false;
    };
    // The python tool's aliases all count (an `ipython`/`python`-named
    // call, and TS-era files, store the name the model called): the
    // receipt patches the row whatever the alias was.
    if result.tool_call_id != tool_call_id || !pa_types::ai::is_python_tool_name(&result.tool_name)
    {
        return false;
    }
    let details = result.details.take().unwrap_or(Value::Null);
    let mut map = match details {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let mut current = match map.remove("sentAgentMessages") {
        Some(Value::Array(rows)) => rows,
        _ => Vec::new(),
    };
    let already = current
        .iter()
        .any(|entry| entry.get("id").and_then(Value::as_str) == Some(sent.id.as_str()));
    if !already {
        current.push(sent_agent_message_json(sent));
    }
    map.insert("sentAgentMessages".to_string(), Value::Array(current));
    result.details = Some(Value::Object(map));
    true
}

/// Record one late receipt (TS `_recordLateIpythonSentAgentMessage`): the
/// custom entry persists it (once per message id) and the newest matching
/// `python_repl` tool result in agent state carries it.
pub(crate) async fn record(
    session: &Arc<Mutex<SessionManager>>,
    agent: &Arc<Agent>,
    tool_call_id: &str,
    message: &KernelSentAgentMessage,
) -> anyhow::Result<()> {
    let persistence = {
        let mut session = session.lock().await;
        let already = session.late_sent_agent_messages().iter().any(|persisted| {
            persisted.tool_call_id == tool_call_id && persisted.message.id == message.id
        });
        if already {
            Ok(())
        } else {
            session
                .append_custom_entry(
                    IPYTHON_SENT_AGENT_MESSAGE_CUSTOM_TYPE,
                    Some(sent_agent_message_entry(tool_call_id, message)),
                )
                .map(|_| ())
                .map_err(|error| {
                    anyhow::anyhow!("late agent-message receipt not persisted: {error}")
                })
        }
    };
    agent
        .mutate_messages(|rows| {
            for row in rows.iter_mut().rev() {
                if append_to_tool_result(row, tool_call_id, message) {
                    break;
                }
            }
        })
        .await;
    persistence
}

/// Patch every persisted receipt onto the rebuilt tool results (TS
/// `_restoreLateIpythonSentAgentMessages`): the engine build's
/// restoration pass over the session's loaded branch.
pub(crate) async fn restore(session: &Arc<Mutex<SessionManager>>, agent: &Arc<Agent>) {
    let persisted = session.lock().await.late_sent_agent_messages();
    if persisted.is_empty() {
        return;
    }
    agent
        .mutate_messages(|rows| {
            for entry in &persisted {
                for row in rows.iter_mut().rev() {
                    if append_to_tool_result(row, &entry.tool_call_id, &entry.message) {
                        break;
                    }
                }
            }
        })
        .await;
}

/// The landing arm (TS `_applyLateIpythonSentAgentMessages`): one row
/// landing through the agent's `MessageEnd` seam picks up every receipt
/// already persisted for its call. The session's custom entries are the
/// single parked-receipt source, so no second map exists here.
pub(crate) fn landing_transform(
    session: &Arc<Mutex<SessionManager>>,
) -> pa_agent::agent::MessageEndTransformFn {
    let session = Arc::clone(session);
    Arc::new(move |message| {
        let session = Arc::clone(&session);
        Box::pin(async move {
            // The cheap filter runs before any lock: only a python tool
            // result can carry receipts. `append_to_tool_result` owns the
            // call-id match.
            if !matches!(
                &message,
                AgentMessage::Standard(Message::ToolResult(result))
                    if pa_types::ai::is_python_tool_name(&result.tool_name)
            ) {
                return message;
            }
            let mut message = message;
            for entry in session.lock().await.late_sent_agent_messages() {
                append_to_tool_result(&mut message, &entry.tool_call_id, &entry.message);
            }
            message
        })
    })
}
