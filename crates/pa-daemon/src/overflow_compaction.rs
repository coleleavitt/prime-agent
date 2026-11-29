//! The overflow arm of the automatic compaction check (TS `_checkCompaction` Case 1):
//! a context-overflow error turn is dropped from the loop context, compacted
//! once, and the turn re-issues on the compacted context. One attempt per
//! overflow; a new prompt or a settled non-error turn resets it.

use pa_agent::abort::AbortController;
use pa_core::session_engine::TrailingAssistantFilter;
use pa_core::session_engine::compact_session::CompactOutcome;
use pa_core::session_engine::messages::{CompactionOutcomeKind, CompactionOutcomeReason};
use pa_core::session_engine::provider_adapter::json_round_trip;
use pa_types::sync::MutexExt;
use serde_json::Value;

use crate::agent_engine::AgentSessionEngine;
use crate::engine::EngineEvent;

/// The failure text when one compact-and-retry attempt could not save the
/// turn.
pub(crate) const OVERFLOW_RECOVERY_FAILED_MESSAGE: &str = "Context overflow recovery failed after one compact-and-retry attempt. Try reducing context or switching to a larger-context model.";

/// One recovery attempt per overflow: "attempted" marks a
/// compact-and-retry in flight; "reported" dedups the failure notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum OverflowRecovery {
    #[default]
    Idle,
    Attempted,
    Reported,
}

/// What the overflow arm decided for the failed turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverflowArmRun {
    /// Not an overflow (or a guard failed): the run ends like the plain
    /// error path.
    NotApplicable,
    /// The compact-and-retry ran: the turn re-issues on the compacted
    /// context without re-adding the user message (TS `agent.continue()`).
    RetryTurn,
    /// The failure surface went out (a skipped or failed compaction, or the
    /// reported second overflow): the run ends.
    Finished,
    /// The emitter asked to stop.
    Cancelled,
}

/// The shared overflow-check body: guards, the one-attempt state machine,
/// and the compaction run; the pre-turn caller treats `Retry` as done.
enum OverflowAttempt {
    None,
    Retry,
    Finished,
    Cancelled,
}

impl AgentSessionEngine {
    /// Reset the overflow recovery state (TS: a message that starts an
    /// agent run and every settled non-error assistant message reset it).
    pub(crate) fn reset_overflow_recovery(&self) {
        *self.overflow_recovery.lock_or_recover() = OverflowRecovery::Idle;
    }

    /// The overflow arm at the settled-turn boundary: `assistant` is the
    /// failed turn's message.
    pub(crate) fn run_overflow_compaction(
        &self,
        assistant: &pa_agent::types::AssistantMessage,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> OverflowArmRun {
        match self.overflow_recovery_attempt(assistant, emit) {
            OverflowAttempt::None => OverflowArmRun::NotApplicable,
            OverflowAttempt::Retry => OverflowArmRun::RetryTurn,
            OverflowAttempt::Finished => OverflowArmRun::Finished,
            OverflowAttempt::Cancelled => OverflowArmRun::Cancelled,
        }
    }

    /// The overflow arm before an admitted prompt: a stale overflow error
    /// from the previous run gets its recovery attempt here. The prompt
    /// proceeds regardless; returns whether the emitter stayed alive.
    pub(crate) fn run_pre_turn_overflow_compaction(
        &self,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> bool {
        let Some(assistant) = self.last_loop_assistant_message() else {
            return true;
        };
        !matches!(
            self.overflow_recovery_attempt(&assistant, emit),
            OverflowAttempt::Cancelled
        )
    }

    /// The last assistant message of the live loop context in the wire shape.
    pub(crate) fn last_loop_assistant_message(&self) -> Option<pa_agent::types::AssistantMessage> {
        let guard = self.session.blocking_lock();
        let engine = guard.as_deref()?;
        let wire = self
            .runtime
            .block_on(async { engine.session.last_assistant_message().await })?;
        match wire {
            pa_types::session::AgentMessage::Assistant(assistant) => json_round_trip(&assistant),
            _ => None,
        }
    }

    /// [`Self::last_loop_assistant_message`]'s async form, for callers
    /// already inside the engine runtime (a nested `block_on` would
    /// panic).
    pub(crate) async fn last_loop_assistant_message_async(
        &self,
    ) -> Option<pa_agent::types::AssistantMessage> {
        let guard = self.session.lock().await;
        let engine = guard.as_deref()?;
        let wire = engine.session.last_assistant_message().await?;
        match wire {
            pa_types::session::AgentMessage::Assistant(assistant) => json_round_trip(&assistant),
            _ => None,
        }
    }

    /// Drop the failed continuation pair from the live loop context: the
    /// goal boundary consult calls this after reading the settled turn.
    pub(crate) async fn drop_failed_goal_continuation_pair(&self) {
        let guard = self.session.lock().await;
        let Some(engine) = guard.as_deref() else {
            return;
        };
        engine.session.drop_failed_goal_continuation().await;
    }

    /// The shared Case-1 body. Guard order is the TS one: the message may
    /// not predate the latest compaction, compaction must be enabled (or a
    /// pending model request covers it), the message must come from the
    /// session's current model, and it must be a context overflow.
    fn overflow_recovery_attempt(
        &self,
        assistant: &pa_agent::types::AssistantMessage,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> OverflowAttempt {
        // TS runs the check and the summarizer on `this.model` — the
        // session's live model. The Rust equivalent is the provider target
        // the turn stream reads; a fresh startup-chain resolution can land
        // the summarizer on a provider the session never used (R8).
        let Ok(model) = self.session_model() else {
            return OverflowAttempt::None;
        };
        // TS's overflow check reads `_runModel()` — the routed image model
        // while a routed turn is armed — so the routed turn's overflow
        // errors recover like the session model's own.
        let run_model = self
            .armed_image_route()
            .map_or_else(|| model.clone(), |route| route.target.model);
        // Skip when the message came from a different model: a model
        // switch must not compact for the old model's overflow (TS
        // `sameModel`).
        if assistant.provider != run_model.provider || assistant.model != run_model.id {
            return OverflowAttempt::None;
        }
        let Some(wire) = json_round_trip::<_, pa_types::ai::AssistantMessage>(assistant) else {
            return OverflowAttempt::None;
        };
        // Skip the check when the message predates the latest compaction
        // boundary (TS `assistantIsFromBeforeCompaction`): a stale
        // pre-compaction overflow must not retrigger.
        if self
            .session
            .blocking_lock()
            .as_deref()
            .is_some_and(|engine| {
                self.runtime
                    .block_on(engine.session.latest_compaction_timestamp())
                    .is_some_and(|timestamp| wire.timestamp <= timestamp)
            })
        {
            return OverflowAttempt::None;
        }
        // Enablement: the compaction settings gate, or a pending model
        // request (the run below consumes it and honors its instructions).
        let pending_scheduled = self
            .session
            .blocking_lock()
            .as_deref()
            .is_some_and(|engine| {
                self.runtime
                    .block_on(async { engine.turn_boundary.compaction_scheduled().await })
            });
        let enabled = self
            .session
            .blocking_lock()
            .as_deref()
            .is_some_and(|engine| engine.session.auto_compaction_enabled());
        if !enabled && !pending_scheduled {
            return OverflowAttempt::None;
        }
        if !pa_ai::is_context_overflow(&wire, Some(run_model.context_window)) {
            return OverflowAttempt::None;
        }
        // One recovery attempt per overflow.
        {
            let mut recovery = self.overflow_recovery.lock_or_recover();
            match *recovery {
                OverflowRecovery::Idle => *recovery = OverflowRecovery::Attempted,
                OverflowRecovery::Attempted => {
                    *recovery = OverflowRecovery::Reported;
                    drop(recovery);
                    // The retry still overflows: report once (the durable
                    // outcome row plus the `compaction_end` failure, no
                    // error severity on the wire — TS passes none).
                    if !self.emit_unsuccessful_compaction(
                        CompactionOutcomeReason::Overflow,
                        CompactionOutcomeKind::Failed,
                        OVERFLOW_RECOVERY_FAILED_MESSAGE,
                        None,
                        emit,
                    ) {
                        return OverflowAttempt::Cancelled;
                    }
                    return OverflowAttempt::Finished;
                }
                OverflowRecovery::Reported => return OverflowAttempt::None,
            }
        }
        // Remove the error turn from the loop context first (TS: it stays in
        // the session history, but the retry must not re-send it).
        {
            let guard = self.session.blocking_lock();
            if let Some(engine) = guard.as_deref() {
                self.runtime.block_on(async {
                    engine
                        .session
                        .drop_trailing_assistant(TrailingAssistantFilter::Any)
                        .await;
                });
            }
        }
        // Any compaction consumes a pending model request (overflow can
        // fire first and take the request with it).
        let custom_instructions = self
            .session
            .blocking_lock()
            .as_deref()
            .and_then(|engine| {
                self.runtime
                    .block_on(async { engine.turn_boundary.take_compaction().await })
            })
            .and_then(|pending| pending.instructions);
        if !emit(EngineEvent::CompactionStart {
            event: crate::compaction::compaction_start_event(
                "overflow",
                custom_instructions.as_deref(),
            ),
        }) {
            return OverflowAttempt::Cancelled;
        }
        pa_core::session_engine::compaction_trace::trace(
            "auto.overflow_start_emitted",
            &serde_json::Value::Null,
        );
        // The overflow run shares the auto-compaction abort slot: an
        // `abort_compaction` command cancels the in-flight summarizer.
        let controller = std::sync::Arc::new(AbortController::new());
        let signal = controller.signal();
        {
            *self.auto_compaction_abort.lock_or_recover() =
                Some(std::sync::Arc::clone(&controller));
        }
        let (model, api_key) = self.resolve_request_target(model);
        // The lock covers the clone only; the summarizer call below must not ride it.
        let engine = self.session.blocking_lock().clone();
        let Some(engine) = engine else {
            self.clear_auto_compaction_abort(&controller);
            return OverflowAttempt::None;
        };
        let outcome = {
            let compact = async {
                engine
                    .session
                    .compact_with_trigger(
                        pa_core::features::CompactionTrigger::Auto,
                        custom_instructions.as_deref(),
                        &model,
                        api_key,
                        Some(&signal),
                    )
                    .await
            };
            let outcome = self
                .runtime
                .block_on(pa_agent::abort::race_with_abort(compact, &signal));
            self.clear_auto_compaction_abort(&controller);
            outcome
        };
        match outcome {
            Ok(Ok(CompactOutcome::Ran(run))) => {
                // Adoption telemetry: every completed compaction counts into
                // the active run.
                {
                    let guard = self.session.blocking_lock();
                    if let Some(telemetry) = guard
                        .as_deref()
                        .and_then(|engine| engine.telemetry.as_ref())
                    {
                        telemetry.note_compaction(Some(run.duration_ms));
                    }
                }
                // The post-compaction kernel notice goes out before the
                // settled end: its `message_start`/`message_end` pair
                // precedes `compaction_end`.
                if let Some(message) = &run.ipython_state
                    && !emit(EngineEvent::CustomMessage(
                        crate::session_commands::custom_message_value(message),
                    ))
                {
                    return OverflowAttempt::Cancelled;
                }
                // The compaction arms the compact-trigger review; the
                // retried turn's settled boundary services it.
                self.mark_compact_auto_refine_pending();
                // The wire result is the `CompactionResult` shape; the
                // end event carries `willRetry: true` (the turn re-issues).
                let result = crate::compaction::compaction_result_value(&run.result, &run.entry);
                let entry = serde_json::to_value(&run.entry).unwrap_or(Value::Null);
                let event = crate::compaction::compaction_end_success(
                    "overflow",
                    &result,
                    true,
                    custom_instructions.as_deref(),
                );
                if !emit(EngineEvent::Compaction { entry, event }) {
                    return OverflowAttempt::Cancelled;
                }
                pa_core::session_engine::compaction_trace::trace(
                    "auto.overflow_end_emitted",
                    &serde_json::Value::Null,
                );
                // The compaction rebuild re-adds the error turn from the
                // kept tail: drop it again so the retried request is free
                // of it (TS will-retry branch).
                {
                    let guard = self.session.blocking_lock();
                    if let Some(engine) = guard.as_deref() {
                        self.runtime.block_on(async {
                            engine
                                .session
                                .drop_trailing_assistant(TrailingAssistantFilter::ErrorOnly)
                                .await;
                        });
                    }
                }
                OverflowAttempt::Retry
            }
            // A skipped overflow recovery does not re-issue (TS excludes
            // overflow from `resumeAfterFailure`).
            Ok(Ok(CompactOutcome::Skipped(message))) => {
                if !self.emit_unsuccessful_compaction(
                    CompactionOutcomeReason::Overflow,
                    CompactionOutcomeKind::Skipped,
                    &format!("Auto-compaction skipped: {message}"),
                    custom_instructions.as_deref(),
                    emit,
                ) {
                    return OverflowAttempt::Cancelled;
                }
                OverflowAttempt::Finished
            }
            // An abort from either layer — the race dropped the in-flight
            // summarizer request, or the pre-commit signal check fired:
            // the cancelled recovery does not re-issue.
            Ok(Err(error)) | Err(error) if pa_agent::abort::is_abort_error(&error) => {
                if !self.emit_unsuccessful_compaction(
                    CompactionOutcomeReason::Overflow,
                    CompactionOutcomeKind::Cancelled,
                    "Compaction cancelled",
                    custom_instructions.as_deref(),
                    emit,
                ) {
                    return OverflowAttempt::Cancelled;
                }
                OverflowAttempt::Finished
            }
            Ok(Err(error)) | Err(error) => {
                if !self.emit_unsuccessful_compaction(
                    CompactionOutcomeReason::Overflow,
                    CompactionOutcomeKind::Failed,
                    &format!("Context overflow recovery failed: {error:#}"),
                    custom_instructions.as_deref(),
                    emit,
                ) {
                    return OverflowAttempt::Cancelled;
                }
                OverflowAttempt::Finished
            }
        }
    }
}
