//! Worker-side roster activity feed: keeps the supervisor's roster fresh
//! mid-turn. The port watches the worker's event pump and feeds a
//! coalescing push queue whose single consumer composes the summary
//! fresh at flush time and ships one `worker_roster_delta` per burst.

use std::sync::Arc;

use crate::worker::{EventPump, OutboundFrame};

/// Disables the worker's roster pushes (workers run
/// without a supervisor).
pub(crate) const ROSTER_PUSH_DISABLE_ENV: &str = "PA_WORKER_DISABLE_ROSTER_PUSH";

/// The session event types that trigger a roster flush: each edge moves
/// a summary field the roster consumers render (`thinking_level_changed`
/// has no Rust frame yet; it stays listed for when it does).
pub(crate) const ROSTER_SESSION_EVENT_TRIGGERS: &[&str] = &[
    "turn_start",
    "turn_end",
    // The run's end and the accepted note itself change summary fields.
    "agent_end",
    "rlm_progress_note",
    "bash_start",
    "bash_end",
    "compaction_start",
    "compaction_end",
    "auto_retry_start",
    "auto_retry_end",
    "tool_execution_start",
    "tool_execution_end",
    "message_end",
    "session_action_update",
    "session_info_changed",
    // `/cwd` (upstream #2528): the roster row's cwd moves.
    "cwd_changed",
    "thinking_level_changed",
    "feature_status",
];

/// Whether one broadcast frame triggers a roster flush: session events by event type, plus the
/// `session_closed`/`session_replaced` payload tags, which the worker frames as session events.
pub(crate) fn frame_triggers_roster_flush(frame: &OutboundFrame) -> bool {
    #[derive(serde::Deserialize)]
    struct Envelope<'a> {
        #[serde(rename = "type", borrow)]
        kind: &'a str,
        #[serde(borrow, default)]
        event: Option<EventType<'a>>,
    }
    #[derive(serde::Deserialize)]
    struct EventType<'a> {
        #[serde(rename = "type", borrow)]
        kind: &'a str,
    }
    if frame.outbound_type != "session_event" {
        return false;
    }
    // The payload is parsed only for session-event frames, so a
    // non-trigger frame costs one discriminant check.
    match serde_json::from_slice::<Envelope>(&frame.payload) {
        Ok(envelope) => match envelope.kind {
            "session_closed" | "session_replaced" => true,
            _ => envelope
                .event
                .is_some_and(|event| ROSTER_SESSION_EVENT_TRIGGERS.contains(&event.kind)),
        },
        Err(_) => false,
    }
}

/// The coalescing roster push queue: producers set one pending flag; the
/// single consumer composes the summary fresh at flush time — one
/// `worker_roster_delta` per burst, the backlog bounded at one request.
pub(crate) struct RosterPushQueue {
    inner: Option<Arc<PushState>>,
}

/// The shared hand-off: one pending flag (the whole backlog) and the
/// notify that wakes the consumer when the flag turns true.
struct PushState {
    notify: tokio::sync::Notify,
    pending: std::sync::atomic::AtomicBool,
}

impl Clone for RosterPushQueue {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl RosterPushQueue {
    /// The queue with no consumer: pushes are no-ops (no supervisor
    /// endpoint, or [`ROSTER_PUSH_DISABLE_ENV`]).
    pub(crate) fn disabled() -> Self {
        Self { inner: None }
    }

    /// Enqueue one flush request: the first request of a burst wakes
    /// the consumer, every later one only keeps the flag set.
    pub(crate) fn push(&self) {
        let Some(state) = &self.inner else {
            return;
        };
        if !state
            .pending
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            state.notify.notify_one();
        }
    }

    /// Spawn the flush consumer: flushes serialize here, so a wedged
    /// supervisor delays pushes but never reorders them.
    pub(crate) fn spawn(context: crate::worker::RosterPushContext) -> Self {
        if std::env::var_os(ROSTER_PUSH_DISABLE_ENV).is_some()
            || context.worker_token.is_empty()
            || context.roster_link.socket_path().as_os_str().is_empty()
        {
            return Self::disabled();
        }
        let state = Arc::new(PushState {
            notify: tokio::sync::Notify::new(),
            pending: std::sync::atomic::AtomicBool::new(false),
        });
        let consumer = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                consumer.notify.notified().await;
                // One flush per burst: a request that lands mid-flush
                // re-arms the flag and stores a notify permit.
                consumer
                    .pending
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                crate::worker::push_roster_delta(&context).await;
            }
        });
        Self { inner: Some(state) }
    }
}

/// The children watcher: a session whose RLM children start or finish
/// changes its own summary (it stays working while any child runs), so
/// every flip of the registry's running verdict enqueues a flush request.
/// The watcher ends when the children registry goes away.
pub(crate) fn spawn_running_children_watch(
    children: &crate::rlm_children::SupervisorChildSessions,
    queue: RosterPushQueue,
) {
    if queue.inner.is_none() {
        return;
    }
    let mut running = children.subscribe_running();
    tokio::spawn(async move {
        while running.changed().await.is_ok() {
            queue.push();
        }
    });
}

/// The pump watcher (TS `observeRosterEvent`): every trigger frame that
/// flows through the worker's event pump enqueues a flush request. The
/// watcher owns a receiver on the pump's broadcast, so it ends with the
/// worker's process (a worker serves one session for its lifetime).
pub(crate) fn spawn_roster_activity_watch(events: &Arc<EventPump>, queue: RosterPushQueue) {
    if queue.inner.is_none() {
        return;
    }
    let mut frames = events.subscribe();
    tokio::spawn(async move {
        loop {
            // `Lagged` only means frames were skipped under a burst: one
            // catch-up flush request keeps the feed converging; only a
            // closed pump ends the watcher.
            match frames.recv().await {
                Ok(frame) => {
                    if frame_triggers_roster_flush(&frame) {
                        queue.push();
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => queue.push(),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}
