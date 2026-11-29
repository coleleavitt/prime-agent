//! Chunked snapshot streaming on the client attach path: with the
//! `chunked_snapshot` capability the attach response omits the transcript,
//! which travels as `session_snapshot_begin`/`chunk`/`end` records — each
//! chunk's `messages` array stays under a byte budget. A failure after the
//! streamed response surfaces as `session_snapshot_failed`.

use anyhow::{Result, anyhow};
use pa_types::daemon::SnapshotPurpose;
use serde_json::{Value, json};

/// Byte budget for one chunk's serialized `messages` array. Mirrors the
/// product default (`SNAPSHOT_TARGET_CHUNK_BYTES`).
pub(crate) const SNAPSHOT_TARGET_CHUNK_BYTES: usize = 512 * 1024;

/// Stream identity announced in the attach response and carried by every
/// snapshot event (`snapshotStream` on the wire).
#[derive(Debug, Clone)]
pub(crate) struct SnapshotStream {
    pub id: String,
    pub message_count: u64,
    pub target_chunk_bytes: u64,
}

/// The outbound records of one snapshot transfer.
#[derive(Debug)]
pub(crate) enum SnapshotStreamEvents {
    /// `session_snapshot_begin`, the chunk records, `session_snapshot_end`.
    Streamed(Vec<Value>),
    /// The transcript could not be transferred: `session_snapshot_failed`.
    Failed(Value),
}

impl SnapshotStreamEvents {
    pub fn lines(self) -> Vec<Value> {
        match self {
            SnapshotStreamEvents::Streamed(lines) => lines,
            SnapshotStreamEvents::Failed(line) => vec![line],
        }
    }
}

/// The client capability set for one attach command: unsupported entries
/// dropped, missing capabilities defaulted to the standard pair.
pub(crate) fn attach_client_capabilities(capabilities: Option<&[String]>) -> Vec<String> {
    let capabilities = capabilities.map_or_else(
        crate::protocol::default_client_capabilities,
        |caps: &[String]| caps.to_vec(),
    );
    crate::protocol::normalize_client_capabilities(&capabilities)
}

/// True when the client asked for chunked snapshot delivery.
pub(crate) fn wants_chunked(capabilities: &[String]) -> bool {
    capabilities.iter().any(|cap| cap == "chunked_snapshot")
}

pub(crate) fn wants_windowed(capabilities: &[String]) -> bool {
    capabilities.iter().any(|cap| cap == "windowed_snapshot")
}

/// True when the client asked for image payloads to leave the snapshot (`elide_snapshot_images`).
pub(crate) fn wants_image_elision(capabilities: &[String]) -> bool {
    capabilities
        .iter()
        .any(|cap| cap == "elide_snapshot_images")
}

/// The attach snapshot's image-payload elision: a `toolResult` image block
/// travels with its payload replaced by an empty string plus `elidedBytes` and
/// `widthPx`/`heightPx`. The transcript's image rows are fallback-only metadata
/// (TS mounts `Image` components with `fallbackOnly`), so an image-heavy session
/// stops shipping megabytes of base64 per attach; the store keeps the payload.
pub(crate) fn elide_snapshot_image_payloads(messages: &mut [Value]) {
    for message in messages.iter_mut() {
        if message.get("role").and_then(Value::as_str) != Some("toolResult") {
            continue;
        }
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in content.iter_mut() {
            let is_image = block.get("type").and_then(Value::as_str) == Some("image");
            // The immutable reads (payload length, the bounded-prefix dimension parse) end
            // here; the marker writes below borrow the block mutably.
            let (payload_chars, dimensions) = match (
                is_image,
                block.get("data").and_then(Value::as_str),
                block.get("mimeType").and_then(Value::as_str),
            ) {
                (true, Some(data), Some(mime)) if !data.is_empty() => (
                    data.len(),
                    pa_core::get_image_dimensions_prefix(
                        data,
                        mime,
                        pa_core::IMAGE_DIMENSIONS_PREFIX_BYTES,
                    ),
                ),
                _ => continue,
            };
            let Some(object) = block.as_object_mut() else {
                continue;
            };
            object.insert("elidedBytes".to_string(), json!(payload_chars));
            if let Some(dimensions) = dimensions {
                object.insert("widthPx".to_string(), json!(dimensions.width_px));
                object.insert("heightPx".to_string(), json!(dimensions.height_px));
            }
            object.insert("data".to_string(), json!(""));
        }
    }
}

/// Snapshot id: `<activeSessionId>-<generation>-<sequence>` derived from
/// the event cursor, so a regenerated snapshot never reuses an old id.
fn snapshot_stream_id(
    active_session_id: &str,
    generation: &str,
    last_event_sequence: u64,
) -> String {
    format!("{active_session_id}-{generation}-{last_event_sequence}")
}

/// Convert a worker attach result into its streamed form plus the snapshot
/// event records (the transcript leaves the response). `Err` means the
/// response could not identify a snapshot; [`SnapshotStreamEvents::Failed`]
/// means the transcript could not be transferred — send the streamed
/// response, then the failed record.
pub(crate) fn stream_attach(
    mut data: Value,
    active_session_id: &str,
    purpose: SnapshotPurpose,
) -> Result<(Value, SnapshotStreamEvents)> {
    let object = data
        .as_object_mut()
        .ok_or_else(|| anyhow!("Session worker did not provide a snapshot"))?;
    let last_event_sequence = object
        .get("lastEventSequence")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("Session snapshot is missing its event sequence"))?;
    let generation = object
        .get("lastEventCursor")
        .and_then(|cursor| cursor.get("generation"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Session snapshot is missing its event cursor"))?
        .to_string();
    let snapshot = object
        .get_mut("snapshot")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow!("Session worker did not provide a snapshot"))?;
    // The transcript leaves the response; the snapshot header keeps an
    // empty `messages` array so the streamed shape matches the full one.
    let messages = snapshot.remove("messages").unwrap_or(Value::Null);
    snapshot.insert("messages".to_string(), Value::Array(Vec::new()));
    // The stream's count is the transcript it carries: a windowed attach
    // streams the tail alone, while `summary.messageCount` stays the
    // session's total (the page cursor is `historyBeforeEntryId`).
    let message_count = match &messages {
        Value::Array(messages) => messages.len() as u64,
        // A missing or malformed transcript fails the transfer below.
        _ => 0,
    };
    let stream = SnapshotStream {
        id: snapshot_stream_id(active_session_id, &generation, last_event_sequence),
        message_count,
        target_chunk_bytes: SNAPSHOT_TARGET_CHUNK_BYTES as u64,
    };
    // Legacy (non-slim) attach results duplicate the transcript at the top
    // level; the streamed form drops the copy instead of shipping it empty.
    match object.get_mut("messages") {
        Some(Value::Array(_)) => {
            object.insert("messages".to_string(), Value::Array(Vec::new()));
        }
        Some(Value::Null) | None => {
            object.remove("messages");
        }
        Some(other) => {
            return Err(anyhow!(
                "Session attach result has a malformed messages payload: {}",
                json_type_name(other)
            ));
        }
    }
    object.insert(
        "snapshotStream".to_string(),
        json!({
            "id": stream.id,
            "messageCount": stream.message_count,
            "targetChunkBytes": stream.target_chunk_bytes,
        }),
    );
    let events = snapshot_event_lines(&messages, &stream, active_session_id, purpose, &data);
    Ok((data, events))
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Split the transcript into chunk `messages` arrays under the byte budget; a single
/// message larger than the budget travels alone, messages are never split.
fn chunk_messages(messages: &[Value], target_chunk_bytes: usize) -> Vec<Vec<Value>> {
    let mut chunks: Vec<Vec<Value>> = Vec::new();
    let mut current: Vec<Value> = Vec::new();
    let mut bytes = 0usize;
    for message in messages {
        let serialized = serde_json::to_string(message).unwrap_or_default();
        let cost = serialized.len() + usize::from(!current.is_empty());
        if !current.is_empty() && bytes + cost > target_chunk_bytes {
            chunks.push(std::mem::take(&mut current));
            bytes = 0;
        }
        bytes += cost;
        current.push(message.clone());
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Build the begin/chunk/end records (or the failed record) for a streamed
/// attach result (the end record's event cursor comes from `data`).
fn snapshot_event_lines(
    messages: &Value,
    stream: &SnapshotStream,
    active_session_id: &str,
    purpose: SnapshotPurpose,
    data: &Value,
) -> SnapshotStreamEvents {
    let messages = match messages {
        Value::Array(messages) => messages,
        Value::Null => {
            return SnapshotStreamEvents::Failed(failed_line(
                active_session_id,
                &stream.id,
                "Session worker did not provide a snapshot transcript",
            ));
        }
        other => {
            return SnapshotStreamEvents::Failed(failed_line(
                active_session_id,
                &stream.id,
                &format!(
                    "Session snapshot has a malformed messages payload: {}",
                    json_type_name(other)
                ),
            ));
        }
    };
    let snapshot_header = data.get("snapshot").cloned().unwrap_or_else(|| json!({}));
    let mut lines = vec![json!({
        "type": "session_snapshot_begin",
        "activeSessionId": active_session_id,
        "snapshotId": stream.id,
        "snapshot": snapshot_header,
        "messageCount": stream.message_count,
        "targetChunkBytes": stream.target_chunk_bytes,
        "purpose": purpose,
    })];
    let chunks = chunk_messages(messages, SNAPSHOT_TARGET_CHUNK_BYTES);
    for (index, chunk) in chunks.iter().enumerate() {
        lines.push(json!({
            "type": "session_snapshot_chunk",
            "activeSessionId": active_session_id,
            "snapshotId": stream.id,
            "index": index,
            "messages": chunk,
        }));
    }
    lines.push(json!({
        "type": "session_snapshot_end",
        "activeSessionId": active_session_id,
        "snapshotId": stream.id,
        "chunkCount": chunks.len(),
        "lastEventSequence": data
            .get("lastEventSequence")
            .cloned()
            .unwrap_or(Value::Null),
        "lastEventCursor": data.get("lastEventCursor").cloned().unwrap_or(Value::Null),
    }));
    SnapshotStreamEvents::Streamed(lines)
}

fn failed_line(active_session_id: &str, snapshot_id: &str, error: &str) -> Value {
    json!({
        "type": "session_snapshot_failed",
        "activeSessionId": active_session_id,
        "snapshotId": snapshot_id,
        "error": error,
    })
}
