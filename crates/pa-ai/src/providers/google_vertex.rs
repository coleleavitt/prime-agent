//! Google Vertex AI streaming provider: project/location resolution, API-key or OAuth (ADC)
//! authentication, the Vertex `streamGenerateContent` endpoint, and the shared Google stream
//! processor.

use serde_json::Value;

use crate::event_stream::{
    AssistantMessageEvent,
    AssistantMessageEventStream,
    AssistantMessageEventWriter,
    create_assistant_message_event_stream,
    initial_assistant_message,
};
use crate::providers::google::{GoogleOptions, resolve_simple_thinking};
use crate::providers::google_shared::API_GOOGLE_VERTEX;
use crate::providers::google_stream::GoogleStreamState;
use crate::providers::simple_options::build_base_options;
use crate::providers::stream_end::end_stream;
use crate::registry::Provider;
use crate::types::{
    AssistantMessage,
    Context,
    Model,
    SimpleStreamOptions,
    StopReason,
    StreamOptions,
};
use crate::utils_inner::http::{HttpResponse, RequestOptions, send};
use crate::utils_inner::json_parse::parse_json_with_repair;
use crate::utils_inner::sse::SseDecoder;
use crate::utils_inner::stream_failure::{
    ProviderError,
    format_stream_failure_message,
    stream_failure_from_stop_reason,
};

pub const VERTEX_API_VERSION: &str = "v1";
const GCP_VERTEX_CREDENTIALS_MARKER: &str = "gcp-vertex-credentials";

/// Provider-native options.
#[derive(Clone, Default)]
pub struct GoogleVertexOptions {
    pub base: StreamOptions,
    pub tool_choice: Option<crate::providers::google::GoogleToolChoice>,
    pub thinking: Option<crate::providers::google::GoogleThinking>,
    pub project: Option<String>,
    pub location: Option<String>,
}

impl GoogleVertexOptions {
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            tool_choice: None,
            thinking: None,
            project: None,
            location: None,
        }
    }
}

fn resolve_api_key(options: &GoogleVertexOptions) -> Option<String> {
    let api_key = options
        .base
        .api_key
        .clone()
        .or_else(|| std::env::var("GOOGLE_CLOUD_API_KEY").ok())
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty());
    api_key.filter(|key| {
        key != GCP_VERTEX_CREDENTIALS_MARKER && !(key.starts_with('<') && key.ends_with('>'))
    })
}

fn resolve_project(options: &GoogleVertexOptions) -> Result<String, String> {
    options
        .project
        .clone()
        .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
        .or_else(|| std::env::var("GCLOUD_PROJECT").ok())
        .ok_or_else(|| {
            "Vertex AI requires a project ID. Set GOOGLE_CLOUD_PROJECT/GCLOUD_PROJECT or pass project in options."
                .to_string()
        })
}

fn resolve_location(options: &GoogleVertexOptions) -> Result<String, String> {
    options
        .location
        .clone()
        .or_else(|| std::env::var("GOOGLE_CLOUD_LOCATION").ok())
        .ok_or_else(|| {
            "Vertex AI requires a location. Set GOOGLE_CLOUD_LOCATION or pass location in options."
                .to_string()
        })
}

/// Resolve an OAuth access token for Application Default Credentials.
///
/// Divergence from the TS google-auth-library ADC: the token comes from an explicit
/// `GOOGLE_OAUTH_ACCESS_TOKEN` env var or the gcloud CLI's credential source; failures surface as
/// provider errors.
fn resolve_adc_access_token() -> Result<String, String> {
    if let Ok(token) = std::env::var("GOOGLE_OAUTH_ACCESS_TOKEN")
        && !token.trim().is_empty()
    {
        return Ok(token.trim().to_string());
    }
    let output = std::process::Command::new("gcloud")
        .args(["auth", "print-access-token"])
        .output()
        .map_err(|error| format!("Failed to run gcloud for ADC access token: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "gcloud auth print-access-token failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if token.is_empty() {
        return Err("gcloud returned an empty access token".to_string());
    }
    Ok(token)
}

fn resolve_custom_base_url(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() || trimmed.contains("{location}") {
        return None;
    }
    Some(trimmed.to_string())
}

fn base_url_includes_api_version(base_url: &str) -> bool {
    let path = url::Url::parse(base_url)
        .map_or_else(|_| base_url.to_string(), |url| url.path().to_string());
    path.split('/').any(|part| {
        let stripped = part.strip_prefix('v').unwrap_or("");
        !stripped.is_empty()
            && stripped
                .chars()
                .all(|c| c.is_ascii_digit() || c == 'b' || c == 'e')
    })
}

pub fn stream_google_vertex(
    model: &Model,
    context: &Context,
    options: Option<&GoogleVertexOptions>,
) -> AssistantMessageEventStream {
    let options = options.cloned();
    let model = model.clone();
    let context = context.clone();
    let (writer, reader) = create_assistant_message_event_stream();

    tokio::spawn(async move {
        let mut output = initial_assistant_message(API_GOOGLE_VERTEX, &model.provider, &model.id);
        let result = run_stream(&model, &context, options.as_ref(), &mut output, &writer).await;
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

fn build_params(model: &Model, context: &Context, options: &GoogleVertexOptions) -> Value {
    crate::providers::google::gemini_request_body(
        model,
        context,
        &options.base,
        options.tool_choice,
        options.thinking.as_ref(),
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "long by design: mirrors the provider's stream shape"
)]
async fn run_stream(
    model: &Model,
    context: &Context,
    options: Option<&GoogleVertexOptions>,
    output: &mut AssistantMessage,
    writer: &AssistantMessageEventWriter,
) -> Result<(), ProviderError> {
    let options = options.cloned().unwrap_or_default();

    if options
        .base
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    let mut params = build_params(model, context, &options);
    if let Some(on_payload) = &options.base.on_payload
        && let Some(next) = on_payload(params.clone(), model)
    {
        params = next;
    }

    // Endpoint: <base>/projects/<project>/locations/<location>/publishers/google/models/<model>:streamGenerateContent?alt=sse
    let custom_base = resolve_custom_base_url(&model.base_url);
    let url = if let Some(base) = &custom_base {
        if base_url_includes_api_version(base) {
            format!(
                "{}/models/{}:streamGenerateContent?alt=sse",
                base.trim_end_matches('/'),
                model.id
            )
        } else {
            format!(
                "{}/{VERTEX_API_VERSION}/models/{}:streamGenerateContent?alt=sse",
                base.trim_end_matches('/'),
                model.id
            )
        }
    } else {
        let project = resolve_project(&options).map_err(ProviderError::Message)?;
        let location = resolve_location(&options).map_err(ProviderError::Message)?;
        format!(
            "https://aiplatform.googleapis.com/{VERTEX_API_VERSION}/projects/{project}/locations/{location}/publishers/google/models/{}:streamGenerateContent?alt=sse",
            model.id
        )
    };

    let mut headers: Vec<(String, String)> = Vec::new();
    for (name, value) in model.headers.iter().flatten() {
        headers.push((name.clone(), value.clone()));
    }
    if let Some(options_headers) = &options.base.headers {
        for (name, value) in options_headers {
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
            headers.push((name.clone(), value.clone()));
        }
    }
    let api_key = resolve_api_key(&options);
    if let Some(api_key) = api_key {
        headers.push(("x-goog-api-key".into(), api_key));
    } else {
        let token = resolve_adc_access_token().map_err(ProviderError::Message)?;
        headers.push(("Authorization".into(), format!("Bearer {token}")));
    }

    crate::utils_inner::headers::ensure_json_content_type(&mut headers);
    let mut response: HttpResponse = send(RequestOptions {
        method: reqwest::Method::POST,
        url,
        headers,
        body: Some(params.to_string()),
        signal: options.base.signal.clone(),
        timeout_ms: options.base.timeout_ms,
        stall_timeout_ms: options.base.stream_stall_timeout_ms,
        connection: crate::utils_inner::stream_failure::ConnectionErrorProfile::RawFetch,
        transport: crate::utils_inner::http::Transport::Http1,
    })
    .await?;

    if let Some(on_response) = &options.base.on_response {
        on_response(
            crate::types::ProviderResponse {
                status: response.status,
                headers: response.headers.clone().into_iter().collect(),
            },
            model,
        );
    }

    if response.status >= 400 {
        let body = response.read_all_text().await.unwrap_or_default();
        // The genai `ApiError` carries no `.error` object for the TS classifier (its `code` is
        // numeric): the class name is the provider error type and the classified form carries no
        // detail.
        let mut error =
            ProviderError::from_http_status_body(response.status, &body, response.headers.clone());
        if let ProviderError::Http(http) = &mut error {
            http.sdk_name = Some("ApiError".to_string());
            http.body = None;
            http.request_id = None;
        }
        return Err(error);
    }

    writer.push(AssistantMessageEvent::Start {
        partial: output.clone(),
    });

    let mut state = GoogleStreamState::new();
    let mut decoder = SseDecoder::new();
    loop {
        let Some(chunk) = response.next_text().await? else {
            break;
        };
        for sse in decoder.push_text(&chunk) {
            if sse.data.trim().is_empty() {
                continue;
            }
            let parsed = parse_json_with_repair(&sse.data).map_err(|error| {
                ProviderError::Message(format!("Could not parse Vertex SSE chunk: {error}"))
            })?;
            state
                .handle_chunk(&parsed, model, output, writer)
                .map_err(ProviderError::Message)?;
        }
    }
    for sse in decoder.finish() {
        if sse.data.trim().is_empty() {
            continue;
        }
        let parsed = parse_json_with_repair(&sse.data).map_err(|error| {
            ProviderError::Message(format!("Could not parse Vertex SSE chunk: {error}"))
        })?;
        state
            .handle_chunk(&parsed, model, output, writer)
            .map_err(ProviderError::Message)?;
    }
    state.finish(output, writer);

    if options
        .base
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }
    if matches!(output.stop_reason, StopReason::Aborted | StopReason::Error) {
        return Err(ProviderError::StreamFailure(
            stream_failure_from_stop_reason(output.stop_reason_raw.as_deref(), None),
        ));
    }

    Ok(())
}

pub fn stream_simple_google_vertex(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let base = build_base_options(model, options, None);
    let stream_options = GoogleVertexOptions {
        base,
        thinking: Some(resolve_simple_thinking(model, options)),
        tool_choice: None,
        project: None,
        location: None,
    };
    stream_google_vertex(model, context, Some(&stream_options))
}

/// Registry provider for the `google-vertex` API.
pub struct GoogleVertexProvider;

impl Provider for GoogleVertexProvider {
    fn api(&self) -> &str {
        API_GOOGLE_VERTEX
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let options = options.map(|base| GoogleVertexOptions::from_base(base.clone()));
        stream_google_vertex(model, context, options.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_simple_google_vertex(model, context, options)
    }
}

fn _options_marker() -> Option<GoogleOptions> {
    None
}
