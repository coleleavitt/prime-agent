//! The session database file: one SQLite file per agent dir, opened once per
//! process and shared behind an `Arc`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::Context as _;
use rusqlite::Connection;

use crate::schema;

/// Overrides the database's path.
pub const SESSION_DB_ENV: &str = "PRIME_AGENT_SESSION_DB";

/// The database file of `agent_dir`: [`SESSION_DB_ENV`] when set, else
/// `<agent dir>/sessions.db`.
#[must_use]
pub fn db_path(agent_dir: &Path) -> PathBuf {
    match std::env::var_os(SESSION_DB_ENV).filter(|value| !value.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => agent_dir.join("sessions.db"),
    }
}

/// The session database. Every reader and writer goes through one connection
/// behind a mutex, on top of SQLite's own locking between processes.
#[derive(Debug)]
pub struct SessionDb {
    conn: Mutex<Connection>,
}

type OpenMap = Mutex<HashMap<PathBuf, Arc<SessionDb>>>;

fn open_map() -> &'static OpenMap {
    static OPEN: OnceLock<OpenMap> = OnceLock::new();
    OPEN.get_or_init(Mutex::default)
}

impl SessionDb {
    /// The database of `agent_dir`, opened on first use and shared by every
    /// caller in this process.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be created, opened or brought to the current schema.
    pub fn open(agent_dir: &Path) -> anyhow::Result<Arc<Self>> {
        let path = db_path(agent_dir);
        let mut opened = open_map().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(db) = opened.get(&path) {
            return Ok(Arc::clone(db));
        }
        let db = Arc::new(Self::open_at(&path)?);
        opened.insert(path, Arc::clone(&db));
        Ok(db)
    }

    /// Opens (creating the file and its directory) the database at `path`.
    /// Not shared: use [`SessionDb::open`] for the process's database.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be created, opened or brought to the current schema.
    pub fn open_at(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening session database {}", path.display()))?;
        schema::apply(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn with_conn<R>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        let mut conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut conn)
    }
}
