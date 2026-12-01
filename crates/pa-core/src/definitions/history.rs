//! The version history of each definition: one JSON line per saved text
//! in `<agent dir>/definition-history/<kind>/<name>.jsonl`, appended on
//! every save, so any earlier text can be shown or restored.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{DefinitionKind, file_stem};

/// The history directory inside the agent directory.
pub const HISTORY_DIR: &str = "definition-history";

/// One recorded text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub version: u32,
    /// When it was saved (ISO 8601).
    pub at: String,
    /// The definition file it was saved to.
    pub path: String,
    /// Who saved it: `original`, `edit`, `proposal`, `refinement:<id>`,
    /// `rollback`, `removed`.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub text: String,
}

fn index_path(agent_dir: &Path, kind: DefinitionKind, name: &str) -> PathBuf {
    agent_dir
        .join(HISTORY_DIR)
        .join(kind.as_str())
        .join(format!("{}.jsonl", file_stem(name)))
}

/// `name`'s versions, oldest first; none when it has no history.
#[must_use]
pub fn versions(agent_dir: &Path, kind: DefinitionKind, name: &str) -> Vec<Version> {
    std::fs::read_to_string(index_path(agent_dir, kind, name))
        .map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Record `text` as `name`'s next version; returns its number.
///
/// # Errors
///
/// The history file cannot be written.
pub fn append(
    agent_dir: &Path,
    kind: DefinitionKind,
    name: &str,
    path: &Path,
    text: &str,
    source: &str,
    reason: Option<&str>,
) -> std::io::Result<u32> {
    let index = index_path(agent_dir, kind, name);
    let version = versions(agent_dir, kind, name)
        .last()
        .map_or(1, |last| last.version + 1);
    let row = Version {
        version,
        at: crate::session::manager::format_iso_now(),
        path: path.display().to_string(),
        source: source.to_string(),
        reason: reason.map(str::to_string),
        text: text.to_string(),
    };
    if let Some(parent) = index.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(&row).map_err(std::io::Error::other)?;
    line.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&index)?
        .write_all(line.as_bytes())?;
    Ok(version)
}

/// Move a removed definition (`path`: its file, or its skill directory)
/// into the history's trash instead of deleting it, after recording its
/// text as a `removed` version. Returns where it went.
///
/// # Errors
///
/// The trash cannot be written or the definition cannot be moved.
pub fn trash(
    agent_dir: &Path,
    kind: DefinitionKind,
    name: &str,
    path: &Path,
    file: &Path,
) -> std::io::Result<PathBuf> {
    if let Ok(text) = std::fs::read_to_string(file) {
        append(agent_dir, kind, name, file, &text, "removed", None)?;
    }
    let stamp = crate::session::manager::format_iso_now().replace(':', "-");
    let target = agent_dir
        .join(HISTORY_DIR)
        .join("trash")
        .join(kind.as_str())
        .join(format!("{}-{stamp}", file_stem(name)));
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(path, &target)?;
    Ok(target)
}
