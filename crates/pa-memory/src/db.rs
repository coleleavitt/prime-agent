//! The memory database file: one SQLite file per agent dir, opened once per
//! process and shared behind an `Arc`. Every reader and writer goes through
//! [`MemoryDb::with_conn`], so the connection is one `Mutex` per process on
//! top of SQLite's own locking (WAL, busy timeout).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::Context as _;
use rusqlite::{Connection, OptionalExtension};

use crate::record::{self, MemoryRecord};
use crate::schema;

/// Overrides the database's path (an absolute path, or a relative one from the working directory).
pub const MEMORY_DB_ENV: &str = "PRIME_AGENT_MEMORY_DB";

/// The database file of `agent_dir`: [`MEMORY_DB_ENV`] when set, else
/// `<agent dir>/memory/memory.db`.
#[must_use]
pub fn db_path(agent_dir: &Path) -> PathBuf {
    match std::env::var_os(MEMORY_DB_ENV).filter(|value| !value.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => agent_dir.join("memory").join("memory.db"),
    }
}

/// The memory database. Readers see committed rows only; [`MemoryDb::generation`]
/// moves whenever a row of `memories` changes.
#[derive(Debug)]
pub struct MemoryDb {
    conn: Mutex<Connection>,
    generation: AtomicU64,
}

type OpenMap = Mutex<HashMap<PathBuf, Arc<MemoryDb>>>;

fn open_map() -> &'static OpenMap {
    static OPEN: OnceLock<OpenMap> = OnceLock::new();
    OPEN.get_or_init(Mutex::default)
}

impl MemoryDb {
    /// The database of `agent_dir`, opened on first use and shared by every
    /// caller in this process.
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

    /// Opens (creating the file and its parent directory) the database at
    /// `path`, applying the schema. Not shared: use [`MemoryDb::open`] for the
    /// process's database.
    pub fn open_at(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening memory database {}", path.display()))?;
        schema::apply(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            generation: AtomicU64::new(0),
        })
    }

    /// Runs `f` on the connection, holding the process's lock for its duration.
    pub(crate) fn with_conn<R>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        let mut conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut conn)
    }

    /// Records that rows changed.
    pub(crate) fn bump(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Moves whenever the database changes: this process's own row changes
    /// ([`MemoryDb::bump`]) plus SQLite's `data_version`, which moves when
    /// another connection (another process) commits.
    #[must_use]
    pub fn generation(&self) -> u64 {
        let own = self.generation.load(Ordering::Relaxed);
        let other = self
            .with_conn(|conn| {
                let version: i64 =
                    conn.pragma_query_value(None, "data_version", |row| row.get(0))?;
                Ok(version)
            })
            .ok()
            .and_then(|version| u64::try_from(version).ok())
            .unwrap_or(0);
        own.wrapping_add(other.wrapping_shl(32))
    }

    /// Every memory, in key order.
    pub fn records(&self) -> anyhow::Result<Vec<MemoryRecord>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {} FROM memories ORDER BY key",
                record::COLUMNS
            ))?;
            let rows = statement.query_map([], record::from_row)?;
            let records = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(records)
        })
    }

    /// The memory under `key`, if any.
    pub fn record(&self, key: &str) -> anyhow::Result<Option<MemoryRecord>> {
        self.with_conn(|conn| {
            let found = conn
                .query_row(
                    &format!("SELECT {} FROM memories WHERE key = ?1", record::COLUMNS),
                    [key],
                    record::from_row,
                )
                .optional()?;
            Ok(found)
        })
    }

    /// The value of the `kv` entry `name`.
    pub fn kv_get(&self, name: &str) -> anyhow::Result<Option<String>> {
        self.with_conn(|conn| {
            let found = conn
                .query_row("SELECT value FROM kv WHERE name = ?1", [name], |row| {
                    row.get::<_, String>(0)
                })
                .optional()?;
            Ok(found)
        })
    }

    /// Sets the `kv` entry `name`.
    pub fn kv_set(&self, name: &str, value: &str) -> anyhow::Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO kv (name, value) VALUES (?1, ?2) \
                 ON CONFLICT(name) DO UPDATE SET value = excluded.value",
                [name, value],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_entries_are_set_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let db = MemoryDb::open_at(&dir.path().join("memory").join("memory.db")).unwrap();
        assert_eq!(db.kv_get("imported.personal").unwrap(), None);
        db.kv_set("imported.personal", "1").unwrap();
        db.kv_set("imported.personal", "2").unwrap();
        assert_eq!(
            db.kv_get("imported.personal").unwrap().as_deref(),
            Some("2")
        );
    }

    #[test]
    fn the_default_path_is_under_the_agent_dir() {
        if std::env::var_os(MEMORY_DB_ENV).is_some() {
            return;
        }
        assert_eq!(
            db_path(Path::new("/agent")),
            PathBuf::from("/agent/memory/memory.db")
        );
    }
}
