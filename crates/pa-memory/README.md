# pa-memory

One memory database for prime-agent. Every remembered fact the agent reads (personal memory, project auto memory, the
harness and context-manager state, the brain's own controls and summaries, Claude Code's memory, agent memory,
pa-context compartments, magic-context rows) lives in one SQLite file, `<agent dir>/memory/memory.db` (override:
`PRIME_AGENT_MEMORY_DB`). The design is `docs/memory-db-design.md`; section 6 is the phase 2 picture described here.

## Scope

- The schema (version 1: `memories`, `origins`, `controls`, `kv`, `documents`), WAL mode, a 2000 ms busy timeout, one
  shared handle per agent dir and process (`MemoryDb::open`).
- Two kinds of row. `owner = 'db'` rows are the database's own state and are never touched by a sync.
  `owner = 'mirror'` rows are copied from an origin file or database and rewritten when the origin's stamp (mtime
  milliseconds, length) changes.
- `MemoryDb::sync`: enumerates the mirror origins, re-reads the ones whose stamp changed (one transaction each),
  removes the origins that vanished, and reports whether any row changed. The generation moves only then.
- The documents table: whole JSON documents, one row each, for state that was a file (harness and context-manager
  state). See below.
- The brain's per-memory controls (`controls`, pins, excludes, supersessions) and the `kv` table.

## Where each origin lives (phase 2)

Phase 2 makes the database the only store wherever prime-agent is the writer. Each origin below is either database-owned
after its one-time import, or a mirror because another program writes it.

| origin | store after phase 2 | notes |
|---|---|---|
| personal memory, `<agent dir>/memory/personal/*.md` | database tree, `personal:<path>`, `owner = 'db'` | imported once (kv `imported.personal`), files left in place |
| project auto memory, `<agent dir>/projects/<slug>/memory/*.md` | database tree, `file:<slug>/<stem>`, `owner = 'db'`; the index is the row `file:<slug>/MEMORY` | `rlm.memory` with scope `project`; imported once per slug (kv `imported.project.<slug>`), files left in place; no longer mirrored |
| harness state, `harness_state.json` (global and session) | `documents`, name `harness:<absolute path>` | the file is imported when its document is missing and never written again |
| context-manager state, `context/state.json` | `documents`, name `context:<session id>` | imported on first load |
| brain state (pins, excludes, supersessions, summaries) | `controls` rows and `kv` entries | changed in one transaction by `MemoryDb::update_controls` |
| Claude Code memory, `~/.claude/projects/<slug>/memory/*.md` | mirror, `cc:<slug>/<stem>` | Claude Code edits these files; the sync copies them in |
| typed and user-scope agent memory, `agent-memory/<agent>/` | mirror, `agent:<agent>/<stem>` | shared with Claude Code's `.claude/agent-memory`, so it stays a file |
| magic-context, `context.db` | mirror, `mc:<row id>` | the CortexKit plugin writes it; read-only here |
| pa-context compartments | mirror, `fold:<session>:<start>-<end>` | rows from the context manager's own database, read back by the sync |

Existing installs keep their files: no origin file is deleted or rewritten, and each import runs once.

## Documents

`documents(name PRIMARY KEY, body, updated_ms)` holds one JSON document per name. The API is `doc_get`, `doc_put`,
`doc_delete`, `doc_names(prefix)` (a `DocStamp` per name: name, `updated_ms`, length) and `doc_update(name, change)`,
which runs `change` on the stored body inside one immediate transaction and writes back what it answers (a body, or
`None` to delete). Use `doc_update` for a read-modify-write that two processes could interleave.

## Controls

`controls` holds one row per key with a pin, an exclusion or a superseding key. `MemoryDb::update_controls(change)`
reads the whole control set inside one immediate transaction, hands `change` a `&mut Controls`, and writes the table
back (a row with no flag and no supersession is dropped). Use it for any change that touches several rows, or any change
that must not interleave with another process. `set_control` upserts one row and remains for single-row edits.

## Non-goals

- Writing any origin that another program owns. The sync only reads Claude Code's memory, agent memory and
  magic-context; the database never deletes an origin file.
- Search, ranking and synthesis: those are the brain's (`pa-retrieval`). The database answers reads; the brain decides
  what surfaces.

## Seams

- `ingest::SourcePaths::for_agent_dir` resolves the production locations: magic-context's database
  (`PRIME_AGENT_BRAIN_MAGIC_CONTEXT_DB`, else `$XDG_DATA_HOME`/`~/.local/share`), and Claude Code's `projects` root
  from `pa_core::settings::claude_code::ClaudePaths` (`CLAUDE_CODE_REMOTE_MEMORY_DIR`, else the Claude config dir).
- `project` is the project identity (magic-context's `git:<root commit>`) and auto-memory slug of a working
  directory, shared by the sync (session harness and compartments) and the brain.
- The session feature (`MemoryFeature`) and the `memory.*` host requests live in `feature` and `host`. They replace the
  native file-backed handlers when this crate is installed; a build without the `memory` feature keeps the files.

## Public API

- `MemoryDb::{open, open_at, records, record, kv_get, kv_set, sync, generation}`
- `MemoryDb::{doc_get, doc_put, doc_delete, doc_update, doc_names}` and `DocStamp`
- `MemoryDb::{controls, set_control, update_controls}`, `ControlRow`, `Controls`
- `MemoryDb::{tree_read, tree_write, tree_append, tree_str_replace, tree_delete, tree_list, tree_search,
  import_personal_files}`, `TreeEntry`, `TreeHit` and `MemoryFeature` (the personal and project trees)
- `db_path`, `MEMORY_DB_ENV`
- `MemoryRecord`, `Source`, `Owner`
- `SourcePaths`
- `project::{Project, project_of, session_cwd, root_commit_from}`

## Dependencies

`pa-core` (refinement state, auto-memory project roots, Claude Code settings paths, the memory tree's path type and
errors), `pa-ledger` (ISO timestamps), `rusqlite` (bundled SQLite, version 0.41.1, as the brain's magic-context reader
pins it), and the usual workspace crates. No native crate depends on this crate; `pa-cli` composes it behind the
`memory` feature.

## Configuration

- `PRIME_AGENT_MEMORY_DB`: the database file's path.
- `PRIME_AGENT_BRAIN_MAGIC_CONTEXT_DB`: another magic-context database, or `0`/`off` to skip the source.
- `CLAUDE_CODE_REMOTE_MEMORY_DIR`: Claude Code's relocated memory tree (absolute paths only).

## Files owned

- `src/{lib,db,schema,record,state,project,docs}.rs`, `src/ingest/**`, `Cargo.toml`, `README.md`
- `src/{tree,host,feature}.rs` belong to the tree track (`docs/memory-db-design.md` section 5).

## Telemetry

None. The database emits no adoption or telemetry events.
