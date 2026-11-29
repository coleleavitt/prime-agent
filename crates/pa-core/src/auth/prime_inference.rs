//! Prime Inference login, API-key surface: the auth endpoints and the production prime-cli config
//! reuse. The login orchestration is `prime_inference_login.rs`'s; the interactive surface lives in
//! the composition root.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use super::types::PrimeTeamCredential;

pub const DEFAULT_PRIME_API_BASE_URL: &str = "https://api.primeintellect.ai";
/// The browser challenge's URL host; the flow itself never opens a
/// browser — the composition root does.
pub const DEFAULT_PRIME_FRONTEND_URL: &str = "https://app.primeintellect.ai";
/// The value the prime-cli config's `inference_url` must carry to count
/// as production.
const DEFAULT_PRIME_INFERENCE_URL: &str = "https://api.pinference.ai/api/v1";
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;

/// The API the access check and team list run against, and the frontend
/// URL the production guard compares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimeInferenceAuthConfig {
    pub base_url: String,
    pub frontend_url: String,
}

impl PrimeInferenceAuthConfig {
    /// The production guard: the prime-cli config is only reused when
    /// both URLs stay stock.
    #[must_use]
    pub fn is_production(&self) -> bool {
        self.base_url == DEFAULT_PRIME_API_BASE_URL
            && self.frontend_url == DEFAULT_PRIME_FRONTEND_URL
    }
}

#[must_use]
pub fn resolve_prime_inference_auth_config() -> PrimeInferenceAuthConfig {
    PrimeInferenceAuthConfig {
        base_url: normalize_base_url(
            std::env::var("PRIME_AGENT_INFERENCE_API_BASE_URL")
                .ok()
                .as_deref(),
        ),
        frontend_url: normalize_url(
            std::env::var("PRIME_AGENT_INFERENCE_FRONTEND_URL")
                .ok()
                .as_deref(),
            DEFAULT_PRIME_FRONTEND_URL,
        ),
    }
}

/// Trim, strip trailing slashes and the `/api/v1` suffix, defaulting to
/// the production API.
pub(super) fn normalize_base_url(value: Option<&str>) -> String {
    let fallback = match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value,
        None => DEFAULT_PRIME_API_BASE_URL,
    };
    fallback
        .trim_end_matches('/')
        .trim_end_matches("/api/v1")
        .trim_end_matches('/')
        .to_string()
}

/// Trim, strip trailing slashes, defaulting to the fallback when empty.
fn normalize_url(value: Option<&str>, fallback: &str) -> String {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value.trim_end_matches('/').to_string(),
        None => fallback.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimeHttpResponse {
    pub status: u16,
    pub body: String,
}

/// The login's injectable HTTP transport (the production default is
/// reqwest); the timeout surfaces as `Prime Inference request timed out`.
pub trait PrimeHttp: Send + Sync {
    fn get(
        &self,
        url: &str,
        api_key: &str,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<PrimeHttpResponse, String>> + Send>>;

    /// The bearer carries the challenge's status token, or is absent for
    /// the generate request.
    fn post_json<'a>(
        &'a self,
        url: &'a str,
        body: &'a str,
        bearer: Option<&'a str>,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<PrimeHttpResponse, String>> + Send + 'a>>;
}

/// The production transport (reqwest, the catalog fetch's shape).
pub struct ReqwestPrimeHttp;

impl PrimeHttp for ReqwestPrimeHttp {
    fn get(
        &self,
        url: &str,
        api_key: &str,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<PrimeHttpResponse, String>> + Send>> {
        let url = url.to_string();
        let api_key = api_key.to_string();
        Box::pin(async move {
            let client = pa_ai::utils::tls::http_client_builder()
                .timeout(Duration::from_millis(timeout_ms))
                .build()
                .map_err(|error| error.to_string())?;
            let response = client
                .get(url)
                .header("authorization", format!("Bearer {api_key}"))
                .header("accept", "application/json")
                .send()
                .await
                .map_err(|error| {
                    if error.is_timeout() {
                        "Prime Inference request timed out".to_string()
                    } else {
                        error.to_string()
                    }
                })?;
            let status = response.status().as_u16();
            let body = response.text().await.map_err(|error| error.to_string())?;
            Ok(PrimeHttpResponse { status, body })
        })
    }

    fn post_json<'a>(
        &'a self,
        url: &'a str,
        body: &'a str,
        bearer: Option<&'a str>,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<PrimeHttpResponse, String>> + Send + 'a>> {
        Box::pin(async move {
            let client = pa_ai::utils::tls::http_client_builder()
                .timeout(Duration::from_millis(timeout_ms))
                .build()
                .map_err(|error| error.to_string())?;
            let mut request = client
                .post(url)
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .body(body.to_string());
            if let Some(bearer) = bearer {
                request = request.header("authorization", format!("Bearer {bearer}"));
            }
            let response = request.send().await.map_err(|error| {
                if error.is_timeout() {
                    "Prime Inference request timed out".to_string()
                } else {
                    error.to_string()
                }
            })?;
            let status = response.status().as_u16();
            let body = response.text().await.map_err(|error| error.to_string())?;
            Ok(PrimeHttpResponse { status, body })
        })
    }
}

/// The prime-cli credential reuse candidate: `team: None` is the
/// personal account.
#[derive(Debug, Clone, PartialEq)]
pub struct PrimeCliConfig {
    pub api_key: Option<String>,
    pub team: Option<PrimeTeamCredential>,
}

/// The default prime-cli config path: `~/.prime/config.json`.
#[must_use]
pub fn default_prime_cli_config_path() -> PathBuf {
    pa_types::platform::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".prime")
        .join("config.json")
}

/// A trimmed, non-empty string field.
pub(super) fn string_field(data: &serde_json::Value, key: &str) -> Option<String> {
    data.as_object()?
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// The error body's `error.message`, `detail`, or `message`, the raw
/// text, or the status phrase.
pub(super) fn read_response_message(status: u16, body: &str) -> String {
    if body.trim().is_empty() {
        return reqwest::StatusCode::from_u16(status)
            .ok()
            .and_then(|status| status.canonical_reason())
            .unwrap_or("Unknown error")
            .to_string();
    }
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(message) = parsed
            .get("error")
            .and_then(|error| string_field(error, "message"))
        {
            return message;
        }
        for field in ["detail", "message"] {
            if let Some(message) = string_field(&parsed, field) {
                return message;
            }
        }
    }
    body.trim().to_string()
}

/// One denial of access: the HTTP status when the API answered, and
/// the response's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimeAccessFailure {
    pub status: Option<u16>,
    pub message: String,
}

impl PrimeAccessFailure {
    /// `HTTP {status}: {message}`; the status prefix drops when the API
    /// never answered.
    #[must_use]
    pub fn format(&self) -> String {
        match self.status {
            Some(status) => format!("HTTP {status}: {}", self.message),
            None => self.message.clone(),
        }
    }
}

/// The access check's error: denial vs failure to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrimeAccessError {
    /// The API denied the key.
    Denied(PrimeAccessFailure),
    /// The check could not run.
    Failed(String),
}

fn parse_prime_team(value: &serde_json::Value) -> Option<PrimeTeamCredential> {
    let team_id = string_field(value, "teamId")?;
    Some(PrimeTeamCredential {
        team_id,
        name: string_field(value, "name").unwrap_or_else(|| "Unknown".to_string()),
        slug: string_field(value, "slug"),
        role: string_field(value, "role"),
        created_at: string_field(value, "createdAt"),
    })
}

/// The stored or pasted key must carry the scope's write permission
/// (the error text names the scope label).
pub(super) async fn check_prime_scope_access(
    http: &dyn PrimeHttp,
    base_url: &str,
    api_key: &str,
    timeout_ms: u64,
    scope_name: &str,
    scope_label: &str,
) -> Result<(), PrimeAccessError> {
    let url = format!("{}/api/v1/user/whoami", normalize_base_url(Some(base_url)));
    let response = http
        .get(&url, api_key, timeout_ms)
        .await
        .map_err(PrimeAccessError::Failed)?;
    if !(200..300).contains(&response.status) {
        return Err(PrimeAccessError::Denied(PrimeAccessFailure {
            status: Some(response.status),
            message: read_response_message(response.status, &response.body),
        }));
    }
    let data: serde_json::Value = serde_json::from_str(&response.body)
        .map_err(|_| {
            PrimeAccessError::Failed("Prime whoami returned an invalid response".to_string())
        })
        .and_then(|data: serde_json::Value| {
            data.is_object().then_some(data).ok_or_else(|| {
                PrimeAccessError::Failed("Prime whoami returned an invalid response".to_string())
            })
        })?;
    let Some(user) = data.get("data").filter(|user| user.is_object()) else {
        return Err(PrimeAccessError::Denied(PrimeAccessFailure {
            status: None,
            message: "Prime whoami response missing user data".to_string(),
        }));
    };
    let Some(scope) = user.get("scope").filter(|scope| scope.is_object()) else {
        return Err(PrimeAccessError::Denied(PrimeAccessFailure {
            status: None,
            message: "Prime token is missing permission scope data".to_string(),
        }));
    };
    let Some(scoped) = scope.get(scope_name).filter(|scoped| scoped.is_object()) else {
        return Err(PrimeAccessError::Denied(PrimeAccessFailure {
            status: None,
            message: format!("Prime token is missing {scope_label} permissions"),
        }));
    };
    if scoped.get("write") != Some(&serde_json::Value::Bool(true)) {
        return Err(PrimeAccessError::Denied(PrimeAccessFailure {
            status: None,
            message: format!("Prime token does not have {scope_label} write permission"),
        }));
    }
    Ok(())
}

/// The `inference`-scope access check.
///
/// # Errors
///
/// Returns [`PrimeAccessError::Failed`] when the `whoami` request fails or its body is invalid.
pub async fn check_prime_inference_access(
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
        "inference",
        "inference",
    )
    .await
}

/// The key's teams, paginated at 100 a page.
///
/// # Errors
///
/// Returns a human-readable error when a team-list request fails.
pub async fn fetch_prime_teams(
    http: &dyn PrimeHttp,
    base_url: &str,
    api_key: &str,
    timeout_ms: u64,
) -> Result<Vec<PrimeTeamCredential>, String> {
    let base_url = normalize_base_url(Some(base_url));
    let mut teams = Vec::new();
    let mut offset: u64 = 0;
    loop {
        let url = format!("{base_url}/api/v1/user/teams?offset={offset}&limit=100");
        let response = http.get(&url, api_key, timeout_ms).await?;
        if !(200..300).contains(&response.status) {
            return Err(format!(
                "Failed to fetch Prime teams: {}",
                read_response_message(response.status, &response.body)
            ));
        }
        let data: serde_json::Value = serde_json::from_str(&response.body)
            .map_err(|_| "Prime teams returned an invalid response".to_string())
            .and_then(|data: serde_json::Value| {
                data.is_object()
                    .then_some(data)
                    .ok_or_else(|| "Prime teams returned an invalid response".to_string())
            })?;
        let Some(batch) = data.get("data").and_then(|data| data.as_array()) else {
            return Err("Prime teams response missing team data".to_string());
        };
        for item in batch {
            if let Some(team) = parse_prime_team(item) {
                teams.push(team);
            }
        }
        let total = data
            .get("total_count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(teams.len() as u64);
        if batch.is_empty() || teams.len() as u64 >= total {
            return Ok(teams);
        }
        offset += 100;
    }
}

/// The prime CLI's saved credential, but only when its URL overrides (if any)
/// stay production. A missing or unparseable file is no candidate, not an error.
pub fn read_prime_cli_config(path: &Path) -> Option<PrimeCliConfig> {
    let content = std::fs::read_to_string(path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&content).ok()?;
    if !parsed.is_object() {
        return None;
    }
    let urls = [
        ("base_url", DEFAULT_PRIME_API_BASE_URL),
        ("frontend_url", DEFAULT_PRIME_FRONTEND_URL),
        ("inference_url", DEFAULT_PRIME_INFERENCE_URL),
    ];
    for (field, expected) in urls {
        if let Some(value) = parsed.get(field) {
            let value = value.as_str().map(str::trim).filter(|v| !v.is_empty())?;
            let normalized = if field == "base_url" {
                normalize_base_url(Some(value))
            } else {
                normalize_url(Some(value), expected)
            };
            if normalized != expected {
                return None;
            }
        }
    }
    let team = string_field(&parsed, "team_id").map(|team_id| PrimeTeamCredential {
        name: string_field(&parsed, "team_name").unwrap_or_else(|| "Prime team".to_string()),
        role: string_field(&parsed, "team_role"),
        team_id,
        slug: None,
        created_at: None,
    });
    Some(PrimeCliConfig {
        api_key: string_field(&parsed, "api_key"),
        team,
    })
}
