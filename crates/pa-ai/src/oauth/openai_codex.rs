//! The `ChatGPT` (Codex Subscription) OAuth flow: the PKCE request, the
//! localhost callback server raced against the manual paste, the token
//! exchange, and the refresh. Cancellation is cooperative: the surface
//! marks a shared flag on exit; the flow checks it between poll steps.

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use base64::Engine as _;
use rand::Rng;
use sha2::{Digest, Sha256};
use url::Url;

use super::ReqwestCodexHttp;
use super::callback::CodexCallbackServer;
use super::paste::parse_authorization_input;

pub const OPENAI_CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
/// The registered redirect: the callback server's own address.
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const SCOPE: &str = "openid profile email offline_access";
pub const DEFAULT_ORIGINATOR: &str = "pi";
pub const DEFAULT_TOKEN_TIMEOUT_MS: u64 = 30_000;
/// The refresh runs under the auth storage's file lock, which a peer declares stale after 10
/// seconds; the request must fit inside that window.
pub const REFRESH_TIMEOUT_MS: u64 = 8_000;
const AUTH_INSTRUCTIONS: &str = "A browser window should open. Complete login to finish.";
const PROMPT_MESSAGE: &str = "Paste the authorization code (or full redirect URL):";
/// The cancel error the driving surface maps to the silent cancelled outcome.
pub const LOGIN_CANCELLED: &str = "Login cancelled";
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthCredentials {
    pub access: String,
    pub refresh: String,
    /// Wall-clock epoch milliseconds.
    pub expires: i64,
    pub account_id: String,
}

/// The login's UI surface: present the authorization URL, take the
/// manual paste racing the browser callback, and the fallback prompt.
pub trait CodexLoginUi: Send + Sync {
    fn on_auth(&self, url: &str, instructions: &str);
    /// The paste racing the browser callback; resolving `None` cancels
    /// the login.
    fn on_manual_code_input(&self) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send>>>;
    /// The fallback prompt when neither the callback nor the paste
    /// produced a code; resolving `None` cancels the login.
    fn on_prompt(&self, message: &str) -> Pin<Box<dyn Future<Output = Option<String>> + Send>>;
    /// `true` once the pane that mounted the login exited: a task abort
    /// cannot reach a started blocking body, so the pane marks this.
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Race the browser callback against the manual paste, exchange the
/// code, and return the credentials to persist.
///
/// # Errors
///
/// Returns an error when the login is cancelled ([`LOGIN_CANCELLED`]), the
/// paste mismatches, the exchange fails, or the token carries no account id.
pub async fn login_openai_codex(
    http: &ReqwestCodexHttp,
    ui: &dyn CodexLoginUi,
    originator: &str,
) -> Result<OAuthCredentials, String> {
    if ui.is_cancelled() {
        return Err(LOGIN_CANCELLED.to_string());
    }
    let (verifier, challenge) = generate_pkce();
    let state = create_state();
    let url = authorization_url(&challenge, &state, originator);
    let callback = CodexCallbackServer::start(&state).await;
    ui.on_auth(&url, AUTH_INSTRUCTIONS);

    let code = wait_for_code(&callback, ui, &state).await?;
    if ui.is_cancelled() {
        return Err(LOGIN_CANCELLED.to_string());
    }
    let token = exchange_authorization_code(http, &code, &verifier).await?;
    let account_id = account_id_of(&token.access)?;
    Ok(OAuthCredentials {
        access: token.access,
        refresh: token.refresh,
        expires: token.expires,
        account_id,
    })
}

/// Refresh an expired credential.
///
/// # Errors
///
/// Returns an error when the token refresh fails or the fresh access token carries no account id.
pub async fn refresh_openai_codex_token(
    http: &ReqwestCodexHttp,
    refresh_token: &str,
) -> Result<OAuthCredentials, String> {
    let token = refresh_access_token(http, refresh_token).await?;
    let account_id = account_id_of(&token.access)?;
    Ok(OAuthCredentials {
        access: token.access,
        refresh: token.refresh,
        expires: token.expires,
        account_id,
    })
}

struct TokenSuccess {
    access: String,
    refresh: String,
    expires: i64,
}

async fn wait_for_code(
    callback: &CodexCallbackServer,
    ui: &dyn CodexLoginUi,
    state: &str,
) -> Result<String, String> {
    let manual = ui.on_manual_code_input();
    let manual_available = manual.is_some();
    let manual_answer = async {
        match manual {
            Some(future) => future.await,
            None => std::future::pending::<Option<String>>().await,
        }
    };
    tokio::pin!(manual_answer);
    let wait = callback.wait_for_code();
    tokio::pin!(wait);
    let mut tick = tokio::time::interval(CANCEL_POLL_INTERVAL);
    let raced = loop {
        if ui.is_cancelled() {
            return Err(LOGIN_CANCELLED.to_string());
        }
        tokio::select! {
            _ = tick.tick() => {}
            code = &mut wait => break CallbackOutcome::Code(code.map(|code| code.code)),
            answer = &mut manual_answer => break CallbackOutcome::Manual(answer),
        }
    };
    let code: Option<String> = match raced {
        CallbackOutcome::Code(Some(code)) => Some(code),
        // A settled-empty wait (a bind failure leaves the dead server).
        CallbackOutcome::Code(None) => {
            if manual_available {
                match answer_or_cancelled(ui, manual_answer).await {
                    Ok(Some(input)) => parse_paste(&input, state)?,
                    Ok(None) | Err(_) => return Err(LOGIN_CANCELLED.to_string()),
                }
            } else {
                None
            }
        }
        CallbackOutcome::Manual(None) => return Err(LOGIN_CANCELLED.to_string()),
        CallbackOutcome::Manual(Some(input)) => parse_paste(&input, state)?,
    };
    if let Some(code) = code {
        return Ok(code);
    }
    let answer = answer_or_cancelled(ui, ui.on_prompt(PROMPT_MESSAGE)).await?;
    let input = answer.ok_or_else(|| LOGIN_CANCELLED.to_string())?;
    parse_paste(&input, state)?.ok_or_else(|| "Missing authorization code".to_string())
}

/// Await one answer while re-checking the cancel flag: the surface may
/// exit without ever answering.
async fn answer_or_cancelled<T>(
    ui: &dyn CodexLoginUi,
    answer: impl Future<Output = T>,
) -> Result<T, String> {
    tokio::pin!(answer);
    let mut tick = tokio::time::interval(CANCEL_POLL_INTERVAL);
    loop {
        if ui.is_cancelled() {
            return Err(LOGIN_CANCELLED.to_string());
        }
        tokio::select! {
            _ = tick.tick() => {}
            output = &mut answer => return Ok(output),
        }
    }
}

fn parse_paste(input: &str, expected_state: &str) -> Result<Option<String>, String> {
    let (code, echoed) = parse_authorization_input(input);
    if let Some(echoed) = echoed
        && echoed != expected_state
    {
        return Err("State mismatch".to_string());
    }
    Ok(code)
}

enum CallbackOutcome {
    /// The code, or `None` on a settled-empty wait (a dead server).
    Code(Option<String>),
    /// The paste input, or `None` when cancelled.
    Manual(Option<String>),
}

/// The verifier is the token-exchange secret; the challenge travels in
/// the authorization URL.
fn generate_pkce() -> (String, String) {
    let verifier = base64url(&random_bytes(32));
    let challenge = base64url(Sha256::digest(verifier.as_bytes()).as_slice());
    (verifier, challenge)
}

/// A random, hex CSRF `state`.
fn create_state() -> String {
    let mut state = String::with_capacity(32);
    for byte in random_bytes(16) {
        let _ = write!(state, "{byte:02x}");
    }
    state
}

fn random_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    rand::thread_rng().fill(&mut bytes[..]);
    bytes
}

fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn authorization_url(challenge: &str, state: &str, originator: &str) -> String {
    let mut url = Url::parse(AUTHORIZE_URL).expect("the authorize url parses");
    for (name, value) in [
        ("response_type", "code"),
        ("client_id", OPENAI_CODEX_CLIENT_ID),
        ("redirect_uri", REDIRECT_URI),
        ("scope", SCOPE),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", originator),
    ] {
        url.query_pairs_mut().append_pair(name, value);
    }
    url.to_string()
}

/// The provider's own extraction is the one owner of the claim path.
fn account_id_of(access_token: &str) -> Result<String, String> {
    crate::providers::openai_codex_responses::request::extract_account_id(access_token)
        .map_err(|_| "Failed to extract accountId from token".to_string())
}

async fn token_post_bounded(
    http: &ReqwestCodexHttp,
    params: &[(&str, &str)],
    label: &str,
    timeout_ms: u64,
) -> Result<TokenSuccess, String> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params.iter().map(|(key, value)| (*key, *value)))
        .finish();
    let response = http
        .post_form(TOKEN_URL, &body, timeout_ms)
        .await
        .map_err(|message| format!("OpenAI Codex token {label} error: {message}"))?;
    if !response.ok() {
        // TS falls back to `response.statusText` when the body is empty.
        let text = if response.body.is_empty() {
            format!("HTTP {}", response.status)
        } else {
            response.body.clone()
        };
        return Err(format!(
            "OpenAI Codex token {label} failed ({}): {text}",
            response.status
        ));
    }
    let json: serde_json::Value = serde_json::from_str(&response.body)
        .map_err(|_| format!("OpenAI Codex token {label} response is not valid JSON"))?;
    // A malformed SUCCESS body can echo credentials back: the errors name
    // the missing field, never the response body.
    let Some(access) = json
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return Err(format!(
            "OpenAI Codex token {label} response missing field: access_token"
        ));
    };
    let Some(refresh) = json
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return Err(format!(
            "OpenAI Codex token {label} response missing field: refresh_token"
        ));
    };
    let Some(expires_in) = json.get("expires_in").and_then(serde_json::Value::as_f64) else {
        return Err(format!(
            "OpenAI Codex token {label} response missing field: expires_in"
        ));
    };
    if !expires_in.is_finite() {
        // A NaN/`inf` lifetime is not a lifetime (TS's arithmetic yields
        // a never-expiring credential; the port refuses it).
        return Err(format!(
            "OpenAI Codex token {label} response missing field: expires_in"
        ));
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "epoch millis fit i64 for ~292 million years"
    )]
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(i64::MAX, |elapsed| elapsed.as_millis() as i64);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "saturating: an oversized `expires_in` cannot overflow the sum. The wire's expires_in is a second count read through JSON f64; i64 ms is the credentials' convention"
    )]
    let expires = now.saturating_add((expires_in * 1000.0) as i64);
    Ok(TokenSuccess {
        access: access.to_string(),
        refresh: refresh.to_string(),
        expires,
    })
}

async fn exchange_authorization_code(
    http: &ReqwestCodexHttp,
    code: &str,
    verifier: &str,
) -> Result<TokenSuccess, String> {
    token_post_bounded(
        http,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", OPENAI_CODEX_CLIENT_ID),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", REDIRECT_URI),
        ],
        "exchange",
        DEFAULT_TOKEN_TIMEOUT_MS,
    )
    .await
}

async fn refresh_access_token(
    http: &ReqwestCodexHttp,
    refresh_token: &str,
) -> Result<TokenSuccess, String> {
    token_post_bounded(
        http,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", OPENAI_CODEX_CLIENT_ID),
        ],
        "refresh",
        REFRESH_TIMEOUT_MS,
    )
    .await
}
