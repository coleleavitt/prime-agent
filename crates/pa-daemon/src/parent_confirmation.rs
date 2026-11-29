//! Claude Code's `bubble` permission mode across worker processes: a fork
//! child's questions go to its parent session's user (`docs/design-agent-fork.md`
//! section 6). The fork's worker routes its confirmations
//! ([`pa_core::features::route_confirmations`], registered by the engine for a
//! fork) over its supervisor link as an `ask_parent_confirmation` command to
//! the parent; the parent's worker takes it only from one of its own fork
//! children, names that child from its own roster, and puts the question to
//! its user where its own questions go. A parent that cannot be reached (gone,
//! or an older worker) leaves the question to the fork's own surface.

use std::sync::Arc;
use std::time::Duration;

use pa_core::features::{ConfirmationAnswer, ConfirmationRequest, ConfirmationRouteFn};
use pa_types::daemon::DaemonCommand;
use serde_json::{Map, Value, json};

use crate::protocol::{DaemonResponse, response_failure, response_success};
use crate::supervisor_link::SupervisorLink;

/// The command's type.
pub(crate) const COMMAND: &str = "ask_parent_confirmation";

/// How much longer the fork's link waits than the question's own timeout,
/// so the parent's timeout (an answer) ends the question first.
const LINK_GRACE: Duration = Duration::from_secs(10);

/// The longest a parent holds a bubbled question, whatever the fork asked.
const MAX_TIMEOUT: Duration = Duration::from_hours(1);

/// The parent's live session id, read when a question is asked (the worker's
/// `parentActiveSessionId`); `None` for a session with no parent.
pub(crate) type ParentSessionLookup = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// One answer on the wire.
fn answer_name(answer: &ConfirmationAnswer) -> &'static str {
    match answer {
        ConfirmationAnswer::Allowed => "allowed",
        ConfirmationAnswer::AllowedAlways => "allowedAlways",
        ConfirmationAnswer::Denied => "denied",
        // The parent puts the question without a reviewer, so a refusal made
        // for the user does not arise; it reads as no answer.
        ConfirmationAnswer::Unavailable | ConfirmationAnswer::Refused(_) => "unavailable",
        ConfirmationAnswer::TimedOut(_) => "timedOut",
    }
}

/// One wire answer back as the fork's [`ConfirmationAnswer`].
fn answer_of(name: &str, timeout: Duration) -> Option<ConfirmationAnswer> {
    match name {
        "allowed" => Some(ConfirmationAnswer::Allowed),
        "allowedAlways" => Some(ConfirmationAnswer::AllowedAlways),
        "denied" => Some(ConfirmationAnswer::Denied),
        "unavailable" => Some(ConfirmationAnswer::Unavailable),
        "timedOut" => Some(ConfirmationAnswer::TimedOut(timeout)),
        _ => None,
    }
}

/// The fork's route: each question goes to the parent session over `link`
/// as `child_active_session_id`'s. `None` (ask on the fork's own surface)
/// when the fork has no parent, the parent cannot be reached, or it refused
/// the question.
pub(crate) fn route(
    link: Arc<SupervisorLink>,
    child_active_session_id: String,
    parent: ParentSessionLookup,
) -> ConfirmationRouteFn {
    Arc::new(move |request: ConfirmationRequest, timeout: Duration| {
        let link = Arc::clone(&link);
        let parent = parent();
        let child_active_session_id = child_active_session_id.clone();
        Box::pin(async move {
            let parent = parent?;
            let command = DaemonCommand::AskParentConfirmation {
                id: None,
                active_session_id: parent.clone(),
                child_active_session_id,
                action: request.action,
                reason: request.reason,
                remember: request.remember,
                timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                rest: Map::default(),
            };
            let wire = serde_json::to_value(&command).ok()?;
            match link.request_success(wire, timeout + LINK_GRACE).await {
                Ok(data) => {
                    let answer = data
                        .get("answer")
                        .and_then(Value::as_str)
                        .and_then(|name| answer_of(name, timeout));
                    if answer.is_none() {
                        tracing::warn!(
                            target: "pa_daemon::parent_confirmation",
                            parent,
                            ?data,
                            "the parent answered a bubbled question with no known answer"
                        );
                    }
                    answer
                }
                Err(error) => {
                    tracing::warn!(
                        target: "pa_daemon::parent_confirmation",
                        parent,
                        %error,
                        "the parent session did not take the fork's question"
                    );
                    None
                }
            }
        })
    })
}

/// The parent's side of `ask_parent_confirmation`: put the question to
/// `session_id`'s user (its durable id, the key its surface is registered
/// under), named after `fork_child`, the asking fork as this session's
/// own roster names it (`None`: not a fork child of this session, refused).
pub(crate) async fn ask_for_child(
    payload: &Value,
    session_id: &str,
    fork_child: Option<String>,
) -> DaemonResponse {
    let text = |key: &str| payload.get(key).and_then(Value::as_str);
    let (Some(child), Some(action), Some(reason), Some(timeout_ms)) = (
        text("childActiveSessionId"),
        text("action"),
        text("reason"),
        payload.get("timeoutMs").and_then(Value::as_u64),
    ) else {
        return response_failure(
            None,
            COMMAND,
            "childActiveSessionId, action, reason and timeoutMs are required",
            None,
        );
    };
    let Some(name) = fork_child else {
        return response_failure(
            None,
            COMMAND,
            &format!("{child} is not a fork child of this session"),
            None,
        );
    };
    let request = ConfirmationRequest {
        // `ask_confirmation` gives it this process's id.
        id: String::new(),
        action: action.to_string(),
        reason: reason.to_string(),
        remember: text("remember").map(str::to_string),
        agent: Some(name),
    };
    let timeout = Duration::from_millis(timeout_ms).min(MAX_TIMEOUT);
    let answer = pa_core::features::ask_confirmation(session_id, request, timeout).await;
    response_success(
        None,
        COMMAND,
        Some(json!({ "answer": answer_name(&answer) })),
    )
}

impl crate::worker::Worker {
    /// `ask_parent_confirmation`: a fork child's question, put to this
    /// session's user ([`ask_for_child`]). It waits for the answer, so the
    /// fork's link holds the request open meanwhile.
    pub(crate) async fn handle_ask_parent_confirmation(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created(COMMAND) {
            return response;
        }
        let child = payload
            .get("childActiveSessionId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let fork_child = self.engine.fork_child_name(child).await;
        // The question is keyed under the durable id, as the session's own
        // are (`answer_feature_confirmation` resolves answers the same way).
        let session_id = {
            use pa_types::sync::MutexExt;
            let core = self.core.lock_or_recover();
            core.store
                .as_ref()
                .map(|store| store.header.id.clone())
                .unwrap_or_else(|| core.active_session_id.clone())
        };
        ask_for_child(payload, &session_id, fork_child).await
    }
}
