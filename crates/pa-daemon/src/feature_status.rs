//! Installed features' live session status (the `pa_core::features`
//! status seam): each publication replaces the feature's entry in the
//! session's roster summary (`featureStatus.<feature> = {line, status}`,
//! dropped on passivation) and goes to attached clients as a
//! `{"type": "feature_status", "feature", "line", "status"}` session event,
//! which also schedules the roster push. Both are additive: older clients
//! ignore an unknown event type and an unknown summary key.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::worker::{EventPump, SessionCore};

/// The session event's type.
pub(crate) const FEATURE_STATUS_EVENT: &str = "feature_status";

/// Record and broadcast one feature status.
pub(crate) fn publish(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    status: pa_core::features::FeatureStatus,
) {
    {
        let mut core = core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        core.feature_status.insert(
            status.feature.clone(),
            json!({ "line": status.line, "status": status.status }),
        );
    }
    crate::user_bash::emit_session_event_frame(
        core,
        events,
        json!({
            "type": FEATURE_STATUS_EVENT,
            "feature": status.feature,
            "line": status.line.map_or(Value::Null, Value::from),
            "status": status.status,
        }),
    );
}

/// `answer_feature_confirmation`: answer a question the session's hooks or
/// plugins put to the user (`pa_core::features::confirm`), or a structured
/// question (`pa_core::features::ask_question`: the model's `rlm.ask_user`,
/// the plan approval) with the optional `answer` object (the
/// `feature_questions` capability; `allow: false` declines it). Answers
/// `{"answered": false}` when it is no longer pending (already answered by
/// another client, timed out, or the action was aborted).
pub(crate) fn answer_feature_confirmation(
    payload: &Value,
    durable_session_id: Option<&str>,
) -> crate::protocol::DaemonResponse {
    const COMMAND: &str = "answer_feature_confirmation";
    let field = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or_default();
    let (active_session_id, confirmation_id) = (field("activeSessionId"), field("confirmationId"));
    let Some(allow) = payload.get("allow").and_then(Value::as_bool) else {
        return crate::protocol::response_failure(None, COMMAND, "allow is required", None);
    };
    if active_session_id.is_empty() || confirmation_id.is_empty() {
        return crate::protocol::response_failure(
            None,
            COMMAND,
            "activeSessionId and confirmationId are required",
            None,
        );
    }
    // `remember` (optional, additive): take the question's offer to remember
    // the answer (a permission rule); a question without one ignores it.
    let remember = payload
        .get("remember")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // `answer` (optional, additive): a structured question's answer object.
    let answer = match payload.get("answer") {
        None | Some(Value::Null) => None,
        Some(answer @ Value::Object(_)) => Some(answer.clone()),
        Some(_) => {
            return crate::protocol::response_failure(
                None,
                COMMAND,
                "answer must be an object",
                None,
            );
        }
    };
    // `pa_core::features` keys the pending question/confirmation under the
    // engine's durable session id (`feature_context.session_id`), but the wire
    // routes answers by the live-instance `activeSessionId`; the two diverge once
    // a session is resumed. Resolve against the durable id the worker supplies
    // (the key the question was registered under), mirroring the inverse
    // translation the publish path already applies (`emit_session_event_frame`
    // tags outbound frames with the active id). Without this an answer for a
    // resumed session matches nothing and the `rlm.ask_user` cell hangs forever.
    // Fall back to the wire id when no durable id is available, and retry under
    // the active id when the primary misses, so a session where the two coincide
    // cannot regress.
    let primary_session_id = durable_session_id
        .filter(|id| !id.is_empty())
        .unwrap_or(active_session_id);
    let mut answered = pa_core::features::answer_pending(
        primary_session_id,
        confirmation_id,
        allow,
        remember,
        answer.clone(),
    );
    if !answered && primary_session_id != active_session_id {
        answered = pa_core::features::answer_pending(
            active_session_id,
            confirmation_id,
            allow,
            remember,
            answer,
        );
    }
    crate::protocol::response_success(None, COMMAND, Some(json!({ "answered": answered })))
}
