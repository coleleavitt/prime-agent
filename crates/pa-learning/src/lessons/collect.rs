//! The evidence for each lesson key: its fixed episodes across every
//! session and project. Only an episode counts, and an episode exists only
//! when a later run of the same kind came back without the key; a failure
//! that was never fixed leaves a session record but no episode, so it is no
//! evidence. Sessions are counted, not occurrences: a loop of 300 failed
//! runs in one session is one session.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use pa_core::resources::auto_memory::{project_root, sanitize};
use pa_ledger::{Episode, EpisodeFile};

use super::route::{Spread, is_transient, lesson_key};

/// A project as the memory directories know it: the main checkout, which
/// every worktree of the repository shares, and its directory name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub root: PathBuf,
    pub slug: String,
}

impl Project {
    fn of(path: &str) -> Self {
        let root = project_root(std::path::Path::new(path));
        let slug = sanitize(&root);
        Self { root, slug }
    }
}

/// One fixed episode, with the project it happened in.
#[derive(Debug, Clone)]
pub struct Fixed {
    pub episode: Episode,
    pub project: Project,
}

/// Every fixed episode of one lesson key.
#[derive(Debug, Clone)]
pub struct Evidence {
    pub fixed: Vec<Fixed>,
}

impl Evidence {
    /// Distinct sessions, in `slug`'s project or in all.
    #[must_use]
    pub fn sessions(&self, slug: Option<&str>) -> BTreeSet<&str> {
        self.fixed
            .iter()
            .filter(|fixed| slug.is_none_or(|slug| fixed.project.slug == slug))
            .map(|fixed| fixed.episode.session.as_str())
            .collect()
    }

    /// The projects with fixed episodes, by slug.
    #[must_use]
    pub fn projects(&self) -> BTreeMap<&str, &Project> {
        self.fixed
            .iter()
            .map(|fixed| (fixed.project.slug.as_str(), &fixed.project))
            .collect()
    }

    #[must_use]
    pub fn spread(&self) -> Spread {
        Spread {
            sessions: self.sessions(None).len(),
            best_project_sessions: self
                .projects()
                .keys()
                .map(|slug| self.sessions(Some(slug)).len())
                .max()
                .unwrap_or(0),
        }
    }

    /// The newest fixed episode, in `slug`'s project or in all.
    #[must_use]
    pub fn newest(&self, slug: Option<&str>) -> Option<&Fixed> {
        self.fixed
            .iter()
            .filter(|fixed| slug.is_none_or(|slug| fixed.project.slug == slug))
            .max_by(|a, b| a.episode.at.cmp(&b.episode.at))
    }
}

/// Group every project's fixed episodes by lesson key, leaving out the
/// projects in `skip` (a fixer's worktree reproduces a key on purpose) and
/// the transient failures.
#[must_use]
pub fn collect(files: &[EpisodeFile], skip: &HashSet<String>) -> BTreeMap<String, Evidence> {
    let mut projects: HashMap<&str, Project> = HashMap::new();
    let mut evidence: BTreeMap<String, Evidence> = BTreeMap::new();
    for file in files.iter().filter(|file| !skip.contains(&file.project)) {
        for episode in &file.episodes {
            if is_transient(episode) {
                continue;
            }
            let project = projects
                .entry(file.project.as_str())
                .or_insert_with(|| Project::of(&file.project))
                .clone();
            evidence
                .entry(lesson_key(&episode.key))
                .or_insert_with(|| Evidence { fixed: Vec::new() })
                .fixed
                .push(Fixed {
                    episode: episode.clone(),
                    project,
                });
        }
    }
    evidence
}
