//! The xAI (Grok) OAuth flow: the device-code flow with strict response
//! validation (https-only verification URI, typed fields, bounded
//! `expires_in`), the `slow_down` backoff, and a refresh that keeps the
//! prior refresh token when the endpoint omits one.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use url::Url;

use super::provider_http::{ProviderHttpMethod, ProviderHttpRequest, ReqwestProviderHttp};
use super::types::OAuthLoginUi;

pub const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
const TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
pub const REQUEST_TIMEOUT_MS: u64 = 30_000;
/// The credential's expiry skew, capped at half the token's lifetime.
const REFRESH_SKEW_MS: i64 = 5 * 60 * 1000;
/// The poll interval when the response carries none.
const DEFAULT_POLL_INTERVAL_MS: u64 = 5000;
/// The refresh runs under the auth store's file lock, which a peer declares stale after 10 seconds;
/// the request must fit inside that window.
pub const REFRESH_TIMEOUT_MS: u64 = 8_000;
/// The cancel error the driving surface maps to the silent cancelled outcome.
pub const LOGIN_CANCELLED: &str = "Login cancelled";
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XaiCredentials {
    pub access: String,
    pub refresh: String,
    /// Wall-clock epoch milliseconds.
    pub expires: i64,
}

/// The status plus the parsed body (an empty object when the body is
/// not one).
struct XaiResponse {
    ok: bool,
    status: u16,
    body: serde_json::Map<String, serde_json::Value>,
}

/// The device authorization, the user code, and the token poll.
///
/// # Errors
///
/// Returns an error when the login is cancelled ([`LOGIN_CANCELLED`]), the device
/// authorization fails, the code expires, or the token response fails validation.
#[expect(
    clippy::too_many_lines,
    reason = "the device flow reads top to bottom (authorize, show the code, poll), with each wire-unit cast's reason inline"
)]
pub async fn login_xai(
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
) -> Result<XaiCredentials, String> {
    if ui.is_cancelled() {
        return Err(LOGIN_CANCELLED.to_string());
    }
    let response = post_form(
        http,
        ui,
        DEVICE_CODE_URL,
        &[
            ("client_id", XAI_CLIENT_ID),
            ("scope", SCOPE),
            ("referrer", "pi"),
        ],
        REQUEST_TIMEOUT_MS,
    )
    .await?;
    if !response.ok {
        return Err(request_failure("device authorization", &response));
    }
    let device_code = required_string(&response.body, "device_code")?;
    let user_code = required_string(&response.body, "user_code")?;
    if user_code.is_empty()
        || !user_code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err("Invalid xAI OAuth response field: user_code".to_string());
    }
    let verification_uri_raw = required_string(&response.body, "verification_uri")?;
    let url = verification_uri(&verification_uri_raw)?;
    let expires_in = positive_seconds(response.body.get("expires_in"))?;
    #[expect(
        clippy::cast_sign_loss,
        reason = "expires_in is positive_seconds' filtered positive second count; u64 is Duration's unit"
    )]
    let deadline = std::time::Instant::now() + Duration::from_secs(expires_in as u64);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the wire's interval is a positive f64 second count; u64 ms is the poll's unit"
    )]
    let mut interval_ms = response
        .body
        .get("interval")
        .and_then(serde_json::Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map_or(DEFAULT_POLL_INTERVAL_MS, |seconds| {
            ((seconds * 1000.0) as u64).max(1000)
        });
    ui.on_auth(&url, Some(&format!("Enter code: {user_code}")));

    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        cancel_aware_sleep(ui, remaining.min(Duration::from_millis(interval_ms))).await?;
        if std::time::Instant::now() >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the remaining deadline (u128 millis) fits u64 comfortably; u64 ms is the request timeout's unit"
        )]
        let token = post_form(
            http,
            ui,
            TOKEN_URL,
            &[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", XAI_CLIENT_ID),
                ("device_code", device_code.as_str()),
            ],
            remaining.as_millis() as u64,
        )
        .await?;
        if token.ok {
            return credentials_from_response(&token.body, None);
        }
        match token.body.get("error").and_then(serde_json::Value::as_str) {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the slow_down bump is a positive wire f64 second count; u64 ms is the poll's unit"
                )]
                let next = token
                    .body
                    .get("interval")
                    .and_then(serde_json::Value::as_f64)
                    .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                    .map(|seconds| (seconds * 1000.0) as u64);
                interval_ms = match next {
                    Some(next_ms) => (interval_ms + 5000).max(next_ms),
                    None => interval_ms + 5000,
                };
            }
            Some("access_denied" | "authorization_denied") => {
                return Err("xAI device authorization was denied".to_string());
            }
            Some("expired_token") => {
                return Err("xAI device code expired; sign in again".to_string());
            }
            _ => return Err(request_failure("device token polling", &token)),
        }
    }
    Err("xAI device code expired; sign in again".to_string())
}

/// Refresh an expired credential.
///
/// # Errors
///
/// Returns an error when the token refresh fails.
pub async fn refresh_xai_token(
    http: &ReqwestProviderHttp,
    refresh_token: &str,
) -> Result<XaiCredentials, String> {
    let response = post_form(
        http,
        &NoCancel,
        TOKEN_URL,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", XAI_CLIENT_ID),
            ("refresh_token", refresh_token),
        ],
        REFRESH_TIMEOUT_MS,
    )
    .await?;
    if !response.ok {
        return Err(request_failure("token refresh", &response));
    }
    credentials_from_response(&response.body, Some(refresh_token))
}

/// The refresh runs detached from any interactive surface.
struct NoCancel;

impl OAuthLoginUi for NoCancel {
    fn on_auth(&self, _url: &str, _instructions: Option<&str>) {}
    fn on_prompt(
        &self,
        _prompt: &super::types::OAuthPrompt,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        Box::pin(std::future::pending())
    }
    fn on_progress(&self, _message: &str) {}
    fn on_manual_code_input(
        &self,
    ) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send + '_>>> {
        None
    }
}

async fn post_form(
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
    url: &str,
    fields: &[(&str, &str)],
    timeout_ms: u64,
) -> Result<XaiResponse, String> {
    if ui.is_cancelled() {
        return Err(LOGIN_CANCELLED.to_string());
    }
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().map(|(key, value)| (*key, *value)))
        .finish();
    let response = http
        .request(
            ProviderHttpRequest {
                method: ProviderHttpMethod::Post,
                url: url.to_string(),
                headers: vec![
                    ("Accept".to_string(), "application/json".to_string()),
                    (
                        "Content-Type".to_string(),
                        "application/x-www-form-urlencoded".to_string(),
                    ),
                ],
                body: Some(body),
                // TS `redirect: "error"`: a redirected request fails.
                follow_redirects: false,
            },
            timeout_ms.min(REQUEST_TIMEOUT_MS),
        )
        .await
        .map_err(|message| {
            if message.contains("timed out") {
                "xAI OAuth request timed out. Try signing in again.".to_string()
            } else {
                "xAI OAuth request failed. Check your connection and try again.".to_string()
            }
        })?;
    if ui.is_cancelled() {
        return Err(LOGIN_CANCELLED.to_string());
    }
    let parsed: serde_json::Value = serde_json::from_str(&response.body)
        .map_err(|_| format!("xAI OAuth returned invalid JSON (HTTP {})", response.status))?;
    let body = match parsed {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    Ok(XaiResponse {
        ok: response.ok(),
        status: response.status,
        body,
    })
}

fn request_failure(action: &str, response: &XaiResponse) -> String {
    let suffix = if response
        .body
        .get("error")
        .and_then(serde_json::Value::as_str)
        == Some("invalid_grant")
    {
        ": authorization expired or revoked; sign in again"
    } else {
        ""
    };
    format!(
        "xAI OAuth {action} failed (HTTP {}){suffix}",
        response.status
    )
}

fn credentials_from_response(
    body: &serde_json::Map<String, serde_json::Value>,
    previous_refresh: Option<&str>,
) -> Result<XaiCredentials, String> {
    let access = required_string(body, "access_token")?;
    let refresh = match body.get("refresh_token") {
        None => previous_refresh
            .map(str::to_string)
            .ok_or_else(|| "Invalid xAI OAuth response field: refresh_token".to_string())?,
        Some(value) => value
            .as_str()
            .filter(|token| !token.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| "Invalid xAI OAuth response field: refresh_token".to_string())?,
    };
    let lifetime_ms = positive_seconds(body.get("expires_in").or(Some(&serde_json::json!(3600))))?
        .saturating_mul(1000);
    Ok(XaiCredentials {
        access,
        refresh,
        // Saturating: a hostile `expires_in` must not overflow the sum.
        expires: now_ms()
            .saturating_add(lifetime_ms)
            .saturating_sub(REFRESH_SKEW_MS.min(lifetime_ms / 2)),
    })
}

fn required_string(
    body: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Result<String, String> {
    body.get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("Invalid xAI OAuth response field: {field}"))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the wire's expires_in is an integer second count read through JSON f64; i64 is the port's unit"
)]
fn positive_seconds(value: Option<&serde_json::Value>) -> Result<i64, String> {
    let seconds = value
        .and_then(serde_json::Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .ok_or_else(|| "Invalid xAI OAuth response field: expires_in".to_string())?;
    Ok(seconds as i64)
}

/// A parsed https URL without credentials or control characters.
fn verification_uri(raw: &str) -> Result<String, String> {
    let url = Url::parse(raw)
        .map_err(|_| "Untrusted verification URI in xAI OAuth response".to_string())?;
    let untrusted = |url: &Url| -> bool {
        url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || raw
                .chars()
                .any(|c| c <= '\u{20}' || ('\u{7f}'..='\u{9f}').contains(&c))
    };
    if untrusted(&url) {
        return Err("Untrusted verification URI in xAI OAuth response".to_string());
    }
    Ok(url.to_string())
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

#[expect(
    clippy::cast_possible_truncation,
    reason = "epoch millis fit i64 for ~292 million years"
)]
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(i64::MAX, |elapsed| elapsed.as_millis() as i64)
}
