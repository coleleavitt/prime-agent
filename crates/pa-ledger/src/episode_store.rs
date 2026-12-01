//! The per-project episode store: `<agentDir>/episodes/<basename>.<sha256(project)[:16]>.json`,
//! `{version: 1, project, episodes, sessions}`, the newest
//! [`MAX_STORED_EPISODES`] episodes and [`MAX_STORED_SESSIONS`] session
//! records, owner-only like the resolution store (fix hunks are verbatim
//! source) and written under the same lock. The project is the git worktree
//! holding the session's working directory, else that directory: the
//! kernel's own failures happen outside repositories too.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::episode::{Episode, SessionRecord};
use crate::resolution_store::{
    find_repo_dir,
    repo_store_file_name,
    with_store_lock,
    write_private_json,
};

/// The store directory's name under the agent dir.
pub const EPISODES_DIR_NAME: &str = "episodes";
const STORE_VERSION: u64 = 1;
/// Episodes one project keeps, newest last.
pub const MAX_STORED_EPISODES: usize = 200;
/// Session records one project keeps, newest last.
pub const MAX_STORED_SESSIONS: usize = 200;

/// One project's stored episodes and sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeFile {
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub episodes: Vec<Episode>,
    #[serde(default)]
    pub sessions: Vec<SessionRecord>,
}

/// `<agentDir>/episodes`.
#[must_use]
pub fn episodes_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join(EPISODES_DIR_NAME)
}

/// The project a session in `cwd` records under.
#[must_use]
pub fn episode_project(cwd: &Path) -> String {
    find_repo_dir(cwd)
        .unwrap_or_else(|| cwd.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// One project's store file.
#[derive(Debug, Clone)]
pub struct EpisodeStore {
    path: PathBuf,
    project: String,
}

impl EpisodeStore {
    /// The store of `project` under `agent_dir`.
    #[must_use]
    pub fn new(project: &str, agent_dir: &Path) -> Self {
        Self {
            path: episodes_dir(agent_dir).join(repo_store_file_name(project)),
            project: project.to_string(),
        }
    }

    /// The store file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored file; an unreadable or missing one is empty.
    #[must_use]
    pub fn load(&self) -> EpisodeFile {
        read_episode_file(&self.path).unwrap_or_else(|| EpisodeFile {
            version: STORE_VERSION,
            project: self.project.clone(),
            ..EpisodeFile::default()
        })
    }

    fn mutate(&self, update: impl FnOnce(&mut EpisodeFile)) {
        let written = with_store_lock(&self.path, || {
            let mut file = self.load();
            update(&mut file);
            file.version = STORE_VERSION;
            file.project.clone_from(&self.project);
            let excess = file.episodes.len().saturating_sub(MAX_STORED_EPISODES);
            file.episodes.drain(..excess);
            let excess = file.sessions.len().saturating_sub(MAX_STORED_SESSIONS);
            file.sessions.drain(..excess);
            let value = serde_json::to_value(&file).map_err(std::io::Error::other)?;
            write_private_json(&self.path, &value)
        });
        match written {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(path = %self.path.display(), "episode store is locked by another session; not recorded");
            }
            Err(error) => {
                tracing::warn!(path = %self.path.display(), %error, "episode store write failed");
            }
        }
    }

    /// Append an episode.
    pub fn record_episode(&self, episode: &Episode) {
        self.mutate(|file| file.episodes.push(episode.clone()));
    }

    /// Replace (or add) a session's record.
    pub fn record_session(&self, record: &SessionRecord) {
        self.mutate(|file| {
            file.sessions.retain(|held| held.session != record.session);
            file.sessions.push(record.clone());
        });
    }
}

fn read_episode_file(path: &Path) -> Option<EpisodeFile> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "episode store is unreadable; ignoring it");
            return None;
        }
    };
    match serde_json::from_value::<EpisodeFile>(value) {
        Ok(file) if file.version == STORE_VERSION => Some(file),
        Ok(_) => {
            tracing::warn!(path = %path.display(), "episode store has another version; ignoring it");
            None
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "episode store has an unexpected shape; ignoring it");
            None
        }
    }
}

/// Every project's store under `agent_dir`, in file-name order.
#[must_use]
pub fn load_episode_files(agent_dir: &Path) -> Vec<EpisodeFile> {
    let Ok(entries) = std::fs::read_dir(episodes_dir(agent_dir)) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    paths
        .iter()
        .filter_map(|path| read_episode_file(path))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::episode::{BuildId, FixHunk, SeenKey};

    fn episode(key: &str, session: &str) -> Episode {
        Episode {
            key: key.to_string(),
            kind: "cargo-clippy".to_string(),
            excerpt: "error: ...".to_string(),
            fix: vec![FixHunk {
                path: "a.rs".to_string(),
                diff: "-a\n+b".to_string(),
            }],
            failed_runs: 1,
            session: session.to_string(),
            project: "/repo".to_string(),
            build: BuildId::default(),
            at: "2026-12-01T00:00:00.000Z".to_string(),
            command: None,
        }
    }

    #[test]
    fn episodes_and_sessions_round_trip_bounded() {
        let dir = std::env::temp_dir().join(format!("pa-episodes-{}", std::process::id()));
        let store = EpisodeStore::new("/repo", &dir);
        for index in 0..(MAX_STORED_EPISODES + 3) {
            store.record_episode(&episode("clippy:doc_markdown", &format!("s{index}")));
        }
        let record = SessionRecord {
            session: "s1".to_string(),
            build: BuildId::default(),
            started_at: "t0".to_string(),
            updated_at: "t1".to_string(),
            kinds: vec!["cargo-clippy".to_string()],
            keys: BTreeMap::from([(
                "clippy:doc_markdown".to_string(),
                SeenKey {
                    runs: 2,
                    kind: "cargo-clippy".to_string(),
                    excerpt: "error: ...".to_string(),
                },
            )]),
        };
        store.record_session(&record);
        store.record_session(&SessionRecord {
            updated_at: "t2".to_string(),
            ..record
        });
        let file = store.load();
        assert_eq!(file.episodes.len(), MAX_STORED_EPISODES);
        assert_eq!(file.episodes[0].session, "s3");
        assert_eq!(file.sessions.len(), 1);
        assert_eq!(file.sessions[0].updated_at, "t2");
        assert_eq!(load_episode_files(&dir), vec![file]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
