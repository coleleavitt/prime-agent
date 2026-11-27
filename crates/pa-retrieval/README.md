# pa-retrieval

Learning memory retrieval: the harness digest of a daemon session lists its editable entries in an order a flyrag
learning reranker picks for the turn, and the reranker learns from what the refinement history and the session
transcripts say about the memories it showed. On top of it, the brain (`docs/brain-design.md`): one searchable,
curated view over every memory store, for every session.

## Scope

- The retriever (`bm25`, `flyrag`, `signal`): a BM25 base retriever, the flyrag re-ranker (fly mushroom-body sparse
  codes, two opposing readout banks, bounded updates, lazy decay; the pinned `flyrag` and `kenyon` crates), and the
  extraction of `Helped`/`Misled` signals from refinement records.
- The reranker handle: one `FlyRagReranker` per agent dir and process behind a mutex, its rerank hook for the
  digest, and its persisted state. A fresh handle that loads no state is seeded from the memory entries in
  `harness_state.json`, and the one-shot `targetsFingerprints` backfill runs (sentinel-gated).
- The tick, run at every agent stop on its own thread (one at a time): the feedback tap (new records of
  `refinement_history.jsonl` and `local_refinement_history.jsonl`), the user- and self-correction taps (the newest
  session transcript and `digest_memories.jsonl`), the refinement feed (`refine_feed`: the newest top-level
session's new user corrections, with the tool call each corrected and the fix, queued for the next refinement through
`pa_core::refinement::corrections`; at most 5 per pass; `PRIME_AGENT_REFINE_CORRECTIONS=0` turns it off; self
corrections are not queued, since the self-correction tap reads `toolCall`-role rows that transcripts do not have),
the memory upserts and removals of new records with their
  admission-time novelty, periodic compaction, and the save.
- The brain (`src/brain/`):
  - the corpus: the records of the memory database (`pa-memory`, `<agent dir>/memory/memory.db`), which holds every
    source the brain searches: global and session-local harness memories, auto-memory files (`file`), personal
    memory files (`personal`), Claude Code's memory files (`claude-code`), user-scope agent memory (`agent`),
    CortexKit magic-context's active rows (`magic-context`) and the folded history of each session (`compartment`).
    The brain reads the database only; `pa-memory` syncs the origin files into it. The corpus reloads when the
    database's generation moves. The `MEMORY` index rows of the file, personal, Claude Code and agent sources are skipped, so an index is never a search hit;
  - project identity as magic-context's `git:<smallest root commit>`, a session's project from its transcript
    header's `cwd`;
  - search: BM25 over the corpus, source and current-project boosts, flyrag's learned term (read without an offer),
    pins; excluded memories never surface, superseded ones only on request;
  - supersession: recorded (`brain.supersede`), declared (`metadata.supersededBy`), a `<stem>_part_<N>` series
    keeps its highest part, identical normalized content keeps the newest copy; each newly superseded harness
    memory gets one detached `Misled` (at the tick);
  - controls and synthesized summaries live in the memory database: pins, excludes and supersessions are rows of its
    `controls` table, and the summaries are the kv value `brain.synthesis`. A one-time import (kv mark
    `imported.brain_state`) copies the old `memoryControls` / `memorySynthesis` keys of the global `harness_state.json`;
    the file is never written by the brain after that;
  - synthesis: a side-model consolidation of a scope's memories into at most 20 one-line bullets (guarded against
    credential-shaped lines), on `brain.synthesize` and automatically at agent stop when a scope's summary is at
    least 24 h old and 5 of its sessions started since (top-level daemon sessions, lock file, stops after 3
    consecutive failures; `PRIME_AGENT_BRAIN_AUTO_SYNTHESIZE=0` turns it off).
- The session feature `RetrievalFeature`: the rerank hook and tick for daemon-worker sessions; the brain's host
  requests, skill and digest hook for every session.

## Non-goals

- No digest rendering: `pa-core` renders the digest and applies the hooks; without them the digest is native.
- Daemonless (print-mode) sessions keep the native order, run no tick and no automatic synthesis; they still get
  the brain's requests and digest hook.
- No writes to remembered facts: harness entries keep RAVO as their one writer, personal and project memory the model (`rlm.memory`, database rows since phase 2), magic-context its own process. The brain writes only its own state (pins, excludes, supersessions and summaries) to the memory database.
- No CLI command, slash command, TUI surface, or settings key.
- No cross-process locking of the reranker's persisted state: two processes on one agent dir each save their own
  (atomic rename, last writer wins). The brain's own writes go through the memory database (its busy timeout; a
  read-modify-write of the controls is not one transaction across processes).

## Seams

- `pa_core::features::SessionFeature::harness_rerank_hook`: the agent dir's shared reranker as the session's
  `HarnessRerankHook`, for a session whose `SessionFeatureContext::daemonless` is false.
- `SessionFeature::harness_prompt_hook`: the brain's pins (lead rank), withheld excluded and superseded memories, and
  the synthesized summaries of this project and of all projects as sections. Empty brain state: byte-identical
  digest.
- `SessionFeature::register_host_handlers`: `brain.search`, `brain.get`, `brain.pin`, `brain.unpin`, `brain.exclude`,
  `brain.include`, `brain.supersede`, `brain.summary`, `brain.synthesize`, `brain.status`.
- `SessionFeature::bundled_skills`: the `brain` skill (`skills/.features/brain`).
- `SessionFeature::on_agent_stop`: the demotion of newly superseded memories, the tick, the automatic synthesis.
- `pa-cli` installs `RetrievalFeature` behind the Cargo feature `retrieval` (on by default; it requires `ledger`).

## Public API

`RetrievalFeature` (`new`, the `SessionFeature` implementation); the retriever: `Reranker`, `FlyRagReranker`
(including `learned_prior`), `BasicReranker`, `Bm25Index`, `Signal`, `extract_signals`, `Candidate`, `OfferId`,
`Outcome`, `Query`, `Ranked`, `RerankResult`, `Result`, `RetrievalError`, and the `bm25`, `flyrag`, `signal` modules;
`feed_refinement(agent_dir)` (the tick's refinement feed, one pass). The handle, taps, seed, backfill, tick and brain are private.

## Dependencies

`pa-core` (the session-feature seam, harness types, side model, auto-memory paths), `pa-ledger` (its prerequisite:
the silent-failure classifier the self-correction tap reads, the harness-state file name, its timestamp format),
`pa-memory` (the memory database every brain read and control write goes through; it owns the sources, `rusqlite`
and the magic-context reader), and `tokio`
(the blocking pool for the brain's requests, the automatic synthesis task).

## Configuration

- The sources and their overrides (`PRIME_AGENT_MEMORY_DB`, `PRIME_AGENT_BRAIN_MAGIC_CONTEXT_DB`) are `pa-memory`'s;
  see its README.
- `PRIME_AGENT_BRAIN_AUTO_SYNTHESIZE=0`: no automatic synthesis. Synthesis uses `auxiliaryModel` when set, else the
  session's model, and bills the session (`SideBill` source `brain`).

## Files owned

Under `<agentDir>/harness/`: `retrieval_state.json` (the reranker), `retrieval_novelty.jsonl` (one row per memory
create/update the tick saw), the cursors `retrieval_memory_sync.cursor`, `retrieval_memory_sync_local.cursor`,
`feedback_tap.cursor`, `feedback_tap_local.cursor`, `user_correction_tap.cursor`, `self_correction_tap.cursor`,
`refine_feed_cursors.json` (one byte offset per transcript), the
backfill sentinel `targets_fingerprints_backfill.done`, `brain_demoted.json` (memory ids already demoted as
superseded) and the run marker `brain_synthesis.lock`; the backfill also adds `targetsFingerprints` to memory entries
of `harness_state.json`. The brain's pins, excludes, supersessions and summaries are in `<agent dir>/memory/memory.db`
(`pa-memory`); the old `memoryControls` / `memorySynthesis` keys of `harness_state.json` are read once (the import) and
left in place. The brain reads, never writes, the refinement histories, `digest_memories.jsonl` (both written by
`pa-core`), the session transcripts, and the sources through the database.

## Telemetry

None yet: the feature has no adoption event.
