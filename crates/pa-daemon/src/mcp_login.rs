//! The daemon worker's MCP login surface behind the `mcp.begin_login` host
//! request: browser + local callback only — the detached worker has no
//! paste path; the interactive client surfaces its own login (`/mcp
//! login`), and both persist to the same `auth.json`.

use std::sync::Arc;

use anyhow::{Result, anyhow};
use pa_core::mcp::{McpLoginUi, McpManager};

/// Browser + callback login UI for daemon workers.
pub struct WorkerMcpLoginUi;

impl McpLoginUi for WorkerMcpLoginUi {
    fn on_progress(&self, message: &str) {
        eprintln!("pa-daemon: MCP login: {message}");
    }

    fn on_auth(&self, url: &str, instructions: &str) {
        // The browser is the interface (the TS dialog tries the same
        // fire-and-forget launch and keeps showing the URL on failure).
        pa_core::platform::browser::open_in_browser(url);
        eprintln!("pa-daemon: MCP login: {url} — {instructions}");
    }

    fn on_prompt(
        &self,
        _message: &str,
        _placeholder: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send>> {
        // No prompt surface in the worker: this path only runs when the
        // callback settled without a code, so the login is over.
        Box::pin(async { Err(anyhow!("Login cancelled")) })
    }

    fn on_manual_code_input(
        &self,
    ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>> {
        None
    }
}

/// Wire the worker login into a manager so its `mcp.begin_login` host
/// request runs the full OAuth flow. Call before the session registers
/// host handlers.
pub fn wire_worker_mcp_login(
    manager: &Arc<std::sync::Mutex<McpManager>>,
    ui: Arc<dyn McpLoginUi>,
    http: Arc<pa_core::mcp::ReqwestOAuthHttp>,
) {
    pa_core::mcp::wire_begin_login(manager, ui, http);
}
