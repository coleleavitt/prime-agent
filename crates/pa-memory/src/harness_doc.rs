//! Harness state documents in the memory database (`docs/memory-db-design.md`
//! section 6). A `harness_state.json` is the document `harness:<absolute path>`
//! in `documents`, and the database is its only store: the file is imported
//! the first time its path is read with no document, and never written again.
//!
//! A database that cannot be opened or written falls back to the file, so
//! harness state is never lost; the failure is logged at `warn`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pa_core::refinement::HarnessDocumentBackend;

use crate::db::MemoryDb;

/// The document-name prefix of a harness state file (`harness:<path>`).
pub(crate) const HARNESS_DOCUMENT_PREFIX: &str = "harness:";
/// The document-name prefix of a session's context state (`context:<session id>`).
pub(crate) const CONTEXT_DOCUMENT_PREFIX: &str = "context:";

/// The document name of the harness state file at `path`.
pub(crate) fn document_name(path: &Path) -> String {
    format!("{HARNESS_DOCUMENT_PREFIX}{}", path.display())
}

/// The file's text, lossily decoded; `None` when it cannot be read.
fn read_file(path: &Path) -> Option<String> {
    std::fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// The harness documents of one agent dir, served by its memory database.
/// A path outside the agent dir still uses that database (its name is the
/// full path).
#[derive(Debug)]
pub(crate) struct HarnessDocuments {
    agent_dir: PathBuf,
}

impl HarnessDocuments {
    pub(crate) fn new(agent_dir: &Path) -> Self {
        Self {
            agent_dir: agent_dir.to_path_buf(),
        }
    }

    /// The database, opened (once per process) on first use.
    fn db(&self) -> anyhow::Result<Arc<MemoryDb>> {
        MemoryDb::open(&self.agent_dir)
    }
}

/// The document's text; with no document, the file's text, imported as the
/// document (inserted only if still absent, so a concurrent import wins once).
fn read_or_import(db: &MemoryDb, name: &str, path: &Path) -> anyhow::Result<Option<String>> {
    if let Some(body) = db.doc_get(name)? {
        return Ok(Some(body));
    }
    let Some(text) = read_file(path) else {
        return Ok(None);
    };
    let stored = db.doc_update(name, |stored| {
        let body = stored.unwrap_or_else(|| text.clone());
        Ok((Some(body.clone()), body))
    })?;
    Ok(Some(stored))
}

impl HarnessDocumentBackend for HarnessDocuments {
    fn read(&self, path: &Path) -> Option<String> {
        let name = document_name(path);
        match self.db().and_then(|db| read_or_import(&db, &name, path)) {
            Ok(text) => text,
            Err(error) => {
                tracing::warn!(
                    target: "pa_memory::harness_doc",
                    path = %path.display(),
                    %error,
                    "harness document database unavailable; reading the file"
                );
                read_file(path)
            }
        }
    }

    fn write(&self, path: &Path, text: &str) -> anyhow::Result<()> {
        let name = document_name(path);
        match self.db().and_then(|db| db.doc_put(&name, text)) {
            Ok(()) => Ok(()),
            Err(error) => {
                tracing::warn!(
                    target: "pa_memory::harness_doc",
                    path = %path.display(),
                    %error,
                    "harness document database unavailable; writing the file"
                );
                pa_core::refinement::write_harness_document_file(path, text)?;
                Ok(())
            }
        }
    }

    fn exists(&self, path: &Path) -> bool {
        let name = document_name(path);
        match self.db().and_then(|db| db.doc_get(&name)) {
            Ok(Some(_)) => true,
            Ok(None) => path.is_file(),
            Err(error) => {
                tracing::warn!(
                    target: "pa_memory::harness_doc",
                    path = %path.display(),
                    %error,
                    "harness document database unavailable; checking the file"
                );
                path.is_file()
            }
        }
    }
}

/// Installs the database-backed harness documents for `agent_dir` in this
/// process. Does no I/O: the database opens on the first harness document
/// access.
pub fn install_harness_documents(agent_dir: &Path) {
    let backend: Arc<dyn HarnessDocumentBackend> = Arc::new(HarnessDocuments::new(agent_dir));
    pa_core::refinement::set_harness_document_backend(Some(backend));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The agent dir and its database, or `None` when a test environment
    /// points every database at one file (the default-path tests then skip).
    fn agent() -> Option<(tempfile::TempDir, HarnessDocuments)> {
        if std::env::var_os(crate::db::MEMORY_DB_ENV).is_some() {
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let documents = HarnessDocuments::new(dir.path());
        Some((dir, documents))
    }

    #[test]
    fn a_path_with_no_document_and_no_file_reads_none() {
        let Some((dir, documents)) = agent() else {
            return;
        };
        let path = dir.path().join("harness").join("harness_state.json");
        assert_eq!(documents.read(&path), None);
        assert!(!documents.exists(&path));
        assert_eq!(
            documents
                .db()
                .unwrap()
                .doc_get(&document_name(&path))
                .unwrap(),
            None
        );
    }

    #[test]
    fn the_first_read_imports_the_file_once_and_leaves_it_in_place() {
        let Some((dir, documents)) = agent() else {
            return;
        };
        let path = dir.path().join("harness").join("harness_state.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\"schema\": 1}").unwrap();

        assert!(documents.exists(&path));
        assert_eq!(documents.read(&path).as_deref(), Some("{\"schema\": 1}"));
        assert_eq!(
            documents
                .db()
                .unwrap()
                .doc_get(&document_name(&path))
                .unwrap()
                .as_deref(),
            Some("{\"schema\": 1}")
        );
        assert!(path.is_file(), "the imported file is left in place");

        std::fs::write(&path, "{\"schema\": 2}").unwrap();
        assert_eq!(
            documents.read(&path).as_deref(),
            Some("{\"schema\": 1}"),
            "a document is never re-imported from its file"
        );
    }

    #[test]
    fn a_write_stores_the_document_and_creates_no_file() {
        let Some((dir, documents)) = agent() else {
            return;
        };
        let path = dir.path().join("harness").join("harness_state.json");
        documents
            .write(&path, "{\"schema\": 1, \"entries\": {}}")
            .unwrap();
        assert!(!path.exists(), "a write creates no file");
        assert!(documents.exists(&path));
        assert_eq!(
            documents.read(&path).as_deref(),
            Some("{\"schema\": 1, \"entries\": {}}")
        );
        documents.write(&path, "{}").unwrap();
        assert_eq!(documents.read(&path).as_deref(), Some("{}"));
    }

    #[test]
    fn a_session_file_and_the_global_file_are_separate_documents() {
        let Some((dir, documents)) = agent() else {
            return;
        };
        let global = dir.path().join("harness").join("harness_state.json");
        let session = dir
            .path()
            .join("session-artifacts")
            .join("s1")
            .join("harness")
            .join("harness_state.json");
        documents.write(&global, "{\"g\": true}").unwrap();
        documents.write(&session, "{\"s\": true}").unwrap();
        assert_eq!(documents.read(&global).as_deref(), Some("{\"g\": true}"));
        assert_eq!(documents.read(&session).as_deref(), Some("{\"s\": true}"));
    }

    #[test]
    fn a_database_that_cannot_open_falls_back_to_the_file() {
        if std::env::var_os(crate::db::MEMORY_DB_ENV).is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // The agent dir is a file, so its memory directory cannot exist.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "not a directory").unwrap();
        let documents = HarnessDocuments::new(&blocked);
        let path = dir.path().join("outside").join("harness_state.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\"file\": true}").unwrap();

        assert!(documents.exists(&path));
        assert_eq!(documents.read(&path).as_deref(), Some("{\"file\": true}"));
        documents.write(&path, "{\"written\": true}").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"written\": true}"
        );
    }
}
