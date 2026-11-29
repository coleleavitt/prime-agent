//! The Codex Subscription login: the browser authorization URL block, the
//! manual paste racing the localhost callback, the token exchange, and the
//! credential write under `openai-codex`, all through the inline auth panel.
//! Cancellation (#2770): the pane marks the shared flag on exit; this flow
//! checks it before the credential write.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use pa_ai::oauth::{
    CodexLoginUi,
    DEFAULT_ORIGINATOR,
    LOGIN_CANCELLED,
    ReqwestCodexHttp,
    login_openai_codex,
};
use pa_core::auth::{AuthCredential, AuthStorage, OPENAI_CODEX_PROVIDER_ID};
use pa_tui::auth_panel::{AuthPanelHandle, PastePromptTone, PasteStyle};
use pa_tui::provider_auth::ProviderAuthOutcome;

pub(crate) struct PanelCodexLoginUi {
    panel: AuthPanelHandle,
}

impl PanelCodexLoginUi {
    pub(crate) fn new(panel: AuthPanelHandle) -> Self {
        PanelCodexLoginUi { panel }
    }
}

impl CodexLoginUi for PanelCodexLoginUi {
    fn on_auth(&self, url: &str, instructions: &str) {
        self.panel.auth_url(url, Some(instructions));
        pa_core::platform::browser::open_in_browser(url);
    }

    fn on_manual_code_input(&self) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send>>> {
        let panel = self.panel.clone();
        Some(Box::pin(async move {
            panel
                .paste_prompt(
                    "Paste redirect URL below, or complete login in browser:",
                    PastePromptTone::Muted,
                    PasteStyle::Visible,
                )
                .await
        }))
    }

    fn on_prompt(&self, message: &str) -> Pin<Box<dyn Future<Output = Option<String>> + Send>> {
        let panel = self.panel.clone();
        let message = message.to_string();
        Box::pin(async move {
            panel
                .paste_prompt(&message, PastePromptTone::Text, PasteStyle::Visible)
                .await
        })
    }

    fn is_cancelled(&self) -> bool {
        self.panel.cancelled()
    }
}

/// Run the flow, store the credential, and report the status; a
/// cancelled surface stays silent.
pub(crate) async fn run_codex_subscription_login(
    agent_dir: &Path,
    provider_name: &str,
    http: &ReqwestCodexHttp,
    ui: &dyn CodexLoginUi,
) -> ProviderAuthOutcome {
    let credentials = match login_openai_codex(http, ui, DEFAULT_ORIGINATOR).await {
        Ok(credentials) => credentials,
        Err(message) if message == LOGIN_CANCELLED => {
            return ProviderAuthOutcome::Cancelled;
        }
        Err(message) => {
            return ProviderAuthOutcome::Error(format!(
                "Failed to login to {provider_name}: {message}"
            ));
        }
    };
    // The pane exited while the login ran: no credential write lands.
    if ui.is_cancelled() {
        return ProviderAuthOutcome::Cancelled;
    }
    let mut auth = AuthStorage::create(agent_dir);
    auth.set(
        OPENAI_CODEX_PROVIDER_ID,
        AuthCredential::Oauth {
            access: credentials.access,
            refresh: Some(credentials.refresh),
            expires: credentials.expires,
            account_id: Some(credentials.account_id),
            endpoint: None,
            token_endpoint: None,
            client_id: None,
            resource: None,
            issuer: None,
            audience_mode: None,
            enterprise_url: None,
        },
    );
    if let Some(error) = auth.drain_errors().pop() {
        return ProviderAuthOutcome::Error(format!(
            "Failed to login to {provider_name}: could not save the login: {error}"
        ));
    }
    ProviderAuthOutcome::Status(format!(
        "Logged in to {provider_name}. Credentials saved to {}",
        agent_dir.join("auth.json").display()
    ))
}
