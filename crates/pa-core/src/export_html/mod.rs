//! Session HTML export: the standalone viewer file a session export
//! produces. The template (see `assets/export-html/NOTICE.md`) is
//! embedded verbatim; the session data rides inside as a base64 JSON
//! blob the template renders client-side.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};
use base64::Engine as _;
use pa_types::session::FileEntry;
use serde::Serialize;
use serde_json::Value;
use sha2::Digest as _;

use self::theme::resolve_export_theme;
use crate::session::manager::SessionManager;

pub mod ansi_to_html;
mod theme;
pub mod tool_render;

pub use self::tool_render::{
    RenderedToolHtml,
    RenderedToolResult,
    ToolHtmlRenderer,
    pre_render_custom_tools,
};

/// The app name in generated export file names.
pub const EXPORT_APP_NAME: &str = "prime-agent";

const TEMPLATE_HTML: &str = include_str!("../../assets/export-html/template.html");
const TEMPLATE_CSS: &str = include_str!("../../assets/export-html/template.css");
const TEMPLATE_JS: &str = include_str!("../../assets/export-html/template.js");
const MARKED_JS: &str = include_str!("../../assets/export-html/vendor/marked.min.js");
const HIGHLIGHT_JS: &str = include_str!("../../assets/export-html/vendor/highlight.min.js");

/// The session data embedded into an exported file; field names are the template's wire contract.
/// Absent optional sections serialize to `null`, which the template treats as "not present".
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionExportData {
    /// The session header entry (`type: "session"` line), as written.
    pub header: Value,
    /// Every non-header entry in file order, as written.
    pub entries: Vec<Value>,
    /// The current leaf entry id (the exported tree's default position).
    pub leaf_id: Option<String>,
    /// The session's assembled system prompt, when the exporter knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// The session's registered tools (`name`/`description`/`parameters`),
    /// when the exporter knows them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    /// Pre-rendered HTML for custom tool calls/results, keyed by tool-call id; the template falls
    /// back to its generic rendering for entries without one. Omitted (not `null`) like TS
    /// `JSON.stringify` drops undefined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rendered_tools: Option<Value>,
}

fn session_basename(session_file: &Path) -> String {
    let name = session_file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.strip_suffix(".jsonl") {
        Some(stripped) => stripped.to_string(),
        None => name,
    }
}

#[must_use]
pub fn default_html_output_path(session_file: &Path) -> String {
    format!(
        "{EXPORT_APP_NAME}-session-{}.html",
        session_basename(session_file)
    )
}

/// Fill the export template: the CSS block, the inline scripts, and the
/// base64 session data.
fn generate_html(data: &SessionExportData, theme: &theme::ExportTheme) -> String {
    let session_data = serde_json::to_string(data).unwrap_or_default();
    let session_data = base64::engine::general_purpose::STANDARD.encode(session_data);
    let css = TEMPLATE_CSS
        .replacen("{{THEME_VARS}}", &theme.theme_vars, 1)
        .replacen("{{BODY_BG}}", &theme.body_bg, 1)
        .replacen("{{CONTAINER_BG}}", &theme.container_bg, 1)
        .replacen("{{INFO_BG}}", &theme.info_bg, 1);
    // Strict CSP for a file people share: only the three inline scripts run (by hash), nothing
    // is fetched, and images are the session's embedded `data:` images.
    let script_hashes: Vec<String> = [MARKED_JS, HIGHLIGHT_JS, TEMPLATE_JS]
        .iter()
        .map(|script| {
            let digest = sha2::Sha256::digest(script.as_bytes());
            format!(
                "'sha256-{}'",
                base64::engine::general_purpose::STANDARD.encode(digest)
            )
        })
        .collect();
    let csp = format!(
        "default-src 'none'; script-src {}; style-src 'unsafe-inline'; img-src data:; \
         base-uri 'none'; form-action 'none'",
        script_hashes.join(" ")
    );
    TEMPLATE_HTML
        .replacen("{{CSP}}", &csp, 1)
        .replacen("{{CSS}}", &css, 1)
        .replacen("{{JS}}", TEMPLATE_JS, 1)
        .replacen("{{SESSION_DATA}}", &session_data, 1)
        .replacen("{{MARKED_JS}}", MARKED_JS, 1)
        .replacen("{{HIGHLIGHT_JS}}", HIGHLIGHT_JS, 1)
}

/// Write the export file and return the output path as the caller will
/// report it (the given path verbatim, or the default name).
fn write_export(html: &str, session_file: &Path, output_path: Option<&str>) -> Result<String> {
    let output = output_path.map_or_else(|| default_html_output_path(session_file), str::to_string);
    std::fs::write(&output, html)?;
    Ok(output)
}

/// Export a session to HTML (the daemon worker's `export_html` command).
///
/// `theme_name` is resolved against `agent_dir`; `session_file` names the default
/// output file; a given `output_path` is used verbatim.
///
/// # Errors
///
/// Returns an error when the configured theme cannot be resolved or the export file
/// cannot be written.
pub fn export_session_to_html(
    data: &SessionExportData,
    theme_name: Option<&str>,
    agent_dir: &Path,
    session_file: &Path,
    output_path: Option<&str>,
) -> Result<String> {
    let theme = resolve_export_theme(theme_name, agent_dir)?;
    let html = generate_html(data, &theme);
    write_export(&html, session_file, output_path)
}

/// Export an arbitrary session file to HTML (the CLI `session export` command). Loads
/// the file exactly like a session open (repair and migration included), so the
/// exported data is what a resume would see.
///
/// # Errors
///
/// Returns an error when the input file cannot be loaded or migrated, the theme
/// cannot be resolved, or the file cannot be written.
pub fn export_from_file(
    input_path: &Path,
    output_path: Option<&str>,
    agent_dir: &Path,
) -> Result<String> {
    if !input_path.exists() {
        bail!("File not found: {}", input_path.display());
    }
    let data = session_data_from_file(input_path)?;
    let theme = resolve_export_theme(None, agent_dir)?;
    let html = generate_html(&data, &theme);
    write_export(&html, input_path, output_path)
}

/// The export's tools section: each tool's model-facing contract (name/description/JSON-schema
/// parameters).
pub fn tools_section(tools: &[Arc<dyn pa_agent::types::AgentTool>]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name(),
                "description": tool.description(),
                "parameters": tool.parameters(),
            })
        })
        .collect()
}

fn session_data_from_file(input_path: &Path) -> Result<SessionExportData> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut manager = SessionManager::in_memory(&cwd);
    manager.set_session_file(input_path.to_path_buf(), None);
    let entries = manager.get_all_entries();
    let header = entries
        .iter()
        .find_map(|entry| match entry {
            FileEntry::Header { .. } => Some(serde_json::to_value(entry)),
            _ => None,
        })
        .transpose()?;
    let body: Vec<Value> = entries
        .iter()
        .filter(|entry| !matches!(entry, FileEntry::Header { .. }))
        .map(serde_json::to_value)
        .collect::<Result<_, serde_json::Error>>()?;
    let leaf_id = body
        .last()
        .and_then(|entry| entry.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(SessionExportData {
        header: header.unwrap_or(Value::Null),
        entries: body,
        leaf_id,
        system_prompt: None,
        tools: None,
        rendered_tools: None,
    })
}
