//! One memory database for prime-agent (`docs/memory-db-design.md`).
//!
//! Remembered facts used to live in seven places with different writers.
//! This crate keeps them in one SQLite file, `<agent dir>/memory/memory.db`:
//! rows the database owns (personal memory, the brain's pins, excludes and
//! supersessions, summaries) and mirror rows copied in from the origins other
//! programs write (auto-memory files, Claude Code's memory, agent memory,
//! harness state, pa-context compartments, magic-context rows).
//!
//! Readers read the database only; [`ingest`] is the one module that reads the
//! origins. The session feature and the `memory.*` host requests are in
//! [`feature`] and [`host`].

mod db;
mod docs;
mod feature;
mod harness_doc;
mod host;
mod record;
mod schema;
mod state;
mod tree;

pub mod ingest;
pub mod project;

pub use db::{MEMORY_DB_ENV, MemoryDb, db_path};
pub use docs::DocStamp;
pub use feature::MemoryFeature;
pub use harness_doc::install_harness_documents;
pub use ingest::SourcePaths;
pub use record::{MemoryRecord, Owner, Source};
pub use state::{ControlRow, Controls};
pub use tree::{TreeEntry, TreeHit, TreeScope};
