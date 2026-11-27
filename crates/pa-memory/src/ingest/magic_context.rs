//! The magic-context source: the active rows of CortexKit magic-context's
//! \`memories\` table, read-only. Archived rows (merged, superseded, expired)
//! are magic-context's own forgetting and are never copied.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::record::{MemoryRecord, Owner, Source};

/// \`PRIME_AGENT_BRAIN_MAGIC_CONTEXT_DB\` names another database, or turns the
/// source off (\`0\`, \`off\`, \`false\`, empty).
pub(crate) const MAGIC_CONTEXT_DB_ENV: &str = "PRIME_AGENT_BRAIN_MAGIC_CONTEXT_DB";

/// magic-context's database as configured: the environment variable, else
/// \`$XDG_DATA_HOME\` (or \`~/.local/share\`) under \`cortexkit/magic-context\`.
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

/// The active rows of the database at \`db\`, as records copied from \`origin\`.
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A database with magic-context's \`memories\` columns the brain reads,
    /// plus one it does not, to pin that extra columns are ignored.
    fn database(dir: &Path) -> PathBuf {
        let path = dir.join("context.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE memories (
               id INTEGER PRIMARY KEY, project_path TEXT NOT NULL, category TEXT NOT NULL,
               content TEXT NOT NULL, updated_at INTEGER NOT NULL, status TEXT DEFAULT 'active',
               expires_at INTEGER, superseded_by_memory_id INTEGER, seen_count INTEGER);
             INSERT INTO memories (id, project_path, category, content, updated_at, status, expires_at)
               VALUES (1, 'git:abc', 'CONFIG_VALUES', 'daemon socket under /run', 1794424683956, 'active', NULL),
                      (2, 'git:abc', 'ARCHITECTURE', 'old layout', 1, 'archived', NULL),
                      (3, 'git:def', 'KNOWN_ISSUES', 'expired issue', 1, 'active', 2);",
        )
        .unwrap();
        path
    }

    #[test]
    fn only_live_active_rows_load_as_records() {
        let dir = tempfile::tempdir().unwrap();
        let records = records(&database(dir.path()), "origin.db").unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.key, "mc:1");
        assert_eq!(record.source, Source::MagicContext);
        assert_eq!(record.owner, Owner::Mirror);
        assert_eq!(record.origin, "origin.db");
        assert_eq!(record.project.as_deref(), Some("git:abc"));
        assert_eq!(record.title, "config values");
        assert_eq!(record.category.as_deref(), Some("CONFIG_VALUES"));
        assert!(record.updated_at.starts_with("2026-11-"));
    }

    #[test]
    fn a_missing_database_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        assert!(records(&dir.path().join("absent.db"), "x").is_err());
    }

    #[test]
    fn the_magic_context_database_resolves_from_setting_xdg_then_home() {
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(db_from(Some("off"), None, home.clone()), None);
        assert_eq!(
            db_from(Some("/db/context.db"), None, home.clone()),
            Some(PathBuf::from("/db/context.db"))
        );
        assert_eq!(
            db_from(None, Some(PathBuf::from("/xdg")), home.clone()),
            Some(PathBuf::from("/xdg/cortexkit/magic-context/context.db"))
        );
        assert_eq!(
            db_from(None, Some(PathBuf::from("relative")), home),
            Some(PathBuf::from(
                "/home/u/.local/share/cortexkit/magic-context/context.db"
            ))
        );
    }
}