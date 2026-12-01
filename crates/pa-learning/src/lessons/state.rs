//! What the lessons pass remembers between runs: when each skill last got
//! a proposal and which keys it held, so a skill is asked at most once per
//! 30 days and a key is never proposed twice.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::store::learning_dir;

const STATE_VERSION: u64 = 1;

/// The proposals made to one skill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillProposals {
    /// When the newest proposal was made (ISO).
    #[serde(default)]
    pub last_proposed_at: Option<String>,
    /// Every key any proposal held: accepted, rejected or expired, it is
    /// not asked again.
    #[serde(default)]
    pub proposed_keys: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LessonState {
    #[serde(default)]
    pub version: u64,
    /// By the user's skill name.
    #[serde(default)]
    pub skills: BTreeMap<String, SkillProposals>,
}

/// `<agent dir>/learning/lessons.json`.
#[must_use]
pub fn state_path(agent_dir: &Path) -> PathBuf {
    learning_dir(agent_dir).join("lessons.json")
}

impl LessonState {
    /// The stored state; a missing or unreadable file is an empty state.
    #[must_use]
    pub fn load(agent_dir: &Path) -> Self {
        std::fs::read_to_string(state_path(agent_dir))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Write the state (owner-only, temp file + rename).
    ///
    /// # Errors
    ///
    /// The directory or the file could not be written.
    pub fn save(&self, agent_dir: &Path) -> std::io::Result<()> {
        let path = state_path(agent_dir);
        if let Some(dir) = path.parent() {
            crate::fs::create_private_dir(dir)?;
        }
        let staged = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let text = serde_json::to_string_pretty(&LessonState {
            version: STATE_VERSION,
            ..self.clone()
        })
        .map_err(std::io::Error::other)?;
        crate::fs::write_private_file(&staged, format!("{text}\n").as_bytes())?;
        std::fs::rename(&staged, &path)
    }
}
