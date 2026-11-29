//! Bounded backpressure on the supervisor's request path (the Codex
//! `app-server-transport` mirror): [`WORKER_INFLIGHT_CAPACITY`] bounds one
//! worker's in-flight requests (Codex `CHANNEL_CAPACITY = 128`);
//! [`CLIENT_OUTBOUND_CAPACITY`] bounds a client's outbound queue (the 32K
//! mirror). A saturated worker answers requests with the typed
//! `worker_overloaded` refusal; internal routes wait, never refuse.

use pa_types::daemon::DaemonErrorInfo;

use crate::protocol::{DaemonResponse, response_failure};

/// In-flight requests one worker accepts before its route saturates; also the
/// bound of the supervisor-to-worker command channel (admission precedes
/// enqueue). Codex's `CHANNEL_CAPACITY = 128` for its one-process daemon.
pub(crate) const WORKER_INFLIGHT_CAPACITY: usize = 128;

/// Capacity of the supervisor's shared client event broadcast ring: the
/// per-receiver drop on lag is the defined backpressure for a slow reader.
pub(crate) const EVENT_RING_CAPACITY: usize = 4096;

/// Capacity of one client connection's targeted session-event queue: a slow reader fills
/// it, drops are logged, and the supervisor never blocks on one client.
pub(crate) const TARGETED_EVENT_QUEUE_CAPACITY: usize = 4096;

/// Outbound response bundles one client connection may hold before its senders stall: a
/// wedged client stalls only its own dispatch tasks (Codex `WEBSOCKET_OUTBOUND_CHANNEL_CAPACITY`).
pub(crate) const CLIENT_OUTBOUND_CAPACITY: usize = 32 * 1024;
const _: () = assert!(CLIENT_OUTBOUND_CAPACITY > WORKER_INFLIGHT_CAPACITY);

/// Concurrent dispatch tasks one client connection may run: the loop acquires a permit
/// per inbound command BEFORE spawning its dispatch task, so at this bound it stops
/// reading the socket — transport-level flow control.
pub(crate) const CLIENT_DISPATCH_CONCURRENCY: usize = 64;

/// What a route does when its worker is at the in-flight bound: a request
/// answers the explicit overload error immediately, a notification awaits
/// capacity (Codex's split).
#[derive(Clone, Copy)]
pub(crate) enum RouteAdmission {
    /// A client's request-shaped command: answers the typed `worker_overloaded` refusal
    /// the moment the worker saturates (never queued, so the retry cannot duplicate it).
    ClientRequest,
    /// Supervisor-internal traffic (stop/kill, create replay, cleanup, polls): waits
    /// for a slot inside its own timeout budget — never refused.
    SupervisorInternal,
}

/// The saturated-route refusal a client command answers: typed `worker_overloaded` on
/// the wire, the worker id so a multi-session client knows what to retry.
pub(crate) fn overloaded_response(command_type: &str, worker_id: &str) -> DaemonResponse {
    response_failure(
        None,
        command_type,
        &format!("Session worker {worker_id} is overloaded; retry later"),
        Some(DaemonErrorInfo::WorkerOverloaded),
    )
}
