# Prime Agent (fork) — Claude Instructions

## Mission

Prime Agent is a self-improving RLM harness: a coding agent whose model-facing surface is a **persistent Python
kernel** rather than a fixed tool menu, and whose sessions **outlive the client** behind a supervisor daemon. Upstream
(`PrimeIntellect-ai/prime-agent`, branch `main`) ported the product from TypeScript to Rust (`crates/pa-*`, PR #2524);
this fork tracks that port and carries its own kernel-runtime and skill work on top.

Preserve these properties:

- **The kernel is the tool surface.** The model writes Python; `bash()`, edits, skills, MCP and child agents are
  library calls inside `prime-agent-runtime` (`rlm`), with REPL state surviving the session. Do not flatten this into
  plain tool calls. The model-visible surface is pinned in `AGENTS.md` → "Surface contract".
- **The client does not own execution.** The supervisor daemon routes to one worker process per session; closing the
  TUI never stops an agent. Anything that couples a session's life to a client connection is a bug.
- **Existing installs keep working.** The TS product is no longer the spec (upstream #3870 dropped the parity-diff
  merge gate and the TS comparison tests); on-disk formats, settings keys and wire identifiers stay stable for existing
  installs, settings and clients (`AGENTS.md` → Branding).

## Authority

`AGENTS.md` is upstream's development-rules document and is **authoritative**: crate ownership and dependency
direction, style, tests, lint discipline, performance (no network on the paint path), merge gates, telemetry, branding,
surface contract. Do not restate or contradict it here. Each crate's `README.md` states its scope, non-goals and public
API. Precedence when they disagree: explicit user instruction → `AGENTS.md` → this file → `.claude/rules/`.

## Architecture First

**Crates** (dependency direction and ownership: the table in `AGENTS.md` → Crates): `pa-types` (shared vocabulary) ·
`pa-telemetry` · `pa-agent` (turn loop, queues) · `pa-ai` (providers) · `pa-models` (catalog) · `pa-sandbox` ·
`pa-core` (session engine, tools, skills, kernel manager, settings) · `pa-daemon` (supervisor, workers, wire) ·
`pa-tui` (wire client only, never links the engine) · `pa-cli` (`prime-agent`, composition root, no logic).

**Process boundaries** — know which one you are in before asserting where code runs:

| process | code | notes |
|---|---|---|
| client / TUI | `pa-cli` + `pa-tui` | speaks the daemon wire (`pa-types::daemon`, protocol 7) |
| supervisor | `pa-daemon::supervisor` | owns the socket lease, routing, roster, worker lifecycle; optional TCP listener (#3203) |
| session worker | `pa-daemon::worker` + `pa-core::session_engine` | one per active session; journals to `~/.prime/agent/sessions` |
| Python kernel | `prime-agent-runtime/src/rlm/repl.py` | JSONL protocol **6** with `pa-core::kernel` (`REPL_PROTOCOL_VERSION`) |

**Other trees:** `prime-agent-runtime/` (the `rlm` package the kernel imports), `skills/` (bundled skills, e.g.
`computer-use`, `factory`, `system-router`; both are embedded in the binary by `pa-core/build.rs` and extracted to
`~/.prime/agent/runtime/<hash>/` when no packaged sidecar exists — the live checkout is never read at run time), `install-rust.sh` (installer; its platform map is pinned by
`crates/pa-cli/tests/installer_platform_map.rs`), `docs/` (design docs for the Rust port and the fork's feature
crates; dated TS-era verification records, `docs/evidence/` and `docs/reviews/` are kept as history).

**Fork features live in removable crates** (`docs/fork-feature-crates.md`): one `pa-<feature>` crate each, wired
only in `pa-cli` behind a Cargo feature; no native crate depends on one, so `pa-cli --no-default-features` builds the
native product (check with `cargo tree -p pa-core -e normal`, and `pa-daemon`, `pa-ai`).

**Extension points, outermost first:** a skill (`skills/<name>/`, Python, no Rust change) → an `rlm` runtime function
backed by a host request → a session-engine hook → core surgery.

**Protocol surfaces are two-sided contracts:** the kernel JSONL frames (`pa-core/src/kernel/protocol.rs` ⇄
`repl.py`, documented in `prime-agent-runtime/src/rlm/repl.md`), the daemon wire (`pa-types::daemon`), and host
request types. The runtime-ready probe (`kernel/bootstrap/venv/probe.rs`, `RUNTIME_READY_CHECK`) asserts the runtime's
callable surface; a unit test pins its protocol number to `REPL_PROTOCOL_VERSION`. Change both sides together.

## What this fork adds on top of upstream

- Kernel protocol 4: the runtime's `host_cancel` and `trace` events (the host parses them; `trace` is logged at debug).
  Protocol 5: the runtime needs a host that serves `bash.*` and `computer_use.*`; the handshake refuses a skewed pair.
  Protocol 6: the out-of-band `detach` request (send-now moves the running cell to the background; `cell.completed`
  reports its end).
- Runtime: kernel span tracing, workflow v1, bash activity rows (`bashCommands`, `bash.consumed`), the fd-2 stderr
  tee, the pidfd owner watchdog with a raw-syscall fallback.
- One memory database (`pa-memory`, feature `memory`; `docs/memory-db-design.md`): `<agent dir>/memory/memory.db` is
  the store for every remembered fact. Phase 2 makes it the only store wherever prime-agent is the writer: personal
  memory, project auto memory (`rlm.memory` scope `project`, rows `file:<slug>/<stem>` and the `MEMORY` index row),
  harness and context-manager state (`documents`), and the brain's pins, excludes, supersessions and summaries
  (`controls` and kv). Claude Code's memory directories, typed agents' memory and magic-context stay mirrors (`owner =
  'mirror'`, copied in by `ingest::sync` when the origin's stamp changes), because other programs write them. Readers
  (search, the digest hook, the prompt index) read the database; origin files are never deleted, and an existing
  install's files are imported once and left in place.
- Queued steers join the running turn at its next boundary (Claude Code's mid-turn delivery) instead of ending the
  run: `pa-core::session_engine::steering_fold` admits them like a busy-session steer (skill and template expansion,
  the features' prompt review), `pa-daemon::worker::steer_fold` takes the lane's plain user steers and settles their
  waiters with the run; session commands, image prompts, injected rows and a refused steer keep the stop-and-restart
  delivery.
- Background work follows Claude Code's model: host notices on the steering lane (`[bash-done]` with the output's
  tail, watch events, `rlm.monitor` line batches, a moved cell's `[cell-done]`, a feature's `feature_notice`) join
  a running turn at its next boundary as their own rows (`steer_fold::FOLDABLE_NOTICE_TYPES`; the engine bridge
  persists and broadcasts them) or wake an idle session. `rlm.monitor` follows a command's output lines (pa-bash
  `bash.output` `sinceBytes`). Send-now (Ctrl+Enter) moves the running cell to the background (`detach`, protocol 6,
  daemon `detach_running_cell`) and interrupts only what cannot move. Factory runs notify on the follow-up lane
  (`task_notification` rows); the bundled `tasks` skill is the model's task list.
- Code search and edits (2026-11-15 corpus study, 49,066 grep/rg/sed commands and 99,148 python cells):
  pa-bash's `grep` guard refuses a grep/rg/ag/`git grep` whose every pattern is a definition or call site
  over project source (`allow_grep=True` / `PI_BASH_ALLOW_GREP=1`), its `sed` guard refuses `sed -i` on a
  project source file (`allow_sed=True` / `PI_BASH_ALLOW_SED=1`); one classifier, `pa_bash::search`, also
  drives pa-guards' after-cell reminders (subprocess greps, greps past the guard, `sed -i` on config, bundle
  greps, plain-Python source writes; a cell that looks up a definition by text, `src.find("fn x")` and kin,
  is refused before it runs, `# pa: allow-text-search`; `PRIME_AGENT_SOURCE_WRITES=edit-only` refuses the latter) and Claude Code's `PreToolUse`
  hook `prime-agent hook bash-guard` (Bash and Grep tools; `# allow-grep` / `# allow-sed`).
- Waiting follows Claude Code 2.1.316, extended (`bcd200082`) with a polling-loop check CC itself lacks:
  pa-bash's `sleep` guard refuses a script whose first command is `sleep N`, N >= 25, AND any `for`/`while`
  (not `until`) reachable at the top level whose body waits with `sleep` and would hold the turn open the
  same way — budget `iters * sleep_s >= 60s` with literal iters (`$(seq LO HI)`, `{LO..HI}`, word list),
  `sleep_s >= 10s` per iteration with unknown iters, or any sleep inside `while :` / `while true` /
  `while ((1))`. `until`, a backgrounded loop (`(while :; do ...; sleep 3; done) &`), and `sleep` run
  with `&` inside the body still pass (`allow_sleep=True` / `PI_BASH_ALLOW_SLEEP=1` bypass both rules).
  `bash(timeout=)` moves a command still running at the limit to the background (`BashResult.backgrounded`
  and `.handle`, the usual `[bash-done]` notice; `on_timeout="kill"` keeps the kill); `rlm.monitor` takes
  `url=` (a receive-only WebSocket client in `rlm/_websocket.py`, no dependency) and `persistent=True`.
  Adoption telemetry schema 7: `bash_sleep_refused`, `bash_timeout_backgrounded`, `monitor_started`
  (kernel `telemetry.emit` bridge).
- `pa-agent`: queued batches record their origin; an aborted run parks the **user's** steer/follow-up rows (next
  prompt or `continue` folds them) while host rows (terminal notices, injected rows) keep driving the session.
- The factory (`skills/factory`, `rlm.factory`) runs host-side: `pa-core::factory` owns the spec validator, the
  executor (one per session, a durable `factory-runs/<run id>.json` record per run, recovery that adopts the
  children still running after a host restart) and the `/factory` lane; the kernel's `rlm.factory` is a thin client.
- RLM children (Claude Code 2.1.322's agent lifecycle where it has one): the settle carries the final answer
  (`get_state` `includeSettlement`, one worker snapshot) and `subagent_tokens`/`tool_uses` (`RlmChildResult`,
  the notice's `<usage>`); a caller-picked `child_id` makes `rlm.run` idempotent (a known id is adopted, a known
  child whose worker the restart left dead refused as `child lost`, an unconfirmable one as `admission unknown`).
  The factory record and the `rlm.workflow` journal write the id before the spawn; a restarted parent, factory or
  resumed workflow adopts a surviving child (capped at 5, Claude Code's `restartResumes`), takes the interrupted
  path for a lost one (the factory pauses and re-runs it on resume; the workflow agent fails), and pauses for the
  user on an unknown admission. Token budgets are back as opt-in only: `rlm.workflow.run/start(token_budget=)`
  (or the script's `meta["token_budget"]`) stops new agents once the agents' tokens reach it, Claude Code's
  `budget.total`; a run without one has no budget, and the factory has none (goal budgets stay). A workflow
  past 25 agents or 1.5M tokens logs Claude Code's size warning.
- Prompt caching follows Claude Code 2.1.328 (`chunk-k90mh50x.js`):
  - **Origin.** Each request states what it is for (`pa_types::ai::RequestOrigin`: main thread, subagent or helper; the pa-core adapter infers main thread from a session id, and the daemon marks a child's turns as subagent).
  - **Lifetime.** pa-ai's `anthropic::cache_policy` picks the cache lifetime: an hour for a subscriber's (OAuth) main conversation unless the rate-limit headers report overage, five minutes otherwise. Overrides: `DISABLE_PROMPT_CACHING`, `FORCE_PROMPT_CACHING_5M`, `{PRIME_AGENT,CLAUDE_CODE}_[SUBAGENT_]PROMPT_CACHE_TTL`, the `promptCacheTtl`/`subagentPromptCacheTtl` settings, `PI_CACHE_RETENTION=long`, `ENABLE_PROMPT_CACHING_1H`. The OAuth body (`pa-anthropic-auth` `pi/convert.rs`) marks its breakpoints with the same lifetime unless the plugin's `/claude-cache` is on.
  - **Break diagnosis.** `anthropic::cache_watch` fingerprints each conversation request's wire body and logs `[PROMPT CACHE] break` with its causes when the cache read drops: system/tools/model/betas/params/lifetime changed, another account billed (`metadata.user_id`: the shared store moved the session to another login, whose organization has its own cache), messages rewritten (with the first changed index; a string user turn equals its one-text-block form, so the last turn's breakpoint wrap is no rewrite), else an expired lifetime or a server-side drop.
  - **Keepalive.** `pa-anthropic-auth` `cache_touch` implements Claude Code's server keepalive: the beta `cache-keepalive-2026-09-03` on an hour-cached main request; an `anthropic-cache-keepalive: active` answer arms `POST /v1/messages/cache_touch` every 30 s while the conversation saw a request within 60 min; a refused beta is re-sent without it. Switch: `PRIME_AGENT_CACHE_KEEPALIVE=0`.
- Claude Code 2.1.330 gates ported (`docs/claude-code-2.1.329-330-flags.md`, `docs/claude-code-worktrees.md`):
  managed worktrees carry an owner lock (`git worktree lock`, reason `prime-agent session <id> pid <pid> start
  <id>`; `pa_core::worktree::owner`), `remove` releases prime-agent's own lock and keeps a worktree another tool
  or person locked, and creating a child's worktree sweeps the repository's stale `agent-<8 hex>` worktrees in the
  background (`worktree::sweep`: older than 30 days, owner gone, no process inside per `/proc`, clean; every
  decision logged; `PRIME_AGENT_DISABLE_WORKTREE_SWEEP`, `PRIME_AGENT_WORKTREE_SWEEP_DAYS`). pa-bash's
  `root_delete` guard refuses `rm` of `/`, a system folder, `/home`, `/root` or the home folder itself, many
  entries directly inside one (`~/*`, 20+ paths) and `"$EMPTY/"` (`allow_root_delete=True` /
  `PI_BASH_ALLOW_ROOT_DELETE=1`; also in the Claude Code hook, `# allow-root-delete`). pa-permissions judges an
  edit where it lands: a deny rule matches the real path, and an edit approved without asking whose symlinked
  path lands outside that approval is refused with the real path. pa-web marks a cached page as a stored copy
  with its age.
- Spawn hardening: ETXTBSY-tolerant spawns (`platform::process::{status,spawn}_retrying_text_busy`) for the runtime
  probe, `uv`, and staged-update version probes; runtime-probe memo invalidation scoped to the failed interpreter.
- Resume follows Claude Code's picker: `--resume <selector>` / `/resume <selector>` resolve in `pa-cli`
  (`resume_selector`): a file, a saved id (exact, prefix or the 12-character display suffix), then a saved title
  (exact, case-insensitive, this directory first); several matches open the agents view searching for the selector,
  no match attaches a running session and that miss opens the same search. `-c` opens the newest saved session for
  the cwd directly (a fresh session when there is none); the bare `-r` picker scopes live and saved rows to the project. The catalog records each session's git branch (`gitBranch`: the newest `git_state`, else the
  header; `SESSION_ROW_VERSION` 2, sidecar 3); the agents view shows a Branch column, filters to this repository's
  branch (`Ctrl+B`), previews a session's conversation from its file tail (`Ctrl+V`), and searches the branch, the
  whole first message and the transcript corpus below the name/id/cwd tiers (`agents_view_search`). Directory
  comparisons go through `pa_types::platform::same_directory`.
- Ship and watch (`crates/pa-ship`, feature `ship`; Claude Code 2.1.330's local `/ship` and `/steward`,
  `docs/design-ship-and-watch.md`): the bundled `ship`/`steward` skills put a branch's pull request up, review it
  and watch it until it is merged or closed (`ship.*` host requests, `ship.wait` arming `/steward --tend N`, a
  `rlm.monitor` poller for early wakes). On every turn the user did not type
  (`pa_core::features::session_turn_origin`) a fence holds: plain `bash()` lines only, `gh`/`git` in forms listed
  per pull request (never a merge of it), no other forge CLI (`pa_bash::forge`), no never-edit files, pre-merge
  checks (a base merge only when `BASEREMOTE/BASE` is where GitHub's base is). An interrupt that cancels the
  check-in or a typed `/loop` ends the watch at once (`cron::tasks::ChainEnd` through
  `SessionFeature::on_wakeup_chain_end`); eight passes with no background comparison end it (`no_looks`). Python
  run in the kernel is not confined; the terms say so. Telemetry schema 11 (`ship_*`).
- Computer use runs host-side in `crates/pa-computer-use` behind the `computer_use.*` host requests: macOS (AX,
  `CGEvent`, objc2), X11 (#3246; `xdotool`/`xwininfo`/`maim`|`scrot`) and a **Wayland/niri** backend (niri IPC,
  AT-SPI over `zbus`/`atspi-proxies`, wlr virtual pointer/keyboard over `wayland-client`, `grim`), with the logind
  `LockedHint` lock probe for both Linux backends. `skills/computer-use` is a thin Python client (no pyobjc or
  PyGObject in the kernel).

Claude Code parity port (branch `cc-parity`; no kernel or daemon protocol bump; new daemon capabilities `rewind` and
`external_sessions`; adoption telemetry schema 6: `permissions_session`, `observer_session`, `advisor_ask`,
`lsp_session`, plus custom-command, vim and status-line counters; every new `rlm` function is in the ready probe):

- Context and instructions: the system prompt is byte-stable (static layers, packages, session role, appended
  prompt). Instruction files, skills inventory, MCP servers, environment (cwd, branch, platform, shell, OS, model,
  sandbox, scratchpad) and date ride the first turn as a hidden `session_context` row (`prompts::session_context`),
  later turns get `session_context_update` deltas (`session_engine::context_rows`). Per-turn `<system-reminder>` rows
  (`session_engine::reminders`, switchable via `reminders.*`): changed files (the kernel's additive `fileAccess` on
  `done`), the `tasks` nag, silent turns, elapsed time, `<total_tokens>`, re-reads. One instruction loader
  (`pa-core::resources::instructions`, `docs/instruction-files.md`): AGENTS.md/CLAUDE.md families root-to-cwd plus
  `.claude/CLAUDE.md`, `*.local.md`, `.prime/agent/rules`, `.claude/rules` (`~/.claude` only with
  `claudeCodeUserInstructions`), `@path` imports (depth 5), `paths:`-scoped rules; subdirectory files arrive as a
  hidden `nested_instructions` row once a cell touches them (`accessedPaths`, `session_engine::instruction_boundary`).
  Auto memory (`resources::auto_memory`, on by default for top-level sessions; `autoMemoryEnabled: false`,
  `PRIME_AGENT_DISABLE_AUTO_MEMORY`, `--no-context-files`): `<agent dir>/projects/<checkout>/memory/MEMORY.md`
  (200 lines / 25 KB), its directory name exactly Claude Code's; `/memory` lists both.
- Checkpoints and `/rewind` (on by default; `fileCheckpointingEnabled`, `PRIME_AGENT_DISABLE_FILE_CHECKPOINTING`): the
  `edit` skill reports each write (`file_history.before_write`/`after_write`, host-internal) and
  `pa-core::file_history` keeps prior bytes content-addressed under `<session artifacts>/file-history/`. A
  `bash()` command's changes are recorded too, from its edit diff's snapshot (`pa_bash::EditDiff::priors`,
  requested with `editDiffPriors`): a created file is deleted on rewind, one whose prior bytes were not kept is
  listed as `unrestorable` with the reason; commands without a diff (outside git, git tree operations, sandbox,
  the diff switched off) and plain Python writes are not tracked; a file changed outside the agent is skipped
  unless forced. Daemon
  `get_rewind_checkpoints`/`rewind` (`pa-daemon::rewind`) restore code, then the conversation via `navigate_tree`.
  TUI: `/rewind` (`/checkpoint`, `/undo`) and Esc Esc on an empty editor (`rewind_selector`); old daemons get `/tree`.
- Agents and messaging: a child that ends without replying, fails or is deleted reaches its parent as a
  `<task-notification>` on the steering lane; agent messages fold mid-turn. `rlm.send_message` / `rlm.list_agents`.
  Typed agent definitions (`.prime/agents`, `.claude/agents`; `pa-core::agents`) via `rlm.spawn(agent=...)`:
  instructions appended, model/effort defaults, `Bash`/`Agent`/`SendMessage` scope enforced by a host-request gate,
  persisted as an `agent_definition` entry; a definition's `memory: user|project|local` gives it a persistent
  `agent-memory/<agent>/` (`pa_core::agents::memory`). `isolation="worktree"` children use `pa_core::worktree`
  (removed with the child only when unchanged).
- Coordinator and brief modes (Claude Code's unreleased, both off;
  `pa-core::session_engine::{coordinator,brief_mode,modes}`): `experimental.coordinatorMode` /
  `PRIME_AGENT_COORDINATOR_MODE` appends CC's coordinator prompt and gates `bash.run`, `file.edit`, `web.*`, MCP,
  `computer_use.*` and worktree moves (unless `coordinatorExtraTools`); `experimental.briefMode` / `PRIME_AGENT_BRIEF`
  / `/brief` adds `rlm.send_user_message` (a displayed `user_message` row, "● Message" in the TUI) and collapses
  plain assistant text.
- Other flag-gated Claude Code behaviors under `experimental` (`pa-core::settings::experimental`, `PRIME_AGENT_*`
  overrides; side calls via `session_engine::side_model`). On: output-limit recovery (up to 3 hidden resume nudges;
  `PRIME_AGENT_OUTPUT_LIMIT_RECOVERY=0`). Off: `usageLimitWrapUp`, `goalEvaluator`, `modelProposedGoals`
  (`goal.propose`), `idleCompaction`, `autocompactOffer` (CC 2.1.310: a threshold compaction asks on the
  confirmation surface first — `session_engine::autocompact_offer`, `SessionEngine::offer_autocompaction`, daemon
  `run_auto_compaction`; a declined offer is suppressed until the context drops, a surfaceless session compacts
  silently, overflow never asks), and the feature crates `pa-observer` (`observer`: per-turn digests to a
  background observer, reports as notices) and `pa-advisor` (`advisorModel`: the `advisor` skill's `advisor.ask`).
- Web (`crates/pa-web`, feature `web`): `rlm.web_search` / `rlm.web_fetch` (`web.search` / `web.fetch`). Search via
  Anthropic's server-side `web_search_20250305` on the session's Anthropic login (through the generic
  `pa_ai::types::StreamOptions::on_event` seam), else Brave or Exa with a key (`web.*`, `BRAVE_API_KEY`,
  `EXA_API_KEY`). Fetch: GET to Markdown (`htmd`), https upgrade, private hosts refused, same-host redirects, 15-minute
  cache, untrusted-content fence, 100k-character windows; an optional `prompt` uses `web.fetchModel`.
- Permissions (`crates/pa-permissions`, feature `permissions`; inert without rules): CC's `permissions.allow/ask/deny`
  syntax and validator over `bash()` (compound commands part by part, paths against Edit/Read rules), `file.edit`,
  `web.*`, MCP and tool calls; deny > ask > mode > allow > read-only > fallback (unmatched runs unless
  `"fallback": "ask"`); modes default/acceptEdits/plan/bypassPermissions/dontAsk, shift+tab cycles via the
  `permissions` feature status; `/permissions`; always-allow answers (`features::confirm_offering`, `remember`)
  persist to `.prime/agent/settings.local.json`; untrusted projects contribute only deny/ask. Python run directly in
  the kernel is not gated.
- Worktrees and scratch: `pa_core::worktree` is the one helper (sessions, children, workflows) for
  `<repo>/.prime/worktrees/<name>` on `worktree-<name>` (base `origin/HEAD`, or HEAD with `worktree.baseRef: "head"`;
  `.worktreeinclude` copied; never destructive by default; pa-hooks WorktreeCreate/WorktreeRemove can replace git).
  `prime-agent -w, --worktree [name]`; `rlm.enter_worktree` / `rlm.exit_worktree` (pa-daemon `worktree_host`) move a
  running session like `/cwd`. Each session has a private `scratchpad/` and `tasks/` (`PRIME_AGENT_SCRATCHPAD`,
  `PRIME_AGENT_TASKS_DIR`); every `bash()` output is saved to `tasks/<job id>.output` (pruned to 200 files / 512 MiB).
- Workflows and review: `rlm.workflow` (`rlm/workflow_script.py`) runs CC's async Workflow scripts
  (`agent`/`pipeline`/`parallel`/`phase`/`log`/`args`, schema results with a repair retry) over `rlm.spawn`
  children, journaled under `<session>/workflows/<wf id>/` for `resume_from`; `start()` backgrounds a run. Saved
  workflows resolve `<name>.py` from `.prime/workflows/`, `.claude/workflows/`, `<agent dir>/workflows/`,
  `~/.claude/workflows/` (`/workflows`). The bundled `code-review` skill (`/code-review`, `/review`) and
  `workflow-authoring`. `session_engine::ultracode`: the `ultracode` keyword reminder
  (`workflowKeywordTriggerEnabled`) and the standing `/ultracode` mode.
- Small surfaces: `.claude/commands` custom commands as prompt templates (CC argument rules, `` !`cmd` `` blocks
  through the `bash()` guards, `disableSkillShellExecution`); output styles (`outputStyle`, `/output-style`); the
  TUI's `statusLine` off the paint path; vim mode (`editorMode`, `/vim`, `pa-tui/src/editor/vim.rs`); additional
  directories (`--add-dir`, `/add-dir`, `permissions.additionalDirectories`) as one persisted session list.
- Scheduling: `rlm.cron.create/list/delete`, `rlm.schedule_wakeup`, `/loop [interval] <prompt>|stop`.
  `pa_core::cron::tasks` is a pure task book (local-time five-field cron, CC's jitter, 7-day expiry, wakeups clamped
  to [60, 3600]); durable tasks in the session artifacts' `scheduled_tasks.json`. pa-daemon's `session_tasks` fires
  them only while idle, as `scheduled_task_fire` rows on the follow-up lane; pending tasks keep the worker resident.
  `PRIME_AGENT_DISABLE_CRON`, `PRIME_AGENT_LOOP_PERSISTENT`, `PRIME_AGENT_LOOP_KEEPALIVE=0`.
- Claude Code settings, opt-in (`claudeCodeSettings: true` in user settings): `pa_core::settings::claude_code` is the
  one reader of CC's managed, `.claude/settings{,.local}.json` and `~/.claude/settings.json` (CC precedence; project
  files only when trusted, `GatedItem::ClaudeSettings`). pa-permissions, pa-hooks (source-labelled hooks,
  `disableAllHooks`, `allowManagedHooksOnly`) and the `.mcp.json` approvals read through it; `SettingsManager` layers
  `statusLine`, `outputStyle`, `model`, `cleanupPeriodDays`, `additionalDirectories` and `env` (to kernel and hooks;
  harness variables win) under the agent's own settings.
- Claude Code skills (`pa-core::skills::claude_skills`): `.claude/skills/<name>/SKILL.md` cwd-to-repo-root
  (trust-gated) and additional directories; `~/.claude/skills` only with `claudeCodeUserSkills`. Instruction-only, a
  prime-agent skill of the same name wins; `/<name>` or `/skill:<name>`; `rlm.load_skill(name, args)` (`skill.load`)
  returns CC's invocation text; touched subdirectories' skills arrive as a hidden `dynamic_skills` row.
- `.mcp.json` (`pa-core::mcp::declared`, `docs/mcp-json.md`): every `.mcp.json` root-to-cwd (nearest wins), plus
  `~/.claude.json` user/local servers when opted in; CC validation and `${VAR:-default}` expansion. The file is a
  workspace-trust gated project file (an untrusted repo's `.mcp.json` is ignored; editing it asks again), and each
  project server still needs approval (`enabledMcpjsonServers` and friends, `<agentDir>/mcp-project-choices.json`,
  the confirm panel). `/mcp` shows source and approval; `prime-agent mcp add/remove --scope project`, `mcp list`,
  `mcp reset-project-choices`.
- LSP (`crates/pa-lsp`, feature `lsp`; inert without servers): `lspServers` or a trusted `.lsp.json`
  (`workspace_trust::register_gated_project_file`); servers start on first use and stop with the session.
  `rlm.lsp.{definition, implementation, references, hover, document_symbols, workspace_symbols, call_hierarchy,
  diagnostics, servers}`; after a cell writes files (python_repl `fileWrites` host fact) new diagnostics arrive as a
  hidden `<new-diagnostics>` reminder (`lspDiagnosticsWaitMs`).
- Claude Code sessions (`crates/pa-cc-import`, feature `cc-import`): the agents view lists `~/.claude/projects`
  transcripts in a "Claude Code" section (daemon `list_external_sessions` / `import_external_session`, via the
  `pa_core::session::external_sessions` seam); opening one, or `--resume <cc uuid | title>`, converts it into a new
  session file (`importedFrom`; tool calls as text plus `claude_code_tool_result` rows, thinking dropped). The source
  transcript is never written; an unchanged session reuses its import.

## Current State

Branch `merge-rust-port`, pushed to the fork remote (`fork`, `coleleavitt/prime-agent`). Upstream `main` is merged
through `5f218f780` (#3591, past v0.10.1-beta.20; merges `ea2530012`, `8b83861ca` and `bd0564dec`, their resolution
decisions in the commit messages): the
Decision API revert (#3522) followed, `serde-saphyr` kept over upstream's `yaml_serde`, the `ipython` -> `python_repl`
rename (#3400) followed. Upstream merges go through a merge driver that formats base/ours/theirs in the fork's style
first, and `Cargo.lock` is rebuilt as the union of both locks pruned by cargo. Live handoff notes: `MEMORY.md`.

Branch `cc-parity` (local only, not pushed) holds the Claude Code parity port on top of `9a9ab23cb`: seventeen feature
branches merged in two rounds, with integration fixes in their own commits (one worktree helper, `.mcp.json` through
the `claude_code` reader and behind workspace trust, the hold-refusal classifier accepting `target/<triple>/<profile>`).

The fork's TS-only features are ported as removable feature crates (`docs/fork-feature-crates.md`): `pa-trace`,
`pa-recall`, `pa-toolforge`, `pa-dream` (standalone + in-session, `/dream`), `pa-workflow` (V1 host; the dormant V2
was deleted, tag `workflow-v2-dormant`), `pa-ledger`, `pa-ravo` (gate, referee, trust windows, `ravo.run`, `/ravo`), `pa-learning`,
`pa-memory` (the one memory database, `<agent dir>/memory/memory.db`, `docs/memory-db-design.md`), `pa-retrieval` (flyrag learning rerank of daemon sessions' harness digest, fed by a tick at every agent stop;
needs `pa-ledger`; plus the brain, `docs/brain-design.md`: the `brain` skill's `brain.*` requests search every
session's harness memories, every project's auto-memory files and CortexKit magic-context's DB, all read from the memory
database (`pa-memory` mirrors magic-context's DB read-only), with pins/excludes/supersession and synthesized per-project
summaries in the digest),
`pa-context` (magic-context's context features, `docs/context-manager-design.md`: `§N§` tags, `ctx.reduce` drops,
a historian folding old history into decaying compartments, `ctx.expand`; on the generic
`SessionFeature::request_context_hook` seam),
`pa-refusal` (the `contentFilter` request hooks for the `anthropic` provider),
`pa-session-index`, `pa-anthropic-auth` (the `anthropic` provider's OAuth from the shared
`~/.anthropic-accounts` store via the vendored anthropic-rs SDK). The Claude Code parity port added `pa-web`,
`pa-permissions`, `pa-observer`, `pa-advisor`, `pa-lsp` and `pa-cc-import` (all in pa-cli's default features;
observer and advisor stay inert until their `experimental` settings name a model). Mermaid rendering (the fork's lovely-mermaid 0.3.3 port and its wide-diagram policy, formerly `pa-mermaid`) is built into `pa-tui/src/mermaid/`, so the native build draws diagrams too. On-disk
formats are byte-compatible with the TS fork, proven by node-generated goldens in each crate's `tests/`. Static bug
rules for this repo's hazard classes: `.prime/rules/*.yaml`, run by `prime-agent rules check` (`pa-rules`,
`docs/rules-design.md`). Code structure (callers, callees, every path, def-use, references): the `codeflow` skill's
`codeflow.cfg` in the kernel; Claude Code reaches the same tool through `codeflow mcp` (user-scope MCP server
`codeflow`: `codeflow_cfg`, `codeflow_callers`, `codeflow_callees`) or the `codeflow` CLI, and the `bash-guard` hook
names them.

Fork-only (no TS counterpart; upstream removed its TypeScript extension API in #3189): `pa-hooks` (Claude
Code-compatible command hooks from the `hooks` settings key; the kernel's `bash()` is the `Bash` tool, `PostToolUse`
included) and `pa-plugins` (WebAssembly components on wasmtime, contract `wit/plugin.wit` 0.2.0: policy on tool calls
and kernel host requests, after-run notes, prompt context, status panels under the editor, model tools called through
the `wasm-plugins` skill, `/wasm` commands; Rust example `examples/plugins/command-guard`). Both plug into generic
`pa-core` seams (`features/`: `review_tool_call`, `review_host_request`, `after_host_request`, `prompt_context`,
`before_agent_stop`, `after_tool_batch`, `before`/`after_compaction`, `on_session_end`, `deliver_feature_notice`,
`register_gated_project_dir`). An `Ask` verdict goes to the user through `features::confirm`: the `confirmation`
feature status, the TUI's yes/no panel, and the `answer_feature_confirmation` daemon command (capability
`feature_confirmation`); print mode refuses. Contract in `docs/hooks-and-plugins.md`. An `rlm.spawn(agent="fork")`
child's `Ask` bubbles up (Claude Code's `permissionMode: "bubble"`, `docs/design-agent-fork.md` section 6): the engine
registers a confirmation route for a fork only (`features::route_confirmations`, `SessionEngineConfig::
confirmation_route`), and the question lands on the parent's `confirmation` status with `agent` naming the fork (the
TUI panel shows "<fork> asks:"); answering it on the parent settles the fork's call, and an always-allow answer is
saved by the fork's own `pa-permissions` state as for its own question. The resident in-process host routes in
process (`ask_confirmation` on the parent); a daemon fork's worker sends `ask_parent_confirmation` (capability
`parent_confirmation`) to its parent's worker, which names the fork from its own roster and refuses any other
session; an unreachable parent leaves the question to the fork's own surface. Plain children ask on their own. A fork starts in
its parent's permission mode at spawn (`ForkInheritance::permission_mode`, `features::
session_inherited_permission_mode`, `pa-permissions` `SessionState::inherit_parent_mode`), Claude Code's bubble mode
inheritance.

Open:
- Two in-process RLM hosts: the resident guest's `rlm_in_process::InProcessRlmHost` (children run through the
  engine's own run task, terminal notices through the parent's inbox) and the print runtime's
  `rlm_in_process::inline` host (children driven turn by turn through `headless::boundary`, notices steered into
  the parent's lane). They share model resolution and roster text but not the hosting; folding print onto the
  resident host changes print's notice and compaction behavior, so it needs its own change with e2e evidence.
- Computer use's Rust backends (`crates/pa-computer-use`) are tested over test doubles only (macOS compile-checked
  for aarch64-apple-darwin, never run); none has been live-tested yet. The removed Python Wayland backend was
  live-tested on niri 26.04 with a GTK 4 window; tiled windows lacked coordinate input and screenshots there (niri
  exposes positions only for floating windows), and the Rust Wayland backend refuses coordinate input on a tiled
  window for the same reason (`tiled_windows_refuse_coordinate_input_without_moving_focus`) unless niri is the
  computer-use fork (`WindowGeometry`/`CaptureWindow`/`WindowAt`, contract in the niri fork's `CONTRACT.md`).
- `cargo deny` reports RUSTSEC-2026-0370/0371/0372 (`zbus_names`, `zvariant`, `zvariant_derive` unmaintained, via
  `pa-computer-use`'s AT-SPI backend); `deny.toml` ignores them with a reason (the newest `atspi` 0.14 still needs
  zbus 5). Drop the ignores when `atspi` ships a zbus-6 release.
- The `attach-image` and `present-artifact` skill tests need Pillow (`PIL`), missing from the runtime venv.

## Working Rules

- **Git (shared worktree):** stage specific paths only (`git add -u -- <paths>` for tracked files — plain `git add`
  exits 1 on `crates/pa-core/src/kernel/bootstrap/venv/` because a global ignore matches `venv/`). Never `git add -A`,
  `git add .`, `git stash`, `git reset --hard`, `git checkout .`, `git clean -fd`, `--no-verify`, force pushes, or
  identity overrides (`AGENTS.md` → Repository).
- **Do not push or open PRs** unless asked; the upstream repo is the org's.
- Tests must be hermetic against this machine (see `.claude/rules/testing.md`): global git config, gitignore, TZ,
  `PI_OFFLINE`, backtrace env and the TS binary on PATH have all leaked into tests before. So has the real agent
  state: a spawned binary gets `pa_types::platform::test_isolation::TestState` (temp agent dir, account store, Claude
  config, test `HOME`), and the agent-dir/kernel-venv resolvers and binary startups refuse the passwd home's
  `~/.prime`, `~/.anthropic-accounts` and `~/.claude` in any test process (`PA_TEST_PROTECTED_HOME` adds a sentinel).
- Ask before removing functionality that looks intentional. No emoji in commits, code, or docs.

## Install and daemon

- There is one installed binary: `~/.cargo/bin/prime-agent` (release, ~515 MB). `~/.local/bin/prime-agent`
  is a **symbolic link** to it; both paths reach the same build. Claims that the two live on different
  branches (which this file's memory notes used to carry) were an inode-check artifact, not real state.
- Reinstall from this checkout: `cargo install --path . --locked --force` (the root `prime-agent` package; `--path crates/pa-cli` is the same build). It writes the
  release profile straight to `~/.cargo/bin/prime-agent`. Do not hand-install the debug binary
  (~1.2 GB); do not fall back to `install-rust.sh` unless you want the R2 release-channel payload
  (not this checkout). The atomic-rename recipe (`install -m 0755 SRC …new && mv -f`) is only needed
  when overwriting a binary the running daemon still holds (ETXTBSY), and `cargo install` already
  does that via its own atomic replace.
- **Worker- or daemon-side changes do not reach a live session until the daemon restarts.** The guards
  (pa-bash), host requests, session-engine hooks, auth state, prompt layers, feature crates — all of
  these ride in the worker or daemon process. A reinstall alone updates the on-disk binary; the
  running supervisor + workers keep the previous inode (and the previous code) until
  `prime-agent shutdown --force` is run. That command kills every active agent (resumable via
  `--resume`) and, if run from inside a daemon-managed session, that session too, so it needs
  explicit user approval per `.claude/rules/security.md`.
- Confirming the running daemon matches the install: `sha256sum /proc/<pid>/exe` vs
  `sha256sum ~/.cargo/bin/prime-agent`. **Inode comparison is not reliable** — `/proc/PID/exe` and
  `~/.cargo/bin/` sit on different `st_dev`, so their inode numbers are never comparable (2026-10-28
  lesson). Use the hash.

## Validation

```sh
S=/tmp/pa-gate; mkdir -p $S/home   # any scratch dir; CLIPPY_CONF_DIR below names the repo's clippy.toml (never ~/.clippy.toml)
export HOME=$S/home PATH=/home/cole/.cargo/bin:$PATH CARGO_HOME=/home/cole/.cargo RUSTUP_HOME=/home/cole/.rustup \
       CLIPPY_CONF_DIR=$PWD UV_CACHE_DIR=/home/cole/.cache/uv UV_PYTHON_INSTALL_DIR=/home/cole/.local/share/uv/python
unset PA_TS_BINARY PRIME_AGENT_KERNEL_VENV PRIME_AGENT_KERNEL_PYTHON PA_CORE_KERNEL_PYTHON PA_E2E_KERNEL_PYTHON

cargo +rustc-rdr-main fmt --all -- --check --config-path /home/cole/.rustfmt.toml   # HEAD's style (HOME is the sandbox here)
cargo +rustc-rdr-main clippy --workspace --all-targets --locked -- -D warnings
T=$(cargo +rustc-rdr-main metadata --format-version 1 --no-deps | jq -r .target_directory)   # not always ./target
cargo +rustc-rdr-main build --locked --workspace --bins && $T/debug/prime-agent --prime-agent-bootstrap   # kernel venv
cargo +rustc-rdr-main test --workspace --locked --no-fail-fast
cargo +rustc-rdr-main deny --all-features --workspace check advisories licenses
(cd prime-agent-runtime && uv run python -m unittest discover -s test && uv run ruff check src test)
(cd skills/computer-use && PYTHONPATH=src:tests ../../prime-agent-runtime/.venv/bin/python -m unittest discover -s tests)
```

Formatting: HEAD is formatted with the `rustc-master` rustfmt (`rustc-rdr-main`'s rustfmt gives byte-identical output) and the user's
`~/.rustfmt.toml` (vertical import lists). Format a touched file through stdin, so its `mod` declarations are not
followed into untouched files:
`rustfmt +rustc-rdr-main --edition 2024 --config-path /home/cole/.rustfmt.toml < f > f.tmp && mv f.tmp f`.
Five files still use `gen` as an identifier, which edition 2024 reserves, so rustfmt cannot parse them with
`--edition 2024`: `pa-ai/src/providers/faux/mod.rs`, `pa-tui/src/{auth_panel.rs,bash_view/tests.rs,session_ui/share.rs,session_ui/auth.rs}`.
Rename the identifier (or write `r#gen`) when touching one.

There is no CI: these gates and `make check` (the same gates, assuming a default environment) are the merge
gates, and `make lifecycle-checks` runs the `scripts/check_*.py` real-binary verifiers. Every gate above runs on
`+rustc-rdr-main`: Cole's personal toolchain (rustc with "relink, don't rebuild" plus a patched cargo; notes in
`~/RustProjects/forks/cargo-agents/README-personal.md`). A private edit, also in `lib.rs` or one that shifts lines,
no longer rebuilds the crates that depend on the edited one, and line numbers stay exact. Its clippy and rustfmt
match `rustc-master` warning for warning. Plain `cargo` in this checkout and its worktrees also selects it
(a rustup directory override). `rustc-master` remains installed, with the same patched cargo but without RDR. A kernel-backed
test run needs the sandbox HOME's venv bootstrapped by **this** checkout's binary — two checkouts testing
concurrently against one venv will clobber each other.

On this machine every checkout under `forks/` shares one build directory (`forks/.cargo/config.toml`, outside the
repo: `forks/target`; keep the name `target`: dev-build detection keys on it), so worktrees also share `debug/prime-agent` and the last build wins. Superseded test
binaries are never deleted by cargo and reached 634 GB on 2026-10-15: check its size before a full test run and
prune with `cargo sweep --maxsize 150GB`. The runtime finds the checkout's binary in cargo's build directory
(`CARGO_TARGET_DIR`, else the nearest `build.target-dir` in a `.cargo/config.toml`; `rlm._host.cargo_target_dir`).
The example plugin has its own gate, `examples/plugins/command-guard/check.sh` (needs the `wasm32-wasip2` target,
installed only for `rustc-master` here, so run that gate with `+rustc-master`).

## Project Claude Layout

`.claude/` and `MEMORY.md` are gitignored: local to this checkout.

```
CLAUDE.md               this file (primary, tracked)
AGENTS.md               upstream development rules (authoritative, tracked)
MEMORY.md               local state and handoff notes
.claude/CLAUDE.md       entrypoint pointing here
.claude/rules/          code-style · testing · security
.claude/agents/         researcher (read-only) · verifier (runs the gates)
.claude/commands/       /audit · /repro
```
