//! User corrections as refinement input: each user message the correction
//! tap's classifier reads as a correction
//! ([`crate::correction_tap::is_user_correction`]) is queued for the next
//! refinement (`pa_core::refinement::corrections`) with the tool call it
//! corrected (the last one before it, back to the previous user message)
//! and the fix (the first one after it). A correction with no tool call
//! before it is about prose, not a mechanical action, and is left to the
//! transcript.
//!
//! Run by the retrieval tick at every agent stop, over the newest top-level
//! session (an RLM child's "user" is its parent agent). Each transcript has
//! its own byte cursor (`refine_feed_cursors.json` in the harness
//! directory), so switching sessions never replays or skips one; a pass
//! queues at most [`MAX_PER_PASS`] corrections (the newest). Self
//! corrections are not queued: the self-correction tap reads tool calls as
//! `toolCall`-role rows, which session transcripts do not have (tool calls
//! are `toolCall` blocks inside assistant messages), so that signal is not
//! reliable enough to drive refinement.
//!
//! `PRIME_AGENT_REFINE_CORRECTIONS=0` turns the feed off.

use std::collections::BTreeMap;
use std::path::Path;
use std::{fs, io};

use pa_core::refinement::corrections::{QueuedCorrection, enqueue_corrections};
use serde_json::Value;

use crate::correction_tap::{CorrectionTap, is_user_correction};

/// The per-transcript cursors, in the harness directory.
pub const CURSORS_FILE: &str = "refine_feed_cursors.json";

/// The off switch (`0`, `false`, `off`).
pub const DISABLE_ENV: &str = "PRIME_AGENT_REFINE_CORRECTIONS";

/// Corrections one pass queues at most (the newest).
pub const MAX_PER_PASS: usize = 5;

/// Transcripts whose cursors are remembered.
const MAX_CURSORS: usize = 64;

/// Rows looked back for the corrected tool call.
const LOOKBACK_ROWS: usize = 400;

fn disabled() -> bool {
    std::env::var(DISABLE_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off"
        )
    })
}

/// Queue the newest session's new user corrections for refinement; returns
/// how many were queued.
///
/// # Errors
///
/// The I/O error of reading the transcript or writing the queue or cursor.
pub fn feed_refinement(agent_dir: &Path) -> io::Result<usize> {
    if disabled() {
        return Ok(0);
    }
    let Some(tap) = CorrectionTap::for_latest_session(agent_dir) else {
        return Ok(0);
    };
    feed_session(&tap.harness_dir, &tap.session_jsonl)
}

/// One transcript row, as the feed reads it.
enum Row {
    /// A user message: its text and timestamp.
    User {
        text: String,
        at: String,
    },
    /// An assistant message's tool calls, rendered.
    Calls(Vec<String>),
    Other,
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A tool call as the refiner reads it: a cell's code, a command, else the
/// tool's name and arguments.
fn render_call(block: &Value) -> String {
    let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
    let arguments = block.get("arguments").unwrap_or(&Value::Null);
    for field in ["code", "command"] {
        if let Some(text) = arguments.get(field).and_then(Value::as_str) {
            return if name == "python_repl" {
                text.to_string()
            } else {
                format!("[{name}] {text}")
            };
        }
    }
    format!("[{name}] {arguments}")
}

fn parse_row(line: &[u8]) -> Row {
    let Ok(row) = serde_json::from_slice::<Value>(line) else {
        return Row::Other;
    };
    if row.get("type").and_then(Value::as_str) != Some("message") {
        return Row::Other;
    }
    let Some(message) = row.get("message") else {
        return Row::Other;
    };
    let content = message.get("content").unwrap_or(&Value::Null);
    match message.get("role").and_then(Value::as_str) {
        Some("user") => Row::User {
            text: message_text(content),
            at: row
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        },
        Some("assistant") => Row::Calls(
            content
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|block| {
                            block.get("type").and_then(Value::as_str) == Some("toolCall")
                        })
                        .map(render_call)
                        .collect()
                })
                .unwrap_or_default(),
        ),
        _ => Row::Other,
    }
}

/// A user message that is a host notice or an injected block, not the user
/// speaking (`[bash-done] ...`, `<system-reminder>`, ...).
fn is_injected(text: &str) -> bool {
    matches!(text.trim_start().chars().next(), Some('[' | '<'))
}

fn read_cursors(path: &Path) -> BTreeMap<String, u64> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_cursors(path: &Path, cursors: &BTreeMap<String, u64>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(cursors).map_err(io::Error::other)?)?;
    fs::rename(&tmp, path)
}

/// Queue the corrections `session_jsonl` gained since its cursor.
pub(crate) fn feed_session(harness_dir: &Path, session_jsonl: &Path) -> io::Result<usize> {
    let bytes = match fs::read(session_jsonl) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let cursors_path = harness_dir.join(CURSORS_FILE);
    let mut cursors = read_cursors(&cursors_path);
    let key = session_jsonl.display().to_string();
    let mut cursor = usize::try_from(cursors.get(&key).copied().unwrap_or(0)).unwrap_or(0);
    if cursor > bytes.len() {
        // The file was rewritten; read it again.
        cursor = 0;
    }
    // Complete lines only: a row still being written waits for the next pass.
    let complete = bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1);
    if complete <= cursor {
        return Ok(0);
    }
    let mut lines: Vec<(usize, &[u8])> = Vec::new();
    let mut start = 0;
    for (index, &byte) in bytes[..complete].iter().enumerate() {
        if byte == b'\n' {
            lines.push((start, &bytes[start..index]));
            start = index + 1;
        }
    }
    let header: Value = lines
        .first()
        .and_then(|(_, line)| serde_json::from_slice(line).ok())
        .unwrap_or(Value::Null);
    let child = header
        .get("rlmDepth")
        .and_then(Value::as_u64)
        .is_some_and(|depth| depth > 0);
    let mut queued = 0;
    if !child {
        let session_id = header.get("id").and_then(Value::as_str).map(str::to_string);
        let cwd = header
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_string);
        let first_new = lines
            .iter()
            .position(|(offset, _)| *offset >= cursor)
            .unwrap_or(lines.len());
        let mut found = Vec::new();
        for index in first_new..lines.len() {
            let Row::User { text, at } = parse_row(lines[index].1) else {
                continue;
            };
            if text.trim().is_empty() || is_injected(&text) || !is_user_correction(&text) {
                continue;
            }
            let Some(corrected) = corrected_call(&lines, index) else {
                continue;
            };
            found.push(QueuedCorrection {
                id: format!("{}@{at}", session_id.as_deref().unwrap_or("session")),
                source: "user".to_string(),
                session_id: session_id.clone(),
                cwd: cwd.clone(),
                at,
                corrected,
                said: Some(text),
                fix: fix_call(&lines, index),
            });
        }
        let skip = found.len().saturating_sub(MAX_PER_PASS);
        queued = enqueue_corrections(harness_dir, &found[skip..])?;
    }
    cursors.insert(key.clone(), complete as u64);
    if cursors.len() > MAX_CURSORS {
        cursors.retain(|known, _| *known == key);
    }
    write_cursors(&cursors_path, &cursors)?;
    Ok(queued)
}

/// The last tool call before row `index`, back to the previous user
/// message.
fn corrected_call(lines: &[(usize, &[u8])], index: usize) -> Option<String> {
    for row in (index.saturating_sub(LOOKBACK_ROWS)..index).rev() {
        match parse_row(lines[row].1) {
            Row::User { text, .. } if !is_injected(&text) => return None,
            Row::Calls(calls) if !calls.is_empty() => return calls.last().cloned(),
            Row::User { .. } | Row::Calls(_) | Row::Other => {}
        }
    }
    None
}

/// The first tool call after row `index`, up to the next user message.
fn fix_call(lines: &[(usize, &[u8])], index: usize) -> Option<String> {
    for (_, line) in lines.iter().skip(index + 1) {
        match parse_row(line) {
            Row::User { text, .. } if !is_injected(&text) => return None,
            Row::Calls(calls) if !calls.is_empty() => return calls.first().cloned(),
            Row::User { .. } | Row::Calls(_) | Row::Other => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use pa_core::refinement::corrections::{MAX_PER_RUN, pending_corrections};
    use serde_json::json;

    use super::*;

    fn row(role: &str, content: &Value) -> String {
        json!({
            "type": "message",
            "timestamp": format!("2026-11-20T00:00:{:02}.000Z", content.to_string().len() % 60),
            "message": {"role": role, "content": content},
        })
        .to_string()
    }

    fn cell(code: &str) -> String {
        row(
            "assistant",
            &json!([{"type": "toolCall", "id": "t", "name": "python_repl", "arguments": {"code": code}}]),
        )
    }

    fn user(text: &str) -> String {
        row("user", &json!([{"type": "text", "text": text}]))
    }

    #[test]
    fn a_user_correction_is_queued_with_the_corrected_call_and_the_fix_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = dir.path().join("harness");
        let cwd = dir.path().join("repo");
        let session = dir.path().join("s.jsonl");
        let header =
            json!({"type": "session", "id": "s1", "cwd": cwd.display().to_string()}).to_string();
        let lines = [
            header,
            user("find the handler"),
            cell("await bash('grep -rn \"fn handle\" crates/')"),
            user("[bash-done] job 1 finished"),
            user("no just use codeflow for that, not grep"),
            cell("print(codeflow.cfg('handle', callers=1))"),
            user("thanks, looks good"),
        ];
        fs::write(&session, format!("{}\n", lines.join("\n"))).expect("write");
        assert_eq!(feed_session(&harness, &session).expect("fed"), 1);
        let pending = pending_corrections(&harness, &cwd, MAX_PER_RUN);
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].corrected,
            "await bash('grep -rn \"fn handle\" crates/')"
        );
        assert_eq!(
            pending[0].fix.as_deref(),
            Some("print(codeflow.cfg('handle', callers=1))")
        );
        assert_eq!(
            pending[0].said.as_deref(),
            Some("no just use codeflow for that, not grep")
        );
        assert_eq!(pending[0].source, "user");
        // The cursor moved: a second pass queues nothing new.
        assert_eq!(feed_session(&harness, &session).expect("fed"), 0);
    }

    #[test]
    fn child_sessions_and_corrections_without_a_prior_call_are_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = dir.path().join("harness");
        let session = dir.path().join("child.jsonl");
        let header = json!({"type": "session", "id": "c", "cwd": "/x", "rlmDepth": 1}).to_string();
        let body = [header, cell("x = 1"), user("this is wrong")].join("\n");
        fs::write(&session, format!("{body}\n")).expect("write");
        assert_eq!(feed_session(&harness, &session).expect("fed"), 0);
        let top = dir.path().join("top.jsonl");
        let header = json!({"type": "session", "id": "t", "cwd": "/x"}).to_string();
        let body = [header, user("hello"), user("this is wrong")].join("\n");
        fs::write(&top, format!("{body}\n")).expect("write");
        assert_eq!(feed_session(&harness, &top).expect("fed"), 0);
    }
}
