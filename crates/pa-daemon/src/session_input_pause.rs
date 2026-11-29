//! The session input-pause surface: the worker arms plus the input-admission
//! gate the turn runner consults before it admits queued work. While any pause
//! is held, queued input stays queued; a pause is leased to one owner identity:
//! reacquiring with the same lease key answers the existing id, and a foreign
//! release answers the TS ownership error.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::protocol::{DaemonResponse, response_failure, response_success};
use crate::worker::Worker;

/// One held pause: a client-owned lease dedupes by session/owner/key;
/// `None` is an internal lease that wire release and detach cannot clear.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputPauseEntry {
    active_session_id: String,
    owner_client_id: Option<String>,
    lease_key: String,
}

/// The worker's pause table: pause id -> entry. Cheap to clone: the
/// table is one allocation shared by the worker and its turn runner.
#[derive(Default, Clone)]
pub(crate) struct InputPauseTable {
    pauses: std::sync::Arc<Mutex<HashMap<String, InputPauseEntry>>>,
}

/// The release outcome (TS error strings surface through the arm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseOutcome {
    Released,
    Unknown,
    /// A foreign owner or session (the TS arm answers the same ownership
    /// error for both).
    OwnedByAnotherClient,
}

impl InputPauseTable {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Whether any pause is held (the runner's admission gate).
    pub(crate) fn paused(&self) -> bool {
        !self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// `acquire_session_input_pause`: dedupe on (owner, session, lease
    /// key) - an identical lease answers its existing pause id (TS
    /// `existing[0]`), otherwise a fresh id is minted and the admission
    /// gate engages. Cloud-keyed delivery instead holds an internal lease
    /// so client detach cannot release its transaction gate.
    pub(crate) fn acquire(
        &self,
        active_session_id: &str,
        owner_client_id: &str,
        lease_key: &str,
    ) -> String {
        let mut pauses = self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (pause_id, entry) in pauses.iter() {
            if entry.active_session_id == active_session_id
                && entry.owner_client_id.as_deref() == Some(owner_client_id)
                && entry.lease_key == lease_key
            {
                return pause_id.clone();
            }
        }
        let pause_id = uuid::Uuid::new_v4().to_string();
        pauses.insert(
            pause_id.clone(),
            InputPauseEntry {
                active_session_id: active_session_id.to_string(),
                owner_client_id: Some(owner_client_id.to_string()),
                lease_key: lease_key.to_string(),
            },
        );
        pause_id
    }

    /// A worker-only lease. Client detach/release cannot remove this gate,
    /// even if the client chooses the same string as an internal label.
    pub(crate) fn acquire_internal(&self, active_session_id: &str, request_id: &str) -> String {
        let pause_id = uuid::Uuid::new_v4().to_string();
        self.pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                pause_id.clone(),
                InputPauseEntry {
                    active_session_id: active_session_id.to_string(),
                    owner_client_id: None,
                    lease_key: request_id.to_string(),
                },
            );
        pause_id
    }

    pub(crate) fn release_internal(
        &self,
        pause_id: &str,
        active_session_id: &str,
        request_id: &str,
    ) {
        let mut pauses = self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pauses.get(pause_id).is_some_and(|entry| {
            entry.owner_client_id.is_none()
                && entry.active_session_id == active_session_id
                && entry.lease_key == request_id
        }) {
            pauses.remove(pause_id);
        }
    }

    /// `release_session_input_pause`: `Unknown` answers the plain TS success
    /// (idempotent), a foreign owner the TS ownership error, `Released` lifts the gate.
    pub(crate) fn release(
        &self,
        pause_id: &str,
        owner_client_id: &str,
        active_session_id: &str,
    ) -> ReleaseOutcome {
        let mut pauses = self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = pauses.get(pause_id) else {
            return ReleaseOutcome::Unknown;
        };
        if entry.owner_client_id.as_deref() != Some(owner_client_id)
            || entry.active_session_id != active_session_id
        {
            return ReleaseOutcome::OwnedByAnotherClient;
        }
        pauses.remove(pause_id);
        ReleaseOutcome::Released
    }

    /// `detach` (and worker shutdown) drops every pause this owner holds
    /// (TS `detach` releases the client's pauses before detaching).
    fn release_all_for_owner(&self, owner_client_id: &str) -> bool {
        let mut pauses = self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = pauses.len();
        pauses.retain(|_, entry| entry.owner_client_id.as_deref() != Some(owner_client_id));
        before != pauses.len()
    }
}

/// The owner identity of a daemon-internal queued-work pause.
const INTERNAL_PAUSE_OWNER: &str = "worker-internal";

/// A held queued-work pause for one daemon-internal flow (TS
/// `_navigateTree`'s `acquireQueuedWorkPause`): the runner parks queued input
/// until the guard drops, which releases through the wire handler's lift.
pub(crate) struct QueuedWorkPause<'a> {
    worker: &'a Worker,
    pause_id: String,
}

impl Worker {
    /// Hold the queued-work pause for one daemon-internal flow. The lease
    /// key carries a fresh uuid so concurrent flows hold distinct pauses.
    pub(crate) fn hold_queued_work_pause(&self, purpose: &str) -> QueuedWorkPause<'_> {
        let lease_key = format!("internal-{purpose}-{}", uuid::Uuid::new_v4());
        let pause_id = self.input_pauses.acquire(
            &self.config.active_session_id,
            INTERNAL_PAUSE_OWNER,
            &lease_key,
        );
        // The runner re-evaluates its admission gate and parks.
        self.idle_notify.notify_waiters();
        QueuedWorkPause {
            worker: self,
            pause_id,
        }
    }

    /// One release lift shared by the wire handler and the internal guard:
    /// every `Released` outcome wakes the runner and re-evaluates the owed
    /// goal continuation.
    fn release_session_pause(
        &self,
        pause_id: &str,
        owner_client_id: &str,
        active_session_id: &str,
    ) -> ReleaseOutcome {
        match self
            .input_pauses
            .release(pause_id, owner_client_id, active_session_id)
        {
            ReleaseOutcome::Released => {
                self.work_notify.notify_one();
                self.engine.retry_owed_goal_continuation();
                ReleaseOutcome::Released
            }
            other => other,
        }
    }

    /// `acquire_session_input_pause`: the pause id wire object `{ pauseId
    /// }`, with the dedupe on the identical lease.
    pub(crate) fn handle_acquire_session_input_pause(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("acquire_session_input_pause") {
            return response;
        }
        let active_session_id = payload
            .get("activeSessionId")
            .and_then(Value::as_str)
            .unwrap_or(&self.config.active_session_id)
            .to_string();
        let Some(lease_key) = payload.get("leaseKey").and_then(Value::as_str) else {
            return response_failure(
                None,
                "acquire_session_input_pause",
                "acquire_session_input_pause requires a leaseKey",
                None,
            );
        };
        let owner_client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let pause_id = self
            .input_pauses
            .acquire(&active_session_id, &owner_client_id, lease_key);
        self.idle_notify.notify_waiters();
        response_success(
            None,
            "acquire_session_input_pause",
            Some(json!({ "pauseId": pause_id })),
        )
    }

    /// `release_session_input_pause`: the TS outcome ladder — an unknown id
    /// answers the plain success, a foreign owner the ownership error.
    pub(crate) fn handle_release_session_input_pause(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("release_session_input_pause") {
            return response;
        }
        let pause_id = payload
            .get("pauseId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let active_session_id = payload
            .get("activeSessionId")
            .and_then(Value::as_str)
            .unwrap_or(&self.config.active_session_id)
            .to_string();
        let owner_client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match self.release_session_pause(pause_id, &owner_client_id, &active_session_id) {
            ReleaseOutcome::Released | ReleaseOutcome::Unknown => {
                response_success(None, "release_session_input_pause", None)
            }
            ReleaseOutcome::OwnedByAnotherClient => response_failure(
                None,
                "release_session_input_pause",
                &format!("Session input pause is owned by another client: {pause_id}"),
                None,
            ),
        }
    }

    /// `detach` (TS worker arm): every pause this client holds on the
    /// detaching session goes with the detach.
    pub(crate) fn release_input_pauses_for_detach(&self, owner_client_id: &str) {
        if self.input_pauses.release_all_for_owner(owner_client_id) {
            self.work_notify.notify_one();
        }
    }
}

impl Drop for QueuedWorkPause<'_> {
    fn drop(&mut self) {
        let _ = self.worker.release_session_pause(
            &self.pause_id,
            INTERNAL_PAUSE_OWNER,
            &self.worker.config.active_session_id,
        );
    }
}
