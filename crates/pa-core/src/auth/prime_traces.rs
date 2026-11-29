//! Prime Agent Traces login: the `agent_traces` scope check and the RSA browser challenge
//! yielding a trace-write key, plus the prime-cli reuse tried first. The interactive surface
//! lives in the composition root.

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use rsa::pkcs8::EncodePublicKey;
use serde_json::{Value, json};

use super::prime_inference::{
    DEFAULT_PRIME_API_BASE_URL,
    DEFAULT_PRIME_FRONTEND_URL,
    DEFAULT_REQUEST_TIMEOUT_MS,
    PrimeAccessError,
    PrimeHttp,
    check_prime_scope_access,
    normalize_base_url,
    read_prime_cli_config,
    read_response_message,
};

pub const PRIME_AGENT_TRACES_PROVIDER_ID: &str = "prime-agent-traces";
pub const PRIME_AGENT_TRACES_PROVIDER_NAME: &str = "Prime Agent Traces";
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 5_000;

/// The override (or the env key) normalized, else the platform default.
pub fn resolve_prime_agent_traces_base_url(base_url: Option<&str>) -> String {
    let override_url = base_url
        .map(str::to_string)
        .or_else(|| std::env::var("PRIME_AGENT_TRACES_BASE_URL").ok());
    normalize_base_url(override_url.as_deref())
}

fn resolve_prime_agent_traces_challenge_config() -> (String, String) {
    (
        resolve_prime_agent_traces_base_url(None),
        DEFAULT_PRIME_FRONTEND_URL.to_string(),
    )
}

/// The stored or pasted key must carry the `agent_traces` write permission.
///
/// # Errors
///
/// Returns [`PrimeAccessError::Failed`] when the `whoami` request fails or its body is invalid.
pub async fn check_prime_agent_traces_access(
    http: &dyn PrimeHttp,
    base_url: &str,
    api_key: &str,
    timeout_ms: u64,
) -> Result<(), PrimeAccessError> {
    check_prime_scope_access(
        http,
        base_url,
        api_key,
        timeout_ms,
        "agent_traces",
        "agent trace",
    )
    .await
}

/// The challenge URL and the code line (the dialog shows both).
pub struct PrimeAuthInfo {
    pub url: String,
    pub instructions: String,
}

pub struct PrimeAgentTracesCallbacks<'a> {
    pub on_auth: &'a (dyn Fn(&PrimeAuthInfo) + Send + Sync),
    pub on_progress: Option<&'a (dyn Fn(&str) + Send + Sync)>,
}

impl PrimeAgentTracesCallbacks<'_> {
    fn progress(&self, message: &str) {
        if let Some(on_progress) = self.on_progress {
            on_progress(message);
        }
    }
}

pub struct PrimeAgentTracesLoginOptions<'a> {
    pub prime_cli_config_path: Option<&'a Path>,
    pub use_prime_cli_config: bool,
    pub poll_interval_ms: Option<u64>,
    pub request_timeout_ms: Option<u64>,
}

impl<'a> PrimeAgentTracesLoginOptions<'a> {
    #[must_use]
    pub fn new(prime_cli_config_path: Option<&'a Path>) -> Self {
        PrimeAgentTracesLoginOptions {
            prime_cli_config_path,
            use_prime_cli_config: prime_cli_config_path.is_some(),
            poll_interval_ms: None,
            request_timeout_ms: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimeAgentTracesLoginSource {
    PrimeCli,
    Browser,
}

struct PrimeChallenge {
    challenge: String,
    status_auth_token: String,
}

/// POST the public key, read the challenge and the status token.
async fn generate_prime_challenge(
    http: &dyn PrimeHttp,
    base_url: &str,
    public_key: &str,
    timeout_ms: u64,
) -> Result<PrimeChallenge, String> {
    let url = format!("{base_url}/api/v1/auth_challenge/generate");
    let body = json!({"encryptionPublicKey": public_key}).to_string();
    let response = http.post_json(&url, &body, None, timeout_ms).await?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "Failed to generate Prime login challenge: {}",
            read_response_message(response.status, &response.body)
        ));
    }
    let data: Value = serde_json::from_str(&response.body)
        .map_err(|_| "Prime login challenge returned an invalid response".to_string())
        .and_then(|data: Value| {
            data.is_object()
                .then_some(data)
                .ok_or_else(|| "Prime login challenge returned an invalid response".to_string())
        })?;
    let string_field = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let Some(challenge) = string_field("challenge") else {
        return Err("Prime login challenge response missing required fields".to_string());
    };
    let Some(status_auth_token) = string_field("status_auth_token") else {
        return Err("Prime login challenge response missing required fields".to_string());
    };
    Ok(PrimeChallenge {
        challenge,
        status_auth_token,
    })
}

/// Poll the status until the encrypted result lands, then decrypt the
/// API key (RSA-OAEP-SHA256).
async fn poll_prime_challenge_result(
    http: &dyn PrimeHttp,
    base_url: &str,
    challenge: &PrimeChallenge,
    private_key: &rsa::RsaPrivateKey,
    timeout_ms: u64,
    poll_interval_ms: u64,
) -> Result<String, String> {
    loop {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("challenge", &challenge.challenge)
            .finish();
        let status_url = format!("{base_url}/api/v1/auth_challenge/status?{query}");
        let response = http
            .get(&status_url, &challenge.status_auth_token, timeout_ms)
            .await?;
        if response.status == 404 {
            return Err("Prime login challenge expired".to_string());
        }
        if !(200..300).contains(&response.status) {
            return Err(format!(
                "Failed to check Prime login status: {}",
                read_response_message(response.status, &response.body)
            ));
        }
        let data: Value = serde_json::from_str(&response.body)
            .map_err(|_| "Prime login status returned an invalid response".to_string())
            .and_then(|data: Value| {
                data.is_object()
                    .then_some(data)
                    .ok_or_else(|| "Prime login status returned an invalid response".to_string())
            })?;
        if let Some(encrypted) = data
            .get("result")
            .and_then(Value::as_str)
            .filter(|result| !result.is_empty())
        {
            return decrypt_prime_challenge_result(private_key, encrypted);
        }
        tokio::time::sleep(Duration::from_millis(poll_interval_ms)).await;
    }
}

fn decrypt_prime_challenge_result(
    private_key: &rsa::RsaPrivateKey,
    encrypted_result: &str,
) -> Result<String, String> {
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(encrypted_result.as_bytes())
        .map_err(|_| "Prime login challenge result could not be decoded".to_string())?;
    let padding = rsa::Oaep::new::<sha2::Sha256>();
    let decrypted = private_key
        .decrypt(padding, &ciphertext)
        .map_err(|_| "Prime login challenge result could not be decrypted".to_string())?;
    String::from_utf8(decrypted)
        .map_err(|_| "Prime login challenge result is not UTF-8".to_string())
}

/// The code, plus the scope when the arm passes one. A plain sync fn: the
/// serializer's encoding callback is not `Sync`, so naming a local inside the
/// async login would lose `Send`.
fn prime_challenge_query(code: &str, scope: Option<&str>) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("code", code);
    if let Some(scope) = scope {
        serializer.append_pair("scope", scope);
    }
    serializer.finish()
}

/// The keypair, the challenge, the auth URL callback, and the status
/// poll; the scope rides the URL only when the arm passes one.
pub(super) async fn run_prime_browser_login(
    http: &dyn PrimeHttp,
    base_url: &str,
    frontend_url: &str,
    scope: Option<&str>,
    on_auth: &(dyn Fn(&PrimeAuthInfo) + Send + Sync),
    timeout_ms: u64,
    poll_interval_ms: u64,
) -> Result<String, String> {
    let mut rng = rsa::rand_core::OsRng;
    let private_key = rsa::RsaPrivateKey::new(&mut rng, 2048).map_err(|error| error.to_string())?;
    let public_key = private_key
        .to_public_key()
        .to_public_key_pem(rsa::pkcs8::LineEnding::LF)
        .map_err(|error| error.to_string())?;
    let challenge = generate_prime_challenge(http, base_url, &public_key, timeout_ms).await?;
    // TS builds the URL with `URLSearchParams` (space encodes as `+`).
    let query = prime_challenge_query(&challenge.challenge, scope);
    let auth_url = format!("{frontend_url}/dashboard/tokens/challenge?{query}");
    on_auth(&PrimeAuthInfo {
        url: auth_url,
        instructions: format!("Code: {}", challenge.challenge),
    });
    poll_prime_challenge_result(
        http,
        base_url,
        &challenge,
        &private_key,
        timeout_ms,
        poll_interval_ms,
    )
    .await
}

/// The prime-cli credential reuse, then the browser challenge and the final `agent_traces` access
/// check.
///
/// # Errors
///
/// Returns a human-readable error when any access check fails.
pub async fn login_prime_agent_traces(
    http: &dyn PrimeHttp,
    options: &PrimeAgentTracesLoginOptions<'_>,
    callbacks: &PrimeAgentTracesCallbacks<'_>,
) -> Result<(String, PrimeAgentTracesLoginSource), String> {
    let (trace_base_url, frontend_url) = resolve_prime_agent_traces_challenge_config();
    let request_timeout_ms = options
        .request_timeout_ms
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS);
    let poll_interval_ms = options.poll_interval_ms.unwrap_or(DEFAULT_POLL_INTERVAL_MS);
    let candidate = if options.use_prime_cli_config && trace_base_url == DEFAULT_PRIME_API_BASE_URL
    {
        options
            .prime_cli_config_path
            .and_then(read_prime_cli_config)
    } else {
        None
    };
    if let Some(api_key) = candidate.and_then(|config| config.api_key) {
        callbacks.progress("Checking existing Prime CLI credentials...");
        match check_prime_agent_traces_access(
            http,
            DEFAULT_PRIME_API_BASE_URL,
            &api_key,
            request_timeout_ms,
        )
        .await
        {
            Ok(()) => return Ok((api_key, PrimeAgentTracesLoginSource::PrimeCli)),
            Err(PrimeAccessError::Denied(failure)) => callbacks.progress(&format!(
                "Existing Prime CLI key cannot upload Prime Agent traces ({}). Starting browser login...",
                failure.format()
            )),
            Err(PrimeAccessError::Failed(message)) => return Err(message),
        }
    } else {
        callbacks.progress("No Prime CLI API key found. Starting browser login...");
    }
    let api_key = run_prime_browser_login(
        http,
        &trace_base_url,
        &frontend_url,
        // TS passes the scope only on the traces arm; the URL keeps it.
        Some("agent_traces"),
        callbacks.on_auth,
        request_timeout_ms,
        poll_interval_ms,
    )
    .await?;
    callbacks.progress("Checking Prime Agent trace access...");
    match check_prime_agent_traces_access(http, &trace_base_url, &api_key, request_timeout_ms).await
    {
        Ok(()) => Ok((api_key, PrimeAgentTracesLoginSource::Browser)),
        Err(PrimeAccessError::Denied(failure)) => Err(format!(
            "Prime API key does not have Prime Agent trace access ({})",
            failure.format()
        )),
        Err(PrimeAccessError::Failed(message)) => Err(message),
    }
}
