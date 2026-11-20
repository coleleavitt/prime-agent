//! Owns agent state, the steering/follow-up message queues, event listeners,
//! and the active-run lifecycle. The low-level loop comes from
//! [`crate::agent_loop`]; every event the loop emits is reduced into state here
//! and then awaited by listeners in subscription order.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use crate::abort::{AbortController, AbortSignal};
use crate::agent_loop::{
    AfterToolCallFn,
    AgentEventSink,
    AgentLoopConfig,
    BeforeToolCallFn,
    ConvertToLlmFn,
    GetContinuationMessagesFn,
    PollMessagesFn,
    ShouldStopAfterTurnFn,
    ShouldStopBeforeTurnFn,
    TransformContextFn,
};
use crate::stream::StreamFn;
use crate::types::{
    AgentEvent,
    AgentMessage,
    AgentTool,
    ImageContent,
    Model,
    ThinkingLevel,
    ToolExecutionMode,
    ToolProgressCadence,
    Usage,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueMode {
    All,
    #[default]
    OneAtATime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AgentContinueErrorCode {
    #[error("busy")]
    Busy,
    #[error("nothing-to-continue")]
    NothingToContinue,
}

/// Model that serves the LLM requests of a routed run, with per-request
/// fields clamped for it.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentModelOverride {
    pub model: Model,
    pub thinking_level: ThinkingLevel,
}

/// Typed precondition failure from [`Agent::continue_run`], so callers
/// classify by code instead of message text.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct AgentContinueError {
    pub code: AgentContinueErrorCode,
    message: String,
}

impl AgentContinueError {
    fn new(code: AgentContinueErrorCode, message: impl Into<String>) -> Self {
        AgentContinueError {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone)]
pub struct AgentStateSnapshot {
    pub system_prompt: String,
    pub model: Model,
    pub thinking_level: ThinkingLevel,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub messages: Vec<AgentMessage>,
    pub is_streaming: bool,
    pub streaming_message: Option<AgentMessage>,
    pub pending_tool_calls: HashSet<String>,
    pub error_message: Option<String>,
    /// When each in-flight tool call started (epoch ms, keyed like
    /// `pending_tool_calls`): observers report how long a call has run.
    pub pending_tool_call_started_at: std::collections::HashMap<String, i64>,
}

#[derive(Default)]
pub struct AgentInitialState {
    pub system_prompt: Option<String>,
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    pub tools: Option<Vec<Arc<dyn AgentTool>>>,
    pub messages: Option<Vec<AgentMessage>>,
}

/// Options for constructing an [`Agent`]. The loop's request surface
/// (temperature, max tokens, reasoning, session id, API key) is carried by
/// [`crate::agent_loop::AgentLoopConfig`] / [`crate::stream::StreamRequestOptions`].
#[derive(Default)]
pub struct AgentOptions {
    pub initial_state: AgentInitialState,
    pub convert_to_llm: Option<ConvertToLlmFn>,
    pub transform_context: Option<TransformContextFn>,
    pub stream_fn: Option<StreamFn>,
    pub get_api_key: Option<crate::agent_loop::GetApiKeyFn>,
    pub before_tool_call: Option<BeforeToolCallFn>,
    pub after_tool_call: Option<AfterToolCallFn>,
    pub should_stop_after_turn: Option<ShouldStopAfterTurnFn>,
    pub should_stop_before_turn: Option<ShouldStopBeforeTurnFn>,
    pub get_continuation_messages: Option<GetContinuationMessagesFn>,
    pub steering_mode: Option<QueueMode>,
    pub follow_up_mode: Option<QueueMode>,
    pub session_id: Option<String>,
    /// The transport every request of this agent asks for (TS `AgentOptions.transport`).
    pub transport: Option<crate::types::Transport>,
    pub tool_execution: Option<ToolExecutionMode>,
    /// Auto-continue replies cut off at the output-token limit; `None`
    /// (the default) ends the run on a truncated reply.
    pub length_continuation: Option<crate::agent_loop::LengthContinuation>,
    /// Stop a degenerate looping generation mid-stream; `None` (the
    /// default) streams every response to its natural end.
    pub repetition_guard: Option<crate::repetition_guard::RepetitionGuardConfig>,
    /// Heartbeat cadence for in-flight tool calls; `None` keeps the 60s
    /// default tick.
    pub tool_progress: Option<ToolProgressCadence>,
}

struct MutableAgentState {
    system_prompt: String,
    model: Model,
    thinking_level: ThinkingLevel,
    tools: Vec<Arc<dyn AgentTool>>,
    messages: Vec<AgentMessage>,
    is_streaming: bool,
    streaming_message: Option<Arc<AgentMessage>>,
    /// The in-flight tool calls and their start times (epoch ms).
    pending_tool_calls: std::collections::HashMap<String, i64>,
    error_message: Option<String>,
}

impl Default for MutableAgentState {
    fn default() -> Self {
        MutableAgentState {
            system_prompt: String::new(),
            model: Model::unknown(),
            thinking_level: ThinkingLevel::Off,
            tools: Vec::new(),
            messages: Vec::new(),
            is_streaming: false,
            streaming_message: None,
            pending_tool_calls: std::collections::HashMap::new(),
            error_message: None,
        }
    }
}

struct PendingMessageQueue {
    mode: QueueMode,
    batches: Vec<Vec<AgentMessage>>,
    /// Per batch (aligned with `batches`): whether the host admitted it
    /// (`admit_or_enqueue`: terminal notices, injected rows) rather than
    /// the user queuing it (`steer`/`follow_up`). An abort parks the user's
    /// batches; host batches keep driving the session.
    host: Vec<bool>,
}

impl PendingMessageQueue {
    fn new(mode: QueueMode) -> Self {
        PendingMessageQueue {
            mode,
            batches: Vec::new(),
            host: Vec::new(),
        }
    }

    fn enqueue(&mut self, message: AgentMessageBatch, host: bool) {
        let batch = match message {
            AgentMessageBatch::Single(message) => vec![message],
            AgentMessageBatch::Batch(messages) => messages,
        };
        if !batch.is_empty() {
            self.batches.push(batch);
            self.host.push(host);
        }
    }

    fn has_items(&self) -> bool {
        !self.batches.is_empty()
    }

    fn has_host_items(&self) -> bool {
        self.host.iter().any(|host| *host)
    }

    fn has_user_items(&self) -> bool {
        self.host.iter().any(|host| !*host)
    }

    /// Drain per the queue mode; with `host_only` (the user's batches are
    /// parked by an abort) only host-admitted batches leave the queue.
    fn drain_where(&mut self, host_only: bool) -> Vec<AgentMessage> {
        let take: Vec<bool> = self.host.iter().map(|host| !host_only || *host).collect();
        let mut drained = Vec::new();
        let mut kept_batches = Vec::new();
        let mut kept_host = Vec::new();
        let mut taken_one = false;
        for ((batch, host), eligible) in self.batches.drain(..).zip(self.host.drain(..)).zip(take) {
            let all_mode = self.mode == QueueMode::All;
            if eligible && (all_mode || !taken_one) {
                drained.extend(batch);
                taken_one = true;
            } else {
                kept_batches.push(batch);
                kept_host.push(host);
            }
        }
        self.batches = kept_batches;
        self.host = kept_host;
        drained
    }

    #[cfg(test)]
    fn drain(&mut self) -> Vec<AgentMessage> {
        self.drain_where(false)
    }

    fn clear(&mut self) {
        self.batches.clear();
        self.host.clear();
    }

    fn remove_where(&mut self, predicate: &dyn Fn(&AgentMessage) -> bool) -> Vec<AgentMessage> {
        let mut removed: Vec<AgentMessage> = Vec::new();
        let mut retained: Vec<Vec<AgentMessage>> = Vec::new();
        let mut retained_host: Vec<bool> = Vec::new();
        for (batch, host) in self.batches.drain(..).zip(self.host.drain(..)) {
            if batch.iter().any(predicate) {
                removed.extend(batch);
            } else {
                retained.push(batch);
                retained_host.push(host);
            }
        }
        self.batches = retained;
        self.host = retained_host;
        removed
    }
}

/// One queued batch's text preview: the text of the batch's user
/// messages (text parts concatenated).
fn batch_preview(batch: &[AgentMessage]) -> String {
    batch
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Standard(crate::types::Message::User(user)) => match &user.content {
                crate::types::UserContent::Text(text) => Some(text.clone()),
                crate::types::UserContent::Parts(parts) => {
                    let text: Vec<&str> = parts
                        .iter()
                        .filter_map(|part| match part {
                            crate::types::UserPart::Text(text) => Some(text.text.as_str()),
                            crate::types::UserPart::Image(_) => None,
                        })
                        .collect();
                    (!text.is_empty()).then(|| text.join(" "))
                }
            },
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One or a batch of messages queued through `steer`/`followUp`.
#[expect(
    clippy::large_enum_variant,
    reason = "boxing both arms would complicate every call site for no memory benefit"
)]
pub enum AgentMessageBatch {
    Single(AgentMessage),
    Batch(Vec<AgentMessage>),
}

impl From<AgentMessage> for AgentMessageBatch {
    fn from(message: AgentMessage) -> Self {
        AgentMessageBatch::Single(message)
    }
}

impl From<Vec<AgentMessage>> for AgentMessageBatch {
    fn from(messages: Vec<AgentMessage>) -> Self {
        AgentMessageBatch::Batch(messages)
    }
}

pub enum AgentPromptInput {
    Messages(Vec<AgentMessage>),
    Text {
        text: String,
        images: Vec<ImageContent>,
    },
}

impl AgentPromptInput {
    pub fn text(text: impl Into<String>) -> Self {
        AgentPromptInput::Text {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

impl From<&str> for AgentPromptInput {
    fn from(text: &str) -> Self {
        AgentPromptInput::text(text)
    }
}

impl From<AgentMessage> for AgentPromptInput {
    fn from(message: AgentMessage) -> Self {
        AgentPromptInput::Messages(vec![message])
    }
}

impl From<Vec<AgentMessage>> for AgentPromptInput {
    fn from(messages: Vec<AgentMessage>) -> Self {
        AgentPromptInput::Messages(messages)
    }
}

type AgentEventListener = Arc<
    dyn Fn(AgentEvent, AbortSignal) -> crate::BoxFut<'static, anyhow::Result<()>> + Send + Sync,
>;

/// Rewrites one `MessageEnd` row just before it lands in agent state and
/// before listeners see the event: the session engine installs it to
/// apply rows parked ahead of their landing message (late
/// `agent_message.send` receipts), so live state and the persistence
/// listener's row both carry the rewrite.
pub type MessageEndTransformFn =
    Arc<dyn Fn(AgentMessage) -> crate::BoxFut<'static, AgentMessage> + Send + Sync>;

/// Unsubscribe handle: dropping it does NOT unsubscribe; call
/// [`Subscription::unsubscribe`] explicitly to remove the listener.
pub struct Subscription {
    agent: Option<Arc<AgentInner>>,
    id: u64,
}

impl Subscription {
    /// Remove the listener this handle owns.
    pub async fn unsubscribe(mut self) {
        if let Some(agent) = self.agent.take() {
            agent.remove_listener(self.id).await;
        }
    }
}

struct Shared {
    state: MutableAgentState,
    listeners: Vec<(u64, AgentEventListener)>,
    next_listener_id: u64,
}

struct ActiveRun {
    controller: AbortController,
    idle_tx: watch::Sender<bool>,
    /// Model serving the run when it started; failures stay attributed to
    /// it (TS `ActiveRun.model`). `None` only in the window between a
    /// claimed admission and its executor's first snapshot: the admission
    /// seam claims the run slot without awaiting the shared lock, and
    /// failure attribution falls back to the override/session model there
    /// (the executor backfills this field before the first request).
    model: Option<Model>,
}

/// A claimed run slot (the admission seam's decision outcome): the slot is
/// installed, so exactly one admitted caller owns the next run, and the
/// executor built on the claim settles it through the shared finish path.
pub(crate) struct RunClaim {
    controller: AbortController,
}

/// The admission claim decision (see [`AgentInner::claim_or_enqueue`]):
/// busy takes the batch as steering under the same lock section that
/// observed the busy run; idle claims the slot and hands the batch back as
/// the claimed run's seed.
#[expect(
    clippy::large_enum_variant,
    reason = "the claimed batch rides inline like every other queue path (the `AgentMessageBatch` precedent); boxing this one payload would complicate the seam's only call site for no memory benefit here"
)]
pub(crate) enum ClaimOrEnqueue {
    Claimed {
        claim: RunClaim,
        batch: AgentMessageBatch,
    },
    /// The batch was enqueued as steering for the active run.
    Enqueued,
}

/// The pump-drain decision (see [`AgentInner::claim_or_drain`]).
pub(crate) enum QueuedClaim {
    /// The idle slot was claimed with the drained batches as the run seed.
    Claimed {
        claim: RunClaim,
        messages: Vec<AgentMessage>,
        /// Whether the seed came from the follow-up queue: a steering
        /// seed skips the loop's initial steering poll (it IS the
        /// steering, preserving the queue mode's batching); a follow-up
        /// seed keeps polling steering at the turn's start, like
        /// `continue`'s own drain always did.
        drained_follow_ups: bool,
    },
    /// A run is active; nothing was drained.
    Busy,
    /// Nothing was queued at the claim.
    Empty,
}

pub(crate) struct AgentInner {
    /// Serializes state reduction and listener delivery without holding the
    /// state lock across callbacks that may read or restore that state.
    event_delivery: tokio::sync::Mutex<()>,
    shared: tokio::sync::Mutex<Shared>,
    steering_queue: Mutex<PendingMessageQueue>,
    follow_up_queue: Mutex<PendingMessageQueue>,
    /// The user's queued batches are parked: the last run was aborted with
    /// user rows still queued (TS `runLoop` parks them for the next
    /// prompt). While parked, queue polls, the pump drain, and the
    /// idle-queued wake see only host-admitted batches; the next user
    /// prompt's claim unparks, and its run folds the parked rows.
    user_rows_parked: std::sync::atomic::AtomicBool,
    /// Active-run bookkeeping. A plain mutex: never held across awaits.
    run: Mutex<Option<ActiveRun>>,
    /// Stateful idle-queued wake (the admission seam's pump signal): the
    /// run-finish critical section reflects "leftover steering/follow-up
    /// batches" into it, so a batch that missed the loop's final steering
    /// poll cannot strand. A host-owned pump subscribes through
    /// [`Agent::idle_queued_wake`]; pa-agent never spawns a watcher, so
    /// the signal acts only when a pump is installed.
    idle_queued_tx: watch::Sender<bool>,
    /// Retained receiver keeping the wake channel open when no pump is
    /// subscribed, so an arming is stored even with zero external
    /// subscribers (a fresh clone starts at the current value).
    pub(crate) idle_queued_rx: watch::Receiver<bool>,
    /// Serializes async run admission with idle-only context commits
    /// ([`Agent::reserve_idle`]).
    admission: tokio::sync::Mutex<()>,
    /// An idle reservation is held: the synchronous claims treat the slot
    /// as busy (read and written under the `run` lock).
    idle_reserved: std::sync::atomic::AtomicBool,
    convert_to_llm: ConvertToLlmFn,
    transform_context: Option<TransformContextFn>,
    stream_fn: Option<StreamFn>,
    get_api_key: Option<crate::agent_loop::GetApiKeyFn>,
    before_tool_call: Option<BeforeToolCallFn>,
    after_tool_call: Option<AfterToolCallFn>,
    should_stop_after_turn: Option<ShouldStopAfterTurnFn>,
    should_stop_before_turn: Option<ShouldStopBeforeTurnFn>,
    length_continuation: Option<crate::agent_loop::LengthContinuation>,
    repetition_guard: Option<crate::repetition_guard::RepetitionGuardConfig>,
    /// The natural-turn-end continuation hook: settable after construction so the session engine
    /// can install it. A plain mutex: cloned at run-config build, never held across an await.
    get_continuation_messages: Mutex<Option<GetContinuationMessagesFn>>,
    /// The `MessageEnd` landing transform: settable after construction so
    /// the session engine can install it. A plain mutex: cloned at event
    /// processing entry, never held across an await.
    message_end_transform: Mutex<Option<MessageEndTransformFn>>,
    /// Per-run model override; the owner sets it right before starting a routed run and clears it
    /// before the next dispatch. A plain mutex: read at run-config build, never held across an
    /// await.
    pub(crate) model_override: Mutex<Option<AgentModelOverride>>,
    session_id: Option<String>,
    transport: Option<crate::types::Transport>,
    tool_execution: ToolExecutionMode,
    /// The dropped-tool-call recovery hook (upstream #2530): settable after
    /// construction like the continuation hook; never consulted while
    /// steering or follow-up messages are queued.
    tool_intent_recovery: Mutex<Option<crate::agent_loop::ToolIntentRecoveryFn>>,
    tool_progress: ToolProgressCadence,
}

impl AgentInner {
    async fn remove_listener(self: &Arc<Self>, id: u64) {
        let mut shared = self.shared.lock().await;
        shared
            .listeners
            .retain(|(listener_id, _)| *listener_id != id);
    }
}

impl AgentInner {
    fn has_queued_messages(&self) -> bool {
        self.steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .has_items()
            || self
                .follow_up_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .has_items()
    }

    fn current_signal(&self) -> Option<AbortSignal> {
        let run = self
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        run.as_ref().map(|run| run.controller.signal())
    }

    async fn process_events(self: &Arc<Self>, event: AgentEvent) -> anyhow::Result<()> {
        let _delivery = self.event_delivery.lock().await;
        let message_end_transform = self.message_end_transform.lock().unwrap().clone();
        let mut shared = self.shared.lock().await;
        // The landing transform rewrites a `MessageEnd` row under the same
        // shared lock as the state push: the row lands in state and reaches
        // every listener exactly once, already rewritten.
        let event = match (event, message_end_transform) {
            (AgentEvent::MessageEnd { message }, Some(transform)) => AgentEvent::MessageEnd {
                message: transform(message).await,
            },
            (event, _) => event,
        };

        match &event {
            AgentEvent::MessageStart { message } => {
                shared.state.streaming_message = Some(Arc::new(message.clone()));
            }
            AgentEvent::MessageUpdate { message, .. } => {
                shared.state.streaming_message = Some(Arc::clone(message));
            }
            AgentEvent::MessageEnd { message } => {
                shared.state.streaming_message = None;
                shared.state.messages.push(message.clone());
            }
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                shared
                    .state
                    .pending_tool_calls
                    .insert(tool_call_id.clone(), crate::now_ms());
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                shared.state.pending_tool_calls.remove(tool_call_id);
            }
            AgentEvent::TurnEnd { message, .. } => {
                if let AgentMessage::Standard(crate::types::Message::Assistant(assistant)) = message
                    && let Some(error_message) = &assistant.error_message
                {
                    shared.state.error_message = Some(error_message.clone());
                }
            }
            AgentEvent::AgentEnd { .. } => {
                shared.state.streaming_message = None;
            }
            AgentEvent::AgentStart
            | AgentEvent::TurnStart
            | AgentEvent::ToolExecutionUpdate { .. }
            | AgentEvent::ToolExecutionProgress { .. } => {}
        }

        let Some(signal) = self.current_signal() else {
            return Err(anyhow::anyhow!("Agent listener invoked outside active run"));
        };

        let listeners: Vec<AgentEventListener> = shared
            .listeners
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        drop(shared);
        for listener in listeners {
            listener(event.clone(), signal.clone()).await?;
        }
        Ok(())
    }

    async fn handle_run_failure(self: &Arc<Self>, error: &anyhow::Error, aborted: bool) {
        // Unwrap the loop's empty-turn carrier: the spend rides the wrapper,
        // the failure text is the original error's.
        let (error, discarded_usage) =
            match error.downcast_ref::<crate::agent_loop::response::EmptyTurnRetryFailure>() {
                Some(failure) => (&failure.cause, Some(failure.discarded_usage.clone())),
                None => (error, None),
            };
        let failure_message = {
            let shared = self.shared.lock().await;
            // The model that served the run when it started tags its
            // failures; a mid-run override change cannot re-attribute an
            // in-flight request to a model that never saw it.
            let model = self
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|run| run.model.clone())
                .or_else(|| {
                    self.model_override
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                        .map(|routed| routed.model.clone())
                })
                .unwrap_or_else(|| shared.state.model.clone());
            crate::types::AssistantMessage {
                content: vec![crate::types::AssistantContent::Text(
                    crate::types::TextContent {
                        text: String::new(),
                        text_signature: None,
                    },
                )],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id,
                response_model: None,
                response_id: None,
                diagnostics: if aborted {
                    None
                } else {
                    Some(vec![crate::types::assistant_message_diagnostic(
                        "agent_lifecycle_failure",
                        error,
                        Some(serde_json::json!({ "source": "run_with_lifecycle" })),
                    )])
                },
                usage: Usage::zero(),
                stop_reason: if aborted {
                    crate::types::StopReason::Aborted
                } else {
                    crate::types::StopReason::Error
                },
                error_message: Some(format!("{error:#}")),
                stop_reason_raw: None,
                timestamp: crate::now_ms(),
                discarded_usage,
            }
        };
        {
            let mut shared = self.shared.lock().await;
            shared
                .state
                .error_message
                .clone_from(&failure_message.error_message);
        }
        // TS swallows listener errors on the failure path (`.catch(() => undefined)`).
        let _ = self
            .process_events(AgentEvent::MessageStart {
                message: AgentMessage::Standard(crate::types::Message::Assistant(
                    failure_message.clone(),
                )),
            })
            .await;
        let _ = self
            .process_events(AgentEvent::MessageEnd {
                message: AgentMessage::Standard(crate::types::Message::Assistant(
                    failure_message.clone(),
                )),
            })
            .await;
        let _ = self
            .process_events(AgentEvent::AgentEnd {
                messages: vec![AgentMessage::Standard(crate::types::Message::Assistant(
                    failure_message.clone(),
                ))],
            })
            .await;
    }

    fn snapshot_locked(shared: &Shared) -> crate::types::AgentContext {
        crate::types::AgentContext {
            system_prompt: shared.state.system_prompt.clone(),
            messages: shared.state.messages.clone(),
            tools: shared.state.tools.clone(),
        }
    }

    fn loop_config(
        self: &Arc<Self>,
        shared: &Shared,
        skip_initial_steering_poll: bool,
        model_override: Option<&AgentModelOverride>,
    ) -> AgentLoopConfig {
        let skip_poll = Arc::new(std::sync::Mutex::new(skip_initial_steering_poll));
        let steering_inner = Arc::clone(self);
        let steering = {
            Arc::new(move || {
                let skip_poll = Arc::clone(&skip_poll);
                let inner = Arc::clone(&steering_inner);
                Box::pin(async move {
                    if *skip_poll
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                    {
                        *skip_poll
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
                        return Ok(Vec::new());
                    }
                    let parked = inner
                        .user_rows_parked
                        .load(std::sync::atomic::Ordering::SeqCst);
                    Ok(inner
                        .steering_queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .drain_where(parked))
                }) as crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
            }) as PollMessagesFn
        };
        let follow_up_inner = Arc::clone(self);
        let follow_up = {
            Arc::new(move || {
                let inner = Arc::clone(&follow_up_inner);
                Box::pin(async move {
                    let parked = inner
                        .user_rows_parked
                        .load(std::sync::atomic::Ordering::SeqCst);
                    Ok(inner
                        .follow_up_queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .drain_where(parked))
                }) as crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
            }) as PollMessagesFn
        };
        let continuation = self
            .get_continuation_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let should_stop_after_turn = self.should_stop_after_turn.clone();

        let (model, reasoning) = match model_override {
            Some(routed) => (routed.model.clone(), routed.thinking_level),
            None => (shared.state.model.clone(), shared.state.thinking_level),
        };
        let mut config = AgentLoopConfig::new(model, Arc::clone(&self.convert_to_llm));
        config.api_key = None;
        config.temperature = None;
        config.max_tokens = None;
        config.reasoning = reasoning;
        config.session_id.clone_from(&self.session_id);
        config.transport = self.transport;
        config.transform_context.clone_from(&self.transform_context);
        config.get_api_key.clone_from(&self.get_api_key);
        config.should_stop_after_turn = should_stop_after_turn;
        config
            .should_stop_before_turn
            .clone_from(&self.should_stop_before_turn);
        config.get_steering_messages = Some(steering);
        config.get_follow_up_messages = Some(follow_up);
        config.get_continuation_messages = continuation;
        config.tool_execution = self.tool_execution;
        config.tool_progress = self.tool_progress;
        config.before_tool_call.clone_from(&self.before_tool_call);
        config.after_tool_call.clone_from(&self.after_tool_call);
        config
            .length_continuation
            .clone_from(&self.length_continuation);
        config.repetition_guard = self.repetition_guard;
        let recovery = self
            .tool_intent_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        config.get_tool_intent_recovery = recovery.map(|hook| {
            let inner = Arc::clone(self);
            Arc::new(move |context| {
                // Queued steering or follow-ups own the boundary (TS
                // `hasQueuedMessages() ? undefined : ...`).
                if inner.has_queued_messages() {
                    return Box::pin(async { Ok(None) })
                        as crate::BoxFut<'static, anyhow::Result<Option<AgentMessage>>>;
                }
                hook(context)
            }) as crate::agent_loop::ToolIntentRecoveryFn
        });
        config
    }

    async fn run_with_lifecycle<F, Fut>(self: &Arc<Self>, executor: F) -> anyhow::Result<()>
    where
        F: FnOnce(AbortSignal, Option<AgentModelOverride>) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        // The run's model-override snapshot, read ONCE (TS `ActiveRun.model`
        // + `createLoopConfig`'s `modelOverride` read the same value in
        // the same synchronous block): every LLM request of the run, and its
        // failure attribution, follow this one snapshot, so a concurrent
        // `set_model_override` cannot split the run's model from its
        // request fields or re-attribute an in-flight request to a model
        // that never saw it. Read before claiming: this path expects an
        // idle agent (its callers refuse busy agents first), while the
        // admission seam must never await the shared lock inside its
        // busy/idle decision — the shared lock is held across listener
        // awaits, so a caller holding a serialization lock across an
        // admission could otherwise wait out a live run.
        let run_override: Option<AgentModelOverride> = self
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let run_model = {
            let shared = self.shared.lock().await;
            run_override
                .as_ref()
                .map_or_else(|| shared.state.model.clone(), |routed| routed.model.clone())
        };
        // An idle reservation ([`Agent::reserve_idle`]) holds the admission
        // lock: an async run start waits it out instead of refusing.
        let admission = self.admission.lock().await;
        let Some(claim) = self.claim_run_slot(Some(run_model)) else {
            anyhow::bail!("Agent is already processing.");
        };
        drop(admission);
        self.execute_claimed_run(claim, run_override, executor)
            .await
    }

    /// Claim the idle run slot (the busy/idle decision point): `None` when
    /// a run is active. Synchronous, so a caller deciding busy-vs-idle
    /// does so in ONE critical section on the slot — no second caller can
    /// observe the same idle window (the check-then-act gap of the plain
    /// pre-checks) — and no std guard rides an await.
    pub(crate) fn claim_run_slot(&self, model: Option<Model>) -> Option<RunClaim> {
        let mut run = self
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.slot_taken(run.as_ref()) {
            return None;
        }
        // A user prompt's run: it folds any parked rows (TS `runLoop`).
        self.user_rows_parked
            .store(false, std::sync::atomic::Ordering::SeqCst);
        Some(Self::install_run_locked(&mut run, model))
    }

    /// Whether the run slot is unavailable to a new claim: a run is active,
    /// or an idle reservation ([`Agent::reserve_idle`]) holds the boundary.
    fn slot_taken(&self, run: Option<&ActiveRun>) -> bool {
        run.is_some() || self.idle_reserved.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Install the claimed run into a known-idle slot.
    fn install_run_locked(
        run: &mut std::sync::MutexGuard<'_, Option<ActiveRun>>,
        model: Option<Model>,
    ) -> RunClaim {
        let controller = AbortController::new();
        let (idle_tx, _idle_rx) = watch::channel(false);
        **run = Some(ActiveRun {
            controller: controller.clone(),
            idle_tx,
            model,
        });
        RunClaim { controller }
    }

    /// The admission seam's atomic enqueue-or-admit decision (see
    /// [`Agent::admit_or_enqueue`]): under the run-slot lock, a busy agent
    /// takes the batch as steering right there — the enqueue cannot land
    /// after a finishing run's queue re-check, which happens inside the
    /// same lock — and an idle agent's slot is claimed on the spot.
    pub(crate) fn claim_or_enqueue(&self, batch: AgentMessageBatch) -> ClaimOrEnqueue {
        let mut run = self
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Under an idle reservation the batch waits as steering: the
        // reservation's release arms the idle-queued wake for it.
        if self.slot_taken(run.as_ref()) {
            self.steering_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .enqueue(batch, true);
            return ClaimOrEnqueue::Enqueued;
        }
        let claim = Self::install_run_locked(&mut run, None);
        ClaimOrEnqueue::Claimed { claim, batch }
    }

    /// The pump drain's atomic decision (see [`Agent::admit_queued_turn`]):
    /// a busy agent refuses without touching the queues (a refused drain
    /// preserves every queued batch — never drain-then-lose), and an idle
    /// agent's slot is claimed together with draining the queued batches
    /// as the run's seed (steering first, then follow-ups). The
    /// idle-queued wake reflects whatever survives the drain.
    pub(crate) fn claim_or_drain(&self) -> QueuedClaim {
        let mut run = self
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.slot_taken(run.as_ref()) {
            return QueuedClaim::Busy;
        }
        let parked = self
            .user_rows_parked
            .load(std::sync::atomic::Ordering::SeqCst);
        let wakeable = |queue: &PendingMessageQueue| {
            if parked {
                queue.has_host_items()
            } else {
                queue.has_items()
            }
        };
        let steering = self
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain_where(parked);
        if !steering.is_empty() {
            let leftovers = wakeable(
                &self
                    .steering_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            self.idle_queued_tx.send_modify(|armed| *armed = leftovers);
            let claim = Self::install_run_locked(&mut run, None);
            return QueuedClaim::Claimed {
                claim,
                messages: steering,
                drained_follow_ups: false,
            };
        }
        let follow_ups = self
            .follow_up_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain_where(parked);
        if !follow_ups.is_empty() {
            let leftovers = wakeable(
                &self
                    .follow_up_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            self.idle_queued_tx.send_modify(|armed| *armed = leftovers);
            let claim = Self::install_run_locked(&mut run, None);
            return QueuedClaim::Claimed {
                claim,
                messages: follow_ups,
                drained_follow_ups: true,
            };
        }
        self.idle_queued_tx.send_modify(|armed| *armed = false);
        QueuedClaim::Empty
    }

    /// The post-claim half of `runWithLifecycle`: register streaming, run
    /// the executor, settle failures, then the finish critical section —
    /// clear the slot and, under the same lock, reflect "leftover queued
    /// batches" into the idle-queued wake, so a batch that missed the
    /// loop's final steering poll (or a stop hook that skipped the polls)
    /// cannot strand between the final poll and the idle transition. The
    /// wake is re-armed on every finish with a non-empty queue, so a
    /// subscribed pump converges without spinning. An aborted run never
    /// arms it: the abort parks the queued rows, and the next prompt's run
    /// folds them (TS `runLoop`), so the pump must not restart the turn the
    /// user just stopped.
    async fn execute_claimed_run<F, Fut>(
        self: &Arc<Self>,
        claim: RunClaim,
        run_override: Option<AgentModelOverride>,
        executor: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(AbortSignal, Option<AgentModelOverride>) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        let run_signal = claim.controller.signal();
        let finish_signal = claim.controller.signal();

        {
            let mut shared = self.shared.lock().await;
            shared.state.is_streaming = true;
            shared.state.streaming_message = None;
            shared.state.error_message = None;
        }

        let result = executor(run_signal, run_override).await;
        if let Err(error) = &result {
            let aborted = self
                .current_signal()
                .is_some_and(|signal| signal.is_aborted());
            self.handle_run_failure(error, aborted).await;
        }

        {
            let mut shared = self.shared.lock().await;
            shared.state.is_streaming = false;
            shared.state.streaming_message = None;
            shared.state.pending_tool_calls.clear();
        }
        {
            let mut run = self
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(active) = run.take() {
                let steering = self
                    .steering_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let follow_ups = self
                    .follow_up_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let user_rows = steering.has_user_items() || follow_ups.has_user_items();
                let parked = user_rows
                    && (finish_signal.is_aborted()
                        || self
                            .user_rows_parked
                            .load(std::sync::atomic::Ordering::SeqCst));
                self.user_rows_parked
                    .store(parked, std::sync::atomic::Ordering::SeqCst);
                let wake = if parked {
                    steering.has_host_items() || follow_ups.has_host_items()
                } else {
                    steering.has_items() || follow_ups.has_items()
                };
                drop((steering, follow_ups));
                self.idle_queued_tx.send_modify(|armed| *armed = wake);
                let _ = active.idle_tx.send(true);
            }
        }
        result
    }

    async fn run_prompt_messages(
        self: &Arc<Self>,
        messages: Vec<AgentMessage>,
        skip_initial_steering_poll: bool,
    ) -> anyhow::Result<()> {
        self.run_prompt_messages_with_start_signal(messages, skip_initial_steering_poll, None)
            .await
    }

    /// The same run, firing `started` once the run registers; the caller
    /// returns while this run settles on its own.
    async fn run_prompt_messages_with_start_signal(
        self: &Arc<Self>,
        messages: Vec<AgentMessage>,
        skip_initial_steering_poll: bool,
        started: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> anyhow::Result<()> {
        let inner = Arc::clone(self);
        self.run_with_lifecycle(|signal, model_override| async move {
            if let Some(started) = started {
                let _ = started.send(());
            }
            let (context, config) = {
                let shared = inner.shared.lock().await;
                (
                    Self::snapshot_locked(&shared),
                    inner.loop_config(&shared, skip_initial_steering_poll, model_override.as_ref()),
                )
            };
            let emit: AgentEventSink = {
                let inner = Arc::clone(&inner);
                Arc::new(move |event| {
                    let inner = Arc::clone(&inner);
                    Box::pin(async move { inner.process_events(event).await })
                })
            };
            crate::agent_loop::run_agent_loop(
                messages,
                context,
                &config,
                emit,
                Some(&signal),
                inner.stream_fn.as_ref(),
            )
            .await
            .map(|_| ())
        })
        .await
    }

    /// The admission seam's executor: run the claimed slot with `messages`
    /// as the turn's seed (`skip_initial_steering_poll` follows the
    /// caller: a fresh admission polls like `prompt`, a drained admission
    /// IS the steering). The shared-lock snapshot backfills the claimed
    /// run's model first — the claim itself never awaits the shared lock —
    /// then the loop takes over, and the run settles through
    /// [`AgentInner::execute_claimed_run`]'s failure/finish paths like any
    /// other run.
    pub(crate) async fn execute_prompt_claim(
        self: &Arc<Self>,
        claim: RunClaim,
        run_override: Option<AgentModelOverride>,
        messages: Vec<AgentMessage>,
        skip_initial_steering_poll: bool,
    ) -> anyhow::Result<()> {
        let inner = Arc::clone(self);
        self.execute_claimed_run(claim, run_override, |signal, model_override| async move {
            let (context, config) = {
                let shared = inner.shared.lock().await;
                let config =
                    inner.loop_config(&shared, skip_initial_steering_poll, model_override.as_ref());
                let context = AgentInner::snapshot_locked(&shared);
                let model = config.model.clone();
                drop(shared);
                // Backfill the claimed run's model snapshot (failure
                // attribution) from the same read that serves the run.
                if let Some(active) = inner
                    .run
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                {
                    active.model = Some(model);
                }
                (context, config)
            };
            let emit: AgentEventSink = {
                let inner = Arc::clone(&inner);
                Arc::new(move |event| {
                    let inner = Arc::clone(&inner);
                    Box::pin(async move { inner.process_events(event).await })
                })
            };
            crate::agent_loop::run_agent_loop(
                messages,
                context,
                &config,
                emit,
                Some(&signal),
                inner.stream_fn.as_ref(),
            )
            .await
            .map(|_| ())
        })
        .await
    }

    async fn run_continuation(self: &Arc<Self>) -> anyhow::Result<()> {
        let inner = Arc::clone(self);
        self.run_with_lifecycle(|signal, model_override| async move {
            let (context, config) = {
                let shared = inner.shared.lock().await;
                (
                    Self::snapshot_locked(&shared),
                    inner.loop_config(&shared, false, model_override.as_ref()),
                )
            };
            let emit: AgentEventSink = {
                let inner = Arc::clone(&inner);
                Arc::new(move |event| {
                    let inner = Arc::clone(&inner);
                    Box::pin(async move { inner.process_events(event).await })
                })
            };
            crate::agent_loop::run_agent_loop_continue(
                context,
                &config,
                emit,
                Some(&signal),
                inner.stream_fn.as_ref(),
            )
            .await
            .map(|_| ())
        })
        .await
    }

    /// Drains queued steering/follow-up messages as a run, mirroring the
    /// `runQueuedMessages` helper in `continue()`. The drain and the
    /// run-slot claim are ONE critical section (the admission seam's
    /// atomic claim): a busy agent refuses with the typed continue
    /// `Busy` error WITHOUT draining, so a prompt or the idle-wake pump
    /// winning the slot can no longer make the drained batches vanish
    /// between the drain and the run start (the design-cited
    /// drain-then-lose race of the legacy path). Returns whether a run
    /// was started.
    async fn run_queued_messages(self: &Arc<Self>) -> anyhow::Result<bool> {
        match self.claim_or_drain() {
            QueuedClaim::Busy => Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::Busy,
                "Agent is already processing. Wait for completion before continuing.",
            ))),
            QueuedClaim::Empty => Ok(false),
            QueuedClaim::Claimed {
                claim,
                messages,
                drained_follow_ups,
            } => {
                let run_override = self
                    .model_override
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let skip_initial_steering_poll = !drained_follow_ups;
                self.execute_prompt_claim(
                    claim,
                    run_override,
                    messages,
                    skip_initial_steering_poll,
                )
                .await?;
                Ok(true)
            }
        }
    }

    pub(crate) fn normalize_prompt_input(input: AgentPromptInput) -> Vec<AgentMessage> {
        match input {
            AgentPromptInput::Messages(messages) => messages,
            AgentPromptInput::Text { text, images } => {
                let mut content = vec![crate::types::UserPart::Text(crate::types::TextContent {
                    text,
                    text_signature: None,
                })];
                for image in images {
                    content.push(crate::types::UserPart::Image(image));
                }
                vec![AgentMessage::Standard(crate::types::Message::User(
                    crate::types::UserMessage {
                        content: crate::types::UserContent::Parts(content),
                        timestamp: crate::now_ms(),
                    },
                ))]
            }
        }
    }
}

/// An idle boundary held by [`Agent::reserve_idle`]: no new run starts
/// until it drops. The drop wakes the batches a synchronous admission
/// queued meanwhile, like a finishing run does.
pub struct IdleReservation<'a> {
    inner: &'a AgentInner,
    _admission: tokio::sync::MutexGuard<'a, ()>,
}

impl Drop for IdleReservation<'_> {
    fn drop(&mut self) {
        let _run = self
            .inner
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inner
            .idle_reserved
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let parked = self
            .inner
            .user_rows_parked
            .load(std::sync::atomic::Ordering::SeqCst);
        let steering = self
            .inner
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let follow_ups = self
            .inner
            .follow_up_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let wake = if parked {
            steering.has_host_items() || follow_ups.has_host_items()
        } else {
            steering.has_items() || follow_ups.has_items()
        };
        drop((steering, follow_ups));
        if wake {
            self.inner.idle_queued_tx.send_modify(|armed| *armed = true);
        }
    }
}

pub struct Agent {
    /// The shared internals, visible to the sibling admission module (the
    /// admission seam's impl block lives in [`crate::admission`]).
    pub(crate) inner: Arc<AgentInner>,
}

mod handle;

#[cfg(test)]
mod tests;
