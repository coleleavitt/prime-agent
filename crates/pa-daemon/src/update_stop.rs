//! The update flow's graceful-stop driver (spec §5 `Stopping`, §9 budgets,
//! invariant I3): workers stop by an acked request and then exiting,
//! each within its budget; a miss ABANDONS the update — the supervisor
//! returns to `Serving` — and no session is ever killed mid-run.

use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use pa_types::daemon::UpdateTimeoutBudget;

use crate::registry::ResidentWorker;
use crate::supervisor::Supervisor;

/// TS `UPDATE_RESTART_WORKER_REQUEST_TIMEOUT_MS` parity: the per-worker cap
/// for update RPCs, always bounded by the remaining prepare deadline at the call site.
pub(crate) const WORKER_REQUEST_TIMEOUT_MS: u64 = 90_000;

/// One worker's stop verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerStopVerdict {
    /// The worker acked the graceful stop and exited in budget.
    Stopped,
    /// The worker never acked (or never exited) in budget: the update is
    /// abandoned, the session keeps running untouched.
    Refused,
}

/// Stop every resident worker gracefully, concurrently, each within its own budget (spec §9: 30 s
/// request budget, +30 s exit window); a miss abandons the update for that verdict (never a kill).
pub(crate) async fn stop_workers_gracefully(
    transport: &Supervisor,
    residents: &[Arc<ResidentWorker>],
    budget: &UpdateTimeoutBudget,
) -> Vec<(String, WorkerStopVerdict)> {
    join_all(residents.iter().map(|resident| {
        let resident = Arc::clone(resident);
        async move {
            let verdict = stop_one(transport, &resident, budget).await;
            (resident.worker_id.clone(), verdict)
        }
    }))
    .await
}

async fn stop_one(
    transport: &Supervisor,
    resident: &Arc<ResidentWorker>,
    budget: &UpdateTimeoutBudget,
) -> WorkerStopVerdict {
    let request_budget = Duration::from_millis(budget.worker_stop_ms);
    if transport
        .request_shutdown(resident, request_budget)
        .await
        .is_err()
    {
        return WorkerStopVerdict::Refused;
    }
    // The ack means the flush already happened; the exit window is the
    // spec's extension budget.
    let exit_budget = Duration::from_millis(budget.worker_stop_extension_ms);
    if transport.wait_exit(resident, exit_budget).await {
        WorkerStopVerdict::Stopped
    } else {
        WorkerStopVerdict::Refused
    }
}
