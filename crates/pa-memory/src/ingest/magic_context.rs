//! The magic-context source: the active rows of `CortexKit` magic-context's
//! `memories` table, read-only. Archived rows (merged, superseded, expired)
//! are magic-context's own forgetting and are never copied.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::record::{MemoryRecord, Owner, Source};

/// `PRIME_AGENT_BRAIN_MAGIC_CONTEXT_DB` names another database, or turns the
/// source off (`0`, `off`, `false`, empty).
pub(crate) const MAGIC_CONTEXT_DB_ENV: &str = "PRIME_AGENT_BRAIN_MAGIC_CONTEXT_DB";

/// magic-context's database as configured: the environment variable, else
/// `$XDG_DATA_HOME` (or `~/.local/share`) under `cortexkit/magic-context`.
pub(crate) fn default_db() -> Option<PathBuf> {
    db_from(
        std::env::var(MAGIC_CONTEXT_DB_ENV).ok().as_deref(),
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
        std::env::home_dir(),
    )
}

fn db_from(
    setting: Option<&str>,
    xdg_data_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    match setting.map(str::trim) {
        Some("" | "0" | "off" | "false" | "no") => None,
        Some(path) => Some(PathBuf::from(path)),
        None => xdg_data_home
            .filter(|dir| dir.is_absolute())
            .or_else(|| home.map(|home| home.join(".local/share")))
            .map(|data| data.join("cortexkit/magic-context/context.db")),
    }
}

/// The columns read; pinned so a newer magic-context schema with more
/// columns still loads.
const ACTIVE_ROWS: &str = "SELECT id, project_path, category, content, updated_at \
     FROM memories WHERE status = 'active' AND (expires_at IS NULL OR expires_at > ?1)";

/// The active rows of the database at `db`, as records copied from `origin`.
pub(crate) fn records(db: &Path, origin: &str) -> rusqlite::Result<Vec<MemoryRecord>> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(500))?;
    conn.pragma_update(None, "query_only", true)?;
    let now_ms = i64::try_from(pa_ledger::now_millis()).unwrap_or(i64::MAX);
    let mut statement = conn.prepare(ACTIVE_ROWS)?;
    let rows = statement.query_map([now_ms], |row| {
        let id: i64 = row.get(0)?;
        let project: String = row.get(1)?;
        let category: String = row.get(2)?;
        let content: String = row.get(3)?;
        let updated_ms: i64 = row.get(4)?;
        Ok(MemoryRecord {
            key: format!("mc:{id}"),
            source: Source::MagicContext,
            owner: Owner::Mirror,
            origin: origin.to_string(),
            memory_id: None,
            session_id: None,
            project: Some(project),
            slug: None,
            title: category.to_lowercase().replace('_', " "),
            content,
            path: format!("magic-context/memories/{id}"),
            category: Some(category),
            updated_at: pa_ledger::iso_from_millis(u64::try_from(updated_ms).unwrap_or(0)),
            declared_superseded_by: None,
        })
    })?;
    rows.collect()
}
