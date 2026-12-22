//! The live session's state block.
use std::collections::VecDeque;

use serde_json::Value;

use super::{EventPump, QueuedItem};
use crate::session_store::SessionFile;
use crate::types::SessionActionSnapshot;

/// The aborted assistant row's text after send-now cut the reply to deliver
/// the queued message (Claude Code's `sendNowCut`), in place of the generic
/// "Request was aborted".
pub(crate) const SEND_NOW_CUT_MESSAGE: &str = "Interrupted to send your message";

/// The live session: store, queue, sequencing; shared by the connection
/// tasks, the runner, and the compaction manager via the core mutex.
pub(crate) struct SessionCore {
    pub(crate) active_session_id: String,
    /// This worker process's generation id: the fence background work checks to land in the
    /// session that started it, and the first event generation.
    pub(crate) generation: String,
    /// Bumped by every tree move (a rewind included) under the same lock as
    /// the store's `branch_to`: background work started on one branch
    /// captures it and drops its rows when it moved, so they never land on
    /// the branch the user moved to.
    pub(crate) navigation_epoch: u64,
    /// The session's outbound event stream (sequence, event generation, replay window). Every
    /// session frame goes through it.
    pub(crate) event_log: super::event_log::EventLog,
    /// The in-progress assistant message (wire form) of the running turn, for an attach that
    /// lands mid-reply: set as streamed updates go out, cleared at the message's end.
    pub(crate) streaming_message: Option<Value>,
    /// The last `live_state` this session reported (it is emitted on change only).
    pub(crate) live_state: Option<pa_types::daemon::DaemonLiveState>,
    pub(crate) store: Option<SessionFile>,
    pub(crate) cwd: String,
    pub(crate) steering: VecDeque<QueuedItem>,
    pub(crate) follow_up: VecDeque<QueuedItem>,
    pub(crate) busy: bool,
    pub(crate) created: bool,
    pub(crate) attached_client_ids: Vec<String>,
    pub(crate) abort_requested: bool,
    /// Explicit cancellation of this picked delivery; graceful shutdown is excluded.
    pub(crate) turn_cancelled: bool,
    /// A successful terminal Done was observed for this picked delivery.
    pub(crate) turn_completed: bool,
    /// A flow that detaches from the interrupted turn's events (a manual
    /// `compact`, a branch navigation) swallowed the aborted row in TS, so the
    /// gate's aborted-row exception stays closed while it settles its turn.
    pub(crate) suppress_aborted_row: bool,
    /// The pending abort is send-now's cut (`abort_and_send_queued` with
    /// `sendNow`): the aborted assistant row carries
    /// [`SEND_NOW_CUT_MESSAGE`] instead of the generic abort text.
    pub(crate) send_now_cut: bool,
    pub(crate) shutdown_requested: bool,
    /// True while a compaction run is in flight (TS `isCompacting`).
    pub(crate) compacting: bool,
    /// The turn's tool calls in flight, keyed by tool-call id: the roster
    /// summary derives `isRunningTools` from its size and the in-flight count
    /// and oldest start from its entries; the live state names the newest.
    pub(crate) running_tool_calls: std::collections::HashMap<String, RunningToolCall>,
    /// The session's tool executions so far (the summary's `toolUseCount`):
    /// bumped per `tool_execution_start` under the same core lock the frames
    /// sequence under, and seeded from the session file when a worker opens
    /// it, so a revived session never resets the count.
    pub(crate) tool_use_count: u64,
    /// Resume after Stop: typed-prompt tracking and the stopped child flag.
    pub(crate) stop: super::stop_state::StopState,
    /// Admission ids belonging to the current in-flight turn. The queue
    /// handoff and owned cancellation both inspect this under the core lock.
    pub(crate) running_admission_ids: std::collections::HashSet<String>,
    /// Steers folded into the running turn (see `worker::steer_fold`).
    pub(crate) steer_fold: super::steer_fold::FoldState,
    /// TS `autoCompactionEnabled` (settings default: on).
    pub(crate) auto_compaction_enabled: bool,
    /// The last broadcast queue snapshot (TS `_lastSessionActionSnapshot`):
    /// `session_action_update` fires only when the projection changed.
    pub(crate) last_action_snapshot: Option<SessionActionSnapshot>,
    /// This session's RLM recursion depth (children run at depth + 1).
    pub(crate) rlm_depth: u32,
    /// The wall-clock ms of this session's last activity: stamped every time
    /// the runner parks after work, so the idle-eviction clock measures from
    /// the true end of the last activity. Zero means "no activity yet".
    pub(crate) last_activity_ms: u64,
    /// `top-level` | `subagent` (summary `runtimeKind`).
    pub(crate) runtime_kind: String,
    /// The subagent runtime identity (create `runtimeMetadata`): the child id
    /// and the parent's ids, so the roster keys children `parentPath#childId`.
    pub(crate) rlm_child_id: Option<String>,
    pub(crate) parent_active_session_id: Option<String>,
    pub(crate) parent_session_id: Option<String>,
    /// The session's service-tier preference (TS `_serviceTierPreference`,
    /// `None` = "auto"): clamps `priority` to `default` without fast mode.
    pub(crate) service_tier: Option<pa_types::ai::ServiceTier>,
    /// The ACTIVE tier the engine's request slot carries: the preference clamped
    /// to the current model. Diverges from `service_tier` only while the current
    /// model does not support the requested tier.
    pub(crate) active_service_tier: Option<pa_types::ai::ServiceTier>,
    /// The queue delivery modes: "all" or "one-at-a-time". The steering default
    /// is "all" (queued steers co-deliver as ONE turn); the follow-up default is
    /// "one-at-a-time" (drain one per turn when idle).
    pub(crate) steering_mode: String,
    pub(crate) follow_up_mode: String,
    /// The one-shot forced steering batch (armed by `abort_and_send_queued`):
    /// armed items co-deliver as ONE batched turn at the next boundary, even
    /// under "one-at-a-time". Disarms when no armed item remains queued.
    pub(crate) forced_all_steering: bool,
    /// The scoped model list (TS `_scopedModels`): wire entries
    /// `{ model, thinkingLevel? }` the model cycler cycles within.
    pub(crate) scoped_models: Vec<Value>,
    /// A retry in flight was aborted (`abort_retry`); the turn's abort
    /// probe reads it and the next turn start clears it.
    pub(crate) retry_abort_requested: bool,
    /// Queued-input admission is suspended (`requestAbort` and manual `compact()`
    /// set it): the runner drains nothing and a plain prompt is rejected. Cleared
    /// by the resume sites: `steer`/`follow_up`, `streamingBehavior`, `resume_queue`,
    /// a queued-message mutation, a cron/heartbeat fire, a compact with an active goal.
    pub(crate) queued_input_suspended: bool,
    /// Restored next-turn rows (TS `_pendingNextTurnMessages`,
    /// `restore_next_turn`): delivered as prefix rows with the next turn.
    pub(crate) pending_next_turn: Vec<Value>,
    /// The digest inbox lane (swarm PR C): inbound agent messages from
    /// non-parent senders land in the durable inbox instead of prompting.
    /// Default off — push delivery keeps the exact current flow.
    pub(crate) agent_message_digest_mode: bool,
    /// The user pin for the digest lane (swarm PR D): `"auto"` hands the
    /// lane to the receiving worker's controller; a pinned lane never
    /// flips. Default `"push"` (the controller ships dormant — see
    /// [`crate::worker::digest::DigestLanePin`]).
    pub(crate) agent_message_digest_pin: super::digest::DigestLanePin,
    /// The queue projection's active action: the runner sets the phase transitions
    /// (`preparing` at pickup, `committing` at the first row, `running` at the
    /// first assistant frame) and clears it once the turn settles.
    pub(crate) active_action: Option<crate::types::SessionActionActive>,
    /// Installed features' latest live status, keyed by feature name
    /// (`{line, status}`): the roster summary's `featureStatus`.
    pub(crate) feature_status: serde_json::Map<String, serde_json::Value>,
    /// The run is pinned to an explicit cwd (a create that carried its own
    /// `cwd` for a saved session, upstream #2528): recorded `/cwd` entries
    /// never apply, and tree moves keep the pinned directory (a later
    /// `/cwd` re-pins it).
    pub(crate) cwd_override: bool,
}

/// One tool call in flight.
pub(crate) struct RunningToolCall {
    pub(crate) name: String,
    /// Epoch milliseconds.
    pub(crate) started_at: u64,
}

impl SessionCore {
    /// A fresh worker's core: no session yet, a new process generation.
    pub(crate) fn new(active_session_id: String) -> Self {
        let generation = crate::util::new_display_id();
        SessionCore {
            active_session_id,
            event_log: super::event_log::EventLog::new(&generation),
            generation,
            navigation_epoch: 0,
            streaming_message: None,
            live_state: None,
            store: None,
            cwd: String::new(),
            steering: VecDeque::new(),
            follow_up: VecDeque::new(),
            busy: false,
            created: false,
            attached_client_ids: Vec::new(),
            abort_requested: false,
            turn_cancelled: false,
            turn_completed: false,
            suppress_aborted_row: false,
            send_now_cut: false,
            shutdown_requested: false,
            last_activity_ms: 0,
            compacting: false,
            auto_compaction_enabled: true,
            // TS seeds `_lastSessionActionSnapshot` with the empty projection:
            // the first empty snapshot is not an update.
            last_action_snapshot: Some(SessionActionSnapshot::default()),
            rlm_depth: 0,
            runtime_kind: "top-level".to_string(),
            rlm_child_id: None,
            parent_active_session_id: None,
            parent_session_id: None,
            service_tier: None,
            active_service_tier: None,
            steering_mode: "all".to_string(),
            follow_up_mode: "one-at-a-time".to_string(),
            forced_all_steering: false,
            scoped_models: Vec::new(),
            retry_abort_requested: false,
            queued_input_suspended: false,
            pending_next_turn: Vec::new(),
            agent_message_digest_mode: false,
            agent_message_digest_pin: super::digest::DigestLanePin::default(),
            active_action: None,
            feature_status: serde_json::Map::new(),
            cwd_override: false,
            running_tool_calls: std::collections::HashMap::new(),
            running_admission_ids: std::collections::HashSet::new(),
            steer_fold: super::steer_fold::FoldState::default(),
            tool_use_count: 0,
            stop: super::stop_state::StopState::default(),
        }
    }

    /// Whether a turn, compaction, or queued action is in flight (TS
    /// `hasOngoingSessionWork`); the supervisor-lost exit waits for it to settle.
    pub(crate) fn has_ongoing_work(&self) -> bool {
        self.busy || self.compacting || !self.steering.is_empty() || !self.follow_up.is_empty()
    }

    /// Sequence, keep for replay, and send one `session_event`.
    pub(crate) fn emit_event(&mut self, events: &EventPump, event: Value) {
        let active_session_id = self.active_session_id.clone();
        self.emit_frame(events, |meta| {
            crate::protocol::DaemonOutbound::SessionEvent {
                active_session_id,
                event,
                meta: Some(meta),
                rest: serde_json::Map::default(),
            }
        });
    }

    /// Sequence, keep for replay, and send one session frame of another outbound type.
    pub(crate) fn emit_frame(
        &mut self,
        events: &EventPump,
        frame: impl FnOnce(pa_types::daemon::DaemonEventMeta) -> crate::protocol::DaemonOutbound,
    ) {
        self.event_log.emit(events, &self.active_session_id, frame);
    }
}
