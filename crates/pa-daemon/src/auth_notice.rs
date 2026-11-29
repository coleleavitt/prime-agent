//! The process's non-fatal auth notices (`pa_core::auth::AuthNotice`: a
//! refreshed login that could not be saved, a revoked login another one
//! replaces) for one session: each goes to attached clients once as a
//! `{"type": "auth_notice", "provider", "condition", "message"}` session
//! event. Additive: an older client ignores an unknown event type, and the
//! supervisor passes it through untouched, so neither the protocol version
//! nor the schema revision moves. Never a token value.

use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::worker::{EventPump, SessionCore};

/// The session event's type.
pub(crate) const AUTH_NOTICE_EVENT: &str = "auth_notice";

/// Broadcast one notice to the session's clients.
pub(crate) fn publish(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    notice: &pa_core::auth::AuthNotice,
) {
    crate::user_bash::emit_session_event_frame(
        core,
        events,
        json!({
            "type": AUTH_NOTICE_EVENT,
            "provider": notice.provider,
            "condition": notice.condition,
            "message": notice.message,
        }),
    );
}
