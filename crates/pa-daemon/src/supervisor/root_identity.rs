//! The root-identity follow (the fork-isolation seam, operator bug #5): a
//! whole-session replacement moves the worker onto a NEW durable session under
//! its UNCHANGED active session id; the descriptor, persisted record, and
//! binding table follow the roster under the descriptor lock (older never wins).

use std::sync::Arc;

use pa_types::daemon::DaemonWorkerDescriptor;
use pa_types::sync::MutexExt;
use serde_json::Value;
use tokio::sync::MutexGuard;

use super::Supervisor;
use crate::registry::ResidentWorker;

/// The retry cadence: doubling to the 5s cap (a slow-but-alive worker's boot pull
/// times out; the retry converges on its answer).
const RECONCILIATION_BACKOFF_MS: u64 = 250;
const RECONCILIATION_BACKOFF_MAX_MS: u64 = 5_000;

impl Supervisor {
    /// The boot's durable-pending repair: apply the side record's moved-to identity to
    /// the resident BEFORE any routing or relaunch uses the stale record.
    pub(crate) async fn apply_identity_pending(&self, resident: &Arc<ResidentWorker>) {
        let Some((session_id, session_file, moved_at)) =
            crate::descriptor::read_identity_pending(&resident.descriptor_path)
        else {
            return;
        };
        let mut descriptor = resident.descriptor.lock().await;
        // The freshness gate: the side record only wins while the record is STRICTLY OLDER
        // than the move — a later swap whose persist succeeded must never roll back onto
        // this older pending (obsolete at equality).
        if descriptor.updated_at.as_str() >= moved_at.as_str() {
            drop(descriptor);
            if let Err(error) = crate::descriptor::clear_identity_pending(&resident.descriptor_path)
            {
                self.log_line(&format!(
                    "the obsolete identity-pending record for worker {} did not clear: {error:#}",
                    resident.worker_id
                ));
            }
            return;
        }
        if descriptor.root_session_id.as_deref() != Some(session_id.as_str())
            || descriptor.session_file.as_deref() != Some(session_file.as_str())
        {
            descriptor.root_session_id = Some(session_id.clone());
            descriptor.session_file = Some(session_file.clone());
            descriptor.create_command.session_path = Some(session_file.clone());
            descriptor.create_command.no_session = None;
        }
        match crate::descriptor::persist_worker(&resident.descriptor_path, &descriptor) {
            Ok(()) => {
                resident.clear_identity_persist_pending();
                if let Err(error) =
                    crate::descriptor::clear_identity_pending(&resident.descriptor_path)
                {
                    self.log_line(&format!(
                        "the identity-pending record for worker {} did not clear after the boot repair: {error:#}",
                        resident.worker_id
                    ));
                }
            }
            Err(error) => {
                resident.mark_identity_persist_pending();
                self.log_line(&format!(
                    "the boot applied worker {}'s pending identity but the record persist failed (repairing on the first roster write): {error:#}",
                    resident.worker_id
                ));
            }
        }
    }

    /// The quarantine's retry path: a slow-but-alive worker's boot reconciliation pull can
    /// time out — re-run it on a backoff until the live word lands (an accepted roster
    /// write clears the quarantine) or the worker leaves the registry.
    pub(crate) fn spawn_identity_reconciliation_retry(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
    ) {
        let supervisor = Arc::clone(self);
        let resident = Arc::clone(resident);
        tokio::spawn(async move {
            let mut backoff_ms = RECONCILIATION_BACKOFF_MS;
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(RECONCILIATION_BACKOFF_MAX_MS);
                if supervisor
                    .shutting_down
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    // The shutdown exit: a stopping daemon never leaves the retry spinning.
                    return;
                }
                if !resident.identity_quarantined() {
                    // The live word already landed elsewhere (its own roster push or a pull).
                    return;
                }
                if supervisor.registry.get(&resident.worker_id).await.is_none() {
                    // The death verdict: the persisted identity serves the
                    // lazy re-open, never this quarantined resident.
                    return;
                }
                if supervisor.refresh_roster_entry(&resident).await {
                    // The pull landed: the roster write carried the
                    // identity follow and cleared the quarantine.
                    return;
                }
            }
        });
    }

    /// Follow the roster's root row for one worker's address, idempotent, under the
    /// caller's descriptor guard: when the row names a different durable session, the
    /// descriptor, persisted record, durable create command, and binding table all move
    /// onto it. `false` means the write was NOT the root's own, so the quarantine stays.
    pub(crate) fn sync_root_identity_from_roster(
        &self,
        resident: &Arc<ResidentWorker>,
        descriptor: &mut MutexGuard<'_, DaemonWorkerDescriptor>,
    ) -> bool {
        let summary = {
            let roster = self.roster.lock_or_recover();
            roster
                .by_active_session_id(&resident.worker_id)
                .map(|entry| entry.summary.clone())
        };
        let Some(summary) = summary else {
            // The roster holds no root row for this worker's address yet; the next
            // write triggers the follow.
            return false;
        };
        let (session_id, session_file) = match (
            summary.get("sessionId").and_then(Value::as_str),
            summary.get("sessionFile").and_then(Value::as_str),
        ) {
            (Some(session_id), Some(session_file))
                if !session_id.is_empty() && !session_file.is_empty() =>
            {
                (session_id.to_string(), session_file.to_string())
            }
            // A row without a durable identity (an in-memory `no_session` session) names no
            // file to follow, but it IS the root's own live word, so the quarantine lifts.
            _ => return true,
        };
        if descriptor.root_session_id.as_deref() == Some(session_id.as_str())
            && descriptor.session_file.as_deref() == Some(session_file.as_str())
            && !resident.identity_persist_pending()
        {
            return true;
        }
        descriptor.root_session_id = Some(session_id.clone());
        descriptor.session_file = Some(session_file.clone());
        // The durable create command must reopen the moved-to session on relaunch. A
        // worker that started `noSession` and switched onto a real file drops the in-memory
        // flag with the path (the create refuses `noSession`+`sessionPath`).
        descriptor.create_command.session_path = Some(session_file.clone());
        descriptor.create_command.no_session = None;
        // The durable record is the restart edge: a failed persist leaves the LIVE routing
        // correct while the record lags — keep the transition marked pending so the next
        // roster write repairs it.
        let persisted = crate::descriptor::persist_worker(&resident.descriptor_path, descriptor)
            .or_else(|error| {
                let retry =
                    crate::descriptor::persist_worker(&resident.descriptor_path, descriptor);
                match retry {
                    Ok(()) => Ok(()),
                    Err(_retry_failed) => Err(error),
                }
            });
        match persisted {
            Ok(()) => {
                resident.clear_identity_persist_pending();
                // The repair landed; a failed removal leaves a stale record a later boot
                // could roll back onto — surface it (the next repair retries).
                if let Err(clear_error) =
                    crate::descriptor::clear_identity_pending(&resident.descriptor_path)
                {
                    self.log_line(&format!(
                        "the identity-pending record for worker {} did not clear after the repair (retrying on the next roster write): {clear_error:#}",
                        resident.worker_id
                    ));
                }
            }
            Err(error) => {
                resident.mark_identity_persist_pending();
                // The durable pending: record the moved-to identity beside the descriptor so a
                // restart applies it before any routing or relaunch (the in-memory marker dies
                // with the process; the stale record would serve the superseded session).
                if let Err(pending_error) = crate::descriptor::write_identity_pending(
                    &resident.descriptor_path,
                    &session_id,
                    &session_file,
                    &crate::util::now_iso(),
                ) {
                    // The last resort: the side record could not land either. The boot's live
                    // reconciliation or the death verdict remain the safety nets — surface both.
                    self.log_line(&format!(
                        "session identity move for {} persisted neither record nor pending side record: {pending_error:#}",
                        resident.worker_id
                    ));
                }
                self.log_line(&format!(
                    "session identity move for {} did not persist (the pending side record carries it; repairing on the next roster write): {error:#}",
                    resident.worker_id
                ));
                self.note_daemon_event("root_identity_persist_failed", None);
            }
        }
        // The binding table learns the moved-to identity here (under the same guard as
        // the move): a stale-id rebind never resolves a superseded binding.
        self.record_session_binding(
            &resident.worker_id,
            Some(session_id.as_str()),
            Some(session_file.as_str()),
        );
        // The durable ids never ride the log (the logging discipline); the worker's
        // address identifies the move.
        self.log_line(&format!(
            "session identity moved: worker {} now serves its current session (the root-identity follow ran)",
            resident.worker_id
        ));
        true
    }
}
