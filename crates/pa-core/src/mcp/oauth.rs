//! The interactive MCP OAuth login flow and its refresh path.
//!
//! One login: discover the server's OAuth metadata, register (or take) a
//! client, run the PKCE flow against a local callback server while racing a
//! manual paste, and hand back endpoint-bound credentials.

use std::future::Future;
use std::pin::Pin;

use anyhow::{Result, anyhow, bail};
use tokio::time::Duration;
use url::Url;

use super::oauth_callback::{CallbackCode, CallbackPorts, CallbackServer};
use super::oauth_discovery::{
    AudienceMode,
    TOKEN_EXPIRY_BUFFER_MS,
    TokenResponse,
    canonical_resource,
    discover,
    exchange_token,
    generate_pkce,
    parse_redirect_input,
    random_state,
    register_client,
    validated_https_url,
};
use super::oauth_http::OAuthHttp;
use crate::auth::types::AuthCredential;

/// One MCP server's OAuth setup: builtin catalog entries and `--oauth`
/// user servers both reduce to this.
#[derive(Debug, Clone, PartialEq)]
pub struct McpOAuthConfig {
    /// MCP server name; the credential lands under `mcp:<server>`.
    pub server: String,
    /// Human-readable label for progress and error messages.
    pub label: String,
    /// The MCP resource URL discovery starts from.
    pub url: String,
    /// Pre-registered client id (servers without dynamic registration).
    pub client_id: Option<String>,
    /// Fixed loopback port registered for a public client; otherwise use the DCR port range.
    pub callback_port: Option<u16>,
    /// Secret of a pre-registered confidential client, sent as `client_secret_post`.
    pub client_secret: Option<String>,
    /// Requested scopes; defaults to the server's advertised scopes.
    pub scopes: Option<String>,
    /// The ports the local callback server tries (the registered range in product logins).
    pub callback_ports: CallbackPorts,
}

/// The interactive surface a login drives (the TS `OAuthLoginCallbacks`).
pub trait McpLoginUi: Send + Sync {
    /// Narration for slow steps (discovery, registration, exchange).
    fn on_progress(&self, message: &str);
    /// The authorization URL to open in a browser, plus instructions.
    fn on_auth(&self, url: &str, instructions: &str);
    /// Ask the user for one line of input (the callback fallback when no
    /// manual-paste surface exists). An error means the login was cancelled.
    fn on_prompt(
        &self,
        message: &str,
        placeholder: &str,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send>>;
    /// The manual-paste channel racing the browser callback: `None` when
    /// the surface offers none. Resolving `None` cancels the paste.
    fn on_manual_code_input(&self) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send>>>;
}

/// Wall-clock milliseconds since the epoch (the `expires` convention).
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(i64::MAX, |elapsed| elapsed.as_millis() as i64)
}

/// The audience binding a login persists with the credential (the TS
/// `Discovery` trio): the declared resource, the PRM-selected issuer, and
/// how the resource associates with the configured endpoint.
#[derive(Debug, Clone, Default)]
struct ResourceBinding {
    resource: Option<String>,
    issuer: Option<String>,
    audience_mode: Option<String>,
}

/// Build the credential the flow persists. A missing `expires_in` defaults to one hour; some
/// servers omit `refresh_token`, so the prior one is kept.
fn to_credentials(
    token: TokenResponse,
    token_endpoint: &str,
    client_id: &str,
    endpoint: Option<&str>,
    binding: &ResourceBinding,
    previous_refresh: Option<&str>,
) -> AuthCredential {
    AuthCredential::Oauth {
        access: token.access_token,
        refresh: token
            .refresh_token
            .or_else(|| previous_refresh.map(str::to_string)),
        expires: now_ms()
            + token
                .expires_in
                .map_or(3600 * 1000, |seconds| seconds * 1000)
            - TOKEN_EXPIRY_BUFFER_MS,
        account_id: None,
        endpoint: endpoint.map(str::to_string),
        token_endpoint: Some(token_endpoint.to_string()),
        client_id: (!client_id.is_empty()).then(|| client_id.to_string()),
        resource: binding.resource.clone(),
        issuer: binding.issuer.clone(),
        audience_mode: binding.audience_mode.clone(),
        enterprise_url: None,
    }
}

/// The authorization URL a login opens: the PKCE challenge, the CSRF state,
/// the callback redirect, the scopes, and the resource indicator.
fn authorization_url(endpoint: &str, params: &[(String, String)]) -> Result<String> {
    let mut url = Url::parse(endpoint).map_err(|_| anyhow!("Authorization endpoint is invalid"))?;
    for (name, value) in params {
        url.query_pairs_mut().append_pair(name, value);
    }
    Ok(url.to_string())
}

/// What one manual paste settled into.
enum ManualOutcome {
    /// A valid pasted redirect.
    Code(CallbackCode),
    /// The paste surface cancelled without usable input.
    Cancelled,
    /// A real paste failed validation (bad state, no code).
    Failed(anyhow::Error),
}

/// Run one interactive login; the returned credential is ready to persist under `mcp:<server>`.
///
/// # Errors
///
/// Returns an error when discovery, registration, the callback server, the
/// paste validation, or the token exchange fails.
pub async fn mcp_login(
    http: &dyn OAuthHttp,
    config: &McpOAuthConfig,
    ui: &dyn McpLoginUi,
) -> Result<AuthCredential> {
    super::oauth_callback::validate_callback_port(config.callback_port)?;
    let discovery = discover(http, &config.url).await?;
    ui.on_progress(&format!(
        "Discovered {}",
        discovery
            .issuer
            .as_deref()
            .unwrap_or(discovery.metadata.issuer.as_str())
    ));

    // SEP-835: configured scopes, then the protected-resource metadata's
    // scopes; never a blind AS-wide join.
    let scope = config
        .scopes
        .clone()
        .or_else(|| {
            discovery
                .protected_resource
                .as_ref()
                .and_then(|protected| protected.scopes_supported.as_ref())
                .map(|scopes| scopes.join(" "))
        })
        .unwrap_or_default();

    let client_id = if let Some(client_id) = &config.client_id {
        client_id.clone()
    } else {
        let Some(registration_endpoint) = &discovery.metadata.registration_endpoint else {
            bail!(
                "{} does not support dynamic client registration and no clientId was \
                     configured. Set a pre-registered client id for this server.",
                config.label
            );
        };
        ui.on_progress("Registering OAuth client…");
        register_client(
            http,
            registration_endpoint,
            &config.label,
            (!scope.is_empty()).then_some(scope.as_str()),
            config.callback_port,
        )
        .await?
    };

    let (verifier, challenge) = generate_pkce();
    // `state` is independent of the PKCE verifier: the verifier is the
    // token-exchange secret, `state` is echoed on the redirect URL.
    let state = random_state();
    let callback =
        CallbackServer::start(&config.label, config.callback_port, &config.callback_ports).await?;
    let redirect_uri = callback.redirect_uri();
    let mut auth_params: Vec<(String, String)> = vec![
        ("client_id".to_string(), client_id.clone()),
        ("response_type".to_string(), "code".to_string()),
        ("redirect_uri".to_string(), redirect_uri.clone()),
        ("code_challenge".to_string(), challenge),
        ("code_challenge_method".to_string(), "S256".to_string()),
        ("state".to_string(), state.clone()),
    ];
    if !scope.is_empty() {
        auth_params.push(("scope".to_string(), scope));
    }
    if let Some(resource) = &discovery.resource {
        auth_params.push(("resource".to_string(), resource.clone()));
    }
    // Google issues a refresh token only for offline access, and re-issues one only on consent.
    if discovery.metadata.issuer == "https://accounts.google.com" {
        auth_params.push(("access_type".to_string(), "offline".to_string()));
        auth_params.push(("prompt".to_string(), "consent".to_string()));
    }
    let auth_url = authorization_url(&discovery.metadata.authorization_endpoint, &auth_params)?;
    ui.on_auth(
        &auth_url,
        "Complete login in your browser. If the browser is on another machine, paste the \
         final redirect URL here.",
    );

    // Race the local callback server against a manual paste. A real paste cancels the callback
    // waiter; manual cancellation settles it after a short grace so an in-flight browser redirect
    // can win first.
    let mut manual_input = ui.on_manual_code_input().map(|manual| {
        // Keep this future inside the login: a detached task could retain the callback
        // server after the user cancelled the parent login.
        let callback = &callback;
        let state = state.clone();
        Box::pin(async move {
            let Some(input) = manual.await else {
                tokio::time::sleep(Duration::from_millis(500)).await;
                callback.cancel().await;
                return ManualOutcome::Cancelled;
            };
            match parse_redirect_input(&input, &state) {
                Ok((code, state)) => {
                    callback.cancel().await;
                    ManualOutcome::Code(CallbackCode { code, state })
                }
                Err(error) => {
                    // A validation error on a real paste is a genuine failure the caller surfaces;
                    // a cancelled surface is not.
                    let genuine = error.to_string().contains("state mismatch")
                        || error.to_string().contains("authorization code");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    callback.cancel().await;
                    if genuine {
                        ManualOutcome::Failed(error)
                    } else {
                        ManualOutcome::Cancelled
                    }
                }
            }
        })
    });

    let (mut result, manual_outcome) = if let Some(input) = manual_input.as_mut() {
        callback.wait_for_code_or_input(input.as_mut()).await
    } else {
        (callback.wait_for_code().await, None)
    };
    let mut manual_error: Option<anyhow::Error> = None;
    if result.is_none() {
        if let Some(input) = manual_input.take() {
            let outcome = match manual_outcome {
                Some(outcome) => outcome,
                None => input.await,
            };
            match outcome {
                ManualOutcome::Code(code) => result = Some(code),
                ManualOutcome::Cancelled => {}
                ManualOutcome::Failed(error) => manual_error = Some(error),
            }
        } else {
            // No paste surface: a blocking prompt is the fallback once the
            // callback has settled without a redirect.
            let input = ui
                .on_prompt(
                    "Paste the authorization code or full redirect URL:",
                    &redirect_uri,
                )
                .await?;
            let (code, state) = parse_redirect_input(&input, &state)?;
            result = Some(CallbackCode { code, state });
        }
    }
    drop(manual_input);
    callback.cancel().await;
    let Some(result) = result else {
        return Err(manual_error.unwrap_or_else(|| anyhow!("Missing authorization code")));
    };
    if result.state != state {
        bail!("OAuth state mismatch");
    }

    ui.on_progress("Exchanging authorization code for tokens…");
    let mut token_params: Vec<(String, String)> = vec![
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("code".to_string(), result.code),
        ("redirect_uri".to_string(), redirect_uri),
        ("client_id".to_string(), client_id.clone()),
        ("code_verifier".to_string(), verifier),
    ];
    if let Some(client_secret) = &config.client_secret {
        token_params.push(("client_secret".to_string(), client_secret.clone()));
    }
    if let Some(resource) = &discovery.resource {
        token_params.push(("resource".to_string(), resource.clone()));
    }
    let token = exchange_token(http, &discovery.metadata.token_endpoint, &token_params).await?;
    Ok(to_credentials(
        token,
        &discovery.metadata.token_endpoint,
        &client_id,
        Some(&config.url),
        &ResourceBinding {
            resource: discovery.resource.clone(),
            issuer: discovery.issuer.clone(),
            audience_mode: discovery
                .audience_mode
                .map(AudienceMode::as_str)
                .map(str::to_string),
        },
        None,
    ))
}

/// Refresh stored credentials. Every binding the login established must
/// still hold; anything drifted requires a fresh login.
///
/// # Errors
///
/// Returns an error when the stored credential is not OAuth, is no longer
/// bound to the same endpoint, resource audience (exact grants pin to the
/// canonical endpoint, origin-mode grants to the endpoint's origin),
/// issuer, or token endpoint, carries an unknown audience mode, no refresh
/// token, when discovery fails or changed modes, or when the token exchange
/// fails.
///
/// # Panics
///
/// The `expect` on the discovery resource is unreachable.
pub async fn mcp_refresh_token(
    http: &dyn OAuthHttp,
    config: &McpOAuthConfig,
    credentials: &AuthCredential,
) -> Result<AuthCredential> {
    let AuthCredential::Oauth {
        refresh,
        endpoint,
        token_endpoint,
        client_id,
        resource,
        issuer,
        audience_mode,
        ..
    } = credentials
    else {
        bail!(
            "Stored credentials for {} are not OAuth; re-run /mcp login {}",
            config.label,
            config.server
        );
    };
    if endpoint.as_deref() != Some(config.url.as_str()) {
        bail!(
            "Stored OAuth credentials are not bound to {}; re-run /mcp login {}",
            config.url,
            config.server
        );
    }
    let endpoint_url = validated_https_url(&config.url, "MCP endpoint")?;
    let configured_resource = canonical_resource(&endpoint_url);
    if let Some(stored_resource) = resource {
        // Audience-aware binding (TS parity): exact grants (and legacy
        // grants, which were only ever issued under exact matching) pin to
        // the canonical endpoint; origin-mode grants pin to the endpoint's
        // exact origin. Anything else fails closed.
        let stored_audience = canonical_resource(&validated_https_url(
            stored_resource,
            "Stored resource audience",
        )?);
        let allowed_audience = if audience_mode.as_deref() == Some("origin") {
            endpoint_url.origin().ascii_serialization()
        } else {
            configured_resource.clone()
        };
        if stored_audience != allowed_audience {
            bail!(
                "Stored OAuth credentials are not bound to {allowed_audience}; re-run /mcp \
                 login {}",
                config.server
            );
        }
    }
    match (resource.is_some(), issuer.is_some()) {
        (true, true) | (false, false) => {}
        _ => bail!(
            "Stored OAuth credentials for {} have incomplete resource binding; re-run /mcp \
             login {}",
            config.label,
            config.server
        ),
    }
    // Stored audience modes are JSON-sourced; unknown values require
    // re-login.
    if resource.is_some()
        && audience_mode.is_some()
        && audience_mode.as_deref() != Some("exact")
        && audience_mode.as_deref() != Some("origin")
    {
        bail!(
            "Stored OAuth credentials for {} have an unknown audience mode; re-run /mcp \
             login {}",
            config.label,
            config.server
        );
    }
    // Legacy credentials predate audience modes: they were only ever
    // issued under exact resource matching, so only "exact" re-discovery
    // may serve them.
    let legacy_audience = resource.is_some() && audience_mode.is_none();
    if let Some(issuer) = issuer {
        validated_https_url(issuer, "Stored authorization server issuer")?;
    }
    let Some(refresh_token) = refresh.as_deref().filter(|token| !token.is_empty()) else {
        bail!(
            "No refresh token stored for {}; re-run /mcp login {}",
            config.label,
            config.server
        );
    };

    let discovery = discover(http, &config.url).await?;
    if resource.is_some() != discovery.resource.is_some() {
        bail!(
            "OAuth discovery mode changed for {}; re-run /mcp login {}",
            config.url,
            config.server
        );
    }
    if let Some(stored_resource) = resource {
        let current_resource = discovery
            .resource
            .as_deref()
            .expect("mode change rejected above");
        if stored_resource != current_resource || issuer.as_deref() != discovery.issuer.as_deref() {
            bail!(
                "Stored OAuth credentials do not match current protected-resource metadata \
                 for {}",
                config.url
            );
        }
        let current_mode = discovery.audience_mode;
        if legacy_audience && current_mode != Some(AudienceMode::Exact) {
            bail!(
                "Stored OAuth credentials for {} predate origin-level resource audiences and \
                 may not be refreshed against them; re-run /mcp login {}",
                config.label,
                config.server
            );
        }
        if !legacy_audience && current_mode.map(AudienceMode::as_str) != audience_mode.as_deref() {
            bail!(
                "Stored OAuth credentials do not match current resource audience for {}; \
                 re-run /mcp login {}",
                config.url,
                config.server
            );
        }
    }
    let stored_token_endpoint = token_endpoint.clone();
    let token_endpoint = stored_token_endpoint
        .clone()
        .unwrap_or_else(|| discovery.metadata.token_endpoint.clone());
    if let Some(stored_endpoint) = stored_token_endpoint
        && stored_endpoint != discovery.metadata.token_endpoint
    {
        bail!(
            "Stored OAuth token endpoint does not match current authorization-server \
                 metadata for {}",
            config.url
        );
    }
    let client_id = client_id
        .clone()
        .or_else(|| config.client_id.clone())
        .unwrap_or_default();
    if token_endpoint.is_empty() {
        bail!(
            "No token endpoint stored for {}; re-run /mcp login {}",
            config.label,
            config.server
        );
    }
    let mut refresh_params: Vec<(String, String)> = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".to_string(), refresh_token.to_string()),
    ];
    if !client_id.is_empty() {
        refresh_params.push(("client_id".to_string(), client_id.clone()));
    }
    if let Some(client_secret) = &config.client_secret {
        refresh_params.push(("client_secret".to_string(), client_secret.clone()));
    }
    if let Some(resource) = resource {
        refresh_params.push(("resource".to_string(), resource.clone()));
    }
    let token = exchange_token(http, &token_endpoint, &refresh_params).await?;
    Ok(to_credentials(
        token,
        &token_endpoint,
        &client_id,
        endpoint.as_deref(),
        &ResourceBinding {
            resource: resource.clone(),
            issuer: issuer.clone(),
            audience_mode: audience_mode.clone(),
        },
        refresh.as_deref(),
    ))
}

#[cfg(test)]
mod tests;
