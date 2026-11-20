//! Provider APIs and model registry for Prime Agent.
//!
//! The wire/domain types live in `pa-types` (the only dependency, one-way) and are re-exported
//! from [`types`]; per-provider internals are `pub(crate)`.
//!
//! Wire-shape enums mirror the TS tagged unions 1:1, so `large_enum_variant` and
//! `result_large_err` are allowed crate-wide rather than boxing payloads.
#![expect(
    clippy::result_large_err,
    reason = "wire-shape enums mirror the TS tagged unions 1:1, so error payloads ride inline instead of boxed"
)]

pub mod catalog_invariants;
pub mod conversation_cache;
pub mod env_api_keys;
pub mod models;
pub mod models_generated;
pub mod oauth;
pub mod registry;
pub mod request_hooks;
pub mod types;

mod event_stream;
mod providers;
mod stream;

#[cfg(test)]
mod test_mock_http;

pub use event_stream::{AssistantMessageEventExt, AssistantMessageEventStream};
pub use providers::faux;

/// Codex WebSocket session debugging and cleanup surface (TS
/// `getOpenAICodexWebSocketDebugStats` and its reset/close siblings).
pub mod codex_debug {
    pub use crate::providers::openai_codex_responses::session::{
        WebSocketDebugStats,
        close_websocket_sessions,
        get_debug_stats as get_websocket_debug_stats,
        reset_debug_stats as reset_websocket_debug_stats,
    };
}
pub use providers::simple_options::{default_request_max_tokens, effective_request_max_tokens};
pub use registry::{Provider, ProviderRegistry};
pub use stream::{complete, complete_simple, stream, stream_simple};

// Cross-crate surface consumed by the agent layer (pa-ai owned).
pub mod utils {
    //! Overflow detection, stream-failure classification, JSON repair
    //! parsing, structured diagnostics, the structured logger, and the
    //! caller-facing TLS client builder. SSE decoding, request plumbing, and
    //! hashing are crate-internal.
    pub use crate::utils_inner::{diagnostics, json_parse, log, overflow, stream_failure, tls};
}
mod utils_inner;

pub use utils::json_parse::{
    StreamingJsonAccumulator,
    parse_json_with_repair,
    parse_partial_json,
    parse_streaming_json,
};
pub use utils::overflow::is_context_overflow;
pub use utils::stream_failure::{
    ProviderError,
    StreamFailureError,
    StreamFailureInfo,
    StreamFailureKind,
    classify_stream_failure,
    format_stream_failure_message,
    stream_failure_from_stop_reason,
};
mod cache_pricing;
pub use cache_pricing::{
    AnthropicCacheCreationUsage,
    get_anthropic_cache_costs,
    get_anthropic_cache_write_cost,
    has_standard_anthropic_cache_pricing,
};
