//! Thinking-level semantics over the shared [`Model`] type: which levels a model supports, how a
//! requested level clamps, and the wire vocabulary. Pure functions over `pa-types` data, so every
//! crate that holds a `Model` gets them without depending on `pa-ai`.

use crate::ai::{Model, ModelThinkingLevel};

/// The full thinking-level ladder, weakest to strongest (TS `EXTENDED_THINKING_LEVELS`).
pub const EXTENDED_THINKING_LEVELS: [ModelThinkingLevel; 7] = [
    ModelThinkingLevel::Off,
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::Xhigh,
    ModelThinkingLevel::Max,
];

pub const SUPPORTED_THINKING_LEVELS: [ModelThinkingLevel; 7] = EXTENDED_THINKING_LEVELS;

/// Ordinal position of a level within [`EXTENDED_THINKING_LEVELS`].
///
/// # Panics
///
/// Panics if `level` is not one of the variants listed in [`EXTENDED_THINKING_LEVELS`].
#[must_use]
pub fn thinking_level_index(level: ModelThinkingLevel) -> usize {
    EXTENDED_THINKING_LEVELS
        .iter()
        .position(|candidate| *candidate == level)
        .expect("thinking level is always in EXTENDED_THINKING_LEVELS")
}

/// Whether the model has a thinking surface at all (TS `supportsThinking`): the coarse `reasoning`
/// flag, or a thinking-level map with at least one wired level (the live catalog ships `reasoning:
/// false` models with an addressable `xhigh`). An all-null map is the "keep reasoning output, send
/// no unverified controls" encoding, not a capability claim.
#[must_use]
pub fn supports_thinking(model: &Model) -> bool {
    model.reasoning
        || model
            .thinking_level_map
            .as_ref()
            .is_some_and(|map| map.values().any(Option::is_some))
}

/// Thinking levels the model supports: "off" only for a model without a
/// thinking surface; otherwise every level that is not explicitly mapped to
/// null. `xhigh`/`max` additionally require an explicit mapping.
#[must_use]
pub fn get_supported_thinking_levels(model: &Model) -> Vec<ModelThinkingLevel> {
    if !supports_thinking(model) {
        return vec![ModelThinkingLevel::Off];
    }
    EXTENDED_THINKING_LEVELS
        .iter()
        .copied()
        .filter(|level| {
            let mapped = model
                .thinking_level_map
                .as_ref()
                .and_then(|map| map.get(level));
            match mapped {
                None => !matches!(level, ModelThinkingLevel::Xhigh | ModelThinkingLevel::Max),
                Some(None) => false,
                Some(Some(_)) => true,
            }
        })
        .collect()
}

/// Clamp a requested thinking level to what the model supports, preferring the
/// nearest higher level then the nearest lower one.
#[must_use]
pub fn clamp_thinking_level(model: &Model, level: ModelThinkingLevel) -> ModelThinkingLevel {
    let available = get_supported_thinking_levels(model);
    if available.contains(&level) {
        return level;
    }
    let requested_index = thinking_level_index(level);
    for candidate in EXTENDED_THINKING_LEVELS.iter().skip(requested_index) {
        if available.contains(candidate) {
            return *candidate;
        }
    }
    for candidate in EXTENDED_THINKING_LEVELS[..requested_index].iter().rev() {
        if available.contains(candidate) {
            return *candidate;
        }
    }
    available
        .first()
        .copied()
        .unwrap_or(ModelThinkingLevel::Off)
}

/// The weakest reasoning a request may send: `None` (the provider default)
/// when the model can run with thinking off, else its lowest supported level.
/// Toggle-based routes read omitted reasoning as "thinking off", which
/// mandatory-thinking models reject.
#[must_use]
pub fn minimum_reasoning(model: &Model) -> Option<ModelThinkingLevel> {
    let minimum = clamp_thinking_level(model, ModelThinkingLevel::Off);
    (minimum != ModelThinkingLevel::Off).then_some(minimum)
}

/// Identity compare (`modelsAreEqual`): provider plus id.
#[must_use]
pub fn models_are_equal(a: Option<&Model>, b: Option<&Model>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.id == b.id && a.provider == b.provider,
        _ => false,
    }
}

/// Parse a thinking level from its wire name ("off", "minimal", ...).
#[must_use]
pub fn thinking_level_from_str(name: &str) -> Option<ModelThinkingLevel> {
    EXTENDED_THINKING_LEVELS
        .iter()
        .find(|level| level.wire_name() == name)
        .copied()
}
