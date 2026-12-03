//! The saved-session database (`docs/session-db-design.md`): every session
//! JSONL file mirrored line for line into one SQLite file, with full-text
//! search over the conversation and the entry tree queryable in SQL.
//!
//! The JSONL files stay the source of truth. The database is rebuilt from
//! them at any time (`backfill`), kept current by an incremental sync keyed on
//! the last indexed line's hash, and every line is stored byte for byte, so
//! `export` reproduces a file exactly (`verify_file` checks it).

#![forbid(unsafe_code)]

mod db;
mod extract;
pub mod observer;
mod query;
mod schema;
mod sync;

pub use db::{SESSION_DB_ENV, SessionDb, db_path};
pub use query::{Hit, Status, Verdict};
pub use sync::{BackfillReport, SyncKind, SyncOutcome};

#[cfg(test)]
mod tests;
