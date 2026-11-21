//! The bash edit diff's switch (Claude Code's `bashEditDiffEnabled`): a
//! per-file diff of what each `bash()` command changed in the working tree,
//! shown to the user (`docs/design-bash-edit-diffs.md`).
//!
//! ```json
//! { "bashEditDiffEnabled": false }
//! ```
//!
//! `PRIME_AGENT_BASH_EDIT_DIFF`, then Claude Code's
//! `CLAUDE_CODE_BASH_EDIT_DIFF`, win over the setting (`1`/`true`/`on` or
//! `0`/`false`/`off`); the setting falls back to Claude Code's own when
//! `claudeCodeSettings` is on. With no explicit choice the kernel decides
//! per command from the permission mode
//! ([`crate::kernel::shared::bash_edit_diff_enabled`]).

use serde_json::Value;

/// The setting's key (Claude Code's name).
pub const BASH_EDIT_DIFF_KEY: &str = "bashEditDiffEnabled";
/// The environment switch, read first.
pub const BASH_EDIT_DIFF_ENV: &str = "PRIME_AGENT_BASH_EDIT_DIFF";
/// Claude Code's environment switch, read after [`BASH_EDIT_DIFF_ENV`].
pub const CLAUDE_CODE_BASH_EDIT_DIFF_ENV: &str = "CLAUDE_CODE_BASH_EDIT_DIFF";

/// An on/off value: a boolean, or a string spelling one.
#[must_use]
pub fn switch_value(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(on) => Some(*on),
        Value::String(text) => parse_switch(text),
        _ => None,
    }
}

fn parse_switch(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The explicit choice: the environment's (through `env`), else the
/// setting's; `None` leaves it to the permission mode.
#[must_use]
pub fn resolve(setting: Option<bool>, env: impl Fn(&str) -> Option<String>) -> Option<bool> {
    [BASH_EDIT_DIFF_ENV, CLAUDE_CODE_BASH_EDIT_DIFF_ENV]
        .into_iter()
        .find_map(|name| env(name).as_deref().and_then(parse_switch))
        .or(setting)
}

impl super::manager::SettingsManager {
    /// `bashEditDiffEnabled` from this agent's settings, else from Claude
    /// Code's (when its settings are read).
    #[must_use]
    pub fn bash_edit_diff_setting(&self) -> Option<bool> {
        self.settings()
            .extra
            .get(BASH_EDIT_DIFF_KEY)
            .and_then(switch_value)
            .or_else(|| self.claude_bash_edit_diff())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_wins_over_the_setting_in_order() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_string())
            }
        };
        assert_eq!(resolve(Some(true), env(&[])), Some(true));
        assert_eq!(resolve(None, env(&[])), None);
        assert_eq!(
            resolve(Some(true), env(&[(CLAUDE_CODE_BASH_EDIT_DIFF_ENV, "0")])),
            Some(false)
        );
        assert_eq!(
            resolve(
                Some(false),
                env(&[
                    (BASH_EDIT_DIFF_ENV, "on"),
                    (CLAUDE_CODE_BASH_EDIT_DIFF_ENV, "0")
                ])
            ),
            Some(true)
        );
        // An unreadable value is no choice.
        assert_eq!(
            resolve(Some(false), env(&[(BASH_EDIT_DIFF_ENV, "maybe")])),
            Some(false)
        );
    }
}
