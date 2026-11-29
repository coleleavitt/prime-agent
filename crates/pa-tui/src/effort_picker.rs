//! The `/effort` command dispatch: the session's thinking levels and their
//! descriptions, opened in the shared [`ChoicePicker`] or applied directly.

use crate::choice_picker::ChoicePicker;

/// The reasoning-level descriptions the TS selector lists under each level.
#[must_use]
pub fn level_description(level: &str) -> &'static str {
    match level {
        "off" => "No reasoning",
        "minimal" => "Very brief reasoning",
        "low" => "Light reasoning",
        "medium" => "Moderate reasoning",
        "high" => "Deep reasoning",
        "xhigh" => "Very deep reasoning",
        "max" => "Maximum reasoning",
        _ => "",
    }
}

/// The outcome of dispatching `/effort [level]`.
#[derive(Debug)]
pub(crate) enum EffortCommandOutcome {
    /// Open the picker over the session's levels.
    Open(ChoicePicker),
    /// The model cannot think: the TS status note.
    Unsupported,
    /// The requested level is not one of the model's: the TS error.
    Unknown {
        requested: String,
        levels: Vec<String>,
    },
    /// The requested level is valid: apply it directly.
    Apply { level: String },
}

/// Dispatch `/effort [level]`: `levels` are the session's available
/// thinking levels (empty when the model cannot think), `current` is the
/// session's active level.
pub(crate) fn effort_command(
    levels: &[String],
    current: Option<&str>,
    arg: &str,
) -> EffortCommandOutcome {
    if levels.is_empty() {
        return EffortCommandOutcome::Unsupported;
    }
    let requested = arg.trim().to_lowercase();
    if requested.is_empty() {
        return EffortCommandOutcome::Open(ChoicePicker::effort(levels, current));
    }
    if !levels.iter().any(|level| level == &requested) {
        return EffortCommandOutcome::Unknown {
            requested,
            levels: levels.to_vec(),
        };
    }
    EffortCommandOutcome::Apply { level: requested }
}

/// `/effort ultracode [on|off|status]` (Claude Code's standing ultracode
/// mode) is the session's `/ultracode` command, not a thinking level: the
/// session command it forwards as, or `None` for any other argument.
#[must_use]
pub(crate) fn ultracode_session_command(arg: &str) -> Option<String> {
    let mut words = arg.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("ultracode") {
        return None;
    }
    let rest = words.collect::<Vec<_>>().join(" ");
    Some(if rest.is_empty() {
        "/ultracode".to_string()
    } else {
        format!("/ultracode {rest}")
    })
}
