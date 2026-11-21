//! The sweeping Stop (Claude Code 2.1.330's `tue`/`Zmt`): `/stop` and the
//! ACP stop end every running child, mark each with what the Stop left
//! ([`StopMarker`]), and hand the parent one stop notice per child for its
//! next turn. With `experimental.resumeAfterStop` on the children stay
//! resumable by the parent's model (see `resume_gate`); off, the Stop ends
//! them for good.
use std::path::Path;

use pa_core::session_engine::rlm_notices::{
    RlmChildTerminalNotice,
    create_rlm_child_terminal_notice_with,
};
use pa_core::session_engine::rlm_stop::{StopMarker, StopSweep};

use super::run_state::RunEvent;
use super::{
    Arc,
    ChildRecord,
    Duration,
    Instant,
    KILL_TIMEOUT_MS,
    Map,
    Mutex,
    SupervisorChildSessions,
    SupervisorChildSessionsInner,
    now_ms,
};

/// The cancel reason a swept run carries (the roster row's `error`).
const STOPPED_BY_USER: &str = "Stopped by user";

impl SupervisorChildSessions {
    /// End every running child for a sweeping Stop (see the module docs):
    /// `leave_resumable` is the `resumeAfterStop` switch. A factory child is
    /// cancelled like `cancel_rlm_child` does (its factory reads the settle
    /// through collect), without a marker or a notice.
    pub async fn sweep_for_stop(&self, leave_resumable: bool) -> StopSweep {
        self.inner.sweep_for_stop(leave_resumable).await
    }
}

impl SupervisorChildSessionsInner {
    pub(super) async fn sweep_for_stop(&self, leave_resumable: bool) -> StopSweep {
        // One deadline for the whole walk, as the close walk does.
        let deadline = Instant::now() + Duration::from_millis(KILL_TIMEOUT_MS);
        let mut sweep = StopSweep {
            resumable: leave_resumable,
            ..StopSweep::default()
        };
        let children = self.children.lock().await.clone();
        for record in &children {
            let claim = {
                let mut row = record.lock().await;
                let reason = if row.factory {
                    "Cancelled by user"
                } else {
                    STOPPED_BY_USER
                };
                row.run
                    .apply(RunEvent::Cancel {
                        reason: Some(reason.to_string()),
                    })
                    .then(|| {
                        let notice_was_delivered = row.notice_delivered;
                        row.notice_delivered = true;
                        (
                            notice_was_delivered,
                            row.active_session_id.clone(),
                            row.factory,
                        )
                    })
            };
            let Some((notice_was_delivered, active_session_id, factory)) = claim else {
                continue;
            };
            // With the switch on the child refuses other agents' messages
            // until its parent resumes it.
            let rest = if leave_resumable && !factory {
                Map::from_iter([(
                    super::STOPPED_BY_USER_MARKER.to_string(),
                    serde_json::Value::Bool(true),
                )])
            } else {
                Map::default()
            };
            if !self
                .abort_claimed_run(
                    record,
                    &active_session_id,
                    rest,
                    notice_was_delivered,
                    deadline,
                )
                .await
            {
                continue;
            }
            if !factory {
                let stop = {
                    let mut row = record.lock().await;
                    row.stop.sweep(leave_resumable);
                    row.stop
                };
                self.persist_stop_marker(record, stop).await;
                // Messages the child had not read stay parked in its queue
                // behind the abort (best-effort: an unreadable child reads
                // as having none).
                let unread_messages = self
                    .child_state(&active_session_id)
                    .await
                    .ok()
                    .and_then(|state| state.get("sessionActions")?.get("queuedCount")?.as_u64())
                    .is_some_and(|queued| queued > 0);
                let row = record.lock().await;
                sweep.notices.push(create_rlm_child_terminal_notice_with(
                    &RlmChildTerminalNotice::Stopped {
                        child_id: row.rlm_child_id.clone(),
                        session_name: row.session_name.clone(),
                        resumable: stop.swept_by_stop,
                        unread_messages,
                    },
                    &row.notice_extras(),
                    now_ms(),
                ));
                sweep.swept += 1;
            }
            self.fire_settle_hook(record).await;
        }
        sweep
    }

    /// Mirror one child's stop marker to its display file (best-effort: a
    /// child without one, or another child's file, is left alone).
    pub(super) async fn persist_stop_marker(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
        stop: StopMarker,
    ) {
        let (session_dir, child_id) = {
            let row = record.lock().await;
            (row.session_dir.clone(), row.rlm_child_id.clone())
        };
        let persisted = tokio::task::spawn_blocking(move || {
            let Some(mut display) =
                crate::rlm_ledger::read_rlm_subagent_display(Path::new(&session_dir))
            else {
                return Ok(false);
            };
            if display.child_id != child_id {
                return Ok(false);
            }
            display.stop = stop;
            crate::rlm_ledger::write_rlm_subagent_display(&display)
        })
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!(error)));
        if let Err(error) = persisted {
            eprintln!("pa-daemon: RLM child stop marker was not persisted: {error:#}");
        }
    }
}
