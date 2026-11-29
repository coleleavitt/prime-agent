//! The agent-message ingestion surface: the worker arms for
//! `agent_messages_status`/`_pause`/`_resume`/`_clear`, plus the paused
//! delivery gate. Deliberate deviation from TS: no per-sender rate bucket
//! (the daemon's queue capacity bound is the enforced limit).

use std::sync::atomic::{AtomicBool, Ordering};

use pa_core::session_engine::agent_messaging::{
    DEFAULT_AGENT_MESSAGE_MAX_CHARS,
    DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION,
    DEFAULT_AGENT_MESSAGE_RATE_LIMIT_CAPACITY,
    DEFAULT_AGENT_MESSAGE_RATE_LIMIT_REFILL_MS,
};
use pa_types::sync::MutexExt;
use serde_json::{Value, json};

use crate::protocol::{DaemonResponse, response_failure, response_success};
use crate::worker::{QueuedItem, Worker};

/// The body prefix of a drop notice (upstream #2329): a dropped notice is
/// never itself reported, so two sessions can never trade notices.
const DROP_NOTICE_PREFIX: &str = "[agent-message-failed]";

/// The supervisor round-trip budget of one drop notice (a closing
/// session awaits its notices, so the bound keeps the close prompt).
const DROP_NOTICE_TIMEOUT_MS: u64 = 2_000;

/// Why queued agent messages were dropped before delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentMessageDropReason {
    Cleared,
    Paused,
    Closed,
}

impl AgentMessageDropReason {
    fn describe(self) -> &'static str {
        match self {
            AgentMessageDropReason::Cleared => "the target cleared its queued agent messages",
            AgentMessageDropReason::Paused => "the target paused agent messaging",
            AgentMessageDropReason::Closed => "the target session closed",
        }
    }
}

/// One dropped agent message an agent sender can be told about: the
/// sender's live session and the message id its receipt carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DroppedAgentMessage {
    sender_active_session_id: String,
    message_id: String,
}

impl DroppedAgentMessage {
    /// The sender route of a queued agent-message item; `None` for client
    /// prompts, CLI senders (no live session to notify), and drop notices.
    pub(crate) fn of(item: &QueuedItem) -> Option<Self> {
        if item
            .agent_message
            .as_deref()?
            .starts_with(DROP_NOTICE_PREFIX)
        {
            return None;
        }
        let details = item.custom_message.as_ref()?.get("details")?;
        let sender = details
            .get("from")?
            .get("activeSessionId")?
            .as_str()
            .filter(|id| !id.is_empty())?;
        let message_id = details.get("id")?.as_str()?;
        Some(DroppedAgentMessage {
            sender_active_session_id: sender.to_string(),
            message_id: message_id.to_string(),
        })
    }
}

/// Where a worker's drop notices go: the supervisor routes each one to
/// its sender as an agent message from this session.
pub(crate) struct DropNoticeRoute {
    socket: std::path::PathBuf,
    from_active_session_id: String,
}

impl DropNoticeRoute {
    /// Tell each agent sender whose queued messages were dropped (upstream
    /// #2329): one notice per sender, so a busy sender sees it at its next
    /// boundary and an idle one wakes. Returns once every notice was handed
    /// to the supervisor (or failed); a failure is logged, never retried.
    pub(crate) async fn notify(
        self,
        dropped: Vec<DroppedAgentMessage>,
        reason: AgentMessageDropReason,
    ) {
        let mut by_sender: Vec<(String, Vec<String>)> = Vec::new();
        for message in dropped {
            if message.sender_active_session_id == self.from_active_session_id {
                continue;
            }
            match by_sender
                .iter_mut()
                .find(|(sender, _)| *sender == message.sender_active_session_id)
            {
                Some((_, ids)) => ids.push(message.message_id),
                None => {
                    by_sender.push((message.sender_active_session_id, vec![message.message_id]));
                }
            }
        }
        let link = crate::supervisor_link::SupervisorLink::new(self.socket);
        for (sender, ids) in by_sender {
            let sent = link
                .request_success(
                    json!({
                        "type": "send_message",
                        "targetActiveSessionId": sender,
                        "message": drop_notice_text(&ids, reason),
                        "fromActiveSessionId": self.from_active_session_id,
                        "agentOrigin": true,
                    }),
                    std::time::Duration::from_millis(DROP_NOTICE_TIMEOUT_MS),
                )
                .await;
            if let Err(error) = sent {
                eprintln!("pa-daemon: agent-message drop notice to {sender} failed: {error:#}");
            }
        }
    }
}

/// The notice body one sender receives for its dropped messages.
fn drop_notice_text(message_ids: &[String], reason: AgentMessageDropReason) -> String {
    let count = message_ids.len();
    let plural = if count == 1 { "" } else { "s" };
    format!(
        "{DROP_NOTICE_PREFIX} {count} agent message{plural} you sent here {verb} dropped before delivery: {}. Dropped: {}. {it} never reached this session's context; resend if still needed.",
        reason.describe(),
        message_ids.join(", "),
        verb = if count == 1 { "was" } else { "were" },
        it = if count == 1 { "It" } else { "They" },
    )
}

/// The worker's agent-message ingestion state: the pause flag.
pub(crate) struct AgentMessageIngest {
    paused: AtomicBool,
}

impl AgentMessageIngest {
    pub(crate) fn new() -> Self {
        AgentMessageIngest {
            paused: AtomicBool::new(false),
        }
    }

    pub(crate) fn paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }
}

impl Default for AgentMessageIngest {
    fn default() -> Self {
        Self::new()
    }
}

impl Worker {
    /// The safety-status wire object (see the module note for the rate-limiter
    /// deviation).
    fn agent_message_safety_status(&self) -> Value {
        json!({
            "paused": self.agent_messages.paused(),
            "maxMessageChars": DEFAULT_AGENT_MESSAGE_MAX_CHARS,
            "maxPendingPerSession": DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION,
            "rateLimitCapacity": DEFAULT_AGENT_MESSAGE_RATE_LIMIT_CAPACITY,
            "rateLimitRefillMs": DEFAULT_AGENT_MESSAGE_RATE_LIMIT_REFILL_MS,
        })
    }

    /// `agent_messages_status`: the safety status, no side effects.
    pub(crate) fn handle_agent_messages_status(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("agent_messages_status") {
            return response;
        }
        response_success(
            None,
            "agent_messages_status",
            Some(self.agent_message_safety_status()),
        )
    }

    /// `agent_messages_pause`: set the flag, drop every queued agent-message item, answer the
    /// safety status.
    pub(crate) fn handle_agent_messages_pause(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("agent_messages_pause") {
            return response;
        }
        self.agent_messages.set_paused(true);
        let (_, dropped) = self.clear_queued_agent_messages();
        self.spawn_drop_notices(dropped, AgentMessageDropReason::Paused);
        response_success(
            None,
            "agent_messages_pause",
            Some(self.agent_message_safety_status()),
        )
    }

    /// `agent_messages_resume`: clear the flag, answer the safety status.
    pub(crate) fn handle_agent_messages_resume(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("agent_messages_resume") {
            return response;
        }
        self.agent_messages.set_paused(false);
        response_success(
            None,
            "agent_messages_resume",
            Some(self.agent_message_safety_status()),
        )
    }

    /// `agent_messages_clear`: drop queued agent-message items, answer the TS shape (removed
    /// prompts per lane).
    pub(crate) fn handle_agent_messages_clear(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("agent_messages_clear") {
            return response;
        }
        let (cleared, dropped) = self.clear_queued_agent_messages();
        self.spawn_drop_notices(dropped, AgentMessageDropReason::Cleared);
        response_success(None, "agent_messages_clear", Some(cleared))
    }

    /// The delivery gate's paused check: the exact TS error string, surfaced
    /// through `worker_deliver_message`.
    #[expect(
        clippy::result_large_err,
        reason = "the refusal is the wire `DaemonResponse` the caller sends back unchanged; boxing it only to move it is churn"
    )]
    pub(crate) fn refuse_delivery_if_paused(&self) -> Result<(), DaemonResponse> {
        if self.agent_messages.paused() {
            return Err(response_failure(
                None,
                "worker_deliver_message",
                "Agent messaging is paused",
                None,
            ));
        }
        Ok(())
    }

    /// The drop-notice route for this worker: the supervisor socket and
    /// this session's live id (`None` without a supervisor link).
    pub(crate) fn drop_notice_route(&self) -> Option<DropNoticeRoute> {
        let socket = self.config.supervisor_socket_path.clone();
        (!socket.as_os_str().is_empty()).then(|| DropNoticeRoute {
            socket,
            from_active_session_id: self.config.active_session_id.clone(),
        })
    }

    /// The fire-and-forget form for command arms: the reply never waits on
    /// the notices.
    fn spawn_drop_notices(
        &self,
        dropped: Vec<DroppedAgentMessage>,
        reason: AgentMessageDropReason,
    ) {
        if dropped.is_empty() {
            return;
        }
        if let Some(route) = self.drop_notice_route() {
            tokio::spawn(route.notify(dropped, reason));
        }
    }

    /// Remove the queued agent-message items from both lanes (never
    /// client-queued prompts), in the `{ steering, followUp }` shape, plus
    /// the dropped messages' sender routes.
    fn clear_queued_agent_messages(&self) -> (Value, Vec<DroppedAgentMessage>) {
        let mut core = self.core.lock_or_recover();
        let mut steering = Vec::new();
        let mut follow_up = Vec::new();
        let mut dropped = Vec::new();
        let mut retained_steering = std::collections::VecDeque::new();
        while let Some(item) = core.steering.pop_front() {
            match item.agent_message {
                Some(_) => {
                    dropped.extend(DroppedAgentMessage::of(&item));
                    steering.push(item.message);
                }
                None => retained_steering.push_back(item),
            }
        }
        core.steering = retained_steering;
        let mut retained_follow_up = std::collections::VecDeque::new();
        while let Some(item) = core.follow_up.pop_front() {
            match item.agent_message {
                Some(_) => {
                    dropped.extend(DroppedAgentMessage::of(&item));
                    follow_up.push(item.message);
                }
                None => retained_follow_up.push_back(item),
            }
        }
        core.follow_up = retained_follow_up;
        crate::worker::clear_withdrawn_progress_note(&core, self.engine.as_ref());
        let snapshot = Self::snapshot_locked(&core);
        drop(core);
        // The sweep may have settled the session: the verdict follows the remaining lanes.
        self.checkpoint_queue(crate::worker::QueueCheckpoint::Settle {
            operation: "queue_mutated",
        });
        let _ = self.emit_action_update(&snapshot);
        (
            json!({ "steering": steering, "followUp": follow_up }),
            dropped,
        )
    }
}
