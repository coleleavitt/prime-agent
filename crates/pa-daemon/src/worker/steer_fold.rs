//! The worker's [`SteeringFold`]: at each boundary of the running turn,
//! the steering lane's front items that can join it leave the lane and are
//! admitted into the running turn by the session (Claude Code's mid-turn
//! delivery), instead of ending the run and starting the next one on them.
//!
//! An item joins when it is a plain user steer: queued by a client
//! (visible, ordinary turn policy), text only, no injected row, no session
//! command, no agent-message or scheduler origin. A host notice joins too,
//! as its own row (Claude Code folds its task notifications in after a tool
//! batch): a finished background command, a watch event or a child agent's
//! completion queued on a busy session ([`FOLDABLE_NOTICE_TYPES`]). An agent
//! message joins as its `agent_message` row (Claude Code's `SendMessage` to
//! a running agent). Everything else (heartbeats, other injected rows) keeps
//! the stop-and-restart delivery. A folded item's waiter (`prompt_and_wait`)
//! settles with the run it joined; its admission id counts as running. A
//! steer the session refused (an installed feature's prompt review) goes
//! back to the lane's front and the run ends for it, so the restart's
//! admission refuses it the usual, visible way. A held input pause (a
//! client editing the queue, an agent message's admission committing)
//! keeps the lane where it is.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pa_core::session_engine::steering_fold::{FoldedSteer, SteeringFold};
use pa_types::sync::MutexExt;
use tokio::sync::oneshot;

use super::queue::{
    QueueCheckpoint,
    QueuedItem,
    TurnPolicy,
    TurnSettle,
    checkpoint_queue_recovery,
};
use super::session_core::SessionCore;
use super::summary::session_snapshot;
use crate::journal::WorkerRecoveryJournal;

/// The folding state the session core carries.
#[derive(Default)]
pub(crate) struct FoldState {
    /// Items taken from the lane, awaiting the session's verdict, by ticket.
    pub(crate) taken: HashMap<u64, QueuedItem>,
    /// Waiters of folded items: they settle with the running turn.
    pub(crate) done: Vec<oneshot::Sender<TurnSettle>>,
    /// Admission ids of folded items: cleared with the running turn.
    pub(crate) admissions: Vec<String>,
    /// The lane's front item was refused by the fold: it waits for the
    /// restart (cleared when a turn picks up the lane).
    pub(crate) front_refused: bool,
    /// The user steers taken that no settled run has consumed: journaled with
    /// the lanes, so a crash cannot lose them (`super::folded_steers`).
    pub(crate) unconsumed: Vec<super::folded_steers::UnconsumedSteer>,
}

/// The host notice rows that join a running turn: a finished background
/// command, a watch event, a monitor's lines, a background cell's end, an
/// installed feature's notice (an async hook asking to wake the agent), a
/// child agent's completion or failure (Claude Code's agent
/// `<task-notification>`).
pub(crate) const FOLDABLE_NOTICE_TYPES: [&str; 7] = [
    pa_core::session_engine::messages::ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
    crate::agent_watch::AGENT_WATCH_NOTICE_CUSTOM_TYPE,
    pa_core::session_engine::messages::MONITOR_EVENT_CUSTOM_TYPE,
    pa_core::session_engine::messages::BACKGROUND_CELL_CUSTOM_TYPE,
    pa_core::features::FEATURE_NOTICE_CUSTOM_TYPE,
    pa_core::session_engine::rlm_notices::RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
    pa_core::session_engine::rlm_notices::RLM_CHILD_FAILURE_CUSTOM_TYPE,
];

/// Whether a custom row of `kind` can join a running turn (and is then
/// persisted as that row).
pub(crate) fn is_folded_row_type(kind: &str) -> bool {
    FOLDABLE_NOTICE_TYPES.contains(&kind)
        || kind == pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE
}

/// Whether `item` is an agent message delivered on the steering lane
/// (`agent_message.send`, `rlm.send_message`): it joins a running turn as
/// its own `agent_message` row, Claude Code's `SendMessage` "queued for
/// delivery at its next tool round".
fn is_steered_agent_message(item: &QueuedItem) -> bool {
    item.agent_message.is_some()
        && item.policy == TurnPolicy::Injected
        && item.images.is_empty()
        && item.queue_key.is_none()
        && item.custom_message.as_ref().is_some_and(|row| {
            row.get("customType").and_then(serde_json::Value::as_str)
                == Some(pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE)
        })
}

/// Whether `item` can join a running turn.
fn joinable(item: &QueuedItem) -> bool {
    if is_steered_agent_message(item) {
        return true;
    }
    let plain = item.queue_visible
        && item.policy == TurnPolicy::Queued
        && item.images.is_empty()
        && item.agent_message.is_none()
        && item.queue_key.is_none();
    plain
        && match &item.custom_message {
            None => crate::session_commands::parse_prompt_session_command(&item.message).is_none(),
            Some(row) => row
                .get("customType")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| FOLDABLE_NOTICE_TYPES.contains(&kind)),
        }
}

/// The worker's steering lane as the session's [`SteeringFold`].
pub(crate) struct WorkerSteeringFold {
    pub(crate) core: Arc<Mutex<SessionCore>>,
    pub(crate) events: Arc<super::EventPump>,
    pub(crate) recovery: Arc<Mutex<Option<WorkerRecoveryJournal>>>,
    pub(crate) input_pauses: crate::session_input_pause::InputPauseTable,
    pub(crate) next_ticket: AtomicU64,
}

impl WorkerSteeringFold {
    /// The lane changed: journal it and tell the clients.
    fn publish(&self) {
        checkpoint_queue_recovery(
            &self.recovery,
            &self.core,
            QueueCheckpoint::Admitted {
                operation: "steer_folded",
            },
            None,
        );
        let mut core = self.core.lock_or_recover();
        let snapshot = session_snapshot(&core);
        if core.last_action_snapshot.as_ref() == Some(&snapshot) {
            return;
        }
        core.last_action_snapshot = Some(snapshot.clone());
        let sequence = core.last_event_sequence + 1;
        core.last_event_sequence = sequence;
        let meta = crate::protocol::create_daemon_event_meta(
            &core.active_session_id,
            sequence,
            None,
            Some(&core.generation),
        );
        let outbound = crate::protocol::DaemonOutbound::SessionEvent {
            active_session_id: core.active_session_id.clone(),
            event: serde_json::json!({ "type": "session_action_update", "actions": snapshot }),
            meta: Some(meta),
            rest: serde_json::Map::default(),
        };
        drop(core);
        if let Ok(payload) = serde_json::to_vec(&outbound) {
            self.events
                .send(super::OutboundFrame::session_event(payload));
        }
    }
}

impl SteeringFold for WorkerSteeringFold {
    fn take(&self) -> Vec<FoldedSteer> {
        let mut taken = Vec::new();
        if self.input_pauses.paused() {
            return taken;
        }
        {
            let mut core = self.core.lock_or_recover();
            // Only a running turn takes steers; a paused or aborting lane keeps them.
            if !core.busy
                || core.abort_requested
                || core.queued_input_suspended
                || core.steer_fold.front_refused
            {
                return taken;
            }
            let anchor = super::folded_steers::fold_anchor(&core);
            while core.steering.front().is_some_and(joinable) {
                let Some(item) = core.steering.pop_front() else {
                    break;
                };
                let ticket = self.next_ticket.fetch_add(1, Ordering::Relaxed);
                if super::folded_steers::is_user_steer(&item) {
                    // Journaled by the publish below, with the lanes it left.
                    core.steer_fold
                        .unconsumed
                        .push(super::folded_steers::UnconsumedSteer {
                            ticket,
                            record: crate::journal::WorkerFoldedSteerRecord {
                                item: super::queue::queue_item_record(&item),
                                after_entry_id: anchor.clone(),
                                admitted_text: None,
                            },
                        });
                }
                if let Some(admission) = &item.admission_id {
                    core.running_admission_ids.insert(admission.clone());
                }
                taken.push(FoldedSteer {
                    text: item.message.clone(),
                    ticket,
                    custom: item.custom_message.clone(),
                    admitted: None,
                });
                core.steer_fold.taken.insert(ticket, item);
            }
        }
        if !taken.is_empty() {
            self.publish();
        }
        taken
    }

    fn settled(&self, steer: FoldedSteer, outcome: Result<(), String>) {
        let mut core = self.core.lock_or_recover();
        let Some(mut item) = core.steer_fold.taken.remove(&steer.ticket) else {
            return;
        };
        match outcome {
            Ok(()) => {
                if let Some(done) = item.done.take() {
                    core.steer_fold.done.push(done);
                }
                if let Some(admission) = item.admission_id.take() {
                    core.steer_fold.admissions.push(admission);
                }
                // The row the transcript will carry: an expanded steer's text must be
                // durable before a model call can persist it (the crash restore matches it).
                let expanded = core
                    .steer_fold
                    .unconsumed
                    .iter_mut()
                    .find(|unconsumed| unconsumed.ticket == steer.ticket)
                    .is_some_and(|unconsumed| {
                        let expanded = steer
                            .admitted
                            .as_ref()
                            .is_some_and(|text| *text != unconsumed.record.item.message);
                        unconsumed.record.admitted_text.clone_from(&steer.admitted);
                        expanded
                    });
                drop(core);
                if expanded {
                    self.publish();
                }
            }
            Err(reason) => {
                eprintln!("a queued steer was refused mid-run; it waits for the restart: {reason}");
                if let Some(admission) = &item.admission_id {
                    core.running_admission_ids.remove(admission);
                }
                core.steer_fold
                    .unconsumed
                    .retain(|unconsumed| unconsumed.ticket != steer.ticket);
                core.steering.push_front(item);
                core.steer_fold.front_refused = true;
                drop(core);
                self.publish();
            }
        }
    }
}
