//! The input handlers behind dispatch: prompt delivery, queue
//! operations, and agent-message delivery.
use pa_types::sync::MutexExt;
use serde_json::Value;

use super::{
    AGENT_MESSAGE_SOURCE,
    AgentFamilyRelationship,
    AgentMessagePromptPayload,
    DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION,
    Lane,
    QUEUED_INPUT_SUSPENDED,
    QueueCheckpoint,
    QueuePriority,
    QueuedItem,
    TurnPolicy,
    Worker,
    enqueue_priority,
    json,
    oneshot,
    parse_custom_message,
    parse_prompt_images,
    response_success,
    sender_is_child_of,
};
use crate::protocol::{DaemonResponse, response_failure};

/// One admitted agent-message delivery: the checkpoint operation name
/// (TS's steer/follow-up queue string), the queue-projection snapshot to
/// push, and the receipt the caller answers with (and, for cloud-keyed
/// deliveries, durably records under the request id).
struct AgentMessageAdmission {
    operation: &'static str,
    snapshot: crate::types::SessionActionSnapshot,
    receipt: Value,
    /// The sender's live id when this delivery is one of this session's
    /// RLM children replying (the settle watcher's no-reply suppression).
    /// The callers apply it: the unkeyed path at admission (its TS
    /// acceptance semantics — no rollback exists), the keyed path only
    /// after the durable commit.
    child_reply: Option<String>,
}

/// The outcome of one delivery admission: queued on a push lane (the
/// caller checkpoints and finishes it), or stored in the digest inbox
/// (the inbox append is already durable and the batch notice already
/// queued; the caller answers the `digest` receipt).
enum AgentMessageLaneOutcome {
    Queued(Box<AgentMessageAdmission>),
    Digested {
        receipt: Value,
        child_reply: Option<String>,
    },
}

impl Worker {
    pub(crate) async fn handle_prompt(&self, payload: &Value, wait: bool) -> DaemonResponse {
        if let Err(response) = self.require_created("prompt") {
            return response;
        }
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // TS has no empty check; this port still rejects a prompt with neither text nor images.
        let images = parse_prompt_images(payload);
        if message.is_empty() && images.is_empty() {
            return response_failure(None, "prompt", "Prompt cannot be empty", None);
        }
        let streaming_behavior = payload.get("streamingBehavior").and_then(Value::as_str);
        let custom_message = match parse_custom_message(payload.get("customMessage")) {
            Ok(custom_message) => custom_message,
            Err(error) => return response_failure(None, "prompt", &error, None),
        };
        // The reserved child-status kinds are daemon provenance: a prompt row
        // claiming one is always a spoof — answered loudly, never parked.
        if let Some(row) = custom_message.as_ref()
            && crate::child_status_notices::is_reserved_child_status_custom_type(row)
        {
            return response_failure(
                None,
                "prompt",
                &crate::child_status_notices::reserved_intake_error(),
                None,
            );
        }
        // TS daemon prompts map `resumeIfIdle` to
        // `command.streamingBehavior !== undefined`: while the queued-input
        // suspension is set (post `abort`/manual `compact`), a plain prompt
        // on an idle session is rejected with the TS admission error and a
        // prompt carrying `streamingBehavior` resumes the suspension
        // (TS `_prompt`'s `_resumeSessionInputAdmission()` +
        // `_assertSessionActionAdmissionAvailable()` pair).
        {
            let mut core = self.core.lock_or_recover();
            if core.queued_input_suspended && !core.busy {
                if streaming_behavior.is_none() {
                    drop(core);
                    return response_failure(
                        None,
                        if wait { "prompt_and_wait" } else { "prompt" },
                        QUEUED_INPUT_SUSPENDED,
                        None,
                    );
                }
                core.queued_input_suspended = false;
            }
        }
        // The prompt-admission bookkeeping (wave b9): a prompt carrying an
        // admission id registers it worker-side; the queued item carries
        // it so the turn runner clears the admission at settle.
        let admission_id = payload
            .get("admissionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        if let Some(admission_id) = &admission_id {
            self.register_prompt_admission(admission_id);
        }
        let (done_tx, done_rx) = oneshot::channel();
        let done = if wait { Some(done_tx) } else { None };
        let (snapshot, queued_behind_work) = {
            let mut core = self.core.lock_or_recover();
            // TS commits before accepting the prompt into its action queue.
            // Hold the queue lock across this transition and enqueue so a
            // cancellation cannot mistake an accepted prompt for waiting.
            if let Some(id) = &admission_id
                && !self.prompt_admissions.commit(id)
            {
                return response_failure(
                    None,
                    if wait { "prompt_and_wait" } else { "prompt" },
                    "Prompt admission was cancelled.",
                    None,
                );
            }
            // An idle session runs the prompt immediately: the lane is the
            // work hand-off, not a queue, so the projection did not change
            // (TS prompt admission with queueIfBusy=false never queues).
            let queued_behind_work = core.busy;
            let lane = match streaming_behavior {
                Some("steer") => Lane::Steering,
                // An idle session's prompt IS the next run, so it takes the steering
                // lane — otherwise a steering delivery arriving in the same window would
                // jump the prompt's turn.
                Some(_) | None => {
                    if core.busy {
                        Lane::FollowUp
                    } else {
                        Lane::Steering
                    }
                }
            };
            // This RPC command is human-origin only for a plain user row.
            // Caller-supplied custom rows never gain human priority.
            let item = QueuedItem {
                priority: if custom_message.is_some() {
                    QueuePriority::Background
                } else {
                    QueuePriority::Human
                },
                preview: None,
                message: message.to_string(),
                custom_message,
                agent_message: None,
                queue_key: None,
                admission_id: admission_id.clone(),
                images: images.clone(),
                done,
                queue_visible: queued_behind_work,
                policy: if queued_behind_work {
                    TurnPolicy::Queued
                } else {
                    TurnPolicy::Direct
                },
                forced_batch: false,
                traceparent: traceparent_of(payload),
            };
            if super::stop_state::is_typed_prompt(&item) {
                core.stop.note_typed_prompt();
            }
            match lane {
                Lane::Steering => enqueue_priority(&mut core.steering, item),
                Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
            }
            let snapshot = Self::snapshot_locked(&core);
            (snapshot, queued_behind_work)
        };
        // The admission checkpoint: the admitted prompt is undelivered
        // live work until its turn settles.
        self.checkpoint_queue(QueueCheckpoint::Admitted {
            operation: "prompt_accepted",
        });
        if queued_behind_work {
            let _ = self.emit_action_update(&snapshot);
        }
        self.work_notify.notify_one();
        if !wait {
            return response_success(None, "prompt", None);
        }
        match done_rx.await {
            Ok(settle) => match settle.wire_error() {
                None => response_success(None, "prompt_and_wait", None),
                Some(error) => response_failure(None, "prompt_and_wait", &error, None),
            },
            Err(_) => response_failure(None, "prompt_and_wait", "Prompt did not complete", None),
        }
    }

    pub(crate) fn handle_queue(&self, payload: &Value, lane: Lane) -> DaemonResponse {
        if let Err(response) = self.require_created(lane.as_str()) {
            return response;
        }
        // These commands are resume sites: an admitted turn with
        // `wake: "immediate"` resumes the suspension.
        self.resume_queued_input();
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let custom_message = match parse_custom_message(payload.get("customMessage")) {
            Ok(custom_message) => custom_message,
            Err(error) => return response_failure(None, lane.as_str(), &error, None),
        };
        // The reserved child-status kinds are daemon provenance: a caller-supplied
        // row claiming one is answered loudly, never parked. The daemon's own
        // notice injection rides this command with the one-shot capability.
        if let Some(row) = custom_message.as_ref()
            && crate::child_status_notices::is_reserved_child_status_custom_type(row)
        {
            let minted = crate::child_status_notices::consume(
                payload.get("rlmNoticeNonce").and_then(Value::as_str),
            );
            if !minted {
                return response_failure(
                    None,
                    lane.as_str(),
                    &crate::child_status_notices::reserved_intake_error(),
                    None,
                );
            }
        }
        let mut core = self.core.lock_or_recover();
        let images = parse_prompt_images(payload);
        let item = QueuedItem {
            priority: if custom_message.is_some() {
                QueuePriority::Background
            } else {
                QueuePriority::Human
            },
            preview: None,
            message: message.to_string(),
            custom_message,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images,
            done: None,
            queue_visible: true,
            policy: TurnPolicy::Queued,
            forced_batch: false,
            traceparent: traceparent_of(payload),
        };
        if super::stop_state::is_typed_prompt(&item) {
            core.stop.note_typed_prompt();
        }
        match lane {
            Lane::Steering => enqueue_priority(&mut core.steering, item),
            Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
        }
        let snapshot = Self::snapshot_locked(&core);
        drop(core);
        // The queue-write checkpoint: an undelivered lane is live work. The
        // operation names are TS's journal strings, so the journals stay
        // comparable record-for-record.
        let queued_operation = match lane {
            Lane::Steering => "steer_queued",
            Lane::FollowUp => "follow_up_queued",
        };
        self.checkpoint_queue(QueueCheckpoint::Admitted {
            operation: queued_operation,
        });
        let _ = self.emit_action_update(&snapshot);
        self.work_notify.notify_one();
        let command = if lane == Lane::Steering {
            "steer"
        } else {
            "follow_up"
        };
        response_success(None, command, Some(json!({ "queued": true })))
    }

    /// Agent-to-agent delivery: render the `[agent-message from ...]` prompt and queue
    /// it on the requested lane with the `agent_message` custom row (the turn renders
    /// the collapsed card). Answers `queued` when running, else `delivered`.
    ///
    /// A delivery carrying `cloudRequestId` (the cross-boundary family
    /// exchange) is idempotent by that request id: the receiver inbox
    /// durably admits the request id in the SAME flush as the queue
    /// snapshot that made the message visible, so a replayed duplicate
    /// answers the recorded receipt instead of enqueueing a second
    /// visible message.
    pub(crate) fn handle_worker_deliver_message(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("worker_deliver_message") {
            return response;
        }
        if let Some(request_id) = payload
            .get("cloudRequestId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            return self.handle_worker_deliver_cloud_message(payload, request_id);
        }
        let admission = match self.admit_agent_message_into_lane(payload, true) {
            Ok(AgentMessageLaneOutcome::Queued(admission)) => *admission,
            Ok(AgentMessageLaneOutcome::Digested {
                receipt,
                child_reply,
            }) => {
                // A digested reply from a child is still the child's
                // reply (TS marks it before the lane decision).
                if let Some(child) = &child_reply {
                    self.engine.mark_child_reply(child);
                }
                return response_success(None, "worker_deliver_message", Some(receipt));
            }
            Err(response) => return response,
        };
        // The local path's reply mark lands at admission (TS
        // `acceptAgentSessionMessage` acceptance semantics — the local
        // path has no rollback).
        if let Some(child) = &admission.child_reply {
            self.engine.mark_child_reply(child);
        }
        // The delivery checkpoint (busy=true): the queued agent message is
        // admitted live work — a restart must revive the worker to
        // deliver it (agent-to-agent messages have no client that
        // reopens the session). The operation names are TS's steer/follow-up
        // queue strings, matching the receipt's deliveryMode.
        self.checkpoint_queue(QueueCheckpoint::Admitted {
            operation: admission.operation,
        });
        self.finish_agent_message_delivery(admission)
    }

    /// The cloud-keyed delivery: the request-id admission check, the
    /// enqueue, and the durable admission record are ONE critical section
    /// under the recovery lock, so two concurrent deliveries under the
    /// same request id cannot both become visible, and a crash can never
    /// split the visible message from its request-id admission (the
    /// snapshot and the admission ride one fsync).
    ///
    /// The idempotent answer outranks the admission gates: a replay of an
    /// already-admitted request answers the recorded receipt even when
    /// the session has since paused or filled its lanes — the message is
    /// already admitted, and refusing the duplicate would claim it was
    /// not.
    fn handle_worker_deliver_cloud_message(
        &self,
        payload: &Value,
        request_id: &str,
    ) -> DaemonResponse {
        let mut recovery = self
            .recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The journal opens with the serve loop; a delivery that arrives
        // before it (a directly-dispatched command) opens it now, so the
        // keyed path is never untracked.
        if recovery.is_none() {
            match crate::journal::WorkerRecoveryJournal::open(&self.config.recovery_journal_path) {
                Ok(journal) => *recovery = Some(journal),
                Err(error) => {
                    return response_failure(
                        None,
                        "worker_deliver_message",
                        &format!(
                            "{}: cloud inbox journal: {error:#}",
                            crate::cloud_family::CLOUD_COMMIT_UNCERTAIN
                        ),
                        None,
                    );
                }
            }
        }
        let Some(journal) = recovery.as_mut() else {
            return response_failure(
                None,
                "worker_deliver_message",
                "cloud inbox journal unavailable",
                None,
            );
        };
        if let Some(receipt) = journal.cloud_inbox_receipt(request_id) {
            return response_success(None, "worker_deliver_message", Some(receipt.clone()));
        }
        // The transaction gate: hold the runner's input-pause through the
        // enqueue and the durable commit, so the turn runner cannot
        // consume an item whose admission has not landed (a rollback
        // would then be impossible). The runner reads the pause without
        // holding the core lock, so this ordering cannot deadlock with
        // the recovery -> core discipline the checkpoint shares.
        let pause_id = self
            .input_pauses
            .acquire_internal(&self.config.active_session_id, request_id);
        // The keyed path never takes the digest lane: its idempotence
        // rides the queue checkpoint (the request id commits with the
        // lanes snapshot), and the digest append checkpoints its batch
        // notice under the recovery lock this section already holds.
        let admission = match self.admit_agent_message_into_lane(payload, false) {
            Ok(AgentMessageLaneOutcome::Queued(admission)) => *admission,
            Ok(AgentMessageLaneOutcome::Digested { .. }) => {
                unreachable!("the keyed delivery admits with the digest lane disabled")
            }
            Err(response) => {
                self.input_pauses.release_internal(
                    &pause_id,
                    &self.config.active_session_id,
                    request_id,
                );
                return response;
            }
        };
        // The commit: the lanes snapshot, the busy verdict, and the
        // request-id admission ride ONE digest-sealed transaction line.
        // No receipt is published until it is durable — a commit that
        // reports sync failure is NEVER acknowledged, whatever a
        // subsequent read would see (unsynced bytes are not durability).
        match crate::worker::record_queue_checkpoint_locked(
            journal,
            &self.core,
            QueueCheckpoint::Admitted {
                operation: admission.operation,
            },
            Some((request_id, &admission.receipt)),
        ) {
            Ok(()) => {
                drop(recovery);
                self.input_pauses.release_internal(
                    &pause_id,
                    &self.config.active_session_id,
                    request_id,
                );
                // The reply mark is post-commit: a delivery that
                // committed is a real reply; one that rolls back never
                // suppresses the child's no-reply notice.
                if let Some(child) = &admission.child_reply {
                    self.engine.mark_child_reply(child);
                }
                self.finish_agent_message_delivery(admission)
            }
            Err(error) => {
                // The rollback runs BEFORE the recovery lock and the
                // pause drop: under both, the runner cannot dequeue the
                // uncommitted item and no concurrent checkpoint can
                // snapshot the transient lane. The durable outcome of the
                // failed commit is UNKNOWABLE (the write may or may not
                // have landed) — the answer carries the uncertainty
                // marker, never a receipt and never a plain refusal.
                self.rollback_agent_message_delivery(&admission);
                // Keep the pause held for this worker's remaining lifetime.
                // Its journal is quarantined: the runner cannot consume any
                // previously queued work until a fresh worker syncs and
                // replays the original journal before accepting commands.
                drop(recovery);
                response_failure(
                    None,
                    "worker_deliver_message",
                    &format!(
                        "{}: cloud inbox journal: {error:#}",
                        crate::cloud_family::CLOUD_COMMIT_UNCERTAIN
                    ),
                    None,
                )
            }
        }
    }

    /// Roll back one not-yet-committed delivery admission: remove exactly
    /// the item whose agent-message custom row carries this delivery's
    /// receipt id, from the one lane it was enqueued on. Nothing else in
    /// the lane is touched, and the order of the surviving items is
    /// preserved.
    fn rollback_agent_message_delivery(&self, admission: &AgentMessageAdmission) {
        let Some(receipt_id) = admission.receipt.get("id").and_then(Value::as_str) else {
            return;
        };
        let lane = match admission.operation {
            "steer_queued" => Lane::Steering,
            _ => Lane::FollowUp,
        };
        let mut core = self.core.lock_or_recover();
        let item_is_delivery = |item: &QueuedItem| {
            item.custom_message.as_ref().is_some_and(|row| {
                row.get("customType").and_then(Value::as_str)
                    == Some(pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE)
                    && row.get("details").and_then(|details| details.get("id"))
                        == Some(&json!(receipt_id))
            })
        };
        match lane {
            Lane::Steering => {
                core.steering.retain(|item| !item_is_delivery(item));
            }
            Lane::FollowUp => {
                core.follow_up.retain(|item| !item_is_delivery(item));
            }
        }
    }

    /// The shared delivery admission (TS `sendAgentSessionMessage` ->
    /// `acceptAgentSessionMessage`): the paused and suspended gates, the
    /// sender label and relationship, the rendered prompt, the lane
    /// capacity assert, and the enqueue. Returns the receipt the caller
    /// answers with; the checkpoint (and, for cloud-keyed deliveries, the
    /// request-id admission) is the caller's.
    #[expect(
        clippy::result_large_err,
        reason = "the refusal is the wire `DaemonResponse` the caller sends back unchanged; boxing it only to move it is churn"
    )]
    fn admit_agent_message_into_lane(
        &self,
        payload: &Value,
        digest_lane: bool,
    ) -> Result<AgentMessageLaneOutcome, DaemonResponse> {
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Err(error) =
            pa_core::session_engine::agent_messaging::normalize_agent_session_message(message)
        {
            return Err(response_failure(
                None,
                "worker_deliver_message",
                &error.to_string(),
                None,
            ));
        }
        // The paused gate (TS `sendAgentSessionMessage` refuses with the
        // same error while `agent_messages_pause` holds the flag).
        self.refuse_delivery_if_paused()?;
        let sender = payload.get("sender").cloned().unwrap_or(Value::Null);
        // A child its parent's sweeping Stop ended takes a message only from
        // that parent, whose own check admitted the resume; the message then
        // carries the resumed note (Claude Code's `Fo`).
        let resumed = {
            let mut core = self.core.lock_or_recover();
            if !core.stop.stopped_by_user {
                false
            } else if super::sender_is_parent_of(&sender, &core) {
                core.stop.stopped_by_user = false;
                true
            } else {
                let agent = core
                    .rlm_child_id
                    .clone()
                    .unwrap_or_else(|| core.active_session_id.clone());
                return Err(response_failure(
                    None,
                    "worker_deliver_message",
                    &pa_core::session_engine::rlm_stop::ResumeRefusal::NotMain.text(&agent),
                    None,
                ));
            }
        };
        // An agent message wakes a suspended idle session (upstream #1646):
        // after an abort or manual compact, a child's completion reply to its
        // idle parent must start the parent's turn, not bounce off the
        // suspension (TS v0.9.8 `acceptAgentMessagePrompt` passed
        // `resumeIfIdle: false` and stranded it until a human typed). A
        // busy or compacting session keeps the delivery parked behind the
        // suspension, as before.
        {
            let mut core = self.core.lock_or_recover();
            if core.queued_input_suspended && !core.busy && !core.compacting {
                core.queued_input_suspended = false;
            }
        }
        // A delivery from one of this session's RLM children counts as the
        // child's reply: the settle watcher's no-reply suppression is
        // applied by the CALLER (the unkeyed path at admission, the keyed
        // path after the durable commit).
        let child_reply = sender
            .get("activeSessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        // Sender label precedence (TS `createAgentSessionMessagePrompt`):
        // session name, session id, active session id, client id.
        let sender_name = ["sessionName", "sessionId", "activeSessionId", "clientId"]
            .iter()
            .find_map(|key| sender.get(*key).and_then(Value::as_str))
            .unwrap_or("unknown")
            .to_string();
        // The relationship label derives from the sender's durable parent edge,
        // never the runtime kind alone: a subagent spawned by a DIFFERENT parent
        // is not this session's child.
        let from_relationship = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sender_is_child_of(&sender, &core).then_some(AgentFamilyRelationship::Child)
        };
        // The digest inbox lane (swarm PR C/D): the receiving worker owns
        // the lane. The daemon-side controller (hysteresis over per-session
        // counters) decides before each delivery; senders never choose. On
        // the digest lane the payload lands in the durable inbox and one
        // coalesced notice per batch wakes the recipient — the receipt
        // answers `digest`. Parent-to-child instructions always stay push.
        let message_id =
            pa_core::session_engine::agent_messaging::create_agent_session_message_id();
        let routed = if digest_lane {
            self.agent_digest.route_inbound_message(
                &message_id,
                message,
                &sender,
                from_relationship.map(|relationship| relationship.as_str()),
            )
        } else {
            Ok(None)
        };
        match routed {
            Ok(Some(digest)) => {
                let mut receipt = json!({
                    "id": message_id,
                    "source": AGENT_MESSAGE_SOURCE,
                    "target": digest.get("target").cloned().unwrap_or(Value::Null),
                    "message": message,
                    "deliveryMode": "steer",
                    "deliveryStatus": "digest",
                    "digestAt": digest.get("digestAt").cloned().unwrap_or(Value::Null),
                });
                if !sender.is_null() {
                    receipt["from"] = json!(sender);
                }
                return Ok(AgentMessageLaneOutcome::Digested {
                    receipt,
                    child_reply,
                });
            }
            // A failed durable append answers the delivery failure (TS
            // `appendCustomEntryWithRollback` throws): the message was NOT
            // digested and must not vanish on restart.
            Err(error) => {
                return Err(response_failure(
                    None,
                    "worker_deliver_message",
                    &error.to_string(),
                    None,
                ));
            }
            Ok(None) => {}
        }
        // One acceptance time: the prompt's `Sent:` stamp (upstream #1189)
        // and the receipt's delivered/queued time.
        let timestamp = crate::util::now_iso();
        let prompt = pa_core::session_engine::agent_messaging::create_agent_session_message_prompt(
            &AgentMessagePromptPayload {
                message: message.to_string(),
                sender_name,
                from_relationship,
                sent_at: Some(timestamp.clone()),
            },
        );
        let prompt = if resumed {
            pa_core::session_engine::rlm_stop::resumed_prompt(&prompt)
        } else {
            prompt
        };
        let lane = if payload.get("deliveryMode").and_then(Value::as_str) == Some("follow_up") {
            Lane::FollowUp
        } else {
            Lane::Steering
        };
        let (id, queued, snapshot, target) = {
            let (mut core, inputs) = self.summary_inputs();
            let pending = core.steering.len() + core.follow_up.len();
            if let Err(error) =
                pa_core::session_engine::agent_messaging::assert_agent_message_queue_capacity(
                    pending,
                    DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION,
                )
            {
                // A rejected delivery records no arrival: the queue-cap
                // retries must not pin the controller's pending-pressure
                // EMA above the recovery half-threshold (an auto session
                // would stay flipped to digest while every send fails).
                drop(core);
                return Err(response_failure(
                    None,
                    "worker_deliver_message",
                    &error.to_string(),
                    None,
                ));
            }
            let id = message_id;
            let queued = core.busy;
            let summary = self.summary_locked(&core, inputs);
            // The receiving session's endpoint: the receipt's `target`
            // and the delivered row's `details.target` share the one
            // shape.
            let mut target = json!({
                "activeSessionId": summary.active_session_id.clone().unwrap_or_default(),
                "sessionId": summary.session_id,
                "runtimeKind": summary
                    .runtime_kind
                    .clone()
                    .unwrap_or_else(|| "top-level".to_string()),
            });
            if let Some(name) = summary.session_name.filter(|name| !name.is_empty()) {
                target["sessionName"] = json!(name);
            }
            // The queued turn carries the `agent_message` row so the transcript renders
            // the collapsed card, while the row's `content` IS the rendered prompt —
            // the model context stays byte-identical to the plain-prompt delivery.
            let custom_message =
                pa_core::session_engine::agent_messaging::create_agent_session_message_row(
                    &pa_core::session_engine::agent_messaging::AgentSessionMessageRowPayload {
                        id: &id,
                        prompt: &prompt,
                        message,
                        from: &sender,
                        from_relationship,
                        target: Some(&target),
                        timestamp: crate::util::now_ms(),
                    },
                );
            let item = QueuedItem {
                priority: QueuePriority::Background,
                // The labeled queue-strip row: "Agent message
                // received: <details.message>".
                preview: Some(format!(
                    "{}: {message}",
                    pa_core::session_engine::agent_messaging::AGENT_MESSAGE_RECEIVED_PREVIEW_LABEL
                )),
                message: prompt,
                custom_message: Some(custom_message),
                // The agent-message marker: `agent_messages_clear` /
                // `agent_messages_pause` remove exactly these items.
                agent_message: Some(message.to_string()),
                queue_key: None,
                admission_id: None,
                images: Vec::new(),
                done: None,
                queue_visible: true,
                policy: TurnPolicy::Injected,
                forced_batch: false,
                traceparent: None,
            };
            match lane {
                Lane::Steering => enqueue_priority(&mut core.steering, item),
                Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
            }
            let snapshot = Self::snapshot_locked(&core);
            (id, queued, snapshot, target)
        };
        // The push lane's ACCEPTED arrival records here — after the
        // queue-cap admission above — and outside the core lock (the
        // controller's evaluate takes counters-then-core; taking the
        // counters mutex while holding the core lock would invert that
        // order). The checkpoint, projection push, and runner wake are
        // the callers' (the keyed path commits them durably first).
        self.agent_digest.record_arrival(crate::util::now_ms());
        let mut receipt = json!({
            "id": id,
            "source": AGENT_MESSAGE_SOURCE,
            "target": target,
            "message": message,
            // TS receipts always report `steer`; the follow-up lane is the
            // Rust extension for queue-behind-current-work delivery.
            "deliveryMode": if lane == Lane::FollowUp { "follow_up" } else { "steer" },
        });
        if queued {
            receipt["deliveryStatus"] = json!("queued");
            receipt["queuedAt"] = json!(timestamp);
        } else {
            receipt["deliveryStatus"] = json!("delivered");
            receipt["deliveredAt"] = json!(timestamp);
        }
        if !sender.is_null() {
            receipt["from"] = json!(sender);
        }
        Ok(AgentMessageLaneOutcome::Queued(Box::new(
            AgentMessageAdmission {
                operation: match lane {
                    Lane::Steering => "steer_queued",
                    Lane::FollowUp => "follow_up_queued",
                },
                snapshot,
                receipt,
                child_reply,
            },
        )))
    }

    /// The post-checkpoint delivery tail: the queue-projection push, the
    /// runner wake, and the receipt answer.
    fn finish_agent_message_delivery(&self, admission: AgentMessageAdmission) -> DaemonResponse {
        let _ = self.emit_action_update(&admission.snapshot);
        self.work_notify.notify_one();
        response_success(None, "worker_deliver_message", Some(admission.receipt))
    }
}

/// The submitting client's trace context a prompt command carries
/// (`traceparent`, a valid W3C value only).
fn traceparent_of(payload: &Value) -> Option<String> {
    payload
        .get(pa_types::trace_context::TRACEPARENT_FIELD)
        .and_then(Value::as_str)
        .filter(|value| pa_types::trace_context::TraceContext::parse(value).is_some())
        .map(str::to_string)
}

#[cfg(test)]
mod trace_tests {
    use serde_json::json;

    use super::traceparent_of;

    /// A prompt's traceparent rides its queued item only when it parses; a
    /// malformed or non-string value is dropped rather than propagated.
    #[test]
    fn only_a_valid_traceparent_rides_the_queued_item() {
        let valid = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        assert_eq!(
            traceparent_of(&json!({ "message": "x", "traceparent": valid })),
            Some(valid.to_string())
        );
        assert_eq!(traceparent_of(&json!({ "message": "x" })), None);
        assert_eq!(traceparent_of(&json!({ "traceparent": "garbage" })), None);
        assert_eq!(traceparent_of(&json!({ "traceparent": 7 })), None);
    }
}
