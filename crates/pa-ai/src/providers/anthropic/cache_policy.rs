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

#[cfg(test)]
pub(crate) fn set_overage_for_test(value: bool) {
    USING_OVERAGE.store(value, Ordering::Relaxed);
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn with(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        move |name| vars.get(name).cloned()
    }

    fn retention(
        origin: Option<RequestOrigin>,
        explicit: Option<CacheRetention>,
        oauth: bool,
        vars: &[(&str, &str)],
    ) -> CacheDecision {
        decide(origin, explicit, oauth, &with(vars))
    }

    /// The overage flag is process-wide: its tests take turns.
    fn overage_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    const MAIN: Option<RequestOrigin> = Some(RequestOrigin::MainThread);
    const CHILD: Option<RequestOrigin> = Some(RequestOrigin::Subagent);
    const HELPER: Option<RequestOrigin> = Some(RequestOrigin::Helper);

    /// A subscriber's main conversation gets an hour; a child, a helper
    /// call and an API-key request get five minutes (Claude Code's default).
    #[test]
    fn the_default_follows_claude_code() {
        let _turn = overage_lock();
        set_overage_for_test(false);
        let cases = [
            (MAIN, true, CacheRetention::Long, "subscriber"),
            (CHILD, true, CacheRetention::Short, "default"),
            (HELPER, true, CacheRetention::Short, "default"),
            (None, true, CacheRetention::Short, "default"),
            (MAIN, false, CacheRetention::Short, "default"),
        ];
        for (origin, oauth, expected, reason) in cases {
            assert_eq!(
                retention(origin, None, oauth, &[]),
                CacheDecision {
                    retention: expected,
                    reason
                },
                "{origin:?} oauth={oauth}"
            );
        }
    }

    /// The environment wins over the settings, which win over the default;
    /// the subagent variables cover every request that is not the main
    /// conversation.
    #[test]
    fn overrides_apply_in_claude_code_order() {
        let _turn = overage_lock();
        set_overage_for_test(false);
        let short = Some(CacheRetention::Short);
        assert_eq!(
            retention(MAIN, short, true, &[("CLAUDE_CODE_PROMPT_CACHE_TTL", "1h")]).reason,
            "env"
        );
        assert_eq!(
            retention(MAIN, short, true, &[]),
            CacheDecision {
                retention: CacheRetention::Short,
                reason: "setting"
            }
        );
        assert_eq!(
            retention(
                CHILD,
                None,
                true,
                &[("PRIME_AGENT_SUBAGENT_PROMPT_CACHE_TTL", "1h")]
            )
            .retention,
            CacheRetention::Long
        );
        assert_eq!(
            retention(
                MAIN,
                None,
                true,
                &[
                    ("FORCE_PROMPT_CACHING_5M", "1"),
                    ("CLAUDE_CODE_PROMPT_CACHE_TTL", "1h")
                ]
            )
            .retention,
            CacheRetention::Short
        );
        assert_eq!(
            retention(HELPER, None, false, &[("ENABLE_PROMPT_CACHING_1H", "1")]).retention,
            CacheRetention::Long
        );
        assert_eq!(
            retention(MAIN, None, true, &[("DISABLE_PROMPT_CACHING", "true")]).retention,
            CacheRetention::None
        );
        assert_eq!(
            retention(HELPER, None, false, &[("PI_CACHE_RETENTION", "long")]).reason,
            "pi_env"
        );
    }

    /// On extra usage the main conversation drops to five minutes, and
    /// returns to an hour once a response says the allowance covers it.
    #[test]
    fn overage_drops_the_hour() {
        let _turn = overage_lock();
        let headers = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect()
        };
        observe_response_headers(&headers(&[
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-overage-in-use", "true"),
        ]));
        assert_eq!(retention(MAIN, None, true, &[]).reason, "overage");
        observe_response_headers(&headers(&[("x-other", "1")]));
        assert_eq!(retention(MAIN, None, true, &[]).reason, "overage");
        observe_response_headers(&headers(&[(
            "anthropic-ratelimit-unified-status",
            "allowed",
        )]));
        assert_eq!(retention(MAIN, None, true, &[]).reason, "subscriber");
        observe_response_headers(&headers(&[
            ("anthropic-ratelimit-unified-status", "rejected"),
            (
                "anthropic-ratelimit-unified-overage-status",
                "allowed_warning",
            ),
        ]));
        assert_eq!(retention(MAIN, None, true, &[]).reason, "overage");
        set_overage_for_test(false);
    }
}
