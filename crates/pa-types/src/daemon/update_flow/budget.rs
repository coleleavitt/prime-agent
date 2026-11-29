//! The update flow's timeout budget (spec §9): the watchdog table and its defaults.

/// Every watchdog budget of the update flow (spec §9). Each field names the state it guards; on
/// expiry the coordinator/supervisor takes the transition listed there (`Aborted`, `Rollback`, or
/// `Failed` - never a SIGKILL mid-run: invariant I3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateTimeoutBudget {
    /// `Downloading`: network + checksum budget.
    pub download_ms: u64,
    /// Download attempts before `Aborted`.
    pub download_attempts: u32,
    /// `Staged -> Preparing`: prepare RPC timeout (retried once).
    pub prepare_rpc_ms: u64,
    /// `Preparing`: the old supervisor's hard prepare deadline (TS
    /// `UPDATE_RESTART_PREPARE_TIMEOUT_MS` parity).
    pub prepare_ms: u64,
    /// `Prepared`: durable self-expiry window recorded in `marker.json`.
    pub prepared_expiry_ms: u64,
    /// `Stopping`: graceful stop budget per worker.
    pub worker_stop_ms: u64,
    /// Extension granted while a worker has an acked flush in progress.
    pub worker_stop_extension_ms: u64,
    /// `Stopped`: fence-free liveness wait for the predecessor to exit (pid + start-id poll).
    pub predecessor_exit_ms: u64,
    /// `Activating`: symlink swap + validation probes.
    pub activate_ms: u64,
    /// `Booting`: supervisor hello (bind + `daemon_hello`).
    pub boot_ms: u64,
    /// `Restoring`: restore RPC per session.
    pub restore_per_session_ms: u64,
    /// `Restoring`: overall restore budget.
    pub restore_overall_ms: u64,
}

impl Default for UpdateTimeoutBudget {
    fn default() -> Self {
        UpdateTimeoutBudget {
            download_ms: 300_000,
            download_attempts: 3,
            prepare_rpc_ms: 10_000,
            prepare_ms: 90_000,
            prepared_expiry_ms: 45_000,
            worker_stop_ms: 30_000,
            worker_stop_extension_ms: 30_000,
            predecessor_exit_ms: 30_000,
            activate_ms: 20_000,
            boot_ms: 45_000,
            restore_per_session_ms: 60_000,
            restore_overall_ms: 300_000,
        }
    }
}
