//! Resume after Stop, the worker's half: the turn state the parent's resume
//! check reads (was this turn's prompt typed after the last Stop?), the
//! child's stopped flag that refuses other agents' messages until its parent
//! resumes it, and the [`ResumeGate`] the children registry asks.
use std::sync::{Arc, Mutex, Weak};

use pa_core::session_engine::rlm_notices::RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE;
use pa_core::session_engine::rlm_stop::ResumeSender;
use pa_types::sync::MutexExt;
use serde_json::Value;

use super::{QueueCheckpoint, QueuePriority, QueuedItem, SessionCore, checkpoint_queue_recovery};
use crate::journal::WorkerRecoveryJournal;
use crate::rlm_children::ResumeGate;

/// The worker's resume-after-Stop state (all off at start: a fresh worker
/// has seen no Stop and no typed prompt since one).
#[derive(Debug, Default)]
pub(crate) struct StopState {
    /// A prompt the user typed was admitted since the last sweeping Stop.
    typed_since_stop: bool,
    /// The running (or last) turn answers such a prompt.
    pub(crate) turn_answers_typed: bool,
    /// This child was ended by its parent's sweeping Stop with
    /// `resumeAfterStop` on, and has not been resumed.
    pub(crate) stopped_by_user: bool,
    /// Its parent interrupted this child (`rlm.interrupt_subagent`): the
    /// child's own notices queue without starting a turn until the parent
    /// or the user writes to it again.
    pub(crate) held_by_parent: bool,
}

impl StopState {
    /// The user typed a prompt into this session: it answers the Stop, and
    /// a stopped child the user writes to directly is the user's again.
    pub(crate) fn note_typed_prompt(&mut self) {
        self.typed_since_stop = true;
        self.stopped_by_user = false;
        self.held_by_parent = false;
    }

    /// A sweeping Stop: earlier prompts no longer count as typed after it.
    pub(crate) fn note_sweep(&mut self) {
        self.typed_since_stop = false;
        self.turn_answers_typed = false;
    }

    /// A turn picked up `batch`: it answers a typed prompt when one of its
    /// rows is the user's own and was typed after the last Stop.
    pub(crate) fn note_pickup(&mut self, batch: &[QueuedItem]) {
        self.turn_answers_typed = self.typed_since_stop && batch.iter().any(is_typed_prompt);
    }
}

/// A queued row the user typed (not an injected row or an agent's message).
pub(crate) fn is_typed_prompt(item: &QueuedItem) -> bool {
    item.priority == QueuePriority::Human && item.custom_message.is_none()
}

/// The parent worker's [`ResumeGate`].
pub(crate) struct WorkerResumeGate {
    pub(crate) core: Arc<Mutex<SessionCore>>,
    pub(crate) recovery: Arc<Mutex<Option<WorkerRecoveryJournal>>>,
    pub(crate) engine: Weak<crate::agent_engine::AgentSessionEngine>,
}

impl ResumeGate for WorkerResumeGate {
    fn enabled(&self) -> bool {
        self.engine
            .upgrade()
            .is_some_and(|engine| engine.resume_after_stop_enabled())
    }

    fn sender_turn(&self) -> Option<ResumeSender> {
        let core = self.core.lock_or_recover();
        if core.shutdown_requested {
            return None;
        }
        Some(ResumeSender {
            is_main: core.rlm_depth == 0,
            turn_live: core.busy && !core.turn_cancelled,
            user_prompt_waiting: core
                .steering
                .iter()
                .chain(core.follow_up.iter())
                .any(is_typed_prompt),
            answers_typed_prompt: core.stop.turn_answers_typed,
        })
    }

    fn withdraw_stop_notice(&self, child_id: &str) {
        let is_stop_notice = |item: &QueuedItem| {
            item.custom_message.as_ref().is_some_and(|row| {
                let details = row.get("details");
                row.get("customType").and_then(Value::as_str)
                    == Some(RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE)
                    && details.and_then(|details| details.get("kind"))
                        == Some(&Value::from("stopped"))
                    && details.and_then(|details| details.get("childId"))
                        == Some(&Value::from(child_id))
            })
        };
        let withdrawn = {
            let mut core = self.core.lock_or_recover();
            let queued = core.steering.len() + core.follow_up.len();
            core.steering.retain(|item| !is_stop_notice(item));
            core.follow_up.retain(|item| !is_stop_notice(item));
            core.steering.len() + core.follow_up.len() != queued
        };
        if withdrawn {
            checkpoint_queue_recovery(
                &self.recovery,
                &self.core,
                QueueCheckpoint::Settle {
                    operation: "queue_purged",
                },
                None,
            );
        }
    }

    fn note_outcome(&self, outcome: &'static str) {
        if let Some((client, session_id)) = self
            .engine
            .upgrade()
            .and_then(|engine| engine.delegation_telemetry())
        {
            pa_core::session_engine::telemetry::track_subagent_resume_after_stop(
                &client,
                &session_id,
                outcome,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(priority: QueuePriority, custom: bool) -> QueuedItem {
        QueuedItem {
            message: "text".to_string(),
            priority,
            preview: None,
            custom_message: custom.then(|| serde_json::json!({ "customType": "cron" })),
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: super::super::TurnPolicy::Queued,
            forced_batch: false,
            traceparent: None,
        }
    }

    /// Only a turn that delivers a prompt the user typed after the last Stop
    /// answers it: not one typed before the Stop, not an injected row.
    #[test]
    fn only_a_prompt_typed_after_the_stop_answers_it() {
        let typed = item(QueuePriority::Human, false);
        let injected = item(QueuePriority::Background, true);
        let mut state = StopState::default();
        state.note_typed_prompt();
        state.note_sweep();
        state.note_pickup(std::slice::from_ref(&typed));
        assert!(!state.turn_answers_typed, "typed before the Stop");
        state.note_typed_prompt();
        state.note_pickup(std::slice::from_ref(&injected));
        assert!(!state.turn_answers_typed, "an injected row");
        state.note_pickup(&[injected, typed]);
        assert!(state.turn_answers_typed);
    }
}
