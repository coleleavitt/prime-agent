//! The public [`Agent`] handle: construction, state access, subscriptions, the prompt and
//! continue entry points, and the queue controls.

use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use super::{
    Agent,
    AgentContinueError,
    AgentContinueErrorCode,
    AgentInner,
    AgentMessageBatch,
    AgentModelOverride,
    AgentOptions,
    AgentPromptInput,
    AgentStateSnapshot,
    IdleReservation,
    MessageEndTransformFn,
    MutableAgentState,
    PendingMessageQueue,
    QueueMode,
    Shared,
    Subscription,
    batch_preview,
};
use crate::abort::AbortSignal;
use crate::agent_loop::{AgentEventSink, AgentLoopConfig, GetContinuationMessagesFn};
use crate::stream::StreamFn;
use crate::types::{AgentEvent, AgentMessage, AgentTool, Model, ThinkingLevel, ToolExecutionMode};

impl Agent {
    pub fn new(options: AgentOptions) -> Self {
        let initial = options.initial_state;
        let (idle_queued_tx, idle_queued_rx) = watch::channel(false);
        let state = MutableAgentState {
            system_prompt: initial.system_prompt.unwrap_or_default(),
            model: initial.model.unwrap_or_else(Model::unknown),
            thinking_level: initial.thinking_level.unwrap_or(ThinkingLevel::Off),
            tools: initial.tools.unwrap_or_default(),
            messages: initial.messages.unwrap_or_default(),
            ..MutableAgentState::default()
        };
        let inner = Arc::new(AgentInner {
            event_delivery: tokio::sync::Mutex::new(()),
            shared: tokio::sync::Mutex::new(Shared {
                state,
                listeners: Vec::new(),
                next_listener_id: 0,
            }),
            steering_queue: Mutex::new(PendingMessageQueue::new(
                options.steering_mode.unwrap_or(QueueMode::OneAtATime),
            )),
            follow_up_queue: Mutex::new(PendingMessageQueue::new(
                options.follow_up_mode.unwrap_or(QueueMode::OneAtATime),
            )),
            user_rows_parked: std::sync::atomic::AtomicBool::new(false),
            run: Mutex::new(None),
            idle_queued_tx,
            idle_queued_rx,
            admission: tokio::sync::Mutex::new(()),
            idle_reserved: std::sync::atomic::AtomicBool::new(false),
            convert_to_llm: options
                .convert_to_llm
                .unwrap_or_else(AgentLoopConfig::default_convert_to_llm),
            transform_context: options.transform_context,
            stream_fn: options.stream_fn,
            get_api_key: options.get_api_key,
            before_tool_call: options.before_tool_call,
            after_tool_call: options.after_tool_call,
            should_stop_after_turn: options.should_stop_after_turn,
            should_stop_before_turn: options.should_stop_before_turn,
            length_continuation: options.length_continuation,
            repetition_guard: options.repetition_guard,
            get_continuation_messages: Mutex::new(options.get_continuation_messages),
            message_end_transform: Mutex::new(None),
            model_override: Mutex::new(None),
            session_id: options.session_id,
            transport: options.transport,
            tool_execution: options
                .tool_execution
                .unwrap_or(ToolExecutionMode::Parallel),
            tool_intent_recovery: Mutex::new(None),
            tool_progress: options.tool_progress.unwrap_or_default(),
        });
        Agent { inner }
    }

    fn from_inner(inner: Arc<AgentInner>) -> Self {
        Agent { inner }
    }

    /// Subscribe to agent lifecycle events.
    ///
    /// Listener futures are awaited in subscription order; a failing listener
    /// fails the run. The agent becomes idle only after all listeners finish.
    pub async fn subscribe<F>(&self, listener: F) -> Subscription
    where
        F: Fn(AgentEvent, AbortSignal) -> crate::BoxFut<'static, anyhow::Result<()>>
            + Send
            + Sync
            + 'static,
    {
        let mut shared = self.inner.shared.lock().await;
        let id = shared.next_listener_id;
        shared.next_listener_id += 1;
        shared.listeners.push((id, Arc::new(listener)));
        drop(shared);
        Subscription {
            agent: Some(Arc::clone(&self.inner)),
            id,
        }
    }

    /// Unsubscribe by the id returned from [`Agent::subscribe`] (for callers
    /// not holding a [`Subscription`] guard).
    pub async fn unsubscribe(&self, id: u64) {
        let mut shared = self.inner.shared.lock().await;
        shared
            .listeners
            .retain(|(listener_id, _)| *listener_id != id);
    }

    /// The session identity every request of this agent carries.
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.inner.session_id.as_deref()
    }

    /// The transform the agent loop applies to the messages before every
    /// model request (context pruning, injection). A side call that sends
    /// the agent's conversation applies it too, so it sends what the loop
    /// would send.
    #[must_use]
    pub fn transform_context(&self) -> Option<crate::agent_loop::TransformContextFn> {
        self.inner.transform_context.clone()
    }

    pub async fn state(&self) -> AgentStateSnapshot {
        let shared = self.inner.shared.lock().await;
        AgentStateSnapshot {
            system_prompt: shared.state.system_prompt.clone(),
            model: shared.state.model.clone(),
            thinking_level: shared.state.thinking_level,
            tools: shared.state.tools.clone(),
            messages: shared.state.messages.clone(),
            is_streaming: shared.state.is_streaming,
            streaming_message: shared.state.streaming_message.as_deref().cloned(),
            pending_tool_calls: shared.state.pending_tool_calls.keys().cloned().collect(),
            error_message: shared.state.error_message.clone(),
            pending_tool_call_started_at: shared.state.pending_tool_calls.clone(),
        }
    }

    pub async fn set_system_prompt(&self, system_prompt: impl Into<String>) {
        self.inner.shared.lock().await.state.system_prompt = system_prompt.into();
    }

    pub async fn set_model(&self, model: Model) {
        self.inner.shared.lock().await.state.model = model;
    }

    pub async fn set_thinking_level(&self, level: ThinkingLevel) {
        self.inner.shared.lock().await.state.thinking_level = level;
    }

    /// Set the model and the requested reasoning level in ONE state-lock
    /// acquisition: the loop snapshots both fields together, so a turn
    /// admitted mid-switch can never observe the new model with the old level.
    pub async fn set_model_and_thinking_level(&self, model: Model, thinking_level: ThinkingLevel) {
        let mut shared = self.inner.shared.lock().await;
        shared.state.model = model;
        shared.state.thinking_level = thinking_level;
    }

    /// Per-run model override: `None` returns to the session model.
    pub fn set_model_override(&self, model_override: Option<AgentModelOverride>) {
        *self
            .inner
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = model_override;
    }

    pub fn model_override(&self) -> Option<AgentModelOverride> {
        self.inner
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub async fn set_tools(&self, tools: Vec<Arc<dyn AgentTool>>) {
        self.inner.shared.lock().await.state.tools = tools;
    }

    pub async fn set_messages(&self, messages: Vec<AgentMessage>) {
        self.inner.shared.lock().await.state.messages = messages;
    }

    /// Append rows to the transcript under ONE state lock (the atomic
    /// form of the `state()` + `set_messages` read-modify-write).
    pub async fn append_messages(&self, messages: Vec<AgentMessage>) {
        self.inner
            .shared
            .lock()
            .await
            .state
            .messages
            .extend(messages);
    }

    /// Mutate the transcript under ONE state lock (the atomic form of the
    /// `state()` + `set_messages` read-modify-write).
    pub async fn mutate_messages(&self, mutate: impl FnOnce(&mut Vec<AgentMessage>)) {
        mutate(&mut self.inner.shared.lock().await.state.messages);
    }

    #[must_use]
    pub fn steering_mode(&self) -> QueueMode {
        self.inner
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode
    }

    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.inner
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode = mode;
    }

    #[must_use]
    pub fn follow_up_mode(&self) -> QueueMode {
        self.inner
            .follow_up_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode
    }

    /// Install or replace the natural-turn-end continuation hook: the embedding that owns the
    /// goal/autonomous continuation policy wires it after the agent exists. `None` uninstalls the
    /// hook.
    pub fn set_continuation_hook(&self, hook: Option<GetContinuationMessagesFn>) {
        *self
            .inner
            .get_continuation_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Install or replace the dropped-tool-call recovery hook (upstream
    /// #2530): the embedding that owns the queue/goal/autonomous policy wires
    /// it after the agent exists. `None` uninstalls it.
    pub fn set_tool_intent_recovery_hook(
        &self,
        hook: Option<crate::agent_loop::ToolIntentRecoveryFn>,
    ) {
        *self
            .inner
            .tool_intent_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Install or replace the `MessageEnd` landing transform: the owner that
    /// parks rows ahead of their landing message (the session engine's
    /// late-receipt seam) wires it after the agent exists. `None` uninstalls
    /// the transform.
    ///
    /// # Panics
    ///
    /// Panics if the `message_end_transform` mutex is poisoned.
    pub fn set_message_end_transform(&self, transform: Option<MessageEndTransformFn>) {
        *self.inner.message_end_transform.lock().unwrap() = transform;
    }

    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.inner
            .follow_up_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode = mode;
    }

    /// Queue a message batch to be injected after the current assistant turn finishes.
    pub fn steer(&self, message: impl Into<AgentMessageBatch>) {
        self.inner
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enqueue(message.into(), false);
    }

    /// Queue a host-written batch (a notice, an agent message) to be
    /// injected after the current assistant turn finishes. Unlike
    /// [`Agent::steer`], an abort does not park it with the user's rows: it
    /// keeps driving the session, like a batch the admission seam enqueued.
    pub fn steer_host(&self, message: impl Into<AgentMessageBatch>) {
        self.inner
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enqueue(message.into(), true);
    }

    /// Queue a message batch to run only after the agent would otherwise stop.
    pub fn follow_up(&self, message: impl Into<AgentMessageBatch>) {
        self.inner
            .follow_up_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enqueue(message.into(), false);
    }

    pub fn clear_steering_queue(&self) {
        self.inner
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub fn clear_follow_up_queue(&self) {
        self.inner
            .follow_up_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Previews of the queued steering batches (TS
    /// `getSteeringMessagePreviews`): one text preview per queued batch,
    /// in queue order.
    #[must_use]
    pub fn steering_previews(&self) -> Vec<String> {
        self.inner
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .batches
            .iter()
            .map(|batch| batch_preview(batch))
            .collect()
    }

    /// Previews of the queued follow-up batches: one text preview per queued batch, in queue order.
    #[must_use]
    pub fn follow_up_previews(&self) -> Vec<String> {
        self.inner
            .follow_up_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .batches
            .iter()
            .map(|batch| batch_preview(batch))
            .collect()
    }

    pub fn remove_queued_messages(
        &self,
        predicate: impl Fn(&AgentMessage) -> bool,
    ) -> Vec<AgentMessage> {
        let mut removed = Vec::new();
        {
            let mut queue = self
                .inner
                .steering_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            removed.extend(queue.remove_where(&predicate));
        }
        {
            let mut queue = self
                .inner
                .follow_up_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            removed.extend(queue.remove_where(&predicate));
        }
        removed
    }

    #[must_use]
    pub fn has_queued_messages(&self) -> bool {
        self.inner.has_queued_messages()
    }

    /// The loop's provider stream function (the side-thread clone passes the
    /// same function to its own loop).
    #[must_use]
    pub fn stream_fn(&self) -> Option<&StreamFn> {
        self.inner.stream_fn.as_ref()
    }

    #[must_use]
    pub fn signal(&self) -> Option<AbortSignal> {
        self.inner.current_signal()
    }

    /// Abort the run active at call time, if any. The run slot is read and
    /// aborted under one lock section, so a successor run admitted later is
    /// never touched. Returns whether a run was active (TS `abort()`'s
    /// boolean form behind `interruptCurrentExecution`).
    pub fn abort(&self) -> bool {
        match self
            .inner
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            Some(run) => {
                run.controller.abort();
                true
            }
            None => false,
        }
    }

    /// Hold run admission against idle reservations ([`Self::reserve_idle`]):
    /// the call waits out a reservation in progress, and while the guard
    /// lives none starts. A synchronous admission made under it
    /// ([`Self::admit_prompt_or_busy`], [`Self::admit_queued_turn`]) never
    /// meets a reservation; it decides on the run slot alone.
    pub async fn admission(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.admission.lock().await
    }

    /// Reserve an idle boundary until the returned guard is dropped.
    ///
    /// Existing runs finish normally, including tools and internal follow-ups.
    /// New run admission waits for this reservation: an async run start
    /// waits it out, and a synchronous admission takes its batch as queued
    /// steering, which the release wakes. Steering and follow-up enqueue
    /// remain independent. Callers must not await model planning or
    /// contended storage locks while holding the guard.
    pub async fn reserve_idle(&self) -> IdleReservation<'_> {
        loop {
            let admission = self.inner.admission.lock().await;
            {
                let run = self
                    .inner
                    .run
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if run.is_none() {
                    self.inner
                        .idle_reserved
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    return IdleReservation {
                        inner: &self.inner,
                        _admission: admission,
                    };
                }
            }
            drop(admission);
            self.wait_for_idle().await;
        }
    }

    /// Resolve when the current run and all awaited event listeners have finished.
    pub async fn wait_for_idle(&self) {
        let idle_rx = {
            let run = self
                .inner
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            run.as_ref().map(|run| run.idle_tx.subscribe())
        };
        let Some(mut idle_rx) = idle_rx else {
            return;
        };
        loop {
            if *idle_rx.borrow_and_update() {
                return;
            }
            if idle_rx.changed().await.is_err() {
                // The active run slot was taken (finished) without a final
                // notification; treat as idle.
                return;
            }
        }
    }

    pub async fn reset(&self) {
        {
            let mut shared = self.inner.shared.lock().await;
            shared.state.messages.clear();
            shared.state.is_streaming = false;
            shared.state.streaming_message = None;
            shared.state.pending_tool_calls.clear();
            shared.state.error_message = None;
        }
        self.clear_follow_up_queue();
        self.clear_steering_queue();
    }

    /// Run the loop with a new prompt.
    ///
    /// # Errors
    ///
    /// Errors when a run is already active, or with the started run's failure.
    pub async fn prompt(&self, input: impl Into<AgentPromptInput>) -> anyhow::Result<()> {
        if self
            .inner
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            anyhow::bail!(
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
            );
        }
        let messages = AgentInner::normalize_prompt_input(input.into());
        self.inner.run_prompt_messages(messages, false).await
    }

    /// Admit the prompt, return once its run registers, and let the run
    /// settle on its own; later failures ride the events, not this result.
    ///
    /// # Errors
    ///
    /// Errors when a run is already active, or the run refuses to start after admission.
    ///
    /// # Panics
    ///
    /// Never in practice: a dropped start signal always comes with the refusal on the failure
    /// channel.
    pub async fn prompt_until_accepted(
        &self,
        input: impl Into<AgentPromptInput>,
    ) -> anyhow::Result<()> {
        if self
            .inner
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            anyhow::bail!(
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
            );
        }
        let messages = AgentInner::normalize_prompt_input(input.into());
        let inner = Arc::clone(&self.inner);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel::<anyhow::Error>();
        tokio::spawn(tracing::Instrument::in_current_span(async move {
            let result = inner
                .run_prompt_messages_with_start_signal(messages, false, Some(started_tx))
                .await;
            if let Err(error) = result {
                let _ = failed_tx.send(error);
            }
        }));
        // A dropped start signal means the run refused to start before its
        // executor ran; the failure channel carries the refusal.
        if started_rx.await.is_ok() {
            return Ok(());
        }
        Err(failed_rx
            .await
            .expect("a dropped start signal answers with the refusal"))
    }

    /// Continue from the current context.
    ///
    /// Downcast failures with `error.downcast_ref::<AgentContinueError>()`.
    ///
    /// # Errors
    ///
    /// Returns an [`AgentContinueError`] in `anyhow::Error`: `Busy` or
    /// `NothingToContinue`; queued-message errors propagate too.
    pub async fn continue_run(&self) -> anyhow::Result<()> {
        // The user's explicit continue folds parked rows, like a prompt
        // does (TS `continue()` drains both queues). The flag is cleared
        // only for a continue that is accepted: a refused one (busy,
        // nothing to continue) puts the parked state back.
        let parked = self
            .inner
            .user_rows_parked
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        let result = self.continue_from_context().await;
        if parked
            && result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<AgentContinueError>())
                .is_some()
        {
            self.inner
                .user_rows_parked
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        result
    }

    async fn continue_from_context(&self) -> anyhow::Result<()> {
        if self
            .inner
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::Busy,
                "Agent is already processing. Wait for completion before continuing.",
            )));
        }

        let last_message = {
            let shared = self.inner.shared.lock().await;
            shared.state.messages.last().cloned()
        };

        let Some(last_message) = last_message else {
            if self.inner.run_queued_messages().await? {
                return Ok(());
            }
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::NothingToContinue,
                "No messages to continue from",
            )));
        };

        let role = last_message.role().to_string();
        if role == "assistant" {
            if self.inner.run_queued_messages().await? {
                return Ok(());
            }
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::NothingToContinue,
                "Cannot continue from message role: assistant",
            )));
        }

        if role == "custom" && self.inner.run_queued_messages().await? {
            return Ok(());
        }

        self.inner.run_continuation().await
    }

    /// The loop's event sink for external embedding: forwards events through
    /// this agent's listener processing (the TS class keeps this private).
    #[must_use]
    pub fn event_sink(self: &Arc<Self>) -> AgentEventSink {
        let inner = Arc::clone(&self.inner);
        Arc::new(move |event| {
            let inner = Arc::clone(&inner);
            Box::pin(async move { inner.process_events(event).await })
        })
    }
}

impl Clone for Agent {
    fn clone(&self) -> Self {
        Agent::from_inner(Arc::clone(&self.inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_refused_continue_keeps_the_user_rows_parked() {
        let agent = Agent::new(AgentOptions::default());
        agent
            .inner
            .user_rows_parked
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let error = agent
            .continue_run()
            .await
            .expect_err("an empty agent has nothing to continue");
        assert_eq!(
            error
                .downcast_ref::<AgentContinueError>()
                .map(|error| error.code),
            Some(AgentContinueErrorCode::NothingToContinue)
        );
        assert!(
            agent
                .inner
                .user_rows_parked
                .load(std::sync::atomic::Ordering::SeqCst),
            "a refused continue must leave the parked user rows parked"
        );
    }
}
