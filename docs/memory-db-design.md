# One memory database (`pa-memory`)

Status: design contract for the 2026-11-27 unification. Each track below is one commit series.

## 1. Problem

Remembered facts live in seven places with different writers, and only the brain reads across them, with holes
(no agent memory, no Claude Code tier). The brain also keeps its own pins/excludes/summaries inside
`harness_state.json`, a file three other writers share.

## 2. Decision

One SQLite file, `<agent dir>/memory/memory.db` (override: `PRIME_AGENT_MEMORY_DB=<path>`), owned by a new
removable feature crate `crates/pa-memory` (Cargo feature `memory` in pa-cli; `retrieval` requires it).
rusqlite `0.41.1` with `bundled`, the version already in Cargo.lock. WAL mode, `busy_timeout` 2000 ms.

Every memory is a row of `memories`. Two kinds of row:

- `owner = 'db'`: the database is the only store. Personal memory (`rlm.memory.*`) and the brain's own state
  (pins, excludes, supersessions, summaries).
- `owner = 'mirror'`: another program or an on-disk contract writes the origin, and `sync` copies it in when
  the origin's stamp (mtime ms, length) changes. Auto-memory files (Claude Code's memdir format, edited as files),
  Claude Code's own memory directories, agent memory, harness memories (`harness_state.json`, the TS-compatible
  format RAVO writes), pa-context compartments, magic-context rows.

All readers (the brain's search, digest hook, synthesis) read the database only. Nothing reads the origins except
`pa_memory::ingest`.

Existing installs: no origin file is deleted or rewritten. Personal files under `memory/personal/` are imported
once (kv mark `imported.personal`) and left in place. The brain's `memoryControls` / `memorySynthesis` keys in the
global `harness_state.json` are imported once (kv mark `imported.brain_state`) and left in place.
A build without the `memory` feature keeps today's file behaviour (pa-core is unchanged in behaviour).

## 3. Schema (version 1, `PRAGMA user_version = 1`)

```sql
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
```

Keys (unchanged where they exist today): `global:<id>`, `session:<session>:<id>`, `file:<slug>/<stem>`,
`personal:<relative path without .md>`, `mc:<row id>`, `fold:<session>:<start>-<end>`; new:
`cc:<claude slug>/<stem>` (Claude Code memory), `agent:<agent dir name>/<stem>` (user-scope agent memory).
`source` strings: `global`, `session`, `file`, `personal`, `magic-context`, `compartment`, `claude-code`, `agent`.
Personal rows: `path` is the relative memory path exactly as `rlm.memory` names it, `content` the whole file text,
`origin` = `db`.

## 4. Public API of `pa-memory` (the contract between tracks; do not change signatures without telling the lead)

```rust
// lib.rs
mod db; mod schema; mod record; mod state; mod tree; mod host; mod feature;
pub mod ingest;          // ingest::{mod, files, harness, compartments, magic_context}.rs
pub mod project;         // moved verbatim from pa-retrieval/src/brain/project.rs, items made pub
pub use db::{MemoryDb, db_path, MEMORY_DB_ENV};
pub use record::{MemoryRecord, Source, Owner};
pub use state::{Controls, ControlRow};
pub use ingest::SourcePaths;
pub use tree::{TreeEntry, TreeHit};
pub use feature::MemoryFeature;

// db.rs
pub const MEMORY_DB_ENV: &str = "PRIME_AGENT_MEMORY_DB";
pub fn db_path(agent_dir: &Path) -> PathBuf;                       // env override, else <agent dir>/memory/memory.db
pub struct MemoryDb { /* Mutex<rusqlite::Connection>, AtomicU64 generation */ }
impl MemoryDb {
    pub fn open(agent_dir: &Path) -> anyhow::Result<Arc<MemoryDb>>;   // one per path per process (a static map)
    pub fn open_at(path: &Path) -> anyhow::Result<MemoryDb>;          // creates parent dir, applies schema
    pub(crate) fn with_conn<R>(&self, f: impl FnOnce(&mut rusqlite::Connection) -> anyhow::Result<R>) -> anyhow::Result<R>;
    pub(crate) fn bump(&self);                                         // generation += 1
    pub fn generation(&self) -> u64;                                   // bumped whenever rows of `memories` change
    pub fn records(&self) -> anyhow::Result<Vec<MemoryRecord>>;        // ORDER BY key
    pub fn record(&self, key: &str) -> anyhow::Result<Option<MemoryRecord>>;
    pub fn kv_get(&self, name: &str) -> anyhow::Result<Option<String>>;
    pub fn kv_set(&self, name: &str, value: &str) -> anyhow::Result<()>;
    pub fn sync(&self, sources: &SourcePaths) -> anyhow::Result<bool>; // in ingest/mod.rs; true when rows changed
}

// record.rs
pub enum Source { Global, Session, ProjectFile, Personal, MagicContext, Compartment, ClaudeCode, Agent }
impl Source { pub fn as_str(self) -> &'static str; pub fn parse(s: &str) -> Option<Self>; }
pub enum Owner { Db, Mirror }
pub struct MemoryRecord {   // Debug, Clone, PartialEq; all fields pub
    pub key: String, pub source: Source, pub owner: Owner, pub origin: String,
    pub memory_id: Option<String>, pub session_id: Option<String>, pub project: Option<String>,
    pub slug: Option<String>, pub title: String, pub content: String, pub path: String,
    pub category: Option<String>, pub updated_at: String, pub declared_superseded_by: Option<String>,
}

// state.rs  (the `controls` table)
pub struct ControlRow { pub key: String, pub pinned: bool, pub excluded: bool, pub superseded_by: Option<String>, pub updated_at: String }
pub struct Controls { pub rows: Vec<ControlRow> }
impl MemoryDb {
    pub fn controls(&self) -> anyhow::Result<Controls>;
    pub fn set_control(&self, row: &ControlRow) -> anyhow::Result<()>;  // upsert; a row with no flag and no superseded_by is deleted
}

// ingest/mod.rs
pub struct SourcePaths {     // Debug, Clone, PartialEq, Eq; all fields pub
    pub agent_dir: PathBuf,
    pub magic_context_db: Option<PathBuf>,       // None skips the source
    pub claude_memory_root: Option<PathBuf>,     // ~/.claude/projects ; None skips Claude Code memory
}
impl SourcePaths { pub fn for_agent_dir(agent_dir: &Path) -> Self; }  // env + home resolution moved from BrainPaths

// tree.rs  (personal memory: the rlm.memory file tree as rows, source = personal, owner = db)
pub struct TreeEntry { pub path: String, pub size: u64, pub modified_unix: Option<i64> }
pub struct TreeHit { pub path: String, pub line_number: usize, pub line: String }
impl MemoryDb {
    pub fn tree_read(&self, path: &MemoryPath) -> Result<String, MemoryError>;
    pub fn tree_write(&self, path: &MemoryPath, content: &str) -> Result<(), MemoryError>;
    pub fn tree_append(&self, path: &MemoryPath, content: &str) -> Result<(), MemoryError>;
    pub fn tree_str_replace(&self, path: &MemoryPath, old: &str, new: &str) -> Result<(), MemoryError>;
    pub fn tree_delete(&self, path: &MemoryPath) -> Result<(), MemoryError>;
    pub fn tree_list(&self, prefix: Option<&MemoryPath>) -> Result<Vec<TreeEntry>, MemoryError>;
    pub fn tree_search(&self, query: &str, limit: usize) -> Result<Vec<TreeHit>, MemoryError>;
    pub fn import_personal_files(&self, personal_dir: &Path) -> anyhow::Result<usize>;  // once, kv mark imported.personal
}
// MemoryPath, MemoryError are pa_core::memory::{MemoryPath, MemoryError}; same error codes and caps as LocalStore.
// host.rs: registers the seven memory.* requests over MemoryDb with the exact JSON shapes of pa-core/src/memory/host.rs.
// feature.rs: MemoryFeature (a pa_core::features::SessionFeature) hands the session those handlers, replacing the
// native file-backed ones (HostRequestHandlers::merge: a later registration of the same name wins).
```

## 5. Tracks and file ownership

| track | owns | must not touch |
|---|---|---|
| store | `crates/pa-memory/{Cargo.toml,README.md}`, `src/{lib,db,schema,record,state,project}.rs`, `src/ingest/**`, root `Cargo.toml` members, `Cargo.lock`, `crates/pa-cli/Cargo.toml`, `crates/pa-cli/src/features.rs`, `crates/pa-cli/tests/crate_graph.rs`, `docs/fork-feature-crates.md` | everything else |
| tree | `crates/pa-memory/src/{tree,host,feature}.rs`, `prime-agent-runtime/src/rlm/memory.py` (docstrings), `crates/pa-core/src/memory/mod.rs` (doc comment only) | lib.rs, db.rs |
| brain | `crates/pa-retrieval/Cargo.toml`, `crates/pa-retrieval/src/brain/**`, `crates/pa-retrieval/README.md`, `docs/brain-design.md`, `skills/.features/brain/**` | `crates/pa-retrieval/src/{flyrag,handle,signal,tick}.rs` (uncommitted user work), pa-ravo, pa-context |
| docs | `crates/pa-core/src/resources/auto_memory.rs` (module doc only), `crates/pa-core/src/prompts/layers/*.md`, CLAUDE.md fork-delta paragraph, investigations | all Rust logic |

Merge order: store, tree, brain, docs.
