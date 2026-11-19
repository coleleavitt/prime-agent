//! The prompt-cache lifetime settings (Claude Code's names), read from the
//! merged document's top-level keys:
//!
//! ```json
//! { "promptCacheTtl": "1h", "subagentPromptCacheTtl": "5m" }
//! ```
//!
//! `promptCacheTtl` pins the session's own conversation, and
//! `subagentPromptCacheTtl` everything else (child agents, helper calls);
//! each is `"5m"` or `"1h"`. Unset (or any other value) leaves the lifetime
//! to the provider's policy: an hour for a subscriber's main conversation,
//! five minutes for the rest. The environment's overrides
//! (`CLAUDE_CODE_PROMPT_CACHE_TTL` and friends) win over these in the
//! provider.

use pa_types::ai::{CacheRetention, RequestOrigin};
use serde_json::Value;

/// The main conversation's lifetime key.
pub const PROMPT_CACHE_TTL_KEY: &str = "promptCacheTtl";
/// The lifetime key for child agents and helper calls.
pub const SUBAGENT_PROMPT_CACHE_TTL_KEY: &str = "subagentPromptCacheTtl";

/// The configured lifetimes (`None`: the provider's policy decides).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PromptCacheSettings {
    pub main: Option<CacheRetention>,
    pub subagent: Option<CacheRetention>,
}

fn lifetime(value: Option<&Value>) -> Option<CacheRetention> {
    match value?.as_str()?.trim() {
        "5m" => Some(CacheRetention::Short),
        "1h" => Some(CacheRetention::Long),
        _ => None,
    }
}

impl PromptCacheSettings {
    /// Resolve from the merged document's top-level `extra` keys.
    #[must_use]
    pub fn resolve(extra: &serde_json::Map<String, Value>) -> Self {
        Self {
            main: lifetime(extra.get(PROMPT_CACHE_TTL_KEY)),
            subagent: lifetime(extra.get(SUBAGENT_PROMPT_CACHE_TTL_KEY)),
        }
    }

    /// The lifetime pinned for a request with `origin`.
    #[must_use]
    pub fn for_origin(&self, origin: RequestOrigin) -> Option<CacheRetention> {
        match origin {
            RequestOrigin::MainThread => self.main,
            RequestOrigin::Subagent | RequestOrigin::Helper => self.subagent,
        }
    }
}

impl super::manager::SettingsManager {
    /// The prompt-cache lifetime settings.
    #[must_use]
    pub fn prompt_cache(&self) -> PromptCacheSettings {
        PromptCacheSettings::resolve(&self.settings().extra)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn lifetimes_resolve_per_origin_and_ignore_other_values() {
        let extra = json!({"promptCacheTtl": "1h", "subagentPromptCacheTtl": "30m"});
        let settings = PromptCacheSettings::resolve(extra.as_object().expect("an object"));
        assert_eq!(
            settings,
            PromptCacheSettings {
                main: Some(CacheRetention::Long),
                subagent: None
            }
        );
        assert_eq!(
            settings.for_origin(RequestOrigin::MainThread),
            Some(CacheRetention::Long)
        );
        assert_eq!(settings.for_origin(RequestOrigin::Helper), None);
    }
}
