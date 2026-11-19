//! AI surface types for providers.
//!
//! The wire/domain types live in [`pa_types::ai`] and are re-exported here for provider code; this
//! module adds the provider-internal option structs and hooks that never cross the wire.

pub use pa_types::JsNumber;
pub use pa_types::ai::{
    AnthropicMessagesCompat,
    Api,
    AssistantContentBlock as AssistantContent,
    AssistantMessage,
    AssistantMessageDiagnostic,
    AssistantMessageEvent,
    CacheControlFormat,
    CacheRetention,
    CompatKind,
    Context,
    DataCollection,
    DiagnosticCode,
    DiagnosticErrorInfo,
    DoneStopReason,
    ErrorStopReason,
    ImageContent,
    KnownApi,
    KnownProvider,
    MaxTokensField,
    Message,
    Model,
    ModelCompat,
    ModelCost,
    ModelInput,
    ModelThinkingLevel,
    NumOrString,
    OpenAiCompletionsCompat,
    OpenAiResponsesCompat,
    OpenRouterMaxPrice,
    OpenRouterRouting,
    OpenRouterSort,
    OpenRouterThreshold,
    Provider,
    ProviderResponse,
    RequestOrigin,
    ServiceTier,
    StopReason,
    TextContent,
    TextSignaturePhase,
    TextSignatureV1,
    ThinkingBudgets,
    ThinkingContent,
    ThinkingFormat,
    ThinkingLevel,
    ThinkingLevelMap,
    Tool,
    ToolCall,
    ToolResultMessage,
    Transport,
    Usage,
    UsageCost,
    UserContent as UserMessageContent,
    UserContentBlock as UserOrToolContent,
    UserMessage,
};
use tokio_util::sync::CancellationToken;

/// JSON tool parameter schema. In the TS reference this is a `TypeBox` schema;
/// here it is stored as the raw JSON value.
pub type JsonSchema = serde_json::Value;

/// Provider payload view of one user/tool-result content block.
///
/// Most provider conversions map a block to either a text part or an image part. Un-modeled blocks
/// ([`UserOrToolContent::Raw`]: a missing `type` tag or an unknown kind) never reach the prompt as
/// structured parts - a bare text block maps to [`UserBlockPayload::Text`], a bare image block to
/// [`UserBlockPayload::Image`], and anything else to [`UserBlockPayload::Opaque`] (its JSON, as
/// text) so no content is silently dropped from a request.
#[derive(Debug, Clone, PartialEq)]
pub enum UserBlockPayload<'a> {
    Text(&'a str),
    Image { data: &'a str, mime_type: &'a str },
    Opaque(String),
}

#[must_use]
pub fn user_block_payload(block: &UserOrToolContent) -> UserBlockPayload<'_> {
    if let Some(text) = block.text() {
        return UserBlockPayload::Text(text);
    }
    if let Some((data, mime_type)) = block.image() {
        return UserBlockPayload::Image { data, mime_type };
    }
    // Un-modeled without recognized text/image fields: pass the block JSON through as text so a
    // resumed conversation never silently loses content.
    let json = match serde_json::to_value(block) {
        Ok(value) => value.to_string(),
        Err(error) => format!("{{\"serialize_error\": {error:?}}}"),
    };
    UserBlockPayload::Opaque(json)
}

/// Hook invoked with the outbound provider payload before sending. Return None to keep the payload
/// unchanged.
pub type OnPayloadHook =
    std::sync::Arc<dyn Fn(serde_json::Value, &Model) -> Option<serde_json::Value> + Send + Sync>;

/// Hook invoked after the HTTP response is received and before the body is read.
pub type OnResponseHook = std::sync::Arc<dyn Fn(ProviderResponse, &Model) + Send + Sync>;

/// Hook invoked with each parsed event of a streamed response, in order, as the provider reads it
/// (after any request hooks rewrote it). It observes the raw wire shape, including content blocks
/// the provider does not model (a server tool's use and result blocks).
pub type OnEventHook = std::sync::Arc<dyn Fn(&serde_json::Value, &Model) + Send + Sync>;

/// Options shared by all providers.
#[derive(Clone, Default)]
pub struct StreamOptions {
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub signal: Option<CancellationToken>,
    pub api_key: Option<String>,
    pub transport: Option<Transport>,
    pub service_tier: Option<ServiceTier>,
    pub cache_retention: Option<CacheRetention>,
    /// What the request is for (`None`: unknown, read as a helper call by
    /// the prompt-cache policy).
    pub origin: Option<pa_types::ai::RequestOrigin>,
    pub session_id: Option<String>,
    pub on_payload: Option<OnPayloadHook>,
    pub on_response: Option<OnResponseHook>,
    /// Observes every parsed response event (`anthropic-messages` only; the other providers
    /// ignore it).
    pub on_event: Option<OnEventHook>,
    pub headers: Option<std::collections::HashMap<String, String>>,
    pub timeout_ms: Option<u64>,
    /// Per-read silence budget on the response body in ms (upstream `streamStallTimeoutMs`):
    /// a stream that sends nothing for this long fails as a retryable stream failure instead of
    /// hanging. `Some(0)` disables it; `None` falls back to `PRIME_AGENT_STREAM_STALL_TIMEOUT_MS`
    /// and then the 300 000 ms default.
    pub stream_stall_timeout_ms: Option<u64>,
    pub metadata: Option<std::collections::HashMap<String, serde_json::Value>>,
}

impl std::fmt::Debug for StreamOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamOptions")
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("signal", &self.signal.is_some())
            .field("api_key", &self.api_key.as_ref().map(|_| "<set>"))
            .field("transport", &self.transport)
            .field("service_tier", &self.service_tier)
            .field("cache_retention", &self.cache_retention)
            .field("origin", &self.origin)
            .field("session_id", &self.session_id)
            .field("on_payload", &self.on_payload.is_some())
            .field("on_response", &self.on_response.is_some())
            .field("on_event", &self.on_event.is_some())
            .field("headers", &self.headers)
            .field("timeout_ms", &self.timeout_ms)
            .field("stream_stall_timeout_ms", &self.stream_stall_timeout_ms)
            .field("metadata", &self.metadata)
            .finish()
    }
}

/// Unified options with reasoning passed to `stream_simple()`/`complete_simple()`.
#[derive(Clone, Default, Debug)]
pub struct SimpleStreamOptions {
    pub base: StreamOptions,
    /// Explicit model reasoning selection. Omit to preserve the provider default.
    pub reasoning: Option<ModelThinkingLevel>,
    pub thinking_budgets: Option<ThinkingBudgets>,
    /// The request's tool choice (TS `SimpleStreamOptions.toolChoice`):
    /// the `OpenAI` Chat Completions adapter sends it as `tool_choice`; the
    /// other adapters ignore it. `None` keeps the provider default.
    pub tool_choice: Option<pa_types::ai::RequestToolChoice>,
}

impl SimpleStreamOptions {
    #[must_use]
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            reasoning: None,
            thinking_budgets: None,
            tool_choice: None,
        }
    }
}

/// Provider-side helpers over [`Model`] (the TS `Model` methods live with the type definition; here
/// they are an extension trait because `Model` itself is owned by `pa-types`).
pub trait ModelExt {
    /// Parsed compat overrides for this model, when present.
    fn compat_kind(&self) -> Option<CompatKind>;
    /// Value mapped for a thinking level (provider-specific string); the outer Option is None when
    /// the map is absent, the inner when the level is unsupported/absent.
    fn thinking_level_map_value(&self, level: ModelThinkingLevel) -> Option<Option<&String>>;
    /// Whether the model accepts image input blocks.
    fn supports_image_input(&self) -> bool;
}

impl ModelExt for Model {
    fn compat_kind(&self) -> Option<CompatKind> {
        self.compat.as_ref().and_then(|compat| compat.kind().ok())
    }

    fn thinking_level_map_value(&self, level: ModelThinkingLevel) -> Option<Option<&String>> {
        self.thinking_level_map
            .as_ref()
            .map(|map| map.get(&level).and_then(|value| value.as_ref()))
    }

    fn supports_image_input(&self) -> bool {
        self.input
            .iter()
            .any(|mode| matches!(mode, ModelInput::Image))
    }
}

/// Map a [`StopReason`] to the terminal reason of a `done` event.
///
/// # Panics
///
/// Panics for `error`/`aborted`, which only terminate streams through `error` events.
#[must_use]
pub fn done_reason(reason: StopReason) -> DoneStopReason {
    match reason {
        StopReason::Stop => DoneStopReason::Stop,
        StopReason::Length => DoneStopReason::Length,
        StopReason::ToolUse => DoneStopReason::ToolUse,
        reason => panic!("stop reason {reason:?} cannot terminate a done event"),
    }
}

/// Map a [`StopReason`] to the terminal reason of an `error` event.
#[must_use]
pub fn error_reason(reason: StopReason) -> ErrorStopReason {
    match reason {
        StopReason::Aborted => ErrorStopReason::Aborted,
        _ => ErrorStopReason::Error,
    }
}

/// Role tag of a message on the wire (`user`, `assistant`, `toolResult`).
pub trait MessageExt {
    fn role(&self) -> &'static str;
}

impl MessageExt for Message {
    fn role(&self) -> &'static str {
        match self {
            Message::User(_) => "user",
            Message::Assistant(_) => "assistant",
            Message::ToolResult(_) => "toolResult",
        }
    }
}

/// All-zero model cost ($0 per million tokens).
#[must_use]
pub fn zero_model_cost() -> ModelCost {
    ModelCost {
        input: 0.0.into(),
        output: 0.0.into(),
        cache_read: 0.0.into(),
        cache_write: 0.0.into(),
    }
}

/// Zeroed usage.
#[must_use]
pub fn zeroed_usage() -> Usage {
    Usage::default()
}

/// Total billed tokens including cache traffic (`totalTokens`).
#[must_use]
pub fn usage_total_tokens(usage: &Usage) -> u64 {
    usage.input + usage.output + usage.cache_read + usage.cache_write
}
