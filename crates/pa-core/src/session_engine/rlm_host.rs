//! The `rlm.*` kernel host-request bridge: wire validation, the child-session
//! host seam, and handler registration for `rlm.spawn` (`rlm.run`),
//! `rlm.create_session`, `rlm.find_models`, `rlm.list_subagents`,
//! `rlm.collect`, `rlm.progress.note`, `rlm.interrupt_subagent`,
//! `rlm.delete_subagent`, `rlm.rename`, and `rlm.session.messages`.
//!
//! Wire contract: the Python side (`rlm/__init__.py`) sends typed requests and
//! parses strict `snake_case` replies. Pure normalization lives in
//! `kernel/rlm_runtime`; this module owns payload validation and the split
//! between what pa-core decides locally (shape checks, model search, note
//! throttling) and what the child-session host owns (spawn, roster, collect).

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Map, Value, json};

use super::agent_messaging::assert_direct_agent_message_target;
/// The typed spawn placement [`RlmSpawnRequest::target`] carries. Re-exported
/// from the pure RLM-surface module (which owns the placement normalizer and
/// the placement design note) so the request vocabulary imports from one
/// place.
pub use crate::kernel::rlm_runtime::RlmSpawnTarget;
use crate::kernel::rlm_runtime::{
    DEFAULT_RLM_MODEL_SEARCH_LIMIT,
    MAX_RLM_MODEL_SEARCH_LIMIT,
    RlmModelInfo,
    find_rlm_model_matches,
    kwargs_from_payload,
    normalize_requested_rlm_spawn_target,
    normalize_requested_rlm_subagent_model,
    normalize_requested_rlm_subagent_session_name,
    normalize_requested_rlm_subagent_thinking_level,
};
use crate::kernel::shared::{HostRequestHandlers, host_handler};
use crate::models::registry::ModelRegistry;

/// Hard bound for one progress note; the throttle interval lives here too.
pub const RLM_PROGRESS_NOTE_MAX_LENGTH: usize = 512;
pub const RLM_PROGRESS_NOTE_MIN_INTERVAL_MS: u64 = 10_000;
const RLM_COLLECT_MAX_TIMEOUT_MS: u64 = 2_147_483_647;

// Wire shapes (strict snake_case, parsed by the Python rlm module)

/// `rlm.spawn` handle returned once the child task is admitted.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmSpawnHandle {
    pub rlm_child_id: String,
    pub name: String,
    pub session_dir: String,
    pub model: String,
}

/// `rlm.create_session` handle: one resident depth-0 daemon session.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmCreateSessionHandle {
    pub active_session_id: String,
    pub session_id: String,
    pub name: String,
    pub session_file: String,
    pub model: String,
}

/// One roster row of `rlm.list_subagents`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmSubagentEntry {
    pub rlm_child_id: String,
    pub active_session_id: Option<String>,
    pub session_id: Option<String>,
    pub session_name: String,
    pub session_dir: String,
    /// `running` | `completed` | `error` | `cancelled` (a cancelled run
    /// keeps its status verbatim in the registry row).
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<RlmSubagentActivity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replied_since_task: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_stale_ms: Option<u64>,
}

impl RlmSubagentEntry {
    /// Whether the row's run already ended in error or cancellation (an
    /// interrupt has nothing to abort there).
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self.status, "error" | "cancelled")
    }
}

/// Live child activity projected onto the roster row.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmSubagentActivity {
    /// `waiting` | `writing` | `executing`.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

/// `rlm.delete_subagent` reply: the deleted row plus the outcome.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmDeleteSubagentResult {
    pub subagent: RlmSubagentEntry,
    /// `deleted` | `skipped_running`; absent when the host reports neither.
    /// A re-delete of an already-deleted selector is idempotent and reports
    /// `deleted` with the tombstone row (retirement never errors on the
    /// second call).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<&'static str>,
}

/// What `rlm.interrupt_subagent` did to the selected child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RlmInterruptOutcome {
    /// The run active at call time was aborted; the child stays retained.
    Interrupted,
    /// The child had no active run; nothing was aborted.
    Idle,
    /// The child already ended in error; nothing was aborted.
    Terminal,
    /// No direct child matches the selector.
    NotFound,
}

/// `rlm.interrupt_subagent` reply: the selected row (absent only for
/// `not_found`) plus the outcome.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmInterruptSubagentResult {
    pub subagent: Option<RlmSubagentEntry>,
    pub outcome: RlmInterruptOutcome,
}

impl RlmInterruptSubagentResult {
    /// The `not_found` reply (no row).
    #[must_use]
    pub fn not_found() -> Self {
        Self {
            subagent: None,
            outcome: RlmInterruptOutcome::NotFound,
        }
    }

    /// The reply for a resolved child: `terminal` for a child that already
    /// ended in error (or was cancelled), else `interrupted` when `aborted`
    /// is set, `idle` otherwise.
    #[must_use]
    pub fn resolved(subagent: RlmSubagentEntry, aborted: bool) -> Self {
        let outcome = if subagent.is_terminal() {
            RlmInterruptOutcome::Terminal
        } else if aborted {
            RlmInterruptOutcome::Interrupted
        } else {
            RlmInterruptOutcome::Idle
        };
        Self {
            subagent: Some(subagent),
            outcome,
        }
    }
}

/// One `rlm.collect` result envelope.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmChildResult {
    pub rlm_child_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_dir: Option<String>,
    /// `queued` | `running` | `done` | `error` | `cancelled`.
    pub status: &'static str,
    pub settled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_preview: Option<String>,
    /// The full final-answer text (the settle-binding lane; the roster
    /// preview stays compact), bounded by the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use_count: Option<u64>,
    /// Claude Code's `subagent_tokens`: the child's final context size
    /// plus all its output ([`super::rlm_usage::SubagentTokens`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replied_since_task: Option<bool>,
}

// Requests into the host

/// The refusal for a pre-picked child id the host cannot place: its
/// admission may have started before a restart, and the host keeps no
/// record of it, so spawning it again could run its work twice. Callers
/// match [`RLM_ADMISSION_UNKNOWN`] and leave the decision to the user.
#[must_use]
pub fn rlm_admission_unknown(child_id: &str) -> String {
    format!(
        "rlm.spawn: {RLM_ADMISSION_UNKNOWN}: child {child_id} may have been admitted before a \
         restart, and this session keeps no record of it; it was not started again"
    )
}

/// The marker of [`rlm_admission_unknown`]'s refusal.
pub const RLM_ADMISSION_UNKNOWN: &str = "admission unknown";

/// The refusal for a pre-picked child id whose child the host knows but
/// cannot adopt: its run never finished, and its worker was gone when a
/// restart relisted it, so it will never settle. Callers match
/// [`RLM_CHILD_LOST`] and treat the child as lost with the restart.
#[must_use]
pub fn rlm_child_lost(child_id: &str) -> String {
    format!(
        "rlm.spawn: {RLM_CHILD_LOST}: child {child_id} did not finish, and its worker was gone \
         after a restart; it was not adopted"
    )
}

/// The marker of [`rlm_child_lost`]'s refusal.
pub const RLM_CHILD_LOST: &str = "child lost";

/// Validated `rlm.spawn` request handed to the child-session host.
#[derive(Debug, Clone)]
pub struct RlmSpawnRequest {
    /// The child id the caller picked and recorded before the spawn (the
    /// factory's run record, the workflow journal): a host that already
    /// knows the child answers its handle instead of spawning again (or
    /// refuses with [`rlm_child_lost`] when that child did not survive a
    /// restart), and one that may have admitted it before a restart without
    /// keeping a record refuses with [`rlm_admission_unknown`]. `None`: the
    /// host picks a fresh id.
    pub child_id: Option<String>,
    pub prompt: String,
    /// Explicit session name; the host derives a default when absent.
    pub name: Option<String>,
    /// Model reference (selector or short form); the host resolves it.
    pub model: Option<String>,
    /// Validated thinking level; the host checks model support.
    pub thinking: Option<String>,
    /// The parent's in-flight turn request the spawn anchors to (TS
    /// `spawnedByRequestId`): `None` for a spawn outside an active run.
    pub spawned_by_request_id: Option<String>,
    /// Typed placement (`target` kwarg; see [`RlmSpawnTarget`] for the
    /// placement contract). `Local` when the kwarg is omitted — the only
    /// placement a host admits until the cloud backend exists.
    pub target: RlmSpawnTarget,
    /// The parent's plan mode at spawn; the child starts in it.
    pub plan_mode: bool,
    /// The child's working directory (`cwd=`, or its worktree); `None`
    /// keeps the parent's.
    pub cwd: Option<String>,
    /// The typed agent definition the child runs as (`agent=`).
    pub agent: Option<crate::agents::AgentDefinition>,
    /// The worktree the child runs in (`isolation="worktree"`): created at
    /// admission, owned by the host's child record afterwards (removed
    /// with the child when unchanged).
    pub worktree: Option<crate::worktree::Worktree>,
    /// The factory run that spawned the child; the daemon records it on
    /// the child's ledger spawn edge.
    pub factory: Option<RlmFactoryTag>,
    /// `agent="fork"`: the child starts from a copy of the parent's
    /// conversation ([`super::rlm_fork`]); a host that cannot fork refuses.
    pub fork: Option<super::rlm_fork::RlmForkSeed>,
}

/// The factory executor's run tag on a spawned child (`rlm.spawn`'s
/// private `factory` kwarg, wire shape `{runId, specId, stateId}`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RlmFactoryTag {
    pub run_id: String,
    pub spec_id: String,
    pub state_id: String,
}

/// Validated `rlm.create_session` request handed to the host.
#[derive(Debug, Clone)]
pub struct RlmCreateSessionRequest {
    pub prompt: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub cwd: Option<String>,
}

/// One pending host call. Boxed (not RPITIT): the host crosses the pa-core/pa-daemon boundary
/// as a dyn object — the daemon supplies the implementation, pa-core owns the contract.
pub type RlmHostFuture<T> = std::pin::Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send>>;

/// The child-session machinery the daemon supplies. Sessions without a
/// host answer with the no-children behavior: empty rosters, explicit
/// spawn failures, no selector matches.
pub trait RlmSubagentHost: Send + Sync {
    fn spawn(&self, request: RlmSpawnRequest) -> RlmHostFuture<RlmSpawnHandle>;
    fn create_session(
        &self,
        request: RlmCreateSessionRequest,
    ) -> RlmHostFuture<RlmCreateSessionHandle>;
    fn list_subagents(&self) -> RlmHostFuture<Vec<RlmSubagentEntry>>;
    /// Abort only the run the selected direct child has active at call
    /// time, keeping the child (session, transcript, descendants, follow-up
    /// ability). An interrupted initial task owes the parent no
    /// completed-without-reply notice. A selector miss answers `not_found`
    /// (not an error); an ambiguous selector errors like delete.
    fn interrupt_subagent(&self, target: String) -> RlmHostFuture<RlmInterruptSubagentResult>;
    fn delete_subagent(&self, target: String) -> RlmHostFuture<RlmDeleteSubagentResult>;
    /// A timeout returns snapshots, never errors.
    fn collect(&self, targets: Vec<String>, timeout_ms: u64) -> RlmHostFuture<Vec<RlmChildResult>>;
    /// Rename the current session (`session_id` absent) or one direct
    /// child (TS `rlm.rename`); answers the applied name.
    fn rename(&self, name: String, session_id: Option<String>) -> RlmHostFuture<String>;
    /// One slice of the current session's display transcript
    /// (`rlm.session.messages`): `rows[start:][:limit]` over the rows whose role
    /// matches a `roles` glob, as `{messages: [{index, id, message}], total}`.
    /// Only the daemon keeps that transcript.
    fn session_messages(
        &self,
        _start: i64,
        _limit: u64,
        _roles: Vec<String>,
    ) -> RlmHostFuture<Value> {
        Box::pin(async { anyhow::bail!("rlm.session.messages requires a daemon-backed session") })
    }
    /// End every running child for a sweeping Stop (`/stop`, the ACP stop;
    /// see [`super::rlm_stop`]); `leave_resumable` is the `resumeAfterStop`
    /// switch. Only the daemon's supervisor-backed host sweeps: every other
    /// host refuses with [`STOP_CHILDREN_UNSUPPORTED`], and its children
    /// keep running through a Stop, so none of them is ever left to resume.
    fn stop_children(&self, _leave_resumable: bool) -> RlmHostFuture<super::rlm_stop::StopSweep> {
        Box::pin(async { anyhow::bail!(STOP_CHILDREN_UNSUPPORTED) })
    }
}

/// Why a host without a sweeping Stop refuses one: the in-process hosts
/// (the resident guest, print's inline host) and sessions without children.
pub const STOP_CHILDREN_UNSUPPORTED: &str = "Stop cannot end background agents hosted in this \
    process; they keep running, and resuming agents after a Stop needs a daemon session.";

/// Host behavior for sessions with no child runtime: truthful empties and the
/// TS selector errors, so the kernel surface never silently invents children.
/// A self-rename still lands locally (TS `setSessionName`): the session's own
/// `session_info` name row.
pub struct NoRlmChildren {
    /// The session whose name a self-rename appends.
    session: Arc<tokio::sync::Mutex<crate::session::manager::SessionManager>>,
}

impl NoRlmChildren {
    /// The no-children host over one session's persistence.
    #[must_use]
    pub fn new(session: Arc<tokio::sync::Mutex<crate::session::manager::SessionManager>>) -> Self {
        Self { session }
    }
}

impl RlmSubagentHost for NoRlmChildren {
    fn spawn(&self, _request: RlmSpawnRequest) -> RlmHostFuture<RlmSpawnHandle> {
        Box::pin(async {
            anyhow::bail!(
                "rlm.spawn requires a daemon-backed session: this session has no RLM child runtime"
            );
        })
    }
    fn create_session(
        &self,
        _request: RlmCreateSessionRequest,
    ) -> RlmHostFuture<RlmCreateSessionHandle> {
        Box::pin(async { Err(rlm_create_session_daemonless_error()) })
    }
    fn list_subagents(&self) -> RlmHostFuture<Vec<RlmSubagentEntry>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn interrupt_subagent(&self, _target: String) -> RlmHostFuture<RlmInterruptSubagentResult> {
        Box::pin(async { Ok(RlmInterruptSubagentResult::not_found()) })
    }
    fn delete_subagent(&self, target: String) -> RlmHostFuture<RlmDeleteSubagentResult> {
        Box::pin(async move {
            anyhow::bail!(
                "No direct RLM subagent matches \"{target}\" in the current parent session"
            );
        })
    }
    fn collect(
        &self,
        targets: Vec<String>,
        _timeout_ms: u64,
    ) -> RlmHostFuture<Vec<RlmChildResult>> {
        Box::pin(async move { no_children_collect(&targets) })
    }
    fn rename(&self, name: String, session_id: Option<String>) -> RlmHostFuture<String> {
        // The alias boxes a `'static` future, so the session handle moves
        // in by value — nothing here borrows `self`.
        let session = Arc::clone(&self.session);
        Box::pin(async move {
            if session_id.is_some() {
                anyhow::bail!("rlm.rename with session_id requires a daemon-backed session");
            }
            let mut session = session.lock().await;
            session
                .append_session_info(&name)
                .map_err(anyhow::Error::from)?;
            Ok(name)
        })
    }
}

/// `collect` against an empty roster: every target is a miss.
///
/// # Errors
///
/// Returns an error naming the first requested target when any targets are
/// requested; an empty target list collects to an empty result.
pub fn no_children_collect(targets: &[String]) -> anyhow::Result<Vec<RlmChildResult>> {
    if let Some(target) = targets.first() {
        anyhow::bail!("No direct RLM child matches \"{target}\" in the current parent session");
    }
    Ok(Vec::new())
}

// Shared spawn-site extractions (the daemon's supervisor host and the
// daemonless inline host answer with the same text and the same layout).

/// The workspace's default recursion bound: Claude Code's subagent spawn
/// depth (a session at depth 3 cannot spawn).
pub const DEFAULT_RLM_MAX_DEPTH: u32 = 3;

/// The spawn refusal at the recursion bound.
#[must_use]
pub fn rlm_depth_limit_error(depth: u32, max_depth: u32) -> anyhow::Error {
    anyhow::anyhow!(
        "RLM recursion depth limit reached (RLM_DEPTH={depth}, RLM_MAX_DEPTH={max_depth}): \
         complete this task directly with your tools instead of spawning another agent"
    )
}

/// The spawn-name refusal: one source keeps the reservation check and the
/// availability check byte-identical across hosts.
#[must_use]
pub fn spawn_name_unavailable_error(name: &str, depth: u32) -> anyhow::Error {
    anyhow::anyhow!(
        "Agent name \"{name}\" is unavailable: an agent of that name already exists at depth {depth} under this parent"
    )
}

/// The `rlm.create_session` refusal for daemonless sessions (the
/// [`NoRlmChildren`] text, shared by every host that cannot create
/// resident sessions).
#[must_use]
pub fn rlm_create_session_daemonless_error() -> anyhow::Error {
    anyhow::anyhow!("rlm.create_session requires a daemon-backed depth-0 session")
}

/// The per-child session directory under the parent's artifacts tree (an
/// ephemeral temp dir when the parent has no durable session id).
///
/// # Errors
///
/// Error when the directory cannot be created.
pub fn rlm_child_session_dir(
    agent_dir: &std::path::Path,
    parent_session_id: Option<&str>,
    child_id: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let base = rlm_child_session_dir_path(agent_dir, parent_session_id, child_id);
    std::fs::create_dir_all(&base).map_err(|error| {
        anyhow::anyhow!("create RLM child session dir {}: {error}", base.display())
    })?;
    Ok(base)
}

/// Where [`rlm_child_session_dir`] puts a child's session dir, without
/// creating it: a spawn creates the dir before it creates the child, so
/// its existence tells whether an admission got that far.
#[must_use]
pub fn rlm_child_session_dir_path(
    agent_dir: &std::path::Path,
    parent_session_id: Option<&str>,
    child_id: &str,
) -> std::path::PathBuf {
    match parent_session_id {
        Some(session_id) => agent_dir
            .join("session-artifacts")
            .join(session_id)
            .join(child_id),
        None => std::env::temp_dir().join(format!("prime-agent-rlm-{child_id}")),
    }
}

/// The last persisted `rlm_max_depth_state` custom entry in a session
/// file (TS `_loadPersistedRlmMaxDepthState`): the chat override a
/// resumed session re-seeds its depth bound from. `None` when absent or
/// unreadable.
pub fn persisted_rlm_max_depth(path: Option<&str>) -> Option<u64> {
    let path = std::path::Path::new(path?);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::BufReader::new(std::fs::File::open(path).ok()?),
        &mut bytes,
    )
    .ok()?;
    let content = std::str::from_utf8(&bytes).ok()?;
    content
        .lines()
        .rev()
        // The exact union gate: a matching row's raw text carries either the
        // `customType` literal or a `\u`-escape (serde never letter-escapes),
        // so the union admits every line the reference could match;
        // `rlm_max_depth_row` judges the candidates by the decoded fields.
        .filter(|line| line.contains("rlm_max_depth_state") || line.contains("\\u"))
        .find_map(rlm_max_depth_row)
}

/// One candidate line's depth bound: `Some(depth)` for a matching custom
/// row with a parseable `data.maxDepth`, `None` otherwise.
fn rlm_max_depth_row(line: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("custom") {
        return None;
    }
    if value.get("customType").and_then(serde_json::Value::as_str) != Some("rlm_max_depth_state") {
        return None;
    }
    value
        .get("data")
        .and_then(|data| data.get("maxDepth"))
        .and_then(serde_json::Value::as_u64)
}

/// The depth-bound resolution and its precedence: chat override >
/// inherited > global setting > env > default. Returns the bound with its
/// source label (the daemon surfaces the label as `rlm_max_depth_source`).
#[must_use]
pub fn resolve_rlm_max_depth(
    session_file: Option<&str>,
    inherited: Option<u32>,
    cwd: &std::path::Path,
    agent_dir: &std::path::Path,
) -> (u64, &'static str) {
    persisted_rlm_max_depth(session_file)
        .map(|depth| (depth, "chat"))
        .or_else(|| inherited.map(|depth| (u64::from(depth), "inherited")))
        .or_else(|| {
            crate::settings::SettingsManager::create(cwd, agent_dir)
                .get_rlm_max_depth()
                .map(|depth| (depth, "global"))
        })
        .or_else(|| {
            std::env::var("RLM_MAX_DEPTH")
                .ok()
                .filter(|value| !value.is_empty())
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value >= 1)
                .map(|depth| (depth, "env"))
        })
        .unwrap_or((u64::from(DEFAULT_RLM_MAX_DEPTH), "default"))
}

// Progress notes

/// Outcome of one `rlm.progress.note`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RlmProgressNoteResult {
    pub accepted: bool,
    /// Present only when throttled; ms until the next note is accepted.
    pub retry_after_ms: Option<u64>,
}

/// Latest-note store with the 10-second throttle; the sync roster-summary
/// composer reads it, so the lock is a std mutex.
#[derive(Debug, Default)]
pub struct RlmProgressNotes {
    state: std::sync::Mutex<RlmProgressNoteState>,
}

#[derive(Debug, Default)]
struct RlmProgressNoteState {
    last_at: Option<Instant>,
    latest: Option<(String, u64)>,
}

impl RlmProgressNotes {
    /// Accept or throttle one note. The message is already validated.
    pub fn note(&self, message: &str, now_ms: u64) -> RlmProgressNoteResult {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(last_at) = state.last_at {
            let elapsed_ms = last_at.elapsed().as_millis() as u64;
            if elapsed_ms < RLM_PROGRESS_NOTE_MIN_INTERVAL_MS {
                return RlmProgressNoteResult {
                    accepted: false,
                    retry_after_ms: Some(RLM_PROGRESS_NOTE_MIN_INTERVAL_MS - elapsed_ms),
                };
            }
        }
        state.last_at = Some(Instant::now());
        state.latest = Some((message.to_string(), now_ms));
        RlmProgressNoteResult {
            accepted: true,
            retry_after_ms: None,
        }
    }

    /// The newest accepted note with its wall-clock timestamp.
    pub fn latest_note(&self) -> Option<(String, u64)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest
            .clone()
    }

    /// Drops the stored note at a run boundary; the throttle clock stays.
    pub fn clear(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest = None;
    }
}

/// Announces one accepted note (message, wall-clock ms) as the
/// `rlm_progress_note` session event.
pub type RlmProgressNoteEmit = Arc<dyn Fn(&str, u64) + Send + Sync>;

/// Message length in UTF-16 code units, matching the host-side bound.
pub fn utf16_length(message: &str) -> usize {
    message.chars().map(char::len_utf16).sum()
}

// Handler registration

/// The parent-side spawn anchor (TS `_startRlmChildRun`'s
/// `spawnedByRequestId` snapshot): the in-flight turn's request id a
/// mid-turn `rlm.spawn` names. The bridge is built before the session's
/// agent exists, so the engine sets this once the agent is built.
pub(crate) struct SemanticSpawnAnchor {
    pub(crate) agent: std::sync::Weak<pa_agent::agent::Agent>,
    pub(crate) recorder: Arc<super::semantic_edges::SemanticEdgeRecorder>,
}

/// Session-scoped RLM state the handlers share.
pub struct RlmHostBridge {
    registry: Arc<ModelRegistry>,
    pub notes: Arc<RlmProgressNotes>,
    /// Fires on every accepted note; `None` keeps the store the only surface.
    note_emit: Option<RlmProgressNoteEmit>,
    host: Arc<dyn RlmSubagentHost>,
    /// The child-usage attribution producer `rlm.spawn` registers into
    /// and the daemon's child observation drives.
    pub usage: Arc<super::rlm_usage::RlmChildUsageAttributions>,
    /// The spawn anchor [`register_run`] reads the in-flight turn from
    /// (`None` until the engine built the session's agent).
    pub(crate) semantic_spawn: std::sync::OnceLock<SemanticSpawnAnchor>,
    /// The session's plan mode, read at every spawn (a child inherits it).
    pub(crate) plan_mode: std::sync::OnceLock<super::plan_mode::PlanModeSwitch>,
    /// Applies the model's `rlm.enter_plan_mode` / `rlm.exit_plan_mode`
    /// decision at the next turn boundary (`None` until the engine binds
    /// one; a session without one cannot apply a model-driven change).
    pub(crate) plan_control: std::sync::OnceLock<Arc<dyn super::plan_host::PlanModeControl>>,
    /// What `agent=`, `cwd=` and worktree isolation resolve against
    /// (unset: no agent definitions, `cwd=` taken as given).
    pub spawn_context: std::sync::OnceLock<super::rlm_spawn_agent::SpawnContext>,
    /// Coordinator mode's `coordinatorForceWorkerInheritModel`: a spawn's
    /// `model=` is ignored, so workers inherit the session model.
    pub(crate) ignore_spawn_model: std::sync::atomic::AtomicBool,
    /// Coordinator mode's `coordinatorPropagateNestedMemory`: the nested
    /// instruction files a collected worker's session delivered.
    pub(crate) nested_memory: std::sync::OnceLock<Arc<super::coordinator::NestedMemoryPropagation>>,
    /// The concurrency cap and shared-checkout note every spawn passes.
    pub(crate) spawn_guard: super::rlm_spawn_guard::SpawnGuard,
    /// What `agent="fork"` copies (set once the engine is built; unset:
    /// the session cannot fork).
    pub(crate) fork_source: std::sync::OnceLock<super::rlm_fork::ForkSource>,
}

impl RlmHostBridge {
    /// Build the bridge over one child-session host: the daemon supplies
    /// [`SupervisorChildSessions`]; session embeddings without one pass
    /// [`NoRlmChildren`] (built against the session's own persistence).
    pub fn new(
        registry: Arc<ModelRegistry>,
        host: Arc<dyn RlmSubagentHost>,
        usage: Arc<super::rlm_usage::RlmChildUsageAttributions>,
        note_emit: Option<RlmProgressNoteEmit>,
    ) -> Self {
        Self {
            registry,
            notes: Arc::new(RlmProgressNotes::default()),
            note_emit,
            host,
            usage,
            semantic_spawn: std::sync::OnceLock::new(),
            plan_mode: std::sync::OnceLock::new(),
            plan_control: std::sync::OnceLock::new(),
            spawn_context: std::sync::OnceLock::new(),
            ignore_spawn_model: std::sync::atomic::AtomicBool::new(false),
            nested_memory: std::sync::OnceLock::new(),
            spawn_guard: super::rlm_spawn_guard::SpawnGuard::default(),
            fork_source: std::sync::OnceLock::new(),
        }
    }
}

/// Register every `rlm.*` host handler onto the handler map.
pub fn register_rlm_host_handlers(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    register_find_models(handlers, bridge);
    register_progress_note(handlers, bridge);
    register_run(handlers, bridge);
    register_create_session(handlers, bridge);
    register_list_subagents(handlers, bridge);
    register_interrupt_subagent(handlers, bridge);
    register_delete_subagent(handlers, bridge);
    register_collect(handlers, bridge);
    register_rename(handlers, bridge);
    register_session_messages(handlers, bridge);
}

fn register_find_models(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let registry = Arc::clone(&bridge.registry);
    handlers.register(
        "rlm.find_models",
        host_handler(move |payload| {
            let registry = Arc::clone(&registry);
            Box::pin(async move {
                let data = &payload.data;
                let Some(query) = data.get("query").and_then(Value::as_str) else {
                    anyhow::bail!("rlm.find_models query must be a string");
                };
                let limit = match data.get("limit") {
                    None | Some(Value::Null) => Some(DEFAULT_RLM_MODEL_SEARCH_LIMIT as u64),
                    Some(value) => value.as_u64().filter(|limit| {
                        (1..=MAX_RLM_MODEL_SEARCH_LIMIT as u64).contains(limit)
                    }),
                };
                let Some(limit) = limit else {
                    anyhow::bail!(
                        "rlm.find_models limit must be an integer from 1 to {MAX_RLM_MODEL_SEARCH_LIMIT}"
                    );
                };
                let models: Vec<RlmModelInfo> = registry
                    .get_rlm_searchable_models()
                    .into_iter()
                    .map(|model| RlmModelInfo {
                        provider: model.provider.clone(),
                        id: model.id.clone(),
                        name: if model.name.is_empty() {
                            model.id.clone()
                        } else {
                            model.name.clone()
                        },
                    })
                    .collect();
                let matches = find_rlm_model_matches(query, &models, limit as usize);
                Ok(json!({ "models": matches }))
            })
        }),
    );
}

fn register_progress_note(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let notes = Arc::clone(&bridge.notes);
    let note_emit = bridge.note_emit.clone();
    handlers.register(
        "rlm.progress.note",
        host_handler(move |payload| {
            let notes = Arc::clone(&notes);
            let note_emit = note_emit.clone();
            Box::pin(async move {
                let Some(raw) = payload.data.get("message").and_then(Value::as_str) else {
                    anyhow::bail!("rlm.progress.note message must be a non-empty string");
                };
                let message = raw.trim();
                if message.is_empty() {
                    anyhow::bail!("rlm.progress.note message must be a non-empty string");
                }
                if utf16_length(message) > RLM_PROGRESS_NOTE_MAX_LENGTH {
                    anyhow::bail!(
                        "rlm.progress.note message must be at most {RLM_PROGRESS_NOTE_MAX_LENGTH} characters"
                    );
                }
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_millis() as u64)
                    .unwrap_or_default();
                let outcome = notes.note(message, now_ms);
                if let (true, Some(emit)) = (outcome.accepted, note_emit.as_deref()) {
                    emit(message, now_ms);
                }
                Ok(match outcome.retry_after_ms {
                    None => json!({ "accepted": true }),
                    Some(retry_after_ms) => json!({
                        "accepted": false,
                        "retry_after_ms": retry_after_ms
                    }),
                })
            })
        }),
    );
}

fn register_run(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let bridge = Arc::clone(bridge);
    handlers.register(
        "rlm.run",
        host_handler(move |payload| {
            let bridge = Arc::clone(&bridge);
            Box::pin(async move { bridge.spawn_from_payload(&payload.data).await })
        }),
    );
}

impl RlmHostBridge {
    /// `agent="fork"`'s admission: refuse what a fork cannot take, consume
    /// the reserved agent name, and seed from this session. A fork runs
    /// the parent's model and thinking level, so the call's are dropped
    /// (Claude Code ignores them too).
    async fn fork_seed(
        &self,
        request: &RlmSpawnRequest,
        agent_args: &mut super::rlm_spawn_agent::SpawnAgentArgs,
    ) -> anyhow::Result<super::rlm_fork::RlmForkSeed> {
        let Some(source) = self.fork_source.get() else {
            anyhow::bail!("rlm.spawn agent=\"fork\" is unavailable in this session");
        };
        if source.is_fork {
            anyhow::bail!(super::rlm_fork::REFORK_REFUSAL);
        }
        if agent_args.isolation.is_some() || agent_args.cwd.is_some() {
            anyhow::bail!(
                "rlm.spawn agent=\"fork\" runs in the parent's directory: isolation= and cwd= \
                 are not supported with it"
            );
        }
        if request.factory.is_some() {
            anyhow::bail!("rlm.spawn agent=\"fork\" is not available to factory states");
        }
        agent_args.agent = None;
        source.seed().await
    }

    /// The child-session host behind this bridge (roster, collect, delete).
    #[must_use]
    pub fn child_host(&self) -> Arc<dyn RlmSubagentHost> {
        Arc::clone(&self.host)
    }

    /// One `rlm.spawn` admission from its wire payload (`{"prompt": str,
    /// "kwargs": {...}}`): the kwargs validation, the plan-mode and
    /// placement gates, the spawn anchor, the delegation grant, and the
    /// usage registration. The kernel's `rlm.run` handler and host-side
    /// orchestrators (the factory executor) share this one path, so every
    /// child is admitted the same way. Answers the spawn handle as JSON.
    ///
    /// # Errors
    ///
    /// The payload's validation errors, the gates' refusals, a budget
    /// refusal, or the host's spawn failure.
    pub async fn spawn_from_payload(&self, data: &Value) -> anyhow::Result<Value> {
        let Some(prompt) = data.get("prompt").and_then(Value::as_str) else {
            anyhow::bail!("rlm.spawn prompt must be a string");
        };
        let (mut request, mut agent_args) = spawn_request_from_payload(prompt, data)?;
        if agent_args.agent.as_deref() == Some(super::rlm_fork::FORK_AGENT) {
            request.fork = Some(self.fork_seed(&request, &mut agent_args).await?);
        }
        // Claude Code's coordinator ignores the explicit model parameter
        // (an agent definition's own model still applies).
        if self
            .ignore_spawn_model
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            request.model = None;
        }
        let isolation = super::rlm_spawn_agent::resolve_spawn_agent(
            &mut request,
            agent_args,
            self.spawn_context.get(),
        )?;
        if request.fork.is_some() {
            request.model = None;
            request.thinking = None;
        }
        // A child spawned during plan mode must not be an edit
        // escape hatch.
        request.plan_mode |= self
            .plan_mode
            .get()
            .is_some_and(super::plan_mode::PlanModeSwitch::is_enabled);
        // Placement gate (see [`RlmSpawnTarget`]): cloud placement is
        // refused here, before any `RlmSubagentHost` is consulted, so no
        // host implementation can fall back to running a cloud child
        // locally. The gate is removed by the cloud-backend change that
        // implements placement.
        if request.target == RlmSpawnTarget::Cloud {
            anyhow::bail!(
                "rlm.spawn target \"cloud\" is unsupported: no cloud child backend \
                 exists yet, and the child is never run locally instead. \
                 Omit target (or use \"local\") to spawn a local child."
            );
        }
        // TS `_startRlmChildRun`: the spawning request is the turn whose
        // tool call is executing now (the anchor is computed before the
        // spawn admission's first await); a spawn outside an active run has
        // no such turn, and an absent edge beats a wrong one.
        request.spawned_by_request_id = match self.semantic_spawn.get() {
            Some(anchor) => {
                let agent = anchor.agent.upgrade();
                match agent {
                    Some(agent) if agent.state().await.is_streaming => {
                        anchor.recorder.last_turn_request_id()
                    }
                    _ => None,
                }
            }
            None => None,
        };
        // Guard rails (Claude Code's): the live-children cap, and the note
        // for a second unisolated writer in one working directory. The
        // roster read is the host's own, so every host counts the same.
        let running: std::collections::HashSet<String> = match self.host.list_subagents().await {
            Ok(rows) => rows
                .into_iter()
                .filter(|row| row.status == "running")
                .map(|row| row.rlm_child_id)
                .collect(),
            Err(error) => {
                tracing::warn!(error = %error, "rlm.spawn: the roster is unreadable; the cap counts none");
                std::collections::HashSet::new()
            }
        };
        let context = self.spawn_context.get();
        let cap = context.map_or(
            super::rlm_spawn_guard::DEFAULT_MAX_CONCURRENT_SUBAGENTS,
            |context| {
                super::rlm_spawn_guard::max_concurrent_subagents(
                    &context.search.cwd,
                    &context.search.agent_dir,
                )
            },
        );
        // Orchestrators that journal their child id (a workflow, a factory
        // run) keep their own bound and adopt children across restarts.
        let exempt = request.child_id.is_some() || request.factory.is_some();
        let _slot = self.spawn_guard.admit(running.len(), cap, exempt)?;
        let writer_cwd = (isolation != Some(crate::agents::AgentIsolation::Worktree)
            && request
                .agent
                .as_ref()
                .is_none_or(crate::agents::writes_files))
        .then(|| {
            request
                .cwd
                .as_ref()
                .map(std::path::PathBuf::from)
                .or_else(|| context.map(|context| context.search.cwd.clone()))
        })
        .flatten();
        let shared_checkout = writer_cwd
            .as_deref()
            .is_some_and(|cwd| self.spawn_guard.shares_checkout(cwd, &running));
        if shared_checkout {
            request.prompt = super::rlm_spawn_guard::with_shared_checkout_note(&request.prompt);
        }
        // The worktree is cut last, after every refusal above, so a refused
        // spawn leaves no checkout behind; a failed host spawn removes it.
        if isolation == Some(crate::agents::AgentIsolation::Worktree) {
            super::rlm_spawn_agent::prepare_worktree(&mut request, self.spawn_context.get())?;
        }
        let worktree = request.worktree.clone();
        let handle = match self.host.spawn(request).await {
            Ok(handle) => handle,
            Err(error) => {
                if let Some(worktree) = worktree
                    && let Err(cleanup) = crate::worktree::remove_if_unchanged(&worktree)
                {
                    tracing::warn!(error = %cleanup, "rlm.spawn: the failed child's worktree stays");
                }
                return Err(error);
            }
        };
        // TS `_findLastAssistantMessage` at spawn: the spawning assistant
        // row (persisted at `message_end` before tool execution) is the
        // target every child-usage attribution folds into.
        self.usage.register_spawn(&handle.rlm_child_id).await;
        if let Some(cwd) = &writer_cwd {
            self.spawn_guard.record_writer(&handle.rlm_child_id, cwd);
        }
        let mut reply = serde_json::to_value(&handle).map_err(anyhow::Error::new)?;
        // Claude Code's `p4a`: the parent reads the note in the spawn's
        // result (the kernel prints it in the cell).
        if shared_checkout {
            reply["warning"] = json!(super::rlm_spawn_guard::SHARED_CHECKOUT_WARNING);
        }
        Ok(reply)
    }
}

/// Shared kwargs validation for `rlm.run`: unsupported keys are rejected
/// with the sorted key list. The agent-definition and placement kwargs
/// come back separately for [`super::rlm_spawn_agent`] to resolve.
fn spawn_request_from_payload(
    prompt: &str,
    data: &Value,
) -> anyhow::Result<(RlmSpawnRequest, super::rlm_spawn_agent::SpawnAgentArgs)> {
    const OPERATION: &str = "rlm.spawn";
    let kwargs = kwargs_from_payload(data);
    reject_unsupported_kwargs(
        &kwargs,
        OPERATION,
        &[
            "name",
            "model",
            "thinking",
            "target",
            "child_id",
            "agent",
            "isolation",
            "cwd",
            "factory",
        ],
    )?;
    let agent_args = super::rlm_spawn_agent::SpawnAgentArgs::from_kwargs(&kwargs, OPERATION)?;
    let name = optional_string_kwarg(&kwargs, "name", OPERATION)?;
    let name = normalize_requested_rlm_subagent_session_name(name, OPERATION)?;
    if let Some(name) = &name {
        assert_direct_agent_message_target(name)?;
    }
    let model = optional_string_kwarg(&kwargs, "model", OPERATION)?;
    let model = normalize_requested_rlm_subagent_model(model, OPERATION)?;
    let thinking = optional_string_kwarg(&kwargs, "thinking", OPERATION)?;
    let thinking =
        normalize_requested_rlm_subagent_thinking_level(thinking, OPERATION)?.map(String::from);
    // Typed placement: omitted (or "local") stays the pre-contract local
    // spawn; "cloud" parses into the typed request the admission gate
    // refuses until the backend exists.
    let target = optional_string_kwarg(&kwargs, "target", OPERATION)?;
    let target = normalize_requested_rlm_spawn_target(target, OPERATION)?;
    let child_id = optional_string_kwarg(&kwargs, "child_id", OPERATION)?.map(str::to_string);
    if let Some(child_id) = &child_id {
        let hex = child_id.strip_prefix("sub-").unwrap_or_default();
        if !(8..=32).contains(&hex.len())
            || !hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            anyhow::bail!("{OPERATION} child_id must be \"sub-\" and 8 to 32 lowercase hex digits");
        }
    }
    let factory = match kwargs.get("factory") {
        None | Some(Value::Null) => None,
        Some(tag) => Some(serde_json::from_value(tag.clone()).map_err(|_| {
            anyhow::anyhow!(
                "{OPERATION} factory must be an object with string runId, specId, and stateId"
            )
        })?),
    };
    Ok((
        RlmSpawnRequest {
            child_id,
            prompt: prompt.to_string(),
            name,
            model,
            thinking,
            spawned_by_request_id: None,
            target: target.unwrap_or_default(),
            plan_mode: false,
            cwd: None,
            agent: None,
            worktree: None,
            factory,
            fork: None,
        },
        agent_args,
    ))
}

fn register_create_session(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.create_session",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                const OPERATION: &str = "rlm.create_session";
                let data = &payload.data;
                let Some(prompt) = data.get("prompt").and_then(Value::as_str) else {
                    anyhow::bail!("rlm.create_session prompt must be a string");
                };
                if prompt.trim().is_empty() {
                    anyhow::bail!("rlm.create_session prompt must not be empty");
                }
                let kwargs = kwargs_from_payload(data);
                reject_unsupported_kwargs(
                    &kwargs,
                    OPERATION,
                    &["name", "model", "thinking", "cwd"],
                )?;
                let name = optional_string_kwarg(&kwargs, "name", OPERATION)?;
                let name = normalize_requested_rlm_subagent_session_name(name, OPERATION)?;
                if let Some(name) = &name {
                    assert_direct_agent_message_target(name)?;
                }
                let model = optional_string_kwarg(&kwargs, "model", OPERATION)?;
                let model = normalize_requested_rlm_subagent_model(model, OPERATION)?;
                let thinking = optional_string_kwarg(&kwargs, "thinking", OPERATION)?;
                let thinking =
                    normalize_requested_rlm_subagent_thinking_level(thinking, OPERATION)?
                        .map(String::from);
                let cwd = match kwargs.get("cwd") {
                    None => None,
                    Some(Value::String(cwd)) => {
                        let cwd = cwd.trim();
                        if cwd.is_empty() {
                            anyhow::bail!("rlm.create_session cwd must be a non-empty string");
                        }
                        Some(cwd.to_string())
                    }
                    Some(_) => anyhow::bail!("rlm.create_session cwd must be a non-empty string"),
                };
                let handle = host
                    .create_session(RlmCreateSessionRequest {
                        prompt: prompt.to_string(),
                        name,
                        model,
                        thinking,
                        cwd,
                    })
                    .await?;
                serde_json::to_value(&handle).map_err(anyhow::Error::new)
            })
        }),
    );
}

fn register_list_subagents(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.list_subagents",
        host_handler(move |_payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let subagents = host.list_subagents().await?;
                Ok(json!({ "subagents": subagents }))
            })
        }),
    );
}

/// The trimmed, non-empty `target` selector of one subagent request.
fn subagent_target(payload: &Value, request_type: &str) -> anyhow::Result<String> {
    payload
        .get("target")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("{request_type} target must be a non-empty string"))
}

fn register_interrupt_subagent(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.interrupt_subagent",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let target = subagent_target(&payload.data, "rlm.interrupt_subagent")?;
                let result = host.interrupt_subagent(target).await?;
                serde_json::to_value(&result).map_err(anyhow::Error::new)
            })
        }),
    );
}

fn register_delete_subagent(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.delete_subagent",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let target = subagent_target(&payload.data, "rlm.delete_subagent")?;
                let result = host.delete_subagent(target).await?;
                serde_json::to_value(&result).map_err(anyhow::Error::new)
            })
        }),
    );
}

fn register_collect(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    let bridge = Arc::clone(bridge);
    handlers.register(
        "rlm.collect",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            let nested_memory = bridge.nested_memory.get().cloned();
            Box::pin(async move {
                let data = &payload.data;
                let targets = match data.get("targets") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(items)) => {
                        let mut targets = Vec::with_capacity(items.len());
                        for item in items {
                            let Some(target) = item.as_str().map(str::trim) else {
                                anyhow::bail!("rlm.collect targets must be non-empty strings");
                            };
                            if target.is_empty() {
                                anyhow::bail!("rlm.collect targets must be non-empty strings");
                            }
                            targets.push(target.to_string());
                        }
                        targets
                    }
                    Some(_) => {
                        anyhow::bail!("rlm.collect targets must be an array of child ids or names")
                    }
                };
                let timeout_ms = match data.get("timeout_ms") {
                    None | Some(Value::Null) => Some(0),
                    Some(value) => value
                        .as_u64()
                        .filter(|timeout| *timeout <= RLM_COLLECT_MAX_TIMEOUT_MS),
                };
                let Some(timeout_ms) = timeout_ms else {
                    anyhow::bail!(
                        "rlm.collect timeout_ms must be a non-negative integer up to {RLM_COLLECT_MAX_TIMEOUT_MS}"
                    );
                };
                let results = host.collect(targets, timeout_ms).await?;
                if let Some(nested_memory) = nested_memory {
                    let dirs: Vec<std::path::PathBuf> = results
                        .iter()
                        .filter(|result| result.settled)
                        .filter_map(|result| result.session_dir.as_deref())
                        .map(std::path::PathBuf::from)
                        .collect();
                    if !dirs.is_empty() {
                        let _ = tokio::task::spawn_blocking(move || {
                            for dir in dirs {
                                nested_memory.note_worker_session_dir(&dir);
                            }
                        })
                        .await;
                    }
                }
                Ok(json!({ "results": results }))
            })
        }),
    );
}

fn register_rename(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.rename",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                const OPERATION: &str = "rlm.rename";
                let data = &payload.data;
                // The name follows the spawn rules exactly (TS
                // `createRlmRenameHostHandler` reuses the spawn
                // normalizer); absent or non-string names read as the
                // TS "must be a string" error.
                let Some(name) = normalize_requested_rlm_subagent_session_name(
                    data.get("name").and_then(Value::as_str),
                    OPERATION,
                )?
                else {
                    anyhow::bail!("rlm.rename name must be a string");
                };
                assert_direct_agent_message_target(&name)?;
                let session_id = match data.get("session_id") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(raw)) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            anyhow::bail!("rlm.rename session_id must be a non-empty string");
                        }
                        Some(trimmed.to_string())
                    }
                    Some(_) => anyhow::bail!("rlm.rename session_id must be a non-empty string"),
                };
                let name = host.rename(name, session_id).await?;
                Ok(json!({ "name": name }))
            })
        }),
    );
}

fn register_session_messages(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    #[derive(serde::Deserialize)]
    struct Request {
        start: i64,
        limit: u64,
        roles: Vec<String>,
    }
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.session.messages",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let request: Request = serde_json::from_value(payload.data.clone())
                    .map_err(|error| anyhow::anyhow!("rlm.session.messages is invalid: {error}"))?;
                host.session_messages(request.start, request.limit, request.roles)
                    .await
            })
        }),
    );
}

/// Present-but-non-string kwargs fail like the TS normalizers do.
fn optional_string_kwarg<'a>(
    kwargs: &'a Map<String, Value>,
    key: &str,
    operation: &str,
) -> anyhow::Result<Option<&'a str>> {
    match kwargs.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => anyhow::bail!("{operation} {key} must be a string"),
    }
}

fn reject_unsupported_kwargs(
    kwargs: &Map<String, Value>,
    operation: &str,
    supported: &[&str],
) -> anyhow::Result<()> {
    let mut unsupported: Vec<&str> = kwargs
        .keys()
        .map(String::as_str)
        .filter(|key| !supported.contains(key))
        .collect();
    if unsupported.is_empty() {
        return Ok(());
    }
    unsupported.sort_unstable();
    anyhow::bail!("Unsupported {operation} kwargs: {}", unsupported.join(", "));
}

#[cfg(test)]
mod tests;
