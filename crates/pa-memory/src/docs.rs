//! Documents: whole JSON documents another crate owns the shape of (a
//! harness state, a context-manager state), stored as one row each of
//! `documents`. The database is their only store: the file a document used to
//! live in is imported once by its owner and never written again.
//!
//! Names are namespaced by the owner: `harness:<absolute file path>`,
//! `context:<session id>`.

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::db::MemoryDb;

/// One document's stamp, as [`MemoryDb::doc_names`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocStamp {
    pub name: String,
    pub updated_ms: i64,
    pub len: i64,
}

fn now_ms() -> i64 {
    i64::try_from(pa_ledger::now_millis()).unwrap_or(i64::MAX)
}

impl MemoryDb {
    /// The body of the document `name`.
    pub fn doc_get(&self, name: &str) -> anyhow::Result<Option<String>> {
        self.with_conn(|conn| {
            let body = conn
                .query_row(
                    "SELECT body FROM documents WHERE name = ?1",
                    [name],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            Ok(body)
        })
    }

    /// Replaces the document `name`.
    pub fn doc_put(&self, name: &str, body: &str) -> anyhow::Result<()> {
        self.doc_update(name, |_| Ok((Some(body.to_string()), ())))
    }

    /// Deletes the document `name`; whether it existed.
    pub fn doc_delete(&self, name: &str) -> anyhow::Result<bool> {
        self.with_conn(|conn| {
            let deleted = conn.execute("DELETE FROM documents WHERE name = ?1", [name])?;
            Ok(deleted > 0)
        })
    }

    /// Read-modify-write of the document `name` in one immediate
    /// transaction, so two processes never interleave: `change` gets the
    /// stored body (`None` when absent) and answers the body to store
    /// (`None` deletes the document) plus its own result. An error from
    /// `change` rolls back.
    pub fn doc_update<R>(
        &self,
        name: &str,
        change: impl FnOnce(Option<String>) -> anyhow::Result<(Option<String>, R)>,
    ) -> anyhow::Result<R> {
        self.with_conn(|conn| {
            let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let stored = transaction
                .query_row(
                    "SELECT body FROM documents WHERE name = ?1",
                    [name],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let (next, result) = change(stored)?;
            match next {
                Some(body) => {
                    transaction.execute(
                        "INSERT INTO documents (name, body, updated_ms) VALUES (?1, ?2, ?3) \
                         ON CONFLICT(name) DO UPDATE SET body = ?2, updated_ms = ?3",
                        params![name, body, now_ms()],
                    )?;
                }
                None => {
                    transaction.execute("DELETE FROM documents WHERE name = ?1", [name])?;
                }
            }
            transaction.commit()?;
            Ok(result)
        })
    }

    /// The stamps of every document whose name starts with `prefix`, in name
    /// order.
    pub fn doc_names(&self, prefix: &str) -> anyhow::Result<Vec<DocStamp>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT name, updated_ms, length(body) FROM documents \
                 WHERE substr(name, 1, length(?1)) = ?1 ORDER BY name",
            )?;
            let rows = statement.query_map([prefix], |row| {
                Ok(DocStamp {
                    name: row.get(0)?,
                    updated_ms: row.get(1)?,
                    len: row.get(2)?,
                })
            })?;
            let stamps = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(stamps)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, MemoryDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = MemoryDb::open_at(&dir.path().join("memory.db")).unwrap();
        (dir, db)
    }

    #[test]
    fn a_document_is_put_read_listed_and_deleted() {
        let (_dir, db) = db();
        assert_eq!(db.doc_get("context:s1").unwrap(), None);
        db.doc_put("context:s1", "{}").unwrap();
        db.doc_put("harness:/a/harness_state.json", "{\"schema\":1}")
            .unwrap();
        assert_eq!(db.doc_get("context:s1").unwrap().as_deref(), Some("{}"));
        let names: Vec<(String, i64)> = db
            .doc_names("harness:")
            .unwrap()
            .into_iter()
            .map(|stamp| (stamp.name, stamp.len))
            .collect();
        assert_eq!(names, [("harness:/a/harness_state.json".to_string(), 12)]);
        assert!(db.doc_delete("context:s1").unwrap());
        assert!(!db.doc_delete("context:s1").unwrap());
    }

    #[test]
    fn an_update_sees_the_stored_body_and_an_error_rolls_back() {
        let (_dir, db) = db();
        db.doc_put("context:s1", "1").unwrap();
        let seen = db
            .doc_update("context:s1", |stored| Ok((Some("2".to_string()), stored)))
            .unwrap();
        assert_eq!(seen.as_deref(), Some("1"));
        let failed: anyhow::Result<()> =
            db.doc_update("context:s1", |_| Err(anyhow::anyhow!("no")));
        assert!(failed.is_err());
        assert_eq!(db.doc_get("context:s1").unwrap().as_deref(), Some("2"));
        db.doc_update("context:s1", |_| Ok((None, ()))).unwrap();
        assert_eq!(db.doc_get("context:s1").unwrap(), None);
    }
}
