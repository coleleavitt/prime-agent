//! Public streaming facade.

use std::sync::Arc;

use crate::event_stream::AssistantMessageEventStream;
use crate::providers::simple_options::default_request_max_tokens;
use crate::registry::{ensure_builtins, get_api_provider};
use crate::types::{AssistantMessage, Context, Model, SimpleStreamOptions, StreamOptions};
use crate::utils_inner::ProviderError;

fn resolve_provider(api: &str) -> Result<Arc<dyn crate::registry::Provider>, ProviderError> {
    ensure_builtins();
    get_api_provider(api)
        .ok_or_else(|| ProviderError::Message(format!("No API provider registered for api: {api}")))
}

/// Estimate a request's input tokens before it is sent: chars/4 over the text the provider will
/// serialize, images at 1,200 tokens each (the session engine's compaction policy, restated:
/// `pa-core` cannot be a dependency here).
fn estimated_input_tokens(context: &Context) -> u64 {
    const TOOL_ENVELOPE_CHARS: u64 = 48;
    let mut chars = context
        .system_prompt
        .as_deref()
        .map_or(0, |text| text.chars().count()) as u64;
    // Tool definitions serialize into every request, so they claim input room like the tool-call
    // arguments below. Providers wrap each schema in their own envelope on the wire, so every tool
    // also counts the widest envelope's chars.
    for tool in context.tools.iter().flatten() {
        chars = chars.saturating_add(
            serde_json::to_string(tool)
                .map_or(0, |json| TOOL_ENVELOPE_CHARS + json.chars().count() as u64),
        );
    }
    for message in &context.messages {
        chars = chars.saturating_add(match message {
            crate::types::Message::User(user) => match &user.content {
                crate::types::UserMessageContent::Text(text) => text.chars().count() as u64,
                crate::types::UserMessageContent::Blocks(blocks) => {
                    user_content_block_chars(blocks)
                }
            },
            crate::types::Message::Assistant(assistant) => assistant
                .content
                .iter()
                .map(|block| match block {
                    crate::types::AssistantContent::Text(text) => text.text.chars().count() as u64,
                    crate::types::AssistantContent::Thinking(thinking) => {
                        thinking.thinking.chars().count() as u64
                    }
                    crate::types::AssistantContent::ToolCall(call) => {
                        call.name.chars().count() as u64
                            + serde_json::to_string(&call.arguments)
                                .map_or(0, |json| json.chars().count() as u64)
                    }
                })
                .sum(),
            crate::types::Message::ToolResult(result) => user_content_block_chars(&result.content),
        });
    }
    chars.div_ceil(4)
}

/// Text chars plus 4,800 per image (1,200 tokens) — the session engine's
/// per-image estimate; raw blocks count their serialized JSON (`user_block_payload`
/// passes un-modeled blocks through as text, so their bytes reach the prompt).
fn user_content_block_chars(blocks: &[crate::types::UserOrToolContent]) -> u64 {
    blocks
        .iter()
        .map(|block| match block {
            crate::types::UserOrToolContent::Text(text) => text.text.chars().count() as u64,
            crate::types::UserOrToolContent::Image(_) => 4_800,
            crate::types::UserOrToolContent::Raw(value) => {
                serde_json::to_string(value).map_or(0, |json| json.chars().count() as u64)
            }
        })
        .sum()
}

/// Clamp the requested output budget against the model's combined input+output ceiling: a provider
/// enforcing `input + max_tokens <= contextWindow` rejects an unsatisfiable request outright, so
/// the facade shrinks the output budget to whatever room the estimated input leaves.
///
/// The TS facade never clamps; this is a deliberate Rust-side guard. Budget-folding thinking
/// providers (Anthropic, Bedrock) add their budget after this clamp and cap it at
/// `model.max_tokens`.
fn clamp_output_budget(model: &Model, context: &Context, options: Option<&mut StreamOptions>) {
    let Some(options) = options else {
        return;
    };
    if model.context_window == 0 {
        return; // combined ceiling unknown — leave the request alone
    }
    let requested = options
        .max_tokens
        .or_else(|| default_request_max_tokens(model));
    let Some(requested) = requested else {
        return; // no default budget to clamp
    };
    let available = model
        .context_window
        .saturating_sub(estimated_input_tokens(context));
    // Zero room means the input alone fills the window — no budget can save the request, so it
    // stays as sent for the overflow recovery arm.
    if requested > available && available > 0 {
        options.max_tokens = Some(available);
    }
}

/// The session-identity header a session-scoped request declares to its inference endpoint.
///
/// The `OTel GenAI` semantics put conversation identity in the client's hands: the client declares
/// its real session id, and the gateway aggregates one session's calls into one trace instead of
/// fabricating a fallback id per request. The Prime Inference gateway keys its trace aggregation on
/// this header.
const SESSION_ID_HEADER: &str = "X-PI-Session-Id";

/// Declare the request's session identity on its caller headers. No session id means no header (a
/// session-less one-off probe stays bare rather than carrying a fabricated id); an explicit caller
/// value wins, like every caller header does over the provider's own.
fn declare_session_identity(options: Option<&mut StreamOptions>) {
    let Some(options) = options else {
        return;
    };
    let Some(session_id) = options.session_id.clone() else {
        return;
    };
    let headers = options
        .headers
        .get_or_insert_with(std::collections::HashMap::new);
    // Providers dedupe header names case-insensitively, so a caller entry in any casing is the
    // same header as the injected one: its value always wins instead of racing the injected
    // entry in the provider's header merging.
    if headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case(SESSION_ID_HEADER))
    {
        return;
    }
    headers.insert(SESSION_ID_HEADER.to_string(), session_id);
}

/// Start streaming a completion for `model` using provider-native options.
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<StreamOptions>,
) -> Result<AssistantMessageEventStream, ProviderError> {
    let provider = resolve_provider(&model.api)?;
    let mut options = options;
    clamp_output_budget(model, context, options.as_mut());
    declare_session_identity(options.as_mut());
    Ok(provider.stream(model, context, options.as_ref()))
}

/// Await the final assistant message of a provider-native stream.
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub async fn complete(
    model: &Model,
    context: &Context,
    options: Option<StreamOptions>,
) -> Result<AssistantMessage, ProviderError> {
    let stream = stream(model, context, options)?;
    Ok(stream.result().await)
}

/// Start a streaming completion with unified reasoning options (`streamSimple`).
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub fn stream_simple(
    model: &Model,
    context: &Context,
    options: Option<SimpleStreamOptions>,
) -> Result<AssistantMessageEventStream, ProviderError> {
    let provider = resolve_provider(&model.api)?;
    let mut options = options;
    // A `None` caller still gets the default output budget downstream
    // (`build_base_options` fills the per-model default: an explicit
    // `maxTokens` unchanged, a catalog value `min(model.maxTokens, 32000)`),
    // so materialize the options to clamp that default too. The
    // materialized default builds the same request otherwise.
    let simple = options.get_or_insert_with(SimpleStreamOptions::default);
    clamp_output_budget(model, context, Some(&mut simple.base));
    declare_session_identity(Some(&mut simple.base));
    Ok(provider.stream_simple(model, context, options.as_ref()))
}

/// Await the final assistant message of a simple stream (`completeSimple`).
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub async fn complete_simple(
    model: &Model,
    context: &Context,
    options: Option<SimpleStreamOptions>,
) -> Result<AssistantMessage, ProviderError> {
    let stream = stream_simple(model, context, options)?;
    Ok(stream.result().await)
}
