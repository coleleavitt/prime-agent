//! The built-in subscription providers' OAuth integration: the stored `openai-codex`, `anthropic`,
//! `github-copilot`, and `xai` credentials refresh at their token endpoints when they expire; every
//! other provider serves its access token until expiry.

use pa_ai::oauth::{
    ReqwestCodexHttp,
    ReqwestProviderHttp,
    refresh_anthropic_token,
    refresh_github_copilot_token,
    refresh_openai_codex_token,
    refresh_xai_token,
};

use crate::auth::OAuthRefreshError;
use crate::auth::types::{AuthCredential, AuthStorageData};

/// The Codex Subscription provider id (a wire identifier; branding
/// never renames a provider id).
pub const OPENAI_CODEX_PROVIDER_ID: &str = "openai-codex";
/// The Anthropic (Claude Pro/Max) subscription provider id.
pub const ANTHROPIC_PROVIDER_ID: &str = "anthropic";
pub const GITHUB_COPILOT_PROVIDER_ID: &str = "github-copilot";
/// The xAI (Grok) subscription provider id.
pub const XAI_PROVIDER_ID: &str = "xai";

/// The AI library's oauth registry as the auth storage's default
/// integration.
pub struct ProviderOAuth;

impl Default for ProviderOAuth {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderOAuth {
    #[must_use]
    pub fn new() -> Self {
        ProviderOAuth
    }

    /// Refresh one expired credential off the async runtime (the
    /// `AuthStorage` seam is synchronous by contract).
    fn refresh_blocking(
        provider_id: &str,
        credential: &AuthCredential,
    ) -> Result<AuthCredential, OAuthRefreshError> {
        let AuthCredential::Oauth {
            refresh: Some(refresh_token),
            enterprise_url,
            ..
        } = credential
        else {
            return Err(OAuthRefreshError::Failed(
                "the stored credential has no refresh token".to_string(),
            ));
        };
        let refresh_token = refresh_token.clone();
        let enterprise_url = enterprise_url.clone();
        let provider_id = provider_id.to_string();
        std::thread::Builder::new()
            .name("provider-oauth-refresh".to_string())
            .spawn(move || -> Result<AuthCredential, OAuthRefreshError> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| OAuthRefreshError::Failed(error.to_string()))?;
                let http = ReqwestCodexHttp::new();
                let provider_http = ReqwestProviderHttp::new();
                match provider_id.as_str() {
                    OPENAI_CODEX_PROVIDER_ID => {
                        let credentials = runtime
                            .block_on(refresh_openai_codex_token(&http, &refresh_token))
                            .map_err(refresh_error)?;
                        Ok(AuthCredential::Oauth {
                            access: credentials.access,
                            refresh: Some(credentials.refresh),
                            expires: credentials.expires,
                            account_id: Some(credentials.account_id),
                            enterprise_url: None,
                            endpoint: None,
                            token_endpoint: None,
                            client_id: None,
                            resource: None,
                            issuer: None,
                            audience_mode: None,
                        })
                    }
                    ANTHROPIC_PROVIDER_ID => {
                        let credentials = runtime
                            .block_on(refresh_anthropic_token(&provider_http, &refresh_token))
                            .map_err(refresh_error)?;
                        Ok(AuthCredential::Oauth {
                            access: credentials.access,
                            refresh: Some(credentials.refresh),
                            expires: credentials.expires,
                            account_id: None,
                            enterprise_url: None,
                            endpoint: None,
                            token_endpoint: None,
                            client_id: None,
                            resource: None,
                            issuer: None,
                            audience_mode: None,
                        })
                    }
                    GITHUB_COPILOT_PROVIDER_ID => {
                        // The stored GitHub token exchanges for a fresh Copilot token; the
                        // enterprise domain rides the credential.
                        let credentials = runtime
                            .block_on(refresh_github_copilot_token(
                                &provider_http,
                                &refresh_token,
                                enterprise_url.as_deref(),
                            ))
                            .map_err(refresh_error)?;
                        Ok(AuthCredential::Oauth {
                            access: credentials.access,
                            refresh: Some(credentials.refresh),
                            expires: credentials.expires,
                            account_id: None,
                            enterprise_url: credentials.enterprise_url,
                            endpoint: None,
                            token_endpoint: None,
                            client_id: None,
                            resource: None,
                            issuer: None,
                            audience_mode: None,
                        })
                    }
                    XAI_PROVIDER_ID => {
                        let credentials = runtime
                            .block_on(refresh_xai_token(&provider_http, &refresh_token))
                            .map_err(refresh_error)?;
                        Ok(AuthCredential::Oauth {
                            access: credentials.access,
                            refresh: Some(credentials.refresh),
                            expires: credentials.expires,
                            account_id: None,
                            enterprise_url: None,
                            endpoint: None,
                            token_endpoint: None,
                            client_id: None,
                            resource: None,
                            issuer: None,
                            audience_mode: None,
                        })
                    }
                    // The match arms cover the four subscription ids;
                    // `refresh` never dispatches another.
                    _ => Err(OAuthRefreshError::Failed(
                        "no token refresh for this provider".to_string(),
                    )),
                }
            })
            .map_err(|error| OAuthRefreshError::Failed(error.to_string()))?
            .join()
            .unwrap_or_else(|_| {
                Err(OAuthRefreshError::Failed(
                    "the token refresh thread panicked".to_string(),
                ))
            })
    }
}

impl crate::auth::OAuthIntegration for ProviderOAuth {
    fn api_key_for(&self, _provider: &str, credential: &AuthCredential) -> Option<String> {
        match credential {
            AuthCredential::Oauth { access, .. } => Some(access.clone()),
            AuthCredential::ApiKey { .. } | AuthCredential::McpStaticToken { .. } => None,
        }
    }

    fn refresh(
        &self,
        provider_id: &str,
        credentials: &AuthStorageData,
    ) -> Result<AuthCredential, OAuthRefreshError> {
        if !matches!(
            provider_id,
            OPENAI_CODEX_PROVIDER_ID
                | ANTHROPIC_PROVIDER_ID
                | GITHUB_COPILOT_PROVIDER_ID
                | XAI_PROVIDER_ID
        ) {
            return Err(OAuthRefreshError::Failed(format!(
                "{provider_id} has no token refresh"
            )));
        }
        let credential = credentials
            .credential(provider_id)
            .ok_or_else(|| OAuthRefreshError::Failed("no stored credential".to_string()))?;
        Self::refresh_blocking(provider_id, &credential)
    }
}

/// How a token endpoint's refusal reads: `invalid_grant` (RFC 6749 §5.2:
/// the refresh token is invalid, expired, revoked or already used) is a
/// revocation; anything else may pass on a later try.
fn refresh_error(message: String) -> OAuthRefreshError {
    if message.contains("invalid_grant") {
        OAuthRefreshError::Revoked
    } else {
        OAuthRefreshError::Failed(message)
    }
}
