//! The `rules` settings key (`settings.json`, user then project layered by
//! `pa_core::settings`), with environment overrides:
//!
//! ```json
//! "rules": {
//!   "promoteAfterHits": 5,         // a draft with this many hits and no override is enforced (0: never)
//!   "retireOverrideShare": 0.3,    // overrides above this share of matches retire a rule
//!   "retireMinMatches": 5,         // ... once it has matched (hits + overrides) this often (0: never)
//!   "encyclopedia": true,          // surface the rules of files a cell touches
//!   "encyclopediaPerSession": 12,  // at most this many rules surfaced per session
//!   "flowBudgetSecs": 120          // `rules check`: codeflow time per rule with `flow:`
//! }
//! ```
//!
//! Environment: `PRIME_AGENT_RULES_PROMOTE_AFTER_HITS`,
//! `PRIME_AGENT_RULES_RETIRE_OVERRIDE_SHARE`,
//! `PRIME_AGENT_RULES_RETIRE_MIN_MATCHES`, `PRIME_AGENT_RULES_ENCYCLOPEDIA`
//! (`0` turns it off), `PRIME_AGENT_RULES_ENCYCLOPEDIA_PER_SESSION`,
//! `PRIME_AGENT_RULES_FLOW_BUDGET_SECS`.

use std::path::Path;

use serde_json::Value;

pub(crate) const PROMOTE_AFTER_HITS_ENV: &str = "PRIME_AGENT_RULES_PROMOTE_AFTER_HITS";
pub(crate) const RETIRE_OVERRIDE_SHARE_ENV: &str = "PRIME_AGENT_RULES_RETIRE_OVERRIDE_SHARE";
pub(crate) const RETIRE_MIN_MATCHES_ENV: &str = "PRIME_AGENT_RULES_RETIRE_MIN_MATCHES";
pub(crate) const ENCYCLOPEDIA_ENV: &str = "PRIME_AGENT_RULES_ENCYCLOPEDIA";
pub(crate) const ENCYCLOPEDIA_PER_SESSION_ENV: &str = "PRIME_AGENT_RULES_ENCYCLOPEDIA_PER_SESSION";
pub(crate) const FLOW_BUDGET_SECS_ENV: &str = "PRIME_AGENT_RULES_FLOW_BUDGET_SECS";

/// The rules feature's settings.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RulesSettings {
    pub(crate) promote_after_hits: u64,
    pub(crate) retire_override_share: f64,
    pub(crate) retire_min_matches: u64,
    pub(crate) encyclopedia: bool,
    pub(crate) encyclopedia_per_session: usize,
    pub(crate) flow_budget_secs: u64,
}

impl Default for RulesSettings {
    fn default() -> Self {
        Self {
            promote_after_hits: 5,
            retire_override_share: 0.3,
            retire_min_matches: 5,
            encyclopedia: true,
            encyclopedia_per_session: 12,
            flow_budget_secs: 120,
        }
    }
}

impl RulesSettings {
    /// The settings of `cwd` under `agent_dir`, with the process
    /// environment's overrides. Reads files: call it off the async runtime.
    pub(crate) fn load(cwd: &Path, agent_dir: &Path) -> Self {
        let settings = pa_core::settings::SettingsManager::create(cwd, agent_dir);
        Self::from_parts(settings.settings().extra.get("rules"), &|name| {
            std::env::var(name).ok()
        })
    }

    /// Compose the settings from the `rules` value and an environment
    /// lookup; a malformed value keeps the default.
    pub(crate) fn from_parts(rules: Option<&Value>, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        let field = |key: &str| rules.and_then(|rules| rules.get(key));
        let env_count = |name: &str| env(name).and_then(|value| value.trim().parse::<u64>().ok());
        let env_share = |name: &str| {
            env(name)
                // pa: allow-rule pa-float-parse-js-parity -- a new setting's override; no TS product read it
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|share| share.is_finite())
        };
        let share = env_share(RETIRE_OVERRIDE_SHARE_ENV)
            .or_else(|| field("retireOverrideShare").and_then(Value::as_f64))
            .filter(|share| (0.0..=1.0).contains(share))
            .unwrap_or(defaults.retire_override_share);
        let encyclopedia = match env(ENCYCLOPEDIA_ENV) {
            Some(value) => !matches!(value.trim(), "0" | "false" | "off" | ""),
            None => field("encyclopedia")
                .and_then(Value::as_bool)
                .unwrap_or(defaults.encyclopedia),
        };
        Self {
            promote_after_hits: env_count(PROMOTE_AFTER_HITS_ENV)
                .or_else(|| field("promoteAfterHits").and_then(Value::as_u64))
                .unwrap_or(defaults.promote_after_hits),
            retire_override_share: share,
            retire_min_matches: env_count(RETIRE_MIN_MATCHES_ENV)
                .or_else(|| field("retireMinMatches").and_then(Value::as_u64))
                .unwrap_or(defaults.retire_min_matches),
            encyclopedia,
            encyclopedia_per_session: env_count(ENCYCLOPEDIA_PER_SESSION_ENV)
                .or_else(|| field("encyclopediaPerSession").and_then(Value::as_u64))
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(defaults.encyclopedia_per_session),
            flow_budget_secs: env_count(FLOW_BUDGET_SECS_ENV)
                .or_else(|| field("flowBudgetSecs").and_then(Value::as_u64))
                .unwrap_or(defaults.flow_budget_secs),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_environment_wins_over_the_settings_key_over_the_defaults() {
        let value =
            json!({"promoteAfterHits": 3, "retireOverrideShare": 0.5, "encyclopedia": false});
        let env = |name: &str| match name {
            PROMOTE_AFTER_HITS_ENV => Some("8".to_string()),
            RETIRE_MIN_MATCHES_ENV => Some("not a number".to_string()),
            _ => None,
        };
        assert_eq!(
            RulesSettings::from_parts(Some(&value), &env),
            RulesSettings {
                promote_after_hits: 8,
                retire_override_share: 0.5,
                retire_min_matches: 5,
                encyclopedia: false,
                encyclopedia_per_session: 12,
                flow_budget_secs: 120,
            }
        );
        assert_eq!(
            RulesSettings::from_parts(Some(&json!({"retireOverrideShare": 7})), &|_| None)
                .retire_override_share,
            0.3
        );
    }
}
