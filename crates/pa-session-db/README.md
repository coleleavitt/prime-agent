# pa-session-db

The saved-session database: every session JSONL file mirrored line for line into `<agent dir>/sessions.db`
(`PRIME_AGENT_SESSION_DB` overrides), with full-text search and the entry tree queryable in SQL.
Design: `docs/session-db-design.md`.

## Scope

- `SessionDb::sync_file` / `backfill`: incremental, keyed on the last indexed line's hash; a file rewritten in
  place is read again from the start. A half-written last line waits for its newline.
- `search` (FTS5), `find_session_path`, `status`, `export` (byte-exact rebuild), `verify_file`.
- `observer::install`: write-through. pa-core's `session::persist_observer` reports each durable write, a
  background thread coalesces and syncs. `PRIME_AGENT_DISABLE_SESSION_DB=1` turns it off.

## Non-goals

- The JSONL files are not replaced: every reader and writer still uses them, and the database is rebuilt from them.
- No catalog cache (`pa-session-index` still serves the listing).
- Other JSONL stores (prompt history, traces, ledgers) are not mirrored.

## Tables

`files` (path, size, mtime, indexed_bytes, tail guard) · `entries` (one row per line: seq, offset, entry_id,
parent_id, type, subtype, role, ts, raw) · `entries_fts` (FTS5 over conversation text) · `sessions` (header and
derived columns).
