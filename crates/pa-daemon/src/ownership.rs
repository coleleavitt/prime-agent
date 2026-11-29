//! The owned-session and worker-recovery surface: `complete_owned_session`
//! stops the owned worker, `promote_owned_session` clears the owner so the
//! session outlives its creating client, and `retry_worker` is the
//! supervisor's manual recovery trigger (the worker never sees it).

use std::sync::Arc;

use pa_types::daemon::{DaemonCommand, DaemonWorkerLifecycle};
use serde_json::{Value, json};

use crate::backpressure::RouteAdmission;
use crate::descriptor::persist_worker;
use crate::protocol::{response_failure, response_line, response_success};
use crate::registry::ResidentWorker;
use crate::supervisor::{ROUTE_TIMEOUT_MS, Supervisor};

impl Supervisor {
    /// Resolve the resident a `retry_worker` targets: the direct match on
    /// the root active session id or the root persisted session id, then
    /// the generic selector resolution. This is the ONE descriptor-scan
    /// primitive behind the owned-session arms, so the boot-reconciliation
    /// quarantine fences HERE: a quarantined resident never matches, and
    /// the refusal reads as the unknown session.
    async fn resolve_retry_target(&self, selector: &str) -> Result<Arc<ResidentWorker>, String> {
        for resident in self.registry.list().await {
            if resident.identity_quarantined() {
                continue;
            }
            let matches = {
                let descriptor = resident.descriptor.lock().await;
                descriptor.root_active_session_id == selector
                    || descriptor.root_session_id.as_deref() == Some(selector)
            };
            if matches {
                return Ok(resident);
            }
        }
        match self.registry.resolve(selector).await {
            Ok(resident) => Ok(resident),
            Err(_) => Err(format!("Unknown active session: {selector}")),
        }
    }

    /// `complete_owned_session`: the owner stops its session worker (the
    /// TS ownership check, then `stopWorker`).
    pub(crate) async fn handle_complete_owned_session(
        self: &Arc<Self>,
        command: &DaemonCommand,
        effective_client_id: &str,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let DaemonCommand::CompleteOwnedSession {
            active_session_id, ..
        } = command
        else {
            return Self::owned_failure(command_id, type_name, "invalid command");
        };
        let resident = match self.resolve_retry_target(active_session_id).await {
            Ok(resident) => resident,
            Err(error) => return Self::owned_failure(command_id, type_name, &error),
        };
        let owner = resident.descriptor.lock().await.owner_client_id.clone();
        if owner.as_deref() != Some(effective_client_id) {
            return Self::owned_failure(
                command_id,
                type_name,
                "Session is not owned by this client",
            );
        }
        // TS `stopWorker`: the owned stop tears the worker down; the
        // ephemeral schedule cancel rides `stop_worker` itself. The stop's
        // durable intent persists before the worker is told, and a persist
        // failure fails the owned stop.
        if let Err(error) = self.stop_worker(&resident).await {
            return Self::owned_failure(
                command_id,
                type_name,
                &format!("Failed to persist the session stop: {error:#}"),
            );
        }
        (
            vec![response_line(&response_success(
                Some(command_id),
                type_name,
                None,
            ))],
            false,
        )
    }

    /// `promote_owned_session`: the owner clears the ownership so the
    /// session outlives its creating client (TS `promoteOwnedWorker`).
    pub(crate) async fn handle_promote_owned_session(
        self: &Arc<Self>,
        command: &DaemonCommand,
        effective_client_id: &str,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let DaemonCommand::PromoteOwnedSession {
            active_session_id, ..
        } = command
        else {
            return Self::owned_failure(command_id, type_name, "invalid command");
        };
        let resident = match self.resolve_retry_target(active_session_id).await {
            Ok(resident) => resident,
            Err(error) => return Self::owned_failure(command_id, type_name, &error),
        };
        let previous_owner = {
            let mut descriptor = resident.descriptor.lock().await;
            match descriptor.owner_client_id.clone() {
                Some(owner) if owner == effective_client_id => {
                    descriptor.owner_client_id = None;
                    // The promotion marker (TS `promotedOwnerClientId`): a
                    // repeat promote by the same client stays a no-op.
                    descriptor
                        .rest
                        .insert("promotedOwnerClientId".to_string(), json!(owner));
                    if let Err(error) = persist_worker(&resident.descriptor_path, &descriptor) {
                        return Self::owned_failure(command_id, type_name, &error.to_string());
                    }
                    // The promotion clear (TS `promoteOwnedWorker`).
                    resident.clear_launch_env();
                    true
                }
                None => {
                    // Already promoted: a repeat by the promoting client is
                    // a no-op, anyone else never owned it.
                    descriptor
                        .rest
                        .get("promotedOwnerClientId")
                        .and_then(Value::as_str)
                        == Some(effective_client_id)
                }
                Some(_) => false,
            }
        };
        if !previous_owner {
            return Self::owned_failure(
                command_id,
                type_name,
                "Session is not owned by this client",
            );
        }
        // The fresh public summary (TS `publicSummary`).
        let summary = self.retry_summary(&resident).await;
        (
            vec![response_line(&response_success(
                Some(command_id),
                type_name,
                summary,
            ))],
            false,
        )
    }

    /// `retry_worker`: the supervisor's manual recovery trigger (TS
    /// supervisor arm - the worker never sees it): clear the stop
    /// markers, reconnect or relaunch the worker, and answer the
    /// session's summary (`data: null` when none can be read).
    pub(crate) async fn handle_retry_worker(
        self: &Arc<Self>,
        command: &DaemonCommand,
        effective_client_id: &str,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let DaemonCommand::RetryWorker {
            active_session_id, ..
        } = command
        else {
            return Self::owned_failure(command_id, type_name, "invalid command");
        };
        let resident = match self.resolve_retry_target(active_session_id).await {
            Ok(resident) => resident,
            Err(error) => return Self::owned_failure(command_id, type_name, &error),
        };
        // The client access gate (TS `assertWorkerAccessibleToClient`): a
        // worker another client owns is invisible through this selector.
        {
            let descriptor = resident.descriptor.lock().await;
            if let Some(owner) = descriptor.owner_client_id.as_deref()
                && owner != effective_client_id
            {
                return Self::owned_failure(
                    command_id,
                    type_name,
                    &format!("Unknown active session: {active_session_id}"),
                );
            }
        }
        if self.is_stopping(&resident) {
            return Self::owned_failure(
                command_id,
                type_name,
                "Session worker is stopping; retry after it finishes",
            );
        }
        // A relaunch already running (the crash watch past its backoff, an update
        // abandon) owns the recovery: a second one would race it on the one worker
        // socket path, and the loser's exits would count as the winner's crashes
        // (`docs/tla-lifecycle.md` F3). The claim is held through this retry's own
        // relaunch below.
        let Some(relaunch_claim) = resident.try_claim_relaunch() else {
            return Self::owned_failure(
                command_id,
                type_name,
                "Session worker is recovering; retry after it finishes",
            );
        };
        // The recovery reset (TS `retryWorkerRecovery`): the persisted stop
        // flags go, the lifecycle reports recovering until the relaunch lands.
        resident
            .consecutive_failures
            .store(0, std::sync::atomic::Ordering::SeqCst);
        let last_error = {
            let mut descriptor = resident.descriptor.lock().await;
            descriptor.stop_requested_at = None;
            descriptor.archive_on_stop = None;
            descriptor.lifecycle = DaemonWorkerLifecycle::Recovering;
            let last_error = descriptor.last_error.clone();
            let _ = persist_worker(&resident.descriptor_path, &descriptor);
            last_error
        };
        let connected = resident.route_state().connected;
        if connected {
            // A live worker's recovery is the marker reset itself: the
            // connection answers the lifecycle (TS `effectiveWorkerState`
            // reports a ready, connected worker as ready).
            let mut descriptor = resident.descriptor.lock().await;
            descriptor.lifecycle = DaemonWorkerLifecycle::Ready;
            let _ = persist_worker(&resident.descriptor_path, &descriptor);
        } else {
            // Retire the crash watch before anything awaits: past its backoff it would
            // relaunch a second worker beside this one.
            resident
                .monitor_epoch
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // The retired watch may not have reached its crash bookkeeping: the dead
            // parent's resident children close before the replacement, as the crash
            // path closes them.
            self.close_children_of_dead_parent(&resident).await;
            if let Err(error) = self
                .relaunch_supervised_claimed(&resident, &relaunch_claim)
                .await
            {
                return Self::owned_failure(
                    command_id,
                    type_name,
                    &last_error.unwrap_or_else(|| error.to_string()),
                );
            }
        }
        drop(relaunch_claim);
        let lifecycle = resident.descriptor.lock().await.lifecycle;
        if lifecycle != DaemonWorkerLifecycle::Ready {
            return Self::owned_failure(
                command_id,
                type_name,
                &last_error.unwrap_or_else(|| "Session worker recovery failed".to_string()),
            );
        }
        let summary = self.retry_summary(&resident).await;
        (
            vec![response_line(&response_success(
                Some(command_id),
                type_name,
                summary,
            ))],
            false,
        )
    }

    /// The worker's current summary via `get_state` (`None` when the
    /// worker cannot answer - the TS arm answers `data: null` then).
    async fn retry_summary(&self, resident: &Arc<ResidentWorker>) -> Option<Value> {
        match self
            .route_command_typed(
                resident,
                "get_state",
                json!({}),
                ROUTE_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await
        {
            Ok(response) if response.success => response.data,
            _ => None,
        }
    }

    fn owned_failure(command_id: &str, type_name: &str, error: &str) -> (Vec<Value>, bool) {
        (
            vec![response_line(&response_failure(
                Some(command_id),
                type_name,
                error,
                None,
            ))],
            false,
        )
    }
}
