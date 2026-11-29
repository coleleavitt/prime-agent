//! The GitHub Copilot OAuth flow: the enterprise-domain prompt, the
//! device-code flow (impersonation headers, `slow_down` backoff), the
//! Copilot token exchange, the model-policy enabling, and the refresh.

use std::time::Duration;

use url::Url;

use super::provider_http::{ProviderHttpMethod, ProviderHttpRequest, ReqwestProviderHttp};
use super::types::{OAuthLoginUi, OAuthPrompt};

/// TS stores the id base64-encoded; the decoded value is the wire value.
pub const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
/// The client identity the flow and the generated catalog both send
/// — keep both in sync by editing the catalog generator too.
pub const COPILOT_CLIENT_USER_AGENT: &str = "GitHubCopilotChat/0.48.1";
pub const COPILOT_CLIENT_HEADERS: [(&str, &str); 4] = [
    ("User-Agent", COPILOT_CLIENT_USER_AGENT),
    ("Editor-Version", "vscode/1.136.1"),
    ("Editor-Plugin-Version", "copilot-chat/0.48.1"),
    ("Copilot-Integration-Id", "vscode-chat"),
];
const INITIAL_POLL_INTERVAL_MULTIPLIER: f64 = 1.2;
const SLOW_DOWN_POLL_INTERVAL_MULTIPLIER: f64 = 1.4;
/// The port's request bound; TS `fetch` carries no explicit timeout
/// here.
pub const DEFAULT_TOKEN_TIMEOUT_MS: u64 = 30_000;
/// The refresh runs under the auth store's file lock, which a peer declares stale after 10 seconds;
/// the request must fit inside that window.
pub const REFRESH_TIMEOUT_MS: u64 = 8_000;
const EXPIRY_SKEW_MS: i64 = 5 * 60 * 1000;
const DEVICE_SCOPE: &str = "read:user";
/// The cancel error the driving surface maps to the silent cancelled
/// outcome.
pub const LOGIN_CANCELLED: &str = "Login cancelled";
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotCredentials {
    /// The Copilot internal token (the API's bearer).
    pub access: String,
    /// The GitHub OAuth access token (the refresh source).
    pub refresh: String,
    /// Wall-clock epoch milliseconds.
    pub expires: i64,
    /// The GitHub Enterprise domain the login ran against (`None`
    /// for github.com).
    pub enterprise_url: Option<String>,
}

/// A URL or bare domain reduced to its hostname (`None` on an empty
/// or unparseable input).
pub fn normalize_domain(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    Url::parse(&candidate)
        .ok()
        .map(|url| url.host_str().unwrap_or_default().to_string())
}

fn urls_for(domain: &str) -> DeviceUrls {
    DeviceUrls {
        device_code_url: format!("https://{domain}/login/device/code"),
        access_token_url: format!("https://{domain}/login/oauth/access_token"),
        copilot_token_url: format!("https://api.{domain}/copilot_internal/v2/token"),
    }
}

#[expect(
    clippy::struct_field_names,
    reason = "the three TS `getUrls` endpoints are all named `*_url`; renaming would drift from the port"
)]
struct DeviceUrls {
    device_code_url: String,
    access_token_url: String,
    copilot_token_url: String,
}

/// The API base URL the Copilot token carries (`proxy-ep` rewritten
/// onto `api.`), if any.
pub fn get_base_url_from_token(token: &str) -> Option<String> {
    let start = token.find("proxy-ep=")?;
    let rest = &token[start + "proxy-ep=".len()..];
    let proxy_host = rest.split(';').next().unwrap_or_default();
    if proxy_host.is_empty() {
        return None;
    }
    let api_host = proxy_host
        .strip_prefix("proxy.")
        .map_or_else(|| proxy_host.to_string(), |rest| format!("api.{rest}"));
    Some(format!("https://{api_host}"))
}

/// The token's carried endpoint wins, then the enterprise domain,
/// then the individual default.
pub fn get_github_copilot_base_url(token: Option<&str>, enterprise_domain: Option<&str>) -> String {
    if let Some(url) = token.and_then(get_base_url_from_token) {
        return url;
    }
    if let Some(domain) = enterprise_domain {
        return format!("https://copilot-api.{domain}");
    }
    "https://api.individual.githubcopilot.com".to_string()
}

/// The enterprise-domain prompt, the device flow, the token exchange, and the model-policy
/// enabling.
/// # Errors
///
/// Returns an error when the login is cancelled ([`LOGIN_CANCELLED`]), the
/// enterprise input is not a domain, the device flow fails, or the exchange fails.
pub async fn login_github_copilot(
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
) -> Result<CopilotCredentials, String> {
    if ui.is_cancelled() {
        return Err(LOGIN_CANCELLED.to_string());
    }
    let input = ui
        .on_prompt(&OAuthPrompt {
            message: "GitHub Enterprise URL/domain (blank for github.com)".to_string(),
            placeholder: Some("company.ghe.com".to_string()),
            allow_empty: true,
        })
        .await
        .ok_or_else(|| LOGIN_CANCELLED.to_string())?;
    if ui.is_cancelled() {
        return Err(LOGIN_CANCELLED.to_string());
    }
    let trimmed = input.trim();
    let enterprise_domain = normalize_domain(&input);
    if !trimmed.is_empty() && enterprise_domain.is_none() {
        return Err("Invalid GitHub Enterprise URL/domain".to_string());
    }
    let domain = enterprise_domain
        .clone()
        .unwrap_or_else(|| "github.com".to_string());

    let device = start_device_flow(http, &domain).await?;
    ui.on_auth(
        &device.verification_uri,
        Some(&format!("Enter code: {}", device.user_code)),
    );
    let github_access_token = poll_for_github_access_token(http, &domain, &device, ui).await?;
    let credentials =
        refresh_github_copilot_token(http, &github_access_token, enterprise_domain.as_deref())
            .await?;
    ui.on_progress("Enabling models...");
    enable_all_github_copilot_models(http, &credentials.access, enterprise_domain.as_deref()).await;
    Ok(credentials)
}

/// Refresh: the stored GitHub token exchanges for a fresh Copilot internal token.
///
/// # Errors
///
/// Returns an error when the Copilot token endpoint fails.
pub async fn refresh_github_copilot_token(
    http: &ReqwestProviderHttp,
    github_access_token: &str,
    enterprise_domain: Option<&str>,
) -> Result<CopilotCredentials, String> {
    let domain = enterprise_domain.unwrap_or("github.com");
    let urls = urls_for(domain);
    let mut headers = vec![
        ("Accept".to_string(), "application/json".to_string()),
        (
            "Authorization".to_string(),
            format!("Bearer {github_access_token}"),
        ),
    ];
    for (name, value) in COPILOT_CLIENT_HEADERS {
        headers.push((name.to_string(), value.to_string()));
    }
    let response = http
        .request(
            ProviderHttpRequest {
                method: ProviderHttpMethod::Get,
                url: urls.copilot_token_url,
                headers,
                body: None,
                follow_redirects: true,
            },
            REFRESH_TIMEOUT_MS,
        )
        .await?;
    if !response.ok() {
        return Err(format!(
            "{} {}: {}",
            response.status,
            status_text(response.status),
            response.body
        ));
    }
    let json: serde_json::Value = serde_json::from_str(&response.body)
        .map_err(|_| "Invalid Copilot token response".to_string())?;
    let token = json
        .get("token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "Invalid Copilot token response fields".to_string())?
        .to_string();
    let expires_at = json
        .get("expires_at")
        .and_then(serde_json::Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .ok_or_else(|| "Invalid Copilot token response fields".to_string())?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the wire's expires_at is epoch seconds (f64); i64 millis is the credentials' convention"
    )]
    let expires_ms = (expires_at * 1000.0) as i64;
    Ok(CopilotCredentials {
        access: token,
        refresh: github_access_token.to_string(),
        expires: expires_ms.saturating_sub(EXPIRY_SKEW_MS),
        enterprise_url: enterprise_domain.map(str::to_string),
    })
}

/// Enable every catalog model's policy after login so the subscription models are usable; failures
/// are ignored (the account may already carry some).
async fn enable_all_github_copilot_models(
    http: &ReqwestProviderHttp,
    token: &str,
    enterprise_domain: Option<&str>,
) {
    let base_url = get_github_copilot_base_url(Some(token), enterprise_domain);
    for model in crate::models_generated::get_models("github-copilot") {
        let url = format!("{base_url}/models/{}/policy", model.id);
        let mut headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Authorization".to_string(), format!("Bearer {token}")),
        ];
        for (name, value) in COPILOT_CLIENT_HEADERS {
            headers.push((name.to_string(), value.to_string()));
        }
        headers.push(("openai-intent".to_string(), "chat-policy".to_string()));
        headers.push(("x-interaction-type".to_string(), "chat-policy".to_string()));
        let request = ProviderHttpRequest {
            method: ProviderHttpMethod::Post,
            url,
            headers,
            body: Some(r#"{"state":"enabled"}"#.to_string()),
            follow_redirects: true,
        };
        if let Ok(response) = http.request(request, DEFAULT_TOKEN_TIMEOUT_MS).await {
            let _ = response.ok();
        }
    }
}

#[expect(
    clippy::struct_field_names,
    reason = "field names mirror the TS `DeviceCodeResponse` wire payload; renaming is a contract change"
)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval: u64,
    expires_in: u64,
}

async fn start_device_flow(http: &ReqwestProviderHttp, domain: &str) -> Result<DeviceCode, String> {
    let urls = urls_for(domain);
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([("client_id", COPILOT_CLIENT_ID), ("scope", DEVICE_SCOPE)])
        .finish();
    let response = http
        .request(
            ProviderHttpRequest {
                method: ProviderHttpMethod::Post,
                url: urls.device_code_url,
                headers: vec![
                    ("Accept".to_string(), "application/json".to_string()),
                    (
                        "Content-Type".to_string(),
                        "application/x-www-form-urlencoded".to_string(),
                    ),
                    (
                        "User-Agent".to_string(),
                        COPILOT_CLIENT_USER_AGENT.to_string(),
                    ),
                ],
                body: Some(body),
                follow_redirects: true,
            },
            DEFAULT_TOKEN_TIMEOUT_MS,
        )
        .await?;
    if !response.ok() {
        // TS `fetchJson` throws the `status statusText: text` form.
        return Err(format!(
            "{} {}: {}",
            response.status,
            status_text(response.status),
            response.body
        ));
    }
    let json: serde_json::Value = serde_json::from_str(&response.body)
        .map_err(|_| "Invalid device code response".to_string())?;
    let field = |name: &str| {
        json.get(name)
            .cloned()
            .ok_or_else(|| "Invalid device code response fields".to_string())
    };
    let device_code = field("device_code")?
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Invalid device code response fields".to_string())?
        .to_string();
    let user_code = field("user_code")?
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Invalid device code response fields".to_string())?
        .to_string();
    let verification_uri = field("verification_uri")?
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Invalid device code response fields".to_string())?
        .to_string();
    let interval = field("interval")?
        .as_f64()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .ok_or_else(|| "Invalid device code response fields".to_string())?;
    let expires_in = field("expires_in")?
        .as_f64()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .ok_or_else(|| "Invalid device code response fields".to_string())?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the device-flow wire sends integer second counts as JSON numbers; u64 seconds is the port's unit"
    )]
    let interval_seconds = interval as u64;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the device-flow wire sends integer second counts as JSON numbers; u64 seconds is the port's unit"
    )]
    let expires_in_seconds = expires_in as u64;
    Ok(DeviceCode {
        device_code,
        user_code,
        verification_uri,
        interval: interval_seconds,
        expires_in: expires_in_seconds,
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "long by design: mirrors the provider's stream shape"
)]
async fn poll_for_github_access_token(
    http: &ReqwestProviderHttp,
    domain: &str,
    device: &DeviceCode,
    ui: &dyn OAuthLoginUi,
) -> Result<String, String> {
    let urls = urls_for(domain);
    let deadline = std::time::Instant::now() + Duration::from_secs(device.expires_in);
    let mut interval_ms = (device.interval * 1000).max(1000);
    let mut interval_multiplier = INITIAL_POLL_INTERVAL_MULTIPLIER;
    let mut slow_down_responses = 0;
    while std::time::Instant::now() < deadline {
        if ui.is_cancelled() {
            return Err(LOGIN_CANCELLED.to_string());
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "backoff math: u64 ms -> f64 scaling -> u64 ms, capped by the u128 deadline remainder"
        )]
        let wait_ms = ((interval_ms as f64 * interval_multiplier).ceil() as u64)
            .min(remaining.as_millis() as u64);
        cancel_aware_sleep(ui, Duration::from_millis(wait_ms)).await?;

        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("client_id", COPILOT_CLIENT_ID),
                ("device_code", device.device_code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .finish();
        let response = http
            .request(
                ProviderHttpRequest {
                    method: ProviderHttpMethod::Post,
                    url: urls.access_token_url.clone(),
                    headers: vec![
                        ("Accept".to_string(), "application/json".to_string()),
                        (
                            "Content-Type".to_string(),
                            "application/x-www-form-urlencoded".to_string(),
                        ),
                        (
                            "User-Agent".to_string(),
                            COPILOT_CLIENT_USER_AGENT.to_string(),
                        ),
                    ],
                    body: Some(body),
                    follow_redirects: true,
                },
                DEFAULT_TOKEN_TIMEOUT_MS,
            )
            .await?;
        if !response.ok() {
            return Err(format!(
                "{} {}: {}",
                response.status,
                status_text(response.status),
                response.body
            ));
        }
        let json: serde_json::Value = serde_json::from_str(&response.body)
            .map_err(|_| "Invalid device code response".to_string())?;
        if let Some(access_token) = json
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .filter(|token| !token.is_empty())
        {
            return Ok(access_token.to_string());
        }
        let error = json
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        match error.as_str() {
            "authorization_pending" => {}
            "slow_down" => {
                slow_down_responses += 1;
                let advertised = json
                    .get("interval")
                    .and_then(serde_json::Value::as_f64)
                    .filter(|seconds| *seconds > 0.0);
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the advertised slow_down interval is a wire f64 second count; u64 ms is the poll's unit"
                )]
                let advertised_ms = advertised.map_or((interval_ms + 5000).max(1000), |seconds| {
                    (seconds * 1000.0) as u64
                });
                interval_ms = advertised_ms;
                interval_multiplier = SLOW_DOWN_POLL_INTERVAL_MULTIPLIER;
            }
            other => {
                let description = json
                    .get("error_description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let suffix = if description.is_empty() {
                    String::new()
                } else {
                    format!(": {description}")
                };
                return Err(format!("Device flow failed: {other}{suffix}"));
            }
        }
    }
    if slow_down_responses > 0 {
        return Err("Device flow timed out after one or more slow_down responses. This is often caused by clock drift in WSL or VM environments. Please sync or restart the VM clock and try again.".to_string());
    }
    Err("Device flow timed out".to_string())
}

/// The cooperative cancel flag ends the wait mid-sleep.
async fn cancel_aware_sleep(ui: &dyn OAuthLoginUi, total: Duration) -> Result<(), String> {
    let deadline = std::time::Instant::now() + total;
    loop {
        if ui.is_cancelled() {
            return Err(LOGIN_CANCELLED.to_string());
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        tokio::time::sleep(remaining.min(CANCEL_POLL_INTERVAL)).await;
    }
}

fn status_text(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}
