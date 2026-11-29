//! Model helpers: cost calculation over the shared model types.

use pa_types::JsNumber;
pub use pa_types::ai::thinking_levels::{
    EXTENDED_THINKING_LEVELS,
    SUPPORTED_THINKING_LEVELS,
    clamp_thinking_level,
    get_supported_thinking_levels,
    models_are_equal,
    supports_thinking,
    thinking_level_from_str,
};

use crate::types::{Model, Usage, UsageCost};

#[derive(Debug, Clone, Default)]
pub struct CostOverrides {
    pub cache_write: Option<f64>,
}

/// Compute and write the cost breakdown in place on `usage.cost`.
pub fn calculate_cost(model: &Model, usage: &mut Usage, overrides: Option<&CostOverrides>) {
    usage.cost = calculate_cost_values(model, usage, overrides);
}

#[must_use]
pub fn calculate_cost_values(
    model: &Model,
    usage: &Usage,
    overrides: Option<&CostOverrides>,
) -> UsageCost {
    let cache_write_cost = overrides
        .and_then(|overrides| overrides.cache_write)
        .unwrap_or_else(|| model.cost.cache_write.as_f64());
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts sit far below f64's 2^53 exact-integer range; the cost math is f64 by design"
    )]
    let input = (model.cost.input.as_f64() / 1_000_000.0) * usage.input as f64;
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts sit far below f64's 2^53 exact-integer range; the cost math is f64 by design"
    )]
    let output = (model.cost.output.as_f64() / 1_000_000.0) * usage.output as f64;
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts sit far below f64's 2^53 exact-integer range; the cost math is f64 by design"
    )]
    let cache_read = (model.cost.cache_read.as_f64() / 1_000_000.0) * usage.cache_read as f64;
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts sit far below f64's 2^53 exact-integer range; the cost math is f64 by design"
    )]
    let cache_write = (cache_write_cost / 1_000_000.0) * usage.cache_write as f64;
    UsageCost {
        input: JsNumber::from(input),
        output: JsNumber::from(output),
        cache_read: JsNumber::from(cache_read),
        cache_write: JsNumber::from(cache_write),
        total: JsNumber::from(input + output + cache_read + cache_write),
    }
}
