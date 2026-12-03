//! The session database's schema, version 1 (`docs/session-db-design.md`).

use std::time::Duration;

use rusqlite::Connection;

/// The schema version this build reads and writes.
pub(crate) const SCHEMA_VERSION: i64 = 1;

/// How long a statement waits on another process's write lock.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS files (
  id INTEGER PRIMARY KEY,
  path TEXT NOT NULL UNIQUE,
  size INTEGER NOT NULL,
  mtime_ns INTEGER NOT NULL,
  indexed_bytes INTEGER NOT NULL DEFAULT 0,
  next_seq INTEGER NOT NULL DEFAULT 0,
  tail_off INTEGER NOT NULL DEFAULT 0,
  tail_hash INTEGER NOT NULL DEFAULT 0,
  synced_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS entries (
  id INTEGER PRIMARY KEY,
  file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  offset INTEGER NOT NULL,
  len INTEGER NOT NULL,
  nl INTEGER NOT NULL,
  entry_id TEXT,
  parent_id TEXT,
  type TEXT NOT NULL,
  subtype TEXT,
  role TEXT,
  ts TEXT,
  raw BLOB NOT NULL,
  UNIQUE (file_id, seq)
);
CREATE INDEX IF NOT EXISTS entries_entry_id ON entries(entry_id);
CREATE INDEX IF NOT EXISTS entries_parent ON entries(file_id, parent_id);
CREATE INDEX IF NOT EXISTS entries_type ON entries(type, subtype);
CREATE VIRTUAL TABLE IF NOT EXISTS entries_fts USING fts5(
  text, tokenize = \"unicode61 remove_diacritics 2 tokenchars '_'\"
);
CREATE TABLE IF NOT EXISTS sessions (
  file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
  session_id TEXT,
  cwd TEXT,
  created TEXT,
  modified TEXT,
  git_branch TEXT,
  rlm_depth INTEGER,
  parent_session TEXT,
  name TEXT,
  message_count INTEGER NOT NULL DEFAULT 0,
  first_message TEXT
);
CREATE INDEX IF NOT EXISTS sessions_session_id ON sessions(session_id);
CREATE INDEX IF NOT EXISTS sessions_modified ON sessions(modified);
";

/// Configures `conn` (WAL, busy timeout, foreign keys) and brings its schema
/// to [`SCHEMA_VERSION`]. A file from a newer build is refused.
pub(crate) fn apply(conn: &Connection) -> anyhow::Result<()> {
    let _mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match version {
        0 => {
            conn.execute_batch(SCHEMA_V1)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        SCHEMA_VERSION => conn.execute_batch(SCHEMA_V1)?,
        newer if newer > SCHEMA_VERSION => anyhow::bail!(
            "session database schema {newer} is newer than this build reads ({SCHEMA_VERSION})"
        ),
        older => anyhow::bail!("session database schema {older} is not supported"),
    }
    Ok(())
}
