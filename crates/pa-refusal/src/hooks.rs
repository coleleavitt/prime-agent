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

#[cfg(test)]
mod tests {
    use pa_ai::request_hooks::{CallerOptions, RequestSource};
    use serde_json::{Value, json};

    use super::*;

    fn model() -> pa_ai::types::Model {
        serde_json::from_value(json!({
            "id": "m1", "name": "M1", "api": "anthropic-messages", "provider": "anthropic",
            "baseUrl": "http://localhost", "reasoning": false,
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 200_000, "maxTokens": 100
        }))
        .unwrap()
    }

    /// Run `apply_filter` over a request with `payload` and `body`, the
    /// filter replacing "secret" with "public" in the first message.
    fn filtered(payload: Value, body: Option<String>) -> (Value, Option<String>) {
        let model = model();
        let context = pa_ai::types::Context::default();
        let options = CallerOptions::default();
        let (mut payload, mut body, mut headers) = (payload, body, Vec::new());
        let mut request = OutgoingRequest {
            model: &model,
            api_key: "key",
            headers: &mut headers,
            payload: &mut payload,
            body: &mut body,
            source: RequestSource {
                context: &context,
                options: &options,
                session_id: None,
                origin: None,
                cache_retention: pa_ai::types::CacheRetention::Short,
            },
        };
        apply_filter(&mut request, |value| {
            let text = value["messages"][0]["content"].as_str()?;
            let mut rewritten = value.clone();
            rewritten["messages"][0]["content"] = json!(text.replace("secret", "public"));
            Some(rewritten)
        });
        (payload, body)
    }

    /// A body an earlier hook serialized (the store route's bytes) is what
    /// the provider sends: the rewrite lands in it, not only in `payload`.
    #[test]
    fn a_rewrite_reaches_the_serialized_body_that_is_sent() {
        let sent = json!({"model": "m1", "messages": [{"role": "user", "content": "a secret"}]});
        // The payload a hook left beside its body may differ in shape.
        let payload = json!({"messages": [{"role": "user", "content": "a secret"}], "model": "m1"});
        let (payload, body) = filtered(payload, Some(sent.to_string()));
        assert_eq!(
            body.as_deref(),
            Some(r#"{"model":"m1","messages":[{"role":"user","content":"a public"}]}"#)
        );
        assert_eq!(
            payload,
            json!({"model": "m1", "messages": [{"role": "user", "content": "a public"}]})
        );
    }

    /// Without a serialized body the payload is the request, as before.
    #[test]
    fn without_a_serialized_body_the_payload_is_rewritten() {
        let (payload, body) = filtered(
            json!({"messages": [{"role": "user", "content": "a secret"}]}),
            None,
        );
        assert_eq!(body, None);
        assert_eq!(payload["messages"][0]["content"], "a public");
    }

    /// A body that is not JSON is sent as it is.
    #[test]
    fn a_body_that_is_not_json_is_left_alone() {
        let payload = json!({"messages": [{"role": "user", "content": "a secret"}]});
        let (after, body) = filtered(payload.clone(), Some("not json".to_string()));
        assert_eq!(body.as_deref(), Some("not json"));
        assert_eq!(after, payload);
    }

    #[test]
    fn test_refusal_hooks_new() {
        let hooks = RefusalHooks::new();
        let _ = hooks;
    }
}
