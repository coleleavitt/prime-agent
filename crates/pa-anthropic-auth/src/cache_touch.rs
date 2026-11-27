//! Claude Code's prompt-cache keepalive (2.1.328, `chunk-k90mh50x.js`, the
//! `cache-keepalive` sender): a subscriber's main-conversation request that
//! asks for an hour's cache carries the `cache-keepalive-2026-09-03` beta;
//! when the response answers `anthropic-cache-keepalive: active`, the
//! request's cache is touched (`POST /v1/messages/cache_touch` with its
//! request id) every thirty seconds while the conversation saw a request in
//! the last hour, so the cache outlives its lifetime however long the user
//! is away inside that window. Claude Code's server flag gates the sender
//! (`tengu_sequential_cloud`) and its organization capability
//! (`allow_cache_keepalive`); here the server's answer is the gate: a
//! response without `active` arms nothing, and a request turned down for
//! the beta is re-sent without it and the beta is dropped for the process.
//!
//! The entry the server keeps for a touched request lives five minutes past
//! its last renewal (`rde`): a touch renews it, and an entry no touch
//! renewed within that (less a ten-second margin) has lapsed. Touch
//! outcomes follow Claude Code's: a 404 three times drops the entry, a 400
//! or 403 refuses the sender for an hour, a 429 or 5xx backs off by its
//! `retry-after` (else one and a half intervals, at most a minute), never
//! past the entry's life.
//!
//! One entry per process (Claude Code keeps one per host): a worker serves
//! one session, and the newest main-conversation response replaces it.
//!
//! `PRIME_AGENT_CACHE_KEEPALIVE=0` switches it off;
//! `PRIME_AGENT_CACHE_KEEPALIVE_INTERVAL_S` (10-120, default 30) and
//! `PRIME_AGENT_CACHE_KEEPALIVE_WINDOW_MIN` (1-1440, default 60) are the
//! server flag's `touchIntervalSeconds` and `activityWindowMinutes`.

use std::sync::Mutex;

use pa_types::ai::{CacheRetention, RequestOrigin};
use pa_types::sync::MutexExt;

/// The beta a request asks for the keepalive with.
pub(crate) const BETA: &str = "cache-keepalive-2026-09-03";
/// The response header that answers it.
pub(crate) const RESPONSE_HEADER: &str = "anthropic-cache-keepalive";
/// Where a touch goes.
pub(crate) const TOUCH_PATH: &str = "/v1/messages/cache_touch";
/// The OAuth beta every touch carries beside [`BETA`].
pub(crate) const OAUTH_BETA: &str = "oauth-2025-04-20";
/// How long the server keeps an entry past its last renewal.
const ENTRY_LIFE_MS: i64 = 5 * 60_000;
/// An entry not renewed for this long has lapsed (`DZt`).
const LAPSE_MS: i64 = ENTRY_LIFE_MS - 10_000;
/// A touch's bound (`KJe`).
pub(crate) const TOUCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Not-found answers that drop the entry (`Vcr`).
const NOT_FOUND_LIMIT: u32 = 3;
/// How long a refused sender stays off.
const REFUSAL_MS: i64 = 60 * 60_000;
/// The switch.
pub(crate) const ENABLE_ENV: &str = "PRIME_AGENT_CACHE_KEEPALIVE";
const INTERVAL_ENV: &str = "PRIME_AGENT_CACHE_KEEPALIVE_INTERVAL_S";
const WINDOW_ENV: &str = "PRIME_AGENT_CACHE_KEEPALIVE_WINDOW_MIN";

/// The sender's settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) enabled: bool,
    pub(crate) interval_ms: i64,
    pub(crate) window_ms: i64,
}

impl Config {
    /// Read through `env` (production: the process environment).
    pub(crate) fn from_lookup(env: &dyn Fn(&str) -> Option<String>) -> Self {
        let enabled = env(ENABLE_ENV).is_none_or(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        });
        let bounded = |name: &str, low: i64, high: i64, default: i64| {
            env(name)
                .and_then(|value| value.trim().parse::<i64>().ok())
                .map_or(default, |value| value.clamp(low, high))
        };
        Self {
            enabled,
            interval_ms: bounded(INTERVAL_ENV, 10, 120, 30) * 1_000,
            window_ms: bounded(WINDOW_ENV, 1, 1_440, 60) * 60_000,
        }
    }

    pub(crate) fn from_env() -> Self {
        Self::from_lookup(&|name| std::env::var(name).ok())
    }
}

/// A request whose cache is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Armed {
    pub(crate) request_id: String,
    pub(crate) account_id: String,
    pub(crate) base_url: String,
    renewed_at_ms: i64,
    not_found: u32,
    skip_until_ms: i64,
}

/// How a touch went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TouchOutcome {
    /// The entry was renewed.
    Renewed,
    /// 404: the server has no entry for the request.
    NotFound,
    /// 400 or 403: the server will not keep caches for this login.
    Refused,
    /// 429 or 5xx, with the `retry-after` it named (ms).
    Busy(Option<i64>),
    /// 401, a network failure or a timeout: tried again next interval.
    Failed,
}

impl TouchOutcome {
    /// The outcome an HTTP answer means.
    pub(crate) fn of_status(status: u16, retry_after_ms: Option<i64>) -> Self {
        match status {
            200..=299 => Self::Renewed,
            404 => Self::NotFound,
            400 | 403 => Self::Refused,
            429 | 500..=599 => Self::Busy(retry_after_ms),
            _ => Self::Failed,
        }
    }
}

/// What the sender should do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Nothing is kept: the thread may park.
    Idle,
    /// An entry is kept but not due (idle user, backing off).
    Wait,
    /// The entry lapsed and was dropped.
    Lapsed,
    /// Touch this entry.
    Touch(Armed),
}

#[derive(Debug, Default)]
struct State {
    armed: Option<Armed>,
    last_activity_ms: i64,
    refused_until_ms: i64,
    beta_refused: bool,
}

/// The process's keepalive state.
#[derive(Debug, Default)]
pub(crate) struct CacheTouch {
    state: Mutex<State>,
}

impl CacheTouch {
    /// Whether a request with `origin` and cache `retention` asks for the
    /// keepalive now.
    pub(crate) fn wants_beta(
        &self,
        origin: Option<RequestOrigin>,
        retention: CacheRetention,
        config: &Config,
        now_ms: i64,
    ) -> bool {
        let state = self.state.lock_or_recover();
        config.enabled
            && origin == Some(RequestOrigin::MainThread)
            && retention == CacheRetention::Long
            && !state.beta_refused
            && now_ms >= state.refused_until_ms
    }

    /// A main-conversation request went out (`with_beta`: asking for the
    /// keepalive): the conversation is active; one without the beta ends
    /// the kept entry (Claude Code's `request_without_header`).
    pub(crate) fn sent(&self, origin: Option<RequestOrigin>, with_beta: bool, now_ms: i64) {
        if origin != Some(RequestOrigin::MainThread) {
            return;
        }
        let mut state = self.state.lock_or_recover();
        state.last_activity_ms = now_ms;
        if !with_beta && state.armed.take().is_some() {
            tracing::debug!("cache keepalive: stopped (a request without the beta)");
        }
    }

    /// A response arrived on `account_id` at `base_url` with the
    /// keepalive header `answer` (`None`: absent) and `request_id`. `true`
    /// when it armed an entry (the sender should wake).
    pub(crate) fn responded(
        &self,
        account_id: &str,
        base_url: &str,
        answer: Option<&str>,
        request_id: Option<&str>,
        now_ms: i64,
    ) -> bool {
        let Some(answer) = answer else {
            return false;
        };
        let mut state = self.state.lock_or_recover();
        match (answer.trim(), request_id.filter(|id| !id.is_empty())) {
            ("active", Some(request_id)) => {
                state.armed = Some(Armed {
                    request_id: request_id.to_string(),
                    account_id: account_id.to_string(),
                    base_url: base_url.trim_end_matches('/').to_string(),
                    renewed_at_ms: now_ms,
                    not_found: 0,
                    skip_until_ms: 0,
                });
                true
            }
            (answer, _) => {
                if state.armed.take().is_some() {
                    tracing::debug!(answer, "cache keepalive: stopped (response not active)");
                }
                false
            }
        }
    }

    /// The server turned a request down for the beta: no request asks for
    /// it again in this process.
    pub(crate) fn refuse_beta(&self) {
        let mut state = self.state.lock_or_recover();
        state.beta_refused = true;
        state.armed = None;
    }

    /// Whether this process stopped asking for the beta.
    pub(crate) fn beta_refused(&self) -> bool {
        self.state.lock_or_recover().beta_refused
    }

    /// What to do at `now_ms`.
    pub(crate) fn plan(&self, config: &Config, now_ms: i64) -> Plan {
        let mut state = self.state.lock_or_recover();
        let Some(armed) = state.armed.as_ref() else {
            return Plan::Idle;
        };
        // A clock that stepped backwards (negative elapsed) ends the entry
        // and the activity instead of extending them.
        let elapsed_since_renewal = now_ms.checked_sub(armed.renewed_at_ms);
        if elapsed_since_renewal.is_none_or(|elapsed| !(0..LAPSE_MS).contains(&elapsed)) {
            state.armed = None;
            return Plan::Lapsed;
        }
        let active = now_ms
            .checked_sub(state.last_activity_ms)
            .is_some_and(|elapsed| (0..=config.window_ms).contains(&elapsed));
        if !active
            || now_ms < armed.skip_until_ms
            || now_ms < state.refused_until_ms
            || !config.enabled
        {
            return Plan::Wait;
        }
        Plan::Touch(armed.clone())
    }

    /// Record how the touch of `request_id` at `now_ms` went.
    pub(crate) fn touched(
        &self,
        request_id: &str,
        outcome: TouchOutcome,
        config: &Config,
        now_ms: i64,
    ) {
        let mut state = self.state.lock_or_recover();
        let Some(armed) = state
            .armed
            .as_mut()
            .filter(|armed| armed.request_id == request_id)
        else {
            return;
        };
        match outcome {
            TouchOutcome::Renewed => {
                armed.renewed_at_ms = now_ms;
                armed.not_found = 0;
            }
            TouchOutcome::NotFound => {
                armed.not_found += 1;
                if armed.not_found >= NOT_FOUND_LIMIT {
                    state.armed = None;
                }
            }
            TouchOutcome::Refused => {
                state.armed = None;
                state.refused_until_ms = now_ms + REFUSAL_MS;
            }
            TouchOutcome::Busy(retry_after_ms) => {
                let wait = retry_after_ms
                    .filter(|wait| *wait > 0)
                    .unwrap_or_else(|| (config.interval_ms * 3 / 2).min(60_000));
                armed.skip_until_ms = now_ms + wait.min(ENTRY_LIFE_MS);
            }
            TouchOutcome::Failed => {}
        }
    }

    #[cfg(test)]
    fn armed(&self) -> Option<Armed> {
        self.state.lock_or_recover().armed.clone()
    }
}

pub(crate) mod send;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod clock_step_tests {
    use super::*;

    #[test]
    fn a_backward_clock_step_lapses_the_kept_entry() {
        let touch = CacheTouch::default();
        let config = Config {
            enabled: true,
            interval_ms: 30_000,
            window_ms: 60 * 60_000,
        };
        touch.sent(Some(RequestOrigin::MainThread), true, 1_000_000);
        assert!(touch.responded("acct", "https://x", Some("active"), Some("req"), 1_000_000));
        // Renewed by the clock at 1_000_000; the clock steps back to 500_000.
        assert_eq!(touch.plan(&config, 500_000), Plan::Lapsed);
        assert!(
            touch.armed().is_none(),
            "the entry is dropped, not extended"
        );
        assert_eq!(touch.plan(&config, 500_000), Plan::Idle);
    }

    #[test]
    fn a_backward_step_in_activity_stops_touches() {
        let touch = CacheTouch::default();
        let config = Config {
            enabled: true,
            interval_ms: 30_000,
            window_ms: 60 * 60_000,
        };
        touch.sent(Some(RequestOrigin::MainThread), true, 2_000_000);
        assert!(touch.responded("acct", "https://x", Some("active"), Some("req"), 1_900_000));
        // The entry was renewed before the step, but the conversation's last
        // activity lies in the stepped-back clock's future: that is not recent
        // activity, so no touch goes out.
        assert_eq!(touch.plan(&config, 1_950_000), Plan::Wait);
    }
}
