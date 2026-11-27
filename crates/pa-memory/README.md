# pa-memory

One memory database for prime-agent. Every remembered fact the agent reads (personal memory, the brain's stores,
harness memories, Claude Code's memory, agent memory, pa-context compartments, magic-context rows) is a row of one
SQLite file, \`<agent dir>/memory/memory.db\` (override: \`PRIME_AGENT_MEMORY_DB\`). The design is
\`docs/memory-db-design.md\`.

## Scope

- The schema (version 1: \`memories\`, \`origins\`, \`controls\`, \`kv\`), WAL mode, a 2000 ms busy timeout, one shared
  handle per agent dir and process (\`MemoryDb::open\`).
- Two kinds of row. \`owner = 'db'\` rows are the database's own state and are never touched by a sync.
  \`owner = 'mirror'\` rows are copied from an origin file or database and rewritten when the origin's stamp (mtime
  milliseconds, length) changes.
- \`MemoryDb::sync\`: enumerates the mirror origins, re-reads the ones whose stamp changed (one transaction each),
  removes the origins that vanished, and reports whether any row changed. The generation moves only then.
- The mirror sources: harness state (global and session), auto-memory files (\`projects/<slug>/memory/*.md\`), Claude
  Code memory (\`<claude memory root>/<slug>/memory/*.md\`, read as \`cc:<slug>/<stem>\`), user-scope agent memory
  (\`agent-memory/<agent>/*.md\`, read as \`agent:<agent>/<stem>\`), compartments, and magic-context's active rows
  (read-only).
- The brain's per-memory controls (\`controls\`) and the \`kv\` table.

## Non-goals

- Writing any origin. Origins belong to their writers (RAVO, the context manager, Claude Code, the user); the sync
  only reads them, and the database never deletes an origin file.
- Personal memory files (\`memory/personal/*.md\`): imported once as \`owner = 'db'\` rows by the tree track, then left
  in place. The sync does not mirror them.
- Search, ranking and synthesis: those are the brain's (\`pa-retrieval\`).

## Seams

- \`ingest::SourcePaths::for_agent_dir\` resolves the production locations: magic-context's database
  (\`PRIME_AGENT_BRAIN_MAGIC_CONTEXT_DB\`, else \`$XDG_DATA_HOME\`/\`~/.local/share\`), and Claude Code's \`projects\` root
  from \`pa_core::settings::claude_code::ClaudePaths\` (\`CLAUDE_CODE_REMOTE_MEMORY_DIR\`, else the Claude config dir).
- \`project\` is the project identity (magic-context's \`git:<root commit>\`) and auto-memory slug of a working
  directory, shared by the sync (session harness and compartments) and the brain.
- The session feature (\`MemoryFeature\`) and the \`memory.*\` host requests live in \`feature\` and \`host\`.

## Public API

- \`MemoryDb::{open, open_at, records, record, kv_get, kv_set, controls, set_control, sync, generation}\`
- \`db_path\`, \`MEMORY_DB_ENV\`
- \`MemoryRecord\`, \`Source\`, \`Owner\`
- \`ControlRow\`, \`Controls\`
- \`SourcePaths\`
- \`project::{Project, project_of, session_cwd, root_commit_from}\`
- \`TreeEntry\`, \`TreeHit\` and \`MemoryFeature\` (the tree track)

## Dependencies

\`pa-core\` (refinement state, auto-memory project roots, Claude Code settings paths), \`pa-ledger\` (ISO timestamps),
\`rusqlite\` (bundled SQLite, version 0.41.1, as the brain's magic-context reader pins it), and the usual workspace
crates. No native crate depends on this crate; \`pa-cli\` composes it behind the \`memory\` feature.

## Configuration

- \`PRIME_AGENT_MEMORY_DB\`: the database file's path.
- \`PRIME_AGENT_BRAIN_MAGIC_CONTEXT_DB\`: another magic-context database, or \`0\`/\`off\` to skip the source.
- \`CLAUDE_CODE_REMOTE_MEMORY_DIR\`: Claude Code's relocated memory tree (absolute paths only).

## Files owned

- \`src/{lib,db,schema,record,state,project}.rs\`, \`src/ingest/**\`, \`Cargo.toml\`, \`README.md\`
- \`src/{tree,host,feature}.rs\` belong to the tree track (\`docs/memory-db-design.md\` section 5).

## Telemetry

None. The database emits no adoption or telemetry events.
