//! The Anthropic (Claude Pro/Max) OAuth flow: the PKCE request, the
//! localhost callback server raced against the manual paste, the JSON
//! token exchange, and the refresh. The TS flow doubles its PKCE
//! verifier as the OAuth `state` — kept for wire parity.

use std::time::Duration;

use serde_json::json;
use url::Url;

use super::anthropic_callback::{AnthropicCallbackServer, CallbackCode, REDIRECT_URI};
use super::paste::parse_authorization_input;
use super::pkce::generate_pkce;
use super::provider_http::{ProviderHttpMethod, ProviderHttpRequest, ReqwestProviderHttp};
use super::types::{OAuthLoginUi, OAuthPrompt};

/// TS stores the id base64-encoded; the decoded value is the wire
/// value.
pub const ANTHROPIC_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
pub const DEFAULT_TOKEN_TIMEOUT_MS: u64 = 30_000;
const EXPIRY_SKEW_MS: i64 = 5 * 60 * 1000;
/// The refresh runs under the auth store's file lock, which a peer declares stale after 10 seconds;
/// the request must fit inside that window.
pub const REFRESH_TIMEOUT_MS: u64 = 8_000;
const AUTH_INSTRUCTIONS: &str = "Complete login in your browser. If the browser is on another machine, paste the final redirect URL here.";
const PROMPT_MESSAGE: &str = "Paste the authorization code or full redirect URL:";
/// The cancel error the driving surface maps to the silent cancelled outcome.
pub const LOGIN_CANCELLED: &str = "Login cancelled";
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicCredentials {
    pub access: String,
    pub refresh: String,
    /// Wall-clock epoch milliseconds.
    pub expires: i64,
}

/// Race the browser callback against the manual paste, exchange the
/// code, and return the credentials to persist.
///
/// # Errors
///
/// Returns an error when the port cannot be bound, the login is cancelled
/// ([`LOGIN_CANCELLED`]), the paste mismatches, or the exchange fails.
pub async fn login_anthropic(
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
) -> Result<AnthropicCredentials, String> {
    if ui.is_cancelled() {
        return Err(LOGIN_CANCELLED.to_string());
    }
    let (verifier, challenge) = generate_pkce();
    let server = AnthropicCallbackServer::start(&verifier)?;
    login_with_server(http, ui, &server, &verifier, &challenge).await
}

/// The flow after the bind: present the URL, race the callback against
/// the paste, exchange the code. `server` listens with `verifier` as
/// its state.
async fn login_with_server(
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
    server: &AnthropicCallbackServer,
    verifier: &str,
    challenge: &str,
) -> Result<AnthropicCredentials, String> {
    ui.on_auth(
        &authorization_url(challenge, verifier),
        Some(AUTH_INSTRUCTIONS),
    );
    let code = wait_for_code(server, ui, verifier).await?;
    if ui.is_cancelled() {
        return Err(LOGIN_CANCELLED.to_string());
    }
    ui.on_progress("Exchanging authorization code for tokens...");
    exchange_authorization_code(http, &code, verifier).await
}

/// Refresh an expired credential.
///
/// # Errors
///
/// Returns an error when the token refresh fails.
pub async fn refresh_anthropic_token(
    http: &ReqwestProviderHttp,
    refresh_token: &str,
) -> Result<AnthropicCredentials, String> {
    let body = json!({
        "grant_type": "refresh_token",
        "client_id": ANTHROPIC_CLIENT_ID,
        "refresh_token": refresh_token,
    })
    .to_string();
    let token = json_token_request(
        http,
        TOKEN_URL,
        &body,
        "Anthropic token refresh",
        REFRESH_TIMEOUT_MS,
        "",
    )
    .await?;
    Ok(credentials_from(token))
}

fn authorization_url(challenge: &str, verifier: &str) -> String {
    let mut url = Url::parse(AUTHORIZE_URL).expect("the authorize url parses");
    for (name, value) in [
        ("code", "true"),
        ("client_id", ANTHROPIC_CLIENT_ID),
        ("response_type", "code"),
        ("redirect_uri", REDIRECT_URI),
        ("scope", SCOPES),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", verifier),
    ] {
        url.query_pairs_mut().append_pair(name, value);
    }
    url.to_string()
}

async fn wait_for_code(
    server: &AnthropicCallbackServer,
    ui: &dyn OAuthLoginUi,
    verifier: &str,
) -> Result<CallbackCode, String> {
    let manual = ui.on_manual_code_input();
    let manual_available = manual.is_some();
    let manual_answer = async {
        match manual {
            Some(future) => future.await,
            None => std::future::pending::<Option<String>>().await,
        }
    };
    tokio::pin!(manual_answer);
    // The browser redirect wins over a late manual paste: the manual
    // answer only cancels the server's wait (TS `server.cancelWait`).
    let wait = server.wait_for_code();
    tokio::pin!(wait);
    let mut tick = tokio::time::interval(CANCEL_POLL_INTERVAL);
    let raced = loop {
        if ui.is_cancelled() {
            return Err(LOGIN_CANCELLED.to_string());
        }
        tokio::select! {
            _ = tick.tick() => {}
            code = &mut wait => break RaceOutcome::Callback(code),
            answer = &mut manual_answer => break RaceOutcome::Manual(answer),
        }
    };
    let code: Option<CallbackCode> = match raced {
        RaceOutcome::Callback(Some(code)) => Some(code),
        RaceOutcome::Callback(None) => {
            if manual_available {
                match manual_answer.await {
                    None => return Err(LOGIN_CANCELLED.to_string()),
                    Some(input) => parse_paste(&input, verifier)?,
                }
            } else {
                None
            }
        }
        RaceOutcome::Manual(None) => return Err(LOGIN_CANCELLED.to_string()),
        RaceOutcome::Manual(Some(input)) => parse_paste(&input, verifier)?,
    };
    if let Some(code) = code {
        return Ok(code);
    }
    let answer = ui
        .on_prompt(&OAuthPrompt {
            message: PROMPT_MESSAGE.to_string(),
            placeholder: Some(REDIRECT_URI.to_string()),
            allow_empty: false,
        })
        .await;
    let input = answer.ok_or_else(|| LOGIN_CANCELLED.to_string())?;
    parse_paste(&input, verifier)?.ok_or_else(|| "Missing authorization code".to_string())
}

enum RaceOutcome {
    /// The code, or `None` on a settled-empty wait.
    Callback(Option<CallbackCode>),
    /// The paste input, or `None` when cancelled.
    Manual(Option<String>),
}

fn parse_paste(input: &str, verifier: &str) -> Result<Option<CallbackCode>, String> {
    let (code, echoed) = parse_authorization_input(input);
    if let Some(echoed) = &echoed
        && echoed != verifier
    {
        return Err("OAuth state mismatch".to_string());
    }
    Ok(code.map(|code| CallbackCode {
        code,
        state: echoed.unwrap_or_else(|| verifier.to_string()),
    }))
}

struct TokenResponse {
    access: String,
    refresh: String,
    expires_in: i64,
}

fn credentials_from(token: TokenResponse) -> AnthropicCredentials {
    // Saturating: a hostile `expires_in` must not overflow the sum.
    AnthropicCredentials {
        access: token.access,
        refresh: token.refresh,
        expires: now_ms()
            .saturating_add(token.expires_in.saturating_mul(1000))
            .saturating_sub(EXPIRY_SKEW_MS),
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

async fn exchange_authorization_code(
    http: &ReqwestProviderHttp,
    code: &CallbackCode,
    verifier: &str,
) -> Result<AnthropicCredentials, String> {
    let body = json!({
        "grant_type": "authorization_code",
        "client_id": ANTHROPIC_CLIENT_ID,
        "code": code.code,
        "state": code.state,
        "redirect_uri": REDIRECT_URI,
        "code_verifier": verifier,
    })
    .to_string();
    let token = json_token_request(
        http,
        TOKEN_URL,
        &body,
        "Token exchange",
        DEFAULT_TOKEN_TIMEOUT_MS,
        &format!(" redirect_uri={REDIRECT_URI}; response_type=authorization_code;"),
    )
    .await?;
    Ok(credentials_from(token))
}

/// One JSON token POST through the TS error wrappers (`Error: <message>` heads). A missing field is
/// this port's explicit error where TS would persist an unusable credential.
async fn json_token_request(
    http: &ReqwestProviderHttp,
    url: &str,
    body: &str,
    label: &str,
    timeout_ms: u64,
    wire_context: &str,
) -> Result<TokenResponse, String> {
    let response = post_json(http, url, body, timeout_ms)
        .await
        .map_err(|message| {
            format!("{label} request failed. url={url};{wire_context} details={message}")
        })?;
    if !response.ok() {
        return Err(format!(
            "{label} request failed. url={url};{wire_context} details=Error: HTTP request failed. status={}; url={url}; body={}",
            response.status, response.body
        ));
    }
    let json: serde_json::Value = serde_json::from_str(&response.body).map_err(|error| {
        format!("{label} returned invalid JSON. url={url}; details=Error: {error}")
    })?;
    // A malformed SUCCESS body can echo credentials back: the errors name
    // the missing field, never the response body.
    let access = json
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| format!("{label} response missing field: access_token"))?
        .to_string();
    let refresh = json
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| format!("{label} response missing field: refresh_token"))?
        .to_string();
    let expires_in = json
        .get("expires_in")
        .and_then(serde_json::Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .ok_or_else(|| format!("{label} response missing field: expires_in"))?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the wire's expires_in is an integer second count read through JSON f64; the i64 truncation is the port's convention"
    )]
    let expires_in_seconds = expires_in as i64;
    Ok(TokenResponse {
        access,
        refresh,
        expires_in: expires_in_seconds,
    })
}

async fn post_json(
    http: &ReqwestProviderHttp,
    url: &str,
    body: &str,
    timeout_ms: u64,
) -> Result<super::provider_http::ProviderHttpResponse, String> {
    http.request(
        ProviderHttpRequest {
            method: ProviderHttpMethod::Post,
            url: url.to_string(),
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Accept".to_string(), "application/json".to_string()),
            ],
            body: Some(body.to_string()),
            follow_redirects: true,
        },
        timeout_ms,
    )
    .await
}
