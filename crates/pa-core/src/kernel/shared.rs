//! Shared constants, result shapes, and host-bridge types for the kernel layer.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;

use crate::kernel::bootstrap::KernelPythonSkill;

/// Per-cell stdout/stderr cap. `HeadTailBuffer` splits it between head and
/// tail, so a long failing run keeps its printed verdict.
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 65_536;
pub const HOST_REQUEST_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;
pub const KERNEL_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_SNAPSHOT_DEBOUNCE_MS: u64 = 1_500;
pub const SNAPSHOT_EXECUTION_TIMEOUT_MS: u64 = 5_000;
/// Restore deserializes everything a snapshot serializes: bounded like the repair step.
pub const RESTORE_EXECUTION_TIMEOUT_MS: u64 = 30_000;
/// The provisioner's runtime bootstrap imports the runtime and skills in one
/// cell: bounded like the restore step, so a lost bootstrap frame fails the
/// boot loudly instead of parking it forever. Shrunk in test builds so the
/// regression test does not wait out the production bound.
#[cfg(not(test))]
pub const BOOTSTRAP_EXECUTION_TIMEOUT_MS: u64 = 30_000;
#[cfg(test)]
pub const BOOTSTRAP_EXECUTION_TIMEOUT_MS: u64 = 500;
pub const KERNEL_ABORT_GRACE_MS: u64 = 1_000;
pub const KERNEL_BUSY_REUSE_WAIT_MS: u64 = 5_000;
pub const KERNEL_BUSY_INTERRUPT_INTERVAL_MS: u64 = 500;
pub const MAX_LATE_SENT_AGENT_MESSAGE_HANDLERS: usize = 256;
pub const KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE: &str = "The Python kernel is still running the previously interrupted cell. Wait and try again, or kill the kernel to start fresh.";

/// Cap for unattributed background output buffered between and during cells.
pub const MAX_BACKGROUND_OUTPUT_CHARS: usize = 64 * 1024;

pub const MAX_KERNEL_STDERR_CHARS: usize = 8 * 1024;

pub const MAX_KERNEL_STDERR_LOG_BYTES: u64 = 5 * 1024 * 1024;
pub const KERNEL_STDERR_LOG_BUDGET_MARKER: &str = "[stderr log budget exhausted]\n";

/// Hard ceiling on a single attachment's base64 payload, a defensive guard against a runaway direct
/// display emit. The `attach-image` skill caps its own images well under this.
pub const MAX_ATTACHMENT_DATA_CHARS: usize = 10_000_000;

/// MIME tag the `edit` skill emits diff payloads under.
pub const DIFF_DISPLAY_MIME: &str = "application/vnd.prime-agent.diff+json";
/// MIME tag the `attach-image` skill emits media payloads under.
pub const ATTACHMENT_DISPLAY_MIME: &str = "application/vnd.prime-agent.attachment+json";
/// MIME tag the `agent-message` skill emits after sending a message.
pub const AGENT_MESSAGE_DISPLAY_MIME: &str = "application/vnd.prime-agent.agent-message+json";
/// Internal lifetime notices of background work (a background `bash()`
/// command, a cell moved to the background), consumed before user display
/// rendering.
pub const BASH_ACTIVITY_DISPLAY_MIME: &str = "application/vnd.prime-agent.bash-activity+json";
/// One `bash()` call's command text (capped) and non-blank line count.
pub const BASH_COMMAND_DISPLAY_MIME: &str = "application/vnd.prime-agent.bash-command+json";
/// One `rlm.session.messages` read: `{returned, first, total, roles}`.
pub const TRANSCRIPT_READ_DISPLAY_MIME: &str = "application/vnd.prime-agent.transcript-read+json";
/// The kernel host request that reports a background bash completion
/// (the `[bash-done]` lane). The daemon registers the handler
/// (`bash_notices`), and the provisioner keys the bounded-await bootstrap
/// default on its presence.
pub const BASH_COMPLETED_REQUEST_TYPE: &str = "bash.completed";
/// The kernel's question before a command that may run git goes on in the
/// background (`{id, pid, command, reason: timeout|unawaited}`); a refusal
/// (`bash.background refused: ...`) makes it kill the command instead.
pub const BASH_BACKGROUND_REQUEST_TYPE: &str = "bash.background";

/// The kernel host request that ends the turn from inside a cell
/// (`rlm.end_turn()`). The host-request dispatch answers it by marking
/// the executing cell's result, so the turn ends once the batch settles.
pub const END_TURN_REQUEST_TYPE: &str = "rlm.end_turn";

pub const EXECUTE_STATUS_OK: &str = "ok";
pub const EXECUTE_STATUS_ERROR: &str = "error";
pub const EXECUTE_STATUS_ABORTED: &str = "aborted";

/// Execution status of one cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecuteStatus {
    #[default]
    Ok,
    Error,
    Aborted,
}

impl ExecuteStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ExecuteStatus::Ok => EXECUTE_STATUS_OK,
            ExecuteStatus::Error => EXECUTE_STATUS_ERROR,
            ExecuteStatus::Aborted => EXECUTE_STATUS_ABORTED,
        }
    }
}

/// Stream a streamed chunk belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamName {
    Stdout,
    Stderr,
}

/// Callback receiving streamed output chunks as they arrive.
pub type StreamCallback = Arc<dyn Fn(&str, StreamName) + Send + Sync>;

/// Fires when the kernel's last live background `bash()` handle settles, so owed continuations can
/// resume.
pub type BackgroundWorkSettledCallback = Arc<dyn Fn() + Send + Sync>;

/// Callback receiving an agent message sent late by the kernel.
pub type LateSentAgentMessageCallback = Arc<dyn Fn(KernelSentAgentMessage) + Send + Sync>;

/// One file edit, captured from a [`DIFF_DISPLAY_MIME`] display payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelDiffDisplay {
    pub path: String,
    pub old_str: String,
    pub new_str: String,
    /// 1-based line where `old_str` begins in the file, for absolute line numbers.
    pub start_line: Option<u64>,
}

/// One media attachment, captured from an [`ATTACHMENT_DISPLAY_MIME`] display payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelAttachment {
    pub mime_type: String,
    /// base64-encoded bytes.
    pub data: String,
    /// Source path, surfaced to the TUI renderer.
    pub path: Option<String>,
}

/// A delivery receipt for one agent message sent from the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelSentAgentMessage {
    pub id: String,
    pub message: String,
    pub delivery_status: SentDeliveryStatus,
    pub receiver_role: Option<ReceiverRole>,
    pub target: SentAgentMessageTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentDeliveryStatus {
    Delivered,
    Queued,
    /// The digest-lane receipt (swarm PR C): the message waits in the target
    /// session's inbox instead of prompting.
    Digest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiverRole {
    Parent,
    Sibling,
    Child,
}

impl ReceiverRole {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ReceiverRole::Parent => "parent",
            ReceiverRole::Sibling => "sibling",
            ReceiverRole::Child => "child",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentAgentMessageTarget {
    pub active_session_id: String,
    pub session_id: String,
    pub session_name: Option<String>,
}

/// The `bash()` commands one cell started, summarized for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelBashCommands {
    pub first: String,
    pub count: usize,
    pub lines: usize,
}

/// One `bash()` command that finished while a cell's body ran, as the
/// runtime reports it in the `bashCommands` field of the cell's `done`
/// frame (secret-redacted, capped text; absent from older runtimes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelExecutedBashCommand {
    pub command: String,
    pub exit_code: i64,
    /// The runtime cut the command text, so it only names the command.
    pub command_truncated: bool,
}

impl KernelExecutedBashCommand {
    /// The `done` frame's `bashCommands` records; malformed records are
    /// skipped, and a frame without the field yields none.
    #[must_use]
    pub fn parse_done_frame(done: &Value) -> Vec<Self> {
        let Some(records) = done.get("bashCommands").and_then(Value::as_array) else {
            return Vec::new();
        };
        records
            .iter()
            .filter_map(|record| {
                Some(Self {
                    command: record.get("command")?.as_str()?.to_string(),
                    exit_code: record.get("exitCode")?.as_i64()?,
                    command_truncated: record
                        .get("commandTruncated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                })
            })
            .collect()
    }

    /// The host-facts form (TS `IpythonBashCommand`): `command`, `exitCode`,
    /// and `commandTruncated` only when set.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut value = serde_json::json!({
            "command": self.command,
            "exitCode": self.exit_code,
        });
        if self.command_truncated {
            value["commandTruncated"] = Value::Bool(true);
        }
        value
    }
}

/// The files one cell opened through Python, as the runtime reports them in
/// the `fileAccess` field of the cell's `done` frame (absolute paths; absent
/// from older runtimes). The host's changed-file reminders track them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KernelFileAccess {
    pub reads: Vec<std::path::PathBuf>,
    pub writes: Vec<std::path::PathBuf>,
}

impl KernelFileAccess {
    /// The `done` frame's `fileAccess`; non-string entries are skipped, and a
    /// frame without the field yields an empty record.
    #[must_use]
    pub fn parse_done_frame(done: &Value) -> Self {
        let Some(field) = done.get("fileAccess") else {
            return Self::default();
        };
        let paths = |key: &str| -> Vec<std::path::PathBuf> {
            field
                .get(key)
                .and_then(Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(Value::as_str)
                        .map(std::path::PathBuf::from)
                        .collect()
                })
                .unwrap_or_default()
        };
        Self {
            reads: paths("reads"),
            writes: paths("writes"),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reads.is_empty() && self.writes.is_empty()
    }

    /// Every path the cell opened, reads then writes, once each (nested
    /// instruction discovery reads them as `accessedPaths`).
    #[must_use]
    pub fn paths(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        self.reads
            .iter()
            .chain(&self.writes)
            .map(|path| path.display().to_string())
            .filter(|path| seen.insert(path.clone()))
            .collect()
    }
}

/// Told about the files each finished cell opened (the session's
/// changed-file tracker).
pub type FileAccessSink = std::sync::Arc<dyn Fn(&KernelFileAccess) + Send + Sync>;

/// A kernel error reported by a failed cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelError {
    pub ename: String,
    pub evalue: String,
    pub traceback: Vec<String>,
}

/// Facts about a kernel process that died outside any host-owned teardown
/// (a native `exit()` in a cell, an abort, an OOM kill).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelUnexpectedExit {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// The request the kernel was serving when it died, if any.
    pub request_id: Option<String>,
    /// That request's protocol type (`execute`, `snapshot`, ...).
    pub request_type: Option<&'static str>,
    /// Bounded tail of the kernel's stderr and host diagnostics.
    pub stderr_tail: String,
    /// Epoch milliseconds of the exit.
    pub at_ms: u64,
}

impl KernelUnexpectedExit {
    /// `exit code N` / `signal N` (`exit code unknown` when neither is known).
    #[must_use]
    pub fn cause(&self) -> String {
        match (self.signal, self.exit_code) {
            (Some(signal), _) => format!("signal {signal}"),
            (None, Some(code)) => format!("exit code {code}"),
            (None, None) => "exit code unknown".to_string(),
        }
    }
}

/// The kernel process died while serving a request. The provisioner serves
/// a fresh kernel on the next call (namespace revived from the last
/// snapshot, runtime re-bootstrapped); the dead kernel's live state is gone.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", kernel_exited_message(.exit))]
pub struct KernelExitedError {
    pub exit: KernelUnexpectedExit,
}

fn kernel_exited_message(exit: &KernelUnexpectedExit) -> String {
    let cause = match exit.signal {
        Some(signal) => format!("killed by signal {signal}"),
        None => exit.cause(),
    };
    let during = match (exit.request_type, exit.request_id.as_deref()) {
        (Some(kind), Some(id)) => format!(" while serving {kind} request {id}"),
        (Some(kind), None) => format!(" while serving {kind} request"),
        (None, _) => String::new(),
    };
    let tail = exit.stderr_tail.trim();
    let tail = if tail.is_empty() {
        String::new()
    } else {
        format!("\nKernel stderr tail:\n{tail}")
    };
    format!(
        "Kernel process exited unexpectedly ({cause}){during}. A fresh kernel starts on the next call: variables come back from the last snapshot, imports and live handles (bash, rlm, skills) are re-bootstrapped; background tasks and open resources are lost.{tail}"
    )
}

/// Result of executing one cell.
#[expect(
    clippy::struct_excessive_bools,
    reason = "the four flags are independent facts about one cell (it ended the turn, timed out, outlived the interrupt, was auto-backgrounded) and can hold together, so no state enum replaces them"
)]
#[derive(Debug, Clone)]
pub struct ExecuteResult {
    pub stdout: String,
    pub stderr: String,
    /// Text of the cell's trailing expression value, if the cell produced one.
    pub result: Option<String>,
    /// Diffs emitted via display events, in order.
    pub diffs: Option<Vec<KernelDiffDisplay>>,
    /// The working-tree changes of the `bash()` commands reaped while the
    /// cell ran, in order (display only, never the model's).
    pub bash_edit_diffs: Vec<pa_bash::EditDiff>,
    /// Media attachments emitted via display events, in order.
    pub attachments: Option<Vec<KernelAttachment>>,
    /// Agent messages sent from this cell, in order.
    pub sent_agent_messages: Option<Vec<KernelSentAgentMessage>>,
    /// The `bash()` commands this cell started, summarized for display.
    pub bash_commands: Option<KernelBashCommands>,
    /// The `bash()` commands that finished while the cell body ran, with
    /// their exit codes (the `done` frame's `bashCommands`).
    pub executed_bash_commands: Vec<KernelExecutedBashCommand>,
    /// The files the cell opened through Python (the `done` frame's
    /// `fileAccess`).
    pub file_access: KernelFileAccess,
    /// The cell's `rlm.session.messages` reads, one display record each.
    pub transcript_reads: Option<Vec<Value>>,
    /// Output that arrived without this cell's id (user threads, other cells' leftovers, raw fd writes).
    pub background_output: Option<String>,
    /// The cell called the sanctioned `rlm.end_turn()`: the host marked
    /// this execution, and the turn ends once the batch settles.
    pub ended_turn: bool,
    pub status: ExecuteStatus,
    pub error: Option<KernelError>,
    pub duration_ms: u64,
    /// The execution timeout fired: the cell was interrupted by the host,
    /// not by the caller's own signal.
    pub timed_out: bool,
    /// The cell ignored the interrupt and was force-aborted after the grace
    /// window: the kernel is still busy running it, so the next cell would
    /// find it busy until the process is killed.
    pub kernel_unresponsive: bool,
    /// The host wrote a `detach` frame for this request: the auto-background
    /// timer fired (Claude Code's `fHe` timer shape), or the cell reached its
    /// `cell_timeout_ms` limit, which tries the move first. Whether the
    /// cell *moved* is distinct: an async cell that yields to the loop
    /// settles `ok` with the `[Still running...]` result text and keeps
    /// running in `_detached_bodies`; a synchronous cell cannot yield and
    /// runs to completion with its own result, so the flag is `true` but
    /// `result` is normal. Callers who need "cell actually detached"
    /// check the result text for the `[Still running.` prefix.
    pub auto_backgrounded: bool,
    /// The [`ExecuteOptions::cell_timeout_ms`] limit that interrupted this
    /// cell; `None` when the cell settled on its own or was aborted.
    pub timed_out_after_ms: Option<u64>,
}

/// Options for one `execute` call.
#[derive(Default)]
pub struct ExecuteOptions {
    /// Aborting interrupts the kernel out-of-band.
    pub signal: Option<crate::kernel::cancellation::AbortSignal>,
    /// Streaming callback for stdout/stderr chunks.
    pub on_stream: Option<StreamCallback>,
    /// Receives agent messages the kernel reports after the cell settled.
    pub on_late_sent_agent_message: Option<LateSentAgentMessageCallback>,
    /// Cap stdout / stderr / result at this many characters. Default 65536.
    pub max_output_chars: Option<usize>,
    /// Synthetic host cell (snapshot/restore/list); excluded from lastCellCode attribution.
    pub internal: bool,
    /// The protocol repair's own request; exempt from waiting on the repair it belongs to.
    pub protocol_repair: bool,
    /// The execution timeout counts only time the kernel spends on its own:
    /// it pauses while a host request (a sub-agent run, a collect) is in
    /// flight, so a cell awaiting delegated work is never timed out for it.
    pub timeout_excludes_host_requests: bool,
    /// Per-cell time limit in milliseconds, measured from the request going on
    /// the wire (queue wait and kernel boot excluded). At the limit an execute
    /// cell is first asked to move to the background (one `detach` frame, the
    /// auto-background path): a cell that moves within the grace window
    /// settles `ok` and keeps running. A cell that cannot move, or a state op,
    /// is interrupted exactly like an aborted one (interrupt, then force-abort
    /// after the grace window), and its result carries
    /// [`ExecuteResult::timed_out_after_ms`]. A cell moved to the background
    /// earlier (auto-background or send-now `detach`) has already settled, so
    /// the limit does not reach it. `None` and zero disable it; the runtime
    /// bootstrap and state ops never arm it.
    pub cell_timeout_ms: Option<u64>,
    /// Wall-clock budget after which an async execute cell is moved to the
    /// background by writing a `detach` frame (Claude Code's `fHe` setTimeout
    /// shape: default 120s, env `PRIME_AGENT_CELL_AUTO_BACKGROUND_MS`). The
    /// cell keeps running on the kernel's event loop in `_detached_bodies`
    /// and settles the request `ok` with a `[detached]` result text; a
    /// `[cell-done]` notice lands later via `_finish_detached`. A cell that
    /// cannot yield to the loop (synchronous blocking work) stays on the
    /// active slot and keeps burning the hard `cell_timeout_ms` instead.
    /// A `cell_timeout_ms` shorter than this budget makes the same move at
    /// the limit. Only `Request::Execute` is eligible; state ops and
    /// `internal` executions are never auto-detached. `None` and zero disable
    /// the timer.
    pub auto_background_ms: Option<u64>,
}

/// The error raised when a new cell cannot start because the previously
/// interrupted cell is still running.
#[derive(Debug, thiserror::Error)]
#[error("{KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE}")]
pub struct KernelBusyAfterInterruptError;

/// A typed request from Python code running in the kernel to the host.
#[derive(Debug, Clone)]
pub struct HostRequestPayload {
    /// The request payload.
    pub data: Value,
}

pub type HostHandlerFuture = Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send>>;
pub type HostHandlerFn = Arc<dyn Fn(HostRequestPayload) -> HostHandlerFuture + Send + Sync>;

/// A session's policy over its kernel host requests: every request passes
/// [`Self::review`] before it is dispatched, and its outcome passes
/// [`Self::after`] before the reply leaves for the kernel. A policy keeps
/// both futures ready when it has nothing to do, so a request's synchronous
/// prefix still runs in line (see `kernel::manager::host_requests`).
pub trait HostRequestPolicy: Send + Sync {
    /// Review a request: `Some(reason)` refuses it (the kernel raises with
    /// the reason), `None` lets it run.
    fn review(
        &self,
        request_type: &str,
        data: &Value,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send>>;

    /// [`Self::review`], optionally rewriting the request: `Err(reason)`
    /// refuses it, `Ok(Some(data))` dispatches `data` instead (its `type`
    /// is kept), `Ok(None)` dispatches it as sent. The default rewrites
    /// nothing.
    fn review_updating(
        &self,
        request_type: &str,
        data: &Value,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Value>, String>> + Send>> {
        let review = self.review(request_type, data);
        Box::pin(async move {
            match review.await {
                Some(reason) => Err(reason),
                None => Ok(None),
            }
        })
    }

    /// Observe a dispatched request's outcome: its handler's answer, or the
    /// error the kernel will raise.
    fn after(
        &self,
        request_type: &str,
        data: &Value,
        outcome: Result<&Value, &str>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// The policy a session's host requests pass (see [`HostRequestPolicy`]).
pub type HostRequestGate = Arc<dyn HostRequestPolicy>;

/// Handles one typed request from Python code running in the kernel.
/// The returned value is delivered verbatim to the Python caller.
pub trait HostRequestHandler: Send + Sync {
    fn handle(&self, payload: HostRequestPayload) -> HostHandlerFuture;
}

impl<F> HostRequestHandler for F
where
    F: Fn(HostRequestPayload) -> HostHandlerFuture + Send + Sync,
{
    fn handle(&self, payload: HostRequestPayload) -> HostHandlerFuture {
        self(payload)
    }
}

tokio::task_local! {
    static HOST_REQUEST_CANCELLATION: tokio_util::sync::CancellationToken;
}

/// The cancellation token of the kernel host request whose handler is being
/// polled, or `None` outside a handler.
///
/// The kernel fires it when the runtime sends `host_cancel` for the request
/// (its Python caller was cancelled while awaiting the reply). The runtime
/// keeps awaiting the same id, so a handler that observes the token must
/// still settle with a terminal reply, promptly; handlers that ignore it
/// keep the advisory behaviour. The token is task-local: read it in the
/// handler's own future, before handing work to a spawned task.
#[must_use]
pub fn host_request_cancellation() -> Option<tokio_util::sync::CancellationToken> {
    HOST_REQUEST_CANCELLATION
        .try_with(tokio_util::sync::CancellationToken::clone)
        .ok()
}

/// Poll `future` with `token` as its [`host_request_cancellation`]. The
/// kernel manager wraps every host-request handler in it; embeddings that
/// dispatch handlers themselves (and tests) use it the same way.
pub fn with_host_request_cancellation<F: Future>(
    token: tokio_util::sync::CancellationToken,
    future: F,
) -> impl Future<Output = F::Output> {
    HOST_REQUEST_CANCELLATION.scope(token, future)
}

/// Build a [`HostRequestHandler`] from a closure returning a future.
pub fn host_handler<F, Fut>(f: F) -> HostHandlerFn
where
    F: Fn(HostRequestPayload) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<Value>> + Send + 'static,
{
    Arc::new(move |payload| Box::pin(f(payload)) as HostHandlerFuture)
}

/// Host request handlers keyed by request type (e.g. `rlm.run`, `goal.complete`),
/// and the session's [`HostRequestGate`] every request passes first.
#[derive(Clone, Default)]
pub struct HostRequestHandlers {
    handlers: Arc<HashMap<String, HostHandlerFn>>,
    gate: Option<HostRequestGate>,
}

impl HostRequestHandlers {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, request_type: impl Into<String>, handler: HostHandlerFn) {
        let mut map = Arc::try_unwrap(std::mem::take(&mut self.handlers))
            .unwrap_or_else(|shared| (*shared).clone());
        map.insert(request_type.into(), handler);
        self.handlers = Arc::new(map);
    }

    /// Review every request with `gate` before it is dispatched, the
    /// natively served ones (the kernel's `bash.*`) included. Replaces an
    /// earlier gate; later registrations keep it.
    pub fn set_gate(&mut self, gate: HostRequestGate) {
        self.gate = Some(gate);
    }

    /// The gate requests pass before dispatch, when one is set.
    #[must_use]
    pub fn gate(&self) -> Option<&HostRequestGate> {
        self.gate.as_ref()
    }

    /// Merge another registry into this one; the other registry's entries
    /// win on key collisions (later registrations override), and its gate,
    /// when it has one, replaces this one's.
    pub fn merge(&mut self, other: Self) {
        if other.gate.is_some() {
            self.gate.clone_from(&other.gate);
        }
        let other_map = Arc::try_unwrap(other.handlers).unwrap_or_else(|shared| (*shared).clone());
        let mut map = Arc::try_unwrap(std::mem::take(&mut self.handlers))
            .unwrap_or_else(|shared| (*shared).clone());
        for (key, handler) in other_map {
            map.insert(key, handler);
        }
        self.handlers = Arc::new(map);
    }

    #[must_use]
    pub fn get(&self, request_type: &str) -> Option<&HostHandlerFn> {
        self.handlers.get(request_type)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.handlers.len()
    }
}

/// Where and how to persist the kernel's user namespace so it survives resume.
#[derive(Debug, Clone)]
pub struct KernelSnapshotConfig {
    /// Absolute path for the dill payload.
    pub path: std::path::PathBuf,
    /// Absolute path for the JSON manifest written alongside the payload.
    pub manifest_path: std::path::PathBuf,
    /// Maximum aggregate snapshot size. Default 256 MiB.
    pub max_bytes: Option<u64>,
    /// Maximum serialized size of one variable. Default 16 MiB.
    pub max_variable_bytes: Option<u64>,
    /// Debounce window for the auto-snapshot after a successful execution. Default 1500 ms.
    pub debounce_ms: Option<u64>,
}

/// Env prefixes of the daemon worker identity (`PRIME_AGENT_INTERNAL_DAEMON_*`:
/// role, token, supervisor socket, recovery journal, ...) and of the session
/// lease only the worker process owns. The kernel and everything it spawns
/// through `bash()` must not inherit them: a `prime-agent` run started from a
/// cell would otherwise present the live worker's token to the supervisor
/// and believe it is a worker. The orphan-process journal
/// (`PRIME_AGENT_INTERNAL_ORPHAN_PROCESS_JOURNAL`) is kept: `bash()` enrolls
/// its process groups there.
const DAEMON_WORKER_IDENTITY_ENV_PREFIXES: [&str; 2] = [
    "PRIME_AGENT_INTERNAL_DAEMON_",
    "PRIME_AGENT_INTERNAL_SESSION_LEASE",
];

/// What the kernel (and every `bash()` it spawns) inherits from the host environment: the
/// `kernel.environment` setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KernelEnvironment {
    /// The full host environment (minus the daemon worker identity). The default.
    #[default]
    Inherit,
    /// The host environment without the model-provider API keys Prime Agent itself manages
    /// ([`pa_ai::env_api_keys::provider_api_key_env_vars`]); the kernel reaches models through
    /// the host, never through those keys.
    ScrubCredentials,
}

impl KernelEnvironment {
    /// The setting value (`"inherit"` | `"scrub-credentials"`); anything else is the default.
    #[must_use]
    pub fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some("scrub-credentials") => KernelEnvironment::ScrubCredentials,
            Some(_) | None => KernelEnvironment::Inherit,
        }
    }

    /// Whether host variable `key` reaches the kernel process (and what it
    /// spawns, MCP stdio servers included): never the daemon worker identity,
    /// otherwise per [`Self::inherits`].
    #[must_use]
    pub fn passes_to_kernel(self, key: &str) -> bool {
        !DAEMON_WORKER_IDENTITY_ENV_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
            // The command line's launch layer is the CLI's: a `prime-agent`
            // a cell starts must not inherit its permission flags.
            && key != crate::settings::launch::LAUNCH_SETTINGS_ENV
            && self.inherits(key)
    }

    /// Whether the kernel inherits host variable `key`.
    #[must_use]
    pub fn inherits(self, key: &str) -> bool {
        match self {
            KernelEnvironment::Inherit => true,
            KernelEnvironment::ScrubCredentials => {
                !pa_ai::env_api_keys::provider_api_key_env_vars().contains(&key)
            }
        }
    }
}

/// Options for constructing a [`ReplKernelManager`].
#[derive(Clone, Default)]
pub struct KernelManagerOptions {
    /// Python interpreter with the kernel runtime available. Defaults to the auto-bootstrapped kernel.
    pub python: Option<std::path::PathBuf>,
    pub cwd: Option<std::path::PathBuf>,
    pub env: HashMap<String, String>,
    pub session_id: Option<String>,
    pub host_handlers: HostRequestHandlers,
    pub python_skills: Vec<KernelPythonSkill>,
    /// Fires when the last live background `bash()` handle settles (its activity
    /// track empties or the kernel tears down), so owed continuations can resume.
    pub on_background_work_settled: Option<BackgroundWorkSettledCallback>,
    /// Persist/revive the user namespace across kernel restarts and session resume.
    pub snapshot: Option<KernelSnapshotConfig>,
    /// Runtime bootstrap re-run on a protocol-repaired kernel so live handles (rlm, bash, skills) exist again.
    pub bootstrap_code: Option<String>,
    /// File receiving the kernel process's stderr, rotated once at each spawn.
    pub stderr_log_path: Option<std::path::PathBuf>,
    /// The host-environment inheritance policy (`kernel.environment`).
    pub environment: KernelEnvironment,
    /// The session's plan mode: armed in every started kernel before it serves
    /// a request, when on. `None` sends no plan-guard frame at all.
    pub plan_guard: Option<crate::kernel::plan_guard::KernelPlanGuard>,
    /// The OS sandbox the kernel process (and so everything it spawns) runs
    /// under (`sandbox` setting). `None` spawns it unconfined, as before.
    pub sandbox: Option<KernelSandbox>,
    /// Diffs of the working-tree changes `bash()` commands make, for the
    /// cell's display (`None`: never asked for).
    pub bash_edit_diff: Option<BashEditDiffOptions>,
}

/// What one diffed (or skipped) `bash()` command reports to telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BashEditDiffOutcome {
    /// `shown`, `empty`, `unavailable`, `shared` or `skipped`.
    pub outcome: &'static str,
    /// Why a skipped command got no diff (`git_operation`, `not_a_repo`,
    /// `given_up`, `sandbox`, `background`, `interrupted`).
    pub skip_reason: Option<&'static str>,
    pub files_changed: u64,
    pub snapshot_ms: u64,
}

/// Receives each [`BashEditDiffOutcome`] (the session's telemetry).
pub type BashEditDiffOutcomeCallback = Arc<dyn Fn(BashEditDiffOutcome) + Send + Sync>;

/// The bash edit diff's switch and state directory
/// (`docs/design-bash-edit-diffs.md`).
#[derive(Clone)]
pub struct BashEditDiffOptions {
    /// Where the private snapshot directories live (the session's scratch
    /// root's `bash-edit-diff/`, never the model's scratchpad).
    pub dir: std::path::PathBuf,
    /// The setting's or the environment's explicit choice; `None` follows
    /// the session's permission mode ([`bash_edit_diff_enabled`]).
    pub explicit: Option<bool>,
    pub on_outcome: Option<BashEditDiffOutcomeCallback>,
    /// The session's file checkpoints: each diffed command's changed files
    /// are recorded there with their prior content, so `/rewind` restores
    /// them (`None`: checkpointing is off, or a child session).
    pub file_history: Option<crate::file_history::FileHistory>,
}

impl std::fmt::Debug for BashEditDiffOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BashEditDiffOptions")
            .field("dir", &self.dir)
            .field("explicit", &self.explicit)
            .field("file_history", &self.file_history)
            .finish_non_exhaustive()
    }
}

/// Whether session `session_id`'s commands get diffs: the explicit choice
/// when there is one; otherwise on, except where the permissions feature
/// asks before commands run and the mode is `default` or `acceptEdits`
/// (Claude Code limits its default to the modes where commands run
/// unasked: there the diff is the user's only view of what changed).
#[must_use]
pub fn bash_edit_diff_enabled(explicit: Option<bool>, session_id: Option<&str>) -> bool {
    if let Some(explicit) = explicit {
        return explicit;
    }
    let Some(session_id) = session_id else {
        return true;
    };
    let asks = crate::features::session_permission_prompts(session_id);
    let mode = crate::features::session_permission_mode(session_id);
    !(asks && matches!(mode.as_str(), "default" | "acceptEdits"))
}

/// A kernel's OS sandbox: the session's policy plus the kernel's own state
/// directories (the session artifacts, the harness stores), which stay
/// writable in every mode next to the temp directory.
#[derive(Debug, Clone)]
pub struct KernelSandbox {
    pub sandbox: crate::os_sandbox::SessionSandbox,
    pub state_dirs: Vec<std::path::PathBuf>,
}

/// Shutdown options: whether to flush a final namespace snapshot and drain
/// in-flight host requests before tearing the kernel down.
#[derive(Debug, Clone, Copy, Default)]
pub struct KernelShutdownOptions {
    pub snapshot: bool,
    pub drain_host_requests: bool,
}

/// Parse a [`DIFF_DISPLAY_MIME`] payload, tolerating malformed input.
#[must_use]
pub fn parse_diff_display(payload: &Value) -> Option<KernelDiffDisplay> {
    let obj = payload.as_object()?;
    let path = obj.get("path")?.as_str()?;
    let old_str = obj.get("old_str")?.as_str()?;
    let new_str = obj.get("new_str")?.as_str()?;
    let start_line = match obj.get("start_line") {
        Some(v) => v.as_u64(),
        None => None,
    };
    Some(KernelDiffDisplay {
        path: path.to_string(),
        old_str: old_str.to_string(),
        new_str: new_str.to_string(),
        start_line,
    })
}

/// Parse an [`ATTACHMENT_DISPLAY_MIME`] payload. Malformed payloads are tolerantly ignored;
/// [`MAX_ATTACHMENT_DATA_CHARS`] is reported as [`AttachmentParse::Oversized`].
pub fn parse_attachment_display(
    payload: &Value,
) -> Option<Result<KernelAttachment, AttachmentOversized>> {
    let obj = payload.as_object()?;
    let mime_type = obj.get("mime_type")?.as_str()?;
    let data = obj.get("data")?.as_str()?;
    if data.len() > MAX_ATTACHMENT_DATA_CHARS {
        return Some(Err(AttachmentOversized));
    }
    Some(Ok(KernelAttachment {
        mime_type: mime_type.to_string(),
        data: data.to_string(),
        path: obj.get("path").and_then(Value::as_str).map(str::to_string),
    }))
}

/// Marker for an attachment exceeding the size ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentOversized;

/// Parse an [`AGENT_MESSAGE_DISPLAY_MIME`] payload, tolerating malformed input.
pub fn parse_sent_agent_message(payload: &Value) -> Option<KernelSentAgentMessage> {
    let obj = payload.as_object()?;
    let target = obj.get("target")?.as_object()?;
    let id = obj.get("id")?.as_str()?;
    let message = obj.get("message")?.as_str()?;
    let delivery_status = match obj.get("deliveryStatus")?.as_str()? {
        "delivered" => SentDeliveryStatus::Delivered,
        "queued" => SentDeliveryStatus::Queued,
        "digest" => SentDeliveryStatus::Digest,
        _ => return None,
    };
    let active_session_id = target.get("activeSessionId")?.as_str()?;
    let session_id = target.get("sessionId")?.as_str()?;
    let receiver_role = match obj.get("receiverRole").and_then(Value::as_str) {
        Some("parent") => Some(ReceiverRole::Parent),
        Some("sibling") => Some(ReceiverRole::Sibling),
        Some("child") => Some(ReceiverRole::Child),
        _ => None,
    };
    Some(KernelSentAgentMessage {
        id: id.to_string(),
        message: message.to_string(),
        delivery_status,
        receiver_role,
        target: SentAgentMessageTarget {
            active_session_id: active_session_id.to_string(),
            session_id: session_id.to_string(),
            session_name: target
                .get("sessionName")
                .and_then(Value::as_str)
                .map(str::to_string),
        },
    })
}
