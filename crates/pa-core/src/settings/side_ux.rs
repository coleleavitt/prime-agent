//! The side-model session UX switches (Claude Code's setting names where it
//! has one), read from the merged document's top-level keys:
//!
//! ```json
//! { "sessionTitlesEnabled": true, "awaySummaryEnabled": true,
//!   "promptSuggestionEnabled": false, "sideUxModel": "provider/model-id" }
//! ```
//!
//! Defaults follow Claude Code: generated session titles and the away
//! summary are on, prompt suggestions are off (Claude Code gates them behind
//! a server flag that is off by default). An environment variable wins over
//! the document (`1`/`true`/`on` enables, `0`/`false`/`off` disables):
//! [`SESSION_TITLES_ENV`], [`AWAY_SUMMARY_ENV`], [`PROMPT_SUGGESTION_ENV`].

use serde_json::Value;

use super::experimental::env_flag;

/// Generated session titles (Claude Code turns them off with
/// `CLAUDE_CODE_DISABLE_TERMINAL_TITLE`).
pub const SESSION_TITLES_KEY: &str = "sessionTitlesEnabled";
/// The away summary and its focus tracking (Claude Code's key).
pub const AWAY_SUMMARY_KEY: &str = "awaySummaryEnabled";
/// The predicted next prompt (Claude Code's key).
pub const PROMPT_SUGGESTION_KEY: &str = "promptSuggestionEnabled";
/// The tool-use label fast-model call (Claude Code's
/// `tool_use_summary_generation`, fires per tool batch): default on,
/// matching Claude Code's behavior. Turn off with
/// `toolUseLabelsEnabled: false` / `PRIME_AGENT_TOOL_USE_LABELS=0` to
/// skip the per-batch fast-model call.
pub const TOOL_USE_LABELS_KEY: &str = "toolUseLabelsEnabled";
/// `provider/model-id` for the session-title and `/rename` calls; unset
/// uses `auxiliaryModel`, then the session's own model.
pub const SIDE_UX_MODEL_KEY: &str = "sideUxModel";

/// Turns generated session titles on or off.
pub const SESSION_TITLES_ENV: &str = "PRIME_AGENT_SESSION_TITLES";
/// Turns the away summary on or off (Claude Code's
/// `CLAUDE_CODE_ENABLE_AWAY_SUMMARY`).
pub const AWAY_SUMMARY_ENV: &str = "PRIME_AGENT_ENABLE_AWAY_SUMMARY";
/// Turns prompt suggestions on or off (Claude Code's
/// `CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION`).
pub const PROMPT_SUGGESTION_ENV: &str = "PRIME_AGENT_ENABLE_PROMPT_SUGGESTION";
/// Turns per-batch tool-use labels on or off.
pub const TOOL_USE_LABELS_ENV: &str = "PRIME_AGENT_TOOL_USE_LABELS";

/// The resolved switches.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent on/off switches, one per side-model UX behavior"
)]
pub struct SideUxSettings {
    pub session_titles: bool,
    pub away_summary: bool,
    pub prompt_suggestions: bool,
    /// The tool-use label fast-model call fires after each tool batch.
    pub tool_use_labels: bool,
    /// `provider/model-id` the title and name calls use.
    pub model: Option<String>,
}

impl Default for SideUxSettings {
    fn default() -> Self {
        Self {
            // Opt-in (off by default): generating a title continues on the
            // session's own model when no sideUxModel/auxiliaryModel is set,
            // so leaving it on adds a model call to every new session's first
            // prompt. Enable with `sessionTitlesEnabled` / PRIME_AGENT_SESSION_TITLES.
            session_titles: false,
            away_summary: true,
            prompt_suggestions: false,
            tool_use_labels: true,
            model: None,
        }
    }
}

impl SideUxSettings {
    /// Resolve from the merged document's top-level `extra` keys and the
    /// environment (`env` looks a variable up; production passes
    /// `std::env::var`). A value of the wrong type reads as unset.
    #[must_use]
    pub fn resolve(
        extra: &serde_json::Map<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let flag = |key: &str, env_name: &str, default: bool| {
            env_flag(env(env_name).as_deref())
                .or_else(|| extra.get(key).and_then(Value::as_bool))
                .unwrap_or(default)
        };
        Self {
            session_titles: flag(
                SESSION_TITLES_KEY,
                SESSION_TITLES_ENV,
                defaults.session_titles,
            ),
            away_summary: flag(AWAY_SUMMARY_KEY, AWAY_SUMMARY_ENV, defaults.away_summary),
            prompt_suggestions: flag(
                PROMPT_SUGGESTION_KEY,
                PROMPT_SUGGESTION_ENV,
                defaults.prompt_suggestions,
            ),
            tool_use_labels: flag(
                TOOL_USE_LABELS_KEY,
                TOOL_USE_LABELS_ENV,
                defaults.tool_use_labels,
            ),
            model: extra
                .get(SIDE_UX_MODEL_KEY)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|selector| !selector.is_empty())
                .map(str::to_string),
        }
    }
}

impl super::manager::SettingsManager {
    /// The side-model UX switches, with the process environment's overrides.
    #[must_use]
    pub fn side_ux(&self) -> SideUxSettings {
        SideUxSettings::resolve(&self.settings().extra, &|name| std::env::var(name).ok())
    }

    /// The selector the session-title and `/rename` calls use:
    /// `sideUxModel`, else `auxiliaryModel`; `None` uses the session model.
    #[must_use]
    pub fn side_ux_model(&self) -> Option<String> {
        self.side_ux().model.or_else(|| {
            self.get_auxiliary_model()
                .map(|selector| selector.trim().to_string())
                .filter(|selector| !selector.is_empty())
        })
    }
}
