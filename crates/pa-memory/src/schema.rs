//! The memory database's schema, version 1 (`docs/memory-db-design.md`
//! section 3). Applied on every open: the statements are idempotent, and
//! `PRAGMA user_version` records the version a new file was created at.

use std::time::Duration;

use rusqlite::Connection;

/// The schema version this build reads and writes.
pub(crate) const SCHEMA_VERSION: i64 = 1;

/// How long a statement waits on another connection's write lock.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_millis(2000);

const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS memories (
  key TEXT PRIMARY KEY,
  source TEXT NOT NULL,
  owner TEXT NOT NULL,
  origin TEXT NOT NULL,
  memory_id TEXT, session_id TEXT, project TEXT, slug TEXT,
  title TEXT NOT NULL, content TEXT NOT NULL, path TEXT NOT NULL,
  category TEXT, updated_at TEXT NOT NULL, declared_superseded_by TEXT
);
CREATE INDEX IF NOT EXISTS memories_origin ON memories(origin);
CREATE INDEX IF NOT EXISTS memories_source ON memories(source);
CREATE TABLE IF NOT EXISTS origins (
  path TEXT PRIMARY KEY, kind TEXT NOT NULL, modified_ms INTEGER NOT NULL, len INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS controls (
  key TEXT PRIMARY KEY, pinned INTEGER NOT NULL DEFAULT 0, excluded INTEGER NOT NULL DEFAULT 0,
  superseded_by TEXT, updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS kv (name TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS documents (
  name TEXT PRIMARY KEY, body TEXT NOT NULL, updated_ms INTEGER NOT NULL
);
";

/// Configures `conn` (WAL, busy timeout) and brings its schema to
/// [`SCHEMA_VERSION`]. A file from a newer build is refused rather than
/// read with the wrong shape.
pub(crate) fn apply(conn: &Connection) -> anyhow::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match version {
        0 => {
            conn.execute_batch(SCHEMA_V1)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        SCHEMA_VERSION => conn.execute_batch(SCHEMA_V1)?,
        newer if newer > SCHEMA_VERSION => anyhow::bail!(
            "memory database schema {newer} is newer than this build reads ({SCHEMA_VERSION})"
        ),
        older => anyhow::bail!("memory database schema {older} is not supported"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_gets_version_one_and_reopens_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.db");
        for _ in 0..2 {
            let conn = Connection::open(&path).unwrap();
            apply(&conn).unwrap();
            let version: i64 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, SCHEMA_VERSION);
            let mode: String = conn
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap();
            assert_eq!(mode, "wal");
        }
    }

    #[test]
    fn a_newer_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("memory.db")).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(apply(&conn).is_err());
    }
}
