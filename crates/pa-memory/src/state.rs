//! The brain's per-memory controls (the \`controls\` table): pins, excludes
//! and supersessions, keyed like the memories they apply to.

use rusqlite::params;

use crate::db::MemoryDb;

/// One row of \`controls\`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlRow {
    pub key: String,
    pub pinned: bool,
    pub excluded: bool,
    pub superseded_by: Option<String>,
    pub updated_at: String,
}

/// Every control row, in key order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Controls {
    pub rows: Vec<ControlRow>,
}

impl MemoryDb {
    /// Every control row.
    pub fn controls(&self) -> anyhow::Result<Controls> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT key, pinned, excluded, superseded_by, updated_at FROM controls ORDER BY key",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(ControlRow {
                    key: row.get("key")?,
                    pinned: row.get("pinned")?,
                    excluded: row.get("excluded")?,
                    superseded_by: row.get("superseded_by")?,
                    updated_at: row.get("updated_at")?,
                })
            })?;
            let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Controls { rows })
        })
    }

    /// Upserts \`row\`. A row with no flag and no supersession carries no
    /// information, so it is deleted instead.
    pub fn set_control(&self, row: &ControlRow) -> anyhow::Result<()> {
        self.with_conn(|conn| {
            if row.pinned || row.excluded || row.superseded_by.is_some() {
                conn.execute(
                    "INSERT INTO controls (key, pinned, excluded, superseded_by, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(key) DO UPDATE SET pinned = ?2, excluded = ?3, \
                     superseded_by = ?4, updated_at = ?5",
                    params![
                        row.key,
                        row.pinned,
                        row.excluded,
                        row.superseded_by,
                        row.updated_at
                    ],
                )?;
            } else {
                conn.execute("DELETE FROM controls WHERE key = ?1", params![row.key])?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(key: &str, pinned: bool, excluded: bool, superseded_by: Option<&str>) -> ControlRow {
        ControlRow {
            key: key.to_string(),
            pinned,
            excluded,
            superseded_by: superseded_by.map(str::to_string),
            updated_at: "2026-11-27T00:00:00.000Z".to_string(),
        }
    }

    #[test]
    fn controls_round_trip_and_an_empty_row_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db = MemoryDb::open_at(&dir.path().join("memory.db")).unwrap();
        db.set_control(&row("global:a", true, false, None)).unwrap();
        db.set_control(&row("session:s:b", false, false, Some("global:a")))
            .unwrap();
        let controls = db.controls().unwrap();
        assert_eq!(
            controls.rows,
            vec![
                row("global:a", true, false, None),
                row("session:s:b", false, false, Some("global:a")),
            ]
        );
        db.set_control(&row("global:a", false, false, None))
            .unwrap();
        let keys: Vec<String> = db
            .controls()
            .unwrap()
            .rows
            .into_iter()
            .map(|row| row.key)
            .collect();
        assert_eq!(keys, ["session:s:b"]);
    }
}