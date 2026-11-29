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
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be read.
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
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be written.
    pub fn doc_put(&self, name: &str, body: &str) -> anyhow::Result<()> {
        self.doc_update(name, |_| Ok((Some(body.to_string()), ())))
    }

    /// Deletes the document `name`; whether it existed.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be written.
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
    ///
    /// # Errors
    ///
    /// Returns the error of `change`, or a database error; either rolls the transaction back.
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
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be read.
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
