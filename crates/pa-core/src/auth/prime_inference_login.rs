//! Prime Inference login orchestration: the production prime-cli credential reuse, the browser
//! challenge over `prime_traces.rs`'s `run_prime_browser_login`, and the inference access check.
//! The interactive surface is the composition root's.

use std::path::Path;

use super::prime_inference::{
    DEFAULT_REQUEST_TIMEOUT_MS,
    PrimeAccessError,
    PrimeHttp,
    PrimeInferenceAuthConfig,
    check_prime_inference_access,
    read_prime_cli_config,
};
use super::prime_traces::{DEFAULT_POLL_INTERVAL_MS, PrimeAuthInfo, run_prime_browser_login};
use super::types::PrimeTeamAssignment;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimeInferenceLoginSource {
    PrimeCli,
    Browser,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrimeInferenceLoginResult {
    pub api_key: String,
    pub source: PrimeInferenceLoginSource,
    /// The TS `primeTeam` tri-state: the cli candidate's team, `null`
    /// for its personal account, absent for the browser arm.
    pub prime_team: PrimeTeamAssignment,
}

pub struct PrimeInferenceLoginCallbacks<'a> {
    pub on_auth: &'a (dyn Fn(&PrimeAuthInfo) + Send + Sync),
    pub on_progress: Option<&'a (dyn Fn(&str) + Send + Sync)>,
}

impl PrimeInferenceLoginCallbacks<'_> {
    fn progress(&self, message: &str) {
        if let Some(on_progress) = self.on_progress {
            on_progress(message);
        }
    }
}

pub struct PrimeInferenceLoginOptions<'a> {
    pub prime_cli_config_path: Option<&'a Path>,
    pub use_prime_cli_config: bool,
    pub poll_interval_ms: Option<u64>,
    pub request_timeout_ms: Option<u64>,
}

impl<'a> PrimeInferenceLoginOptions<'a> {
    #[must_use]
    pub fn new(prime_cli_config_path: Option<&'a Path>) -> Self {
        PrimeInferenceLoginOptions {
            prime_cli_config_path,
            use_prime_cli_config: prime_cli_config_path.is_some(),
            poll_interval_ms: None,
            request_timeout_ms: None,
        }
    }
}

/// The whole login: the production prime-cli credential reuse first, then the
/// browser challenge (its URL carries only the code), then the inference access
/// check. TS's `signal` cancellation is the caller dropping this future.
///
/// # Errors
///
/// Returns a human-readable error string when access check fails to run or the resulting key lacks
/// Prime Inference access.
pub async fn login_prime_inference(
    http: &dyn PrimeHttp,
    config: &PrimeInferenceAuthConfig,
    options: &PrimeInferenceLoginOptions<'_>,
    callbacks: &PrimeInferenceLoginCallbacks<'_>,
) -> Result<PrimeInferenceLoginResult, String> {
    let request_timeout_ms = options
        .request_timeout_ms
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS);
    let poll_interval_ms = options.poll_interval_ms.unwrap_or(DEFAULT_POLL_INTERVAL_MS);
    let candidate = if options.use_prime_cli_config && config.is_production() {
        options
            .prime_cli_config_path
            .and_then(read_prime_cli_config)
    } else {
        None
    };
    if let Some(api_key) = candidate
        .as_ref()
        .and_then(|candidate| candidate.api_key.as_deref())
    {
        callbacks.progress("Checking existing Prime CLI credentials...");
        match check_prime_inference_access(http, &config.base_url, api_key, request_timeout_ms)
            .await
        {
            Ok(()) => {
                let api_key = api_key.to_string();
                let prime_team = match candidate.and_then(|candidate| candidate.team) {
                    Some(team) => PrimeTeamAssignment::Team(team),
                    None => PrimeTeamAssignment::PersonalAccount,
                };
                return Ok(PrimeInferenceLoginResult {
                    api_key,
                    source: PrimeInferenceLoginSource::PrimeCli,
                    prime_team,
                });
            }
            // TS continues to the browser login with this line.
            Err(PrimeAccessError::Denied(failure)) => callbacks.progress(&format!(
                "Existing Prime CLI key cannot access Prime Inference ({}). Starting browser login...",
                failure.format()
            )),
            Err(PrimeAccessError::Failed(message)) => return Err(message),
        }
    } else {
        callbacks
            .progress("No eligible production Prime CLI API key found. Starting browser login...");
    }
    // No scope on the URL: the inference challenge carries only the code.
    let api_key = run_prime_browser_login(
        http,
        &config.base_url,
        &config.frontend_url,
        None,
        callbacks.on_auth,
        request_timeout_ms,
        poll_interval_ms,
    )
    .await?;
    callbacks.progress("Checking Prime Inference access...");
    match check_prime_inference_access(http, &config.base_url, &api_key, request_timeout_ms).await {
        Ok(()) => Ok(PrimeInferenceLoginResult {
            api_key,
            source: PrimeInferenceLoginSource::Browser,
            // The browser result carries no `primeTeam`: the stored
            // selection survives the write.
            prime_team: PrimeTeamAssignment::PreserveWhenKeyMatches,
        }),
        Err(PrimeAccessError::Denied(failure)) => Err(format!(
            "Prime API key does not have Prime Inference access ({})",
            failure.format()
        )),
        Err(PrimeAccessError::Failed(message)) => Err(message),
    }
}
