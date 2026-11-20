//! `/export` as Markdown or plain text, built from the transcript the client
//! holds: your prompts and the agent's replies as written (Markdown stays
//! Markdown, a quote keeps its `> `), and each tool call with its code and the
//! start of its output. HTML and JSONL exports stay the daemon's.

use std::fmt::Write as _;

use serde_json::Value;

use crate::chat::{ChatEntry, MessageBlock};

/// The longest stretch of one tool's output an export carries.
const OUTPUT_CHARS: usize = 4_000;

/// What `/export` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Markdown,
    Text,
}

impl Format {
    /// The format a path's extension asks for, if one of these.
    pub(crate) fn of_path(path: &str) -> Option<Self> {
        let extension = std::path::Path::new(path)
            .extension()?
            .to_str()?
            .to_ascii_lowercase();
        match extension.as_str() {
            "md" | "markdown" => Some(Self::Markdown),
            "txt" | "text" => Some(Self::Text),
            _ => None,
        }
    }
}

/// A fence longer than any backtick run in `text`.
fn fence(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

fn cut(text: &str) -> String {
    let text = text.trim_end();
    if text.chars().count() <= OUTPUT_CHARS {
        return text.to_string();
    }
    let kept: String = text.chars().take(OUTPUT_CHARS).collect();
    format!(
        "{kept}\n... ({} more characters)",
        text.chars().count() - OUTPUT_CHARS
    )
}

/// A tool call's code (or arguments) and its language for the fence.
fn tool_input(args: &Value) -> (String, &'static str) {
    if let Some(code) = args.get("code").and_then(Value::as_str) {
        return (code.trim_end().to_string(), "python");
    }
    if let Some(command) = args.get("command").and_then(Value::as_str) {
        return (command.trim_end().to_string(), "sh");
    }
    (
        serde_json::to_string_pretty(args).unwrap_or_default(),
        "json",
    )
}

/// The transcript in `format`.
pub(crate) fn render(chat: &[ChatEntry], format: Format) -> String {
    let mut out = String::new();
    for entry in chat {
        match entry {
            ChatEntry::User { text } if !text.trim().is_empty() => match format {
                Format::Markdown => {
                    let _ = write!(out, "## You\n\n{}\n\n", text.trim());
                }
                Format::Text => {
                    let _ = write!(out, "You:\n{}\n\n", text.trim());
                }
            },
            ChatEntry::Assistant(message) => {
                let text: Vec<&str> = message
                    .blocks
                    .iter()
                    .filter_map(|block| match block {
                        MessageBlock::Text(text) => Some(text.trim()),
                        MessageBlock::Thinking(_) => None,
                    })
                    .filter(|text| !text.is_empty())
                    .collect();
                if text.is_empty() {
                    continue;
                }
                match format {
                    Format::Markdown => {
                        let _ = write!(out, "## Agent\n\n{}\n\n", text.join("\n\n"));
                    }
                    Format::Text => {
                        let _ = write!(out, "Agent:\n{}\n\n", text.join("\n\n"));
                    }
                }
            }
            ChatEntry::Tool(card) => {
                let (input, language) = tool_input(&card.args);
                let output = card
                    .result
                    .as_ref()
                    .map(|result| cut(&result.text_output(false)));
                match format {
                    Format::Markdown => {
                        let fenced = fence(&input);
                        let _ = write!(
                            out,
                            "**{}**\n\n{fenced}{language}\n{input}\n{fenced}\n\n",
                            card.name
                        );
                        if let Some(output) = output.filter(|output| !output.is_empty()) {
                            let fenced = fence(&output);
                            let _ = write!(out, "{fenced}\n{output}\n{fenced}\n\n");
                        }
                    }
                    Format::Text => {
                        let _ = writeln!(out, "[{}]", card.name);
                        for line in input.lines() {
                            let _ = writeln!(out, "    {line}");
                        }
                        if let Some(output) = output.filter(|output| !output.is_empty()) {
                            out.push_str("  output:\n");
                            for line in output.lines() {
                                let _ = writeln!(out, "    {line}");
                            }
                        }
                        out.push('\n');
                    }
                }
            }
            _ => {}
        }
    }
    let trimmed = out.trim_end();
    format!("{trimmed}\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::AssistantMessage;
    use crate::tool_card::{ToolCallCard, ToolResultView};

    fn chat() -> Vec<ChatEntry> {
        vec![
            ChatEntry::User {
                text: "draft a reply".to_string(),
            },
            ChatEntry::Tool(Box::new(ToolCallCard {
                name: "python_repl".to_string(),
                args: serde_json::json!({"code": "print(1)"}),
                result: Some(ToolResultView {
                    content: vec![serde_json::json!({"type": "text", "text": "1\n"})],
                    ..ToolResultView::default()
                }),
                ..ToolCallCard::default()
            })),
            ChatEntry::Assistant(Box::new(AssistantMessage {
                blocks: vec![
                    MessageBlock::Thinking("hidden".to_string()),
                    MessageBlock::Text("Here it is:\n\n> Thanks, fixed.".to_string()),
                ],
                has_tool_calls: false,
                streaming: false,
                error: None,
                aborted: false,
            })),
        ]
    }

    #[test]
    fn markdown_keeps_the_messages_as_written_and_fences_tools() {
        assert_eq!(
            render(&chat(), Format::Markdown),
            "## You\n\ndraft a reply\n\n**python_repl**\n\n```python\nprint(1)\n```\n\n```\n1\n```\n\n\
             ## Agent\n\nHere it is:\n\n> Thanks, fixed.\n"
        );
    }

    #[test]
    fn text_indents_tool_calls_and_drops_thinking() {
        let text = render(&chat(), Format::Text);
        assert!(
            text.starts_with(
                "You:\ndraft a reply\n\n[python_repl]\n    print(1)\n  output:\n    1\n"
            ),
            "{text}"
        );
        assert!(
            text.ends_with("Agent:\nHere it is:\n\n> Thanks, fixed.\n"),
            "{text}"
        );
        assert!(!text.contains("hidden"));
    }

    #[test]
    fn the_extension_picks_the_format() {
        assert_eq!(Format::of_path("out/chat.md"), Some(Format::Markdown));
        assert_eq!(Format::of_path("chat.TXT"), Some(Format::Text));
        assert_eq!(Format::of_path("chat.html"), None);
    }
}
