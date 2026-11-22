//! Supervisor-backed RLM child sessions: the daemon's [`RlmSubagentHost`]
//! seam. `rlm.spawn`/`rlm.create_session` create real daemon sessions and
//! keep the parent-side roster the kernel reads. Unlike TS, each child runs
//! in its own supervised worker process; the kernel surface stays TS parity.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use pa_core::kernel::rlm_runtime::create_default_rlm_subagent_session_name;
pub use pa_core::session_engine::rlm_host::DEFAULT_RLM_MAX_DEPTH;
use pa_core::session_engine::rlm_host::{
    RlmChildResult,
    RlmCreateSessionHandle,
    RlmCreateSessionRequest,
    RlmDeleteSubagentResult,
    RlmHostFuture,
    RlmInterruptSubagentResult,
    RlmSpawnHandle,
    RlmSpawnRequest,
    RlmSubagentActivity,
    RlmSubagentEntry,
    RlmSubagentHost,
    rlm_child_session_dir,
    rlm_depth_limit_error,
    spawn_name_unavailable_error,
};
use pa_core::session_engine::rlm_in_process::{
    ANSWER_TEXT_MAX_CHARS,
    cap_text,
    compact_rlm_text,
    rlm_child_label,
};
use pa_core::session_engine::rlm_notices::{
    RlmChildTerminalNotice,
    create_rlm_child_failure_message_with,
    create_rlm_child_terminal_notice_with,
};
use pa_core::session_engine::rlm_stop::StopMarker;
use pa_core::session_engine::rlm_usage::{RlmChildUsageReport, RlmChildUsageSink};
use pa_types::daemon::{DaemonCommand, DaemonSessionLifecycle, PromptInput};
use pa_types::session::CustomMessage;
use pa_types::sync::MutexExt;
use retirement::Retirement;
use run_state::{RunEvent, RunState, RunVerdict};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::rlm_child_model::resolve_child_model;
use crate::supervisor_link::SupervisorLink;
use crate::util::now_ms;

/// Close reasons: `Killed` — jobs cancel, the session file archives;
/// `Shutdown` — the resume entry survives, so a later scheduled wake can
/// fire the jobs; `Replaced` — cron jobs survive, RLM heartbeats cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildCloseReason {
    Killed,
    Shutdown,
    Replaced,
}

impl ChildCloseReason {
    /// The `rlmCloseReason` rest marker routed to the child worker; the
    /// plain client kill carries none and stays `Killed`.
    fn wire_marker(self) -> Option<&'static str> {
        match self {
            Self::Killed => None,
            Self::Shutdown => Some("shutdown"),
            Self::Replaced => Some("replaced"),
        }
    }
}

/// How long a detached child prompt waits for its spawning parent turn
/// before prompting anyway; a stuck turn must not orphan the child's task.
const TURN_DONE_WAIT_SECS: u64 = 60;

/// Grace between the first idle observation and the settle decision.
const WATCH_SETTLE_GRACE_MS: u64 = 250;
const CREATE_TIMEOUT_MS: u64 = 120_000;
const PROMPT_TIMEOUT_MS: u64 = 30_000;
const STATE_TIMEOUT_MS: u64 = 30_000;
/// The parent's wait for a child kill: the supervisor answers a kill only after its
/// forward, the stop's shutdown route and the stop escalation, so a shorter wait reports
/// a kill that is still landing as failed.
const KILL_TIMEOUT_MS: u64 = crate::supervisor::KILL_ROUTE_BUDGET_MS + 5_000;
const _: () = assert!(KILL_TIMEOUT_MS > crate::supervisor::KILL_ROUTE_BUDGET_MS);
/// The `abort` rest marker `rlm.interrupt_subagent` routes to a child
/// worker: abort only the in-flight run and answer `{ "interrupted": bool }`.
pub(crate) const INTERRUPT_RUN_MARKER: &str = "interruptRun";
/// The `abort` rest marker a sweeping Stop routes to a child worker while
/// `resumeAfterStop` is on: the child refuses agent messages from anyone
/// but its parent (whose own check admitted the resume) until resumed.
pub(crate) const STOPPED_BY_USER_MARKER: &str = "stoppedByUser";
/// Budget for one session rename over the supervisor route (TS uses 30s).
const RENAME_TIMEOUT_MS: u64 = 30_000;
/// Grace over a collect budget passed to the worker `wait_for_idle`.
const IDLE_WAIT_GRACE_MS: u64 = 5_000;
const NOTICE_DELIVERY_TIMEOUT_MS: u64 = 30_000;
/// Prompts longer than this are not mirrored into create runtime metadata.
const RUNTIME_METADATA_PROMPT_MAX: usize = 4096;
/// One wait slice of the settle watcher; longer runs re-slice.
const WATCH_WAIT_SLICE_MS: u64 = 60_000;
const WATCH_POLL_INTERVAL_MS: u64 = 2_000;
/// Failed worker polls before settling an unreachable child as errored;
/// roster reads never run their own worker recovery.
const WATCH_MAX_UNREACHABLE_POLLS: u32 = 150;

/// How long a follow-up usage watcher waits for the child's turn to start
/// before retiring; an unpicked delivery attributes nothing.
const FOLLOWUP_START_GRACE_MS: u64 = 30_000;
const FOLLOWUP_START_POLL_MS: u64 = 2_000;
#[derive(Debug, Clone, Default)]
pub struct ParentIdentity {
    pub rlm_depth: u32,
    pub rlm_max_depth: u32,
    /// Parent model selector (`provider/id`); children inherit it.
    pub model: Option<String>,
    pub cwd: Option<String>,
    /// Persisted parent session id (keys the session-artifacts tree).
    pub session_id: Option<String>,
    pub session_file: Option<String>,
    /// The parent's create-time thinking flag: children inherit it only when the parent engine
    /// registered no live source ([`SupervisorChildSessions::set_parent_thinking_source`]).
    pub thinking: Option<String>,
    /// Verification seam: create children with a scripted engine file.
    pub child_script: Option<String>,
    /// The parent's `--sandbox` override (wire name): every child is created
    /// under it, so `rlm.spawn` cannot step outside the run's sandbox.
    pub sandbox: Option<String>,
    /// The parent's resource exclusions (`--no-context-files`,
    /// `--no-skills`, `--no-prompt-templates`): every child is created with
    /// them, the way TS children inherit the parent's session config, so a
    /// run without AGENTS.md/CLAUDE.md files never grows them in a child.
    pub resource_exclusions: pa_types::daemon::SessionResourceExclusions,
}

impl ParentIdentity {
    #[must_use]
    pub fn with_default_depth() -> Self {
        Self {
            rlm_max_depth: DEFAULT_RLM_MAX_DEPTH,
            ..Default::default()
        }
    }
}

/// One child's family-addressing identity, snapshotted without a worker
/// refresh; only the agent-message family view reads children through this shape.
#[derive(Debug, Clone)]
pub struct RlmChildIdentity {
    pub rlm_child_id: String,
    pub active_session_id: String,
    pub session_id: Option<String>,
    pub session_name: String,
}

/// One child's terminal verdict beside the selectors a roster row can
/// carry for it (a reseeded record's live id is its durable id): the
/// family roster's child `lifecycle` join.
#[derive(Debug, Clone)]
pub(crate) struct RlmChildVerdict {
    pub(crate) active_session_id: String,
    pub(crate) session_id: Option<String>,
    /// `done` | `error` | `cancelled`; `None` while the task runs.
    pub(crate) settled_status: Option<&'static str>,
}

/// The selector that reaches a child whether or not its worker is
/// resident: the persisted session id (the session-file stem the
/// supervisor's ledger wake resolves), else the RLM child id. The
/// spawn-time live id stops resolving once the worker passivates.
pub(crate) fn durable_child_selector(session_id: Option<&str>, rlm_child_id: &str) -> String {
    session_id.unwrap_or(rlm_child_id).to_string()
}

/// Peer rows can contain pushed snapshots or older supervisor pulls.
/// At equal embedded counters retain a direct observation conservatively;
/// a greater counter refreshes either source normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ChildObservationSource {
    Roster,
    Direct,
}

#[derive(Debug)]
struct ChildObservation {
    request_order: u64,
    worker_instance_id: Option<String>,
    sequence: Option<u64>,
    source: ChildObservationSource,
}

/// One tracked child session.
#[derive(Debug)]
struct ChildRecord {
    rlm_child_id: String,
    session_name: String,
    active_session_id: String,
    session_id: Option<String>,
    session_dir: String,
    model: String,
    label: String,
    started_at_ms: u64,
    run: RunState,
    answer_preview: Option<String>,
    /// The full final-answer text (bounded by
    /// [`ANSWER_TEXT_MAX_CHARS`]), the collect envelope's binding lane:
    /// a consumer that extracts outputs (the factory's ports) needs the
    /// whole fenced JSON, while the roster rows keep the compact preview.
    answer_text: Option<String>,
    answer_captured: bool,
    /// A child agent message arrived since its task was admitted; the
    /// no-reply terminal notice is withheld once set.
    replied_since_task: bool,
    /// `rlm.interrupt_subagent` aborted a run while the task was still
    /// unsettled (TS `RlmChildRun.interrupted`): the parent asked for the
    /// stop, so the no-reply terminal notice is withheld.
    interrupted: bool,
    /// The latest progress note the parent observed on the child's live
    /// summary (the supervisor roster join, a refresh's `get_state`); a
    /// settled row keeps it — the child clears its own note at its run
    /// boundaries, so only what a read saw survives one.
    progress_note: Option<String>,
    /// The child's tool-call count as last observed live; `None` until a
    /// read saw one (the wire omits a zero count, TS parity).
    tool_use_count: Option<u64>,
    /// The child's `subagent_tokens`, captured with the settle's answer.
    subagent_tokens: Option<u64>,
    /// Freshness of the last live summary, shared by roster and direct reads.
    live_observation: Option<ChildObservation>,
    /// Direct reads establish process generations in capture order.
    direct_observation: Arc<Mutex<()>>,
    /// The terminal notice was claimed: exactly one of the settle watcher,
    /// the delete path, or a late natural settle delivers it.
    notice_delivered: bool,
    /// A factory state's child: the factory reads its settle through
    /// collect, so no terminal notice reaches the parent conversation.
    factory: bool,
    /// The task prompt was admitted; never settle a pre-prompt child (it
    /// is idle with an empty queue by construction).
    prompt_admitted: bool,
    /// A restarted parent relisted this child with a run that never
    /// finished and did not adopt it (its worker was gone, or it reached
    /// the adoption cap): it will never settle, so a re-spawn under its id
    /// is refused as lost instead of adopting it.
    lost_at_restart: bool,
    /// The child's return edge is already on the parent's semantic-edge
    /// ledger. The watcher's settle tail and a settled child's delete
    /// (`finish_retirement`, which discards the ephemeral child dir the
    /// return read needs) both record the return, and `record_child_returned`
    /// is not idempotent: the first to claim this reads the child ledger and
    /// records; the other skips. Reset when a grace re-clear sends the run
    /// back to running, so a re-settle records its new return.
    return_recorded: bool,
    /// The delete or close of this child, kept apart from `run` so a live run
    /// is never faked settled during a delete's kill.
    retirement: Retirement,
    /// The final unregister acknowledged completion; retries must not repeat it.
    usage_registration_forgotten: bool,
    /// The child's durable session file: the usage walk's source.
    session_file: Option<String>,
    /// Rows of [`ChildRecord::session_file`] already folded into the
    /// parent's attribution rows. The walk resumes here, so repeated
    /// observation never double-bills a child. `None` on a reseeded row:
    /// nothing has been observed since the reseed, and the first delivery
    /// primes the cursor at the file's tail.
    attributed_rows: Option<usize>,
    /// Frozen before delivery: cancellation and retries keep the same row identities.
    pending_usage_report: Option<(RlmChildUsageReport, usize)>,
    /// A follow-up usage watcher is live for this retained child
    /// (delayed agent messaging after the task run settled).
    usage_watch_live: bool,
    /// A delivery arrived while the follow-up watcher was live: it re-arms
    /// at its settle instead of stacking a second watcher.
    usage_rearm: bool,
    /// Serializes usage emissions for this child without holding the record lock across them.
    emit_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    last_emitted_status: Option<&'static str>,
    /// Serializes parent-directed rename and delete for this child.
    rename_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// The git worktree the child runs in (`isolation="worktree"`): its
    /// notices name it, and the delete removes it when it holds no work.
    worktree: Option<pa_core::worktree::Worktree>,
    /// What sweeping Stops left on the child ([`StopMarker`]), mirrored
    /// to its display file so a restarted parent relists it.
    stop: StopMarker,
}

impl ChildRecord {
    /// What the child's terminal notice reports beyond its outcome: the
    /// run's wall time and its worktree.
    fn notice_extras(&self) -> pa_core::session_engine::rlm_notices::RlmChildNoticeExtras {
        pa_core::session_engine::rlm_notices::RlmChildNoticeExtras {
            subagent_tokens: self.subagent_tokens,
            tool_uses: self.tool_use_count,
            duration_ms: Some(now_ms().saturating_sub(self.started_at_ms)),
            worktree: self.worktree.clone(),
        }
    }

    fn snapshot_value(&self) -> Value {
        let mut snapshot = json!({
            "id": self.rlm_child_id,
            "activeSessionId": self.active_session_id,
            "sessionName": self.session_name,
            "label": self.label,
            "status": self.run.status(),
            "durationMs": now_ms().saturating_sub(self.started_at_ms),
            "sessionDir": self.session_dir,
        });
        if !self.model.is_empty() {
            snapshot["model"] = json!(self.model);
        }
        if let Some(answer) = &self.answer_preview {
            snapshot["answerPreview"] = json!(answer);
        }
        if let Some(error) = self.run.error() {
            snapshot["error"] = json!(error);
        }
        snapshot
    }

    /// Kernel-roster status: `running` | `completed` | `error` |
    /// `cancelled` (TS keeps a cancelled run's status verbatim in the
    /// registry row).
    fn roster_status(&self) -> &'static str {
        match self.run.verdict() {
            None => "running",
            Some(RunVerdict::Done) => "completed",
            Some(RunVerdict::Error(_)) => "error",
            Some(RunVerdict::Cancelled(_)) => "cancelled",
        }
    }

    fn matches(&self, target: &str) -> bool {
        self.matches_id(target) || self.session_name == target
    }

    /// The id selectors (the rename target resolution): every field a
    /// child handle or full session id can carry — never the name.
    fn matches_id(&self, target: &str) -> bool {
        self.rlm_child_id == target
            || self.active_session_id == target
            || self.session_id.as_deref() == Some(target)
    }
}

/// Whether any record's settle funnel has not fired yet.
async fn any_unsettled(children: &[Arc<Mutex<ChildRecord>>]) -> bool {
    for record in children {
        if !record.lock().await.run.funnel_fired() {
            return true;
        }
    }
    false
}

/// A deleted child's retained identity (TS `_deletedRlmChildRuns`
/// tombstone, #2388): the delete receipt promised a collectable cancelled
/// envelope, and only the fields that envelope reads survive the registry
/// removal, so a long-lived parent's deletions stay bounded (TS keeps the
/// label and the last progress note for the same reason).
#[derive(Debug, Clone)]
struct DeletedChild {
    rlm_child_id: String,
    active_session_id: String,
    session_id: Option<String>,
    session_name: String,
    session_dir: String,
    started_at_ms: u64,
    /// The roster status the row carried at its delete (the idempotent
    /// re-delete receipt reports it verbatim, so a repeated retire reads
    /// the same verdict as the first).
    status: &'static str,
    answer_preview: Option<String>,
    /// The envelope's error: the child's own terminal error when one was
    /// recorded, else the delete reason.
    error: String,
}

impl DeletedChild {
    /// The registry identity stands in for the session selectors a
    /// mid-teardown run still answered to (no session object is left).
    fn matches(&self, target: &str) -> bool {
        self.rlm_child_id == target
            || self.active_session_id == target
            || self.session_name == target
            || self.session_id.as_deref() == Some(target)
    }
}

/// RAII release of a spawn-name reservation: the name frees on settle,
/// failure, and cancellation of the admission future alike.
struct SpawnNameReservationGuard {
    inner: std::sync::Arc<SupervisorChildSessionsInner>,
    name: String,
}

impl Drop for SpawnNameReservationGuard {
    fn drop(&mut self) {
        self.inner.release_spawn_name(&self.name);
    }
}

/// RLM children as supervisor-managed daemon sessions. A cheap shared handle:
/// the daemon hands the same children registry to every kernel handler call.
pub struct SupervisorChildSessions {
    inner: Arc<SupervisorChildSessionsInner>,
}

/// The `delete_subagent` completion hook (context-tree cache
/// invalidation): once per completed delete with the deleted child's id.
pub type DeleteNotifier = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) type ChildUpdateSink = std::sync::Arc<dyn Fn(Value) + Send + Sync>;

/// The parent engine's live requested thinking level.
pub(crate) type ThinkingSource = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The parent worker's turn state as the detached child prompt tasks read it.
#[derive(Debug, Clone, Copy, Default)]
struct ParentTurn {
    completed: u64,
    running: bool,
}

struct SupervisorChildSessionsInner {
    link: Arc<SupervisorLink>,
    agent_dir: PathBuf,
    parent_active_session_id: String,
    /// The worker's supervisor token: the roster read that joins the
    /// children's live summaries authenticates with it.
    worker_token: String,
    /// Request-start order for independent roster and child-state connections.
    observation_requests: std::sync::atomic::AtomicU64,
    /// The parent session's live name (the worker's summary, the TS
    /// `sessionName` of every spawn row's `from` endpoint): `None` until
    /// the worker publishes a summary, and refreshed by every rename.
    parent_session_name: std::sync::Mutex<Option<String>>,
    // Std mutex: the identity lock is only a data swap, never held across
    // an await, so sync engine paths can set it without a runtime `block_on`.
    identity: std::sync::Mutex<ParentIdentity>,
    children: Mutex<Vec<Arc<Mutex<ChildRecord>>>>,
    /// The temp dirs made for children of a parent with no persistent artifacts dir (by child
    /// id): nothing else owns them, so the registry removes each when its child leaves the
    /// registry (delete or close), and the rest when the registry itself goes.
    ephemeral_child_dirs: std::sync::Mutex<std::collections::HashMap<String, PathBuf>>,
    /// Confirmed-dead children whose final usage remains owed. Not roster or slot owners.
    retired_usage: std::sync::Mutex<Vec<Arc<Mutex<ChildRecord>>>>,
    /// Spawn-name reservations held until admission is durable, so
    /// parallel same-name spawns cannot both admit (default names never reserve).
    pending_spawn_names: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Caller-picked child ids whose admission runs (`child_id_reservation`).
    pending_child_ids: child_id_reservation::PendingChildIds,
    /// Delete-receipt tombstones: a deleted child's identity stays behind
    /// the registry so `collect` answers a just-deleted selector.
    deleted_children: std::sync::Mutex<std::collections::HashMap<String, DeletedChild>>,
    /// The parent worker's turn boundary: prompt tasks spawned mid-turn wait for that turn to
    /// complete (the continuation is in flight before the child's first model turn).
    parent_turn: tokio::sync::watch::Sender<ParentTurn>,
    /// The parent engine's child-settle hook (goal continuation resume).
    settle_hook: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// The parent engine's live requested thinking level, read at each spawn: a child that names
    /// no level inherits the level the parent runs with now, not its create flag.
    parent_thinking: std::sync::Mutex<Option<ThinkingSource>>,
    /// Whether any tracked child run is unsettled (the `any_running`
    /// verdict, re-read at every registry change): a sync read for the
    /// worker's session summary, and a change feed the worker turns into
    /// roster pushes.
    running: tokio::sync::watch::Sender<bool>,
    /// The quiescence barrier's wake (TS `waitForRlmQuiescence`,
    /// agent-session.ts): `notify_waiters` fires once per settled child
    /// run - every settle site funnels through the settle hook below -
    /// and once per close walk, so a barrier parked behind descendant
    /// work re-reads the registry when the descendants settle.
    settle_notify: tokio::sync::Notify,
    /// The model-allowlist refusal telemetry: `spawn`/`create_session`
    /// refusals emit through the engine's shared lazily-built client.
    model_refusal_telemetry: std::sync::Arc<crate::model_allowlist::ModelRefusalTelemetry>,
    /// The engine's child-usage attribution producer; it owns the target
    /// row and the durable append.
    usage_sink: std::sync::Mutex<Option<std::sync::Arc<dyn RlmChildUsageSink>>>,
    /// The delete notification hook: a deleted child must leave the cached
    /// `/context` children immediately, not wait for the next refresh.
    delete_notifier: std::sync::Mutex<Option<DeleteNotifier>>,
    child_update_sink: std::sync::Mutex<Option<ChildUpdateSink>>,
    /// The parent session's semantic-edge recorder (wired once the session
    /// engine is built; the settle watcher records a returned child's last
    /// committed request into it). `None` until the build or for sessions
    /// without a semantic identity.
    semantic_edges: std::sync::Mutex<
        Option<std::sync::Arc<pa_core::session_engine::semantic_edges::SemanticEdgeRecorder>>,
    >,
    /// The parent worker's side of the resume-after-Stop check.
    resume_gate: std::sync::Mutex<Option<Arc<dyn resume_gate::ResumeGate>>>,
}

impl Clone for SupervisorChildSessions {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl SupervisorChildSessions {
    /// Children registry bound to one parent session worker. The worker's
    /// supervisor token is known at construction (the daemon hands the same
    /// config to the message controllers) and rides the registry from the
    /// start: a roster read that joins the children's live summaries
    /// authenticates with it.
    pub fn new(
        link: Arc<SupervisorLink>,
        agent_dir: PathBuf,
        parent_active_session_id: String,
        model_refusal_telemetry: std::sync::Arc<crate::model_allowlist::ModelRefusalTelemetry>,
        worker_token: String,
    ) -> Self {
        Self {
            inner: Arc::new(SupervisorChildSessionsInner {
                link,
                agent_dir,
                parent_active_session_id,
                worker_token,
                observation_requests: std::sync::atomic::AtomicU64::new(0),
                parent_session_name: std::sync::Mutex::new(None),
                identity: std::sync::Mutex::new(ParentIdentity::with_default_depth()),
                children: Mutex::new(Vec::new()),
                ephemeral_child_dirs: std::sync::Mutex::new(std::collections::HashMap::new()),
                retired_usage: std::sync::Mutex::new(Vec::new()),
                pending_spawn_names: std::sync::Mutex::new(std::collections::HashSet::new()),
                pending_child_ids: std::sync::Mutex::new(std::collections::HashMap::new()),
                deleted_children: std::sync::Mutex::new(std::collections::HashMap::new()),
                parent_turn: tokio::sync::watch::Sender::new(ParentTurn::default()),
                settle_hook: std::sync::Mutex::new(None),
                parent_thinking: std::sync::Mutex::new(None),
                running: tokio::sync::watch::Sender::new(false),
                settle_notify: tokio::sync::Notify::new(),
                model_refusal_telemetry,
                usage_sink: std::sync::Mutex::new(None),
                delete_notifier: std::sync::Mutex::new(None),
                child_update_sink: std::sync::Mutex::new(None),
                semantic_edges: std::sync::Mutex::new(None),
                resume_gate: std::sync::Mutex::new(None),
            }),
        }
    }

    /// The ephemeral child dirs the registry still tracks.
    #[cfg(test)]
    pub(crate) fn ephemeral_child_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .inner
            .ephemeral_child_dirs
            .lock_or_recover()
            .values()
            .cloned()
            .collect();
        dirs.sort();
        dirs
    }

    /// Wire the delete notification hook (context-tree cache invalidation).
    pub fn set_delete_notifier(&self, notifier: DeleteNotifier) {
        *self.inner.delete_notifier.lock_or_recover() = Some(notifier);
    }

    pub(crate) fn set_child_update_sink(&self, sink: ChildUpdateSink) {
        *self
            .inner
            .child_update_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    /// The worker started a parent turn: spawns admitted from here on hold
    /// their task prompt until the turn completes.
    pub fn notify_turn_started(&self) {
        self.inner
            .parent_turn
            .send_modify(|turn| turn.running = true);
    }

    /// The worker saw the parent's turn end: release prompt tasks waiting
    /// on the boundary (called once per `EngineEvent::Done`).
    pub fn notify_turn_done(&self) {
        self.inner.parent_turn.send_modify(|turn| {
            turn.completed += 1;
            turn.running = false;
        });
    }

    /// Register the child-settle hook: fired once per settled child run
    /// so an owed goal continuation re-evaluates.
    pub fn set_settle_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.inner.settle_hook.lock_or_recover() = Some(hook);
    }

    /// Register the parent engine's live thinking-level read (see `parent_thinking`).
    pub(crate) fn set_parent_thinking_source(&self, source: ThinkingSource) {
        *self.inner.parent_thinking.lock_or_recover() = Some(source);
    }

    /// Wire the engine's child-usage attribution producer.
    pub fn set_usage_sink(&self, sink: Arc<dyn RlmChildUsageSink>) {
        *self.inner.usage_sink.lock_or_recover() = Some(sink);
    }

    /// Wire the parent session's semantic-edge recorder (the per-build
    /// handoff beside the usage sink): the settle watcher records a
    /// returned child's last committed request into it.
    pub fn set_semantic_edges(
        &self,
        recorder: Option<
            std::sync::Arc<pa_core::session_engine::semantic_edges::SemanticEdgeRecorder>,
        >,
    ) {
        *self.inner.semantic_edges.lock_or_recover() = recorder;
    }

    /// Whether a spawn-name reservation currently holds `name` (the TS
    /// test peeks `_pendingRlmSubagentSessionNames`; the reservation must
    /// span the whole admission and release at its settle).
    #[cfg(test)]
    pub fn spawn_name_reserved(&self, name: &str) -> bool {
        self.inner
            .pending_spawn_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(name)
    }

    /// The barrier's wake permit (semantics on the `settle_notify` field).
    pub(crate) fn settle_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.inner.settle_notify.notified()
    }

    /// Whether any tracked child run is still unsettled (one whose settle funnel has
    /// not fired).
    pub async fn any_running(&self) -> bool {
        self.inner.any_running().await
    }

    /// The last [`Self::any_running`] verdict, without awaiting the
    /// registry: the session summary counts this session as working
    /// while any of its children still runs.
    #[must_use]
    pub fn has_running_children(&self) -> bool {
        *self.inner.running.borrow()
    }

    /// A feed that changes whenever [`Self::has_running_children`] flips.
    #[must_use]
    pub fn subscribe_running(&self) -> tokio::sync::watch::Receiver<bool> {
        self.inner.running.subscribe()
    }

    /// Close every tracked child session with the parent (TS
    /// `closeChildSessions`): a plain stop, not a delete; no terminal notice.
    ///
    /// # Errors
    ///
    /// Returns the first close failure after walking every child (kept tracked for retry).
    pub async fn close_children(&self, reason: ChildCloseReason) -> Result<()> {
        self.inner.close_children_inner(reason).await
    }

    /// Replace the parent identity (set once the worker session exists).
    pub fn set_identity(&self, identity: ParentIdentity) {
        *self.inner.identity.lock_or_recover() = identity;
    }

    /// The parent session moved (`/cwd`, upstream #2528): children spawned
    /// from now on start in `cwd`; running ones keep theirs.
    pub fn set_identity_cwd(&self, cwd: &str) {
        self.inner.identity.lock_or_recover().cwd = Some(cwd.to_string());
    }

    /// Replace the parent session's live name (the worker's summary — the
    /// `sessionName` of the spawn kickoff's `from` endpoint); `None` when
    /// the summary carries none.
    ///
    /// # Panics
    ///
    /// Panics when the name mutex is poisoned (a holder panicked while
    /// holding the lock).
    pub fn set_parent_session_name(&self, name: Option<String>) {
        *self
            .inner
            .parent_session_name
            .lock()
            .expect("parent session name lock") = name;
    }

    /// Rebuild the children registry from the spawn ledger (a restarted
    /// parent lists its ledger children again).
    pub async fn reseed_from_ledger(&self) {
        SupervisorChildSessionsInner::reseed_from_ledger(&self.inner).await;
    }

    /// The inherited RLM depth bound (TS `getRlmMaxDepthStatus().maxDepth`
    /// before any chat override).
    #[must_use]
    pub fn rlm_max_depth(&self) -> u32 {
        self.inner.identity.lock_or_recover().rlm_max_depth
    }

    /// Test-only read of the level a child that names none inherits (for the regression test).
    #[cfg(test)]
    pub(crate) fn inherited_thinking(&self) -> Option<String> {
        let identity = self.inner.identity.lock_or_recover().clone();
        self.inner.inherited_thinking(&identity)
    }

    /// Test-only read of the identity's model selector (for the regression test).
    #[cfg(test)]
    pub(crate) fn parent_model(&self) -> Option<String> {
        self.inner
            .identity
            .lock()
            .expect("identity lock")
            .model
            .clone()
    }

    /// Wire snapshots of the tracked children (TS
    /// `RlmChildAgentSnapshot`, the `get_rlm_children` response and the
    /// context-tree children): the child id, its live identity, label,
    /// run status, elapsed duration, answer preview, and session dir.
    /// `parent_id` (the parent's own RLM node id) is overlaid by the
    /// worker, which owns that identity.
    pub async fn child_snapshots(&self) -> Vec<Value> {
        let children = self.inner.children.lock().await;
        let mut snapshots = Vec::new();
        for record in children.iter() {
            let record = record.lock().await;
            snapshots.push(record.snapshot_value());
        }
        snapshots
    }

    /// Registry snapshot for the `agent_message` family view: no
    /// per-child worker refresh, so addressing never blocks.
    pub async fn child_identities(&self) -> Vec<RlmChildIdentity> {
        let children = self.inner.children.lock().await;
        let mut identities = Vec::with_capacity(children.len());
        for record in children.iter() {
            let record = record.lock().await;
            identities.push(RlmChildIdentity {
                rlm_child_id: record.rlm_child_id.clone(),
                active_session_id: record.active_session_id.clone(),
                session_id: record.session_id.clone(),
                session_name: record.session_name.clone(),
            });
        }
        identities
    }

    /// Registry snapshot for the family roster: each child's verdict, no
    /// per-child worker refresh.
    pub(crate) async fn child_verdicts(&self) -> Vec<RlmChildVerdict> {
        let children = self.inner.children.lock().await;
        let mut verdicts = Vec::with_capacity(children.len());
        for record in children.iter() {
            let record = record.lock().await;
            verdicts.push(RlmChildVerdict {
                active_session_id: record.active_session_id.clone(),
                session_id: record.session_id.clone(),
                settled_status: (!record.run.is_running()).then(|| record.run.status()),
            });
        }
        verdicts
    }

    /// Re-arm usage observation for a child after an agent message was
    /// delivered to it; no-op for non-children or already-observed targets.
    pub async fn observe_child_usage(&self, target: &str) {
        let Some(record) = self.inner.find_record(target).await else {
            return;
        };
        SupervisorChildSessionsInner::arm_usage_watch(&self.inner, &record).await;
    }

    /// Record that this child replied since its task was admitted; the
    /// settle watcher reads the flag before a no-reply notice.
    pub async fn mark_replied(&self, child_active_session_id: &str) {
        let children = self.inner.children.lock().await;
        for record in children.iter() {
            let mut record = record.lock().await;
            if record.active_session_id == child_active_session_id {
                record.replied_since_task = true;
                return;
            }
        }
    }

    /// Test seam: settle a pushed child record (the gate tests need a settled-only
    /// registry).
    #[cfg(test)]
    pub(crate) async fn settle_test_child(&self, child_active_session_id: &str) {
        let children = self.inner.children.lock().await.clone();
        for record in children {
            let matched = {
                let mut record = record.lock().await;
                let matched = record.active_session_id == child_active_session_id;
                if matched {
                    record.run.apply(RunEvent::IdleRead {
                        final_turn_error: None,
                    });
                }
                matched
            };
            if matched {
                // The settle funnel marks the run settled and fires the hook
                // that releases the goal continuation, as a real settle does.
                self.inner.fire_settle_hook(&record).await;
            }
        }
    }

    /// Push a child that already settled (test-only): the capture-recovery
    /// regression — a settle that raced the admission-to-run hand-off left
    /// the record settled with no captured answer, and the answer must
    /// re-capture on the next refresh/collect read.
    #[cfg(test)]
    pub(crate) async fn push_test_settled_child(
        &self,
        identity: RlmChildIdentity,
        answer_preview: Option<String>,
    ) {
        self.inner
            .children
            .lock()
            .await
            .push(Arc::new(Mutex::new(ChildRecord {
                rlm_child_id: identity.rlm_child_id,
                session_name: identity.session_name,
                active_session_id: identity.active_session_id,
                session_id: identity.session_id.clone(),
                session_dir: String::new(),
                model: String::new(),
                label: String::new(),
                started_at_ms: 0,
                // Pushed with its settle funnel fired: the quiescence
                // predicate reads it, so a seam-pushed settled record must
                // not count as running.
                run: RunState::reseeded(RunVerdict::Done),
                answer_captured: answer_preview.is_some(),
                answer_preview,
                replied_since_task: false,
                interrupted: false,
                progress_note: None,
                tool_use_count: None,
                subagent_tokens: None,
                live_observation: None,
                direct_observation: Arc::new(Mutex::new(())),
                notice_delivered: false,
                factory: false,
                prompt_admitted: true,
                retirement: Retirement::live(),
                lost_at_restart: false,
                return_recorded: false,
                session_file: None,
                attributed_rows: Some(0),
                usage_watch_live: false,
                usage_rearm: false,
                emit_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                usage_registration_forgotten: false,
                pending_usage_report: None,
                last_emitted_status: None,
                answer_text: None,
                worktree: None,
                stop: StopMarker::default(),
            })));
    }

    /// Test seam: admit one child record without the supervisor round trip
    /// (the controller tests exercise the family join on registry state).
    #[cfg(test)]
    pub(crate) async fn push_test_child(&self, identity: RlmChildIdentity) {
        self.inner
            .children
            .lock()
            .await
            .push(Arc::new(Mutex::new(ChildRecord {
                rlm_child_id: identity.rlm_child_id,
                session_name: identity.session_name,
                active_session_id: identity.active_session_id,
                session_id: identity.session_id,
                session_dir: String::new(),
                model: String::new(),
                label: String::new(),
                started_at_ms: 0,
                run: RunState::running(),
                answer_preview: None,
                answer_text: None,
                answer_captured: false,
                replied_since_task: false,
                interrupted: false,
                progress_note: None,
                tool_use_count: None,
                subagent_tokens: None,
                live_observation: None,
                direct_observation: Arc::new(Mutex::new(())),
                notice_delivered: false,
                factory: false,
                prompt_admitted: true,
                lost_at_restart: false,
                return_recorded: false,
                retirement: Retirement::live(),
                usage_registration_forgotten: false,
                session_file: None,
                attributed_rows: Some(0),
                pending_usage_report: None,
                usage_watch_live: false,
                usage_rearm: false,
                emit_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                last_emitted_status: None,
                rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                worktree: None,
                stop: StopMarker::default(),
            })));
    }

    /// Set only the inherited model selector (the engine resolves its
    /// model when it builds the session).
    pub fn set_model(&self, model: String) {
        self.inner.identity.lock_or_recover().model = Some(model);
    }

    /// Set the session's RLM depth bound: the registry is the bound every
    /// spawn checks, so children respect it immediately.
    pub fn set_rlm_max_depth(&self, max_depth: u32) {
        self.inner.identity.lock_or_recover().rlm_max_depth = max_depth;
    }

    /// The name of this session's `agent="fork"` child whose live session is
    /// `active_session_id`, as this registry names it: the label a bubbled
    /// question carries (`ask_parent_confirmation`). `None` for a session
    /// that is not a child here, or a child that is not a fork (its session
    /// file carries no fork inheritance).
    pub(crate) async fn fork_child_name(&self, active_session_id: &str) -> Option<String> {
        let mut found = None;
        for record in self.inner.children.lock().await.iter() {
            let record = record.lock().await;
            if record.active_session_id == active_session_id {
                found = Some((record.session_name.clone(), record.session_file.clone()?));
                break;
            }
        }
        let (name, file) = found?;
        tokio::task::spawn_blocking(move || {
            pa_core::session_engine::rlm_fork::fork_inheritance_in_session_file(Path::new(&file))
        })
        .await
        .ok()
        .flatten()
        .map(|_| name)
    }

    /// Cancel one live child run: abort the worker's in-flight turn and
    /// claim the terminal notice. `false` for an unknown or settled id.
    pub async fn cancel_child_run(&self, child_id: &str) -> bool {
        self.inner.cancel_child_run(child_id).await
    }

    /// Delete one inactive child by id: `"running"` while work is in flight,
    /// `"deleted"` once torn down, `"not_found"` for an unknown id.
    ///
    /// # Errors
    ///
    /// Returns an error when the child teardown fails (the kill times out or errors).
    pub async fn delete_inactive_subagent(&self, child_id: &str) -> Result<&'static str> {
        self.inner.delete_inactive_subagent(child_id).await
    }

    fn entry(record: &ChildRecord) -> RlmSubagentEntry {
        let running = record.run.is_running();
        RlmSubagentEntry {
            rlm_child_id: record.rlm_child_id.clone(),
            active_session_id: Some(record.active_session_id.clone()),
            session_id: record.session_id.clone(),
            session_name: record.session_name.clone(),
            session_dir: record.session_dir.clone(),
            status: record.roster_status(),
            // Live tool introspection across worker processes is a follow-up;
            // a running child reports `executing`.
            activity: running.then_some(RlmSubagentActivity {
                kind: "executing",
                tool_name: None,
            }),
            tool_use_count: record.tool_use_count,
            duration_ms: Some(now_ms().saturating_sub(record.started_at_ms)),
            answer_preview: record.answer_preview.clone(),
            replied_since_task: Some(record.replied_since_task),
            progress_note: record.progress_note.clone(),
            label: (!record.label.is_empty()).then(|| record.label.clone()),
            last_activity_at: Some(record.started_at_ms),
            activity_stale_ms: None,
        }
    }

    fn collect_result(record: &ChildRecord) -> RlmChildResult {
        RlmChildResult {
            rlm_child_id: record.rlm_child_id.clone(),
            session_name: Some(record.session_name.clone()),
            session_dir: Some(record.session_dir.clone()),
            status: record.run.status(),
            settled: !record.run.is_running(),
            answer_preview: record.answer_preview.clone(),
            answer_text: record.answer_text.clone(),
            error: record.run.error().map(str::to_string),
            duration_ms: Some(now_ms().saturating_sub(record.started_at_ms)),
            tool_use_count: record.tool_use_count,
            subagent_tokens: record.subagent_tokens,
            replied_since_task: Some(record.replied_since_task),
        }
    }

    /// The envelope for a target whose delete receipt already returned:
    /// a settled answer, not a snapshot that invites re-polling.
    fn deleted_collect_result(deleted: &DeletedChild) -> RlmChildResult {
        RlmChildResult {
            rlm_child_id: deleted.rlm_child_id.clone(),
            session_name: Some(deleted.session_name.clone()),
            session_dir: Some(deleted.session_dir.clone()),
            status: "cancelled",
            settled: true,
            answer_preview: deleted.answer_preview.clone(),
            answer_text: None,
            error: Some(deleted.error.clone()),
            duration_ms: Some(now_ms().saturating_sub(deleted.started_at_ms)),
            tool_use_count: None,
            subagent_tokens: None,
            replied_since_task: None,
        }
    }
}

impl SupervisorChildSessionsInner {
    /// The thinking level a child that names none inherits: the parent engine's live requested
    /// level, else the parent's create flag.
    pub(crate) fn inherited_thinking(&self, identity: &ParentIdentity) -> Option<String> {
        let source = self.parent_thinking.lock_or_recover().clone();
        source
            .and_then(|source| source())
            .or_else(|| identity.thinking.clone())
    }

    /// Fire the settle hook off-thread (the settle sites run inside
    /// watcher tasks; the hook owns its own scheduling). The funnel marks
    /// the record settled and wakes the barrier only after the terminal
    /// notice is delivered. Returns whether the run is settled: a run that a
    /// refused cancel rolled back to running fires nothing.
    pub(crate) async fn fire_settle_hook(&self, record: &Arc<Mutex<ChildRecord>>) -> bool {
        {
            let mut record = record.lock().await;
            record.run.apply(RunEvent::Funnel);
            if !record.run.funnel_fired() {
                return false;
            }
        }
        self.refresh_running().await;
        self.settle_notify.notify_waiters();
        let hook = self
            .settle_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            std::thread::spawn(move || hook());
        }
        true
    }

    /// Whether any tracked child run's settle funnel has not fired yet.
    pub(crate) async fn any_running(&self) -> bool {
        let children = self.children.lock().await;
        any_unsettled(&children).await
    }

    /// Re-read [`Self::any_running`] into the `running` feed after a
    /// registry change (a registration, a settle, a close walk). The read
    /// and the publish share one hold of the children lock, so racing
    /// refreshes publish in order and the last one always reflects the
    /// registry after every change that preceded it.
    pub(crate) async fn refresh_running(&self) {
        let children = self.children.lock().await;
        let running = any_unsettled(&children).await;
        self.running.send_if_modified(|current| {
            let changed = *current != running;
            *current = running;
            changed
        });
    }

    /// The supervisor's pushed worker roster (`list_agent_peers`): one
    /// in-memory read per roster call, no child-worker round trip. `None`
    /// when no child is live (settled rows keep their cached values), or
    /// when the supervisor is unreachable: the rows keep the last observed
    /// values instead of failing the read.
    pub(super) async fn child_roster_rows(
        &self,
        records: &[Arc<Mutex<ChildRecord>>],
    ) -> Option<Vec<Value>> {
        let running = async {
            for record in records {
                if record.lock().await.run.is_running() {
                    return true;
                }
            }
            false
        }
        .await;
        if !running {
            return None;
        }
        let data = self
            .link
            .request_success(
                json!({ "type": "list_agent_peers", "workerToken": self.worker_token }),
                Duration::from_secs(5),
            )
            .await
            .ok()?;
        Some(
            data.get("peers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        )
    }

    /// Merge both read paths by the worker's captured counter, not response
    /// arrival. Request order breaks ties within one process generation.
    pub(super) async fn observe_live_state(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
        summary: &Value,
        request_order: u64,
        source: ChildObservationSource,
    ) {
        let observation = ChildObservation {
            request_order,
            worker_instance_id: summary
                .get("workerInstanceId")
                .and_then(Value::as_str)
                .filter(|instance| !instance.is_empty())
                .map(str::to_string),
            sequence: summary.get("rosterDeltaSequence").and_then(Value::as_u64),
            source,
        };
        let direct_observation = {
            let record = record.lock().await;
            Arc::clone(&record.direct_observation)
        };
        // A roster read must not initialize a generation while an older
        // direct request is in flight, and must never wait behind that request.
        let _roster_guard = match source {
            ChildObservationSource::Roster => match direct_observation.try_lock() {
                Ok(guard) => Some(guard),
                Err(_) => return,
            },
            ChildObservationSource::Direct => None,
        };
        let mut record = record.lock().await;
        if let Some(previous) = &record.live_observation {
            let fresh = if observation.worker_instance_id == previous.worker_instance_id {
                match (observation.sequence, previous.sequence) {
                    (Some(sequence), Some(previous_sequence)) => {
                        (sequence, source, request_order)
                            > (previous_sequence, previous.source, previous.request_order)
                    }
                    _ => request_order > previous.request_order,
                }
            } else {
                // Only serialized direct reads establish a replacement.
                source == ChildObservationSource::Direct
            };
            if !fresh {
                return;
            }
            if observation.worker_instance_id != previous.worker_instance_id {
                record.progress_note = None;
                record.tool_use_count = None;
            }
        }
        if let Some(note) = summary.get("progressNote").and_then(Value::as_str) {
            record.progress_note = Some(note.to_string());
        }
        // An omitted count is zero, including after a session replacement.
        record.tool_use_count = summary.get("toolUseCount").and_then(Value::as_u64);
        record.live_observation = Some(observation);
    }

    pub(crate) async fn emit_child_update(&self, record: &Arc<Mutex<ChildRecord>>) {
        let sink = self
            .child_update_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(sink) = sink else {
            return;
        };
        let row = {
            let mut record = record.lock().await;
            let status = record.run.status();
            if record.last_emitted_status == Some(status) {
                return;
            }
            record.last_emitted_status = Some(status);
            record.snapshot_value()
        };
        sink(row);
    }

    /// Wait for the parent turn that spawned a task to complete (generation
    /// strictly greater than the one captured at spawn admission). Bounded:
    /// a turn that never settles releases the child anyway.
    pub async fn wait_turn_done(&self, generation: u64) {
        let mut receiver = self.parent_turn.subscribe();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(TURN_DONE_WAIT_SECS),
            receiver.wait_for(|turn| turn.completed > generation),
        )
        .await;
    }

    /// Send one daemon command over the link; the link owns timeouts/reconnects.
    async fn command(&self, command: &DaemonCommand, timeout_ms: u64) -> Result<Value> {
        let wire = serde_json::to_value(command).context("serialize supervisor link command")?;
        self.link
            .request_success(wire, Duration::from_millis(timeout_ms))
            .await
    }

    /// Deadline-based variant of [`Self::command`]: uses the remaining time
    /// until `deadline` for the request timeout. Returns early with an error
    /// if the deadline has already passed or less than `min_budget_ms` remains.
    async fn command_by(
        &self,
        command: &DaemonCommand,
        deadline: Instant,
        min_budget_ms: u64,
    ) -> Result<Value> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(min_budget_ms) {
            bail!("deadline exhausted before command");
        }
        let wire = serde_json::to_value(command).context("serialize supervisor link command")?;
        self.link.request_success(wire, remaining).await
    }

    /// A name conflicts when any retained or live child already holds it
    /// (the parent-side half of the check).
    async fn assert_name_available(&self, name: &str, depth: u32) -> Result<()> {
        let children = self.children.lock().await;
        for record in children.iter() {
            if record.lock().await.session_name == name {
                return Err(spawn_name_unavailable_error(name, depth));
            }
        }
        Ok(())
    }

    /// Reserve a requested spawn name: `false` when another admission already holds it.
    fn reserve_spawn_name(&self, name: &str) -> bool {
        self.pending_spawn_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_string())
    }

    /// Release one spawn-name reservation: the registration made the
    /// name durable, or the admission failed and the name is free again.
    fn release_spawn_name(&self, name: &str) {
        self.pending_spawn_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);
    }

    /// The per-child session directory under the parent's artifacts tree.
    fn child_session_dir(&self, child_id: &str, identity: &ParentIdentity) -> Result<PathBuf> {
        let dir = rlm_child_session_dir(&self.agent_dir, identity.session_id.as_deref(), child_id)
            .with_context(|| format!("spawn RLM child session dir {child_id}"))?;
        if identity.session_id.is_none() {
            // No persistent parent artifacts dir: an ephemeral temp dir, tracked for removal.
            self.ephemeral_child_dirs
                .lock_or_recover()
                .insert(child_id.to_string(), dir.clone());
        }
        Ok(dir)
    }

    /// Remove the ephemeral temp dir of a child that left the registry, or whose create
    /// failed (no-op for children whose dir lives under the parent's persistent artifacts
    /// tree).
    fn discard_ephemeral_child_dir(&self, child_id: &str) {
        let dir = self.ephemeral_child_dirs.lock_or_recover().remove(child_id);
        if let Some(dir) = dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Remove every remaining ephemeral child dir: the parent is gone, and no child of an
    /// ephemeral parent outlives it.
    fn discard_all_ephemeral_child_dirs(&self) {
        let dirs = std::mem::take(&mut *self.ephemeral_child_dirs.lock_or_recover());
        for dir in dirs.into_values() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Drop for SupervisorChildSessionsInner {
    /// The registry goes with its parent, and its remaining temp dirs with it. The parent
    /// engine's [`EphemeralChildDirs`] guard removes them first: the registry itself can
    /// outlive the engine (the session's kernel host handlers hold it until the kernel exits).
    fn drop(&mut self) {
        self.discard_all_ephemeral_child_dirs();
    }
}

/// Owned by the parent engine: when the engine goes, its ephemeral children's temp dirs go,
/// however long other holders (the kernel's host handlers) keep the registry itself alive.
pub(crate) struct EphemeralChildDirs(pub(crate) Option<Arc<SupervisorChildSessions>>);

impl Drop for EphemeralChildDirs {
    fn drop(&mut self) {
        if let Some(children) = &self.0 {
            children.inner.discard_all_ephemeral_child_dirs();
        }
    }
}

mod child_id_reservation;
mod delegation;
mod host;
mod lifecycle;
mod registry;
mod resume_gate;
mod retirement;
mod run_state;
mod stop_sweep;
mod usage;

pub(crate) use delegation::{ImageDelegationOutcome, ImageDelegationRequest};
pub(crate) use resume_gate::ResumeGate;

#[cfg(test)]
mod watch_tests;

#[cfg(test)]
mod usage_emit_tests;

/// A gated fake supervisor parks each `create` until the test answers,
/// so the reservation's lifecycle is observable.
#[cfg(test)]
mod spawn_name_reservation_tests;
