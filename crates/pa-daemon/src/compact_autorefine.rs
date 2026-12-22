//! The compact-trigger auto-refine scheduling (TS `_scheduleAutoRefineAfterCompaction`, armed
//! after every successful compaction): the daemon worker services the trigger off each turn's
//! settle in a background task (the inline-before-`Done` shape held the next prompt behind the
//! whole review); ACP consumes it at the serialized checkpoint between turns. The per-turn
//! memory-extraction round runs here too. Every round hands back the committed rows, which
//! the worker writes (`worker::emit_committed_refinement`).

use pa_core::session_engine::refine::{CommittedRefinement, PerTurnRunOutcome};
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
            // Without a worker there is no session file to write the rows to
            // (the worker's sink writes them); observe errors instead of
            // silently discarding the task.
            self.runtime.spawn(async move {
                match pending.await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => eprintln!("pa-daemon: refinement failed: {error:#}"),
                    Err(error) => eprintln!("pa-daemon: refinement task failed: {error}"),
                }
            });
        }
    }

    /// Whether the built session has compact-trigger work: an armed trigger,
    /// a retained review, or the background observer's signal.
    pub(crate) fn compact_auto_refine_pending(&self) -> bool {
        let guard = self.session.blocking_lock();
        match guard.as_deref() {
            Some(engine) => self
                .runtime
                .block_on(engine.session.compact_auto_refine_pending()),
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
    ) -> anyhow::Result<Option<CommittedRefinement>> {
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
                .consume_compact_auto_refine(&model, api_key, global_harness_dir)
                .await
        })
    }

    /// Claude Code's per-turn `[extractMemories]` round on the session's
    /// own model (`auto_refine_per_turn`, gated there by
    /// `experimental.perTurnMemory`). `Ok(None)` when no session is built.
    /// The engine is cloned out of the slot: the refinement's commit waits
    /// for the agent's idle boundary, which must not hold the session slot
    /// the turn boundary takes.
    pub(crate) fn extract_memories(
        &self,
        user_message_count: u32,
    ) -> anyhow::Result<Option<PerTurnRunOutcome>> {
        let model = self.session_model()?;
        let (_, api_key) = self.resolve_request_target(model.clone());
        let engine = self.session.blocking_lock().clone();
        let Some(engine) = engine else {
            return Ok(None);
        };
        let outcome = self.runtime.block_on(engine.session.auto_refine_per_turn(
            &model,
            api_key,
            self.config.global_harness_dir(),
            user_message_count,
        ))?;
        match &outcome {
            PerTurnRunOutcome::Skipped(reason) => tracing::info!(
                target: "pa_daemon::memory_extract",
                reason = reason.log_tail(),
                "[extractMemories] skipping",
            ),
            PerTurnRunOutcome::Declined(declined) => tracing::info!(
                target: "pa_daemon::memory_extract",
                rationale = %declined.rationale,
                "[extractMemories] review declined",
            ),
            PerTurnRunOutcome::Ran(committed) => tracing::info!(
                target: "pa_daemon::memory_extract",
                count = committed.result.applied_edits.iter().filter(|edit| edit.applied).count()
                    + pa_core::refinement::extension::applied_extension_changes(
                        &committed.result.extensions,
                    )
                    .len(),
                "[extractMemories] refinement applied",
            ),
        }
        Ok(Some(outcome))
    }
}
