//! One agent definition file: Claude Code's `.claude/agents/<name>.md`
//! shape, YAML frontmatter over a Markdown body that becomes the agent's
//! instructions.
//!
//! Frontmatter keys read (Claude Code's names): `name` and `description`
//! (required), `tools` and `disallowedTools` (a comma-separated string or a
//! list), `model`, `effort`, `color`, `isolation` (`worktree`), `memory`,
//! `skills`, `maxTurns`, `background`, `initialPrompt`, `permissionMode`
//! (narrows the session's mode; `plan` starts the child in plan mode),
//! `omitClaudeMd` (no instruction files), `mcpServers` (server names, or
//! inline configs the session adds). `hooks` is accepted and ignored.
//! `background` holds for every `rlm.spawn` child, which always runs in the
//! background.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// Where a definition was discovered; earlier scopes win a name collision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentSource {
    /// `.prime/agents` or `.claude/agents` in the working directory or an
    /// ancestor inside the repository.
    Project,
    /// `<agent dir>/agents` or `~/.claude/agents`.
    User,
    /// `--agents` on the command line (Claude Code's `flagSettings`).
    CliArg,
    /// Shipped with prime-agent ([`super::builtin`]); any other source of
    /// the same name overrides it.
    BuiltIn,
}

impl AgentSource {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
            Self::CliArg => "cliArg",
            Self::BuiltIn => "builtIn",
        }
    }
}

/// How a spawned agent is isolated from its parent's checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentIsolation {
    /// A fresh git worktree of the parent's repository.
    Worktree,
}

impl AgentIsolation {
    /// Parse the `isolation` value (`worktree`); anything else is `None`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "worktree" => Some(Self::Worktree),
            _ => None,
        }
    }
}

/// One parsed agent definition.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefinition {
    /// The agent type (`rlm.spawn(agent=...)`).
    pub name: String,
    /// When to use the agent (the listing line).
    pub description: String,
    /// The Markdown body: the agent's instructions.
    pub prompt: String,
    /// The allowed tools; `None` allows every tool.
    pub tools: Option<Vec<String>>,
    pub disallowed_tools: Vec<String>,
    /// A model selector; `None` (or `inherit`) keeps the parent's.
    pub model: Option<String>,
    /// The reasoning effort, a thinking level (`low` .. `max`).
    pub effort: Option<String>,
    pub color: Option<String>,
    pub isolation: Option<AgentIsolation>,
    /// Claude Code's persistent agent memory scope (`user`, `project`,
    /// `local`; see [`super::AgentMemory`]).
    pub memory: Option<String>,
    /// Skills the agent loads before its task.
    pub skills: Vec<String>,
    pub max_turns: Option<u32>,
    /// Whether the agent is meant to run in the background (every
    /// `rlm.spawn` child does).
    pub background: bool,
    /// A first user turn sent before the task prompt.
    pub initial_prompt: Option<String>,
    /// Claude Code's `permissionMode` in its spelling (`default`,
    /// `acceptEdits`, `plan`, `bypassPermissions`, `dontAsk`); it can only
    /// narrow the session's mode.
    #[serde(default)]
    pub permission_mode: Option<String>,
    /// Claude Code's `omitClaudeMd`: the session loads no instruction files.
    #[serde(default)]
    pub omit_claude_md: bool,
    /// Claude Code's `mcpServers`: a list of configured server names and
    /// `{name: config}` objects, or one `{name: config}` object.
    #[serde(default)]
    pub mcp_servers: Option<Value>,
    pub source: AgentSource,
    pub path: PathBuf,
}

/// A list-valued key: a YAML list of strings or one comma-separated string.
fn string_list(value: Option<&Value>) -> Option<Vec<String>> {
    match value? {
        Value::String(text) => Some(
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect(),
        ),
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect(),
        ),
        _ => None,
    }
}

fn string_key(frontmatter: &Value, key: &str) -> Option<String> {
    frontmatter
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Claude Code's permission mode names, by how much they allow: a mode
/// later in the list narrows one earlier.
pub const PERMISSION_MODES_BY_LATITUDE: [&str; 5] = [
    "bypassPermissions",
    "acceptEdits",
    "default",
    "dontAsk",
    "plan",
];

/// A `permissionMode` value in Claude Code's spelling (case, `-` and `_`
/// ignored); `None` for an unknown one.
#[must_use]
pub fn normalize_permission_mode(mode: &str) -> Option<String> {
    let folded: String = mode
        .chars()
        .filter(|ch| !matches!(ch, '-' | '_'))
        .flat_map(char::to_lowercase)
        .collect();
    PERMISSION_MODES_BY_LATITUDE
        .iter()
        .find(|known| known.to_lowercase() == folded)
        .map(|known| (*known).to_string())
}

/// Whether an agent's `declared` mode narrows the session's `current` one
/// (both in Claude Code's spelling; an unknown name never narrows).
#[must_use]
pub fn narrows_permission_mode(declared: &str, current: &str) -> bool {
    let rank = |mode: &str| {
        PERMISSION_MODES_BY_LATITUDE
            .iter()
            .position(|known| *known == mode)
    };
    match (rank(declared), rank(current)) {
        (Some(declared), Some(current)) => declared > current,
        _ => false,
    }
}

/// Whether `name` is a usable agent type: letters, digits, `-`, `_`, `.`,
/// `:`, at most 64 characters.
#[must_use]
pub fn is_valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

/// Parse one definition file's text. `Err` names what is missing or
/// invalid (the discovery diagnostic).
///
/// # Errors
///
/// No frontmatter, a missing or invalid `name`, or a missing `description`.
pub fn parse_agent_definition(
    content: &str,
    path: &Path,
    source: AgentSource,
) -> Result<AgentDefinition, String> {
    let (frontmatter, body) = crate::skills::frontmatter::parse_frontmatter(content);
    if frontmatter
        .as_object()
        .is_none_or(serde_json::Map::is_empty)
    {
        return Err("missing YAML frontmatter".to_string());
    }
    definition_from_fields(&frontmatter, &body, path, source)
}

/// One `--agents` entry (Claude Code's JSON shape: `description`, `prompt`,
/// and the frontmatter keys) named `name`.
///
/// # Errors
///
/// The entry is not an object, or lacks `description` or `prompt`.
pub fn parse_agent_json(name: &str, value: &Value) -> Result<AgentDefinition, String> {
    let Some(entry) = value.as_object() else {
        return Err(format!("agent {name:?} must be an object"));
    };
    let prompt = entry
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.trim().is_empty())
        .ok_or_else(|| format!("agent {name:?}: missing required field \"prompt\""))?;
    let mut fields = entry.clone();
    fields.insert("name".into(), Value::String(name.to_string()));
    definition_from_fields(
        &Value::Object(fields),
        prompt,
        Path::new("--agents"),
        AgentSource::CliArg,
    )
}

fn definition_from_fields(
    frontmatter: &Value,
    body: &str,
    path: &Path,
    source: AgentSource,
) -> Result<AgentDefinition, String> {
    let name = string_key(frontmatter, "name")
        .ok_or_else(|| "missing required field \"name\"".to_string())?;
    if !is_valid_agent_name(&name) {
        return Err(format!("invalid agent name {name:?}"));
    }
    let description = string_key(frontmatter, "description")
        .ok_or_else(|| "missing required field \"description\"".to_string())?;
    let model = string_key(frontmatter, "model").filter(|model| model != "inherit");
    let isolation = match string_key(frontmatter, "isolation") {
        None => None,
        Some(value) => Some(
            AgentIsolation::parse(&value)
                .ok_or_else(|| format!("unsupported isolation {value:?} (use \"worktree\")"))?,
        ),
    };
    let max_turns = frontmatter
        .get("maxTurns")
        .and_then(Value::as_u64)
        .and_then(|turns| u32::try_from(turns).ok())
        .filter(|turns| *turns > 0);
    Ok(AgentDefinition {
        name,
        description,
        prompt: body.trim().to_string(),
        tools: string_list(frontmatter.get("tools")),
        disallowed_tools: string_list(frontmatter.get("disallowedTools")).unwrap_or_default(),
        model,
        effort: string_key(frontmatter, "effort").map(|effort| effort.to_lowercase()),
        color: string_key(frontmatter, "color"),
        isolation,
        memory: string_key(frontmatter, "memory"),
        skills: string_list(frontmatter.get("skills")).unwrap_or_default(),
        max_turns,
        background: frontmatter.get("background").and_then(Value::as_bool) == Some(true),
        initial_prompt: string_key(frontmatter, "initialPrompt"),
        permission_mode: string_key(frontmatter, "permissionMode").and_then(|mode| {
            let normalized = normalize_permission_mode(&mode);
            if normalized.is_none() {
                tracing::warn!(
                    target: "pa_core::agents",
                    path = %path.display(),
                    mode,
                    "unknown permissionMode; the agent keeps the session's mode"
                );
            }
            normalized
        }),
        omit_claude_md: frontmatter.get("omitClaudeMd").and_then(Value::as_bool) == Some(true),
        mcp_servers: frontmatter
            .get("mcpServers")
            .filter(|value| value.is_array() || value.is_object())
            .cloned(),
        source,
        path: path.to_path_buf(),
    })
}
