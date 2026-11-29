//! How long a request's prompt cache lives (Claude Code 2.1.328's
//! `Jje`/`N4n`, `chunk-k90mh50x.js`): the environment's overrides first,
//! then the caller's (the session settings'), then the default. On a
//! subscription login (an OAuth token) the main conversation is cached for
//! an hour, unless the account runs on extra usage, where a one-hour write's
//! double price is real money; everything else, and every API-key request,
//! for five minutes.
//!
//! The overrides, in order:
//!
//! 1. `DISABLE_PROMPT_CACHING`: no cache markers at all.
//! 2. `FORCE_PROMPT_CACHING_5M`: five minutes.
//! 3. `PRIME_AGENT_PROMPT_CACHE_TTL` / `CLAUDE_CODE_PROMPT_CACHE_TTL` for the
//!    main conversation, `PRIME_AGENT_SUBAGENT_PROMPT_CACHE_TTL` /
//!    `CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL` for anything else (`5m` or
//!    `1h`).
//! 4. The caller's `cache_retention` (the `promptCacheTtl` and
//!    `subagentPromptCacheTtl` settings).
//! 5. `PI_CACHE_RETENTION=long` (every request) and
//!    `ENABLE_PROMPT_CACHING_1H`: an hour.

use std::sync::atomic::{AtomicBool, Ordering};

use pa_types::ai::{CacheRetention, RequestOrigin};

/// A request's cache lifetime and why it was chosen (logged with the
/// request, and the reason a cache break names).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheDecision {
    pub(crate) retention: CacheRetention,
    pub(crate) reason: &'static str,
}

/// Whether the last subscription response said the account runs on extra
/// usage (`anthropic-ratelimit-unified-overage-in-use`, or a rejected
/// allowance paid from credits). Process-wide, as Claude Code keeps it.
static USING_OVERAGE: AtomicBool = AtomicBool::new(false);

/// Read a subscription response's rate-limit headers for the overage state.
/// A response without the unified headers (an API-key account) changes
/// nothing.
pub(crate) fn observe_response_headers(headers: &std::collections::HashMap<String, String>) {
    let get = |name: &str| {
        headers
            .get(name)
            .map(|value| value.trim().to_ascii_lowercase())
    };
    let Some(status) = get("anthropic-ratelimit-unified-status") else {
        return;
    };
    let in_use = get("anthropic-ratelimit-unified-overage-in-use").as_deref() == Some("true");
    let paid_from_credits = status == "rejected"
        && matches!(
            get("anthropic-ratelimit-unified-overage-status").as_deref(),
            Some("allowed" | "allowed_warning")
        );
    USING_OVERAGE.store(in_use || paid_from_credits, Ordering::Relaxed);
}

fn truthy(value: Option<String>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim().to_ascii_lowercase();
        !value.is_empty() && value != "0" && value != "false" && value != "no"
    })
}

fn ttl(value: Option<String>) -> Option<CacheRetention> {
    match value?.trim() {
        "5m" => Some(CacheRetention::Short),
        "1h" => Some(CacheRetention::Long),
        _ => None,
    }
}

/// The cache lifetime of a request with `origin` (`None`: a helper call),
/// the caller's `explicit` choice, authenticated with an OAuth token or
/// not, reading the environment through `env`.
pub(crate) fn decide(
    origin: Option<RequestOrigin>,
    explicit: Option<CacheRetention>,
    oauth: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> CacheDecision {
    let decision = |retention, reason| CacheDecision { retention, reason };
    if truthy(env("DISABLE_PROMPT_CACHING")) {
        return decision(CacheRetention::None, "disabled_env");
    }
    if truthy(env("FORCE_PROMPT_CACHING_5M")) {
        return decision(CacheRetention::Short, "force_5m_env");
    }
    let main = origin == Some(RequestOrigin::MainThread);
    let names: [&str; 2] = if main {
        [
            "PRIME_AGENT_PROMPT_CACHE_TTL",
            "CLAUDE_CODE_PROMPT_CACHE_TTL",
        ]
    } else {
        [
            "PRIME_AGENT_SUBAGENT_PROMPT_CACHE_TTL",
            "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL",
        ]
    };
    if let Some(retention) = names.iter().find_map(|name| ttl(env(name))) {
        return decision(retention, "env");
    }
    if let Some(retention) = explicit {
        return decision(retention, "setting");
    }
    if env("PI_CACHE_RETENTION").as_deref() == Some("long") {
        return decision(CacheRetention::Long, "pi_env");
    }
    if truthy(env("ENABLE_PROMPT_CACHING_1H")) {
        return decision(CacheRetention::Long, "enable_1h_env");
    }
    if !oauth {
        return decision(CacheRetention::Short, "default");
    }
    if USING_OVERAGE.load(Ordering::Relaxed) {
        return decision(CacheRetention::Short, "overage");
    }
    if main {
        decision(CacheRetention::Long, "subscriber")
    } else {
        decision(CacheRetention::Short, "default")
    }
}

/// [`decide`] over the process environment.
pub(crate) fn decide_from_env(
    origin: Option<RequestOrigin>,
    explicit: Option<CacheRetention>,
    oauth: bool,
) -> CacheDecision {
    decide(origin, explicit, oauth, &|name| std::env::var(name).ok())
}
