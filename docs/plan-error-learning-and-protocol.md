# Plan: learn from errors, and a resumable protocol

Status: proposed, 2026-12-01. Owner: Cole. Branch: `coleleavitt` (fork; TS parity no longer required).

Sources this plan rests on:
- `~/SiteResearch/prime-agent-research/2026-12-01-protocol-and-error-learning.md`: Grok Bot vs prime-agent protocol, how other systems learn from errors, and the mining of 803k tool results across 577 prime-agent and 271 Claude Code sessions.
- Anthropic, "Migrating our Messages API to Rust" (2026-11-25), https://www.anthropic.com/research/migrating-api-to-rust. Summary: `~/SiteResearch/youtube/sklpdYxZjdY/SUMMARY.md`.

## What the Anthropic case study changes in this plan

The case study is the same problem at a larger scale: a repeated mismatch has to become a precise signal that an agent can act on and verify. Four of its ideas shape the design below.

1. **Fingerprint = where + how much, never the content.** One bug leaves one fingerprint on every request it affects, so grouping by fingerprint separates one bug from another. Our ledger does the opposite today: it erases the crate, the lint and the flag, so `error[E0308]: mismatched types` (42 hits) is one useless bucket, and it lets one memory "own" 773 unrelated fingerprints.
2. **Wake an agent only for a new kind of record.** A script grouped records every 10 to 30 minutes and woke a coordinator only for a new fingerprint. We do the opposite: a refinement on every session end, over a 40k-character window, with no grouping across sessions.
3. **Three loops, and close each with a check.** Inner loop: reproduce, then fix. Outer loop: is the fingerprint gone afterwards? If not, reopen. Memory loop: a correction becomes a rule, then a search for the same mistake elsewhere, then a test or lint. Our refiner writes a memory and never checks whether the error rate moved (the "await correctly" note: 45% of sessions before, 46% after).
4. **A verifier rewards the cheapest match, so a person reviews what lands in shared places.** Changes to Cole's own skills, rules and code stay proposals; the agent's own lessons are versioned and measured.

## Part A: learn from errors

Order: by payoff. Each phase lands as its own commit, with gates, an e2e check and a measurement.

### A1. Repair the bookkeeping (unblocks everything else)
Problem (verified in the live data): 368 of 589 recurring failure fingerprints (62%) are hidden from the refiner as "already targeted"; the worst repeat (the edit tool's stale-read refusal, 239 hits) is claimed by 41 unrelated entries.
- A fingerprint counts as addressed only when (a) the planner cited it explicitly in an edit, or (b) a measurement showed its rate fell after that edit (A6). Remove the 3-shared-words matcher (`crates/pa-core/src/refinement/fingerprint_matcher.rs`) and the `missedCriteria` union in `crates/pa-retrieval/src/backfill_targets.rs` as sources of `targets_fingerprints`.
- One-time repair: strip `targets_fingerprints` from every existing entry except planner-cited links. Keep a backup of the harness documents first.
- Done when: `<recurring_failures>` in the refiner prompt shows the edit-tool refusal, `BashHandle` misuse and E0308; no entry claims more than 20 fingerprints.

### A2. Fix harness mistakes in code, not memory
Harness misuse is 26% of all errors and the most frequent class; memories did not fix it (await note: no change).
- **Edit after a formatter.** When the kernel itself ran a formatter (`cargo fmt`, `rustfmt`, `ruff format`, `prettier`, ...) on the file since the last read (visible in the cell's `bashCommands`), refresh the read stamp, or accept an `old_str` that still matches exactly once. Name the formatter in the message otherwise. (`prime-agent-runtime/src/rlm/file_access.py`, the edit skill.)
- **Check a cell before it runs** (static, no model call): `await` on a non-awaitable `BashResult`; an un-awaited coroutine from `rlm.*`, `ctx.*`, `tasks.*`, `attach_image`; a known-wrong API name or keyword (`agent_observe.observe`, `bash(timeout=)` misuse, `.output()` on `BashResult`); a backslash inside an f-string expression on Python 3.11; obvious missing stdlib imports (`os`, `json`, `re`, `Path`). Auto-fix where unambiguous (add the import), otherwise refuse with the one-line fix. Source the table from the existing rule store (`crates/pa-rules`) so it stays one list.
- **Tolerant APIs** where cheap: make `BashResult` awaitable (returns itself) so `await res` is harmless.
- **Guards up front.** Generate one short prompt section from the enforced rules (pkill -f, sudo, sleep, ...) instead of letting each session learn them by refusal.

### A3. Error episodes for every tool
Clippy and rustfmt are invisible today (2 of 2,047 fingerprints); only Python exceptions get the "you hit this before" hint, matched by exception class alone.
- **Signals:** per cell, use the `bashCommands` exit codes (`crates/pa-core/src/kernel/shared.rs`) plus the output. Parsers per tool: rustc `error[E…]` with its `-->` location; clippy lint name; rustfmt `Diff in`; cargo test failures; pytest; tsc/bun; git (rejected push, unknown revision, conflicts); `command not found`; HTTP status; harness and guard refusals. Skip prose, grep exit 1 and printed source code.
- **Error key = tool + code + detail**, keeping what tells one bug from another: `rustc:E0433:unlinked-crate:chrono@pa-cli`, `clippy:doc_markdown`, `cli:unlace:unknown-flag:--raw-image`, `kernel:edit-stale-after-formatter`. This replaces the lowercase-everything normalizer for these tools (`crates/pa-ledger/src/fingerprint.rs`, `silent_failure.rs`).
- **Episode** = a failing run of a command kind, followed by a run of the same kind where that key is gone. The edits in between are the fix. Store key, a short error excerpt, the fix hunks, failed-run count, session, project (git root), language.
- **Inline hint:** when a key recurs, show the earlier verified fix at once, for every tool (extend `crates/pa-ledger/src/resolution.rs`). 35-78% of affected sessions hit the same error 3+ times.

### A4. Route each lesson to exactly one place
| Class | Destination | Review |
|---|---|---|
| Transient (network, 429, flaky) | count only | none |
| Mechanical, a tool fixes it (rustfmt) | automation (format before the check) | Cole decides |
| Harness at fault | issue list `<agent dir>/learning/issues.jsonl`, `prime-agent learning issues` | Cole |
| Model misuses a tool, no code fix | draft cell/bash rule built from the episode (bad = failing line, good = fix) | draft, then enforced lifecycle |
| Language habit (clippy lints, recurring rustc patterns) | agent-owned companion skill `<lang>-lessons` that loads with Cole's skill (`extends: rust`); batched proposals into Cole's own skill | proposals for Cole's skill |
| Project/crate fact (missing dependency, moved path, crate API names) | per-project memory, in a store both harnesses read | agent-owned, shown in the digest |
| One-off logic error | nothing unless the key recurs in 3+ sessions | none |
- Before writing, check the destination already says it (Cole's Rust skill already covers most lints tonight; only `doc_markdown`, `format_push_string` and "run `cargo fmt` before the check" are missing).
- Section-scoped edits for proposals (anchor heading + insert), not whole-file rewrites.

### A5. Promote and consolidate
Lessons stay stuck in one session: thousands of local memories, a few hundred global; the await lesson was re-learned in 26+ sessions.
- A consolidation pass (after a session, or nightly as a routine) groups episodes by key across sessions, promotes a lesson seen in 2+ sessions (habits) or 2+ sessions in one project (facts), and supersedes older and conflicting versions through the existing lineage links.
- Caps that force a merge: 25 lines in a companion skill; one proposal per skill per month.

### A6. Measure, then keep or retire
- Every lesson records its key(s). The consolidation pass compares the key's rate per relevant session before and after (the same windows the miner used). A lesson that does not lower its rate within 4 weeks is retired, or escalated to a rule or a harness fix. This is also what marks a fingerprint "addressed" for A1.
- `prime-agent learning report`: top keys by sessions and wasted turns, what each lesson changed.

## Part B: protocol

Goal: reconnects resume instead of re-snapshotting; one stream for everything a client shows; retry-safe prompts. TS parity is no longer a constraint, so the wire can change; bump to protocol 8 and keep a capability flag so older clients still attach.

### B1. Durable cursors and real resume
Today: replay is `unavailable` on any gap (`crates/pa-daemon/src/protocol.rs:511-569`); the generation is a fresh id per worker process (`worker.rs:370`); the TUI sends `resume_cursor: None` (`crates/pa-tui/src/session_ui/lifecycle.rs:416`).
- Generation comes from the session log and bumps only when history is rewritten (rewind, tree navigation, compaction). Use `CloudCursor{generation, sequence}` from `crates/pa-types/src/daemon/cloud/base.rs` as the one cursor type.
- Keep a bounded per-session event ring (and the durable entries) and replay from the client's cursor; answer `cursor_too_old` / `cleared` when that is impossible (Grok's semantics). The snapshot and the replay must not overlap (Grok lesson).
- The TUI sends its cursor on reconnect and de-duplicates by sequence.

### B2. One watch stream
- `watch{cursors[]}`: one stream for every session a client shows (main session, subagent dock, agents view), each with its own cursor; replaces one attach per session plus the roster subscription for those views.

### B3. Live state, and the partial reply on attach
- A live-state frame: running, composing, current tool, waiting-on-user, running subagents, stale-after; with a snapshot flag. Fill `streaming_message` in the attach summary (`crates/pa-daemon/src/worker/summary.rs:629`) so a client attaching mid-reply sees the partial text.

### B4. Retry-safe prompts
- The client mints a message id; the worker echoes it on the user entry; `prompt_status{messageId}` answers accepted/unknown after a dropped connection. Reuse `CloudCommandReceipt` semantics.

### B5. Typed failures and one schema
- Typed `turn_failed{code}`; derive the command routing tables (`plane.rs`) and the worker's string dispatch from the pa-types definitions so there is one source of truth.

Not in scope: a Connect/HTTP+protobuf front end (only when phone or browser clients matter); rebuilding around bots/conversations (breaks fork, rewind and branches; a "named bot with one ongoing chat" is a teammate plus a pointer to its main session).

## How each phase is verified
- Unit tests in the touched crates; `cargo fmt --check`, `cargo clippy -D warnings` on touched crates; a workspace check.
- e2e in a sandbox HOME under `env -i`, with a sandbox daemon on its own socket; never against the real HOME.
- A1, A3, A6: replay the mined corpus (the miner's scripts in the session scratchpad) through the new parsers and check the counts: the edit refusal and E0308 must appear as distinct keys; no entry may claim unrelated fingerprints.
- B1-B4: kill and restart a worker mid-turn and reconnect the TUI: it must resume from its cursor with no duplicate and no gap; resend a prompt after a dropped connection: it must not run twice.

## Order of work
1. A1 (bookkeeping repair, with backup).
2. A2 (edit-after-formatter fix, cell pre-check, awaitable BashResult, guards section).
3. A3 (episodes and keys for every tool, inline hints).
4. B1 (durable cursor and resume) and B3 (partial reply on attach): the reconnect pain.
5. A4 + A5 (routing, companion skill, consolidation and promotion).
6. B4 (retry-safe prompts), B2 (one watch stream), B5.
7. A6 (measurement and report), once enough sessions have run on the new code.
Each step: commit, push to `fork/coleleavitt`, install, and a short report with what was measured.
