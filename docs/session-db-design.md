# Session database (`pa-session-db`)

Status: phase 1 (copy + backfill + search) and write-through shipped 2026-12-03; the read path still uses JSONL.

## Decision

SQLite (rusqlite 0.41.1 bundled, WAL, FTS5), the driver `pa-memory` already ships. One file,
`<agent dir>/sessions.db`. The JSONL session files stay the source of truth; every reader and writer (TUI, daemon,
Claude Code import, TS fork) keeps using them, so on-disk formats do not change (`CLAUDE.md` -> Mission).

## Why not another format

DuckDB is columnar (poor for append-heavy writes); LMDB/redb have no SQL or full-text search; Parquet does not
append; Postgres is a server.

## Shape

- `entries` stores each line's bytes unchanged (`raw`, `nl` for a final line with no newline) plus indexed columns,
  so `export` reproduces a file exactly and `session db verify` proves it.
- Text for search is extracted from user/assistant/tool messages, custom messages, compaction summaries and session
  names, capped at 16 KiB per entry. Machine context rows (`harness_digest`, `session_context*`,
  `system_reminder`, ...) are stored but not searchable.
- Sync: a file indexed to byte N is read from N after checking the hash of its last indexed line; a mismatch (the
  file was rewritten by compaction, prune, repair or rewind) re-reads it from the start. Transactions commit every
  5000 lines or 32 MiB so another process's write waits briefly.

## Write-through

`pa_core::session::persist_observer` is called from `SessionManager::notify_persist_listeners` and from the daemon's
`SessionFile` (`session_store/write.rs`: the rewrite and the durable append, which is where live daemon sessions write)
after each append or rewrite. `pa_session_db::observer` queues the path; one thread per process debounces (400 ms, 2 s cap) and
syncs, and on its first batch backfills the session directory (unchanged files cost one stat). Writers that bypass
both (tail repair, truncation, notices tail, other tools) are picked up by that catch-up and by
`session db backfill`. A failed or lost sync never affects the session: the next one reads from where the database
stopped.

## Measured (2026-12-03, debug build, this machine)

| | |
|---|---|
| 201 live sessions, 416 MB | 43 s first backfill, 200/201 byte-identical (the 201st was growing) |
| live + archive: 866 files, 1.61 GB | 229 s first backfill, 664,733 entries, 2.53 GB database |
| repeat backfill | 4 s (stat only, plus new bytes) |
| `verify --archive` | 866 identical, 0 different |

## Not done: database as the primary store (phase 3)

Making the database the source of truth means every JSONL writer (20+ sites: `session/window.rs`,
`session_navigation.rs`, `rewind-history`, `session-backups`, `prune`, `incident`, the TS fork, Claude Code import)
writes through it and readers stop opening files. That trades append-only crash safety for transactions and needs a
negotiated daemon capability. The copy is byte-exact and verified, so the move is possible later; it should be
its own change with its own evidence. Also not done: serving the saved-session catalog from the database
(`pa-session-index` still does), and the other JSONL stores.

## Commands

`prime-agent session db status | backfill [--archive] | search <q> [-n N] | verify [--archive] | export <id> [out]`
