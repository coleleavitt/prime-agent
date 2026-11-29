//! The subscription logins (TS `showLoginDialog` over the `anthropic`,
//! `githubCopilot`, and `xai` providers), rendered through the inline auth
//! panel. Cancellation (#2770): each flow checks the cancel flag between poll
//! steps and before the credential write.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use pa_ai::oauth::{
    ANTHROPIC_LOGIN_CANCELLED,
    AnthropicCredentials,
    COPILOT_LOGIN_CANCELLED,
    OAuthLoginUi,
    OAuthPrompt,
    ReqwestProviderHttp,
    XAI_LOGIN_CANCELLED,
    login_anthropic,
    login_github_copilot,
    login_xai,
};
use pa_core::auth::{
    ANTHROPIC_PROVIDER_ID,
    AuthCredential,
    AuthStorage,
    GITHUB_COPILOT_PROVIDER_ID,
    XAI_PROVIDER_ID,
};
use pa_tui::auth_panel::{AuthPanelHandle, PastePromptTone, PasteStyle};
use pa_tui::provider_auth::ProviderAuthOutcome;

/// The manual-input prompt (the callback-server providers' paste line).
const MANUAL_INPUT_PROMPT: &str = "Paste redirect URL below, or complete login in browser:";
/// `showWaiting` for the Copilot device flow.
const COPILOT_WAITING: &str = "Waiting for browser authentication...";

/// The inline auth panel as the subscription logins' surface: the browser URL
/// block (the flow opens the browser), the prompts, the progress lines, and the
/// manual paste racing the browser callback.
pub(crate) struct PanelSubscriptionLoginUi {
    panel: AuthPanelHandle,
    provider_id: String,
}

impl PanelSubscriptionLoginUi {
    pub(crate) fn new(panel: AuthPanelHandle, provider_id: &str) -> Self {
        PanelSubscriptionLoginUi {
            panel,
            provider_id: provider_id.to_string(),
        }
    }
}

impl OAuthLoginUi for PanelSubscriptionLoginUi {
    fn on_auth(&self, url: &str, instructions: Option<&str>) {
        self.panel.auth_url(url, instructions);
        pa_core::platform::browser::open_in_browser(url);
        if self.provider_id == GITHUB_COPILOT_PROVIDER_ID {
            // `showWaiting` is the dialog's own method, no onboarding guard —
            // never the `onProgress` chatter arm.
            self.panel.waiting(COPILOT_WAITING);
        }
    }

    fn on_prompt(
        &self,
        prompt: &OAuthPrompt,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        let panel = self.panel.clone();
        let message = prompt.message.clone();
        let allow_empty = prompt.allow_empty;
        let message = match &prompt.placeholder {
            // The placeholder renders as an example.
            Some(placeholder) => format!("{message} (e.g. {placeholder})"),
            None => message,
        };
        Box::pin(async move {
            if allow_empty {
                // `allowEmpty`: a blank submit is a valid answer (the Copilot domain prompt's
                // "blank for github.com").
                panel
                    .paste_prompt_allow_empty(&message, PastePromptTone::Text, PasteStyle::Visible)
                    .await
            } else {
                panel
                    .paste_prompt(&message, PastePromptTone::Text, PasteStyle::Visible)
                    .await
            }
        })
    }

    fn on_progress(&self, message: &str) {
        // The `onProgress` arm is unguarded chatter — a direct progress line: renders on every
        // surface.
        self.panel.progress_line(message);
    }

    fn on_manual_code_input(
        &self,
    ) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send + '_>>> {
        let panel = self.panel.clone();
        Some(Box::pin(async move {
            panel
                .paste_prompt(
                    MANUAL_INPUT_PROMPT,
                    PastePromptTone::Muted,
                    PasteStyle::Visible,
                )
                .await
        }))
    }

    fn is_cancelled(&self) -> bool {
        self.panel.cancelled()
    }
}

/// Run the Anthropic flow, store the credential, and report the status. A
/// cancelled surface stays silent; a failed flow reports the error row.
#[cfg_attr(
    feature = "anthropic-auth",
    expect(
        dead_code,
        reason = "the native build's Anthropic login; `anthropic-auth` routes `/login anthropic` to the shared store instead (`run_anthropic_shared_login`)"
    )
)]
pub(crate) async fn run_anthropic_login(
    agent_dir: &Path,
    provider_name: &str,
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
) -> ProviderAuthOutcome {
    match anthropic_credentials(provider_name, http, ui).await {
        Ok(credentials) => store_anthropic_login(agent_dir, provider_name, credentials),
        Err(outcome) => outcome,
    }
}

/// The Anthropic flow up to the credential write: the credentials, or the
/// outcome to report instead (cancelled: silent; failed: the error row).
async fn anthropic_credentials(
    provider_name: &str,
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
) -> Result<AnthropicCredentials, ProviderAuthOutcome> {
    let credentials = match login_anthropic(http, ui).await {
        Ok(credentials) => credentials,
        Err(message) if message == ANTHROPIC_LOGIN_CANCELLED => {
            return Err(ProviderAuthOutcome::Cancelled);
        }
        Err(message) => {
            return Err(ProviderAuthOutcome::Error(format!(
                "Failed to login to {provider_name}: {message}"
            )));
        }
    };
    // The pane exited while the login ran: no credential write lands.
    if ui.is_cancelled() {
        return Err(ProviderAuthOutcome::Cancelled);
    }
    Ok(credentials)
}

/// The Anthropic flow into the shared account store (`anthropic-auth`):
/// the same browser flow, then the store takes custody of the login (the
/// opencode and pi plugins see it too) instead of auth.json.
#[cfg(feature = "anthropic-auth")]
pub(crate) async fn run_anthropic_shared_login(
    source: &pa_anthropic_auth::SharedStoreSource,
    provider_name: &str,
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
) -> ProviderAuthOutcome {
    match anthropic_credentials(provider_name, http, ui).await {
        Ok(credentials) => store_shared_anthropic_login(source, provider_name, credentials).await,
        Err(outcome) => outcome,
    }
}

/// Put an Anthropic login into the shared store and report where it went
/// (and, when it replaced Claude Code's login of the same account, that).
#[cfg(feature = "anthropic-auth")]
async fn store_shared_anthropic_login(
    source: &pa_anthropic_auth::SharedStoreSource,
    provider_name: &str,
    credentials: AnthropicCredentials,
) -> ProviderAuthOutcome {
    let login = pa_anthropic_auth::NewLogin {
        access: credentials.access,
        refresh: credentials.refresh,
        expires_ms: credentials.expires,
    };
    match source.store_login(login).await {
        Ok(stored) => {
            let saved = format!(
                "Logged in to {provider_name}. Credentials saved to {}",
                stored.store_path.display()
            );
            ProviderAuthOutcome::Status(match stored.claude_code_notice() {
                Some(notice) => format!("{saved}\n{notice}"),
                None => saved,
            })
        }
        Err(message) => {
            ProviderAuthOutcome::Error(format!("Failed to login to {provider_name}: {message}"))
        }
    }
}

/// TS `completeProviderAuthentication` for Anthropic: store the
/// credential under the provider id and report the TS status.
fn store_anthropic_login(
    agent_dir: &Path,
    provider_name: &str,
    credentials: AnthropicCredentials,
) -> ProviderAuthOutcome {
    let mut auth = AuthStorage::create(agent_dir);
    auth.set(
        ANTHROPIC_PROVIDER_ID,
        AuthCredential::Oauth {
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
        },
    );
    if let Some(error) = auth.drain_errors().pop() {
        return ProviderAuthOutcome::Error(format!(
            "Failed to login to {provider_name}: could not save the login: {error}"
        ));
    }
    login_status(agent_dir, provider_name)
}

/// The GitHub Copilot flow: the Copilot token stores as the access, the GitHub
/// token as the refresh, the enterprise domain riding the credential.
pub(crate) async fn run_github_copilot_login(
    agent_dir: &Path,
    provider_name: &str,
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
) -> ProviderAuthOutcome {
    let credentials = match login_github_copilot(http, ui).await {
        Ok(credentials) => credentials,
        Err(message) if message == COPILOT_LOGIN_CANCELLED => {
            return ProviderAuthOutcome::Cancelled;
        }
        Err(message) => {
            return ProviderAuthOutcome::Error(format!(
                "Failed to login to {provider_name}: {message}"
            ));
        }
    };
    if ui.is_cancelled() {
        return ProviderAuthOutcome::Cancelled;
    }
    let mut auth = AuthStorage::create(agent_dir);
    auth.set(
        GITHUB_COPILOT_PROVIDER_ID,
        AuthCredential::Oauth {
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
        },
    );
    if let Some(error) = auth.drain_errors().pop() {
        return ProviderAuthOutcome::Error(format!(
            "Failed to login to {provider_name}: could not save the login: {error}"
        ));
    }
    login_status(agent_dir, provider_name)
}

pub(crate) async fn run_xai_login(
    agent_dir: &Path,
    provider_name: &str,
    http: &ReqwestProviderHttp,
    ui: &dyn OAuthLoginUi,
) -> ProviderAuthOutcome {
    let credentials = match login_xai(http, ui).await {
        Ok(credentials) => credentials,
        Err(message) if message == XAI_LOGIN_CANCELLED => {
            return ProviderAuthOutcome::Cancelled;
        }
        Err(message) => {
            return ProviderAuthOutcome::Error(format!(
                "Failed to login to {provider_name}: {message}"
            ));
        }
    };
    if ui.is_cancelled() {
        return ProviderAuthOutcome::Cancelled;
    }
    let mut auth = AuthStorage::create(agent_dir);
    auth.set(
        XAI_PROVIDER_ID,
        AuthCredential::Oauth {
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
        },
    );
    if let Some(error) = auth.drain_errors().pop() {
        return ProviderAuthOutcome::Error(format!(
            "Failed to login to {provider_name}: could not save the login: {error}"
        ));
    }
    login_status(agent_dir, provider_name)
}

/// The oauth status row.
fn login_status(agent_dir: &Path, provider_name: &str) -> ProviderAuthOutcome {
    ProviderAuthOutcome::Status(format!(
        "Logged in to {provider_name}. Credentials saved to {}",
        agent_dir.join("auth.json").display()
    ))
}
