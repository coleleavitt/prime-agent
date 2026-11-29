//! The content filter's provider request hooks (`pa_ai::request_hooks`).
//!
//! When the `contentFilter` setting is on, the composition root installs
//! these for the `anthropic` provider: every outbound request body is
//! scored for refusal probability and filtered/rewritten before sending.

use std::sync::Arc;

use pa_ai::request_hooks::{OutgoingRequest, ProviderRequestHooks, install_request_hooks};

use crate::guard::RefusalGuard;

/// Request hooks that guard outbound requests against predicted refusals.
pub struct RefusalHooks {
    guard: RefusalGuard,
}

impl RefusalHooks {
    /// Create new refusal hooks with default configuration.
    #[must_use]
    pub fn new() -> Self {
        Self {
            guard: RefusalGuard::new(),
        }
    }

    /// Install the refusal hooks for the given provider.
    pub fn install(provider_id: &str) {
        install_request_hooks(provider_id, "content-filter", Arc::new(Self::new()));
    }

    /// Install hooks for all supported providers.
    pub fn install_all() {
        Self::install("anthropic");
    }
}

impl Default for RefusalHooks {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderRequestHooks for RefusalHooks {
    fn prepare(&self, request: &mut OutgoingRequest<'_>) {
        apply_filter(request, |body| {
            // Score and filter the request body
            let result = self.guard.guard(body);
            if result.filtered {
                tracing::debug!(
                    probability_before = result.probability_before,
                    probability_after = result.probability_after,
                    escalations = result.escalations,
                    changes = ?result.changes,
                    "Content filter applied rewrites"
                );
                Some(result.body)
            } else {
                if result.danger {
                    tracing::debug!(
                        probability = result.probability_before,
                        threshold = result.threshold,
                        "Request flagged as potentially dangerous but not filtered"
                    );
                }
                None
            }
        });
    }
}

/// Run `filter` over what the request will send, and make its rewrite what
/// is sent.
///
/// A hook installed before this one may have serialized the body itself
/// (`OutgoingRequest::body`: the shared Anthropic store's route sends its
/// own bytes, built from the conversation, not from `payload`), and the
/// provider sends that text, not `payload`. Filtering `payload` alone then
/// changed nothing on the wire: the content filter was a no-op for every
/// store-served request, while the cache watch fingerprinted the filtered
/// `payload` the server never saw. So a set body is what gets filtered, and
/// a rewrite of it is serialized back into it (the compact form of `serde_json`,
/// key order kept: the escapes are those of `JSON.stringify`), with `payload`
/// kept the same request. A body that is not JSON is left as it is.
fn apply_filter(
    request: &mut OutgoingRequest<'_>,
    filter: impl FnOnce(&serde_json::Value) -> Option<serde_json::Value>,
) {
    let sent = match request.body.as_deref() {
        Some(text) => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::debug!(%error, "content filter: the serialized body is not JSON; not filtered");
                return;
            }
        },
        None => None,
    };
    let input = sent.as_ref().unwrap_or(&*request.payload);
    let Some(filtered) = filter(input) else {
        return;
    };
    if *input == filtered {
        return;
    }
    if sent.is_some() {
        match serde_json::to_string(&filtered) {
            Ok(text) => *request.body = Some(text),
            Err(error) => {
                tracing::debug!(%error, "content filter: the filtered body did not serialize; not filtered");
                return;
            }
        }
    }
    *request.payload = filtered;
}
