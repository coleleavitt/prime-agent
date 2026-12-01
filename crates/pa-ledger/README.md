# pa-ledger

The failure ledger and the resolution index. Runtime failures observed in sessions (Python tracebacks in tool output,
tool results flagged `isError`, assistant replies that ended with `stopReason: "error"`) are fingerprinted, counted in a
ledger kept in the harness state (per session, and per machine unless `PRIME_AGENT_GLOBAL_LEDGER=0|off|false|no`), and
the failed `tool.execute` span carries the fingerprint as `failure.fingerprint`. A Python failure is joined to the
`ipython` cell that later stopped it, and when the same failure recurs the `ipython` result carries that cell back to
the model in an `<ipython_resolution_hint>` block.

Error episodes (2026-12-01, `docs/plan-error-learning-and-protocol.md` A3) extend this to every tool: the failures of
`bash()` commands (read from their `bash.run` / `bash.follow` replies) and the kernel's own refusals get an error key
(`tool:code[:detail]`), a failing run followed by a run of the same kind without the key is an episode whose fix is the
edits in between, episodes are stored per project with the build that recorded them, and a key that recurs brings its
earlier fix back in an `<error_resolution_hint>` block.

Behavioural spec: the TS product's `packages/coding-agent/src/core/ravo/failure-ledger.ts`, the data half of
`ravo/referee.ts` (replay cases), `distill/resolution-index.ts`, and the ledger wiring in `agent-session.ts`
(`_observeFailuresAtTurnBoundary`, `_flushFailureLedger`, `_flushGlobalFailureLedger`,
`_tagFailureFingerprintOnCurrentSpan`) on `perf/session-catalog-resume`.

## Scope

- Fingerprints: message normalization (lowercase; paths `<path>`, quoted strings `?`, hex ids `<hex>`, numbers `#`;
  whitespace collapsed; 200 UTF-16 units), `sha256(canonicalJson({kind, source, exceptionClass, message}))[:16]`,
  the last-traceback parser and skill attribution, `failure:<id>` opponent ids.
- The ledger: observation, update and cross-session merge, the strict-majority actionability tally (aborts, denials, a
  dead kernel, network/DNS, timeouts, a locked database; provider capacity, 5xx, refusal, content filter, empty
  completions), the recurring set and newly-recurring detection, the durable observation ordinal, the prompt block
  and the recurrence/regression refine instructions, provisional-regression detection and recording over a stored RAVO
  state, replay-case storage (derive, validate, merge, verify).
- The resolution index (window 6 cells, 64 records, 1 200-unit cells, a shared identifier required, and the exception
  message's quoted names equal: one `NameError`'s fix is not offered for another name) and its per-repo durable store.
- Error keys (`error_key`): a shell line split into simple commands (wrappers, assignments, `cd` and redirections
  dropped; the exit status speaks for the line only for one command or an `&&` chain), its command kinds
  (`cargo-compile`, `cargo-clippy`, `cargo-test`, `rustfmt`, `git-push`, `git-rev`, `git-merge`, `exec:<program>`;
  `kernel:cell`, `kernel:edit`, `kernel:bash` for cells), and parsers that read a command's output only when the
  command ran that tool and failed (or its status says nothing): rustc `error[E....]` with its `-->` line
  (`rustc:E0433:unlinked-crate:chrono@pa-cli`), clippy lints at `error` level (`clippy:doc_markdown`), rustfmt diffs
  (`rustfmt:diff`), failed cargo tests (`cargo-test:<package>:<test>`), panics (`panic:<crate>:<file>`), git's rejected
  push, unknown revision, unmatched pathspec and conflicts, a missing program the command runs
  (`shell:command-not-found:<program>`) and a CLI's unknown option (`cli:<program>:unknown-flag:<flag>`); for cells,
  the raised exception only (never printed text): the edit skill's read check (`kernel:edit-stale[:after-formatter]`,
  `kernel:edit-not-read`), `*RefusalError`s (`kernel:refused:<guard>`), rule refusals (`kernel:rule:<id>`), misused
  runtime names (`kernel:api:...`) and programming errors raised inside the runtime (`kernel:raised:<class>@<file>`).
- Episodes (`episode`): per session, a pending failure per key; a later run covering its kind that succeeded, or that
  reported other failures of that kind, without the key closes it; the fix is the edits shown by the cells since (the
  failing file's hunks when any, at most 4 hunks / 1 200 characters), else the clean command or cell. Pending keys
  expire after 40 cells. The session record keeps the kinds run and the keys met (runs, kind, first excerpt; 50 keys),
  stamped with the build (`BuildId`: the version and the git commit `build.rs` reads at build time).
- The session feature: turn-boundary observation on the feature's own worker thread, local and global flushes (the
  global one under the TS harness-state lock), the span annotation, the `ipython` hint.

## Non-goals

- RAVO itself (`pa-ravo`): the refine gate, queuing recurrence/regression refines, the referee that runs replay cases,
  trust windows. They plug in through `LedgerObserver` and `LedgerHandle` (below).
- No CLI command: the TS product had none for the ledger or the index.
- No daemon wire event, no TUI surface.

## Seams

- `pa_core::features::SessionFeature` (installed by `pa-cli` behind `feature = "ledger"`, on by default):
  - `on_session_start`: the resumed history sets the branch index and the assistant-turn count;
  - `on_message_end`: every message is fingerprinted in memory; each assistant message is a turn boundary (TS
    `message_end`), whose observations, stamped with the boundary's turn and time, are folded into the ledgers on the
    worker. Sessions without an artifact dir observe nothing (TS: no local harness state dir);
  - `after_tool_call`: a failed result's fingerprint is recorded on the open `tool.execute` span; an `ipython` cell
    that ran (status `ok`/`error`/`aborted`, not a crashed kernel) feeds the resolution index on the blocking pool, and
    a recurrence returns the hint text, appended to the result; every Python cell (a refused one too) feeds the
    session's episode tracker (its kernel keys and its `diffs`), closed episodes are stored, and a kernel key's
    earlier fix is appended unless the resolution index already offered one;
  - `after_host_request`: a finished `bash.run` / `bash.follow` (a background job's start is remembered by id) feeds
    the tracker: a command that exited 0 with a status that speaks for it is recorded at once, any other one's output
    (inline, or the tail of its spilled file, at most 4 MiB) is keyed on the blocking pool, and each key's earlier fix
    (this session's, else the project store's; once per key and episode) is returned as an `<error_resolution_hint>`;
  - `on_agent_end`: queues a flush (TS flushes at `agent_end`) and the session's episode record;
  - `flush`: flushes every session and waits for the worker until the exit deadline.
- `tracing`: an event under `pa_types::trace_context::SPAN_ATTRIBUTES_TARGET` (`failure.fingerprint = <id>`), merged
  into the span's attrs by `pa-trace`; the span `harness.ledger.flush` (`session.id`, `ledger.scope`,
  `ledger.observations`, `ledger.verifications`, `ledger.fingerprints`, `error` on failure) around each global flush.

## Files owned

All byte-compatible with the TS product:

- the `failures` key of `<sessionArtifactDir>/harness/harness_state.json` (local: the session's counts and its scan
  cursor) and of `<agentDir>/harness/harness_state.json` (global: counts across sessions; the cursor stays 0). The
  document is read and written as raw JSON: every other key is carried through untouched (in place, in order), a new
  `failures` key lands where a TS save puts it (after `ravo`, before `trustWindows`), a missing or corrupt file starts
  from the TS empty state. `JSON.stringify(state, null, 2) + "\n"`, temp file + rename, the file's mode kept (0600 for
  a new one). The global read-modify-write holds the TS `proper-lockfile` lock (`harness_state.json.lock`, 10 s stale,
  200 attempts 5 ms apart);
- `<agentDir>/resolution/<basename>.<sha256(repoDir)[:16]>.json`: `{version: 1, repo, records}` for the git worktree
  holding the session's cwd (none outside one), at most 64 records, mode 0600 in a 0700 directory, under
  `<store>.lock` (40 attempts). A record may carry `detail` (the quoted names), which the TS product ignores.

Fork-only (no TS counterpart):

- `<agentDir>/episodes/<basename>.<sha256(project)[:16]>.json`: `{version: 1, project, episodes, sessions}` for the
  git worktree holding the session's cwd, else the cwd itself; the newest 200 episodes (`key`, `kind`, `excerpt`,
  `fix` hunks, `failedRuns`, `session`, `project`, `build`, `at`, and for a `bash()` failure the first failing `command`, clipped to 300 characters) and 200 session records (`session`, `build`,
  `startedAt`, `updatedAt`, `kinds`, `keys`), written like the resolution store (0600, temp file + rename, the same
  lock). `pa-learning`'s consolidation pass reads every project's file.

Known, deliberate differences, each confined to inputs the TS product cannot round-trip either: a 200/400/1 200-unit
cut through a surrogate pair drops the pair (JS keeps a lone surrogate); a record holding both `replayCases` and
`nonActionableCount` always writes them in that order (TS writes the reverse right after a replay merge); a tool result
whose stored `toolName` is missing fingerprints with source `""` (Rust cannot tell missing from empty).

## Telemetry

`failure_resolution_hint` (schema v4): `origin` (`session` | `store`) and `source` (`cell` for the resolution index,
`episode` for an error key's fix) when a hint is appended. Never the fingerprint, the key, the cell source, the
exception class, or a path.

## Public API for `pa-ravo`

Pure (no I/O): `FailureFingerprint`, `FailureKind`, `fingerprint_failure`, `fingerprint_tool_result_text`,
`normalize_failure_message`, `parse_python_traceback`, `failure_opponent_id`, `FAILURE_OPPONENT_PREFIX`;
`FailureLedger`, `FailureRecord` (`is_actionable`, `non_actionable_occurrences`, `verified_replay_cases`),
`FailureObservation` (`is_actionable`), `LedgerUpdate`, `update_failure_ledger`, `merge_failure_observations`,
`normalize_failure_ledger`, `recurring_failures`, `observation_ordinal`, `apply_replay_verifications`,
`ReplayVerification`, `format_failure_ledger_for_prompt`, `format_recurrence_refine_instructions`,
`format_regression_refine_instructions`, `ProvisionalRegression`, `find_provisional_regressions` /
`record_provisional_regressions` (over the stored `ravo` JSON value), `ReplayCase`, `ReplayProbe`,
`derive_replay_case`, `replay_probe_of`, `replay_probe_source`, `merge_replay_case`, `normalize_replay_cases`,
`verified_replay_cases`, `is_replayable_module_path`, `REPLAY_MODULE_DENYLIST`, `MAX_REPLAY_CASES`,
`extract_failures`, `observe_message`.

Error episodes (for `pa-learning`'s consolidation pass and its tests): `KeyedError`, `command_errors`,
`command_kinds`, `runs_formatter`, `CellFacts`, `kernel_cell_errors`, `kernel_cell_kinds`; `Episode`, `FixHunk`,
`BuildId`, `SessionRecord`, `SeenKey`, `EpisodeTracker`, `CellObservation`; `EpisodeStore`, `EpisodeFile`,
`episode_project`, `episodes_dir`, `load_episode_files`; `format_episode_hint`.

Harness state: `HarnessDocument` (`load`, `get`, `set`, `failures`, `set_failures`, `save`),
`with_harness_state_lock`, `global_harness_state_dir`, `local_harness_state_dir`,
`global_failure_ledger_enabled[_from_env]`.

Runtime: `FailureLedgerFeature::with_observers(options, observers)` and `.handle()`. A `LedgerObserver` sees every
`LedgerBoundary` (turn, observations, local and effective ledgers, newly recurring records, actionably recurred ids,
local and global ordinals, the global document read for it), may hold a session's flushes (`hold_flush`, e.g. while a
refine plan binds the state), may ask for a local or a global flush with nothing observed (`wants_local_flush`,
`wants_global_flush`), writes its own
keys into the same document inside the flush (`on_flush`, under the lock for the global scope), and learns whether it
landed (`on_flush_result`). `LedgerHandle`: `session_ledger`, `fresh_global_ledger`, `turn`,
`record_replay_verifications`, `pending_replay_verifications`, `request_flush`, `request_global_flush` (the global state only: for a caller that
may run while the kernel writes the local state), `wait_idle`, `global_ledger_enabled`, `local_harness_state_dir`.
