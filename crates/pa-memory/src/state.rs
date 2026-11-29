//! The brain's per-memory controls (the `controls` table): pins, excludes
//! and supersessions, keyed like the memories they apply to.

use rusqlite::params;

use crate::db::MemoryDb;

/// One row of `controls`.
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
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be read.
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

    /// Read-modify-write of the whole control set in one immediate
    /// transaction, so two processes never interleave: `change` edits the
    /// rows, and the table is replaced with what it leaves (rows with no flag
    /// and no supersession are dropped).
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be written.
    pub fn update_controls<R>(&self, change: impl FnOnce(&mut Controls) -> R) -> anyhow::Result<R> {
        self.with_conn(|conn| {
            let transaction =
                conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut controls = {
                let mut statement = transaction.prepare(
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
                Controls {
                    rows: rows.collect::<rusqlite::Result<Vec<_>>>()?,
                }
            };
            let result = change(&mut controls);
            transaction.execute("DELETE FROM controls", [])?;
            for row in &controls.rows {
                if row.pinned || row.excluded || row.superseded_by.is_some() {
                    transaction.execute(
                        "INSERT OR REPLACE INTO controls (key, pinned, excluded, superseded_by, updated_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            row.key,
                            row.pinned,
                            row.excluded,
                            row.superseded_by,
                            row.updated_at
                        ],
                    )?;
                }
            }
            transaction.commit()?;
            Ok(result)
        })
    }

    /// Upserts `row`. A row with no flag and no supersession carries no
    /// information, so it is deleted instead.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be written.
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
