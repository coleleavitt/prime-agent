//! The compact-trigger auto-refine scheduling (TS `_scheduleAutoRefineAfterCompaction`, armed
//! after every successful compaction): the daemon worker services the trigger off each turn's
//! settle in a background task (the inline-before-`Done` shape held the next prompt behind the
//! whole review); ACP consumes it at the serialized checkpoint between turns.

use pa_core::refinement::RefinementResult;
use pa_core::session_engine::auto_refine_trigger::CompactAutoRefineSurface;
use pa_types::sync::MutexExt;

use crate::agent_engine::AgentSessionEngine;

impl AgentSessionEngine {
    pub(crate) fn report_background_refinement(
        &self,
        pending: tokio::task::JoinHandle<
            anyhow::Result<pa_core::session_engine::refine::CommittedRefinement>,
        >,
    ) {
        let sink = self.refinement_completion_sink.lock_or_recover().clone();
        if let Some(sink) = sink {
            sink(pending);
        } else {
            // Non-worker hosts can omit the stream sink; durable core rows still
            // persist. Observe errors instead of silently discarding the task.
            self.runtime.spawn(async move {
                match pending.await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => eprintln!("pa-daemon: refinement failed: {error:#}"),
                    Err(error) => eprintln!("pa-daemon: refinement task failed: {error}"),
                }
            });
        }
    }

    /// Whether a compaction armed the compact-trigger review on the built
    /// session (TS `_compactAutoRefinePending`).
    pub(crate) fn compact_auto_refine_pending(&self) -> bool {
        let guard = self.session.blocking_lock();
        match guard.as_deref() {
            Some(engine) => self
                .runtime
                .block_on(async { engine.session.compact_auto_refine_pending() }),
            None => false,
        }
    }

    /// Arm the trigger after one successful compaction (TS
    /// `_scheduleAutoRefineAfterCompaction`): no-op without the refine surface.
    pub(crate) fn mark_compact_auto_refine_pending(&self) {
        let guard = self.session.blocking_lock();
        if let Some(engine) = guard.as_deref() {
            self.runtime
                .block_on(async { engine.session.mark_compact_auto_refine_pending() });
        }
    }

    /// Count one settled non-error assistant turn into the review prompt's
    /// turn line (TS `_assistantTurnsSinceAutoRefine`'s `message_end` increment).
    pub(crate) fn note_settled_turn_since_auto_refine_review(&self) {
        let guard = self.session.blocking_lock();
        if let Some(engine) = guard.as_deref() {
            self.runtime
                .block_on(async { engine.session.note_settled_turn_since_auto_refine_review() });
        }
    }

    /// The shared round body (the `compact` command path and the turn
    /// settle both run it): the pending pre-check, the TS busy gates, then
    /// the pa-core consumption. `Ok(None)` is every silent outcome.
    pub(crate) fn consume_compact_auto_refine_round(
        &self,
    ) -> anyhow::Result<Option<RefinementResult>> {
        if !self.compact_auto_refine_pending() {
            return Ok(None);
        }
        // TS `_maybeAutoRefine` defers while the agent is active and behind
        // queued work; only the queued-work check remains live here.
        let busy = {
            let guard = self.session.blocking_lock();
            match guard.as_deref() {
                Some(engine) => self
                    .runtime
                    .block_on(async { engine.session.agent().has_queued_messages() }),
                None => false,
            }
        };
        if busy {
            return Ok(None);
        }
        // The session's live model: the compact-trigger review follows the
        // session's provider like the compaction that armed it (R8).
        let Ok(model) = self.session_model() else {
            // TS `_maybeAutoRefine` keeps the trigger armed when no model
            // is selected; the next boundary retries.
            return Ok(None);
        };
        let (model, api_key) = self.resolve_request_target(model);
        let global_harness_dir = self.config.global_harness_dir();
        // The lock covers the clone only (see `run_compaction`): holding the
        // session mutex across the review serialized every client read seam
        // behind it. The cloned engine keeps the round alive across a rebuild.
        let engine = {
            let guard = self.session.blocking_lock();
            guard.clone()
        };
        let Some(engine) = engine else {
            return Ok(None);
        };
        self.runtime.block_on(async {
            engine
                .session
                .consume_compact_auto_refine(
                    &model,
                    api_key,
                    global_harness_dir,
                    CompactAutoRefineSurface::Checkpoint,
                )
                .await
        })
    }
}
