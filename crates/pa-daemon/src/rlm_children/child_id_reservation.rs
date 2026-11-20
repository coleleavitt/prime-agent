//! Caller-picked child-id reservations for `rlm.spawn` (`docs/tla-lifecycle.md` F4).
//!
//! A spawn that names its `child_id` checks the registry and the child dir, awaits its
//! admission, and registers last. Two in-flight spawns with one id (a resumed workflow
//! re-driving an id its original is still spawning, a retried host request) would both
//! pass the checks: the second then answered "admission unknown" (the first's dir
//! exists) or "Agent name ... is unavailable" (the supervisor's name reservation)
//! instead of the first's handle. The id is reserved synchronously before the checks
//! and held until the admission settles; a concurrent spawn of the id waits for that
//! settle and checks again, so it adopts the registered child or, when the first
//! failed, admits it itself.

use std::sync::Arc;

use pa_types::sync::MutexExt;

use super::SupervisorChildSessionsInner;

/// The pending reservations: child id -> the settle signal (its sender closes when
/// the reservation drops).
pub(super) type PendingChildIds =
    std::sync::Mutex<std::collections::HashMap<String, tokio::sync::watch::Receiver<()>>>;

/// RAII release of a child-id reservation: on settle, failure and cancellation of the
/// admission future alike. The entry leaves the map before the sender closes, so a
/// woken waiter never finds the settled reservation still in place.
pub(super) struct ChildIdReservation {
    inner: Arc<SupervisorChildSessionsInner>,
    child_id: String,
    _settled: tokio::sync::watch::Sender<()>,
}

impl Drop for ChildIdReservation {
    fn drop(&mut self) {
        self.inner
            .pending_child_ids
            .lock_or_recover()
            .remove(&self.child_id);
    }
}

impl SupervisorChildSessionsInner {
    /// Reserve `child_id` for one admission, or hand back the running admission's
    /// settle signal (`changed()` resolves once that reservation drops).
    pub(super) fn reserve_child_id(
        self: &Arc<Self>,
        child_id: &str,
    ) -> Result<ChildIdReservation, tokio::sync::watch::Receiver<()>> {
        let mut pending = self.pending_child_ids.lock_or_recover();
        if let Some(settled) = pending.get(child_id) {
            return Err(settled.clone());
        }
        let (settled_tx, settled_rx) = tokio::sync::watch::channel(());
        pending.insert(child_id.to_string(), settled_rx);
        Ok(ChildIdReservation {
            inner: Arc::clone(self),
            child_id: child_id.to_string(),
            _settled: settled_tx,
        })
    }
}
