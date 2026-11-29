//! The subscription OAuth flows: Codex, Anthropic, GitHub Copilot, and
//! xAI. The Codex flow issues its token requests
//! through [`ReqwestCodexHttp`], the other three through [`ReqwestProviderHttp`].

mod anthropic;
mod anthropic_callback;
mod callback;
mod github_copilot;
mod openai_codex;
mod paste;
mod pkce;
mod provider_http;
mod types;
mod xai;

use std::time::Duration;

pub use anthropic::{
    AnthropicCredentials,
    LOGIN_CANCELLED as ANTHROPIC_LOGIN_CANCELLED,
    login_anthropic,
    refresh_anthropic_token,
};
pub use callback::CodexCallbackServer;
pub use github_copilot::{
    CopilotCredentials,
    LOGIN_CANCELLED as COPILOT_LOGIN_CANCELLED,
    get_github_copilot_base_url,
    login_github_copilot,
    refresh_github_copilot_token,
};
pub use openai_codex::{
    CodexLoginUi,
    DEFAULT_ORIGINATOR,
    LOGIN_CANCELLED,
    OAuthCredentials,
    login_openai_codex,
    refresh_openai_codex_token,
};
pub use provider_http::{
    ProviderHttpMethod,
    ProviderHttpRequest,
    ProviderHttpResponse,
    ReqwestProviderHttp,
};
pub use types::{OAuthLoginUi, OAuthPrompt};
pub use xai::{
    LOGIN_CANCELLED as XAI_LOGIN_CANCELLED,
    XaiCredentials,
    login_xai,
    refresh_xai_token,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexHttpResponse {
    pub status: u16,
    pub body: String,
}

impl CodexHttpResponse {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// The production transport for the Codex flow's token requests: one reqwest client per request.
pub struct ReqwestCodexHttp;

impl Default for ReqwestCodexHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestCodexHttp {
    #[must_use]
    pub fn new() -> Self {
        ReqwestCodexHttp
    }

    /// One POST of a form-encoded body; the error string is the transport's failure.
    ///
    /// # Errors
    ///
    /// Returns the transport's failure text.
    pub async fn post_form(
        &self,
        url: &str,
        body: &str,
        timeout_ms: u64,
    ) -> Result<CodexHttpResponse, String> {
        let client = crate::utils_inner::tls::http_client_builder()
            .timeout(Duration::from_millis(timeout_ms))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body.to_string())
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    "the token request timed out".to_string()
                } else {
                    error.to_string()
                }
            })?;
        let status = response.status().as_u16();
        let body = response.text().await.map_err(|error| error.to_string())?;
        Ok(CodexHttpResponse { status, body })
    }
}
