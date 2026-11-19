//! Provider request hooks: a process-wide registry, keyed by provider id
//! and slot (one participant per slot, all slots composed), of participants in the requests a provider sends with the credentials
//! they issued (a credential store outside this process that rotates,
//! shapes and recovers its own credentials).
//!
//! Nothing is registered in the native product, and a provider request
//! whose credential no hook claims is sent exactly as before. A provider
//! that supports the hooks (`anthropic-messages`) consults the hooks
//! registered for the request's provider id around each send:
//!
//! 1. [`ProviderRequestHooks::admit`] before the request is built: send it
//!    as resolved, with another credential (by default
//!    [`ProviderRequestHooks::current_credential`]: a fresher one the store
//!    rotated since), or not at all (a local policy refusal, reported as the
//!    provider error it carries);
//! 2. [`ProviderRequestHooks::prepare`] with the built headers and payload,
//!    and the request as the caller asked for it ([`RequestSource`]: the
//!    conversation and options before the provider converted them), so a
//!    hook may rebuild the body itself and send exact bytes
//!    ([`OutgoingRequest::body`]);
//! 3. [`ProviderRequestHooks::observe`] with every response's status and
//!    headers, and [`ProviderRequestHooks::response_event`] with each event
//!    of the streamed response (the events the provider then reads);
//! 4. [`ProviderRequestHooks::rejected`] when the provider rejected the
//!    credential (HTTP 401), rate-limited it (HTTP 429, or a stream that
//!    opens with a rate-limit or overload error) or turned the request
//!    down (HTTP 400), with the error body: a credential to re-send the
//!    request with (re-running [`ProviderRequestHooks::prepare`]). A 401 or
//!    a 400 is re-sent at most once per request; a rate limit as long as
//!    the hook names a credential the request has not used yet, up to
//!    [`MAX_CREDENTIAL_ATTEMPTS`] sends in all.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

use pa_types::sync::RwLockExt;

use crate::types::{Context, Model, ModelThinkingLevel, ThinkingBudgets};

/// The most sends one request makes across credential re-sends.
pub const MAX_CREDENTIAL_ATTEMPTS: usize = 8;

/// The request options a caller gave the provider, kept as given (before
/// the provider applied its own defaults) for [`RequestSource`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallerOptions {
    /// The caller's reasoning level, as given (`None`: not set).
    pub reasoning: Option<ModelThinkingLevel>,
    /// The caller's thinking budgets.
    pub thinking_budgets: Option<ThinkingBudgets>,
    /// The caller's `max_tokens` (`None`: not set; the provider's default
    /// is not applied here).
    pub max_tokens: Option<u64>,
}

/// The request as the caller asked for it, before the provider converted
/// it into its wire body: what a hook that builds its own body reads.
#[derive(Debug, Clone, Copy)]
pub struct RequestSource<'a> {
    /// The conversation: system prompt, messages and tools.
    pub context: &'a Context,
    /// The caller's options, as given.
    pub options: &'a CallerOptions,
    /// The caller's session id, if any.
    pub session_id: Option<&'a str>,
    /// What the request is for (`None`: not stated).
    pub origin: Option<pa_types::ai::RequestOrigin>,
    /// The prompt-cache lifetime the provider's policy chose for the
    /// request: a hook that builds its own body marks it with the same one.
    pub cache_retention: pa_types::ai::CacheRetention,
}

/// A request about to be sent: the hook may rewrite its headers and its
/// JSON payload, or set the exact body bytes to send.
pub struct OutgoingRequest<'a> {
    /// The request's model.
    pub model: &'a Model,
    /// The credential the request authenticates with.
    pub api_key: &'a str,
    /// The request headers, in send order (names as the provider wrote
    /// them).
    pub headers: &'a mut Vec<(String, String)>,
    /// The request body.
    pub payload: &'a mut serde_json::Value,
    /// The serialized body to send in place of `payload`'s own
    /// serialization (`None`: the provider serializes `payload`). A hook
    /// that sets it keeps `payload` the same request.
    pub body: &'a mut Option<String>,
    /// The request as the caller asked for it.
    pub source: RequestSource<'a>,
}

/// A request about to be built: what a hook may decide its credential
/// from.
pub struct PendingRequest<'a> {
    /// The request's model.
    pub model: &'a Model,
    /// The credential the request was resolved with.
    pub api_key: &'a str,
    /// The size of the request's conversation context in its JSON form
    /// (system prompt, messages, tools): a load estimate.
    pub context_bytes: u64,
}

/// What the hooks decide for a pending request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// Send it with the credential it was resolved with.
    Send,
    /// Send it with this credential instead.
    SendWith(String),
    /// Do not send it: the request fails with this provider-shaped answer,
    /// as if the provider had returned it.
    Refuse(LocalRefusal),
}

/// A provider-shaped answer a hook gives instead of sending a request (a
/// local policy block).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRefusal {
    /// The HTTP status reported (429 for a quota block, say).
    pub status: u16,
    /// Response headers (`retry-after`, ...).
    pub headers: BTreeMap<String, String>,
    /// The error body, in the provider's error shape.
    pub body: String,
}

/// Why the provider turned a request down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// HTTP 401: the credential was not accepted.
    Unauthorized,
    /// HTTP 429, or a stream that opened with a rate-limit or overload
    /// error event: the credential's account cannot serve now.
    RateLimited,
    /// HTTP 400: the request was malformed for the provider. A hook that
    /// shapes the request may know a cause it fixes on a re-send (a client
    /// version the provider no longer accepts for the model).
    BadRequest,
}

/// A rejected request.
pub struct RejectedRequest<'a> {
    /// The request's model.
    pub model: &'a Model,
    /// The credential the provider turned down.
    pub api_key: &'a str,
    /// Why.
    pub rejection: Rejection,
    /// The response status (200 for a stream that opened with an error
    /// event).
    pub status: u16,
    /// The provider's error type, when the response named one
    /// (`rate_limit_error`, `overloaded_error`, ...).
    pub provider_error_type: Option<&'a str>,
    /// The response headers (`retry-after`, rate-limit resets).
    pub headers: &'a BTreeMap<String, String>,
    /// The error body the provider answered with (the error event's data
    /// for a stream that opened with one).
    pub body: &'a str,
}

/// A participant in the requests one provider id sends with the
/// credentials it issued.
///
/// Every method has a no-op default, and every method must ignore a
/// credential it did not issue (the request may carry a runtime key or
/// another store's login). [`Self::prepare`] and [`Self::observe`] run
/// inline on the request path and must return promptly (defer disk and
/// network work); [`Self::admit`], [`Self::current_credential`] and
/// [`Self::rejected`] may block on disk and network (the provider calls
/// them on the blocking pool).
pub trait ProviderRequestHooks: Send + Sync {
    /// The credential to send in place of `api_key`, when the hook issued
    /// `api_key` and holds a fresher one for the request; `None` keeps it.
    fn current_credential(&self, model: &Model, api_key: &str) -> Option<String> {
        let _ = (model, api_key);
        None
    }

    /// Decide how a request with a credential the hook issued is sent: as
    /// resolved, with another credential, or not at all. By default, with
    /// [`Self::current_credential`]'s fresher credential when there is one.
    fn admit(&self, request: &PendingRequest<'_>) -> Admission {
        self.current_credential(request.model, request.api_key)
            .map_or(Admission::Send, Admission::SendWith)
    }

    /// Adjust a request about to be sent with a credential the hook
    /// issued.
    fn prepare(&self, request: &mut OutgoingRequest<'_>) {
        let _ = request;
    }

    /// Observe the response to a request sent with `api_key`.
    fn observe(&self, model: &Model, api_key: &str, response: &crate::types::ProviderResponse) {
        let _ = (model, api_key, response);
    }

    /// The events the provider reads for one parsed event of the streamed
    /// response to a request sent with `api_key` (the default: the event as
    /// read). A hook may rewrite an event, drop it, or expand it (a block
    /// the provider does not model into ones it does), and must return
    /// promptly: it runs inline for every event.
    fn response_event(
        &self,
        model: &Model,
        api_key: &str,
        event: serde_json::Value,
    ) -> Vec<serde_json::Value> {
        let _ = (model, api_key);
        vec![event]
    }

    /// The provider rejected a request sent with a credential the hook
    /// issued: the credential to re-send it with, or `None` to report the
    /// rejection.
    fn rejected(&self, rejected: &RejectedRequest<'_>) -> Option<String> {
        let _ = rejected;
        None
    }
}

/// Each provider id's hooks, by slot, in install order.
type Registry = RwLock<HashMap<String, Vec<(&'static str, Arc<dyn ProviderRequestHooks>)>>>;

fn registry() -> &'static Registry {
    static HOOKS: OnceLock<Registry> = OnceLock::new();
    HOOKS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Install `hooks` for `provider_id` under `slot`, process-wide. A second
/// install under the same slot replaces the first; hooks under different
/// slots all run, in install order (see [`request_hooks`]). Called by the
/// composition root before any request is sent.
pub fn install_request_hooks(
    provider_id: &str,
    slot: &'static str,
    hooks: Arc<dyn ProviderRequestHooks>,
) {
    let mut registry = registry().write_or_recover();
    let installed = registry.entry(provider_id.to_string()).or_default();
    match installed.iter_mut().find(|(name, _)| *name == slot) {
        Some(entry) => entry.1 = hooks,
        None => installed.push((slot, hooks)),
    }
}

/// The hooks installed for `provider_id`, if any: one slot's hooks as they
/// are, several slots' as one [`HookChain`].
#[must_use]
pub fn request_hooks(provider_id: &str) -> Option<Arc<dyn ProviderRequestHooks>> {
    match registry().read_or_recover().get(provider_id)?.as_slice() {
        [] => None,
        [(_, hooks)] => Some(Arc::clone(hooks)),
        installed => Some(Arc::new(HookChain(
            installed
                .iter()
                .map(|(_, hooks)| Arc::clone(hooks))
                .collect(),
        ))),
    }
}

/// Several slots' hooks for one provider, in install order. The credential
/// passes through each hook's [`ProviderRequestHooks::admit`] in turn (a
/// refusal ends the chain); the first hook that answers
/// [`ProviderRequestHooks::current_credential`] or
/// [`ProviderRequestHooks::rejected`] decides; every hook prepares,
/// observes, and rewrites each response event in turn.
struct HookChain(Vec<Arc<dyn ProviderRequestHooks>>);

impl ProviderRequestHooks for HookChain {
    fn current_credential(&self, model: &Model, api_key: &str) -> Option<String> {
        self.0
            .iter()
            .find_map(|hooks| hooks.current_credential(model, api_key))
    }

    fn admit(&self, request: &PendingRequest<'_>) -> Admission {
        let mut api_key = request.api_key.to_string();
        for hooks in &self.0 {
            let pending = PendingRequest {
                model: request.model,
                api_key: &api_key,
                context_bytes: request.context_bytes,
            };
            match hooks.admit(&pending) {
                Admission::Send => {}
                Admission::SendWith(current) => api_key = current,
                refusal @ Admission::Refuse(_) => return refusal,
            }
        }
        if api_key == request.api_key {
            Admission::Send
        } else {
            Admission::SendWith(api_key)
        }
    }

    fn prepare(&self, request: &mut OutgoingRequest<'_>) {
        for hooks in &self.0 {
            hooks.prepare(request);
        }
    }

    fn observe(&self, model: &Model, api_key: &str, response: &crate::types::ProviderResponse) {
        for hooks in &self.0 {
            hooks.observe(model, api_key, response);
        }
    }

    fn response_event(
        &self,
        model: &Model,
        api_key: &str,
        event: serde_json::Value,
    ) -> Vec<serde_json::Value> {
        self.0.iter().fold(vec![event], |events, hooks| {
            events
                .into_iter()
                .flat_map(|event| hooks.response_event(model, api_key, event))
                .collect()
        })
    }

    fn rejected(&self, rejected: &RejectedRequest<'_>) -> Option<String> {
        self.0.iter().find_map(|hooks| hooks.rejected(rejected))
    }
}

/// The size of `context` in its JSON form, counted without building it.
pub(crate) fn context_bytes(context: &crate::types::Context) -> u64 {
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // Serializing plain data into a counter cannot fail; a failure counts
    // what was written.
    let _ = serde_json::to_writer(&mut count, context);
    count.0
}

/// Rate-limit and overload error types a stream may open with.
pub(crate) const RATE_LIMIT_STREAM_ERRORS: [&str; 2] = ["rate_limit_error", "overloaded_error"];

/// The credentials one request has sent, and what it may still re-send.
pub(crate) struct CredentialAttempts {
    used: Vec<String>,
    unauthorized_retried: bool,
    bad_request_retried: bool,
}

impl CredentialAttempts {
    pub(crate) fn new(first: &str) -> Self {
        Self {
            used: vec![first.to_string()],
            unauthorized_retried: false,
            bad_request_retried: false,
        }
    }

    /// Whether `rejection` may still be re-sent at all.
    pub(crate) fn may_retry(&self, rejection: Rejection) -> bool {
        self.used.len() < MAX_CREDENTIAL_ATTEMPTS
            && match rejection {
                Rejection::Unauthorized => !self.unauthorized_retried,
                Rejection::BadRequest => !self.bad_request_retried,
                Rejection::RateLimited => true,
            }
    }

    /// Record a re-send with `next` after `rejection`; `false` when `next`
    /// is a credential a rate-limited request already used (re-sending it
    /// would only be turned down again).
    pub(crate) fn admit(&mut self, rejection: Rejection, next: &str) -> bool {
        match rejection {
            Rejection::Unauthorized => self.unauthorized_retried = true,
            Rejection::BadRequest => self.bad_request_retried = true,
            Rejection::RateLimited => {
                if self.used.iter().any(|used| used == next) {
                    return false;
                }
            }
        }
        self.used.push(next.to_string());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unauthorized_request_is_re_sent_once() {
        let mut attempts = CredentialAttempts::new("a");
        assert!(attempts.may_retry(Rejection::Unauthorized));
        assert!(attempts.admit(Rejection::Unauthorized, "a2"));
        assert!(!attempts.may_retry(Rejection::Unauthorized));
    }

    #[test]
    fn a_bad_request_is_re_sent_once_with_the_same_credential() {
        let mut attempts = CredentialAttempts::new("a");
        assert!(attempts.may_retry(Rejection::BadRequest));
        assert!(attempts.admit(Rejection::BadRequest, "a"));
        assert!(!attempts.may_retry(Rejection::BadRequest));
    }

    #[test]
    fn a_rate_limited_request_moves_to_unused_credentials_only() {
        let mut attempts = CredentialAttempts::new("a");
        assert!(attempts.admit(Rejection::RateLimited, "b"));
        assert!(!attempts.admit(Rejection::RateLimited, "a"));
        for index in 0..MAX_CREDENTIAL_ATTEMPTS {
            attempts.admit(Rejection::RateLimited, &format!("c{index}"));
        }
        assert!(!attempts.may_retry(Rejection::RateLimited));
    }
}
