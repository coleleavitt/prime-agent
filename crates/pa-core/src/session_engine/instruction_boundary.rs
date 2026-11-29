//! Nested instruction files at the turn boundary (Claude Code's nested
//! memory): after a tool batch, the files its cells opened
//! (`accessedPaths` on the `python_repl` result details) may bring in the
//! instruction files of directories below the working directory and the
//! path-scoped rules they match. Those join the running run as one hidden
//! row, delivered through the steering queue like a feature's context
//! (`feature_boundary`), so the model reads them before its next request.
//!
//! The row's details name the delivered files, so a resumed session does
//! not deliver them again ([`delivered_paths`]), and a file whose row a
//! compaction summarized away is delivered again on its next touch.

use std::path::PathBuf;

use pa_agent::types::{AgentMessage, ToolResultMessage};

use super::steering_fold::FoldAdmissionSlot;
use super::{SessionAgentMessage, session_message_to_loop};
use crate::resources::instructions::{NestedInstructions, render_delivered};

/// The custom type of the hidden row carrying nested instruction files.
pub const NESTED_INSTRUCTIONS_CUSTOM_TYPE: &str = "nested_instructions";

/// The row text's first line: a harness message, not the user.
const NESTED_INSTRUCTIONS_HEADER: &str = "[nested-instructions]";

/// The project files a finished tool batch touched, in call order.
#[must_use]
pub(super) fn touched_paths(tool_results: &[ToolResultMessage]) -> Vec<PathBuf> {
    tool_results
        .iter()
        .filter_map(|result| result.details.as_ref())
        .filter_map(|details| details.get("accessedPaths"))
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(PathBuf::from)
        .collect()
}

/// The hidden row for newly delivered files, or `None` when the touched
/// paths bring nothing new.
#[must_use]
pub(super) fn nested_row(
    nested: &NestedInstructions,
    touched: &[PathBuf],
) -> Option<pa_types::session::CustomMessage> {
    let files = nested.touch(touched);
    if files.is_empty() {
        return None;
    }
    // The harness-message form the core prompt describes (`[<kind>]` first).
    let text = format!("{NESTED_INSTRUCTIONS_HEADER}\n{}", render_delivered(&files));
    let mut row = super::plan_mode::hidden_row(NESTED_INSTRUCTIONS_CUSTOM_TYPE, &text);
    row.details = Some(serde_json::json!({
        "paths": files
            .iter()
            .map(|file| file.path.display().to_string())
            .collect::<Vec<_>>(),
        "kinds": files.iter().map(|file| file.kind.as_str()).collect::<Vec<_>>(),
    }));
    Some(row)
}

/// Deliver the files a finished batch brings in to the running run;
/// `live` are the delivered files the conversation still carries.
pub(super) fn after_turn(
    slot: &FoldAdmissionSlot,
    nested: &NestedInstructions,
    touched: &[PathBuf],
    live: &[PathBuf],
) {
    if touched.is_empty() {
        return;
    }
    let Some(agent) = slot.get().and_then(|admission| admission.agent.upgrade()) else {
        return;
    };
    nested.forget_missing(live);
    let Some(row) = nested_row(nested, touched) else {
        return;
    };
    if let Some(row) = session_message_to_loop(&SessionAgentMessage::Custom(row)) {
        agent.steer(row);
    }
}

/// The files earlier nested rows of a conversation delivered.
#[must_use]
pub fn delivered_paths(messages: &[AgentMessage]) -> Vec<PathBuf> {
    messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Custom(row)
                if row
                    .payload
                    .get("customType")
                    .and_then(serde_json::Value::as_str)
                    == Some(NESTED_INSTRUCTIONS_CUSTOM_TYPE) =>
            {
                row.payload.get("details")
            }
            _ => None,
        })
        .filter_map(|details| details.get("paths"))
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(PathBuf::from)
        .collect()
}
