//! The memory feature: when built in, the personal memory tree (`rlm.memory.*`)
//! lives in the agent dir's `memory/memory.db` instead of `memory/personal/`,
//! and the session's project memory (`scope="project"`, its auto-memory
//! directory) lives there too. The files are imported once and left in place.
//! The native file-backed handlers stay in place when the database cannot be
//! opened or imported.
//!
//! The feature also installs the auto-memory index source once per process:
//! a project's `MEMORY.md` index, which the prompt carries, is read from the
//! database after its files are imported.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};

use pa_core::features::{SessionFeature, SessionFeatureContext};
use pa_core::kernel::shared::HostRequestHandlers;
use pa_core::resources::auto_memory::{self, IndexSource};

use crate::MemoryDb;

/// The personal memory tree and the project scope as a session feature
/// (installed by the composition root). It holds no state: each session opens
/// the shared database for its agent dir.
#[derive(Debug, Default)]
pub struct MemoryFeature;

impl MemoryFeature {
    /// The feature, with the auto-memory index source installed for the
    /// process (once; later calls change nothing).
    #[must_use]
    pub fn new() -> Self {
        install_index_source();
        Self
    }
}

impl SessionFeature for MemoryFeature {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn register_host_handlers(
        &self,
        context: &SessionFeatureContext,
        handlers: &mut HostRequestHandlers,
    ) {
        match open_personal(&context.agent_dir) {
            Ok(db) => {
                let project = open_project(&db, context);
                crate::host::register_host_handlers(handlers, db, project);
            }
            Err(error) => {
                tracing::warn!(
                    target: "pa_memory",
                    %error,
                    "memory database unavailable; rlm.memory keeps the file-backed tree"
                );
            }
        }
    }
}

/// Open the agent dir's database and import its personal files (once).
fn open_personal(agent_dir: &Path) -> anyhow::Result<Arc<MemoryDb>> {
    let db = MemoryDb::open(agent_dir)?;
    let imported = db.import_personal_files(&pa_core::memory::personal_dir(agent_dir))?;
    if imported > 0 {
        tracing::info!(target: "pa_memory", imported, "personal memory files imported");
    }
    Ok(db)
}

/// The session's project memory: its auto-memory directory and that
/// directory's slug (the name of its parent). `None` without a working
/// directory or with auto memory switched off by the environment.
fn project_memory(context: &SessionFeatureContext) -> Option<(PathBuf, String)> {
    if context.cwd.as_os_str().is_empty() || auto_memory::disabled_by_env() {
        return None;
    }
    let dir = auto_memory::memory_dir(&context.agent_dir, &context.cwd);
    let slug = dir.parent()?.file_name()?.to_str()?.to_string();
    Some((dir, slug))
}

/// Import the session's project files and answer the slug the project scope
/// serves, or `None` when there is no project or the import failed.
fn open_project(db: &MemoryDb, context: &SessionFeatureContext) -> Option<String> {
    let (dir, slug) = project_memory(context)?;
    match db.import_project_files(&slug, &dir) {
        Ok(imported) => {
            if imported > 0 {
                tracing::info!(target: "pa_memory", imported, slug = %slug, "project memory files imported");
            }
            Some(slug)
        }
        Err(error) => {
            tracing::warn!(
                target: "pa_memory",
                %error,
                "project memory import failed; rlm.memory project scope unavailable"
            );
            None
        }
    }
}

/// Install the index source once per process.
fn install_index_source() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let source: IndexSource = Arc::new(|dir: &Path| project_index_at(dir));
        auto_memory::set_index_source(Some(source));
    });
}

/// The index a memory directory's prompt carries, read from the database when
/// the directory is a project's auto memory (`<agent dir>/projects/<slug>/memory`):
/// its files are imported first, so an existing `MEMORY.md` is found. `None`
/// for any other directory, and whenever the database has no index.
fn project_index_at(dir: &Path) -> Option<String> {
    let (agent_dir, slug) = agent_dir_and_slug(dir)?;
    let db = match MemoryDb::open(&agent_dir) {
        Ok(db) => db,
        Err(error) => {
            tracing::warn!(target: "pa_memory", %error, "memory database unavailable; the index is read from its file");
            return None;
        }
    };
    if let Err(error) = db.import_project_files(&slug, dir) {
        tracing::warn!(target: "pa_memory", %error, slug = %slug, "project memory import failed; the index is read from its file");
        return None;
    }
    match db.project_index(&slug) {
        Ok(index) => index,
        Err(error) => {
            tracing::warn!(target: "pa_memory", %error, slug = %slug, "project index unreadable; the index is read from its file");
            None
        }
    }
}

/// The agent dir and project slug of an auto-memory directory shaped
/// `<agent dir>/projects/<slug>/memory`.
fn agent_dir_and_slug(dir: &Path) -> Option<(PathBuf, String)> {
    if dir.file_name()?.to_str()? != "memory" {
        return None;
    }
    let project = dir.parent()?;
    let slug = project.file_name()?.to_str()?.to_string();
    let projects = project.parent()?;
    if projects.file_name()?.to_str()? != "projects" {
        return None;
    }
    Some((projects.parent()?.to_path_buf(), slug))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_projects_memory_directory_names_an_agent_dir_and_slug() {
        assert_eq!(
            agent_dir_and_slug(Path::new("/agent/projects/-work-repo/memory")),
            Some((PathBuf::from("/agent"), "-work-repo".to_string()))
        );
        assert_eq!(agent_dir_and_slug(Path::new("/elsewhere/memory")), None);
        assert_eq!(
            agent_dir_and_slug(Path::new("/agent/projects/-p/notes")),
            None
        );
        assert_eq!(
            agent_dir_and_slug(Path::new("/agent/other/-p/memory")),
            None
        );
    }

    #[test]
    fn the_index_of_a_project_comes_from_the_database_after_import() {
        if std::env::var_os(crate::MEMORY_DB_ENV).is_some() {
            return;
        }
        let agent = tempfile::tempdir().unwrap();
        let memory = agent
            .path()
            .join("projects")
            .join("-work-repo")
            .join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        std::fs::write(memory.join("MEMORY.md"), "- [A](a.md) - hook\n").unwrap();
        assert_eq!(
            project_index_at(&memory).as_deref(),
            Some("- [A](a.md) - hook\n")
        );
        // A directory that is not a project's memory is left to the file.
        let other = agent.path().join("notes");
        std::fs::create_dir_all(&other).unwrap();
        assert_eq!(project_index_at(&other), None);
    }

    #[test]
    fn an_index_absent_from_the_database_falls_back_to_the_file() {
        if std::env::var_os(crate::MEMORY_DB_ENV).is_some() {
            return;
        }
        let agent = tempfile::tempdir().unwrap();
        let memory = agent.path().join("projects").join("-empty").join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        assert_eq!(project_index_at(&memory), None);
    }
}
