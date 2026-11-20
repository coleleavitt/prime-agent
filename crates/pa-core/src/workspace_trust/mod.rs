//! Workspace trust: the gate on project-scope configuration that can run
//! code or change the agent's instructions.
//!
//! A cloned repository can carry `.prime/agent/settings.json` (hooks,
//! prompt, skill and other keys), `SYSTEM.md` / `APPEND_SYSTEM.md`, prompt
//! templates, and project skills. None of it applies until the user trusts
//! the workspace. Trust never runs a project Python skill's code (its
//! instructions load, its package is never installed or imported), and some
//! project settings never apply even then (the shell, npm, package and MCP
//! keys, `settings::manager::PROJECT_INERT_SETTINGS_KEYS`): the gate does
//! not list those keys. The decision is recorded in `<agentDir>/trusted-workspaces.json`,
//! keyed by the workspace's canonical path and pinned to a content hash
//! of the gated files, so a change to them asks again.
//!
//! [`evaluate`] is the single read every entry point goes through
//! (`SettingsManager::create` consults it), so the interactive client,
//! print/json/rpc/acp modes, and daemon workers enforce one answer. Only
//! the composition root asks the user; a worker never prompts.

mod fingerprint;
mod store;

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::Result;
pub use store::{TRUST_STORE_FILE, TrustDecision, TrustRecord};

/// Project settings keys that still apply in an untrusted workspace.
///
/// Each one only changes presentation or turn behaviour within providers
/// and models the user already configured: none names a command, a path,
/// a package, a server, or a prompt, and none raises an autonomy or cost
/// limit. Every other key (including unknown ones) is ignored until the
/// workspace is trusted, so a key added later fails closed.
pub const UNTRUSTED_PROJECT_SETTINGS_KEYS: &[&str] = &[
    "theme",
    "defaultProvider",
    "defaultModel",
    "defaultThinkingLevel",
    "enabledModels",
    "thinkingBudgets",
    "steeringMode",
    "followUpMode",
    "transport",
    "compaction",
    "branchSummary",
    "retry",
    "terminal",
    "images",
    "treeFilterMode",
    "chatDetail",
    "editorPaddingX",
    "autocompleteMaxVisible",
    "showHardwareCursor",
    "markdown",
    "warnings",
    "quietStartup",
    "requestTiming",
    "enableSkillCommands",
    // Tighten-only: the resolver (`crate::os_sandbox`) lets a project scope enable or narrow
    // the OS sandbox, never loosen it or add writable roots.
    "sandbox",
];

/// Whether a project settings entry applies in an untrusted workspace: a
/// key from [`UNTRUSTED_PROJECT_SETTINGS_KEYS`], or a tighten-only trace
/// opt-out (`agentTraces.enabled: false`). A project may withdraw trace
/// sharing for its own sessions, but an untrusted one never opts the user in.
#[must_use]
pub fn is_untrusted_safe_setting(key: &str, value: &serde_json::Value) -> bool {
    UNTRUSTED_PROJECT_SETTINGS_KEYS.contains(&key)
        || (key == "agentTraces" && value.get("enabled") == Some(&serde_json::Value::Bool(false)))
}

/// One piece of project configuration the gate holds back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatedItem {
    /// `.prime/agent/settings.json` keys outside the safe list.
    SettingsKeys(Vec<String>),
    /// `.prime/agent/SYSTEM.md`: replaces the system prompt.
    SystemPrompt,
    /// `.prime/agent/APPEND_SYSTEM.md`: appends to the system prompt.
    AppendSystemPrompt,
    /// `.prime/agent/prompts/`: prompt templates.
    PromptTemplates,
    /// A project skill directory (`.prime/agent/skills/`, an ancestor's
    /// `.agents/skills/` or `.claude/skills/`, or a project `skills`
    /// settings entry): its skills' instructions reach the model (a Python
    /// skill's code never runs), its Claude Code skills can run shell
    /// blocks when invoked.
    ProjectSkills(String),
    /// A project directory a composition root registered as gated
    /// ([`register_gated_project_dir`]): `.prime/agent/<dir>/`.
    ProjectDir { dir: String, label: String },
    /// A Claude Code directory in the project (`.claude/commands/` and
    /// `.claude/skills/`: custom commands and skills, which can run shell
    /// blocks; `.claude/output-styles/`: styles that rewrite the system
    /// prompt).
    ClaudeDir { dir: String, label: String },
    /// A project Claude Code settings file (`.claude/settings.json`,
    /// `.claude/settings.local.json`) with keys that run code or loosen the
    /// session (hooks, statusLine, env, ...), gated while the user settings
    /// opt into Claude Code's files.
    ClaudeSettings { file: String, keys: Vec<String> },
    /// A project file a composition root registered as gated
    /// ([`register_gated_project_file`]): `<path>` under the workspace root.
    ProjectFile { path: String, label: String },
}

impl fmt::Display for GatedItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let config_dir = crate::settings::CONFIG_DIR_NAME;
        match self {
            GatedItem::SettingsKeys(keys) => {
                write!(f, "{config_dir}/settings.json keys: {}", keys.join(", "))
            }
            GatedItem::SystemPrompt => write!(f, "{config_dir}/SYSTEM.md"),
            GatedItem::AppendSystemPrompt => write!(f, "{config_dir}/APPEND_SYSTEM.md"),
            GatedItem::PromptTemplates => write!(f, "{config_dir}/prompts/ (prompt templates)"),
            GatedItem::ProjectSkills(location) => write!(f, "{location} (project skills)"),
            GatedItem::ProjectDir { dir, label } => write!(f, "{config_dir}/{dir}/ ({label})"),
            GatedItem::ClaudeDir { dir, label } => write!(f, ".claude/{dir}/ ({label})"),
            GatedItem::ClaudeSettings { file, keys } => {
                write!(f, "{file} keys: {}", keys.join(", "))
            }
            GatedItem::ProjectFile { path, label } => write!(f, "{path} ({label})"),
        }
    }
}

/// Project directories the composition root gates beyond the native ones:
/// `(dir under .prime/agent, label)`.
static GATED_PROJECT_DIRS: std::sync::Mutex<Vec<(&'static str, &'static str)>> =
    std::sync::Mutex::new(Vec::new());

/// Gate the project directory `.prime/agent/<dir>/` like project skills: a
/// workspace whose `dir` has entries needs trust, and its content is part
/// of the trusted fingerprint (a change asks again). For what a composition
/// root loads from a project and runs (`label` names it in the trust
/// prompt). Idempotent; call before the first evaluation.
pub fn register_gated_project_dir(dir: &'static str, label: &'static str) {
    let mut dirs = GATED_PROJECT_DIRS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !dirs.iter().any(|(known, _)| *known == dir) {
        dirs.push((dir, label));
    }
}

fn gated_project_dirs() -> Vec<(&'static str, &'static str)> {
    GATED_PROJECT_DIRS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Project files the composition root gates: `(path under the workspace
/// root, label)`.
static GATED_PROJECT_FILES: std::sync::Mutex<Vec<(&'static str, &'static str)>> =
    std::sync::Mutex::new(Vec::new());

/// Gate the project file `<workspace>/<path>` (a configuration file a
/// composition root loads from a project and runs, such as `.lsp.json`'s
/// server commands): a workspace that has the file needs trust, and its
/// bytes are part of the trusted fingerprint (a change asks again). `path`
/// may also name a directory under the workspace root (outside
/// `.prime/agent/`, unlike [`register_gated_project_dir`]), gated while it
/// has entries, its whole content fingerprinted. `label` names it in the
/// trust prompt. Idempotent; call before the first evaluation.
pub fn register_gated_project_file(path: &'static str, label: &'static str) {
    let mut files = GATED_PROJECT_FILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !files.iter().any(|(known, _)| *known == path) {
        files.push((path, label));
    }
}

fn gated_project_files() -> Vec<(&'static str, &'static str)> {
    GATED_PROJECT_FILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// The trust answer for one workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustState {
    /// Nothing to gate: the workspace carries no gated project
    /// configuration, or its project config dir is the agent dir itself.
    NotRequired,
    /// Trusted, and the gated content still matches the recorded hash.
    Trusted,
    /// The user declined this exact content.
    Denied,
    /// No decision recorded for this workspace.
    Unknown,
    /// A decision exists, but the gated content changed since.
    Changed,
}

/// The evaluated trust of one workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTrustStatus {
    /// The canonical workspace path (the store key).
    pub workspace: PathBuf,
    pub state: TrustState,
    /// What the gate holds back while untrusted (empty when nothing is gated).
    pub gated: Vec<GatedItem>,
}

impl WorkspaceTrustStatus {
    /// Project configuration applies.
    #[must_use]
    pub fn is_trusted(&self) -> bool {
        match self.state {
            TrustState::NotRequired | TrustState::Trusted => true,
            TrustState::Denied | TrustState::Unknown | TrustState::Changed => false,
        }
    }

    /// The user has not answered for the current content: an interactive
    /// client asks; a headless one prints [`Self::notice`].
    #[must_use]
    pub fn needs_decision(&self) -> bool {
        match self.state {
            TrustState::Unknown | TrustState::Changed => true,
            TrustState::NotRequired | TrustState::Trusted | TrustState::Denied => false,
        }
    }

    /// The one-paragraph notice a mode prints when it skipped project
    /// configuration; `None` when nothing was skipped.
    #[must_use]
    pub fn notice(&self) -> Option<String> {
        let reason = match self.state {
            TrustState::NotRequired | TrustState::Trusted => return None,
            TrustState::Unknown => "is not trusted",
            TrustState::Denied => "was not trusted when you were asked",
            TrustState::Changed => "changed its project configuration since you last decided",
        };
        let items = self
            .gated
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        Some(format!(
            "Workspace {} {reason}, so its project configuration was not loaded ({items}). \
             Run `prime-agent trust` in this directory, or pass --trust-workspace, to load it.",
            self.workspace.display()
        ))
    }
}

/// The store file for an agent dir.
#[must_use]
pub fn store_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join(TRUST_STORE_FILE)
}

/// The canonical store key for a workspace (the path as given when it
/// cannot be canonicalized).
#[must_use]
pub fn workspace_key(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

/// Evaluate a workspace's trust against the store. Never prompts and never
/// writes; an unreadable or corrupt store reads as "no decision" (closed).
#[must_use]
pub fn evaluate(cwd: &Path, agent_dir: &Path) -> WorkspaceTrustStatus {
    let workspace = workspace_key(cwd);
    let inputs = fingerprint::TrustInputs::collect(cwd, agent_dir);
    if inputs.is_empty() {
        return WorkspaceTrustStatus {
            workspace,
            state: TrustState::NotRequired,
            gated: Vec::new(),
        };
    }
    let gated = inputs.gated();
    let state = match store::read_record(agent_dir, &workspace) {
        None => TrustState::Unknown,
        Some(record) if record.content_hash != inputs.digest() => TrustState::Changed,
        Some(record) => match record.decision {
            TrustDecision::Trusted => TrustState::Trusted,
            TrustDecision::Denied => TrustState::Denied,
        },
    };
    WorkspaceTrustStatus {
        workspace,
        state,
        gated,
    }
}

/// Record a decision for the workspace's current gated content.
///
/// # Errors
///
/// Returns an error when the store cannot be locked, parsed, or written.
pub fn record(
    cwd: &Path,
    agent_dir: &Path,
    decision: TrustDecision,
) -> Result<WorkspaceTrustStatus> {
    let workspace = workspace_key(cwd);
    let digest = fingerprint::TrustInputs::collect(cwd, agent_dir).digest();
    store::update(agent_dir, |records| {
        records.insert(
            workspace.display().to_string(),
            TrustRecord {
                decision,
                content_hash: digest.clone(),
                decided_at_ms: store::now_ms(),
            },
        );
        true
    })?;
    Ok(evaluate(cwd, agent_dir))
}

/// Carry a trust decision to a new checkout of the same project (a managed
/// worktree): `to` becomes trusted only when `from` is explicitly trusted
/// and `to`'s gated content is byte-identical to `from`'s, so trust never
/// extends to configuration the user has not seen. True when recorded.
///
/// # Errors
///
/// Returns an error when the store cannot be locked, parsed, or written.
pub fn carry_trust(from: &Path, to: &Path, agent_dir: &Path) -> Result<bool> {
    if evaluate(from, agent_dir).state != TrustState::Trusted {
        return Ok(false);
    }
    let target = evaluate(to, agent_dir);
    if target.state == TrustState::NotRequired || target.state == TrustState::Trusted {
        return Ok(false);
    }
    let same_content = fingerprint::TrustInputs::collect(from, agent_dir).digest()
        == fingerprint::TrustInputs::collect(to, agent_dir).digest();
    if !same_content {
        return Ok(false);
    }
    record(to, agent_dir, TrustDecision::Trusted)?;
    Ok(true)
}

/// Re-pin a trusted workspace's record to its current content: the
/// product's own writes to gated project settings (package installs,
/// resource toggles) must not revoke the trust the user gave. A workspace
/// without a `trusted` record is left alone.
///
/// # Errors
///
/// Returns an error when the store cannot be locked, parsed, or written.
pub fn refresh_trusted(cwd: &Path, agent_dir: &Path) -> Result<()> {
    let key = workspace_key(cwd).display().to_string();
    let digest = fingerprint::TrustInputs::collect(cwd, agent_dir).digest();
    store::update(agent_dir, |records| match records.get_mut(&key) {
        Some(record) if record.decision == TrustDecision::Trusted => {
            if record.content_hash == digest {
                return false;
            }
            record.content_hash.clone_from(&digest);
            record.decided_at_ms = store::now_ms();
            true
        }
        Some(_) | None => false,
    })
}

/// Every recorded decision, keyed by canonical workspace path.
///
/// # Errors
///
/// Returns an error when the store exists but cannot be read or parsed.
pub fn list(agent_dir: &Path) -> Result<Vec<(String, TrustRecord)>> {
    Ok(store::read_all(agent_dir)?.into_iter().collect())
}

#[cfg(test)]
mod tests;
