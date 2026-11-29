//! The generic admission seam: race-safe message admission and idle-wake
//! primitives an embedding composes into its own delivery policy (the
//! in-process host's terminal notices, session input serialization, and
//! any other custom-row flow).
//!
//! Ownership contract: this seam is generic — it knows message batches
//! and run slots, never child/notice/filesystem policy. The queues stay
//! the agent's own steering/follow-up queues (no admission-side second
//! queue), and pa-agent never spawns a watcher: the idle-queued wake is
//! a passive, stateful signal that acts only when a host-owned pump
//! subscribed through [`Agent::idle_queued_wake`] drives it.
//!
//! Delivery contract: an admitted batch runs as its own turn (admit-only
//! return — the turn settles through the events); a busy batch queues as
//! steering inside the same critical section that observed the busy run,
//! so it reaches either that run's next model boundary or, when the run
//! finishes first, the idle-queued wake's pump drain. Nothing strands
//! between the loop's final steering poll and the idle transition.

use std::sync::Arc;

use crate::agent::{
    Agent,
    AgentInner,
    AgentMessageBatch,
    AgentPromptInput,
    ClaimOrEnqueue,
    QueuedClaim,
};

/// Outcome of [`Agent::admit_or_enqueue`] — the atomic
/// enqueue-or-admit decision.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmitStatus {
    /// The idle slot was claimed and a run started seeded with the batch;
    /// the call returned at run registration, and the turn settles
    /// through the events. A run failure after admission rides the
    /// events (the `prompt_until_accepted` contract), not this value.
    Admitted,
    /// A run was active; the batch was queued as steering under the same
    /// critical section that observed it. Delivery is guaranteed: the
    /// active run's steering polls, or the idle-queued wake once a
    /// host-owned pump drains it after the run finishes.
    Busy,
}

/// Outcome of [`Agent::admit_queued_turn`] — the host pump's
/// queue-preserving drain.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuedAdmission {
    /// The idle slot was claimed together with draining the queued
    /// steering (then follow-up) batches as the run's seed.
    Admitted,
    /// A run was active: nothing was drained, so every queued batch
    /// stays queued (never drain-then-lose).
    Busy,
    /// Nothing was queued at the claim (a coalesced or stale wake).
    Empty,
}

/// The busy refusal of [`Agent::admit_prompt_or_busy`]: a run is active,
/// nothing was admitted or queued. Typed so the embedding maps it
/// without string-matching; [`std::fmt::Display`] carries `Agent::prompt`'s
/// own refusal text, which the embedding rewrites into its session-level
/// busy error.
#[derive(Debug)]
pub struct AgentBusyRefusal;

impl std::fmt::Display for AgentBusyRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
        )
    }
}

impl std::error::Error for AgentBusyRefusal {}

/// The other half of an atomic prompt admission
/// ([`Agent::admit_prompt_or_busy`]): a claimed, self-driving run. The run
/// executes regardless of this handle; dropping the handle neither
/// cancels the run nor strands the claimed slot — the run settles through
/// the events exactly like a `prompt_until_accepted` run.
/// [`AdmittedTurn::settle`] additionally delivers the run's own result
/// to this caller.
#[derive(Debug)]
pub struct AdmittedTurn {
    result: tokio::sync::oneshot::Receiver<anyhow::Result<()>>,
}

impl AdmittedTurn {
    /// Await the whole run and propagate its result — the post-admission
    /// half of `Agent::prompt`: the run's failures already settled through
    /// the events, and this returns the same `Err` to the caller.
    ///
    /// # Errors
    ///
    /// Propagates the run's error, exactly like awaiting `Agent::prompt`
    /// after admission.
    pub async fn settle(self) -> anyhow::Result<()> {
        self.result
            .await
            .unwrap_or_else(|_| anyhow::bail!("the admitted run settled without a result"))
    }
}

impl Agent {
    /// Atomically admit the batch as a fresh turn, or — when a run is
    /// active — enqueue it as steering under the same lock section that
    /// observed the busy run. The decision is one critical section on the
    /// run slot: no second caller can claim the same idle window, and a
    /// busy-armed batch cannot land after a finishing run's queue check
    /// (the finish re-checks the queue inside the same lock). Never
    /// Never awaits a model turn (the decision is one synchronous
    /// critical section); a run failure after admission rides the
    /// events.
    pub fn admit_or_enqueue(&self, batch: impl Into<AgentMessageBatch>) -> AdmitStatus {
        let run_override = self
            .inner
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match self.inner.claim_or_enqueue(batch.into()) {
            ClaimOrEnqueue::Enqueued => AdmitStatus::Busy,
            ClaimOrEnqueue::Claimed { claim, batch } => {
                let messages = match batch {
                    AgentMessageBatch::Single(message) => vec![message],
                    AgentMessageBatch::Batch(messages) => messages,
                };
                let inner = Arc::clone(&self.inner);
                tokio::spawn(tracing::Instrument::in_current_span(async move {
                    // Admission already returned; this run's failures
                    // settle through the events.
                    let _ = inner
                        .execute_prompt_claim(claim, run_override, messages, false)
                        .await;
                }));
                AdmitStatus::Admitted
            }
        }
    }

    /// The host pump's drain: on an idle agent, claim the run slot
    /// together with draining the queued batches (steering first, then
    /// follow-ups) as the next turn's seed — no user prompt needed; on a
    /// busy agent, refuse without draining so every queued batch
    /// survives; when nothing is queued, report the coalesced or stale
    /// wake. The idle-queued wake is reflected inside the same critical
    /// section (armed for leftovers, cleared when the drain emptied the
    /// queues), so the pump converges without spinning.
    pub fn admit_queued_turn(&self) -> QueuedAdmission {
        let run_override = self
            .inner
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match self.inner.claim_or_drain() {
            QueuedClaim::Busy => QueuedAdmission::Busy,
            QueuedClaim::Empty => QueuedAdmission::Empty,
            QueuedClaim::Claimed {
                claim,
                messages,
                drained_follow_ups,
            } => {
                // A steering seed skips the loop's initial steering poll
                // (it IS the steering); a follow-up seed keeps polling
                // steering at the turn's start, like continue()'s drain.
                let skip_initial_steering_poll = !drained_follow_ups;
                let inner = Arc::clone(&self.inner);
                tokio::spawn(tracing::Instrument::in_current_span(async move {
                    // Admission already returned; this run's failures
                    // settle through the events.
                    let _ = inner
                        .execute_prompt_claim(
                            claim,
                            run_override,
                            messages,
                            skip_initial_steering_poll,
                        )
                        .await;
                }));
                QueuedAdmission::Admitted
            }
        }
    }

    /// Atomic prompt admission: one critical section on the run slot — a
    /// busy agent refuses with [`AgentBusyRefusal`] and NOTHING is
    /// admitted or queued (the batch stays with the caller; the
    /// steer/follow-up/error policy stays in the embedding), and an idle
    /// agent's slot is claimed on the spot with the run starting
    /// self-driving. The call is synchronous and holds no lock across
    /// an await, so a
    /// caller-side serialization lock (a session admission lock) can be
    /// held across it; the turn is awaited separately through
    /// [`AdmittedTurn::settle`].
    ///
    /// # Errors
    ///
    /// Returns [`AgentBusyRefusal`] when a run is active; nothing was
    /// admitted or queued. No other error exists at admission.
    pub fn admit_prompt_or_busy(
        &self,
        input: impl Into<AgentPromptInput>,
    ) -> anyhow::Result<AdmittedTurn> {
        let messages = AgentInner::normalize_prompt_input(input.into());
        let run_override = self
            .inner
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(claim) = self.inner.claim_run_slot(None) else {
            return Err(anyhow::Error::new(AgentBusyRefusal));
        };
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let inner = Arc::clone(&self.inner);
        tokio::spawn(tracing::Instrument::in_current_span(async move {
            // The run is self-driving: it settles through the events even
            // if the caller dropped the handle before settling.
            let result = inner
                .execute_prompt_claim(claim, run_override, messages, false)
                .await;
            let _ = result_tx.send(result);
        }));
        Ok(AdmittedTurn { result: result_rx })
    }

    /// The stateful idle-queued wake: `true` while a finished run left
    /// unconsumed steering/follow-up batches (the loop's final steering
    /// poll missed them, or a stop hook/abort skipped the polls). The
    /// value is stored in the channel, so an arming before the
    /// subscription is still visible (`borrow_and_update`) and no wake
    /// is lost; the run-finish critical section re-arms it on every
    /// finish with a non-empty queue. pa-agent never acts on this signal
    /// — a host-owned pump drives the drain through
    /// [`Agent::admit_queued_turn`].
    #[must_use]
    pub fn idle_queued_wake(&self) -> tokio::sync::watch::Receiver<bool> {
        self.inner.idle_queued_rx.clone()
    }
}
