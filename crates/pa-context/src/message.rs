//! What the context manager reads and writes of one message: its stable
//! identity key, its tag-bearing text, its token estimate, and the two
//! rewrites (the tag prefix, the drop placeholder). Assistant messages are
//! never rewritten: they may carry signed thinking or text signatures.

use std::collections::HashMap;

use pa_agent::types::{
    AgentMessage,
    AssistantContent,
    CustomAgentMessage,
    Message,
    TextContent,
    ToolResultContent,
    UserContent,
    UserPart,
};

/// Characters per estimated token.
const CHARS_PER_TOKEN: usize = 4;
/// The estimate charged for one image.
const IMAGE_TOKENS: usize = 1_000;

/// What kind of message a key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    User,
    Assistant,
    ToolResult,
    /// A displayed custom row: input the session received besides the
    /// user's prompts (an agent message, a task notification, a scheduled
    /// fire). Like a user message it starts a stretch of work, so it is a
    /// historian boundary; it is never tagged or rewritten.
    Input,
    /// A hidden custom row (session context, reminders, the digest).
    Custom,
}

/// The kind of `message`.
pub(crate) fn kind(message: &AgentMessage) -> Kind {
    match message {
        AgentMessage::Standard(Message::User(_)) => Kind::User,
        AgentMessage::Standard(Message::Assistant(_)) => Kind::Assistant,
        AgentMessage::Standard(Message::ToolResult(_)) => Kind::ToolResult,
        AgentMessage::Custom(custom) if custom.payload["display"] == true => Kind::Input,
        AgentMessage::Custom(_) => Kind::Custom,
    }
}

/// Whether a fold range may start at, or end before, `message`.
pub(crate) fn is_boundary(message: &AgentMessage) -> bool {
    matches!(kind(message), Kind::User | Kind::Input)
}

fn custom_timestamp(custom: &CustomAgentMessage) -> Option<i64> {
    custom.payload["timestamp"].as_i64()
}

/// FNV-1a (64-bit) of `parts`, each followed by a separator: a fixed
/// function, so a key computed by a later build matches one a stored state
/// holds.
fn fingerprint<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = OFFSET;
    for part in parts {
        for byte in part.bytes().chain([0xff]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
    }
    format!("{hash:016x}")
}

/// The texts of a user message, images left out: a turn whose images were
/// delegated runs text-only while its journal row keeps them.
fn user_texts(user: &pa_agent::types::UserMessage) -> Vec<&str> {
    match &user.content {
        UserContent::Text(text) => vec![text.as_str()],
        UserContent::Parts(parts) => parts
            .iter()
            .filter_map(|part| match part {
                UserPart::Text(text) => Some(text.text.as_str()),
                UserPart::Image(_) => None,
            })
            .collect(),
    }
}

/// The type and texts of a custom row.
fn custom_texts(custom: &CustomAgentMessage) -> Vec<&str> {
    let mut texts = vec![custom.payload["customType"].as_str().unwrap_or_default()];
    match &custom.payload["content"] {
        serde_json::Value::String(text) => texts.push(text),
        serde_json::Value::Array(parts) => {
            texts.extend(parts.iter().filter_map(|part| part["text"].as_str()));
        }
        _ => {}
    }
    texts
}

/// The identity key of every message, in order: a tool result's call id (a
/// provider that reuses ids, `call_0` every turn, gets the occurrence suffix
/// too, so two outputs never share a tag or a drop); an assistant message's
/// timestamp; a user or displayed custom message's text fingerprint; each
/// with its occurrence when several share one; `None` for hidden custom
/// rows (session context, reminders), which are neither keyed nor
/// boundaries.
///
/// A key must name the same message once the session is rebuilt from its
/// journal (a worker restart, a compaction). User and custom timestamps do
/// not survive that: the worker journals a prompt's accepted row before the
/// engine admits its own copy with a later clock, and a custom row's journal
/// entry keeps only its write time. Keyed by timestamp, the 2026-12-03
/// session lost its folded history on a restart and sent 2.2M tokens.
pub(crate) fn keys(messages: &[AgentMessage]) -> Vec<Option<String>> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    messages
        .iter()
        .map(|message| {
            let base = match message {
                AgentMessage::Standard(Message::ToolResult(result)) => {
                    format!("t:{}", result.tool_call_id)
                }
                AgentMessage::Standard(Message::User(user)) => {
                    format!("u:{}", fingerprint(user_texts(user)))
                }
                AgentMessage::Standard(Message::Assistant(assistant)) => {
                    format!("a:{}", assistant.timestamp)
                }
                AgentMessage::Custom(custom) if kind(message) == Kind::Input => {
                    format!("c:{}", fingerprint(custom_texts(custom)))
                }
                AgentMessage::Custom(_) => return None,
            };
            let occurrence = seen.entry(base.clone()).or_insert(0);
            *occurrence += 1;
            Some(if *occurrence == 1 {
                base
            } else {
                format!("{base}#{occurrence}")
            })
        })
        .collect()
}

fn text_tokens(text: &str) -> usize {
    text.len().div_ceil(CHARS_PER_TOKEN)
}

/// The estimated tokens of `message`.
pub(crate) fn tokens(message: &AgentMessage) -> usize {
    match message {
        AgentMessage::Standard(Message::User(user)) => match &user.content {
            UserContent::Text(text) => text_tokens(text),
            UserContent::Parts(parts) => parts
                .iter()
                .map(|part| match part {
                    UserPart::Text(text) => text_tokens(&text.text),
                    UserPart::Image(_) => IMAGE_TOKENS,
                })
                .sum(),
        },
        AgentMessage::Standard(Message::Assistant(assistant)) => assistant
            .content
            .iter()
            .map(|part| match part {
                AssistantContent::Text(text) => text_tokens(&text.text),
                AssistantContent::Thinking(thinking) => text_tokens(&thinking.thinking),
                AssistantContent::ToolCall(call) => {
                    text_tokens(&call.name) + text_tokens(&call.arguments.to_string())
                }
            })
            .sum(),
        AgentMessage::Standard(Message::ToolResult(result)) => result
            .content
            .iter()
            .map(|part| match part {
                ToolResultContent::Text(text) => text_tokens(&text.text),
                ToolResultContent::Image(_) => IMAGE_TOKENS,
            })
            .sum(),
        AgentMessage::Custom(custom) => text_tokens(&custom.payload.to_string()),
    }
}

/// The text of `message` (images as `[image]`), for the historian, expand
/// and the nudge's sizes.
pub(crate) fn text(message: &AgentMessage) -> String {
    match message {
        AgentMessage::Standard(Message::User(user)) => match &user.content {
            UserContent::Text(text) => text.clone(),
            UserContent::Parts(parts) => parts
                .iter()
                .map(|part| match part {
                    UserPart::Text(text) => text.text.as_str(),
                    UserPart::Image(_) => "[image]",
                })
                .collect::<Vec<_>>()
                .join("\n"),
        },
        AgentMessage::Standard(Message::Assistant(assistant)) => assistant
            .content
            .iter()
            .filter_map(|part| match part {
                AssistantContent::Text(text) => Some(text.text.clone()),
                AssistantContent::Thinking(_) => None,
                AssistantContent::ToolCall(call) => Some(format!(
                    "[call {}] {}",
                    call.name,
                    call.arguments
                        .get("code")
                        .and_then(serde_json::Value::as_str)
                        .map_or_else(|| call.arguments.to_string(), str::to_string)
                )),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        AgentMessage::Standard(Message::ToolResult(result)) => result
            .content
            .iter()
            .map(|part| match part {
                ToolResultContent::Text(text) => text.text.as_str(),
                ToolResultContent::Image(_) => "[image]",
            })
            .collect::<Vec<_>>()
            .join("\n"),
        AgentMessage::Custom(custom) => match &custom.payload["content"] {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Array(parts) => parts
                .iter()
                .map(|part| part["text"].as_str().unwrap_or("[image]"))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => custom.payload.to_string(),
        },
    }
}

/// The one placeholder of a dropped item: a pure function of its tag, so
/// every replay renders the same bytes.
pub(crate) fn placeholder(tag: u32) -> String {
    format!("[dropped §{tag}§]")
}

fn text_content(text: String) -> TextContent {
    TextContent {
        text,
        text_signature: None,
    }
}

/// `message` with `§tag§ ` in front of its first text (a text part inserted
/// when it has none). Only user messages and tool results are tagged.
pub(crate) fn tagged(mut message: AgentMessage, tag: u32) -> AgentMessage {
    let prefix = format!("§{tag}§ ");
    match &mut message {
        AgentMessage::Standard(Message::User(user)) => match &mut user.content {
            UserContent::Text(text) => text.insert_str(0, &prefix),
            UserContent::Parts(parts) => match parts.iter_mut().find_map(|part| match part {
                UserPart::Text(text) => Some(text),
                UserPart::Image(_) => None,
            }) {
                Some(text) => text.text.insert_str(0, &prefix),
                None => parts.insert(
                    0,
                    UserPart::Text(text_content(prefix.trim_end().to_string())),
                ),
            },
        },
        AgentMessage::Standard(Message::ToolResult(result)) => {
            match result.content.iter_mut().find_map(|part| match part {
                ToolResultContent::Text(text) => Some(text),
                ToolResultContent::Image(_) => None,
            }) {
                Some(text) => text.text.insert_str(0, &prefix),
                None => result
                    .content
                    .insert(0, ToolResultContent::text(prefix.trim_end())),
            }
        }
        AgentMessage::Standard(Message::Assistant(_)) | AgentMessage::Custom(_) => {}
    }
    message
}

/// `message` reduced to its placeholder. A tool result keeps its message
/// (the provider pairs it with its call); only user messages and tool
/// results are droppable.
pub(crate) fn dropped(mut message: AgentMessage, tag: u32) -> AgentMessage {
    match &mut message {
        AgentMessage::Standard(Message::User(user)) => {
            user.content = UserContent::Text(placeholder(tag));
        }
        AgentMessage::Standard(Message::ToolResult(result)) => {
            result.content = vec![ToolResultContent::text(placeholder(tag))];
        }
        AgentMessage::Standard(Message::Assistant(_)) | AgentMessage::Custom(_) => {}
    }
    message
}

/// A synthetic user message carrying `text`, stamped `timestamp`.
pub(crate) fn synthetic_user(text: String, timestamp: i64) -> AgentMessage {
    AgentMessage::Standard(Message::User(pa_agent::types::UserMessage {
        content: UserContent::Text(text),
        timestamp,
    }))
}

/// The timestamp of `message` (0 for a custom row without one).
pub(crate) fn timestamp(message: &AgentMessage) -> i64 {
    match message {
        AgentMessage::Standard(Message::User(user)) => user.timestamp,
        AgentMessage::Standard(Message::Assistant(assistant)) => assistant.timestamp,
        AgentMessage::Standard(Message::ToolResult(result)) => result.timestamp,
        AgentMessage::Custom(custom) => custom_timestamp(custom).unwrap_or(0),
    }
}
