//! Running one hook command and reading its answer, Claude Code's way:
//!
//! - exit 0: stdout may be a JSON object (`decision`, `reason`, `continue`,
//!   `stopReason`, `hookSpecificOutput.{permissionDecision,
//!   permissionDecisionReason, additionalContext}`); plain stdout is context
//!   for `SessionStart` / `UserPromptSubmit` (for `PreCompact`, added
//!   summary instructions); a `Stop` hook's `continue: false` lets the
//!   agent stop (it was stopping);
//! - exit 2: blocks, with stderr as the reason (for `Stop`: keeps the agent
//!   going, with stderr as the reason it reads);
//! - any other exit, a spawn failure or a timeout: a non-blocking error,
//!   reported and ignored.

use std::path::Path;
use std::process::Stdio;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::{CommandShell, HookCommand, HookEvent, HookKind, OnFailure};

/// The most of a hook's stdout or stderr kept.
const MAX_OUTPUT: usize = 64 * 1024;

/// What one hook answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAnswer {
    /// No decision (exit 0 without one, or a non-blocking error).
    Pass { context: Option<String> },
    /// The hook allows explicitly (`permissionDecision: allow`).
    Allow { context: Option<String> },
    /// The hook asks the user (`permissionDecision: ask`), with the reason
    /// shown to them.
    Ask(String),
    /// The hook refuses, with the reason the model sees.
    Block(String),
}

/// A command's raw outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// `None` when the command did not exit normally (killed, timed out,
    /// failed to spawn).
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// The process a `command` hook runs as: through its shell, or (`args`)
/// the executable itself.
fn process(hook: &HookCommand) -> tokio::process::Command {
    let shell = match &hook.kind {
        HookKind::Command {
            args: Some(args), ..
        } => {
            let mut process = tokio::process::Command::new(&hook.command);
            process.args(args);
            return process;
        }
        HookKind::Command { shell, .. } => *shell,
        HookKind::Http { .. } | HookKind::Prompt { .. } | HookKind::Agent { .. } => {
            CommandShell::Default
        }
    };
    let (program, flag) = match shell {
        CommandShell::Bash => (
            std::env::var("SHELL")
                .ok()
                .filter(|shell| !shell.is_empty())
                .unwrap_or_else(|| "bash".to_string()),
            "-c",
        ),
        CommandShell::PowerShell => ("pwsh".to_string(), "-Command"),
        #[cfg(windows)]
        CommandShell::Default => ("cmd".to_string(), "/C"),
        #[cfg(not(windows))]
        CommandShell::Default => ("sh".to_string(), "-c"),
    };
    let mut process = tokio::process::Command::new(program);
    process.arg(flag).arg(&hook.command);
    process
}

/// How long a hook's pipes are drained after the hook itself exited: a
/// background process it started may hold them open indefinitely.
const PIPE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

type SharedBytes = std::sync::Mutex<Vec<u8>>;

/// Read `reader` into `sink` up to [`MAX_OUTPUT`] bytes (what was read
/// stays in `sink` even if this future is dropped early).
async fn read_capped<R: tokio::io::AsyncRead + Unpin>(reader: Option<R>, sink: &SharedBytes) {
    let Some(mut reader) = reader else {
        return;
    };
    let mut chunk = [0_u8; 8192];
    loop {
        let Ok(read) = reader.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        let mut bytes = sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let room = MAX_OUTPUT.saturating_sub(bytes.len());
        bytes.extend_from_slice(&chunk[..read.min(room)]);
        if bytes.len() >= MAX_OUTPUT {
            return;
        }
    }
}

fn shared_text(sink: &SharedBytes) -> String {
    let bytes = sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Run `hook` with `input`: a `command` hook in `cwd` with the input on its
/// stdin, an `http` hook as a POST of it. Never fails: a spawn or request
/// failure or a timeout is an outcome without a code, and its stderr says
/// why. `prompt` and `agent` hooks need the session's model and run through
/// [`crate::model_hooks`]; here they are a failure.
pub async fn run(hook: &HookCommand, cwd: &Path, session_id: &str, input: &Value) -> Outcome {
    match &hook.kind {
        HookKind::Command { .. } => run_command(hook, cwd, session_id, input).await,
        HookKind::Http { .. } => crate::http::post(hook, input).await,
        HookKind::Prompt { .. } | HookKind::Agent { .. } => Outcome {
            code: None,
            stdout: String::new(),
            stderr: format!(
                "{} hook {:?} needs a session's model",
                hook.kind.type_name(),
                hook.command
            ),
        },
    }
}

async fn run_command(hook: &HookCommand, cwd: &Path, session_id: &str, input: &Value) -> Outcome {
    let mut command = process(hook);
    command
        .envs(hook.env.iter().map(|(name, value)| (name, value)))
        .current_dir(cwd)
        .env("CLAUDE_PROJECT_DIR", cwd)
        .env("PRIME_AGENT_PROJECT_DIR", cwd)
        .env("PRIME_AGENT_SESSION_ID", session_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Outcome {
                code: None,
                stdout: String::new(),
                stderr: format!("cannot run hook {:?}: {error}", hook.command),
            };
        }
    };
    let stdin = child.stdin.take();
    let payload = input.to_string();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_bytes = SharedBytes::default();
    let err_bytes = SharedBytes::default();
    // Boxed: the two read buffers make this future large, and every hook
    // caller awaits it.
    let run = Box::pin(async {
        // The input is written alongside the reads, so a hook that fills its
        // stdout before reading its stdin cannot deadlock on a full pipe.
        let pipes = async {
            let write = async {
                if let Some(mut stdin) = stdin {
                    // A hook that ignores its input may close stdin first.
                    let _ = stdin.write_all(payload.as_bytes()).await;
                    let _ = stdin.shutdown().await;
                }
            };
            tokio::join!(
                write,
                read_capped(stdout, &out_bytes),
                read_capped(stderr, &err_bytes)
            );
        };
        tokio::pin!(pipes);
        let wait = child.wait();
        tokio::pin!(wait);
        let status = tokio::select! {
            () = &mut pipes => wait.await,
            status = &mut wait => {
                // The hook exited: a process it left running in the background
                // may still hold the pipes, so only the output already written
                // is waited for.
                let _ = tokio::time::timeout(PIPE_GRACE, &mut pipes).await;
                status
            }
        };
        Outcome {
            code: status.ok().and_then(|status| status.code()),
            stdout: shared_text(&out_bytes),
            stderr: shared_text(&err_bytes),
        }
    });
    match tokio::time::timeout(hook.timeout, run).await {
        Ok(outcome) => outcome,
        // Dropping the future drops the child: `kill_on_drop` ends it.
        Err(_) => Outcome {
            code: None,
            stdout: String::new(),
            stderr: format!(
                "hook {:?} timed out after {}s",
                hook.command,
                hook.timeout.as_secs_f64()
            ),
        },
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// One hook's answer and the rest of what its JSON output says.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HookOutput {
    pub answer: HookAnswer,
    /// `systemMessage`: shown to the user, not the model.
    pub system_message: Option<String>,
    /// `hookSpecificOutput.updatedInput` (`PreToolUse`), or a
    /// `PermissionRequest` allow's `decision.updatedInput`.
    pub updated_input: Option<Value>,
    /// `hookSpecificOutput.watchPaths` (`SessionStart`, `CwdChanged`,
    /// `FileChanged`): files `FileChanged` watches.
    pub watch_paths: Vec<String>,
    /// `hookSpecificOutput.{action, content}` (`Elicitation`,
    /// `ElicitationResult`).
    pub elicitation: Option<pa_core::features::ElicitationResponse>,
}

impl Default for HookAnswer {
    fn default() -> Self {
        HookAnswer::Pass { context: None }
    }
}

/// Read one outcome as `event`'s [`HookOutput`].
#[must_use]
pub fn output(event: HookEvent, hook: &HookCommand, outcome: &Outcome) -> HookOutput {
    let answer = answer(event, hook, outcome);
    let json = (outcome.code == Some(0))
        .then(|| serde_json::from_str::<Value>(outcome.stdout.trim()).ok())
        .flatten()
        .filter(Value::is_object);
    let Some(json) = json else {
        return HookOutput {
            answer,
            ..HookOutput::default()
        };
    };
    let specific = json.get("hookSpecificOutput").unwrap_or(&Value::Null);
    let updated_input = match event {
        HookEvent::PermissionRequest => specific
            .get("decision")
            .filter(|decision| decision.get("behavior").and_then(Value::as_str) == Some("allow"))
            .and_then(|decision| decision.get("updatedInput")),
        _ => specific.get("updatedInput"),
    }
    .filter(|input| input.is_object())
    .cloned();
    let watch_paths = specific
        .get("watchPaths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let elicitation = specific
        .get("action")
        .and_then(Value::as_str)
        .and_then(pa_core::features::ElicitationAction::parse)
        .filter(|_| matches!(event, HookEvent::Elicitation | HookEvent::ElicitationResult))
        .map(|action| pa_core::features::ElicitationResponse {
            action,
            content: specific
                .get("content")
                .filter(|content| content.is_object())
                .cloned(),
        });
    HookOutput {
        answer,
        system_message: text(&json, "systemMessage"),
        updated_input,
        watch_paths,
        elicitation,
    }
}

/// Read one outcome as `event`'s answer; a non-blocking error is logged.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "one match over the hook-event kinds; splitting would scatter the outcome mapping"
)]
pub fn answer(event: HookEvent, hook: &HookCommand, outcome: &Outcome) -> HookAnswer {
    match outcome.code {
        Some(0) => {}
        Some(2) => {
            let reason = outcome.stderr.trim();
            return HookAnswer::Block(if reason.is_empty() {
                format!(
                    "blocked by hook {:?} from {}",
                    hook.command,
                    hook.source.label()
                )
            } else {
                reason.to_string()
            });
        }
        _ => {
            // `onFailure: "block"` counts a failure as exit code 2 where the
            // event can be blocked.
            if hook.on_failure == OnFailure::Block && event.failure_can_block() {
                let why = outcome.stderr.trim();
                return HookAnswer::Block(format!(
                    "hook {:?} from {} failed{}",
                    hook.command,
                    hook.source.label(),
                    if why.is_empty() {
                        String::new()
                    } else {
                        format!(": {why}")
                    }
                ));
            }
            tracing::warn!(
                target: "pa_hooks",
                event = event.name(),
                command = hook.command.as_str(),
                source = hook.source.label(),
                code = ?outcome.code,
                "hook failed (non-blocking): {}",
                outcome.stderr.trim()
            );
            return HookAnswer::Pass { context: None };
        }
    }
    let stdout = outcome.stdout.trim();
    let json = serde_json::from_str::<Value>(stdout)
        .ok()
        .filter(Value::is_object);
    let Some(json) = json else {
        // Plain stdout is context for the events that inject it (for
        // `PreCompact`, Claude Code's added summary instructions).
        let context = matches!(
            event,
            HookEvent::SessionStart | HookEvent::UserPromptSubmit | HookEvent::PreCompact
        )
        .then(|| stdout.to_string())
        .filter(|text| !text.is_empty());
        return HookAnswer::Pass { context };
    };
    let specific = json.get("hookSpecificOutput").unwrap_or(&Value::Null);
    let context = text(specific, "additionalContext");
    // A stop hook's `continue: false` stops the agent, which is stopping
    // anyway: only a `block` keeps it going.
    if matches!(event, HookEvent::Stop | HookEvent::SubagentStop)
        && json.get("continue") == Some(&Value::Bool(false))
    {
        return HookAnswer::Pass { context };
    }
    if json.get("continue") == Some(&Value::Bool(false)) {
        return HookAnswer::Block(
            text(&json, "stopReason").unwrap_or_else(|| "stopped by a hook".to_string()),
        );
    }
    // A `PermissionRequest` hook decides for the user.
    if let Some(decision) = specific
        .get("decision")
        .filter(|_| event == HookEvent::PermissionRequest)
    {
        match decision.get("behavior").and_then(Value::as_str) {
            Some("allow") => return HookAnswer::Allow { context },
            Some("deny") => {
                return HookAnswer::Block(
                    text(decision, "message").unwrap_or_else(|| "denied by a hook".to_string()),
                );
            }
            _ => {}
        }
    }
    match specific.get("permissionDecision").and_then(Value::as_str) {
        Some("deny") => {
            return HookAnswer::Block(
                text(specific, "permissionDecisionReason")
                    .unwrap_or_else(|| "denied by a hook".to_string()),
            );
        }
        // The session asks the user; without anyone to ask the action is
        // refused (a policy hook must not fail open).
        Some("ask") => {
            return HookAnswer::Ask(
                text(specific, "permissionDecisionReason")
                    .unwrap_or_else(|| "a hook asks for confirmation".to_string()),
            );
        }
        Some("allow") => return HookAnswer::Allow { context },
        _ => {}
    }
    match json.get("decision").and_then(Value::as_str) {
        Some("block") => HookAnswer::Block(
            text(&json, "reason").unwrap_or_else(|| "blocked by a hook".to_string()),
        ),
        Some("approve") => HookAnswer::Allow { context },
        _ => HookAnswer::Pass { context },
    }
}
