//! The turn's hidden context rows in the durable file.
//!
//! The worker owns the session's durable file (the engine's session is
//! in memory) and journals what the engine emits. The rows the session
//! engine sends without a frame of their own (the session context and its
//! updates, the reminders, the features' context:
//! [`pa_core::session_engine::context_rows::JOURNALED_HIDDEN_ROW_TYPES`])
//! never reached it, so a resumed session rebuilt a conversation without
//! them: its first request missed the prompt cache inside its lifetime,
//! re-sent the full session context, and lost the reminders the model had
//! read (2026-11-22: a subagent's requests carried 163 messages where its
//! file rebuilt 109).
//!
//! A turn's run-opening rows are staged before its accepted row
//! ([`AgentSessionEngine::emit_staged_turn_rows`]) and journaled ahead of
//! it, the order the request sends them; the admission then carries
//! exactly those rows. The exception is a worker's first turn, whose
//! session is built lazily after its accepted row renders: its rows are
//! journaled after that row (still journaled, so a resume finds the
//! session context, but one turn in a different order). The rows a run adds later (after a tool batch, the
//! prompt's feature context after the prompt) are journaled from the
//! loop's `message_end` (`run_once`), which skips the staged ones.

use pa_types::sync::MutexExt;

use super::{AgentSessionEngine, EngineEvent};
use crate::engine::session_wire_value;

impl AgentSessionEngine {
    /// Stage the next turn's context and reminder rows on the built session
    /// (an idle one: a busy session queues the prompt without them) and emit
    /// them as hidden custom rows. `false` once the emit stopped the turn.
    pub(in crate::agent_engine) fn emit_staged_turn_rows(
        &self,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> bool {
        // A session the worker has not built yet is not built here: the
        // accepted row renders before the lazy build (which can take a
        // while), and the build restores history up to it. That turn's rows
        // are journaled from the loop, after its accepted row.
        let rows = self.runtime.block_on(async {
            let guard = self.session.lock().await;
            let Some(engine) = guard.as_deref() else {
                return Vec::new();
            };
            if engine.session.agent().state().await.is_streaming {
                return Vec::new();
            }
            engine.session.stage_turn_context_rows().await
        });
        let values: Vec<serde_json::Value> = rows.iter().filter_map(session_wire_value).collect();
        {
            let mut journaled = self.journaled_turn_rows.lock_or_recover();
            journaled.clear();
            journaled.extend(values.iter().map(serde_json::Value::to_string));
        }
        for value in values {
            if !emit(EngineEvent::CustomMessage(value)) {
                return false;
            }
        }
        true
    }

    /// Drop rows staged for a turn that ended without its admission, and
    /// forget the journaled ones.
    pub(in crate::agent_engine) fn discard_staged_turn_rows(&self) {
        self.journaled_turn_rows.lock_or_recover().clear();
        self.runtime.block_on(async {
            if let Some(engine) = self.session.lock().await.as_deref() {
                engine.session.discard_staged_turn_context_rows();
            }
        });
    }
}

/// Discards the staged rows when the prompt that staged them returns,
/// whichever way it ends (admitted: nothing left to discard).
pub(in crate::agent_engine) struct StagedTurnRows<'a>(
    pub(in crate::agent_engine) &'a AgentSessionEngine,
);

impl Drop for StagedTurnRows<'_> {
    fn drop(&mut self) {
        self.0.discard_staged_turn_rows();
    }
}

/// Whether the journal takes the loop's settled custom row `value` of type
/// `custom_type`: one of the hidden row types, not already journaled as a
/// staged run-opening row (each staged row is skipped once).
pub(in crate::agent_engine) fn journals_hidden_row(
    journaled: &std::sync::Mutex<std::collections::HashSet<String>>,
    custom_type: &str,
    value: &serde_json::Value,
) -> bool {
    pa_core::session_engine::context_rows::is_journaled_hidden_row_type(custom_type)
        && !journaled.lock_or_recover().remove(&value.to_string())
}
