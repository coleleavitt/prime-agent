//! The 1M-context credits latch (anthropic-auth `packages/pi` `stream.ts`,
//! after Claude Code 2.1.260's account-local `longContext1mCreditsBlocked`):
//! a 1M-capable model's request carries the `context-1m` beta until
//! Anthropic answers one with HTTP 429 saying usage credits are required for
//! long context; from then on that access token's requests take the
//! standard 200k window (no `context-1m` beta).
//!
//! Like the plugin's, the latch is keyed by the token's fingerprint, holds
//! for the life of the process, and is never written anywhere: a rotated
//! token (or a new process) starts unlatched. The 429 that set it is
//! reported as it is; the next request or retry uses the latch.

use std::collections::HashSet;
use std::sync::Mutex;

use anthropic::models::model_supports_context_1m;
use anthropic::retry::is_long_context_credits_required_error;
use pa_types::sync::MutexExt;

use crate::source::token_fingerprint;

/// The fingerprints of the tokens latched to the standard window.
#[derive(Debug, Default)]
pub(crate) struct Context1mLatch {
    clamped: Mutex<HashSet<String>>,
}

impl Context1mLatch {
    /// Whether `token`'s requests take the standard window.
    pub(crate) fn is_clamped(&self, token: &str) -> bool {
        self.clamped
            .lock_or_recover()
            .contains(&token_fingerprint(token))
    }

    /// A response to `model`'s request sent with `token`: latch the token
    /// when it is the credits 429 (only for a 1M-capable model). Whether it
    /// latched now.
    pub(crate) fn observe(&self, model: &str, token: &str, status: u16, body: &str) -> bool {
        if status != 429
            || !model_supports_context_1m(model)
            || !is_long_context_credits_required_error(status, body)
        {
            return false;
        }
        let latched = self
            .clamped
            .lock_or_recover()
            .insert(token_fingerprint(token));
        if latched {
            tracing::warn!(
                model,
                "Anthropic requires usage credits for this 1M-context route; later requests will use 200k"
            );
        }
        latched
    }
}
