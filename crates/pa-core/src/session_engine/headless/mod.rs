//! The daemonless print runtime and its terminal selection. A print/json
//! invocation drives one in-process session (`print_run`): the prompt loop
//! with session commands (`session_command`), the turn-boundary compaction
//! arms and compact-trigger auto-refine (`boundary`), the goal and
//! autonomous continuation loops (`goal`, `autonomous`, `continuation`),
//! and the RLM quiescence drive over the inline subagent host
//! (`rlm_in_process::inline`). The terminal selection picks the run's
//! result for the embedding's stdout/stderr/exit-code rendering. The
//! composition root owns the engine assembly, the output streams, and
//! the exit code.

use pa_types::session::{AgentMessage, CustomMessage, FileEntry};

use super::messages::SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE;

mod autonomous;
pub(crate) mod boundary;
mod continuation;
pub(crate) mod goal;
mod model;
mod print_run;
mod session_command;

pub use model::{HeadlessModelFlags, resolve_headless_thinking_level, select_headless_model};
pub use print_run::{PrintRun, PrintRunConfig, PrintRunOutcome};

/// Where a json-mode run's session events go: the embedding's output
/// stream (stdout for the CLI).
pub type EventSink = std::sync::Arc<dyn Fn(&serde_json::Value) + Send + Sync>;

/// The wire shape of one durable custom row for the json event stream: the
/// custom message in the shared message wire form.
pub(crate) fn custom_row_wire_value(row: &CustomMessage) -> serde_json::Value {
    serde_json::to_value(AgentMessage::Custom(row.clone())).unwrap_or(serde_json::Value::Null)
}

pub const COMPACTION_OUTCOME_CUSTOM_TYPE: &str = "compaction_outcome";
pub const HARNESS_DIGEST_CUSTOM_TYPE: &str = "harness_digest";
pub const REFINEMENT_OUTCOME_CUSTOM_TYPE: &str = "refinement_outcome";
pub const REFINEMENT_NOTICE_CUSTOM_TYPE: &str = "refinement_notice";

/// The primary terminal result of a headless run.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "the assistant message is the common result; boxing it would add an allocation per run for no gain"
)]
pub enum HeadlessPrimary {
    /// The final assistant message.
    Assistant(pa_types::ai::AssistantMessage),
    /// A session slash-command result custom message.
    SlashCommandResult {
        content: String,
        success: bool,
        severity: Option<String>,
    },
}

impl HeadlessPrimary {
    /// Stdout content (None for failed assistant runs).
    #[must_use]
    pub fn stdout_text(&self) -> Option<String> {
        match self {
            HeadlessPrimary::Assistant(message) => {
                let text = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<String>();
                Some(text)
            }
            HeadlessPrimary::SlashCommandResult { content, .. } => Some(content.clone()),
        }
    }

    /// Stderr content when the run should exit non-zero.
    pub fn stderr_text(&self, exit_code: &mut i32) -> Option<String> {
        match self {
            HeadlessPrimary::Assistant(message) => match message.stop_reason {
                pa_types::ai::StopReason::Error | pa_types::ai::StopReason::Aborted => {
                    *exit_code = 1;
                    Some(
                        message
                            .error_message
                            .clone()
                            .filter(|text| !text.is_empty())
                            .unwrap_or_else(|| {
                                format!("Request {}", stop_reason_name(message.stop_reason))
                            }),
                    )
                }
                _ => None,
            },
            HeadlessPrimary::SlashCommandResult {
                success, severity, ..
            } => {
                if !success || severity.as_deref() == Some("error") {
                    *exit_code = 1;
                }
                None
            }
        }
    }
}

fn stop_reason_name(reason: pa_types::ai::StopReason) -> &'static str {
    match reason {
        pa_types::ai::StopReason::Stop => "stop",
        pa_types::ai::StopReason::Length => "length",
        pa_types::ai::StopReason::ToolUse => "tool_use",
        pa_types::ai::StopReason::Error => "error",
        pa_types::ai::StopReason::Aborted => "aborted",
    }
}

/// One compaction outcome trailing the terminal result.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionOutcome {
    pub content: String,
    pub outcome: String,
}

/// The selected terminal result: primary message plus trailing outcomes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HeadlessTerminalResult {
    pub primary: Option<HeadlessPrimary>,
    pub compaction_outcomes: Vec<CompactionOutcome>,
}

/// Pick the terminal result from the message suffix: compaction outcomes
/// are collected, notices skipped, the batch's tool results stepped over
/// (an ended turn settles on them; its assistant message is the answer),
/// the first substantive message primary.
pub fn select_headless_terminal_result(messages: &[AgentMessage]) -> HeadlessTerminalResult {
    let mut index: i64 = messages.len() as i64 - 1;
    let mut compaction_outcomes: Vec<CompactionOutcome> = Vec::new();
    while index >= 0 {
        let message = &messages[index as usize];
        match message {
            AgentMessage::Custom(custom) => match custom.custom_type.as_str() {
                COMPACTION_OUTCOME_CUSTOM_TYPE => {
                    compaction_outcomes.insert(
                        0,
                        CompactionOutcome {
                            content: custom.content.text(),
                            outcome: custom
                                .details
                                .as_ref()
                                .and_then(|details| details.get("outcome"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        },
                    );
                    index -= 1;
                }
                // A corrupt outcome is still part of the suffix; skip it
                // without letting it hide earlier valid outcomes.
                REFINEMENT_OUTCOME_CUSTOM_TYPE
                | REFINEMENT_NOTICE_CUSTOM_TYPE
                | HARNESS_DIGEST_CUSTOM_TYPE
                | super::messages::CONTEXT_CAP_CLAMP_NOTICE_CUSTOM_TYPE => {
                    index -= 1;
                }
                _ => break,
            },
            // An ended turn settles on its batch's tool results: step over
            // them to the assistant message that issued the calls.
            AgentMessage::ToolResult(_) => {
                index -= 1;
            }
            // An ended turn's last assistant row can be only its
            // `rlm.end_turn()` tool call: keep walking to the batch's
            // answer text. A textless row without a tool call stays
            // primary (a failed turn's error row must answer the print).
            AgentMessage::Assistant(assistant)
                if !has_visible_text(assistant) && has_tool_call(assistant) =>
            {
                index -= 1;
            }
            _ => break,
        }
    }
    let primary = if index >= 0 {
        match &messages[index as usize] {
            AgentMessage::Assistant(assistant) => {
                Some(HeadlessPrimary::Assistant(assistant.clone()))
            }
            AgentMessage::Custom(custom)
                if custom.custom_type == SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE =>
            {
                let details = custom.details.clone().unwrap_or_default();
                Some(HeadlessPrimary::SlashCommandResult {
                    content: custom.content.text(),
                    success: details.get("success") == Some(&serde_json::json!(true)),
                    severity: details
                        .get("severity")
                        .and_then(serde_json::Value::as_str)
                        .map(std::string::ToString::to_string),
                })
            }
            _ => None,
        }
    } else {
        None
    };
    HeadlessTerminalResult {
        primary,
        compaction_outcomes,
    }
}

/// Whether an assistant message carries any tool call.
fn has_tool_call(assistant: &pa_types::ai::AssistantMessage) -> bool {
    assistant
        .content
        .iter()
        .any(|block| matches!(block, pa_types::ai::AssistantContentBlock::ToolCall(_)))
}

/// Whether an assistant message carries any non-blank text block.
fn has_visible_text(assistant: &pa_types::ai::AssistantMessage) -> bool {
    assistant.content.iter().any(|block| match block {
        pa_types::ai::AssistantContentBlock::Text(text) => !text.text.trim().is_empty(),
        _ => false,
    })
}

/// Terminal-selection over session entries (rebuilds the message list).
#[must_use]
pub fn select_from_entries(entries: &[FileEntry]) -> HeadlessTerminalResult {
    let messages: Vec<AgentMessage> = entries
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::Message { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect();
    select_headless_terminal_result(&messages)
}
