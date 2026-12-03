//! One JSONL line to the columns the database indexes.

use serde_json::Value;

/// Longest searchable text kept per entry, in bytes.
const TEXT_CAP: usize = 16 * 1024;

/// Custom message types whose bodies are machine context, not conversation:
/// they are stored but not searchable.
const QUIET_CUSTOM_TYPES: &[&str] = &[
    "harness_digest",
    "session_context",
    "session_context_update",
    "feature_context",
    "system_reminder",
    "nested_instructions",
    "dynamic_skills",
];

/// What a line is, for the `entries` table.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Extracted {
    pub entry_id: Option<String>,
    pub parent_id: Option<String>,
    pub kind: String,
    pub subtype: Option<String>,
    pub role: Option<String>,
    pub ts: Option<String>,
    /// The searchable text, when the entry has any.
    pub text: Option<String>,
    /// The session header's fields, for a `session` line.
    pub header: Option<Header>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Header {
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub created: Option<String>,
    pub git_branch: Option<String>,
    pub rlm_depth: Option<i64>,
    pub parent_session: Option<String>,
}

/// Parses one line (without its newline). `None` when it is not a JSON
/// object; such a line is still stored (as kind `invalid`) by the caller.
pub(crate) fn extract(line: &[u8]) -> Option<Extracted> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let object = value.as_object()?;
    let text_of = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_owned);
    let kind = text_of("type").unwrap_or_else(|| "unknown".to_owned());
    let mut out = Extracted {
        entry_id: text_of("id"),
        parent_id: text_of("parentId"),
        ts: text_of("timestamp"),
        kind,
        ..Extracted::default()
    };
    match out.kind.as_str() {
        "session" => {
            out.header = Some(Header {
                session_id: text_of("id"),
                cwd: text_of("cwd"),
                created: text_of("timestamp"),
                git_branch: object
                    .get("git")
                    .and_then(|git| git.get("branch"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                rlm_depth: object.get("rlmDepth").and_then(Value::as_i64),
                parent_session: text_of("parentSession"),
            });
            out.entry_id = None;
        }
        "message" => {
            let message = object.get("message");
            out.role = message
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            out.text = message
                .and_then(|m| m.get("content"))
                .and_then(content_text);
        }
        "custom_message" => {
            out.subtype = text_of("customType");
            let quiet = out
                .subtype
                .as_deref()
                .is_some_and(|sub| QUIET_CUSTOM_TYPES.contains(&sub));
            if !quiet {
                out.text = object.get("content").and_then(content_text);
            }
        }
        "custom" => out.subtype = text_of("customType"),
        "compaction" | "branch_summary" => out.text = text_of("summary"),
        "session_info" => out.text = text_of("name"),
        _ => {}
    }
    Some(out)
}

/// A message or custom message's content as searchable text: a string as is,
/// a block list as its text blocks plus each tool call's name and arguments.
fn content_text(content: &Value) -> Option<String> {
    let mut out = String::new();
    match content {
        Value::String(text) => out.push_str(text),
        Value::Array(blocks) => {
            for block in blocks {
                let piece = match block.get("type").and_then(Value::as_str) {
                    Some("text") => block.get("text").and_then(Value::as_str).map(str::to_owned),
                    Some("toolCall" | "tool_use") => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let args = block
                            .get("arguments")
                            .or_else(|| block.get("input"))
                            .map(Value::to_string)
                            .unwrap_or_default();
                        Some(format!("[{name}] {args}"))
                    }
                    _ => None,
                };
                if let Some(piece) = piece {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&piece);
                }
                if out.len() >= TEXT_CAP {
                    break;
                }
            }
        }
        _ => return None,
    }
    if out.is_empty() {
        return None;
    }
    Some(cap(out))
}

fn cap(mut text: String) -> String {
    if text.len() > TEXT_CAP {
        let mut end = TEXT_CAP;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_blocks_become_text() {
        let line = br#"{"type":"message","id":"a","parentId":"b","timestamp":"t","message":{"role":"assistant","content":[{"type":"text","text":"hello"},{"type":"toolCall","name":"bash","arguments":{"cmd":"ls"}}]}}"#;
        let got = extract(line).unwrap();
        assert_eq!(got.kind, "message");
        assert_eq!(got.role.as_deref(), Some("assistant"));
        assert_eq!(got.text.as_deref(), Some("hello\n[bash] {\"cmd\":\"ls\"}"));
        assert_eq!(got.parent_id.as_deref(), Some("b"));
    }

    #[test]
    fn quiet_custom_messages_are_not_searchable() {
        let line =
            br#"{"type":"custom_message","id":"a","customType":"harness_digest","content":"big"}"#;
        assert_eq!(extract(line).unwrap().text, None);
    }

    #[test]
    fn header_fields() {
        let line = br#"{"type":"session","version":3,"id":"s1","timestamp":"t","cwd":"/x","rlmDepth":2,"git":{"branch":"main"}}"#;
        let header = extract(line).unwrap().header.unwrap();
        assert_eq!(header.session_id.as_deref(), Some("s1"));
        assert_eq!(header.git_branch.as_deref(), Some("main"));
        assert_eq!(header.rlm_depth, Some(2));
    }

    #[test]
    fn non_objects_are_none() {
        assert!(extract(b"not json").is_none());
        assert!(extract(b"[1]").is_none());
    }
}
