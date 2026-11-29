//! Session export commands: the worker-side handlers for `export_html` and `export_jsonl`
//! (TS `session.exportToHtml` / `exportToJsonl`). The HTML file is built by pa-core's
//! exporter (the embedded template plus the session data); the JSONL export is the current
//! branch re-chained into a linear file.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use pa_types::sync::MutexExt;
use serde_json::{Value, json};

use crate::agent_engine::AgentSessionEngine;
use crate::protocol::{DaemonResponse, response_failure, response_success};
use crate::worker::SessionCore;

/// The `export_*` command set: the engine (system prompt), the session store
/// (entries), the settings dirs (theme resolution), the session cwd.
pub(crate) struct ExportCommands {
    engine: Arc<AgentSessionEngine>,
    core: Arc<Mutex<SessionCore>>,
    agent_dir: PathBuf,
}

impl ExportCommands {
    pub(crate) fn new(
        engine: Arc<AgentSessionEngine>,
        core: Arc<Mutex<SessionCore>>,
        agent_dir: PathBuf,
    ) -> Self {
        ExportCommands {
            engine,
            core,
            agent_dir,
        }
    }

    /// `export_html`: render the session to a standalone HTML file; the
    /// response carries the written path (TS `{ path }`).
    pub(crate) async fn export_html(&self, payload: &Value) -> DaemonResponse {
        let output_path = payload
            .get("outputPath")
            .and_then(Value::as_str)
            .map(str::to_string);
        match self.export_html_impl(output_path.as_deref()).await {
            Ok(path) => response_success(None, "export_html", Some(json!({ "path": path }))),
            Err(error) => response_failure(None, "export_html", &format!("{error:#}"), None),
        }
    }

    async fn export_html_impl(&self, output_path: Option<&str>) -> Result<String> {
        // The store snapshot under the core lock: the std guard is not `Send`, so the
        // engine reads below await outside the lock.
        let (header, entries, leaf_id, session_file, theme_name) = {
            let core = self.core.lock_or_recover();
            let store = core
                .store
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Session is still initializing"))?;
            let theme_name = self
                .resolved_theme_name(&core)
                .context("resolving the export theme")?;
            let header = serde_json::to_value(&store.header)?;
            let header = match header {
                Value::Object(map) => {
                    // The export's header is the `type: "session"` file line, not just
                    // the typed struct.
                    let mut with_type = serde_json::Map::new();
                    with_type.insert("type".to_string(), Value::String("session".to_string()));
                    with_type.extend(map);
                    Value::Object(with_type)
                }
                other => other,
            };
            let entries: Vec<Value> = store
                .entries()
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, serde_json::Error>>()
                .context("serializing session entries")?;
            (
                header,
                entries,
                store.leaf_id().map(str::to_string),
                store.path.clone(),
                theme_name,
            )
        };
        // The tools read comes first: an absent session builds here (the TS state
        // exists from create), so the best-effort prompt read below then sees it too.
        let tools = self.engine.export_tools().await;
        let rendered_tools = self.engine.export_rendered_tools(&entries).await;
        let data = pa_core::export_html::SessionExportData {
            header,
            entries,
            leaf_id,
            system_prompt: self.engine.export_system_prompt(),
            tools,
            rendered_tools,
        };
        pa_core::export_html::export_session_to_html(
            &data,
            theme_name.as_deref(),
            &self.agent_dir,
            &session_file,
            output_path,
        )
    }

    /// The session's configured theme name (TS `settingsManager.getTheme()`)
    /// resolved against the session's cwd and the agent dir.
    fn resolved_theme_name(&self, core: &SessionCore) -> Result<Option<String>> {
        let cwd = if core.cwd.is_empty() {
            std::env::current_dir().unwrap_or_default()
        } else {
            PathBuf::from(&core.cwd)
        };
        let settings = pa_core::settings::SettingsManager::create(&cwd, &self.agent_dir);
        Ok(settings.get_theme().map(str::to_string))
    }

    /// `export_jsonl`: the current branch re-chained linearly into a JSONL
    /// file; the response carries the resolved path (TS `{ path }`).
    pub(crate) fn export_jsonl(&self, payload: &Value) -> DaemonResponse {
        let output_path = payload
            .get("outputPath")
            .and_then(Value::as_str)
            .map(str::to_string);
        match self.export_jsonl_impl(output_path.as_deref()) {
            Ok(path) => response_success(None, "export_jsonl", Some(json!({ "path": path }))),
            Err(error) => response_failure(None, "export_jsonl", &format!("{error:#}"), None),
        }
    }

    fn export_jsonl_impl(&self, output_path: Option<&str>) -> Result<String> {
        let core = self.core.lock_or_recover();
        let store = core
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Session is still initializing"))?;
        // A relative (or omitted) output path lands in the daemon process
        // cwd, like the TS `resolve` default.
        let cwd = if core.cwd.is_empty() {
            std::env::current_dir().unwrap_or_default()
        } else {
            PathBuf::from(&core.cwd)
        };
        let file_path = match output_path {
            Some(path) => {
                let absolute = Path::new(path);
                if absolute.is_absolute() {
                    absolute.to_path_buf()
                } else {
                    cwd.join(path)
                }
            }
            None => cwd.join(format!(
                "session-{}.jsonl",
                pa_core::session::manager::format_iso_now().replace([':', '.'], "-")
            )),
        };
        if let Some(parent) = file_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let header = json!({
            "type": "session",
            "version": pa_core::session::CURRENT_SESSION_VERSION,
            "id": store.session_id(),
            "timestamp": pa_core::session::manager::format_iso_now(),
            "cwd": core.cwd,
        });
        let mut lines = vec![serde_json::to_string(&header)?];
        // The branch walks root-to-leaf; parent ids re-chain linearly so
        // the exported file resumes as one straight session.
        let mut previous: Option<String> = None;
        for entry in store.branch() {
            let mut value = serde_json::to_value(entry)?;
            if let Some(map) = value.as_object_mut() {
                match previous.clone() {
                    Some(parent) => map.insert("parentId".to_string(), Value::String(parent)),
                    None => map.insert("parentId".to_string(), Value::Null),
                };
            }
            previous = value.get("id").and_then(Value::as_str).map(str::to_string);
            lines.push(serde_json::to_string(&value)?);
        }
        let body = format!("{}\n", lines.join("\n"));
        std::fs::write(&file_path, body)
            .with_context(|| format!("writing {}", file_path.display()))?;
        Ok(file_path.to_string_lossy().into_owned())
    }
}

/// The export's custom-tool renderer: resolves a tool by name against the
/// session's live registry. The Rust tool surface carries no render functions,
/// so the export falls back to the template's generic tool rendering.
pub(crate) struct ExportToolRenderer<'a> {
    /// The session's live tool registry (TS `getToolDefinition` source).
    pub tools: &'a [std::sync::Arc<dyn pa_agent::types::AgentTool>],
}

impl pa_core::export_html::ToolHtmlRenderer for ExportToolRenderer<'_> {
    fn render_call(&self, _tool_call_id: &str, tool_name: &str, _args: &Value) -> Option<String> {
        // Registry lookup first (TS `getToolDefinition`): an unregistered tool never
        // renders; a registered one has no render function.
        self.tools.iter().find(|tool| tool.name() == tool_name)?;
        None
    }

    fn render_result(
        &self,
        _tool_call_id: &str,
        tool_name: &str,
        _result: &[Value],
        _details: &Value,
        _is_error: bool,
    ) -> Option<pa_core::export_html::RenderedToolResult> {
        self.tools.iter().find(|tool| tool.name() == tool_name)?;
        None
    }
}
