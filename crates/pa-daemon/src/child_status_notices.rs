//! The daemon-only provenance of RLM child status notices: the reserved custom kinds
//! and the one-shot capability that parks the daemon's own notice injection in a
//! parent session's queue. Wire trust boundary (queue-fold anti-spoof, 2026-09-25):
//! a caller-supplied row claiming a reserved kind is answered LOUDLY, never parked;
//! only the daemon's own delivery or recovery journal reaches a queue lane with a
//! reserved kind.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use pa_types::sync::MutexExt;
use serde_json::Value;

/// The custom kinds ONLY the daemon's notice producer creates (pa-core
/// `rlm_notices`): the terminal-notice and failure rows.
pub(crate) const RESERVED_CUSTOM_KINDS: [&str; 2] = [
    pa_core::session_engine::rlm_notices::RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
    pa_core::session_engine::rlm_notices::RLM_CHILD_FAILURE_CUSTOM_TYPE,
];

/// Whether one custom row claims a reserved child-status kind (exact
/// match, case sensitive — never a prefix family).
pub(crate) fn is_reserved_child_status_custom_type(custom_message: &Value) -> bool {
    matches!(
        custom_message.get("customType").and_then(Value::as_str),
        Some(
            pa_core::session_engine::rlm_notices::RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE
                | pa_core::session_engine::rlm_notices::RLM_CHILD_FAILURE_CUSTOM_TYPE
        )
    )
}

/// The loud intake rejection for a caller-supplied row claiming a
/// reserved kind.
pub(crate) fn reserved_intake_error() -> String {
    format!(
        "Invalid customMessage: the {} custom types are reserved for daemon-injected RLM child status notices",
        RESERVED_CUSTOM_KINDS.join("/")
    )
}

/// A mint whose admission never arrived ages out after this window; the notice's own
/// socket round-trip is milliseconds, so the sweep only reclaims dead mints.
const MINT_TTL: Duration = Duration::from_secs(60);

fn pending() -> &'static Mutex<HashMap<String, Instant>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Mint a fresh one-shot notice capability: only
/// [`crate::rlm_children::deliver_terminal_notice`] calls this, in the same worker
/// process as the consuming queue admission, so a client-plane caller can never mint,
/// observe, or replay one. The registry has NO capacity bound on purpose (review round
/// 3): eviction could drop a still-live mint; growth is bounded and mints age out.
pub(crate) fn mint() -> String {
    let nonce = uuid::Uuid::new_v4().to_string();
    let mut registry = pending().lock_or_recover();
    let now = Instant::now();
    registry.retain(|_, minted| now.duration_since(*minted) < MINT_TTL);
    registry.insert(nonce.clone(), now);
    nonce
}

/// Consume a minted capability exactly once: the queue admission of a
/// reserved-kind custom row requires it. `false` answers everything a
/// caller could send — an absent, unknown, or already-consumed nonce.
pub(crate) fn consume(nonce: Option<&str>) -> bool {
    let Some(nonce) = nonce else {
        return false;
    };
    pending().lock_or_recover().remove(nonce).is_some()
}
