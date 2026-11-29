//! Print-mode session slash-command execution: `/compact`, `/refine`,
//! `/goal`, and `/autonomous` run through the pa-core session-command
//! executor and stream the TS print-json shapes; a failed command rejects
//! the prompt wait (stderr, exit 1, never the later prompts).

use std::sync::Arc;

use pa_types::ai::Model;
use serde_json::{Value, json};

use crate::autonomous::AutonomousRuntimeState;
use crate::session_engine::engine::SessionEngine;
use crate::session_engine::headless::goal::PrintGoalSurface;
use crate::session_engine::session_commands::{
    SessionCommandExecution,
    SessionCommandParams,
    execute_session_command,
    session_command_echo_row,
};
use crate::session_engine::slash_commands::SessionSlashCommand;

/// `/compact <args>`: the args are the summary-focus instructions.
fn compact_custom_instructions(command: &SessionSlashCommand) -> Option<String> {
    let args = command.args.trim();
    (!args.is_empty()).then(|| args.to_string())
}

/// The successful manual `compaction_end` event: the TS `CompactionResult` wire shape.
fn manual_compaction_end_success(
    execution: &SessionCommandExecution,
    custom_instructions: Option<&str>,
) -> Value {
    let compaction = execution
        .compaction
        .as_ref()
        .expect("manual compaction_end success requires the compaction run");
    let result = json!({
        "summary": compaction.result.summary,
        "firstKeptEntryId": compaction.result.first_kept_entry_id,
        "tokensBefore": compaction.result.tokens_before,
        "details": compaction
            .entry
            .details
            .clone()
            .unwrap_or(json!({ "readFiles": [], "modifiedFiles": [] })),
    });
    let mut event = json!({
        "type": "compaction_end",
        "reason": "manual",
        "result": result,
        "aborted": false,
        "willRetry": false,
    });
    if let Some(instructions) = custom_instructions {
        event["customInstructions"] = json!(instructions);
    }
    event
}

/// The unsuccessful manual `compaction_end` event: a skip carries its message at
/// `warning` severity, a failure the `Compaction failed: <message>` text.
fn manual_compaction_end_unsuccessful(
    message: &str,
    severity: &str,
    custom_instructions: Option<&str>,
) -> Value {
    let mut event = json!({
        "type": "compaction_end",
        "reason": "manual",
        "aborted": false,
        "willRetry": false,
        "errorMessage": message,
        "errorSeverity": severity,
    });
    if let Some(instructions) = custom_instructions {
        event["customInstructions"] = json!(instructions);
    }
    event
}

/// Execute one session command and stream its surface. The driver owns the exit
/// contract: the execution's `error` field carries the raw failure (stderr, exit 1).
/// A `/refine` hands its background planning to `boundary` — the same disposal
/// drain that finishes every other in-flight refinement.
#[expect(
    clippy::too_many_arguments,
    reason = "the session command needs the engine, its boundary and each per-prompt input; a struct would only shuttle them to this one call"
)]
pub(crate) async fn execute_prompt_session_command(
    engine: &Arc<SessionEngine>,
    goal: &Arc<PrintGoalSurface>,
    model: &Model,
    api_key: Option<String>,
    global_harness_dir: std::path::PathBuf,
    autonomous: &Arc<tokio::sync::Mutex<AutonomousRuntimeState>>,
    boundary: &mut super::boundary::TurnBoundary,
    command: &SessionSlashCommand,
    images: &[pa_agent::types::ImageContent],
) -> SessionCommandExecution {
    // The `preparing`/`running` phase frames bookend the durable echo row, and
    // `/compact`'s `compaction_start` goes out before the summarizer runs.
    goal.emit_command_phase("preparing", &command.text).await;
    goal.emit_command_phase("running", &command.text).await;
    goal.emit_row_pair(&session_command_echo_row(command));
    let is_compact = command.name == "compact";
    let custom_instructions = compact_custom_instructions(command);
    if is_compact {
        let mut event = json!({ "type": "compaction_start", "reason": "manual" });
        if let Some(instructions) = &custom_instructions {
            event["customInstructions"] = json!(instructions);
        }
        goal.emit_stream_event(&event);
    }
    let mut execution = {
        let mut autonomous = autonomous.lock().await;
        let mut params = SessionCommandParams {
            model,
            api_key,
            global_harness_dir,
            autonomous: &mut autonomous,
        };
        execute_session_command(engine, &mut params, command, images).await
    };
    // `/compact`: the settled `compaction_end` precedes any failure result row; a skip stays silent
    // beyond the event.
    if is_compact {
        if let Some(message) = execution
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.ipython_state.as_ref())
        {
            goal.emit_row_pair(message);
        }
        let end = if execution.compaction.is_some() {
            manual_compaction_end_success(&execution, custom_instructions.as_deref())
        } else if let Some(skipped) = execution.compaction_skipped {
            manual_compaction_end_unsuccessful(skipped, "warning", custom_instructions.as_deref())
        } else {
            let error = execution
                .error
                .as_deref()
                .unwrap_or("compaction did not run");
            manual_compaction_end_unsuccessful(
                &format!("Compaction failed: {error}"),
                "error",
                custom_instructions.as_deref(),
            )
        };
        goal.emit_stream_event(&end);
    }
    if let Some(pending) = execution.pending_refinement.take() {
        boundary.report_background_refinement(pending, /*fails_run*/ true);
    }
    // `/goal`: the state change publishes unconditionally, before the queue frame of a scheduled
    // continuation.
    if command.name == "goal" {
        goal.publish_goal_update_forced(engine).await;
    }
    // The queued continuation's preview frame rides while the command action is still the active
    // one.
    if let Some(continuation) = &execution.continuation_message {
        goal.emit_command_queue_hold(&command.text, continuation)
            .await;
    }
    // The executor's first row is the echo (already streamed); the rest — result
    // rows, the `autonomous_status` row, the failure row — follow in order.
    for row in execution.messages.iter().skip(1) {
        goal.emit_row_pair(row);
    }
    if let Some(continuation) = &execution.continuation_message {
        goal.emit_command_queue_drain(continuation).await;
    } else {
        goal.emit_queue_idle().await;
    }
    execution
}
