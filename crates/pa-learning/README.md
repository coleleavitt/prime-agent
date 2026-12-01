# pa-learning

The continual-learning gate (fork feature crate, `docs/fork-feature-crates.md`): the learning index rolls the
structured log up into sealed days keyed by failure fingerprint, `prime-agent learning` measures whether the
fingerprints refinements claimed to address got rarer than the rest, and the Engineer Trajectory Index (ETI) labels
each fingerprint's course over ISO-week windows and feeds the stable residue back into the harness digest and the
recurrence reminders.

Behavioural spec: the TS product's `packages/coding-agent/src/core/learning-index.ts`, `src/cli/learning-command.ts`,
`src/cli/learning-chart.ts`, `src/core/distill/trajectory-index.ts`, the trajectory half of `agent-session.ts`
(`_harnessTrajectoryBias`, `_trajectoryInternalizedReminders`) and of `formatHarnessStateForPrompt`,
on `perf/session-catalog-resume` (key commits `5fdd7f6dc`, `24bf91607`, `4c99bf8c2`).

## Scope

- **Learning index**: the retained log generations (`agent.jsonl.old.<n>.gz`, `.old`, live; gzip bounded at 64 MiB)
  rolled up per UTC day: per key `count`, `p50Ms`/`p95Ms` (20 000 samples, then `sampled`), the normalized error
  text; `agent.turn` span ends are the turns; a `refinement.committed` line that claims at least one fingerprint is a
  commit. A span's key is its `failure.fingerprint` attribute (the ledger id), else
  `span:<sha256(name NUL status NUL message)[..16]>`. Sealing writes every complete day (the current UTC day stays
  open) once; days are re-read leniently (claimless commits of older files dropped).
- **Report**: the median commit is the pivot, its day excluded from both windows; per-fingerprint failure rates per
  1000 turns before and after, the treated (claimed) and control cohorts, the daily cohort series, and a one-sided
  Mann-Whitney U (midranks, tie correction, continuity correction, A&S erf with V8's `Math.exp`), withheld below the
  minimum cohort size (default 5), without exposure on a side, or without variance.
- **`prime-agent learning [--log <path>] [--index <dir>] [--min-n <n>] [--limit <n>] [--no-seal] [--no-chart]
  [--json]`**: seal, then print the table, the cohorts, the significance (or why it is withheld) and the ASCII chart;
  exit 0 with a p-value, 2 when withheld, 1 on a usage or read error.
- **ETI**: sealed days bucketed into observed ISO weeks (week-year, Monday start; the current week open), per window
  per failure fingerprint counts and the running ordinal; labels NEW (first seen in the newest window), DROPPED
  (recurred, then absent for the last `--gap` windows, unless a commit claimed it or the domain went inactive),
  PERSISTS (recurring in a strict majority of windows), all withheld below `--min-windows` (default 4); every label
  carries `confounds` (`task-mix`, plus `tool-surface` / `measurement-instrument` for backfill corpora, a mixed index,
  or a span crossing an observed-week gap); the appeared/retired rate (`null` across a gap); a security-class
  predicate (`auth|credential|secret|token|password|permission[- ]denied|unauthor`).
- **`prime-agent learning trajectory [--index <dir>] [--include-backfill] [--min-windows <n>] [--gap <m>] [--no-seal]
  [--limit <n>] [--json]`**: seal the index, compute and store the prime-only trajectory (in a `trajectory.seal` span:
  `windows`, `labelled`, `withheld`, `backfill`), print the table and the rate; `--include-backfill` folds the offline
  cross-tool day files (`learning backfill`) into the printed table only. Exit 2 when every prime
  label is withheld.
- **`prime-agent learning backfill [--corpus prime|claude|opencode]... [--out <dir>] [--prime-dir <dir>]
  [--claude-dir <dir>] [--opencode-store <dir>] [--home <dir>]`**: the offline cross-tool backfill generator (the
  TS-era `skills/trajectory-backfill/backfill.py`, byte-compatible output): walks the
  prime sessions, Claude Code projects and opencode storage read-only, never opening `auth.json` /
  `anthropic-auth-state.json`, buckets records by UTC day and writes one day file per (corpus, day) under
  `<agentDir>/learning/backfill/<corpus>/` with message counts and structural error-class tokens only (exception
  class names, `rustc`/`tsc` codes, well-known shell/git/npm failure strings; at most 8 per blob), each fingerprint
  `sha1(corpus \0 tool \0 token)[:16]`, `commits` always empty. With `--home`, every default root derives from it.
  Records that are not JSON objects are skipped (the script crashed on them).
- **Lever 1 (digest)**: entries joined to a labelled fingerprint through the state's `trustWindows` (and the ledger's
  `addressedByProposalIds`) rank stable gaps first, then new, then the unlabelled, then internalized ones (security
  classes never internalized); up to three confound-flagged stable-gap lines render under `engineer trajectory
  (confound-flagged; local signal, may reflect task-mix):`. Explicit ledger fingerprints only.
- **Lever 2 (reminders)**: a DROPPED fingerprint queues no recurrence refine, unless it is a security class or recurs
  live in the session's own ledger. Kill switch for both levers: `PRIME_AGENT_TRAJECTORY_INDEX=0|off|false|no`.

- **The self-repair loop** (`issues`, plan parts A4 and C of `docs/plan-error-learning-and-protocol.md`, fork-only):
  - *Classifier* (`classify`): the kernel's own refusals and read checks (`kernel:edit-*`, `kernel:refused:*`,
    `kernel:rule:*`) and misused runtime APIs (`kernel:api:*`) are "harness at fault"; a programming error raised inside
    the runtime (`kernel:raised:*`) and a panic in a prime-agent crate (`panic:pa-*`) are "fixable in code". Every other
    key (`pa-ledger`'s compiler, lint, format, git, shell and CLI keys) is a lesson, never an issue.
  - *Consolidation pass* (`consolidate`, run by `learning issues`): every project's `pa-ledger` episode store, grouped
    by key across sessions (a fixer's own worktree excluded); a classified key met in 2 or more sessions opens one
    issue (`id` = the first 8 hex digits of the key's SHA-256); a key with an issue only attaches its new sessions and
    evidence (at most 10, an episode's evidence with its fix preferred).
  - *Outer loop* (same pass, for a merged or closed issue): every session record that ran the issue's command kind on
    a build with a git commit is asked `git merge-base --is-ancestor <fix> <build>` in the fix's repository; builds
    without the fix give the before-rate, builds with it count clean sessions; 3 clean sessions close the issue, the
    key on such a build reopens it with that session as evidence.
  - *Fixer* (`fix_issue`, `learning fix`): one at a time; the worktree comes from `wt switch --create fix-<id> --base
    <base> --path <repo>.fix-<id> --no-cd` (`fix-<id>-<n>` for a later attempt), the cargo target directory is the
    fix's own (`~/.cargo-targets/prime-agent-fix-<id>`), and the session is `pa_core::routines::run` (the routines'
    headless `-p --no-session` run, 30 minutes at most) as the `prime-agent-fixer` teammate
    (`issues/fixer.md`, saved to `<agentDir>/agents/` through `pa_core::definitions::save` when missing). Its prompt
    carries the key, the evidence, the rules from rejected fixes and the earlier attempts.
  - *Verifier* (`verify_fix`): the commits since the base; each test the first commit adds (at most 3) runs there and
    at the tip: at least one must fail there (the reproduction; the others may guard behavior that must not change)
    and every one must pass at the tip, at least one test run: a Rust `#[test]` (`cargo test -p <package> -- <name>`)
    or a `def test_` in a Python test file (`uv run --project prime-agent-runtime python <file> -k <name>`); no assertion line (Rust or Python) removed
    unless it moved; a clean worktree; then `cargo fmt --check`, `cargo clippy --no-deps --all-targets -- -D warnings`
    and `cargo test` on every changed package, and `uv run --project prime-agent-runtime ruff check <files>` on the
    changed runtime and skill Python. Every command runs with the fix's `CARGO_TARGET_DIR`, `UV_PROJECT_ENVIRONMENT`
    beside it (no `.venv` in the worktree) and the repository's `clippy.toml`. The issue goes to `review` when the
    fixer committed, else back to `open`, or `escalated` after 2 failed or rejected fixes.
  - *Review* (`accept_issue`, `reject_issue`): accept needs a passed verification and a fast-forward of the base (a
    `merge --ff-only` in the worktree that has the base checked out, else a compare-and-swap `update-ref`), records
    the merge and prints the install command; nothing is installed. Reject needs a reason; every later fixer's prompt
    lists the reasons as rules.
- **Lessons** (`lessons`, plan parts A4 and A5, fork-only): the keys that are not the harness's fault, written to one
  place each by `prime-agent learning lessons [--json]` (also run before `prime-agent inbox` lists proposals):
  - *Evidence*: only a fixed episode counts (`pa-ledger` makes one only when a later run of the same kind came back
    without the key), grouped by key across every project (a fixer's worktree excluded, a transient failure excluded:
    a fix that was the same command run again, or an error naming the network, a timeout or a rate limit). Sessions
    are counted, not occurrences; a worktree shares its repository's project.
  - *Routing* (`lessons::destination`, a table in `lessons/route.rs`): a project or crate fact (rustc `E0432` `E0433`
    `E0412` `E0425` `E0599` `E0609` `E0560` `E0603` `E0616` `E0624` `E0061`, git unknown revision or pathspec) goes to
    that project's memory once 2 sessions of that one project fixed it; a CLI's unknown option or subcommand goes there
    too, else (2 sessions in different projects) becomes a draft bash rule; a language habit (a clippy lint, any other
    rustc code) goes to the companion skill once 2 sessions fixed it; everything else (rustfmt, test failures, panics,
    missing programs, push and merge failures, the kernel's own refusals) is nothing.
  - *Project memory*: `project_error_lessons.md` in the project's memory directory with a `MEMORY.md` line, one
    trigger -> action fact per key with a provenance line (key, sessions, last seen), 30 facts at most. It is written
    for prime-agent through the memory crate (`MemoryDb::tree_write` on the project scope after the project's files are
    imported; plain files in a build without `memory`) and for Claude Code as a file in
    `<claude memory root>/projects/<slug>/memory` (when its `projects` directory exists), which prime-agent mirrors
    back. A repeat replaces the key's fact in place.
  - *Companion skill*: `<agent dir>/skills/rust-lessons/SKILL.md`, `created_by: agent`, saved through
    `definitions::save`. One line per key, ranked by sessions in the last 60 days, at most 25 (a new key pushes the
    lowest line out; a habit seen in two crates is one key). A key the `rust` skill (`<agent dir>/skills/rust` or
    `~/.claude/skills/rust`: `SKILL.md` and `references/`) already names (the lint or the error code as a word) is not
    written, and a line the skill comes to name is removed. The skill's description tells the model to load it whenever
    it loads `rust`; there is no `extends:` mechanism.
  - *Proposals*: at most one per skill every 30 days, holding the habits with 3 or more sessions that the skill does
    not name and no earlier proposal held, 10 lines at most, inserted at the end of the `Anti-slop quick pass` section
    (else a heading about slop, lints or clippy) of the user's own `SKILL.md` as a `definitions::proposals` entry (the
    section's text is the only change). It lands in `prime-agent proposals` and the inbox; `learning/lessons.json`
    remembers when and which keys.
  - *Draft rule*: `lesson-<program>-<option>`, a bash rule from the failing command (`bad`) and the command that then
    ran clean (`good`), stored through `pa_rules::add_draft_rule`, so the rule store's self-test refuses an ambiguous
    one.
  - Every line is scanned (`definitions::scan`) before it is written; one with a secret is dropped. Running the pass
    again changes nothing.
- **`prime-agent learning issues [--all] [--json] | show <id> [--json] | fix <id> [--repo <dir>] [--base <branch>]
  [--worktree <dir>] [--target-dir <dir>] [--model <id>] [--thinking <level>] [--force] | accept <id> | reject <id>
  --reason <text> | lessons [--json]`**: `pa-cli` dispatches them from `main_impl` (`issues::command::run_issue_command`);
  the inbox lists open, escalated and waiting-for-review issues (`issues::command::awaiting_user`) and first runs the
  lessons pass, so a proposal it makes is listed with the others.

## Non-goals

- In-session Dream (phase 4, `pa-dream`), trust windows themselves (opening, settling; `pa-ravo`'s next phase): the
  join reads `trustWindows` wherever a producer stored them.
- The resolution of the known double count (an in-cell traceback counted on `kernel.cell` and on the enclosing
  `tool.execute`), deliberately left as in TS.

## Seams

- `pa_core::features::SessionFeature::harness_prompt_hook` (installed by `pa-cli` behind `feature = "learning"`):
  `TrajectoryPromptHook` answers the digest's `HarnessPromptAdjustment` (entry ranks, the trajectory section) from
  the sealed store, per render, through a `(mtime, size)` stat cache: no span, no day scan, no network.
- `pa_ravo::RecurrenceFilter` (`LearningFeature::recurrence_filter`, attached by `pa-cli` with
  `RavoFeature::attach_recurrence_filter`): Lever 2.
- `pa-cli`'s command registry: `learning` / `learning trajectory` dispatch into `command::run_learning_command`.
- The structured log `pa-trace` writes (`pa_trace::retained_log_files` / `read_log_text`): `span_end` records,
  `failure.fingerprint` span attributes stamped by `pa-ledger`, and `pa-ravo`'s `refinement.committed` events.

## Files owned

Byte-compatible with the TS product:

- `<agentDir>/learning/days/<YYYY-MM-DD>.json`: one sealed day, `JSON.stringify(day, null, 2) + "\n"`, temp file +
  rename, `0600` in a `0700` directory.
- `<agentDir>/learning/trajectory.json`: the prime-only, newest-52-windows trajectory, temp file + fsync + rename under
  the `proper-lockfile` lock `trajectory.json.lock` (40 attempts 5 ms apart, 10 s stale), `0600`; validated on read
  (version 1, at most 8 MiB, every label with a known kind and non-empty confounds), else treated as absent.
- `<agentDir>/learning/.gitignore` (`trajectory.json`, `backfill/` appended when missing).
- `<agentDir>/learning/backfill/<corpus>/<YYYY-MM-DD>.json`: written by `learning backfill` (temp file + rename,
  `0600` in `0700` directories), read by `learning trajectory --include-backfill`.

Fork-only:

- `<agentDir>/learning/issues/<id>.json`: one issue per key (`version`, `id`, `key`, `kind`, `class`, `classReason`,
  `status`, `openedAt`, `updatedAt`, `sessions`, `occurrences`, `evidence`, `attempts` with their `verification`,
  `reviews`, `merged`, `outcome`, `log`), pretty JSON, temp file + fsync + rename, `0600` in a `0700` directory.
- `<agentDir>/agents/prime-agent-fixer.md`, written once when missing (the user's edits stay).
- `<agentDir>/learning/lessons.json`: when the user's skill last got a proposal and the keys every proposal held.

The lessons pass also writes where its lessons go: `<agentDir>/skills/rust-lessons/SKILL.md`, a project's
`project_error_lessons.md` and `MEMORY.md` (the memory database's project tree, or the auto-memory directory; and
Claude Code's `<memory root>/projects/<slug>/memory`), `<agentDir>/rules/lesson-*.yaml` (drafts) and
`<agentDir>/definition-proposals/`.

Known, deliberate differences: `refinement.committed` lines are read in the TS shape (`proposalId`, `addressed`
array) and in the shape `pa-ravo` records through `tracing` (`proposal_id`, `addressed` joined with commas).
`localeCompare` is ICU's root order for printable ASCII (the identifiers sorted here). A store temp file's 4-byte
suffix is derived from the clock and thread instead of `randomBytes` (the lock serializes writers). I/O error texts
are Rust's. As in TS, the digest renders the merged harness state, which carries no `trustWindows`, so Lever 1's entry
ranking only fires for a state that stores them; the stable-gap lines always render.

## Telemetry

`learning_report` (schema v4, emitted by `pa-cli` per parsed invocation): `subcommand` (`report` | `trajectory` |
`backfill` | `issues` | `show` | `fix` | `accept` | `reject` | `lessons`), `outcome` (`reported` | `withheld` | `failed`), `days` (sealed days read; day files written for
`backfill`), `sealed` (days this run sealed), `backfill`,
`duration_ms`. Never a fingerprint, a path, a rate or a p-value.

## Public API

`LearningFeature` (`recurrence_filter`); `issues` (`Issue` and its parts, `classify`, `issue_id`, `list_issues`,
`find_issue`, `save_issue`, `rejection_rules`, `consolidate`, `Ancestry`, `GitAncestry`, `fix_issue`, `FixOptions`,
`FixerHost`, `WorktreeFixerHost`, `FixerRun`, `FixerOutcome`, `ensure_fixer_teammate`, `fixer_prompt`, `verify_fix`,
`Verification`, `accept_issue`, `reject_issue`, and `issues::command`); `lessons` (`consolidate_lessons`, `LessonEnv`,
`LessonReport`, `ProjectMemory`, `Destination`, `Spread`, `destination`, and `lessons::command::run_lessons`); `backfill` (`run_backfill`, `parse_backfill_args`, `BackfillOptions`,
`Corpus`, `error_tokens`, `parse_iso_ms`, `synthetic_fingerprint`, `BACKFILL_USAGE`); `command` (`run_learning_command`, `LearningCommandIo`,
`LearningCommandOutcome`, `LearningRunReport`, `LearningSubcommand`, `LearningOutcome`, the help constants,
`format_learning_report`, `format_significance`, `learning_chart_lines`, `build_trajectory_report`,
`format_trajectory_report`); the index (`roll_up_learning_days`, `seal_learning_days`, `read_learning_index`,
`write_learning_day`, `normalize_day`, `span_fingerprint_key`, `LearningDay`, `FingerprintDayStats`,
`RefinementCommit`); the report (`build_learning_report`, `mann_whitney_one_sided`, `normal_cdf`, `LearningReport`);
the chart (`render_ascii_chart`); the trajectory (`seal_trajectory_windows`, `iso_week`, `matches_security_class`,
`trajectory_index_enabled`, `TrajectoryStoreFile`, `read_trajectory_index`, `write_trajectory_index`,
`read_backfill_days`, the path helpers); the levers (`trajectory_prompt_adjustment`, `trajectory_class_for_entries`,
`format_trajectory_lines`, `trajectory_internalized_fingerprints`, `TrajectoryPromptHook`, `InternalizedReminders`).
