//! Shared simple-stream option assembly.

use crate::types::{
    Model,
    ModelThinkingLevel,
    SimpleStreamOptions,
    StreamOptions,
    ThinkingBudgets,
};

/// The default ceiling on requested output tokens (TS
/// `DEFAULT_MAX_OUTPUT_TOKENS`): most catalog models advertise a far larger
/// `maxTokens` than a turn needs, so requests are capped unless the value
/// was configured explicitly.
pub const REQUEST_MAX_TOKENS_CAP: u64 = 32_000;

/// The smallest output budget a request may keep after clamping (TS `adjustMaxTokensForThinking`:
/// `minOutputTokens`).
pub const MIN_OUTPUT_TOKENS: u64 = 1_024;

/// The default per-request output budget for a model (TS `resolveMaxTokens`):
/// an explicitly configured `maxTokens` passes through unchanged; a catalog
/// value is capped at [`REQUEST_MAX_TOKENS_CAP`]; `None` when the model
/// declares no max output (providers that default server-side).
#[must_use]
pub fn default_request_max_tokens(model: &Model) -> Option<u64> {
    if model.max_tokens == 0 {
        return None;
    }
    if model.max_tokens_explicit {
        return Some(model.max_tokens);
    }
    Some(model.max_tokens.min(REQUEST_MAX_TOKENS_CAP))
}

pub fn build_base_options(
    model: &Model,
    options: Option<&SimpleStreamOptions>,
    api_key: Option<&str>,
) -> StreamOptions {
    let base = options
        .map(|options| options.base.clone())
        .unwrap_or_default();
    StreamOptions {
        temperature: base.temperature,
        max_tokens: match base.max_tokens {
            Some(tokens) => Some(tokens),
            None => default_request_max_tokens(model),
        },
        signal: base.signal,
        api_key: Some(
            api_key
                .map(std::string::ToString::to_string)
                .unwrap_or_default(),
        )
        .filter(|key| !key.is_empty())
        .or(base.api_key),
        transport: base.transport,
        service_tier: base.service_tier,
        cache_retention: base.cache_retention,
        origin: base.origin,
        session_id: base.session_id,
        on_payload: base.on_payload,
        on_response: base.on_response,
        on_event: base.on_event,
        headers: base.headers,
        timeout_ms: base.timeout_ms,
        stream_stall_timeout_ms: base.stream_stall_timeout_ms,
        metadata: base.metadata,
    }
}

/// Clamp `xhigh`/`max` to `high` (mirrors `clampReasoning`).
pub fn clamp_reasoning(effort: ModelThinkingLevel) -> ModelThinkingLevel {
    match effort {
        ModelThinkingLevel::Xhigh | ModelThinkingLevel::Max => ModelThinkingLevel::High,
        other => other,
    }
}

/// Budget-based thinking token adjustment (mirrors `adjustMaxTokensForThinking`).
///
/// Returns an error mirroring the TS throw when there is not enough room for thinking tokens plus
/// the response.
pub fn adjust_max_tokens_for_thinking(
    base_max_tokens: u64,
    model_max_tokens: u64,
    reasoning_level: ModelThinkingLevel,
    custom_budgets: Option<&ThinkingBudgets>,
) -> Result<(u64, u64), String> {
    let default_budgets = ThinkingBudgets {
        minimal: Some(1024),
        low: Some(2048),
        medium: Some(8192),
        high: Some(16384),
    };
    let budgets = match custom_budgets {
        Some(custom) => ThinkingBudgets {
            minimal: custom.minimal.or(default_budgets.minimal),
            low: custom.low.or(default_budgets.low),
            medium: custom.medium.or(default_budgets.medium),
            high: custom.high.or(default_budgets.high),
        },
        None => default_budgets,
    };
    let min_output_tokens = MIN_OUTPUT_TOKENS;
    let min_thinking_tokens = 1024u64;
    let level = clamp_reasoning(reasoning_level);
    let level_budget = match level {
        ModelThinkingLevel::Minimal => budgets.minimal,
        ModelThinkingLevel::Low => budgets.low,
        ModelThinkingLevel::Medium => budgets.medium,
        ModelThinkingLevel::High | ModelThinkingLevel::Xhigh | ModelThinkingLevel::Max => {
            budgets.high
        }
        ModelThinkingLevel::Off => None,
    }
    .unwrap_or(min_thinking_tokens);
    let mut thinking_budget = level_budget.max(min_thinking_tokens);
    // Saturating: an explicitly configured `maxTokens` may be any nonzero
    // u64, so the base + budget sum can reach the integer ceiling before
    // the model-max clamp ever runs.
    let max_tokens = base_max_tokens
        .saturating_add(thinking_budget)
        .min(model_max_tokens);
    if max_tokens <= min_thinking_tokens {
        return Err(
            "Budget-based thinking requires at least 1024 thinking tokens plus room for the response"
                .to_string(),
        );
    }
    if max_tokens <= thinking_budget {
        thinking_budget = (max_tokens.saturating_sub(min_output_tokens)).max(min_thinking_tokens);
    }
    Ok((max_tokens, thinking_budget))
}

/// The `max_tokens` the provider will actually send for a request against `model` with this
/// reasoning level: budget-folding providers (Anthropic and Bedrock models without adaptive
/// thinking) add the level's thinking budget on top of the base per-request budget, capped at the
/// model's declared max output ([`adjust_max_tokens_for_thinking`]); every other provider sends the
/// base budget itself. Compaction thresholds must reserve this effective budget, or a request can
/// claim `input + max_tokens > contextWindow` while the trigger still says "not due".
#[must_use]
pub fn effective_request_max_tokens(model: &Model, reasoning: ModelThinkingLevel) -> u64 {
    let base = default_request_max_tokens(model).unwrap_or(0);
    if matches!(reasoning, ModelThinkingLevel::Off) || base == 0 {
        return base;
    }
    let budget_folds = match model.api.as_str() {
        "anthropic" => !crate::providers::anthropic::supports_adaptive_thinking(&model.id),
        // The Bedrock fold runs only on Claude models without adaptive thinking
        // (`streamSimpleBedrock`'s own gate).
        "bedrock" => {
            crate::providers::bedrock::is_anthropic_claude_model(model)
                && !crate::providers::bedrock::supports_adaptive_thinking(
                    &model.id,
                    Some(&model.name),
                )
        }
        _ => false,
    };
    if !budget_folds {
        return base;
    }
    match adjust_max_tokens_for_thinking(base, model.max_tokens, reasoning, None) {
        Ok((max_tokens, _thinking_budget)) => max_tokens.max(base),
        Err(_) => base,
    }
}
