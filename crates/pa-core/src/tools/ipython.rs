//! The `ipython` tool: persistent Python REPL execution through a kernel —
//! the model-facing definition, result text composition, busy-kernel choice,
//! and the rlm bootstrap code. Kernel process management lives behind the
//! [`IpythonKernelProvisioner`] trait, owned by the kernel manager module.

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::json;

use crate::settings::types::DEFAULT_PYTHON_CELL_TIMEOUT_MS;

pub(crate) mod diff;

use diff::generate_diff_string;

use crate::tools::tool_definition::{
    AbortSignal,
    ExecutionMode,
    OnUpdate,
    ToolContentBlock,
    ToolDefinition,
    ToolExecutionResult,
    ToolUpdate,
};

/// Mime types the model context accepts as images.
pub const IMAGE_MIME_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

// Kernel execution types

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KernelErrorInfo {
    pub ename: String,
    pub evalue: String,
    pub traceback: Vec<String>,
}

/// A media attachment loaded into context (e.g. by the attach-image skill).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelAttachment {
    pub mime_type: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ExecuteStatus {
    #[default]
    Ok,
    Error,
    Aborted,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "the four flags are independent facts about one cell (timed out, outlived the interrupt, auto-backgrounded, ended the turn) and can hold together, so no state enum replaces them"
)]
#[derive(Debug, Clone, Default)]
pub struct ExecuteResult {
    pub status: ExecuteStatus,
    pub stdout: String,
    pub stderr: String,
    pub result: Option<String>,
    pub duration_ms: Option<u64>,
    /// Output that arrived without this cell's id, shown separately.
    pub background_output: Option<String>,
    pub error: Option<KernelErrorInfo>,
    pub attachments: Vec<KernelAttachment>,
    /// File edits displayed by this cell, in order.
    pub diffs: Vec<crate::kernel::shared::KernelDiffDisplay>,
    /// The working-tree changes of the cell's `bash()` commands, in reap
    /// order (display and observers only, never the model).
    pub bash_edit_diffs: Vec<pa_bash::EditDiff>,
    /// Agent messages sent from this cell, in order (TS
    /// `sentAgentMessages` on the tool-result details).
    pub sent_agent_messages: Vec<crate::kernel::shared::KernelSentAgentMessage>,
    /// The `bash()` commands this cell started, summarized for display
    /// (`bashCommands` on the tool-result details).
    pub bash_commands: Option<crate::kernel::shared::KernelBashCommands>,
    /// The `bash()` commands that finished while the cell ran, with exit
    /// codes; reported to observers as the `bashCommands` host fact.
    pub executed_bash_commands: Vec<crate::kernel::shared::KernelExecutedBashCommand>,
    /// The files the cell opened (absolute); the tool keeps the ones under
    /// the working directory as `accessedPaths` on the result details.
    pub accessed_paths: Vec<String>,
    /// The files the cell opened for writing (absolute), reported to
    /// observers as the `fileWrites` host fact.
    pub written_paths: Vec<String>,
    /// The per-cell execution timeout fired and interrupted the cell.
    pub timed_out: bool,
    /// The cell ignored the interrupt: the kernel is still running it.
    pub kernel_unresponsive: bool,
    /// The host wrote a `detach` frame (the auto-background timer, or the
    /// time limit, which tries the move before it interrupts).
    /// For an async cell that yields to the kernel loop, `result` carries
    /// the `[Still running...]` marker and the cell continues in
    /// `_detached_bodies`; for a sync-blocked cell, the flag is `true` but
    /// `result` is the cell's own outcome (the detach was a no-op, and the
    /// hard `cell_timeout_ms` is the next lever).
    pub auto_backgrounded: bool,
    /// The cell ended the turn via the sanctioned `rlm.end_turn()` call:
    /// the host marked the execution, and this result terminates the tool
    /// batch (the "turn ended" note on the tool-result text).
    pub ended_turn: bool,
    /// The cell's `rlm.session.messages` reads (`transcriptReads` on the
    /// tool-result details).
    pub transcript_reads: Vec<serde_json::Value>,
    /// The time limit that interrupted this cell, if one did.
    pub timed_out_after_ms: Option<u64>,
}

/// The wire form of one sent agent message (TS `KernelSentAgentMessage`):
/// `id`, `message`, `deliveryStatus`, `receiverRole` when present, and the
/// `target` endpoint (`sessionName` only when present).
#[must_use]
pub fn sent_agent_message_json(
    sent: &crate::kernel::shared::KernelSentAgentMessage,
) -> serde_json::Value {
    use crate::kernel::shared::{SentAgentMessageTarget, SentDeliveryStatus};
    let crate::kernel::shared::KernelSentAgentMessage {
        id,
        message,
        delivery_status,
        receiver_role,
        target:
            SentAgentMessageTarget {
                active_session_id,
                session_id,
                session_name,
            },
    } = sent;
    let delivery = match delivery_status {
        SentDeliveryStatus::Delivered => "delivered",
        SentDeliveryStatus::Queued => "queued",
        SentDeliveryStatus::Digest => "digest",
    };
    let mut value = json!({
        "id": id,
        "message": message,
        "deliveryStatus": delivery,
        "target": {
            "activeSessionId": active_session_id,
            "sessionId": session_id,
        },
    });
    if let Some(role) = receiver_role {
        value["receiverRole"] = json!(role.as_str());
    }
    if let Some(name) = session_name {
        value["target"]["sessionName"] = json!(name);
    }
    value
}

/// The kernel is still running a previously interrupted cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelBusyAfterInterruptError {
    pub message: String,
}

impl std::fmt::Display for KernelBusyAfterInterruptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl Default for KernelBusyAfterInterruptError {
    fn default() -> Self {
        Self {
            message: "The Python kernel is still running the previously interrupted cell. Wait and try again, or kill the kernel to start fresh.".to_string(),
        }
    }
}

#[derive(Debug)]
pub enum KernelExecError {
    /// The kernel is busy with a previously interrupted cell.
    BusyAfterInterrupt(KernelBusyAfterInterruptError),
    /// The kernel process died running the cell; the next call gets a
    /// fresh kernel.
    KernelExited(crate::kernel::shared::KernelExitedError),
    /// Any other kernel failure.
    Other(anyhow::Error),
}

impl KernelExecError {
    /// True when this error is a busy-after-interrupt error.
    #[must_use]
    pub fn is_busy_after_interrupt(&self) -> bool {
        matches!(self, KernelExecError::BusyAfterInterrupt(_))
    }

    /// The model-facing message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            KernelExecError::BusyAfterInterrupt(err) => err.message.clone(),
            KernelExecError::KernelExited(err) => err.to_string(),
            // The full context chain, not just the outermost layer: a bare
            // top-level message hides the actual cause of kernel failures.
            KernelExecError::Other(err) => format!("{err:#}"),
        }
    }
}

pub type StreamFn<'a> = Option<&'a (dyn Fn(&str, &'static str) + Send + Sync)>;

pub type LateSentAgentMessageHandler =
    std::sync::Arc<dyn Fn(&str, crate::kernel::shared::KernelSentAgentMessage) + Send + Sync>;

pub struct KernelExecuteOptions<'a> {
    pub signal: Option<AbortSignal>,
    /// Interrupt the cell after this many milliseconds of kernel time
    /// (time spent waiting on host requests such as sub-agent runs does not
    /// count). `None` runs unbounded.
    pub execution_timeout_ms: Option<u64>,
    /// The model's per-call `timeout`, clamped to the allowed range; `None`
    /// keeps the session's default limit.
    pub timeout_ms: Option<u64>,
    /// Wall-clock budget after which an async cell is moved to the
    /// background by writing a `detach` frame (Claude Code's `fHe`
    /// setTimeout shape). `None` and zero disable the timer. See
    /// [`DEFAULT_CELL_AUTO_BACKGROUND_MS`] and
    /// [`CELL_AUTO_BACKGROUND_ENV`].
    pub auto_background_ms: Option<u64>,
    /// Streams cell output while the cell runs.
    pub on_stream: StreamFn<'a>,
    pub on_late_sent_agent_message: Option<crate::kernel::shared::LateSentAgentMessageCallback>,
}

type ExecuteCellFuture =
    Pin<Box<dyn Future<Output = Result<ExecuteResult, KernelExecError>> + Send>>;

/// A running kernel able to execute code cells.
pub trait KernelExecutor: Send + Sync {
    /// Execute one cell in the persistent kernel.
    fn execute(&self, code: &str, options: KernelExecuteOptions<'_>) -> ExecuteCellFuture;
}

/// Startup progress handler (TS: `KernelBootstrapProgressHandler`).
pub type BootstrapProgressHandler = Arc<dyn Fn(&str) + Send + Sync>;

type EnsureFuture = Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>>;

/// Owns the lazy create+start+bootstrap of one session's Python kernel.
/// Implementations memoize one running kernel (concurrent `ensure` calls await
/// the same in-flight startup; a failed startup clears the memo), and `kill`
/// terminates the kernel losing all in-memory state. Object-safe on purpose.
pub trait IpythonKernelProvisioner: Send + Sync {
    /// Start (or reuse) the kernel; resolves once it is ready to execute.
    fn ensure(
        &self,
        on_progress: Option<BootstrapProgressHandler>,
        signal: Option<AbortSignal>,
    ) -> EnsureFuture;

    /// Kill the kernel immediately, losing all in-memory state.
    fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    /// The unexpected exit of a kernel that was replaced by a fresh one and
    /// not yet reported, handed out once (the one-time restart notice).
    /// Provisioners whose kernels cannot die on their own keep the default.
    fn take_unreported_exit(&self) -> Option<crate::kernel::shared::KernelUnexpectedExit> {
        None
    }

    /// The restore outcome of the boot that followed this tool's kill, handed out
    /// once so the tool result can say which names came back.
    fn take_restart_restore(&self) -> Option<crate::kernel::state_snapshot::RestoreResult> {
        None
    }

    /// No result will report an unclaimed restart restore: fall back to the
    /// next-turn notice.
    fn release_restart_restore(&self) {}

    /// The owning session's id, for log lines only.
    fn log_session_id(&self) -> String {
        String::new()
    }
}

/// The one-time notice on the first cell after the kernel died on its own
/// and was replaced (TS `kernelCrashRecoveryNotice`).
#[must_use]
pub fn kernel_crash_recovery_notice(exit: &crate::kernel::shared::KernelUnexpectedExit) -> String {
    format!(
        "<ipython_kernel_reset>\nThe Python kernel was restarted after it exited unexpectedly ({}) at {}; variables were revived from the last snapshot, but imports, live handles, open resources, and background tasks from before are gone.\n</ipython_kernel_reset>",
        exit.cause(),
        crate::session::manager::format_iso(i64::try_from(exit.at_ms).unwrap_or(i64::MAX)),
    )
}

/// The per-cell execution timeout used when nothing configures one: ten
/// minutes of kernel time, far above a full test suite run.
pub const DEFAULT_IPYTHON_CELL_TIMEOUT_MS: u64 = 600_000;

/// Env override for the per-cell execution timeout, in milliseconds; `0`
/// disables it.
pub const IPYTHON_CELL_TIMEOUT_ENV: &str = "PRIME_AGENT_IPYTHON_TIMEOUT_MS";

/// The per-cell execution timeout from `raw` (the env value): unset or
/// unparsable falls back to the default, `0` disables the timeout.
#[must_use]
pub fn resolve_cell_timeout_ms(raw: Option<&str>) -> Option<u64> {
    match raw.map(str::trim).map(str::parse::<u64>) {
        Some(Ok(0)) => None,
        Some(Ok(ms)) => Some(ms),
        Some(Err(_)) | None => Some(DEFAULT_IPYTHON_CELL_TIMEOUT_MS),
    }
}

/// The wall-clock budget after which a still-running cell is moved to the
/// background (Claude Code's `fHe` `setTimeout` default: 120s, see
/// `chunk-e6aww6q8.js`). Distinct from the hard `cell_timeout_ms`, which
/// interrupts; this one detaches cooperatively (the cell keeps running on
/// the kernel's event loop and settles via `[cell-done]`).
pub const DEFAULT_CELL_AUTO_BACKGROUND_MS: u64 = 120_000;

/// Env override for the per-cell auto-background budget, in milliseconds;
/// `0` disables the timer (parity with CC's
/// `CLAUDE_CODE_AUTO_BACKGROUND_TIMEOUT_MS` posture: a main agent with the
/// var cleared keeps the default; `0` opts out entirely).
pub const CELL_AUTO_BACKGROUND_ENV: &str = "PRIME_AGENT_CELL_AUTO_BACKGROUND_MS";

/// The per-cell auto-background budget from `raw` (the env value): unset or
/// unparsable falls back to the default, `0` disables.
#[must_use]
pub fn resolve_cell_auto_background_ms(raw: Option<&str>) -> Option<u64> {
    match raw.map(str::trim).map(str::parse::<u64>) {
        Some(Ok(0)) => None,
        Some(Ok(ms)) => Some(ms),
        Some(Err(_)) | None => Some(DEFAULT_CELL_AUTO_BACKGROUND_MS),
    }
}

/// The notice on a cell the execution timeout interrupted.
#[must_use]
pub fn cell_timeout_notice(timeout_ms: u64, kernel_killed: bool) -> String {
    let seconds = timeout_ms.div_ceil(1_000);
    let outcome = if kernel_killed {
        "The kernel did not stop after the interrupt, so it was killed. A fresh kernel starts on the next call: variables come back from the last snapshot, but imports, live handles, async tasks, and open resources from before are gone; recreate them before using them."
    } else {
        "The kernel stopped the cell; its state is preserved."
    };
    format!(
        "<ipython_timeout>\nThe cell exceeded the {seconds}s execution timeout and was interrupted (time spent waiting on sub-agents does not count). {outcome} Common causes: a subprocess without timeout=, a git command waiting for an editor (set GIT_EDITOR=true), a network call without a timeout. Retry with a bounded command, or run long work in the background. The limit is set by {IPYTHON_CELL_TIMEOUT_ENV}.\n</ipython_timeout>"
    )
}

/// The notice on a cancelled cell whose kernel ignored the interrupt and
/// was killed so later calls do not find it busy.
#[must_use]
pub fn unresponsive_kernel_killed_notice() -> &'static str {
    "<ipython_kernel_reset>\nThe cancelled cell did not stop after the interrupt, so the Python kernel was killed. A fresh kernel starts on the next call: variables come back from the last snapshot, but imports, live handles, async tasks, and open resources from before are gone; recreate them before using them.\n</ipython_kernel_reset>"
}

pub fn kernel_restart_notice() -> &'static str {
    "<ipython_kernel_reset>\nThe Python kernel was restarted after a previous interrupted cell kept running. Imports, live handles, async tasks, and open resources from before the restart are gone; recreate them before using them.\n</ipython_kernel_reset>"
}

/// The restart notice plus what the restart did to the variables. `restore` is the
/// revive that followed the kill (names that came back, those that did not);
/// without one, `boot_deferred` says the fresh kernel has not started yet (its
/// revive is reported by the next result) and otherwise no snapshot was revived.
#[must_use]
pub fn kernel_restart_report(
    restore: Option<&crate::kernel::state_snapshot::RestoreResult>,
    boot_deferred: bool,
) -> String {
    let state = match restore {
        Some(restore) => restart_restore_report(restore),
        None if boot_deferred => "<ipython_state_restored>\nVariables come back from the last state snapshot when one exists; the next result names them.\n</ipython_state_restored>".to_string(),
        None => "<ipython_state_restored>\nNo state snapshot was revived; recreate the variables you need.\n</ipython_state_restored>".to_string(),
    };
    format!("{}\n{state}", kernel_restart_notice())
}

/// What a revive after a restart brought back, in the model's own result.
#[must_use]
pub fn restart_restore_report(restore: &crate::kernel::state_snapshot::RestoreResult) -> String {
    format!(
        "<ipython_state_restored>\n{}\n</ipython_state_restored>",
        crate::session_engine::state_restore_notice::notice_content(restore)
    )
}

// Tool definition

/// Turn kernel image attachments into image blocks; non-images are dropped.
pub fn image_blocks_from_attachments(attachments: &[KernelAttachment]) -> Vec<ToolContentBlock> {
    attachments
        .iter()
        .filter(|a| IMAGE_MIME_TYPES.contains(&a.mime_type.as_str()))
        .map(|a| ToolContentBlock::Image {
            data: a.data.clone(),
            mime_type: a.mime_type.clone(),
        })
        .collect()
}

fn format_execute_text(
    result: &ExecuteResult,
    background_output: Option<&str>,
    kernel_restarted: bool,
) -> String {
    let mut text = result.stdout.clone();
    if !result.stderr.is_empty() {
        text.push_str(if text.is_empty() { "" } else { "\n" });
        text.push_str(&result.stderr);
    }
    if let Some(result_text) = &result.result {
        text.push_str(if text.is_empty() { "" } else { "\n" });
        text.push_str(result_text);
    }
    if let Some(limit_ms) = result.timed_out_after_ms {
        // Replaces the KeyboardInterrupt traceback, which only says where the cell was.
        text.push_str(if text.is_empty() { "" } else { "\n" });
        text.push_str(&cell_timeout_message(limit_ms, kernel_restarted));
    } else if result.status == ExecuteStatus::Error
        && let Some(error) = &result.error
    {
        text.push_str(if text.is_empty() { "" } else { "\n" });
        text.push_str(&error.traceback.join("\n"));
    }
    if let Some(background) = background_output {
        let separator = if text.is_empty() { "" } else { "\n" };
        let _ = write!(
            text,
            "{separator}[background output (unattributed)]\n{background}"
        );
    }
    text
}

/// The model-facing cause and fix for a cell interrupted at its time limit.
fn cell_timeout_message(limit_ms: u64, kernel_restarted: bool) -> String {
    let mut message = format!(
        "This cell was interrupted after {}: long blocking work stops the session. Make it \
non-blocking: start the work as a task (`task = asyncio.create_task(...)`; wrap blocking libraries \
with `asyncio.to_thread`) and check `task.done()` / `task.result()` in later cells. Run shell \
commands with `bash()`. A cell that legitimately needs longer can pass a larger `timeout` (max \
{PYTHON_REPL_TIMEOUT_MAX_S} s), but long work belongs in tasks.",
        humanize_ms(limit_ms)
    );
    if kernel_restarted {
        message.push_str(" The cell did not stop on the interrupt, so the kernel was restarted.");
    }
    message
}

/// Milliseconds as one plain reading: whole seconds when the value divides,
/// a decimal otherwise, raw milliseconds under one second.
fn humanize_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else {
        format!("{}.{:03}s", ms / 1000, ms % 1000)
    }
}

/// Run one cell on the provisioner's kernel. A kernel still busy with an
/// interrupted cell is replaced (nobody can choose to wait, and every later
/// call would hit the same wedged cell: TS #2135), and a cell that outlived
/// its limit and ignored the interrupt kills its kernel; `kernel_restarted`
/// reports either.
async fn execute_cell(
    provisioner: &dyn IpythonKernelProvisioner,
    report_startup_progress: &BootstrapProgressHandler,
    code: &str,
    execute: KernelExecuteOptions<'_>,
    kernel_restarted: &mut bool,
) -> Result<ExecuteResult, KernelExecError> {
    loop {
        let manager = provisioner
            .ensure(
                Some(report_startup_progress.clone()),
                execute.signal.clone(),
            )
            .await
            .map_err(KernelExecError::Other)?;
        let result = manager
            .execute(
                code,
                KernelExecuteOptions {
                    signal: execute.signal.clone(),
                    execution_timeout_ms: execute.execution_timeout_ms,
                    timeout_ms: execute.timeout_ms,
                    auto_background_ms: execute.auto_background_ms,
                    on_stream: execute.on_stream,
                    on_late_sent_agent_message: execute.on_late_sent_agent_message.clone(),
                },
            )
            .await;
        match result {
            Ok(result) => {
                if result.timed_out_after_ms.is_some() && result.status == ExecuteStatus::Aborted {
                    provisioner.kill().await;
                    *kernel_restarted = true;
                }
                return Ok(result);
            }
            Err(err) => {
                let aborted = execute
                    .signal
                    .as_ref()
                    .is_some_and(tokio_util::sync::CancellationToken::is_cancelled);
                if !err.is_busy_after_interrupt() || aborted {
                    return Err(err);
                }
                provisioner.kill().await;
                *kernel_restarted = true;
            }
        }
    }
}

pub struct IpythonToolOptions {
    /// Shared provisioner owning the kernel lifecycle.
    pub provisioner: Arc<dyn IpythonKernelProvisioner>,
    pub on_late_sent_agent_message: Option<LateSentAgentMessageHandler>,
    /// Per-cell execution timeout in milliseconds; `None` runs unbounded.
    pub cell_timeout_ms: Option<u64>,
    /// Per-cell auto-background budget in milliseconds; a still-running
    /// async cell at this age writes a `detach` frame and keeps running on
    /// the kernel loop. `None` and zero disable the timer. See
    /// [`DEFAULT_CELL_AUTO_BACKGROUND_MS`] and [`CELL_AUTO_BACKGROUND_ENV`].
    pub auto_background_ms: Option<u64>,
}

pub fn ipython_tool_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "required": ["code"],
        "properties": {
            "code": {
                "type": "string",
                "description": "Python code to execute in the persistent Python REPL. Use the target project's own environment for project imports, tests, scripts, CLIs, and dependency checks instead of direct kernel imports."
            },
            "timeout": {
                "type": "integer",
                "description": format!(
                    "Seconds before this cell is interrupted (default {} unless the user configured otherwise, max {PYTHON_REPL_TIMEOUT_MAX_S}).",
                    DEFAULT_PYTHON_CELL_TIMEOUT_MS / 1000
                )
            }
        }
    })
}

/// The largest per-call `timeout` the model may pass, in seconds.
pub const PYTHON_REPL_TIMEOUT_MAX_S: u64 = 180;

/// The model's `timeout` argument as a cell limit in milliseconds, clamped to
/// 1..=[`PYTHON_REPL_TIMEOUT_MAX_S`] seconds.
fn timeout_arg_ms(params: &serde_json::Value) -> Option<u64> {
    let seconds = params.get("timeout")?.as_f64()?;
    Some((seconds as u64).clamp(1, PYTHON_REPL_TIMEOUT_MAX_S) * 1000)
}

pub fn ipython_tool_description() -> &'static str {
    "Execute Python code in a persistent Python REPL. Top-level `await` is supported. Variables, imports, and loaded data persist across calls, and are revived on a best-effort basis when a session is resumed (objects that cannot be serialized are dropped and reported). Run shell commands with `bash('cmd')` / `await bash('cmd')`. Project imports, tests, scripts, CLIs, and dependency checks should run through the target project's own environment."
}

#[tracing::instrument(
    level = "debug",
    name = "tool_ipython_execute",
    skip(options, on_update, on_late_sent_agent_message)
    fields(code),
)]
pub async fn execute_ipython(
    options: &IpythonToolOptions,
    code: &str,
    timeout_ms: Option<u64>,
    signal: Option<AbortSignal>,
    on_update: Option<OnUpdate>,
    on_late_sent_agent_message: Option<crate::kernel::shared::LateSentAgentMessageCallback>,
) -> anyhow::Result<ToolExecutionResult> {
    let report_startup_progress: BootstrapProgressHandler = {
        let on_update = on_update.clone();
        Arc::new(move |message: &str| {
            if let Some(on_update) = &on_update {
                on_update(ToolUpdate {
                    content: vec![ToolContentBlock::text(message.to_string())],
                    details: Some(json!({ "status": "starting" })),
                });
            }
        })
    };

    // Stream cell output chunks as in-flight updates (TS onStream).
    let stream_update = |chunk: &str, _stream: &'static str| {
        if let Some(on_update) = &on_update {
            on_update(ToolUpdate {
                content: vec![ToolContentBlock::text(chunk.to_string())],
                details: Some(json!({ "status": "ok" })),
            });
        }
    };

    let started = std::time::Instant::now();
    let mut kernel_restarted = false;
    let result = execute_cell(
        options.provisioner.as_ref(),
        &report_startup_progress,
        code,
        KernelExecuteOptions {
            signal,
            execution_timeout_ms: options.cell_timeout_ms,
            timeout_ms,
            auto_background_ms: options.auto_background_ms,
            on_stream: Some(&stream_update),
            on_late_sent_agent_message,
        },
        &mut kernel_restarted,
    )
    .await;

    // The revive that followed a restart this call (or an earlier one) caused:
    // a result that cannot say what happened hands it back as a parked notice.
    let restart_restore = if result.is_ok() {
        options.provisioner.take_restart_restore()
    } else {
        options.provisioner.release_restart_restore();
        None
    };
    let r = match result {
        Ok(r) => r,
        // The interpreter died running this cell. Never re-run the cell (a
        // cell that crashes the interpreter would loop); the provisioner
        // serves a fresh kernel on the next call, so say what happened.
        Err(KernelExecError::KernelExited(error)) => {
            return Ok(kernel_crash_result(&error, started, kernel_restarted));
        }
        Err(err) => return Err(anyhow::anyhow!("{}", err.message())),
    };

    // Escalate past an ignored interrupt: a wedged kernel would answer every
    // later call with busy-after-interrupt, and nobody can choose to wait
    // (TS #2135). A cell past its time limit was already replaced in
    // `execute_cell`.
    let kill_unresponsive = r.kernel_unresponsive && r.timed_out_after_ms.is_none();
    if kill_unresponsive {
        options.provisioner.kill().await;
    }
    let mut text = format_execute_text(&r, r.background_output.as_deref(), kernel_restarted);
    let escalation_notice = if r.timed_out {
        options
            .cell_timeout_ms
            .map(|ms| cell_timeout_notice(ms, kill_unresponsive))
    } else if kill_unresponsive {
        Some(unresponsive_kernel_killed_notice().to_string())
    } else {
        None
    };
    if let Some(notice) = escalation_notice {
        text = if text.is_empty() {
            notice
        } else {
            format!("{text}\n\n{notice}")
        };
    }
    let boot_deferred = r.timed_out_after_ms.is_some() && r.status == ExecuteStatus::Aborted;
    let restart_report = if kernel_restarted {
        Some(kernel_restart_report(
            restart_restore.as_ref(),
            boot_deferred,
        ))
    } else {
        restart_restore.as_ref().map(restart_restore_report)
    };
    if restart_report.is_some() {
        tracing::info!(
            session_id = %options.provisioner.log_session_id(),
            kernel_restarted,
            restored = restart_restore.as_ref().map_or(0, |restore| restore.restored.len()),
            failed = restart_restore.as_ref().map_or(0, |restore| restore.failed.len()),
            boot_deferred,
            "kernel.restore_notice.tool_report"
        );
    }
    if let Some(report) = restart_report {
        text = if text.is_empty() {
            report
        } else {
            format!("{report}\n\n{text}")
        };
    }
    if let Some(exit) = options.provisioner.take_unreported_exit() {
        let notice = kernel_crash_recovery_notice(&exit);
        text = if text.is_empty() {
            notice
        } else {
            format!("{notice}\n\n{text}")
        };
    }
    // The sanctioned turn-end confirmation: short, and it lands in the
    // transcript for replay of the ended turn.
    if r.ended_turn {
        let separator = if text.is_empty() { "" } else { "\n" };
        let _ = write!(text, "{separator}turn ended");
    }

    let image_blocks = image_blocks_from_attachments(&r.attachments);
    let mut content = vec![ToolContentBlock::text(text)];
    content.extend(image_blocks);

    // A timed-out cell is an error even when it had to be force-aborted:
    // nobody aborted it.
    let status = match r.status {
        ExecuteStatus::Ok => "ok",
        ExecuteStatus::Aborted if r.timed_out_after_ms.is_none() => "aborted",
        ExecuteStatus::Error | ExecuteStatus::Aborted => "error",
    };
    let mut details = json!({
        "status": status,
        "kernelRestarted": kernel_restarted,
    });
    if r.timed_out || r.timed_out_after_ms.is_some() {
        details["timedOut"] = json!(true);
    }
    if let Some(limit_ms) = r.timed_out_after_ms {
        details["timedOutAfterMs"] = json!(limit_ms);
    }
    if kill_unresponsive {
        details["kernelKilled"] = json!(true);
    }
    if let Some(duration) = r.duration_ms {
        details["durationMs"] = json!(duration);
    }
    if !r.stdout.is_empty() {
        details["stdout"] = json!(r.stdout);
    }
    if !r.stderr.is_empty() {
        details["stderr"] = json!(r.stderr);
    }
    if let Some(result_text) = &r.result {
        details["result"] = json!(result_text);
    }
    if let Some(bash) = &r.bash_commands {
        details["bashCommands"] = json!({
            "first": bash.first,
            "count": bash.count,
            "lines": bash.lines,
        });
    }
    if !r.transcript_reads.is_empty() {
        details["transcriptReads"] = json!(r.transcript_reads);
    }
    if let Some(background) = &r.background_output {
        details["backgroundOutput"] = json!(background);
    }
    if !r.accessed_paths.is_empty() {
        details["accessedPaths"] = json!(r.accessed_paths);
    }
    if let Some(error) = &r.error {
        details["error"] = json!({
            "ename": error.ename,
            "evalue": error.evalue,
            "traceback": error.traceback,
        });
        details["errorEname"] = json!(error.ename);
    }
    let mut diffs: Vec<serde_json::Value> = r
        .diffs
        .iter()
        .map(|diff| {
            let start_line = diff
                .start_line
                .and_then(|line| usize::try_from(line).ok())
                .unwrap_or(1);
            json!({
                "path": diff.path,
                "diff": generate_diff_string(&diff.old_str, &diff.new_str, 4, start_line),
            })
        })
        .collect();
    diffs.extend(bash_diff_entries(&r.bash_edit_diffs));
    if !diffs.is_empty() {
        details["diffs"] = json!(diffs);
    }
    if !r.sent_agent_messages.is_empty() {
        details["sentAgentMessages"] = json!(
            r.sent_agent_messages
                .iter()
                .map(sent_agent_message_json)
                .collect::<Vec<_>>()
        );
    }

    // Host facts for in-process observers (never persisted): the cell's
    // finished `bash()` commands with exit codes, TS `bashCommands` shape,
    // and the files it opened for writing (`fileWrites`, absolute paths).
    let host_facts = cell_host_facts(&r);

    // The flagged cell ends the turn: the batch rule terminates the run's
    // turn once every call in the message has executed.
    Ok(ToolExecutionResult {
        content,
        details: Some(details),
        is_error: r.status == ExecuteStatus::Error || r.status == ExecuteStatus::Aborted,
        host_facts,
        terminate: r.ended_turn.then_some(true),
    })
}

/// Files of a cell's bash diffs shown with their rows (Claude Code's
/// `G9e`); the rest are counted.
const BASH_DIFF_MAX_FILES: usize = 5;
/// The longest bash diff shown, in rows and characters (`cqt`, `SWi`).
const BASH_DIFF_MAX_LINES: usize = 400;
const BASH_DIFF_MAX_CHARS: usize = 64_000;

/// The `details.diffs` entries of a cell's bash diffs: `{"path", "diff",
/// "source": "bash"}` for the first files whose diff fits the caps (the path
/// relative to the repository), then one `{"source": "bash", "moreFiles":
/// N}` counting every other changed file.
fn bash_diff_entries(diffs: &[pa_bash::EditDiff]) -> Vec<serde_json::Value> {
    let mut entries = Vec::new();
    let mut more = 0usize;
    for diff in diffs {
        more += diff.more_files;
        for file in &diff.files {
            let text = generate_diff_string(&file.before, &file.after, 4, 1);
            let fits = !text.is_empty()
                && text.lines().count() <= BASH_DIFF_MAX_LINES
                && text.chars().count() <= BASH_DIFF_MAX_CHARS;
            if !fits || entries.len() == BASH_DIFF_MAX_FILES {
                more += 1;
                continue;
            }
            let path = file
                .path
                .strip_prefix(&diff.repo_root)
                .unwrap_or(&file.path);
            entries.push(json!({
                "path": path.display().to_string(),
                "diff": text,
                "source": "bash",
            }));
        }
    }
    if more > 0 {
        entries.push(json!({"source": "bash", "moreFiles": more}));
    }
    entries
}

/// The host facts of a finished cell: `bashCommands` (the finished
/// `bash()` commands with exit codes) and `fileWrites` (the files it opened
/// for writing), each only when non-empty; `Null` when neither is.
fn cell_host_facts(r: &ExecuteResult) -> serde_json::Value {
    let mut facts = serde_json::Map::new();
    if !r.executed_bash_commands.is_empty() {
        facts.insert(
            "bashCommands".to_string(),
            json!(
                r.executed_bash_commands
                    .iter()
                    .map(crate::kernel::shared::KernelExecutedBashCommand::to_json)
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !r.written_paths.is_empty() {
        facts.insert("fileWrites".to_string(), json!(r.written_paths));
    }
    // The files the cell's `bash()` commands changed (absolute), apart from
    // `fileWrites`: a formatter's or generator's output is not the model's
    // writing, so only the observers that ask for it read it.
    let mut bash_writes: Vec<String> = Vec::new();
    for diff in &r.bash_edit_diffs {
        for path in &diff.changed_files {
            let path = path.display().to_string();
            if !bash_writes.contains(&path) {
                bash_writes.push(path);
            }
        }
    }
    if !bash_writes.is_empty() {
        facts.insert("bashFileWrites".to_string(), json!(bash_writes));
    }
    if facts.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::Object(facts)
    }
}

/// The tool result for a cell whose kernel died: the exit (code/signal,
/// request, stderr tail) as an error the model reads, plus the structured
/// `kernelCrashed` details (TS `kernelCrashDetails`).
fn kernel_crash_result(
    error: &crate::kernel::shared::KernelExitedError,
    started: std::time::Instant,
    kernel_restarted: bool,
) -> ToolExecutionResult {
    let exit = &error.exit;
    ToolExecutionResult {
        content: vec![ToolContentBlock::text(error.to_string())],
        details: Some(json!({
            "durationMs": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "status": "error",
            "errorEname": "KernelExitedError",
            "kernelRestarted": kernel_restarted,
            "kernelCrashed": {
                "exitCode": exit.exit_code,
                "signal": exit.signal,
                "requestId": exit.request_id,
                "stderrTail": exit.stderr_tail,
            },
        })),
        is_error: true,
        host_facts: serde_json::Value::Null,
        terminate: None,
    }
}

/// The `python_repl` tool definition: exact name, schema, and description.
#[must_use]
pub fn create_ipython_tool_definition(cwd: &str, options: IpythonToolOptions) -> ToolDefinition {
    let options = Arc::new(options);
    // The kernel reports resolved paths: compare against the resolved
    // working directory too.
    let roots: Arc<Vec<std::path::PathBuf>> = Arc::new({
        let cwd = std::path::PathBuf::from(cwd);
        let resolved = std::fs::canonicalize(&cwd)
            .ok()
            .filter(|resolved| *resolved != cwd);
        std::iter::once(cwd).chain(resolved).collect()
    });
    let execute: crate::tools::tool_definition::ExecuteFn = {
        let options = options;
        Arc::new(move |tool_call_id, params, signal, on_update| {
            let options = options.clone();
            let roots = Arc::clone(&roots);
            let on_late_sent_agent_message =
                options.on_late_sent_agent_message.as_ref().map(|handler| {
                    let handler = std::sync::Arc::clone(handler);
                    let tool_call_id = tool_call_id.to_string();
                    std::sync::Arc::new(move |message| handler(&tool_call_id, message))
                        as crate::kernel::shared::LateSentAgentMessageCallback
                });
            Box::pin(async move {
                let code = params
                    .get("code")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("python_repl tool requires a code string"))?
                    .to_string();
                let mut result = execute_ipython(
                    &options,
                    &code,
                    timeout_arg_ms(&params),
                    signal,
                    on_update,
                    on_late_sent_agent_message,
                )
                .await?;
                if let Some(details) = result.details.as_mut() {
                    keep_project_accessed_paths(details, &roots);
                }
                Ok(result)
            })
        })
    };
    ToolDefinition {
        name: pa_types::ai::PYTHON_TOOL_NAME.to_string(),
        label: pa_types::ai::PYTHON_TOOL_NAME.to_string(),
        description: ipython_tool_description().to_string(),
        prompt_snippet:
            "python_repl - persistent Python REPL for code, state, and bash() orchestration"
                .to_string(),
        // The kernel is single-threaded; calls must not run in parallel.
        execution_mode: Some(ExecutionMode::Sequential),
        parameters: ipython_tool_schema(),
        prepare_arguments: None,
        execute,
    }
}

/// The most `accessedPaths` one result records.
pub const MAX_RECORDED_ACCESSED_PATHS: usize = 64;

/// Narrow the details' `accessedPaths` to the files under the working
/// directory (`roots`: as given and resolved; the ones
/// nested instruction discovery reads), capped; drop the field when none
/// remain, so the transcript records only project files.
fn keep_project_accessed_paths(details: &mut serde_json::Value, roots: &[std::path::PathBuf]) {
    let Some(object) = details.as_object_mut() else {
        return;
    };
    let kept: Vec<serde_json::Value> = object
        .get("accessedPaths")
        .and_then(serde_json::Value::as_array)
        .map(|paths| {
            paths
                .iter()
                .filter(|path| {
                    path.as_str().is_some_and(|path| {
                        roots
                            .iter()
                            .any(|root| std::path::Path::new(path).starts_with(root))
                    })
                })
                .take(MAX_RECORDED_ACCESSED_PATHS)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if kept.is_empty() {
        object.remove("accessedPaths");
    } else {
        object.insert("accessedPaths".to_string(), serde_json::Value::Array(kept));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accessed_paths_keep_only_project_files_capped() {
        let mut details = json!({
            "status": "ok",
            "accessedPaths": ["/repo/a.rs", "/elsewhere/b.rs", "/repo/sub/c.md", "/repository/d"],
        });
        keep_project_accessed_paths(&mut details, &[std::path::PathBuf::from("/repo")]);
        assert_eq!(
            details,
            json!({ "status": "ok", "accessedPaths": ["/repo/a.rs", "/repo/sub/c.md"] })
        );
        let mut outside = json!({ "status": "ok", "accessedPaths": ["/elsewhere/b.rs"] });
        keep_project_accessed_paths(&mut outside, &[std::path::PathBuf::from("/repo")]);
        assert_eq!(outside, json!({ "status": "ok" }));
        let many: Vec<String> = (0..100).map(|i| format!("/repo/{i}")).collect();
        let mut capped = json!({ "accessedPaths": many });
        keep_project_accessed_paths(&mut capped, &[std::path::PathBuf::from("/repo")]);
        assert_eq!(
            capped["accessedPaths"].as_array().map(Vec::len),
            Some(MAX_RECORDED_ACCESSED_PATHS)
        );
    }

    #[test]
    fn cell_host_facts_carry_the_written_files() {
        assert_eq!(
            cell_host_facts(&ExecuteResult::default()),
            serde_json::Value::Null
        );
        let written = ExecuteResult {
            accessed_paths: vec!["/repo/a.rs".to_string(), "/repo/b.rs".to_string()],
            written_paths: vec!["/repo/b.rs".to_string()],
            ..ExecuteResult::default()
        };
        assert_eq!(
            cell_host_facts(&written),
            json!({ "fileWrites": ["/repo/b.rs"] })
        );
    }

    #[test]
    fn timeout_arg_is_clamped_to_the_allowed_range() {
        assert_eq!(timeout_arg_ms(&json!({ "code": "" })), None);
        assert_eq!(timeout_arg_ms(&json!({ "timeout": 5 })), Some(5_000));
        assert_eq!(timeout_arg_ms(&json!({ "timeout": 0 })), Some(1_000));
        assert_eq!(
            timeout_arg_ms(&json!({ "timeout": 3600 })),
            Some(PYTHON_REPL_TIMEOUT_MAX_S * 1000)
        );
    }

    #[test]
    fn humanize_ms_pads_the_millisecond_remainder() {
        assert_eq!(humanize_ms(500), "500ms");
        assert_eq!(humanize_ms(2000), "2s");
        assert_eq!(humanize_ms(60_000), "60s");
        assert_eq!(humanize_ms(1500), "1.500s");
        // A sub-100ms remainder must not read as tenths: 60.005s, not 60.5s.
        assert_eq!(humanize_ms(60_005), "60.005s");
    }

    #[test]
    fn sent_agent_message_json_matches_ts_wire_shape() {
        let sent = crate::kernel::shared::KernelSentAgentMessage {
            id: "agentmsg_1".to_string(),
            message: "Ping.\nThen report back.".to_string(),
            delivery_status: crate::kernel::shared::SentDeliveryStatus::Delivered,
            receiver_role: Some(crate::kernel::shared::ReceiverRole::Parent),
            target: crate::kernel::shared::SentAgentMessageTarget {
                active_session_id: "worker-active".to_string(),
                session_id: "worker-session".to_string(),
                session_name: Some("Worker".to_string()),
            },
        };
        assert_eq!(
            sent_agent_message_json(&sent),
            json!({
                "id": "agentmsg_1",
                "message": "Ping.\nThen report back.",
                "deliveryStatus": "delivered",
                "receiverRole": "parent",
                "target": {
                    "activeSessionId": "worker-active",
                    "sessionId": "worker-session",
                    "sessionName": "Worker",
                },
            })
        );
        // The queued receipt without a role or session name omits both.
        let queued = crate::kernel::shared::KernelSentAgentMessage {
            id: "agentmsg_2".to_string(),
            message: "Ping.".to_string(),
            delivery_status: crate::kernel::shared::SentDeliveryStatus::Queued,
            receiver_role: None,
            target: crate::kernel::shared::SentAgentMessageTarget {
                active_session_id: "a1".to_string(),
                session_id: "s1".to_string(),
                session_name: None,
            },
        };
        assert_eq!(
            sent_agent_message_json(&queued),
            json!({
                "id": "agentmsg_2",
                "message": "Ping.",
                "deliveryStatus": "queued",
                "target": { "activeSessionId": "a1", "sessionId": "s1" },
            })
        );
    }

    #[test]
    fn the_cell_timeout_defaults_to_ten_minutes_and_zero_disables_it() {
        assert_eq!(
            [None, Some("90000"), Some(" 0 "), Some("soon")].map(resolve_cell_timeout_ms),
            [Some(600_000), Some(90_000), None, Some(600_000)]
        );
    }

    #[test]
    fn the_auto_background_budget_defaults_to_two_minutes_and_zero_disables_it() {
        // Claude Code's `fHe` setTimeout default is 120_000 ms; a cleared
        // env or a garbled value keeps the default, `0` opts out.
        assert_eq!(
            [None, Some("45000"), Some(" 0 "), Some("nope")].map(resolve_cell_auto_background_ms),
            [Some(120_000), Some(45_000), None, Some(120_000)]
        );
    }

    /// Serves scripted cell outcomes; a crash outcome "replaces" the
    /// kernel, leaving its exit unreported like the real provisioner.
    struct CrashingProvisioner {
        outcomes: std::sync::Mutex<
            std::collections::VecDeque<
                Result<ExecuteResult, crate::kernel::shared::KernelExitedError>,
            >,
        >,
        unreported: Arc<std::sync::Mutex<Option<crate::kernel::shared::KernelUnexpectedExit>>>,
    }

    struct ScriptedExecutor(Result<ExecuteResult, crate::kernel::shared::KernelExitedError>);

    impl KernelExecutor for ScriptedExecutor {
        fn execute(&self, _code: &str, _options: KernelExecuteOptions<'_>) -> ExecuteCellFuture {
            Box::pin(std::future::ready(
                self.0.clone().map_err(KernelExecError::KernelExited),
            ))
        }
    }

    impl IpythonKernelProvisioner for CrashingProvisioner {
        fn ensure(
            &self,
            _on_progress: Option<BootstrapProgressHandler>,
            _signal: Option<AbortSignal>,
        ) -> EnsureFuture {
            let outcome = self
                .outcomes
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted outcome");
            if let Err(crashed) = &outcome {
                *self.unreported.lock().unwrap() = Some(crashed.exit.clone());
            }
            let executor: Box<dyn KernelExecutor> = Box::new(ScriptedExecutor(outcome));
            Box::pin(std::future::ready(Ok(executor)))
        }

        fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(std::future::ready(()))
        }

        fn take_unreported_exit(&self) -> Option<crate::kernel::shared::KernelUnexpectedExit> {
            self.unreported.lock().unwrap().take()
        }
    }

    fn printed(stdout: &str) -> ExecuteResult {
        ExecuteResult {
            stdout: stdout.to_string(),
            ..ExecuteResult::default()
        }
    }

    #[tokio::test]
    async fn a_kernel_crash_reports_the_exit_and_the_next_cell_carries_a_one_time_notice() {
        let exit = crate::kernel::shared::KernelUnexpectedExit {
            exit_code: Some(7),
            signal: None,
            request_id: Some("req-1".to_string()),
            request_type: Some("execute"),
            stderr_tail: "boom\n".to_string(),
            // 2026-01-02T03:04:05.006Z
            at_ms: 1_767_323_045_006,
        };
        let options = IpythonToolOptions {
            provisioner: Arc::new(CrashingProvisioner {
                outcomes: std::sync::Mutex::new(
                    [
                        Err(crate::kernel::shared::KernelExitedError { exit: exit.clone() }),
                        Ok(printed("after\n")),
                        Ok(printed("again\n")),
                    ]
                    .into(),
                ),
                unreported: Arc::default(),
            }),
            on_late_sent_agent_message: None,
            cell_timeout_ms: None,
            auto_background_ms: None,
        };

        let crashed = execute_ipython(&options, "import os; os._exit(7)", None, None, None, None)
            .await
            .unwrap();
        let mut details = crashed.details.clone().unwrap();
        details.as_object_mut().unwrap().remove("durationMs");
        assert_eq!(
            (crashed.content, details, crashed.is_error),
            (
                vec![ToolContentBlock::text(
                    "Kernel process exited unexpectedly (exit code 7) while serving execute request req-1. A fresh kernel starts on the next call: variables come back from the last snapshot, imports and live handles (bash, rlm, skills) are re-bootstrapped; background tasks and open resources are lost.\nKernel stderr tail:\nboom"
                        .to_string()
                )],
                json!({
                    "status": "error",
                    "errorEname": "KernelExitedError",
                    "kernelRestarted": false,
                    "kernelCrashed": {
                        "exitCode": 7,
                        "signal": null,
                        "requestId": "req-1",
                        "stderrTail": "boom\n",
                    },
                }),
                true,
            )
        );

        let after = execute_ipython(&options, "print('after')", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(
            after.content,
            vec![ToolContentBlock::text(
                "<ipython_kernel_reset>\nThe Python kernel was restarted after it exited unexpectedly (exit code 7) at 2026-01-02T03:04:05.006Z; variables were revived from the last snapshot, but imports, live handles, open resources, and background tasks from before are gone.\n</ipython_kernel_reset>\n\nafter\n"
                    .to_string()
            )]
        );

        // One time only.
        let again = execute_ipython(&options, "print('again')", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(
            again.content,
            vec![ToolContentBlock::text("again\n".to_string())]
        );
    }

    /// First cell reports the kernel busy; the replacement kernel runs it. A kill
    /// stashes the revive outcome the way the real provisioner does.
    struct RestartingProvisioner {
        busy_first: std::sync::atomic::AtomicBool,
        stash: std::sync::Mutex<Option<crate::kernel::state_snapshot::RestoreResult>>,
        revive: Option<crate::kernel::state_snapshot::RestoreResult>,
        released: std::sync::atomic::AtomicBool,
    }

    struct BusyThenOk(bool);

    impl KernelExecutor for BusyThenOk {
        fn execute(&self, _code: &str, _options: KernelExecuteOptions<'_>) -> ExecuteCellFuture {
            let busy = self.0;
            Box::pin(std::future::ready(if busy {
                Err(KernelExecError::BusyAfterInterrupt(
                    KernelBusyAfterInterruptError::default(),
                ))
            } else {
                Ok(printed("ran\n"))
            }))
        }
    }

    impl IpythonKernelProvisioner for RestartingProvisioner {
        fn ensure(
            &self,
            _on_progress: Option<BootstrapProgressHandler>,
            _signal: Option<AbortSignal>,
        ) -> EnsureFuture {
            let busy = self
                .busy_first
                .swap(false, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(
                Box::new(BusyThenOk(busy)) as Box<dyn KernelExecutor>
            )))
        }

        fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            *self.stash.lock().unwrap() = self.revive.clone();
            Box::pin(std::future::ready(()))
        }

        fn take_restart_restore(&self) -> Option<crate::kernel::state_snapshot::RestoreResult> {
            self.stash.lock().unwrap().take()
        }

        fn release_restart_restore(&self) {
            self.released
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn restarting(
        revive: Option<crate::kernel::state_snapshot::RestoreResult>,
    ) -> Arc<RestartingProvisioner> {
        Arc::new(RestartingProvisioner {
            busy_first: true.into(),
            stash: std::sync::Mutex::new(None),
            revive,
            released: false.into(),
        })
    }

    fn text_of(result: &ToolExecutionResult) -> String {
        match &result.content[0] {
            ToolContentBlock::Text { text, .. } => text.clone(),
            other @ ToolContentBlock::Image { .. } => panic!("text block, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_busy_restart_names_the_variables_the_revive_brought_back() {
        let provisioner = restarting(Some(crate::kernel::state_snapshot::RestoreResult {
            restored: vec!["data".to_string(), "helper".to_string()],
            ..Default::default()
        }));
        let options = IpythonToolOptions {
            provisioner: provisioner.clone(),
            on_late_sent_agent_message: None,
            cell_timeout_ms: None,
            auto_background_ms: None,
        };
        let result = execute_ipython(&options, "print(1)", None, None, None, None)
            .await
            .unwrap();
        let text = text_of(&result);
        assert!(text.contains("kept running"), "{text}");
        assert!(
            text.contains("These names are available again: data, helper."),
            "{text}"
        );
        assert!(!text.contains("no longer available"), "{text}");
        assert!(text.ends_with("ran\n"), "{text}");
        // Claimed by the result: nothing is left to park for a later turn.
        assert!(provisioner.stash.lock().unwrap().is_none());
        assert!(
            !provisioner
                .released
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn a_busy_restart_without_a_snapshot_says_nothing_came_back() {
        let options = IpythonToolOptions {
            provisioner: restarting(None),
            on_late_sent_agent_message: None,
            cell_timeout_ms: None,
            auto_background_ms: None,
        };
        let result = execute_ipython(&options, "print(1)", None, None, None, None)
            .await
            .unwrap();
        let text = text_of(&result);
        assert!(text.contains("No state snapshot was revived"), "{text}");
    }

    #[tokio::test]
    async fn a_later_result_reports_a_revive_whose_boot_it_ran() {
        let provisioner = restarting(None);
        *provisioner.stash.lock().unwrap() = Some(crate::kernel::state_snapshot::RestoreResult {
            restored: vec!["x".to_string()],
            ..Default::default()
        });
        provisioner
            .busy_first
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let options = IpythonToolOptions {
            provisioner,
            on_late_sent_agent_message: None,
            cell_timeout_ms: None,
            auto_background_ms: None,
        };
        let result = execute_ipython(&options, "print(1)", None, None, None, None)
            .await
            .unwrap();
        let text = text_of(&result);
        assert!(
            text.contains("These names are available again: x."),
            "{text}"
        );
        assert!(!text.contains("<ipython_kernel_reset>"), "{text}");
    }
}
