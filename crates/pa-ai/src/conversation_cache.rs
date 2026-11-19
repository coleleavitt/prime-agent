//! The prompt-cache lifetime each conversation's last request was sent
//! with, for code above the provider that must know how long the
//! provider keeps a cached prefix (the context manager decides whether a
//! rewrite of earlier messages would throw a warm cache away).
//!
//! Recorded by the providers that pick a lifetime per request (Anthropic's
//! `cache_policy`) for main-conversation requests only; a conversation no
//! provider recorded reads as unknown.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use pa_types::ai::CacheRetention;

/// Conversations remembered at once (a worker hosts one session; the cap
/// only bounds an embedder that runs many).
const REMEMBERED: usize = 64;

static LIFETIMES: Mutex<Option<HashMap<String, CacheRetention>>> = Mutex::new(None);

/// Record that `session_id`'s main conversation was last sent with
/// `retention`.
pub fn record(session_id: &str, retention: CacheRetention) {
    let mut guard = LIFETIMES.lock().unwrap_or_else(PoisonError::into_inner);
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= REMEMBERED && !map.contains_key(session_id) {
        map.clear();
    }
    map.insert(session_id.to_string(), retention);
}

/// How long the provider keeps `session_id`'s cached prefix after its last
/// request, in milliseconds: `Some(0)` when the conversation is sent
/// uncached, `None` when no provider recorded it.
#[must_use]
pub fn lifetime_ms(session_id: &str) -> Option<u64> {
    let guard = LIFETIMES.lock().unwrap_or_else(PoisonError::into_inner);
    guard
        .as_ref()?
        .get(session_id)
        .map(|retention| match retention {
            CacheRetention::None => 0,
            CacheRetention::Short => 5 * 60 * 1_000,
            CacheRetention::Long => 60 * 60 * 1_000,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_recorded_lifetime_wins() {
        assert_eq!(lifetime_ms("conversation-cache-test"), None);
        record("conversation-cache-test", CacheRetention::Long);
        assert_eq!(lifetime_ms("conversation-cache-test"), Some(3_600_000));
        record("conversation-cache-test", CacheRetention::Short);
        assert_eq!(lifetime_ms("conversation-cache-test"), Some(300_000));
        record("conversation-cache-test", CacheRetention::None);
        assert_eq!(lifetime_ms("conversation-cache-test"), Some(0));
    }
}
