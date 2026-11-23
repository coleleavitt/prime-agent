//! Resume after Stop, the parent's half (Claude Code 2.1.330's `po`/`ms`):
//! a message from the parent's model to a child a sweeping Stop ended is
//! admitted only under [`check_resume`], re-checked after the setup, and an
//! admitted one brings the run back to `running` with its watcher. The
//! child worker adds the resumed note to the message (it refuses every
//! other sender while stopped).
use pa_core::session_engine::rlm_stop::{ResumeRefusal, ResumeSender, check_resume};
use pa_types::sync::MutexExt;

use super::run_state::RunEvent;
use super::{Arc, ChildRecord, Mutex, SupervisorChildSessions};

/// The parent worker's side of the resume check: it owns the turn state
/// the check reads and the queue a stop notice waits in. The turn reads
/// answer from memory; the outcome is fire-and-forget telemetry.
pub(crate) trait ResumeGate: Send + Sync {
    /// Whether `experimental.resumeAfterStop` is on now; off, a stopped
    /// child takes messages as before the port.
    fn enabled(&self) -> bool;
    /// The sending session's turn; `None` when it cannot be read.
    fn sender_turn(&self) -> Option<ResumeSender>;
    /// Drop a still-queued stop notice for `child_id` (superseded by the
    /// resume).
    fn withdraw_stop_notice(&self, child_id: &str);
    /// One resume attempt's outcome (`resumed` or a refusal code), for
    /// adoption telemetry.
    fn note_outcome(&self, outcome: &'static str);
}

/// One admitted resume: the record and the stop count the check saw.
pub(crate) struct ResumeTicket {
    record: Arc<Mutex<ChildRecord>>,
    user_stop_count: u32,
    gate: Arc<dyn ResumeGate>,
}

impl SupervisorChildSessions {
    /// Wire the parent worker's resume gate (once, at worker build).
    pub(crate) fn set_resume_gate(&self, gate: Arc<dyn ResumeGate>) {
        *self.inner.resume_gate.lock_or_recover() = Some(gate);
    }

    /// The first check of a message to `target`: `Ok(None)` when the target
    /// is not a child a Stop ended (or the switch is off), so the message
    /// goes as before; `Ok(Some)` when it may resume the child; `Err` with
    /// the refusal the sender's model reads.
    ///
    /// # Errors
    ///
    /// The refusal text.
    pub(crate) async fn admit_resume(&self, target: &str) -> Result<Option<ResumeTicket>, String> {
        let Some(record) = self.inner.find_record(target).await else {
            return Ok(None);
        };
        let (stop, name) = {
            let row = record.lock().await;
            (row.stop, row.rlm_child_id.clone())
        };
        if !stop.stopped_by_user {
            return Ok(None);
        }
        let gate = self.inner.resume_gate.lock_or_recover().clone();
        let Some(gate) = gate.filter(|gate| gate.enabled()) else {
            return Ok(None);
        };
        let verdict = match gate.sender_turn() {
            Some(sender) => check_resume(&stop, &sender),
            None => Err(ResumeRefusal::CheckFailed),
        };
        match verdict {
            Ok(()) => Ok(Some(ResumeTicket {
                record,
                user_stop_count: stop.user_stop_count,
                gate,
            })),
            Err(refusal) => {
                gate.note_outcome(refusal.code());
                Err(refusal.text(&name))
            }
        }
    }

    /// The re-check after the setup (Claude Code's `changed_in_set_up`): a
    /// Stop that reached the child since [`Self::admit_resume`] refuses.
    ///
    /// # Errors
    ///
    /// The refusal text.
    pub(crate) async fn confirm_resume(&self, ticket: &ResumeTicket) -> Result<(), String> {
        let row = ticket.record.lock().await;
        if row.stop.swept_by_stop && row.stop.user_stop_count == ticket.user_stop_count {
            return Ok(());
        }
        let refusal = ResumeRefusal::ChangedInSetUp;
        ticket.gate.note_outcome(refusal.code());
        Err(refusal.text(&row.rlm_child_id))
    }

    /// The message reached the child: the markers clear on disk, the run
    /// is live again with a fresh notice owed and its settle watcher, and a
    /// still-queued stop notice for it leaves the parent's queue.
    pub(crate) async fn finish_resume(&self, ticket: ResumeTicket) {
        let ResumeTicket {
            record,
            gate,
            user_stop_count,
        } = ticket;
        let (stop, child_id) = {
            let mut row = record.lock().await;
            if !row.stop.swept_by_stop || row.stop.user_stop_count != user_stop_count {
                gate.note_outcome(ResumeRefusal::ChangedInSetUp.code());
                return;
            }
            row.stop.resume();
            row.run.apply(RunEvent::ResumeAfterStop);
            row.notice_delivered = false;
            row.replied_since_task = false;
            row.interrupted = false;
            row.return_recorded = false;
            (row.stop, row.rlm_child_id.clone())
        };
        self.inner.persist_stop_marker(&record, stop).await;
        self.inner.refresh_running().await;
        self.inner.emit_child_update(&record).await;
        gate.withdraw_stop_notice(&child_id);
        gate.note_outcome("resumed");
        let watcher = Arc::clone(&self.inner);
        tokio::spawn(async move { watcher.watch_child_settle(&record).await });
    }

    /// Test seam: leave one pushed child as a resumable sweeping Stop does.
    #[cfg(test)]
    pub(crate) async fn stop_test_child(&self, child_id: &str) {
        let Some(record) = self.inner.find_record(child_id).await else {
            panic!("no child {child_id}");
        };
        let mut row = record.lock().await;
        row.run.apply(RunEvent::Cancel {
            reason: Some("Stopped by user".to_string()),
        });
        row.stop.sweep(/*leave_resumable*/ true);
    }
}
