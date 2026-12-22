//! Queued input: the item model, the lanes, admission, delivery batching,
//! and queue recovery.
use pa_types::sync::MutexExt;

use super::{
    AGENT_MESSAGE_SOURCE,
    AUTONOMOUS_QUEUE_KEY,
    Arc,
    Duration,
    EventPump,
    Mutex,
    Notify,
    Result,
    SessionCore,
    Value,
    VecDeque,
    WorkerRecoveryJournal,
    emit_worker_event_with,
    json,
    oneshot,
};
use crate::agent_engine::AgentSessionEngine;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Steering,
    FollowUp,
}

impl Lane {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Lane::Steering => "steering",
            Lane::FollowUp => "follow_up",
        }
    }
}

/// How long the close paths (`shutdown`, `kill`) wait for aborted side
/// question runs to queue their terminal cancelled events: headroom, not a gate.
pub(crate) const SIDE_QUESTION_SETTLE_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) const QUEUED_INPUT_SUSPENDED: &str =
    "Cannot admit a session action while queued session input is suspended.";

/// The item's turn-execution class: items co-deliver as one batched turn only
/// within the same class; the direct-prompt hand-off never joins a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnPolicy {
    Queued,
    Injected,
    Direct,
}

impl TurnPolicy {
    /// The journal record's string form (`worker.recovery` queue
    /// snapshots); the restore maps it back through the same names.
    pub(crate) fn journal_value(self) -> &'static str {
        match self {
            TurnPolicy::Queued => "queued",
            TurnPolicy::Injected => "injected",
            TurnPolicy::Direct => "direct",
        }
    }
}

/// The turn-execution class restored from a wire `restore_actions` payload;
/// an absent or unknown policy restores as the queued class.
pub(crate) fn restored_turn_policy(payload: &Value) -> TurnPolicy {
    let timing = payload
        .get("executionPolicy")
        .and_then(|policy| policy.get("nextTurnContextTiming"))
        .and_then(Value::as_str);
    match timing {
        Some("preparation") => TurnPolicy::Direct,
        _ => TurnPolicy::Queued,
    }
}

/// The wire text of an aborted turn's settle (the `turn_end` error frame and
/// the waiting prompt's failure): aborted before an assistant message.
pub(crate) const ABORTED_TURN_SETTLE_ERROR: &str = "No response produced.";

/// The wire text of a prompt cancelled before delivery (the
/// queue-invisible abort path).
pub(crate) const PROMPT_ABORTED_BEFORE_DELIVERY: &str = "Prompt aborted before delivery.";

/// The wire text of a queued prompt deleted through a queue mutation (TS
/// `QueuedMessageError` verbatim).
pub(crate) const QUEUED_PROMPT_DELETED: &str = "Queued prompt was deleted before delivery.";

/// The wire text of a queued prompt a conversation move (a rewind, a tree
/// move) returned to the client's editor instead of delivering.
pub(crate) const QUEUED_PROMPT_RETURNED: &str =
    "Queued prompt was returned to the editor by a conversation move.";

/// The typed settle of one queued prompt: the variants classify the
/// settle without reading the (provider-controllable) error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TurnSettle {
    Completed,
    Aborted,
    /// The prompt was withdrawn before delivery; the text is the
    /// wire-facing reason.
    Withdrawn(String),
    /// The turn settled with an error; the text surfaces to the waiting
    /// caller.
    Failed(String),
}

impl TurnSettle {
    /// The wire-facing failure text of the settle (`None` when the
    /// settle is a success).
    pub(crate) fn wire_error(&self) -> Option<String> {
        match self {
            TurnSettle::Completed => None,
            TurnSettle::Aborted => Some(ABORTED_TURN_SETTLE_ERROR.to_string()),
            TurnSettle::Withdrawn(text) | TurnSettle::Failed(text) => Some(text.clone()),
        }
    }
}

/// Priority is applied only at admission. Existing lane positions (including user
/// moves and restored snapshots) remain authoritative until another item arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuePriority {
    Human,
    Pinned,
    #[serde(other)]
    Background,
}

impl QueuePriority {
    fn rank(self) -> u8 {
        match self {
            Self::Background => 0,
            Self::Human => 1,
            Self::Pinned => 2,
        }
    }
}

/// Priority insertion: walk back only across a lower-priority suffix. Never
/// re-sort a lane (moves and restored order can cross; equal priorities stay FIFO).
pub(crate) fn enqueue_priority(lane: &mut VecDeque<QueuedItem>, item: QueuedItem) {
    let mut index = lane.len();
    while index > 0 && lane[index - 1].priority.rank() < item.priority.rank() {
        index -= 1;
    }
    lane.insert(index, item);
}

#[derive(Debug)]
pub(crate) struct QueuedItem {
    pub(crate) message: String,
    pub(crate) priority: QueuePriority,
    /// The labeled queue-strip row (the snapshot and the active-action
    /// label read it); the turn's prompt text stays `message`.
    pub(crate) preview: Option<String>,
    /// An injected custom row that replaces this turn's user message (the
    /// RLM child terminal notices ride the follow-up lane this way).
    pub(crate) custom_message: Option<Value>,
    /// The original agent-message text when this item came from an
    /// `agent_message` delivery (the markers remove queued items by).
    pub(crate) agent_message: Option<String>,
    /// The scheduler's queue key: a later fire replaces the queued
    /// item with the same key instead of stacking.
    pub(crate) queue_key: Option<String>,
    /// The prompt-admission id (the `cancel_prompt_admission`
    /// bookkeeping); `None` when it carried none.
    pub(crate) admission_id: Option<String>,
    /// Images attached to the prompt (wire `images`: base64 plus mime
    /// type).
    pub(crate) images: Vec<pa_agent::types::ImageContent>,
    pub(crate) done: Option<oneshot::Sender<TurnSettle>>,
    /// The item shows in the queue projection and projects the active-action
    /// phases; injected continuations and a direct prompt admission stay invisible.
    pub(crate) queue_visible: bool,
    /// The item's turn-execution class (see [`TurnPolicy`]): the batch
    /// gathering's compatibility gate.
    pub(crate) policy: TurnPolicy,
    /// Membership of the one-shot forced steering batch: armed items co-deliver as
    /// one batched turn even under "one-at-a-time". Never journaled.
    pub(crate) forced_batch: bool,
    /// The submitting client's trace context (W3C `traceparent`, the
    /// command's `traceparent` field): the turn this item starts is its
    /// child. Never journaled.
    pub(crate) traceparent: Option<String>,
}

/// Parse the wire `images` array: entries without payload data or a
/// mime type are dropped, not failed — the text still admits.
pub(crate) fn parse_prompt_images(payload: &Value) -> Vec<pa_agent::types::ImageContent> {
    let Some(images) = payload.get("images").and_then(Value::as_array) else {
        return Vec::new();
    };
    images
        .iter()
        .filter_map(|image| {
            if image.get("type").and_then(Value::as_str) != Some("image") {
                return None;
            }
            let data = image.get("data").and_then(Value::as_str)?;
            let mime_type = image.get("mimeType").and_then(Value::as_str)?;
            Some(pa_agent::types::ImageContent {
                data: data.to_string(),
                mime_type: mime_type.to_string(),
            })
        })
        .collect()
}

/// The pending queue lanes of a session (journal persistence payload): the
/// full parked rows, so recovery restores a queued heartbeat's component.
pub(crate) struct QueueLanes {
    pub(crate) steering: Vec<crate::journal::WorkerQueueItemRecord>,
    pub(crate) follow_up: Vec<crate::journal::WorkerQueueItemRecord>,
    /// The folded user steers no settled run consumed yet (`steer_fold`).
    pub(crate) folded: Vec<crate::journal::WorkerFoldedSteerRecord>,
}

/// The wire `customMessage` of a prompt/follow-up command: an injected custom
/// row that replaces the turn's user row. `Err` rejects loudly — a malformed
/// notice must not degrade into a plain prompt.
pub(crate) fn parse_custom_message(value: Option<&Value>) -> Result<Option<Value>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let invalid = "Invalid customMessage: expected a custom message object with a customType";
    let Some(object) = value.as_object() else {
        return Err(invalid.to_string());
    };
    if object.get("role").and_then(Value::as_str) != Some("custom") {
        return Err(invalid.to_string());
    }
    let custom_type = object
        .get("customType")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty());
    if custom_type.is_none() {
        return Err(invalid.to_string());
    }
    Ok(Some(value.clone()))
}

/// One queue-lane recovery checkpoint: the verdict and the persisted
/// snapshot come from one locked read (no stale verdict).
#[derive(Clone, Copy)]
pub(crate) enum QueueCheckpoint {
    /// The lanes hold admitted live work: `busy = true`.
    Admitted { operation: &'static str },
    /// The verdict follows the lanes (`busy = lanes remain queued`); mutations
    /// with no TS record use it too, so the journal keeps no stale verdict.
    Settle { operation: &'static str },
}

/// Clear a withdrawn run's note before publishing an idle, empty queue.
/// Call while holding the core lock; summary readers take core then note too.
pub(crate) fn clear_withdrawn_progress_note(core: &SessionCore, engine: &AgentSessionEngine) {
    if !core.busy && core.steering.is_empty() && core.follow_up.is_empty() {
        engine.clear_progress_note();
    }
}

/// Write one queue-lane recovery checkpoint: under the recovery lock (then
/// the core lock) the lanes and the busy verdict record from the same read.
pub(crate) fn checkpoint_queue_recovery(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core_lock: &std::sync::Mutex<SessionCore>,
    checkpoint: QueueCheckpoint,
    cloud_admission: Option<(&str, &Value)>,
) {
    let mut guard = recovery.lock_or_recover();
    let Some(journal) = guard.as_mut() else {
        return;
    };
    // The unkeyed local path keeps its pre-existing best-effort
    // checkpoint policy: a failed append skips the checkpoint (the
    // in-memory queue stays; the durable evidence simply did not land).
    // Only the cloud-keyed path fails closed on the same error.
    let _ = record_queue_checkpoint_locked(journal, core_lock, checkpoint, cloud_admission);
}

/// The checkpoint recorder for a caller already holding the recovery
/// lock: the cloud-keyed agent-message delivery admits its request id in
/// the same locked section as the enqueue, so two concurrent deliveries
/// under one key cannot both become visible.
pub(crate) fn record_queue_checkpoint_locked(
    journal: &mut WorkerRecoveryJournal,
    core_lock: &std::sync::Mutex<SessionCore>,
    checkpoint: QueueCheckpoint,
    cloud_admission: Option<(&str, &Value)>,
) -> anyhow::Result<()> {
    // The lanes are read under the recovery lock (a microsecond core hold —
    // never across the journal's fsyncs): no persist interleaves this read.
    let (active_session_id, session_id, session_file, lanes, turn_in_flight, suspended) = {
        let core = core_lock.lock_or_recover();
        (
            core.active_session_id.clone(),
            core.store
                .as_ref()
                .map(|s| s.session_id().to_string())
                .unwrap_or_default(),
            core.store
                .as_ref()
                .map(|s| s.path.to_string_lossy().to_string()),
            queue_lanes(&core),
            core.busy,
            core.queued_input_suspended,
        )
    };
    let (busy, operation) = match checkpoint {
        QueueCheckpoint::Admitted { operation } => (true, operation),
        // A settled verdict never comes from the lanes alone: a withdrawal landing
        // mid-turn must not flip the journal to idle while the turn still streams,
        // or a crash in that window parks live work.
        QueueCheckpoint::Settle { operation } => (
            turn_in_flight || !lanes.steering.is_empty() || !lanes.follow_up.is_empty(),
            operation,
        ),
    };
    // The verdict never publishes over a snapshot that did not
    // persist: the pair rides ONE durable append.
    journal.stage_folded_steers(&active_session_id, lanes.folded);
    journal.record_queue_checkpoint(
        &active_session_id,
        &session_id,
        session_file.as_deref(),
        busy,
        operation,
        &lanes.steering,
        &lanes.follow_up,
        suspended,
        cloud_admission,
    )
}

/// One queued item's journal record (its delivery payload, without the waiter).
pub(crate) fn queue_item_record(item: &QueuedItem) -> crate::journal::WorkerQueueItemRecord {
    crate::journal::WorkerQueueItemRecord {
        message: item.message.clone(),
        priority: Some(item.priority),
        preview: item.preview.clone(),
        custom_message: item.custom_message.clone(),
        queue_key: item.queue_key.clone(),
        queue_visible: item.queue_visible,
        policy: item.policy.journal_value().to_string(),
        agent_message: item.agent_message.clone(),
        forced_batch: item.forced_batch,
        images: item.images.clone(),
    }
}

pub(crate) fn queue_lanes(core: &SessionCore) -> QueueLanes {
    QueueLanes {
        steering: core.steering.iter().map(queue_item_record).collect(),
        follow_up: core.follow_up.iter().map(queue_item_record).collect(),
        folded: super::folded_steers::folded_records(core),
    }
}

/// The lane's front item anchors the delivery; under queue mode "all" — or
/// the forced steering batch — the same-class prefix behind it joins as
/// co-delivered rows of ONE turn. A non-batchable front delivers solo.
pub(crate) fn gather_delivery_batch(core: &mut SessionCore, lane: Lane) -> Vec<QueuedItem> {
    let (items, mode) = match lane {
        Lane::Steering => (&mut core.steering, core.steering_mode.as_str()),
        Lane::FollowUp => (&mut core.follow_up, core.follow_up_mode.as_str()),
    };
    let Some(first) = items.front() else {
        return Vec::new();
    };
    // Only a real pickup starts a new delivery. Empty or parked lanes retain
    // the prior delivery's cancellation and successful completion facts.
    core.turn_cancelled = false;
    core.turn_completed = false;
    // The armed set forces "all" only when the front item is armed; an un-armed
    // front disarms the batch once no armed item remains queued.
    let forced = lane == Lane::Steering && core.forced_all_steering && first.forced_batch;
    let mut batch = Vec::new();
    if lane == Lane::Steering
        && core.forced_all_steering
        && !forced
        && !items.iter().any(|item| item.forced_batch)
    {
        core.forced_all_steering = false;
    }
    if first.custom_message.is_some()
        || first.policy == TurnPolicy::Direct
        || crate::session_commands::parse_prompt_session_command(&first.message).is_some()
    {
        batch.push(items.pop_front().expect("front checked"));
        return batch;
    }
    let first_policy = first.policy;
    batch.push(items.pop_front().expect("front checked"));
    if forced || mode == "all" {
        while let Some(next) = items.front() {
            if next.policy != first_policy
                || next.custom_message.is_some()
                || (forced && !next.forced_batch)
                || crate::session_commands::parse_prompt_session_command(&next.message).is_some()
            {
                break;
            }
            batch.push(items.pop_front().expect("front checked"));
        }
    }
    batch
}

/// A journaled queue item as the lane item it was.
pub(crate) fn queued_item_from_record(record: crate::journal::WorkerQueueItemRecord) -> QueuedItem {
    // The delivery rows ride the item record — the labeled preview,
    // the injected custom row, the queue key, the visibility flag, the
    // agent-message marker, the forced-batch flag and the images — so
    // the turn delivers identically after a restart: a restored queued
    // heartbeat still runs and persists as the `heartbeat_prompt`
    // component, and a restored queued agent message still counts as an
    // ingestion turn (`first.agent_message` at `note_model_step`) and
    // stays removable by `agent_messages_clear`/`agent_messages_pause`.
    let policy = record.policy();
    // The journal retains the custom row, including the original
    // body. Reconstruct the marker used by clear/pause/status.
    let agent_message = record.custom_message.as_ref().and_then(|row| {
        (row.get("customType").and_then(Value::as_str) == Some(AGENT_MESSAGE_SOURCE))
            .then(|| {
                row.get("details")?
                    .get("message")?
                    .as_str()
                    .map(str::to_string)
            })
            .flatten()
    });
    QueuedItem {
        preview: record.preview,
        message: record.message,
        priority: record.priority.unwrap_or_else(|| {
            if record.custom_message.is_some() {
                QueuePriority::Background
            } else {
                QueuePriority::Human
            }
        }),
        custom_message: record.custom_message,
        // A journal written before the record carried the marker.
        agent_message: record.agent_message.or(agent_message),
        queue_key: record.queue_key,
        admission_id: None,
        images: record.images,
        done: None,
        queue_visible: record.queue_visible,
        policy,
        forced_batch: record.forced_batch,
        traceparent: None,
    }
}

/// Queue snapshot restore from the worker recovery journal (crash/respawn
/// recovery): the latest persisted lanes for this session.
pub(crate) fn restore_queue_snapshot(
    journal: &WorkerRecoveryJournal,
    active_session_id: &str,
) -> (VecDeque<QueuedItem>, VecDeque<QueuedItem>, bool) {
    fn pending(lanes: Vec<crate::journal::WorkerQueueItemRecord>) -> VecDeque<QueuedItem> {
        lanes.into_iter().map(queued_item_from_record).collect()
    }

    match journal.latest_queue_snapshot(active_session_id) {
        Some((steering, follow_up, suspended)) => {
            (pending(steering), pending(follow_up), suspended)
        }
        None => (VecDeque::new(), VecDeque::new(), false),
    }
}

/// Admit one held autonomous continuation through the follow-up lane:
/// the item runs as its own queue item after the current run settles.
pub(crate) fn admit_autonomous_follow_up(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<Notify>,
    text: String,
) {
    {
        let mut core = core.lock_or_recover();
        core.follow_up.push_back(QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: text,
            custom_message: None,
            agent_message: None,
            queue_key: Some(AUTONOMOUS_QUEUE_KEY.to_string()),
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: false,
            policy: TurnPolicy::Injected,
            forced_batch: false,
            traceparent: None,
        });
    }
    // The admission checkpoint: a continuation admitted while idle is undelivered
    // live work the journal must prove (a kill before the settle would park it).
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "follow_up_queued",
        },
        None,
    );
    work_notify.notify_waiters();
}

pub(crate) fn admit_goal_follow_up(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    work_notify: &Arc<Notify>,
    work: crate::engine::GoalTurnEndWork,
) {
    let (lane, follow_up) = match work {
        crate::engine::GoalTurnEndWork::BudgetLimitSteer(follow_up) => (Lane::Steering, follow_up),
        crate::engine::GoalTurnEndWork::Continuation(follow_up) => (Lane::FollowUp, follow_up),
    };
    if let Some(goal) = &follow_up.goal_update {
        {
            let mut guard = core.lock_or_recover();
            if let Some(store) = guard.store.as_mut() {
                let _ = store.persist_entry(
                    "custom",
                    json!({
                        "customType": pa_core::goals::GOAL_STATE_CUSTOM_TYPE,
                        "data": goal,
                    }),
                );
            }
        }
        emit_worker_event_with(core, events, json!({ "type": "goal_update", "goal": goal }));
    }
    {
        let mut core = core.lock_or_recover();
        let item = QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: follow_up.request.message,
            custom_message: follow_up.request.custom_message,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: follow_up.request.images,
            done: None,
            queue_visible: false,
            policy: TurnPolicy::Injected,
            forced_batch: false,
            traceparent: None,
        };
        match lane {
            Lane::Steering => enqueue_priority(&mut core.steering, item),
            Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
        }
    }
    // The admission checkpoint: same idle-admission gap as the
    // autonomous continuation above.
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: match lane {
                Lane::Steering => "steer_queued",
                Lane::FollowUp => "follow_up_queued",
            },
        },
        None,
    );
    // The runner re-checks the queue at its loop head, so the minted
    // turn runs as the next admitted turn.
    work_notify.notify_one();
}

/// Admit one kernel notice (a detached bash completion or a factory run
/// milestone): the row queues on the steering lane (busy sessions keep a
/// visible steer row, idle sessions wake into it); a crash before the
/// delivery revives with the row replaying.
pub(crate) fn admit_kernel_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<Notify>,
    notice: crate::engine::KernelNotice,
    session_is_closed: impl Fn() -> bool,
) {
    let crate::engine::KernelNotice { row, preview_label } = notice;
    admit_injected_notice_row(
        recovery,
        core,
        work_notify,
        &row,
        preview_label,
        session_is_closed,
    );
}

/// The queue-strip label of a feature notice
/// ([`pa_core::features::deliver_feature_notice`]).
pub(crate) const FEATURE_NOTICE_PREVIEW_LABEL: &str = "Feature notice";

/// Admit an installed feature's notice row the way a bash completion notice
/// is admitted: a busy session queues it on the steering lane, an idle one
/// wakes on it as an injected turn.
pub(crate) fn admit_feature_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<Notify>,
    row: &pa_types::session::CustomMessage,
    session_is_closed: impl Fn() -> bool,
) {
    admit_injected_notice_row(
        recovery,
        core,
        work_notify,
        row,
        FEATURE_NOTICE_PREVIEW_LABEL,
        session_is_closed,
    );
}

/// Queue one injected notice row on the steering lane: visible behind a
/// busy session's run, an invisible injected turn that wakes an idle one.
fn admit_injected_notice_row(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<Notify>,
    row: &pa_types::session::CustomMessage,
    preview_label: &str,
    session_is_closed: impl Fn() -> bool,
) {
    let content = match &row.content {
        pa_types::ai::UserContent::Text(text) => text.clone(),
        pa_types::ai::UserContent::Blocks(_) => String::new(),
    };
    // The queue strip previews the header and the command, never the output.
    let preview_text = content
        .split_once("\n\nOutput")
        .map_or(content.as_str(), |(head, _)| head)
        .to_string();
    // The busy sample and the push share ONE critical section: a turn starting
    // between them would queue an invisible row for a busy session.
    let mut core_guard = core.lock_or_recover();
    // A notice that raced past the sink's first check is refused here or wiped
    // by the close's clear — never a completion turn for a closed session.
    if session_is_closed() {
        return;
    }
    let (policy, queue_visible) = if core_guard.busy {
        (TurnPolicy::Queued, true)
    } else {
        (TurnPolicy::Injected, false)
    };
    {
        core_guard.steering.push_back(QueuedItem {
            priority: QueuePriority::Background,
            // The queue strip's labeled preview (TS `previewLabel`).
            preview: Some(format!("{preview_label}: {preview_text}")),
            message: content,
            custom_message: Some(crate::session_commands::custom_message_value(row)),
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible,
            policy,
            forced_batch: false,
            traceparent: None,
        });
    }
    // The checkpoint re-locks the core (documented order: recovery lock
    // first), so the admission's guard must release first.
    drop(core_guard);
    // The busy-evidence checkpoint: the notice is undelivered live
    // work until its turn settles.
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "steer_queued",
        },
        None,
    );
    work_notify.notify_one();
}

/// Admit one prebuilt host notice row (a finished background cell): like a
/// completion notice, it queues on the steering lane, joining a busy
/// session's run at its next boundary or waking an idle one.
pub(crate) fn admit_notice_row(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<Notify>,
    row: &pa_types::session::CustomMessage,
    session_is_closed: impl Fn() -> bool,
) {
    let content = match &row.content {
        pa_types::ai::UserContent::Text(text) => text.clone(),
        pa_types::ai::UserContent::Blocks(_) => String::new(),
    };
    let mut core_guard = core.lock_or_recover();
    if session_is_closed() {
        return;
    }
    let (policy, queue_visible) = if core_guard.busy {
        (TurnPolicy::Queued, true)
    } else {
        (TurnPolicy::Injected, false)
    };
    core_guard.steering.push_back(QueuedItem {
        priority: QueuePriority::Background,
        preview: Some(content.lines().next().unwrap_or_default().to_string()),
        message: content,
        custom_message: Some(crate::session_commands::custom_message_value(row)),
        agent_message: None,
        queue_key: None,
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible,
        policy,
        forced_batch: false,
        traceparent: None,
    });
    drop(core_guard);
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "steer_queued",
        },
        None,
    );
    work_notify.notify_one();
}

/// Admit one monitor event (`rlm.monitor`): like a completion notice, the row
/// queues on the steering lane (a busy session's run takes it at its next
/// boundary, an idle session wakes into it). A batch whose monitor still has
/// an undelivered row merges into that row instead of queueing another.
pub(crate) fn admit_monitor_event(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<Notify>,
    event: pa_core::session_engine::messages::MonitorEvent,
    session_is_closed: impl Fn() -> bool,
) {
    let mut core_guard = core.lock_or_recover();
    if session_is_closed() {
        return;
    }
    let pending = core_guard.steering.iter_mut().find(|item| {
        monitor_event_of(item).is_some_and(|queued| queued.monitor_id == event.monitor_id)
    });
    if let Some(item) = pending {
        let mut merged = monitor_event_of(item).unwrap_or_default();
        merged.merge(event);
        set_monitor_row(item, &merged);
        drop(core_guard);
        work_notify.notify_one();
        return;
    }
    let (policy, queue_visible) = if core_guard.busy {
        (TurnPolicy::Queued, true)
    } else {
        (TurnPolicy::Injected, false)
    };
    let mut item = QueuedItem {
        priority: QueuePriority::Background,
        preview: None,
        message: String::new(),
        custom_message: None,
        agent_message: None,
        queue_key: None,
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible,
        policy,
        forced_batch: false,
        traceparent: None,
    };
    set_monitor_row(&mut item, &event);
    core_guard.steering.push_back(item);
    drop(core_guard);
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "steer_queued",
        },
        None,
    );
    work_notify.notify_one();
}

/// The monitor event a queued item carries, from its row's details.
fn monitor_event_of(item: &QueuedItem) -> Option<pa_core::session_engine::messages::MonitorEvent> {
    let row = item.custom_message.as_ref()?;
    if row.get("customType").and_then(Value::as_str)
        != Some(pa_core::session_engine::messages::MONITOR_EVENT_CUSTOM_TYPE)
    {
        return None;
    }
    let details = row.get("details")?;
    Some(pa_core::session_engine::messages::MonitorEvent {
        monitor_id: details.get("monitorId")?.as_str()?.to_string(),
        description: details
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        lines: details
            .get("lines")
            .and_then(Value::as_array)
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        dropped: details.get("dropped").and_then(Value::as_u64).unwrap_or(0),
        end: details.get("end").filter(|end| end.is_object()).cloned(),
    })
}

/// Write `event` into the item: its row, message text and queue preview.
fn set_monitor_row(item: &mut QueuedItem, event: &pa_core::session_engine::messages::MonitorEvent) {
    let row = pa_core::session_engine::messages::create_monitor_event_message(
        event,
        crate::util::now_ms(),
    );
    let content = match &row.content {
        pa_types::ai::UserContent::Text(text) => text.clone(),
        pa_types::ai::UserContent::Blocks(_) => String::new(),
    };
    item.preview = Some(content.lines().next().unwrap_or_default().to_string());
    item.message = content;
    item.custom_message = Some(crate::session_commands::custom_message_value(&row));
}

/// Admit one factory run notice (a run's completion, failure, pause,
/// interruption or user stop): the row queues on the follow-up lane, so a
/// busy session reads it after its current run (a visible queued row) and
/// an idle session wakes into it as an injected turn; a crash before the
/// delivery revives with the row replaying. Answers `false` when the
/// session is closed (nothing queued).
pub(crate) fn admit_factory_run_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<Notify>,
    row: &pa_types::session::CustomMessage,
    session_is_closed: impl Fn() -> bool,
) -> bool {
    let content = match &row.content {
        pa_types::ai::UserContent::Text(text) => text.clone(),
        pa_types::ai::UserContent::Blocks(_) => String::new(),
    };
    let summary = row
        .details
        .as_ref()
        .and_then(|details| details.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // The busy sample and the push share ONE critical section (the bash
    // notice's discipline): a turn starting between them would park an
    // invisible row behind a busy session.
    let mut core_guard = core.lock_or_recover();
    if session_is_closed() {
        return false;
    }
    let (policy, queue_visible) = if core_guard.busy {
        (TurnPolicy::Queued, true)
    } else {
        (TurnPolicy::Injected, false)
    };
    core_guard.follow_up.push_back(QueuedItem {
        priority: QueuePriority::Background,
        preview: Some(format!(
            "{}: {summary}",
            pa_core::session_engine::messages::FACTORY_RUN_NOTICE_PREVIEW_LABEL
        )),
        message: content,
        custom_message: Some(crate::session_commands::custom_message_value(row)),
        agent_message: None,
        queue_key: None,
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible,
        policy,
        forced_batch: false,
        traceparent: None,
    });
    drop(core_guard);
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "follow_up_queued",
        },
        None,
    );
    work_notify.notify_one();
    true
}

/// Withdraw the queued factory run notices for `run_id` in `run_state`:
/// the model read that state itself (`factory.status`/`watch`/`stop`)
/// before the notice delivered. A delivered notice is not in the lanes.
pub(crate) fn withdraw_factory_run_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    run_id: &str,
    run_state: &str,
    engine: Option<&AgentSessionEngine>,
) -> bool {
    let stale = |item: &QueuedItem| {
        item.custom_message.as_ref().is_some_and(|row| {
            pa_core::factory::executor::notice::is_notice_for(row, run_id, run_state)
        })
    };
    let removed = {
        let mut core_guard = core.lock_or_recover();
        let before = core_guard.steering.len() + core_guard.follow_up.len();
        core_guard.steering.retain(|item| !stale(item));
        core_guard.follow_up.retain(|item| !stale(item));
        let removed = before != core_guard.steering.len() + core_guard.follow_up.len();
        if let (true, Some(engine)) = (removed, engine) {
            clear_withdrawn_progress_note(&core_guard, engine);
        }
        removed
    };
    if removed {
        checkpoint_queue_recovery(
            recovery,
            core,
            QueueCheckpoint::Settle {
                operation: "queue_purged",
            },
            None,
        );
    }
    removed
}

/// Withdraw one queued bash completion notice: the kernel read the result
/// before the notice delivered (pids are reused, so the command disambiguates).
pub(crate) fn withdraw_bash_completion_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    notice: &crate::engine::BashConsumedNotice,
    engine: Option<&AgentSessionEngine>,
) {
    let removed = {
        let mut core_guard = core.lock_or_recover();
        let before = core_guard.steering.len() + core_guard.follow_up.len();
        // The front-most match across the two lanes, never the
        // whole set.
        let mut withdrawn = false;
        let mut withdraw_one = |item: &QueuedItem| {
            if !withdrawn && is_bash_completion_notice_for(item, notice) {
                withdrawn = true;
                false
            } else {
                true
            }
        };
        core_guard.steering.retain(&mut withdraw_one);
        core_guard.follow_up.retain(withdraw_one);
        if let Some(engine) = engine {
            clear_withdrawn_progress_note(&core_guard, engine);
        }
        before != core_guard.steering.len() + core_guard.follow_up.len()
    };
    if removed {
        // The withdrawal refreshes the verdict so a consumed notice cannot keep
        // busy=true promising a revive the withdrawn row would replay.
        checkpoint_queue_recovery(
            recovery,
            core,
            QueueCheckpoint::Settle {
                operation: "queue_purged",
            },
            None,
        );
    }
}

/// Whether one queued item is the completion notice for this pid+command
/// (the details carry both — pids alone are reused).
fn is_bash_completion_notice_for(
    item: &QueuedItem,
    notice: &crate::engine::BashConsumedNotice,
) -> bool {
    let Some(row) = item.custom_message.as_ref() else {
        return false;
    };
    if !is_bash_completion_row(row) {
        return false;
    }
    let details = row.get("details").unwrap_or(&Value::Null);
    details.get("pid").and_then(Value::as_u64) == Some(u64::from(notice.pid))
        && details.get("command").and_then(Value::as_str) == Some(notice.command.as_str())
}

/// Whether one queued row is an admitted `[bash-done]` notice: completed
/// bash work whose wake is still pending delivery.
fn is_bash_completion_row(row: &Value) -> bool {
    row.get("customType").and_then(Value::as_str)
        == Some(pa_core::session_engine::messages::ASYNC_BASH_COMPLETION_CUSTOM_TYPE)
}

/// The `[bash-done]` notices still queued for delivery across the
/// steering and follow-up lanes: completed bash work the bash lane will
/// still wake the session for.
pub(crate) fn queued_bash_completion_notices(core: &SessionCore) -> usize {
    core.steering
        .iter()
        .chain(core.follow_up.iter())
        .filter(|item| {
            item.custom_message
                .as_ref()
                .is_some_and(is_bash_completion_row)
        })
        .count()
}
