//! The print run's goal continuation loop: the usage-accounting publication, the
//! in-loop continuation hook, and the driver's queue arms (the in-run shape
//! probed against the TS binary; budget/threshold stops).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pa_agent::agent::Agent;
use pa_agent::types::{AgentEvent, AgentMessage, Message};
use pa_types::session::CustomMessage;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::EventSink;
use crate::session_engine::engine::SessionEngine;
use crate::session_engine::goal_boundary::custom_message_to_loop_row;
use crate::session_engine::goal_continuation::{ContinuationTrigger, GoalContinuationDecision};
use crate::session_engine::goal_driver::UsageOutcome;
use crate::session_engine::provider_adapter::json_round_trip;

/// Collapse whitespace, cap at 160 chars with a trailing `...` (the session-action label form).
fn compact_rlm_text(text: &str, max_length: usize) -> String {
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= max_length {
        return compact;
    }
    let keep = max_length.saturating_sub(3).min(compact.len());
    let mut head = compact[..keep].to_string();
    while head.ends_with(char::is_whitespace) {
        head.pop();
    }
    format!("{head}...")
}

/// The queue lane a minted goal turn was queued through: which preview array it rides in the queue
/// snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueLane {
    Steering,
    FollowUp,
}

/// The goal arm's consult outcome for the composed natural-turn-end hook.
pub(crate) enum NaturalContinuation {
    /// Queued session input owns the boundary (the armed budget steer): no turn mints, the run ends
    /// so the queue drains.
    QueuedInput,
    /// A pending requested compaction consumes the stop: no mint, the boundary consumes the
    /// request.
    RequestedCompaction,
    /// A threshold compaction is due: the loop stops (any owed mint is held for the post-compaction
    /// admission), the boundary compacts.
    ThresholdDue,
    /// Unsettled inline-subagent work holds the mint (TS quiescence): the
    /// deferral is armed on the goal driver, and the quiescence drive
    /// delivers it after the descendants settle.
    HeldForRlmWork,
    /// The goal minted its next continuation row.
    GoalRow(Box<pa_agent::types::AgentMessage>),
    /// No goal work owns the boundary: the autonomous arm may consult.
    FallThrough,
}

/// One queued goal turn's stream bookkeeping.
struct QueuedGoalTurn {
    message: CustomMessage,
    lane: QueueLane,
}

impl QueuedGoalTurn {
    /// The full message text (the queued preview returns the whole normalized text).
    fn preview_text(&self) -> String {
        custom_message_text(&self.message)
    }
}

/// The text of one custom row's content: the plain text, or the text blocks joined.
fn custom_message_text(message: &CustomMessage) -> String {
    match &message.content {
        pa_types::ai::UserContent::Text(text) => text.clone(),
        pa_types::ai::UserContent::Blocks(blocks) => blocks
            .iter()
            .map(|block| match block {
                pa_types::ai::UserContentBlock::Text(text) => text.text.clone(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// The print run's goal surface: the usage accounting, the armed budget
/// steer, the threshold-held continuation, and the queue-phase frames.
pub(crate) struct PrintGoalSurface {
    json_mode: bool,
    sink: EventSink,
    /// Whether the latest settled turn's usage crossed the goal budget (the driver consumes it).
    budget_crossed: AtomicBool,
    /// The queued goal turn (the armed budget steer or the held continuation).
    queued: Mutex<Option<QueuedGoalTurn>>,
    /// The label of the action the driver is admitting (`None` when nothing is active).
    active_label: Mutex<Option<String>>,
    /// The next queued-turn drain completes its `running` frame at `turn_start`
    /// (the steer drain keeps `agent_start`).
    running_frame_at_turn_start: AtomicBool,
    /// The last `session_action_update` snapshot emitted (unchanged projections stay silent).
    last_action_snapshot: Mutex<Value>,
    /// The last goal state published as a `goal_update` (the publish dedupe).
    last_published_goal: Mutex<pa_types::goal::GoalState>,
}

impl PrintGoalSurface {
    /// A text-mode surface: the goal loop runs, no frames stream.
    pub(crate) fn text() -> Self {
        Self::with_output(/*json_mode*/ false, Arc::new(|_| {}))
    }

    /// A json-mode surface streaming its frames to `sink`.
    pub(crate) fn json(sink: EventSink) -> Self {
        Self::with_output(/*json_mode*/ true, sink)
    }

    fn with_output(json_mode: bool, sink: EventSink) -> Self {
        Self {
            json_mode,
            sink,
            budget_crossed: AtomicBool::new(false),
            queued: Mutex::new(None),
            active_label: Mutex::new(None),
            running_frame_at_turn_start: AtomicBool::new(false),
            last_action_snapshot: Mutex::new(Value::Null),
            last_published_goal: Mutex::new(pa_types::goal::empty_goal_state()),
        }
    }

    fn emit(&self, event: &Value) {
        if self.json_mode {
            (self.sink)(event);
        }
    }

    /// Seed the publish dedupe's baseline: the state at attach time never announces itself.
    pub(crate) async fn seed_publish_baseline(&self, engine: &SessionEngine) {
        *self.last_published_goal.lock().await = engine.goal_state().await;
    }

    /// Publish the current goal state as a `goal_update` when it changed.
    pub(crate) async fn publish_goal_update(&self, engine: &SessionEngine) {
        let goal = engine.goal_state().await;
        let changed = {
            let mut last = self.last_published_goal.lock().await;
            // The dedupe is age-invariant: the timer's age ticks with the wall
            // clock (a boundary between reads must not re-emit an unchanged goal).
            if crate::goals::goal_update_dedupe_projection(&last)
                == crate::goals::goal_update_dedupe_projection(&goal)
            {
                false
            } else {
                *last = goal.clone();
                true
            }
        };
        if changed {
            self.emit(&json!({
                "type": "goal_update",
                "goal": serde_json::to_value(&goal).unwrap_or(Value::Null),
            }));
        }
    }

    /// The queue snapshot frame: an unchanged projection stays silent.
    async fn emit_action_snapshot(&self, snapshot: Value) {
        let mut last = self.last_action_snapshot.lock().await;
        if *last == snapshot {
            return;
        }
        *last = snapshot.clone();
        drop(last);
        self.emit(&json!({ "type": "session_action_update", "actions": snapshot }));
    }

    /// The snapshot of a queue holding one minted goal turn (the queued preview is the full row
    /// text).
    fn queued_snapshot(turn: &QueuedGoalTurn) -> Value {
        let preview = turn.preview_text();
        match turn.lane {
            QueueLane::Steering => json!({
                "queuedCount": 1,
                "steering": [preview],
                "followUps": [],
            }),
            QueueLane::FollowUp => json!({
                "queuedCount": 1,
                "steering": [],
                "followUps": [preview],
            }),
        }
    }

    /// Queue one minted goal turn: the queue snapshot publishes at the moment of the mint.
    async fn queue_turn(&self, turn: QueuedGoalTurn) {
        let snapshot = Self::queued_snapshot(&turn);
        *self.queued.lock().await = Some(turn);
        self.emit_action_snapshot(snapshot).await;
    }

    /// Arm the budget-limit wrap-up steer: the crossing turn's message end
    /// queues it (the `budget_crossed` flag the driver's settle consult reads).
    async fn arm_budget_steer(&self, message: CustomMessage) {
        self.budget_crossed.store(true, Ordering::SeqCst);
        self.queue_turn(QueuedGoalTurn {
            message,
            lane: QueueLane::Steering,
        })
        .await;
    }

    /// Hold the threshold-compaction continuation: the mint precedes the compaction; the held turn
    /// runs as the post-compaction turn.
    async fn hold_threshold_continuation(&self, message: CustomMessage) {
        self.queue_turn(QueuedGoalTurn {
            message,
            lane: QueueLane::FollowUp,
        })
        .await;
    }

    /// The budget-steer read: the crossing's queued turn, consumed once (no
    /// other lane can be mistaken for the armed crossing).
    pub(crate) async fn take_budget_steer(&self) -> Option<CustomMessage> {
        if !self.budget_crossed.swap(false, Ordering::SeqCst) {
            return None;
        }
        let mut queued = self.queued.lock().await;
        match queued.as_ref().map(|turn| turn.lane) {
            Some(QueueLane::Steering) => queued.take().map(|turn| turn.message),
            _ => None,
        }
    }

    /// The driver's threshold-hold read: the continuation the in-loop hook minted ahead of the
    /// boundary's compaction, consumed once.
    pub(crate) async fn take_threshold_continuation(&self) -> Option<CustomMessage> {
        let mut queued = self.queued.lock().await;
        match queued.as_ref().map(|turn| turn.lane) {
            Some(QueueLane::FollowUp) => queued.take().map(|turn| turn.message),
            _ => None,
        }
    }

    async fn emit_action_preparing(&self, label: &str) {
        self.emit_action_phase("preparing", label).await;
    }

    async fn emit_action_committing(&self, label: &str) {
        self.emit_action_phase("committing", label).await;
    }

    async fn emit_action_phase(&self, phase: &str, label: &str) {
        *self.active_label.lock().await = Some(label.to_string());
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "turn", "phase": phase, "label": label },
        }))
        .await;
    }

    /// The `running` phase frame: the agent's `agent_start` of the turn the driver admitted.
    async fn emit_action_running_if_armed(&self) {
        let mut active = self.active_label.lock().await;
        let Some(label) = active.take() else {
            return;
        };
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "turn", "phase": "running", "label": label },
        }))
        .await;
    }

    /// The `session_command` action's phase frame (the snapshot's `active` entry, kind
    /// `session_command`).
    pub(crate) async fn emit_command_phase(&self, phase: &str, label: &str) {
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "session_command", "phase": phase, "label": label },
        }))
        .await;
    }

    /// The queue frame of a session command that scheduled a goal continuation:
    /// the queued preview rides while the command action is still active.
    pub(crate) async fn emit_command_queue_hold(
        &self,
        command_label: &str,
        continuation: &CustomMessage,
    ) {
        let preview = custom_message_text(continuation);
        self.emit_action_snapshot(json!({
            "queuedCount": 1,
            "steering": [],
            "followUps": [preview],
            "active": {
                "kind": "session_command",
                "phase": "running",
                "label": command_label,
            },
        }))
        .await;
    }

    /// The settled command's queue frame: the action completed, the queued continuation stays.
    pub(crate) async fn emit_command_queue_drain(&self, continuation: &CustomMessage) {
        let preview = custom_message_text(continuation);
        self.emit_action_snapshot(json!({
            "queuedCount": 1,
            "steering": [],
            "followUps": [preview],
        }))
        .await;
    }

    /// The empty-projection idle frame (a settled command that scheduled nothing).
    pub(crate) async fn emit_queue_idle(&self) {
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
        }))
        .await;
    }

    /// One durable row's `message_start`/`message_end` pair (rows appended outside the agent loop).
    pub(crate) fn emit_row_pair(&self, row: &CustomMessage) {
        let value = crate::session_engine::headless::custom_row_wire_value(row);
        for event_type in ["message_start", "message_end"] {
            self.emit(&json!({ "type": event_type, "message": value }));
        }
    }

    /// One raw stream event (the session-command events: `compaction_start`, `compaction_end`,
    /// `refine_complete`, `refine_failed`).
    pub(crate) fn emit_stream_event(&self, event: &Value) {
        self.emit(event);
    }

    /// The unconditional goal-state publish: the dedupe baseline follows the published state until
    /// it changes again.
    pub(crate) async fn publish_goal_update_forced(&self, engine: &SessionEngine) {
        let goal = engine.goal_state().await;
        *self.last_published_goal.lock().await = goal.clone();
        self.emit(&json!({
            "type": "goal_update",
            "goal": serde_json::to_value(&goal).unwrap_or(Value::Null),
        }));
    }

    /// Arm the `running`-frame-at-`turn_start` position for the next queued-turn drain.
    pub(crate) fn arm_running_frame_at_turn_start(&self) {
        self.running_frame_at_turn_start
            .store(true, Ordering::SeqCst);
    }

    async fn emit_action_drained(&self) {
        *self.active_label.lock().await = None;
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
        }))
        .await;
    }

    /// Wire the goal usage accounting onto the engine's event feed: settled
    /// non-error turns spend the budget, the crossing arms the steer, every
    /// state change publishes `goal_update`.
    pub(crate) async fn wire_accounting(
        self: &Arc<Self>,
        engine: &Arc<SessionEngine>,
        agent: &Arc<Agent>,
    ) -> pa_agent::agent::Subscription {
        let engine = Arc::clone(engine);
        let surface = Arc::clone(self);
        agent
            .subscribe(move |event, _signal| {
                let engine = Arc::clone(&engine);
                let surface = Arc::clone(&surface);
                Box::pin(async move {
                    if let AgentEvent::MessageEnd {
                        message: AgentMessage::Standard(Message::Assistant(assistant)),
                    } = &event
                        && let Some(wire) =
                            json_round_trip::<_, pa_types::ai::AssistantMessage>(assistant)
                    {
                        // Completed turns spend the budget, and every turn spends its
                        // discarded empty attempts; the crossing flips the goal to
                        // `budget_limited` and arms the steer.
                        if let Some(usage) =
                            crate::session_engine::rlm_usage::chargeable_turn_usage(&wire)
                        {
                            // The message identity for the double-counting guard: the loop does
                            // not assign message ids in-process.
                            let message_id = format!("a-{}", wire.timestamp);
                            // Goal accounting must not interrupt the loop; a failed persist
                            // only warns.
                            let outcome = engine.record_goal_usage(&message_id, &usage).await;
                            surface.publish_goal_update(&engine).await;
                            match outcome {
                                Ok(UsageOutcome::BudgetReached) => {
                                    if let Some(steer) = engine.goal_budget_limit_steer().await {
                                        surface.arm_budget_steer(steer).await;
                                    }
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    eprintln!(
                                        "pa-cli: goal usage accounting persist failed: {error:#}"
                                    );
                                }
                            }
                        }
                    }
                    if matches!(event, AgentEvent::AgentStart)
                        && !surface.running_frame_at_turn_start.load(Ordering::SeqCst)
                    {
                        surface.emit_action_running_if_armed().await;
                    }
                    if matches!(event, AgentEvent::TurnStart)
                        && surface
                            .running_frame_at_turn_start
                            .swap(false, Ordering::SeqCst)
                    {
                        surface.emit_action_running_if_armed().await;
                    }
                    // A kernel-side `goal.complete`/`goal.create` mid-turn publishes at the moment
                    // it happened.
                    surface.publish_goal_update(&engine).await;
                    Ok(())
                })
            })
            .await
    }

    /// The goal arm of the natural-turn-end consult: queued input (the
    /// armed steer) and a compaction due gate the mint; an owning goal
    /// defers behind unsettled descendant work, an ownerless boundary
    /// drops its deferral; the threshold arm mints ahead of the
    /// compaction and holds it; an active goal mints its next
    /// continuation turn inside the same agent run.
    pub(crate) async fn natural_continuation(
        &self,
        engine: &Arc<SessionEngine>,
        model: &pa_types::ai::Model,
        unsettled_rlm_work: bool,
    ) -> NaturalContinuation {
        // Queued session input owns the boundary before any goal work — the armed budget steer ends
        // the run so the queue drains it.
        if self.queued.lock().await.is_some() {
            return NaturalContinuation::QueuedInput;
        }
        if engine.turn_boundary.compaction_scheduled().await {
            return NaturalContinuation::RequestedCompaction;
        }
        // The threshold arm reads the crossing before the consult: a crossing turn
        // mints BEFORE the loop stops; the boundary compacts, and the driver runs
        // the held turn post-compaction.
        let threshold_due = engine.session.auto_compaction_due(model).await;
        match engine
            .consult_goal_continuation(ContinuationTrigger::TurnEnd, unsettled_rlm_work)
            .await
        {
            GoalContinuationDecision::Owed => NaturalContinuation::HeldForRlmWork,
            GoalContinuationDecision::Minted { message, .. } => {
                self.publish_goal_update(engine).await;
                if threshold_due {
                    self.hold_threshold_continuation(*message).await;
                    return NaturalContinuation::ThresholdDue;
                }
                // The natural continuation: the goal's context turn runs as the next
                // turn of the same run; a row that cannot convert drops the mint.
                engine.clear_pending_goal_continuation().await;
                match custom_message_to_loop_row(&message) {
                    Some(row) => NaturalContinuation::GoalRow(Box::new(row)),
                    None => NaturalContinuation::FallThrough,
                }
            }
            GoalContinuationDecision::NotOwned
            | GoalContinuationDecision::NothingOwed
            | GoalContinuationDecision::NotMinted { .. } => {
                if threshold_due {
                    NaturalContinuation::ThresholdDue
                } else {
                    NaturalContinuation::FallThrough
                }
            }
        }
    }

    /// The settled boundary's goal drain: the held continuation and the armed
    /// budget steer run as this invocation's follow-up turns; a turn that
    /// still ends in a terminal error fails an active goal. Returns
    /// whether any turn ran (the drive loop re-enters quiescence for
    /// whatever the turns left behind).
    pub(crate) async fn drive_boundary(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::session_engine::headless::boundary::TurnBoundary,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: std::path::PathBuf,
    ) -> Result<bool, String> {
        let mut ran = false;
        loop {
            if let Some(message) = self.take_threshold_continuation().await {
                // A goal that went inactive mid-turn drops its queued continuation.
                if engine.goal_state().await.status == pa_types::goal::GoalStatus::Active {
                    self.run_queued_turn(
                        engine,
                        boundary,
                        model,
                        api_key.clone(),
                        global_harness_dir.clone(),
                        &message,
                    )
                    .await?;
                    ran = true;
                    continue;
                }
            }
            if let Some(steer) = self.take_budget_steer().await {
                self.run_queued_turn(
                    engine,
                    boundary,
                    model,
                    api_key.clone(),
                    global_harness_dir.clone(),
                    &steer,
                )
                .await?;
                ran = true;
                continue;
            }
            if let Some(message) =
                crate::session_engine::headless::autonomous::latest_assistant_error(engine).await
            {
                engine
                    .fail_goal_for_terminal_error(message.as_deref())
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                self.publish_goal_update(engine).await;
            }
            if let Some(wake_at) = engine.take_goal_backoff_wake_at().await {
                tokio::time::sleep(std::time::Duration::from_millis(
                    wake_at.saturating_sub(crate::autonomous::now_millis()),
                ))
                .await;
                boundary
                    .admit_continuation(
                        engine,
                        model,
                        api_key.clone(),
                        crate::session_engine::goal_driver::GOAL_BACKOFF_WAKE_MARKER_TEXT,
                        global_harness_dir.clone(),
                    )
                    .await?;
                ran = true;
                continue;
            }
            return Ok(ran);
        }
    }

    /// Admit a session command's scheduled continuation (a `/goal` start or resume)
    /// as the print invocation's next run, with the command surface's frame order.
    pub(crate) async fn run_session_command_continuation(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::session_engine::headless::boundary::TurnBoundary,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: std::path::PathBuf,
        message: &CustomMessage,
    ) -> Result<(), String> {
        let label = compact_rlm_text(&custom_message_text(message), 160);
        self.arm_running_frame_at_turn_start();
        self.emit_action_preparing(&label).await;
        self.emit_action_committing(&label).await;
        boundary
            .run_pre_turn(engine, model, api_key.clone())
            .await?;
        engine
            .session
            .prompt_injected_message(message)
            .await
            .map_err(|error| format!("{error:#}"))?;
        engine.session.agent().wait_for_idle().await;
        boundary
            .run_at_settled_turn(engine, model, api_key.clone(), global_harness_dir)
            .await?;
        if let Some(error_message) =
            crate::session_engine::headless::autonomous::latest_assistant_error(engine).await
        {
            engine
                .fail_goal_for_terminal_error(error_message.as_deref())
                .await
                .map_err(|error| format!("{error:#}"))?;
            self.publish_goal_update(engine).await;
        }
        self.emit_action_drained().await;
        Ok(())
    }

    /// Admit one queued goal turn as the print invocation's next run (the queue
    /// drain): the phase frames bookend the turn.
    pub(crate) async fn run_queued_turn(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::session_engine::headless::boundary::TurnBoundary,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: std::path::PathBuf,
        message: &CustomMessage,
    ) -> Result<(), String> {
        // The queued goal turn's run completes its admission: the held continuation
        // leaves the hold, so the pending guard releases before the next consult.
        engine.clear_pending_goal_continuation().await;
        let label = compact_rlm_text(&custom_message_text(message), 160);
        self.emit_action_preparing(&label).await;
        self.emit_action_committing(&label).await;
        boundary
            .run_pre_turn(engine, model, api_key.clone())
            .await?;
        engine
            .session
            .prompt_injected_message(message)
            .await
            .map_err(|error| format!("{error:#}"))?;
        engine.session.agent().wait_for_idle().await;
        self.emit_action_drained().await;
        boundary
            .run_at_settled_turn(engine, model, api_key, global_harness_dir)
            .await?;
        Ok(())
    }
}
