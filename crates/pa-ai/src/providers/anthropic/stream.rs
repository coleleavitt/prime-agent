//! Anthropic Messages streaming core: SSE iteration, event handling, and the provider stream
//! function.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::cache_pricing::{
    AnthropicCacheCreationUsage,
    get_anthropic_cache_write_cost,
    has_standard_anthropic_cache_pricing,
};
use crate::env_api_keys::get_env_api_key;
use crate::event_stream::{
    AssistantMessageEvent,
    AssistantMessageEventStream,
    AssistantMessageEventWriter,
    create_assistant_message_event_stream,
    initial_assistant_message,
};
use crate::models::{CostOverrides, calculate_cost};
use crate::providers::anthropic::convert::map_stop_reason;
use crate::providers::anthropic::params::build_params;
use crate::providers::anthropic::{
    AnthropicOptions,
    build_request_headers,
    cache_policy,
    cache_watch,
    from_claude_code_name,
    get_cache_control,
    is_oauth_token,
    should_use_fine_grained_tool_streaming_beta,
};
use crate::providers::stream_end::end_stream;
use crate::request_hooks::{
    Admission,
    CallerOptions,
    CredentialAttempts,
    OutgoingRequest,
    PendingRequest,
    ProviderRequestHooks,
    RATE_LIMIT_STREAM_ERRORS,
    RejectedRequest,
    Rejection,
    RequestSource,
    context_bytes,
    request_hooks,
};
use crate::types::{
    AssistantContent,
    AssistantMessage,
    CacheRetention,
    Context,
    Model,
    StopReason,
    TextContent,
    ThinkingContent,
    ToolCall,
};
use crate::utils_inner::http::{HttpResponse, RequestOptions, send};
use crate::utils_inner::json_parse::{
    StreamingJsonAccumulator,
    parse_json_with_repair,
    parse_streaming_json,
};
use crate::utils_inner::sse::{ServerSentEvent, SseDecoder};
use crate::utils_inner::stream_failure::{
    ProviderError,
    StreamFailureError,
    StreamFailureInfo,
    StreamFailureKind,
    classify_stream_failure,
    format_stream_failure_message,
    stream_failure_from_stop_reason,
    stream_failure_message,
    truncate_raw_payload,
};

const ANTHROPIC_MESSAGE_EVENTS: [&str; 6] = [
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
];

/// Turn an in-stream `error` SSE event into a classified failure.
fn anthropic_sse_error(data: &str, request_id: Option<&str>) -> StreamFailureError {
    let mut error_type: Option<String> = None;
    let mut detail: Option<String> = None;
    let mut request_id = request_id.map(std::string::ToString::to_string);
    match parse_json_with_repair(data) {
        Ok(parsed) => {
            if let Some(error) = parsed.get("error") {
                error_type = error
                    .get("type")
                    .and_then(|value| value.as_str())
                    .map(std::string::ToString::to_string);
                detail = error
                    .get("message")
                    .and_then(|value| value.as_str())
                    .map(std::string::ToString::to_string);
            }
            if let Some(id) = parsed.get("request_id").and_then(|value| value.as_str()) {
                request_id = Some(id.to_string());
            }
        }
        Err(_) => {
            detail = Some(data.to_string());
        }
    }
    let info = StreamFailureInfo {
        kind: classify_stream_failure(error_type.as_deref(), None),
        provider_error_type: error_type,
        status: None,
        request_id,
        retry_after_ms: None,
        raw: Some(truncate_raw_payload(data)),
        transport: None,
    };
    let message = stream_failure_message(&info, detail.as_deref());
    StreamFailureError { message, info }
}

/// Marker error for an unhandled Anthropic stop reason.
struct StopReasonError(String);

/// Per-block streaming state kept outside the output: the wire index and the tool-JSON scratch,
/// parallel to `output.content` by position.
struct IndexedBlocks {
    indices: Vec<u64>,
    partial_json: Vec<StreamingJsonAccumulator>,
}

impl IndexedBlocks {
    fn new() -> Self {
        Self {
            indices: Vec::new(),
            partial_json: Vec::new(),
        }
    }

    fn position(&self, index: u64) -> Option<usize> {
        self.indices.iter().position(|existing| *existing == index)
    }

    /// Port of the TS catch settle: finalize tool-call blocks whose parsed preview may lag the
    /// accumulated text under the growth throttle.
    fn settle_partial_tool_calls(&mut self, content: &mut [AssistantContent]) {
        for (position, block) in content.iter_mut().enumerate() {
            let AssistantContent::ToolCall(tool_call) = block else {
                continue;
            };
            let Some(parsed) = self
                .partial_json
                .get_mut(position)
                .and_then(StreamingJsonAccumulator::flush)
            else {
                continue;
            };
            tool_call.arguments = parsed.as_object().cloned().unwrap_or_default();
        }
    }
}

pub fn stream_anthropic(
    model: &Model,
    context: &Context,
    options: Option<&AnthropicOptions>,
) -> AssistantMessageEventStream {
    let options = options.cloned();
    let model = model.clone();
    let context = context.clone();
    let (writer, reader) = create_assistant_message_event_stream();

    tokio::spawn(async move {
        let make_output = || initial_assistant_message(&model.api, &model.provider, &model.id);

        let mut output = make_output();
        let mut result = run_stream(&model, &context, options.as_ref(), &mut output, &writer).await;

        // Claude Code's thinking-signature recovery (its `TZr`/`Dcr` -> strip ->
        // retry): the provider rejected a stale/invalid thinking signature with a
        // 400 that fires before any content streams (so the retry starts clean).
        // The preemptive cross-model transform cannot always prevent this -- a
        // same-model signature can be invalidated after model switches and edits
        // -- so replay once with thinking stripped to plain text. Guarded on the
        // context actually carrying thinking, so an unrelated 400 is never retried.
        if result
            .as_ref()
            .err()
            .is_some_and(ProviderError::is_thinking_signature_rejection)
            && crate::providers::transform_messages::has_thinking_blocks(&context.messages)
        {
            let stripped = Context {
                messages: crate::providers::transform_messages::strip_thinking_blocks(
                    &context.messages,
                ),
                ..context.clone()
            };
            output = make_output();
            result = run_stream(&model, &stripped, options.as_ref(), &mut output, &writer).await;
        }

        end_stream(
            &model,
            &writer,
            output,
            result,
            format_stream_failure_message,
        );
    });

    reader
}

#[expect(
    clippy::too_many_lines,
    reason = "long by design: mirrors the provider's stream shape"
)]
async fn run_stream(
    model: &Model,
    context: &Context,
    options: Option<&AnthropicOptions>,
    output: &mut AssistantMessage,
    writer: &AssistantMessageEventWriter,
) -> Result<(), ProviderError> {
    let base_options = options
        .map(|options| options.base.clone())
        .unwrap_or_default();
    let mut api_key = base_options
        .api_key
        .clone()
        .or_else(|| get_env_api_key(&model.provider))
        .unwrap_or_default();
    // The provider id's request hooks (none natively): the request's
    // admission (a fresher credential, or a local refusal) first, then each
    // send's shape, response and rejection.
    let hooks = request_hooks(&model.provider);
    if let Some(hooks) = &hooks {
        match admit(hooks, model, &api_key, context).await {
            Admission::Send => {}
            Admission::SendWith(current) => api_key = current,
            Admission::Refuse(refusal) => {
                return Err(ProviderError::from_http_status_body(
                    refusal.status,
                    &refusal.body,
                    refusal.headers.into_iter().collect(),
                ));
            }
        }
    }

    let caller: CallerOptions = options
        .map(|options| options.caller.clone())
        .unwrap_or_default();
    let interleaved_thinking = options
        .and_then(|options| options.interleaved_thinking)
        .unwrap_or(true);
    let use_fine_grained = should_use_fine_grained_tool_streaming_beta(model, context);

    // Claude Code's lifetime rules: an hour for a subscriber's main
    // conversation, five minutes for the rest (`cache_policy`).
    let cache_decision = cache_policy::decide_from_env(
        base_options.origin,
        base_options.cache_retention,
        is_oauth_token(&api_key),
    );
    let (_retention, cache_control) = get_cache_control(model, Some(cache_decision.retention));
    let cache_retention = match &cache_control {
        None => CacheRetention::None,
        Some(control) if control.ttl == Some("1h") => CacheRetention::Long,
        Some(_) => CacheRetention::Short,
    };
    // The context manager reads the main conversation's lifetime to know
    // when a rewrite of earlier messages no longer costs a warm cache.
    if let (Some(session), Some(pa_types::ai::RequestOrigin::MainThread)) =
        (base_options.session_id.as_deref(), base_options.origin)
    {
        crate::conversation_cache::record(session, cache_retention);
    }
    // The conversation's requests are watched for cache breaks. A side call
    // (no origin, or a helper) is its own conversation per system prompt, so
    // a title or recap call never reads as a break of another side call.
    let watch_key = base_options
        .session_id
        .as_deref()
        .map(|session| watch_key(session, base_options.origin, context));
    let mut sent_fingerprint: Option<cache_watch::Fingerprint> = None;
    let uses_anthropic_cache_pricing = has_standard_anthropic_cache_pricing(model);
    let mut cache_write_cost: Option<f64> = match (&cache_control, uses_anthropic_cache_pricing) {
        (Some(cache_control), true) => Some(get_anthropic_cache_write_cost(
            model.cost.input.as_f64(),
            cache_control.duration(),
            None,
        )),
        _ => None,
    };

    let url = format!("{}/v1/messages", model.base_url.trim_end_matches('/'));
    let mut attempts = CredentialAttempts::new(&api_key);
    let mut decoder = SseDecoder::new();
    // With hooks, the events read while checking how the stream opened.
    let mut opening: Vec<ServerSentEvent> = Vec::new();
    let (mut response, request_id, is_oauth): (HttpResponse, Option<String>, bool) = loop {
        let (mut headers, is_oauth) = build_request_headers(
            model,
            &api_key,
            interleaved_thinking,
            use_fine_grained,
            base_options.headers.as_ref(),
            base_options.session_id.as_deref(),
        );

        let mut params = build_params(model, context, is_oauth, options, cache_control.as_ref());
        if let Some(on_payload) = &base_options.on_payload
            && let Some(next) = on_payload(params.clone(), model)
        {
            params = next;
        }
        let mut body: Option<String> = None;
        if let Some(hooks) = &hooks {
            hooks.prepare(&mut OutgoingRequest {
                model,
                api_key: &api_key,
                headers: &mut headers,
                payload: &mut params,
                body: &mut body,
                source: RequestSource {
                    context,
                    options: &caller,
                    session_id: base_options.session_id.as_deref(),
                    origin: base_options.origin,
                    cache_retention,
                },
            });
        }
        if watch_key.is_some() {
            sent_fingerprint = Some(cache_watch::fingerprint(&params, &headers, cache_retention));
        }

        let mut response: HttpResponse = send(RequestOptions {
            method: reqwest::Method::POST,
            url: url.clone(),
            headers,
            body: Some(body.unwrap_or_else(|| params.to_string())),
            signal: base_options.signal.clone(),
            timeout_ms: base_options.timeout_ms,
            stall_timeout_ms: base_options.stream_stall_timeout_ms,
            connection: crate::utils_inner::stream_failure::ConnectionErrorProfile::Sdk,
            transport: crate::utils_inner::http::Transport::Http1,
        })
        .await?;

        let provider_response = crate::types::ProviderResponse {
            status: response.status,
            // Collected into the ordered map: the hook payload can serialize, and the HTTP
            // header arrival order is not a stable serialization order.
            headers: response.headers.clone().into_iter().collect(),
        };
        if let Some(on_response) = &base_options.on_response {
            on_response(provider_response.clone(), model);
        }
        if let Some(hooks) = &hooks {
            hooks.observe(model, &api_key, &provider_response);
        }
        cache_policy::observe_response_headers(&response.headers);
        let request_id = response
            .headers
            .get("request-id")
            .or_else(|| response.headers.get("x-request-id"))
            .cloned();

        if response.status >= 400 {
            let body = response.read_all_text().await.unwrap_or_default();
            let rejection = match response.status {
                400 => Some(Rejection::BadRequest),
                401 => Some(Rejection::Unauthorized),
                429 => Some(Rejection::RateLimited),
                _ => None,
            };
            if let (Some(hooks), Some(rejection)) = (&hooks, rejection)
                && let Some(next) = resend_credential(
                    hooks,
                    model,
                    &api_key,
                    rejection,
                    &provider_response,
                    &body,
                    &mut attempts,
                )
                .await
            {
                api_key = next;
                continue;
            }
            return Err(ProviderError::from_http_status_body(
                response.status,
                &body,
                response.headers.clone(),
            ));
        }

        // A stream may open with a rate-limit or overload error on a 200:
        // with hooks, read its first event before reporting the start.
        if let Some(hooks) = &hooks {
            opening = read_opening_events(&mut response, &mut decoder).await?;
            if let Some(error_data) = opening_rate_limit(&opening)
                && let Some(next) = resend_credential(
                    hooks,
                    model,
                    &api_key,
                    Rejection::RateLimited,
                    &provider_response,
                    &error_data,
                    &mut attempts,
                )
                .await
            {
                api_key = next;
                decoder = SseDecoder::new();
                opening.clear();
                continue;
            }
        }
        break (response, request_id, is_oauth);
    };

    writer.push(AssistantMessageEvent::Start {
        partial: output.clone(),
    });

    let mut blocks = IndexedBlocks::new();
    let mut saw_message_start = false;
    let mut saw_message_end = false;

    macro_rules! handle_event {
        ($event:expr_2021) => {{
            let event: Value = $event;
            (|| {
                match event
                    .get("type")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                {
                    "message_start" => {
                        saw_message_start = true;
                        if let Some(message) = event.get("message") {
                            if let Some(id) = message.get("id").and_then(|value| value.as_str()) {
                                output.response_id = Some(id.to_string());
                            }
                            // The usage is nested in the message (`message.usage`); reading
                            // the message itself left every stream's input and cache tokens
                            // at zero until `message_delta`, which an interrupted request
                            // never reaches (2026-12-03 token audit, bug 5).
                            let usage = message_start_usage(message);
                            let get = |field: &str| {
                                usage
                                    .get(field)
                                    .and_then(|value| value.as_u64())
                                    .unwrap_or(0)
                            };
                            output.usage.input = get("input_tokens");
                            output.usage.output = get("output_tokens");
                            output.usage.cache_read = get("cache_read_input_tokens");
                            output.usage.cache_write = get("cache_creation_input_tokens");
                            output.usage.total_tokens =
                                crate::types::usage_total_tokens(&output.usage);
                            if cache_control.is_some() && uses_anthropic_cache_pricing {
                                let creation = usage
                                    .get("cache_creation")
                                    .and_then(|value| value.as_object())
                                    .map(|map| AnthropicCacheCreationUsage {
                                        ephemeral_5m_input_tokens: map
                                            .get("ephemeral_5m_input_tokens")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0),
                                        ephemeral_1h_input_tokens: map
                                            .get("ephemeral_1h_input_tokens")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0),
                                    });
                                cache_write_cost = Some(get_anthropic_cache_write_cost(
                                    model.cost.input.as_f64(),
                                    cache_control.as_ref().expect("checked").duration(),
                                    creation.as_ref(),
                                ));
                            }
                            recalculate_cost(model, output, cache_write_cost);
                        }
                    }
                    "content_block_start" => {
                        let index = event
                            .get("index")
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0);
                        let content_block =
                            event.get("content_block").cloned().unwrap_or(Value::Null);
                        match content_block
                            .get("type")
                            .and_then(|value| value.as_str())
                            .unwrap_or("")
                        {
                            "text" => {
                                output.content.push(AssistantContent::Text(TextContent {
                                    text: String::new(),
                                    text_signature: None,
                                    rest: Map::default(),
                                }));
                                blocks.indices.push(index);
                                blocks
                                    .partial_json
                                    .push(StreamingJsonAccumulator::default());
                                writer.push(AssistantMessageEvent::TextStart {
                                    content_index: (output.content.len() - 1) as u64,
                                    partial: output.clone(),
                                });
                            }
                            "thinking" => {
                                output
                                    .content
                                    .push(AssistantContent::Thinking(ThinkingContent {
                                        thinking: String::new(),
                                        thinking_signature: Some(String::new()),
                                        redacted: None,
                                        rest: Map::default(),
                                    }));
                                blocks.indices.push(index);
                                blocks
                                    .partial_json
                                    .push(StreamingJsonAccumulator::default());
                                writer.push(AssistantMessageEvent::ThinkingStart {
                                    content_index: (output.content.len() - 1) as u64,
                                    partial: output.clone(),
                                });
                            }
                            "redacted_thinking" => {
                                output
                                    .content
                                    .push(AssistantContent::Thinking(ThinkingContent {
                                        thinking: "[Reasoning redacted]".to_string(),
                                        thinking_signature: Some(
                                            content_block
                                                .get("data")
                                                .and_then(|value| value.as_str())
                                                .unwrap_or_default()
                                                .to_string(),
                                        ),
                                        redacted: Some(true),
                                        rest: Map::default(),
                                    }));
                                blocks.indices.push(index);
                                blocks
                                    .partial_json
                                    .push(StreamingJsonAccumulator::default());
                                writer.push(AssistantMessageEvent::ThinkingStart {
                                    content_index: (output.content.len() - 1) as u64,
                                    partial: output.clone(),
                                });
                            }
                            "tool_use" => {
                                output.content.push(AssistantContent::ToolCall(ToolCall {
                                    id: content_block
                                        .get("id")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or_default()
                                        .to_string(),
                                    name: if is_oauth {
                                        from_claude_code_name(
                                            content_block
                                                .get("name")
                                                .and_then(|value| value.as_str())
                                                .unwrap_or_default(),
                                            context.tools.as_deref(),
                                        )
                                    } else {
                                        content_block
                                            .get("name")
                                            .and_then(|value| value.as_str())
                                            .unwrap_or_default()
                                            .to_string()
                                    },
                                    arguments: content_block
                                        .get("input")
                                        .and_then(|value| value.as_object())
                                        .cloned()
                                        .unwrap_or_default(),
                                    thought_signature: None,
                                    rest: Map::default(),
                                }));
                                blocks.indices.push(index);
                                blocks
                                    .partial_json
                                    .push(StreamingJsonAccumulator::default());
                                writer.push(AssistantMessageEvent::ToolcallStart {
                                    content_index: (output.content.len() - 1) as u64,
                                    partial: output.clone(),
                                });
                            }
                            _ => {}
                        }
                    }
                    "content_block_delta" => {
                        let index = event
                            .get("index")
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0);
                        let delta = event.get("delta").cloned().unwrap_or(Value::Null);
                        let delta_type = delta
                            .get("type")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        if let Some(position) = blocks.position(index) {
                            match delta_type {
                                "text_delta" => {
                                    let text = delta
                                        .get("text")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or("");
                                    if let Some(AssistantContent::Text(block)) =
                                        output.content.get_mut(position)
                                    {
                                        block.text.push_str(text);
                                    }
                                    writer.push(AssistantMessageEvent::TextDelta {
                                        content_index: position as u64,
                                        delta: text.to_string(),
                                        partial: output.clone(),
                                    });
                                }
                                "thinking_delta" => {
                                    let thinking = delta
                                        .get("thinking")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or("");
                                    if let Some(AssistantContent::Thinking(block)) =
                                        output.content.get_mut(position)
                                    {
                                        block.thinking.push_str(thinking);
                                    }
                                    writer.push(AssistantMessageEvent::ThinkingDelta {
                                        content_index: position as u64,
                                        delta: thinking.to_string(),
                                        partial: output.clone(),
                                    });
                                }
                                "input_json_delta" => {
                                    let partial_json = delta
                                        .get("partial_json")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or("");
                                    let parsed = blocks
                                        .partial_json
                                        .get_mut(position)
                                        .and_then(|scratch| scratch.append(partial_json));
                                    if let (
                                        Some(parsed),
                                        Some(AssistantContent::ToolCall(tool_call)),
                                    ) = (parsed, output.content.get_mut(position))
                                    {
                                        tool_call.arguments =
                                            parsed.as_object().cloned().unwrap_or_default();
                                    }
                                    writer.push(AssistantMessageEvent::ToolcallDelta {
                                        content_index: position as u64,
                                        delta: partial_json.to_string(),
                                        partial: output.clone(),
                                    });
                                }
                                "signature_delta" => {
                                    let signature = delta
                                        .get("signature")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or("");
                                    if let Some(AssistantContent::Thinking(block)) =
                                        output.content.get_mut(position)
                                    {
                                        let existing = block
                                            .thinking_signature
                                            .get_or_insert_with(String::new);
                                        existing.push_str(signature);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "content_block_stop" => {
                        let index = event
                            .get("index")
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0);
                        if let Some(position) = blocks.position(index) {
                            match &output.content[position] {
                                AssistantContent::Text(text) => {
                                    writer.push(AssistantMessageEvent::TextEnd {
                                        content_index: position as u64,
                                        content: text.text.clone(),
                                        partial: output.clone(),
                                    })
                                }
                                AssistantContent::Thinking(thinking) => {
                                    writer.push(AssistantMessageEvent::ThinkingEnd {
                                        content_index: position as u64,
                                        content: thinking.thinking.clone(),
                                        partial: output.clone(),
                                    })
                                }
                                AssistantContent::ToolCall(_) => {
                                    let parsed = blocks
                                        .partial_json
                                        .get(position)
                                        .map(|scratch| parse_streaming_json(Some(scratch.text())))
                                        .unwrap_or_else(|| json!({}));
                                    if let Some(AssistantContent::ToolCall(tool_call)) =
                                        output.content.get_mut(position)
                                    {
                                        tool_call.arguments =
                                            parsed.as_object().cloned().unwrap_or_default();
                                    }
                                    let tool_call = match &output.content[position] {
                                        AssistantContent::ToolCall(tool_call) => tool_call.clone(),
                                        _ => unreachable!("position points at a tool call"),
                                    };
                                    writer.push(AssistantMessageEvent::ToolcallEnd {
                                        content_index: position as u64,
                                        tool_call,
                                        partial: output.clone(),
                                    });
                                }
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(delta) = event.get("delta") {
                            if let Some(stop_reason) =
                                delta.get("stop_reason").and_then(|value| value.as_str())
                            {
                                match map_stop_reason(stop_reason) {
                                    Ok(mapped) => {
                                        output.stop_reason = mapped;
                                        if mapped == StopReason::Error {
                                            output.stop_reason_raw = Some(stop_reason.to_string());
                                        }
                                    }
                                    Err(message) => return Err(StopReasonError(message)),
                                }
                            }
                        }
                        if let Some(usage) = event.get("usage") {
                            let get =
                                |field: &str| usage.get(field).and_then(|value| value.as_u64());
                            if let Some(input) = get("input_tokens") {
                                output.usage.input = input;
                            }
                            if let Some(out) = get("output_tokens") {
                                output.usage.output = out;
                            }
                            if let Some(cache_read) = get("cache_read_input_tokens") {
                                output.usage.cache_read = cache_read;
                            }
                            if let Some(cache_write) = get("cache_creation_input_tokens") {
                                output.usage.cache_write = cache_write;
                            }
                            if cache_control.is_some() && uses_anthropic_cache_pricing {
                                if let Some(creation) = usage
                                    .get("cache_creation")
                                    .and_then(|value| value.as_object())
                                {
                                    let creation = AnthropicCacheCreationUsage {
                                        ephemeral_5m_input_tokens: creation
                                            .get("ephemeral_5m_input_tokens")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0),
                                        ephemeral_1h_input_tokens: creation
                                            .get("ephemeral_1h_input_tokens")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0),
                                    };
                                    cache_write_cost = Some(get_anthropic_cache_write_cost(
                                        model.cost.input.as_f64(),
                                        cache_control.as_ref().expect("checked").duration(),
                                        Some(&creation),
                                    ));
                                }
                            }
                            output.usage.total_tokens =
                                crate::types::usage_total_tokens(&output.usage);
                            recalculate_cost(model, output, cache_write_cost);
                        }
                    }
                    "message_stop" => {
                        saw_message_end = true;
                    }
                    _ => {}
                }
                Ok::<(), StopReasonError>(())
            })()
        }};
    }

    // The TS try/catch encloses this whole streaming section, including the abort and stop-reason
    // checks; the catch settles partial tool calls before the error event carries the message.
    // The hooks' view of each streamed event (none natively: as read).
    // The caller's event observer sees each event as the provider reads it.
    let respond = |event: Value| -> Vec<Value> {
        let events = match &hooks {
            Some(hooks) => hooks.response_event(model, &api_key, event),
            None => vec![event],
        };
        if let Some(on_event) = &base_options.on_event {
            for event in &events {
                on_event(event, model);
            }
        }
        events
    };
    let reported_request_id = request_id.clone();
    let stream_result: Result<(), ProviderError> = async {
        for sse in std::mem::take(&mut opening) {
            handle_sse(&sse, request_id.as_deref(), |event| {
                for event in respond(event) {
                    handle_event!(event).map_err(|error| error.0)?;
                }
                Ok(())
            })?;
        }
        loop {
            let Some(chunk) = response.next_text().await? else {
                break;
            };
            for sse in decoder.push_text(&chunk) {
                handle_sse(&sse, request_id.as_deref(), |event| {
                    for event in respond(event) {
                        handle_event!(event).map_err(|error| error.0)?;
                    }
                    Ok(())
                })?;
            }
        }
        for sse in decoder.finish() {
            handle_sse(&sse, request_id.as_deref(), |event| {
                for event in respond(event) {
                    handle_event!(event).map_err(|error| error.0)?;
                }
                Ok(())
            })?;
        }
        if saw_message_start && !saw_message_end {
            return Err(ProviderError::StreamFailure(StreamFailureError {
                message: "Anthropic stream ended before message_stop".to_string(),
                info: StreamFailureInfo {
                    kind: StreamFailureKind::MalformedResponse,
                    request_id,
                    ..StreamFailureInfo::unknown()
                },
            }));
        }

        if base_options
            .signal
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(ProviderError::Aborted);
        }
        if matches!(output.stop_reason, StopReason::Aborted | StopReason::Error) {
            return Err(ProviderError::StreamFailure(
                stream_failure_from_stop_reason(
                    output.stop_reason_raw.as_deref(),
                    request_id.as_deref(),
                ),
            ));
        }
        if output.stop_reason == StopReason::Length {
            // "length" is a successful stop.
        }

        Ok(())
    }
    .await;

    if let Err(error) = stream_result {
        blocks.settle_partial_tool_calls(&mut output.content);
        return Err(error);
    }
    if let (Some(key), Some(sent)) = (watch_key, sent_fingerprint) {
        report_cache(
            &key,
            model,
            sent,
            cache_decision,
            cache_watch::CacheUsage {
                input: output.usage.input,
                cache_read: output.usage.cache_read,
                cache_write: output.usage.cache_write,
            },
            reported_request_id.as_deref(),
        );
    }

    Ok(())
}

/// Log a conversation request's cache use, and why it broke the cache when
/// it read clearly less than the previous request (`cache_watch`).
fn report_cache(
    key: &str,
    model: &Model,
    sent: cache_watch::Fingerprint,
    decision: cache_policy::CacheDecision,
    usage: cache_watch::CacheUsage,
    request_id: Option<&str>,
) {
    let ttl = match decision.retention {
        CacheRetention::Long => "1h",
        CacheRetention::Short => "5m",
        CacheRetention::None => "off",
    };
    // The model and its window ride every line, so a break reads against the
    // window it happened in (how full the conversation was) without guessing.
    let prompt = usage.input + usage.cache_read + usage.cache_write;
    let window = model.context_window;
    let full_pct = (window > 0).then(|| prompt.saturating_mul(100) / window);
    let Some(found) = cache_watch::observe(
        key,
        sent,
        usage,
        i64::try_from(crate::utils_inner::diagnostics::now_ms()).unwrap_or(i64::MAX),
    ) else {
        tracing::debug!(
            conversation = key,
            model = model.id,
            window,
            full_pct,
            ttl,
            ttl_reason = decision.reason,
            input = usage.input,
            cache_read = usage.cache_read,
            cache_write = usage.cache_write,
            "prompt cache"
        );
        return;
    };
    tracing::info!(
        conversation = key,
        model = model.id,
        window,
        full_pct,
        request_id,
        ttl,
        ttl_reason = decision.reason,
        causes = found.causes.join(","),
        first_changed_message = found.first_changed_message,
        previous_messages = found.previous_messages,
        messages = found.messages,
        added_tools = found.added_tools.join(","),
        removed_tools = found.removed_tools.join(","),
        changed_tools = found.changed_tools.join(","),
        added_betas = found.added_betas.join(","),
        removed_betas = found.removed_betas.join(","),
        previous_cache_read = found.previous_cache_read,
        cache_read = usage.cache_read,
        cache_write = usage.cache_write,
        input = usage.input,
        gap_s = found.gap_ms / 1_000,
        "[PROMPT CACHE] break"
    );
}

/// The break watcher's conversation key: the session and the request's
/// role; a side call (a helper, or no stated origin) adds its system prompt's
/// hash, since different side calls of one session are different prompts.
fn watch_key(
    session: &str,
    origin: Option<pa_types::ai::RequestOrigin>,
    context: &Context,
) -> String {
    match origin {
        Some(pa_types::ai::RequestOrigin::MainThread) => format!("{session}:main"),
        Some(pa_types::ai::RequestOrigin::Subagent) => format!("{session}:subagent"),
        Some(pa_types::ai::RequestOrigin::Helper) | None => {
            // FNV-1a: a stable, dependency-free label, not a security hash.
            let hash = context
                .system_prompt
                .as_deref()
                .unwrap_or_default()
                .bytes()
                .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
                });
            format!("{session}:helper:{:08x}", hash >> 32)
        }
    }
}

/// The hooks' admission of a request about to be built, asked on the
/// blocking pool (it may read the hooks' store). A hook that panicked
/// admits the request as resolved.
async fn admit(
    hooks: &Arc<dyn ProviderRequestHooks>,
    model: &Model,
    api_key: &str,
    context: &Context,
) -> Admission {
    let context_bytes = context_bytes(context);
    let (hooks, model, api_key) = (Arc::clone(hooks), model.clone(), api_key.to_string());
    tokio::task::spawn_blocking(move || {
        hooks.admit(&PendingRequest {
            model: &model,
            api_key: &api_key,
            context_bytes,
        })
    })
    .await
    .unwrap_or(Admission::Send)
}

/// The credential to re-send a rejected request with, when the hooks name
/// one this request may still use (asked on the blocking pool).
async fn resend_credential(
    hooks: &Arc<dyn ProviderRequestHooks>,
    model: &Model,
    api_key: &str,
    rejection: Rejection,
    response: &crate::types::ProviderResponse,
    error_body: &str,
    attempts: &mut CredentialAttempts,
) -> Option<String> {
    if !attempts.may_retry(rejection) {
        return None;
    }
    let (hooks, model, api_key, status, headers, error_type, error_body) = (
        Arc::clone(hooks),
        model.clone(),
        api_key.to_string(),
        response.status,
        response.headers.clone(),
        response_error_type(error_body),
        error_body.to_string(),
    );
    let next = tokio::task::spawn_blocking(move || {
        hooks.rejected(&RejectedRequest {
            model: &model,
            api_key: &api_key,
            rejection,
            status,
            provider_error_type: error_type.as_deref(),
            headers: &headers,
            body: &error_body,
        })
    })
    .await
    .ok()
    .flatten()?;
    attempts.admit(rejection, &next).then_some(next)
}

/// The `error.type` of an error response body, when it names one.
fn response_error_type(body: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    parsed
        .get("error")?
        .get("type")?
        .as_str()
        .map(str::to_string)
}

/// Read until the stream's first complete event (or its end): the events
/// read, in order, for the main loop to handle first.
async fn read_opening_events(
    response: &mut HttpResponse,
    decoder: &mut SseDecoder,
) -> Result<Vec<ServerSentEvent>, ProviderError> {
    loop {
        let Some(chunk) = response.next_text().await? else {
            return Ok(decoder.finish());
        };
        let events = decoder.push_text(&chunk);
        if !events.is_empty() {
            return Ok(events);
        }
    }
}

/// The error event a stream opened with (its data), when it names a rate
/// limit or overload.
fn opening_rate_limit(opening: &[ServerSentEvent]) -> Option<String> {
    let first = opening.first()?;
    if first.event.as_deref() != Some("error") {
        return None;
    }
    response_error_type(&first.data)
        .filter(|error_type| RATE_LIMIT_STREAM_ERRORS.contains(&error_type.as_str()))
        .map(|_| first.data.clone())
}

fn recalculate_cost(model: &Model, output: &mut AssistantMessage, cache_write_cost: Option<f64>) {
    let overrides = cache_write_cost.map(|cache_write| CostOverrides {
        cache_write: Some(cache_write),
    });
    calculate_cost(model, &mut output.usage, overrides.as_ref());
}

/// Handle one SSE event: error events become classified failures; message events are parsed and
/// forwarded.
fn handle_sse<E>(
    sse: &ServerSentEvent,
    request_id: Option<&str>,
    mut on_event: E,
) -> Result<(), ProviderError>
where
    E: FnMut(Value) -> Result<(), String>,
{
    if sse.event.as_deref() == Some("error") {
        return Err(ProviderError::StreamFailure(anthropic_sse_error(
            &sse.data, request_id,
        )));
    }
    if !ANTHROPIC_MESSAGE_EVENTS.contains(&sse.event.as_deref().unwrap_or("")) {
        return Ok(());
    }
    let event = match parse_json_with_repair(&sse.data) {
        Ok(event) => event,
        Err(error) => {
            return Err(ProviderError::StreamFailure(StreamFailureError {
                message: format!(
                    "Could not parse Anthropic SSE event {}: {error}; data={}; raw={}",
                    sse.event.as_deref().unwrap_or_default(),
                    sse.data,
                    sse.raw.join("\\n")
                ),
                info: StreamFailureInfo {
                    kind: StreamFailureKind::MalformedResponse,
                    request_id: request_id.map(std::string::ToString::to_string),
                    raw: Some(truncate_raw_payload(&sse.data)),
                    ..StreamFailureInfo::unknown()
                },
            }));
        }
    };
    on_event(event).map_err(ProviderError::Message)?;
    Ok(())
}

/// The object holding a `message_start` message's token counts: Anthropic nests
/// them in `message.usage`; a message that carries them at its own level is
/// read as is.
fn message_start_usage(message: &Value) -> &Value {
    message
        .get("usage")
        .filter(|usage| usage.is_object())
        .unwrap_or(message)
}

#[cfg(test)]
mod message_start_tests {
    use serde_json::json;

    use super::message_start_usage;

    #[test]
    fn counts_are_read_from_the_nested_usage() {
        let message = json!({
            "id": "msg_1",
            "usage": {
                "input_tokens": 12,
                "cache_read_input_tokens": 3400,
                "cache_creation_input_tokens": 56,
                "output_tokens": 1,
                "cache_creation": {"ephemeral_5m_input_tokens": 56}
            }
        });
        let usage = message_start_usage(&message);
        assert_eq!(usage["input_tokens"], 12);
        assert_eq!(usage["cache_read_input_tokens"], 3400);
        assert_eq!(usage["cache_creation_input_tokens"], 56);
        assert!(usage["cache_creation"].is_object());
    }

    #[test]
    fn counts_at_the_message_level_are_still_read() {
        let message = json!({"id": "msg_1", "input_tokens": 7});
        assert_eq!(message_start_usage(&message)["input_tokens"], 7);
    }
}
