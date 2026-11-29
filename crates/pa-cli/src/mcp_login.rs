//! The composition root's MCP auth flows behind the TUI's
//! `/mcp login <name>` and `/mcp logout <name>` plus the `/mcp` view's
//! api-key credential flow (`key <name>`): resolve the server through
//! the settings + builtin catalog, run the pa-core OAuth login against
//! the inline auth panel (the authorization URL block and the paste
//! fallbacks render in the TUI; the browser launch rides the request),
//! and persist the endpoint-bound credential in the shared auth store —
//! the api-key credentials store their key in the auth slot the runtime
//! reads (the web-search key). The TS interactive client runs the same
//! flow in its own process (auth-flows.ts `runMcpLogin`) and reloads the
//! session; this build surfaces the activation state instead (the skill
//! gating resolves at session build).
use std::path::PathBuf;
use std::pin::Pin;

use anyhow::{Context, Result, anyhow};
use pa_core::auth::{AuthCredential, AuthStorage};
use pa_core::mcp::{McpLoginUi, McpManager, McpManagerOptions, McpServerConfig, ReqwestOAuthHttp};
use pa_tui::auth_panel::{PastePromptTone, PasteStyle};
use pa_tui::client_auth::{AuthFuture, ClientAuthCommands};

/// The CLI's live MCP manager: the shared auth store, the declared servers
/// (`mcpServers`, the approved `.mcp.json` servers and, opted in, Claude
/// Code's), and `mcpCatalogSources` all re-read per resolve. No interactive
/// login: hosts with a login UI call `set_begin_login` before the session
/// registers host handlers.
pub(crate) fn cli_mcp_manager(cwd: &std::path::Path, agent_dir: &std::path::Path) -> McpManager {
    let user_cwd = cwd.to_path_buf();
    let user_agent_dir = agent_dir.to_path_buf();
    let catalog_cwd = cwd.to_path_buf();
    let catalog_agent_dir = agent_dir.to_path_buf();
    let declared_cwd = cwd.to_path_buf();
    let user_servers: pa_core::mcp::UserServersFn = std::sync::Arc::new(move || {
        let settings = pa_core::settings::SettingsManager::create(&user_cwd, &user_agent_dir);
        Some(
            settings
                .settings()
                .mcp_servers
                .clone()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(server, config)| {
                    serde_json::from_value::<McpServerConfig>(config)
                        .ok()
                        .map(|parsed| (server, parsed))
                })
                .collect(),
        )
    });
    let oauth_user_servers = std::sync::Arc::clone(&user_servers);
    let mut manager = McpManager::new(McpManagerOptions {
        auth_storage: AuthStorage::create_with_oauth(
            agent_dir,
            std::sync::Arc::new(pa_core::mcp::McpOAuth::new(oauth_user_servers)),
        ),
        get_user_servers: Box::new(move || user_servers()),
        begin_login: None,
        agent_dir: Some(agent_dir.to_path_buf()),
        get_catalog_sources: Some(Box::new(move || {
            let settings =
                pa_core::settings::SettingsManager::create(&catalog_cwd, &catalog_agent_dir);
            settings
                .settings()
                .mcp_catalog_sources
                .clone()
                .unwrap_or_default()
        })),
        remote_source: None,
    });
    manager.set_declared_servers_source(pa_core::mcp::workspace_declared_servers(
        move || declared_cwd.clone(),
        agent_dir.to_path_buf(),
    ));
    manager
}

#[derive(Clone)]
pub struct TerminalMcpAuth {
    cwd: PathBuf,
    agent_dir: PathBuf,
}

impl TerminalMcpAuth {
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        TerminalMcpAuth {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
        }
    }

    /// The manager that resolves integrations the same way the session engine's
    /// gating does (settings `mcpServers` + the builtin catalog).
    fn manager(&self) -> McpManager {
        cli_mcp_manager(&self.cwd, &self.agent_dir)
    }

    async fn login_inner(
        &self,
        server: &str,
        panel: pa_tui::auth_panel::AuthPanelHandle,
    ) -> Result<String> {
        let ui = PanelMcpLoginUi { panel };
        // Unknown and non-OAuth servers fail with the TS wording.
        let context = self.manager().login_context(server)?;
        context.run(&ui, &ReqwestOAuthHttp::new()).await?;
        // `Connected <name>.` (the skill gating resolves at the next
        // session build).
        Ok(format!(
            "Connected {server}. Its skill activates in new sessions (/new)."
        ))
    }

    /// The inline paste panel's flow: prompt for the ONE credential a pasteable
    /// service collects (the masked field never renders the secret).
    async fn paste_inner(
        &self,
        server: &str,
        panel: pa_tui::auth_panel::AuthPanelHandle,
    ) -> Result<String> {
        let manager = self.manager();
        let service = manager
            .service_descriptor(server)
            .ok_or_else(|| anyhow!("{server} is not a resolved MCP service."))?;
        let pasted = pa_core::mcp::mcp_paste_credential(service).ok_or_else(|| {
            anyhow!("{server} does not collect a single credential; it is not pasteable.")
        })?;
        let prompt = pa_core::mcp::mcp_credential_field_prompt_label(service, &pasted.field);
        let token = panel
            .paste_prompt(
                &format!("Paste the {prompt} for {server}:"),
                PastePromptTone::Text,
                PasteStyle::Masked,
            )
            .await
            .filter(|line| !line.is_empty())
            .ok_or_else(|| anyhow!("Paste cancelled"))?;
        let inputs = manager
            .paste_install_inputs(server)
            .map_err(|message| anyhow!("{message}"))?;
        let outcome = pa_core::mcp::install_static_token(inputs, &token)
            .await
            .map_err(|message| anyhow!("{message}"))?;
        if outcome.verified {
            Ok(format!("Connected {server}."))
        } else {
            Ok(format!(
                "Saved the token for {server}; verification pending{}.",
                outcome
                    .error
                    .map(|error| format!(" ({error})"))
                    .unwrap_or_default()
            ))
        }
    }

    /// The api-key credential flow (the `/mcp` view's key rows): prompt
    /// for the ONE key the credential collects (the masked field never
    /// renders the secret) and store it in the credential's auth slot —
    /// the exact contract the runtime reads (e.g. auth.json's `serper` key,
    /// the `AuthCredential::ApiKey` form).
    async fn api_key_inner(
        &self,
        credential: &str,
        panel: pa_tui::auth_panel::AuthPanelHandle,
    ) -> Result<String> {
        let label = pa_core::mcp::API_KEY_CREDENTIALS
            .iter()
            .find(|(id, _)| *id == credential)
            .map(|(_, label)| *label)
            .ok_or_else(|| anyhow!("{credential} is not a known api-key credential."))?;
        let key = panel
            .paste_prompt(
                &format!("Paste the API key for {label}:"),
                PastePromptTone::Text,
                PasteStyle::Masked,
            )
            .await
            .filter(|line| !line.is_empty())
            .ok_or_else(|| anyhow!("Paste cancelled"))?;
        let mut auth = AuthStorage::create(&self.agent_dir);
        auth.set(
            credential,
            AuthCredential::ApiKey {
                key,
                prime_team: None,
            },
        );
        if let Some(error) = auth.drain_errors().pop() {
            return Err(anyhow!(error)).context("could not save the API key");
        }
        // The skill gate follows this credential (unset
        // `bundledSkills.websearch` resolves with the key), but the skill
        // list resolves at session build — the same moment the key reaches
        // the kernel — so the message carries the activation state like the
        // MCP login flow's wording.
        Ok(format!(
            "Saved API key for {label}. Its skill activates in new sessions (/new)."
        ))
    }

    fn logout_inner(&self, server: &str) -> Result<String> {
        let provider = format!("mcp:{server}");
        let mut auth = AuthStorage::create(&self.agent_dir);
        // A missing credential is a no-op notice, not an error.
        if auth.get_all().get(&provider).is_none() {
            return Ok(format!("{server} is not connected."));
        }
        auth.logout(&provider);
        if let Some(error) = auth.drain_errors().pop() {
            return Err(anyhow!(error)).context("could not remove the stored credential");
        }
        Ok(format!(
            "Disconnected {server}. Its skill deactivates in new sessions (/new)."
        ))
    }
}

impl ClientAuthCommands for TerminalMcpAuth {
    fn login(&self, server: &str, panel: pa_tui::auth_panel::AuthPanelHandle) -> AuthFuture {
        let (auth, server) = (self.clone(), server.to_string());
        Box::pin(async move { auth.login_inner(&server, panel).await })
    }

    fn paste_token(&self, server: &str, panel: pa_tui::auth_panel::AuthPanelHandle) -> AuthFuture {
        let (auth, server) = (self.clone(), server.to_string());
        Box::pin(async move { auth.paste_inner(&server, panel).await })
    }

    fn api_key(&self, credential: &str, panel: pa_tui::auth_panel::AuthPanelHandle) -> AuthFuture {
        let (auth, credential) = (self.clone(), credential.to_string());
        Box::pin(async move { auth.api_key_inner(&credential, panel).await })
    }

    fn logout(&self, server: &str) -> AuthFuture {
        let (auth, server) = (self.clone(), server.to_string());
        Box::pin(async move { auth.logout_inner(&server) })
    }
}

/// The login's inline-panel surface: progress lines, the authorization URL block,
/// and the paste fallbacks drive the auth panel through the request channel; never
/// touches the terminal.
struct PanelMcpLoginUi {
    panel: pa_tui::auth_panel::AuthPanelHandle,
}

impl McpLoginUi for PanelMcpLoginUi {
    fn on_progress(&self, message: &str) {
        // Unguarded chatter — a direct progress line: renders on every
        // surface.
        self.panel.progress_line(message);
    }

    fn on_auth(&self, url: &str, instructions: &str) {
        self.panel.auth_url(url, Some(instructions));
        pa_core::platform::browser::open_in_browser(url);
    }

    fn on_prompt(
        &self,
        message: &str,
        placeholder: &str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<String>> + Send>> {
        let panel = self.panel.clone();
        let message = format!("{message} (e.g. {placeholder})");
        Box::pin(async move {
            panel
                .paste_prompt(&message, PastePromptTone::Text, PasteStyle::Visible)
                .await
                .filter(|line| !line.is_empty())
                .ok_or_else(|| anyhow!("Login cancelled"))
        })
    }

    fn on_manual_code_input(
        &self,
    ) -> Option<Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>> {
        let panel = self.panel.clone();
        Some(Box::pin(async move {
            panel
                .paste_prompt(
                    "Paste the redirect URL below, or complete login in the browser:",
                    PastePromptTone::Muted,
                    PasteStyle::Visible,
                )
                .await
        }))
    }
}
