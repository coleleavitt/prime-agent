# Design: ship and watch (`/ship`, `/steward`) from Claude Code 2.1.330

Status: **implemented** (`crates/pa-ship`, `pa_bash::forge`, `pa_core::features::session_turn_origin`,
`skills/.features/{ship,steward}`). Companion to `docs/claude-code-2.1.329-330-flags.md` ("Ship and watch (local)")
and `docs/claude-code-worktrees.md`.

Decisions and deviations from the proposal below:

- Open question 1: no kernel confinement. The terms tell the user plainly that Python run in the kernel reaches
  gh, git and the network without the `bash()` checks during unattended passes; the rules forbid it to the model.
- The skills live under `skills/.features/` (loaded only while the `ship` feature is installed: off means absent),
  as two skills, `ship` (the Python module) and `steward` (instructions over it).
- `TurnOrigin` has a sixth value, `Program` (print mode, RPC, embedders): only an embedding that knows the user
  typed the line marks it `Typed`. The origin is a session fact (`session_turn_origin`), not a field on the
  observations, so every existing feature keeps compiling unchanged.
- A scheduled fire reaches the model verbatim (it is not expanded as a skill command), so the wake-up prompt is two
  lines: `/steward --tend N` (the line the chain check compares) and the instruction to run `ship.tend(N)`.
  `ship.wait` arms it.
- The watch record is a file in the session's artifact dir (`ship/watch.json`), not a journal row.
- Open question 6: the project's steward instructions are also read from `.prime/skills/steward/SKILL.md`.
- Telemetry is schema **11** (schema 9 is `bash_edit_diff`, 10 the resume-after-Stop events of
  `docs/design-resume-background-agents-after-stop.md`). `ship_ended` reasons gained `wakeup_cancelled` and
  `no_looks`, `ship_merge_refused` reasons `base_unconfirmed`, as new values of existing properties (no bump).
- The loop chunk's two signals reach the watch through one pa-core seam: `cron::tasks::SessionTasks` tells its
  chain observer `ChainEnd::UserAbort` when an interrupt cancelled a pending wake-up or a fired one's turn was
  running (Claude Code emits only then), and `ChainEnd::LoopCommand` when a `/loop` takes the wake-ups over (any
  form but an interval alone, or a `/loop stop` that cancelled something); the session engine relays them to
  `SessionFeature::on_wakeup_chain_end`. pa-ship ends the watch at once: `wakeup_cancelled`, `chain_ended`.
- `no_looks`: the background look (the skill's poller) bumps a count in `<session artifacts>/ship/looks` after
  each comparison of two reads; each pass reads it, and eight passes in a row that find it unchanged end the
  watch, ahead of the age limit as in Claude Code. A session without an artifact dir does not count.
- The base merge first makes Claude Code's check (`Fi`): `git rev-parse --verify --quiet --end-of-options
  BASEREMOTE/BASE^{commit}` must equal `gh api --hostname HOST repos/REPO/git/ref/heads/BASE --jq .object.sha`;
  otherwise the merge is refused with Claude Code's words (fetch again and retry as the very next call; after
  three failures leave it to the user) and `ship_merge_refused {kind: base, reason: base_unconfirmed}`.
- An interrupt with nothing to cancel still reaches the watch (`ChainEnd::UserAbort { cancelled: false }`): when
  it hits the run the watch started in before the check-in was armed, the watch ends with `start_interrupted`
  (Claude Code's start-turn abort listener).
- A pass reads `baseRefName` with the state and head; an open pull request whose base is no longer the binding's
  ends the watch with `other_base` (Claude Code's `na`), naming `BASEREMOTE/BASE` in the ended prompt.
- `rlm.monitor` launches its command with `background: "monitor"` on the `bash.run` request; on an unattended
  turn the fence refuses a git line in such a launch with Claude Code's words (`&` behind git was already no
  plain line).
- A command that may run git and would go on in the background after it started asks the host first
  (`bash.background {id, pid, command, reason}`): `timeout` when its `bash(timeout=)` expires (a refusal makes it
  `on_timeout="kill"`: it ends as timed out, the refusal in its output), `unawaited` when its cell ends without
  awaiting it (a refusal kills it, and its completion notice says why). The fence refuses both for a git line on
  an unattended turn. Refusing every git line that sets `timeout=` (Claude Code refuses git only with
  `run_in_background`, an explicit choice) would refuse the ordinary bounded `git fetch`, so the move is reviewed
  instead. The kernel asks only for a command whose text names git; the fence refuses any line that is not plain,
  so a git hidden behind a variable or a wrapper never ran on an unattended turn.
- Not done: nothing from Claude Code's list of ship and watch ends and fence checks is left open here.

## Sources and method

- Claude Code 2.1.330, the installed binary `~/.local/share/claude/versions/2.1.330`. The ship code is not
  in the session's extracted `cli.js` or `seg0.deob.js`: it is a separate Bun module (`// @bun @bytecode`,
  "Version: 2.1.330") at about byte 356.5 M of the binary, around the second hit of
  `tengu_ship_local_start` (offset 356967745). That module was cut out and beautified with
  `jsbeautify -d` into `scratchpad/cc/ship/mod.deob.js` (5,813 lines) in the session that wrote this
  doc. Line numbers below (`mod:NNNN`) refer to that file. Names are mangled per build: match by
  description.
- `tengu_proud_cosmos` and the cloud start note are in the main bundle (`seg0.deob.js` about line 164458)
  and in the chunk exporting `startBehindNote` (binary offset about 358.3 M).
- The `ScheduleWakeup` tool schema is in `decoded2/frame127.bin`.
- prime-agent references are `path:line` in this checkout (branch `coleleavitt`, HEAD `e6a7432db`).
  Callers were taken from the codeflow MCP (`codeflow_callers`, `codeflow_cfg refs=true`).
- **Inferred** marks a statement read from surrounding code or prompt text rather than from the code
  that does the thing.

## 1. What Claude Code does

### 1.1 Commands

Two bundled slash commands share one module (`mod:4697-4720`):

| Command | Aliases | What it does |
|---|---|---|
| `/ship` | `ship` | "Commit and push your work and open a pull request if the branch has none, review it in this session, fix the real problems, then watch the pull request (CI failures, conflicts, and review comments) until it is merged or closed. Claude is told never to merge the pull request." `reviews: true`. |
| `/steward` | `ship:steward` | "Watch the current branch's open pull request in this session and handle CI failures, conflicts, and review comments until it's merged or closed. It doesn't review the code first." `reviews: false`. |

Argument hint: `[low|medium|high|xhigh|max] [<pr#>|<pr url>|stop|terms] [+bot ...]`. `stop` (also
`cancel`, `abort`) ends the watch; `terms` prints the full terms; `+name` adds a bot whose comments are
read. The effort level is the review's effort. `/ship local` is accepted as a spelling (`mod:5124`), and
the telemetry is named `ship_local` because this is the local counterpart of the cloud "PR Steward"
(labels `claude-ship-watching`, `claude-pr-steward-*`; `mod:352`, `mod:576`).

Only a line the user typed starts a watch: "Nothing started. ${cmd} starts only from a line that you
type, not from claude -p or a program" (`mod:5123`); not from a queued message (`mod:5161`), not in a
session started by another session (`mod:5160`).

### 1.2 How a ship starts

1. **Preconditions** (`mod:5157-5185`): a git repository; `gh` installed and signed in; the pull request
   on github.com ("/ship only works with pull requests on github.com for now", `mod:376`). `wn`
   (`mod:640-742`) classifies the branch's pull request as `no_pr`, `closed`, `elsewhere`, `unknown`,
   `not_yours` (author is someone else, head branch not checked out here, remotes do not reach head and
   base, or the branch does not push to its head) or `yours` (with a `binding`: pr, host, repo, the
   user's login, head and base branch and remote).
2. **Put up** (`/ship` only, `mod:5198-5355`): with no open pull request, Claude Code itself commits all
   changes (on a new branch when on the default branch; never pushes the default branch; never commits
   for a public repository), pushes, and opens the pull request, reporting progress as system rows. The
   commit message is written from the conversation. `putUp` records `{committed, pushed, opened}`.
3. **Fence check** (`In`, `mod:3271-3284`): a watch refuses to start when nothing would govern the
   commands it runs: bypass permissions mode, Windows, a relative `PATH` entry, an untrusted folder, tool
   calls that run on another machine, Remote Control, observer agents, a repository-supplied
   `PreToolUse`/`PermissionRequest` hook or plugin that could answer "allow", or hooks switched off. The
   holes it cannot close are listed to the user instead (`no`, `mod:3285-3301`): allow rules for shells
   or interpreters, sandbox auto-allow, Code Mode ("a script can outlive its turn"), accept-edits mode,
   a `post-index-change` git hook.
4. **Review** (`/ship` only): the bundled review skill runs on `BASE...HEAD plus uncommitted changes`;
   real findings are fixed in the working tree. Without a watch this is the whole run (`review_only`,
   `mod:5378-5391`).
5. **Watch.** `ta` (`mod:3315-3333`) binds the session's watch state; `Ds.begin` (`mod:4768-4783`)
   starts a 120 s background look (`Za = 120`, `setInterval`) and ends the watch on `new_start`, on an
   interrupted start, on a cancelled wake-up (Esc, Ctrl+C) and when a `/loop` replaces the wake-up chain.
   `dn({kind: "watch", ...})` logs `tengu_ship_local_start` (`mod:2636-2659`). The model receives the
   terms (shown to the user verbatim), the rules, and the first pass.

`tengu_ship_local_start` has three `kind`s: `watch`, `review_only` and `no_watch`. Its `reason` says why a
watch did not start: `not_put_up`, `sandbox_vm`, `no_fence`, `no_gh`, `unread`, a classification kind,
`hosted_agent`, `bypass`, `no_wakeups`, `review_not_own`, `config_change_hook`, `repository_hook`
(`mod:5366-5371`).

### 1.3 The terms the user is shown

`Hs` (`mod:5563-5587`), abbreviated:

- "I'll watch ${pr} on my own for up to 7 days. I stop if it's merged or closed." (`Ye = 7`, `mod:3025`)
- "As you, with your credentials, I may push to ${head}, comment, resolve threads, re-request reviews,
  and re-run failed checks. I've been told never to merge the pull request."
- "I'll merge whatever has landed on ${base} into your branch when needed, with nobody looking ... So
  anyone who can land a change on ${base} can run programs on this computer with your credentials."
- "Claude Code limits my gh and git commands to a short list, which stops a direct merge or force-push."
- "A message you type lifts these limits for that turn."
- "Keep this session open, this computer awake, and this branch checked out."

### 1.4 What a pass does

Each wake-up is a turn whose prompt is `/steward --tend <pr>` (`Rt`, `mod:5701-5703`). The command
handler builds a pass prompt (`mod:5099-5118`): "You are looking after pull request #N ... Make one
pass, then wait or stop. Start no code review." followed by the rules (`za`, `mod:5714-5770`), the
project's own steward instructions if `.claude/skills/steward/SKILL.md` or `.claude/skills/babysit/SKILL.md`
exists (`mod:815`, read as instructions that may tighten but never lift the rules), the comments written
on the pull request (only from the user, people with write access, Claude's bot and named bots), and the
pass steps (`nu`, `mod:5772-5789`):

1. **Look**: `git status --porcelain --branch`, `git rev-parse HEAD`, `gh pr view N --json ...`,
   `gh pr checks N --json name,bucket,link`.
2. **Review findings** not yet dealt with.
3. **Conflict**: fetch and merge the base; `BEHIND` is merged at most twice per run.
4. **Red checks**: read `gh run view RUN_ID --log-failed`, fix the root cause; one re-run per job.
5. **Comments and reviews**: small asks done, larger asks brought to the user.
6. **Push** (one per round, three per cause), reply, resolve threads, re-request reviewers.
7. **Ready?**: "Ready: checks pass and comments are answered. Merging is yours, where your permissions
   and your repository's branch rules allow it."

Every command the pass may write is generated per binding (`on`, `mod:766-808`), including the comment
marker `<!-- claude-code-ship-local -->` (`mod:566`).

**Waiting** (`Ka`, `mod:5791-5811`): the pass ends with `ScheduleWakeup` (`{delaySeconds, reason,
prompt, stop, noop}`, frame127) with `prompt` exactly `/steward --tend N` and a delay of 120 s after a
push (`Bh`), 1,800 s while checks run (`ao`), 3,000 s when nothing runs (`qh`). "A turn that ends without
a wake-up ends the watch." "Between your passes Claude Code looks at the pull request by itself, every
two minutes. Once something changes (the first check of a round goes red, the round ends, somebody whom
you read writes, a head moves, it is merged or closed), it wakes you within a few minutes, whatever delay
you gave, though no sooner than ten minutes after it last woke you." (`Dh = 600`, `mod:4676`). `noop:
true` folds a quiet pass away on screen.

### 1.5 The fence

The fence is two internal callback hooks registered for the session (`ea`, `mod:3303-3313`):
`PreToolUse` (`dh`, `mod:3488-3582`) and `UserPromptSubmit` (`ah`, `mod:3453-3487`).

- **Attended versus unattended turns.** A turn the user typed in the prompt box lifts the fence for that
  turn (`usersPromptId`, `begunUnder`); every other turn (wake-ups, background task results, queued
  lines) is unattended (`noteUnattended`).
- On unattended turns `PreToolUse` denies (`permissionDecision: "deny"`) any `gh`/`git` command except
  the listed ones and git's plain local reads; anything other than a plain shell line (no variables,
  substitutions, loops, `env`/`xargs`/`timeout`/`bash -c` wrappers); a `gh`/`git` line combined with
  anything beyond `cat grep head tail wc ls find echo date sleep test`; commands naming credential
  stores; git under Monitor or in the background (`mod:3835-3896`); edits of never-edit files (`Qa`,
  `mod:4722`: `.github/`, CODEOWNERS, `CLAUDE.md`, `AGENTS.md`, `.claude/`, `.mcp.json`, git hooks,
  permission or secret files); tools the run does not need (web, connectors, other agents, skills).
- **Forge CLIs.** The table `ts` (`mod:2708-2770`) lists code-host CLIs other than `gh`: `glab`, `gitlab`,
  `hub`, `tea`, `fj`, `berg`, `bkt`, `bitbottle` (any use), `bb` (only `api auth pipeline pipelines pr
  pullrequest repo`), `az` (`account get-access-token artifacts boards config configure devops extension
  login logout pipelines repos rest`), `aws codecommit`, `lab` (`ci fork issue ... mr ... push ...`).
  `pr`/`hn`/`mr`/`gr` (`mod:2775-2806`) find such a call through `npx`/`bunx`/`uvx`/`python`, `xargs`,
  `find -exec`, and a path-qualified program. A hit is refused with "`<cmd> ...` looks like a call of a
  code host's command-line tool, which isn't one of this watch's listed commands" (`ns`, `mod:2807-2810`).
  The table exists so that a watch scoped to `gh` cannot be routed around through another forge's CLI;
  it is not a general force-push rule.
- **Integrity pins.** The watch records hashes of git's configuration, hooks, `gh` settings, the `gh`
  and `git` binaries, shell start-up files, `.claude/settings.json`, `.mcp.json` and the steward skill
  file; a change ends the watch (`mark_changed`, `mod:3541-3552`, and the "Every listed command, once..."
  rule at `mod:5739`).

### 1.6 Refused merges

`tengu_ship_local_merge_refused {kind, reason}` (`es`, `mod:2687-2692`) is logged by the fence when the
model runs a listed `git merge` that the pre-merge check rejects (`mod:3958-3983`):

- `kind: "own_branch"`: a merge of the pull request's own head (`git merge --no-edit REMOTE/HEADBRANCH`)
  that would bring or change a never-edit file, a symbolic link, or a file a Claude Code hook names.
- `kind: "base"`: a merge of the base that is refused because `BASEREMOTE/BASE` is not where the base
  stands on GitHub at that moment, or because it would change Claude Code's settings, `.mcp.json`, or a
  path the sandbox protects.

The refusal reaches the model as the `PreToolUse` denial reason. The rules tell it: "that merge is the
user's: tell them once ... don't try it again until they have merged it" (`mod:5775`). The watch goes
on. A refused merge is Claude Code's local check, not GitHub refusing anything, and it never concerns
merging the pull request itself (the model is told never to do that).

### 1.7 Looks and ends

- `tengu_ship_local_look {cause, result, count, wait_ms}` (`Ot`, `mod:2661-2679`) counts one look per
  turn wake while the watch is on, at most once per turn (`lastTurn`). `cause` is `start`, `typed_line`,
  `background_task`, `other`, or the pass's own wake reason; `result` is `not_known`, `unread`, `ended`,
  or `head_moved` when the reported head differs from the last look's.
- `tengu_ship_local_end {reason, count, duration_ms}` (`Ge`, `mod:2694-2706`). Reasons, with the user's
  line from `zh` (`mod:4727-4740`) where there is one: `merged`, `closed`, `time_limit` (7 days),
  `mark_changed`, `deny_rule`, `not_listed` (skill disabled), `no_wakeup` (the turn ended without a
  wake-up: "A declined permission prompt, an error, or a usage limit can do that"), `model_stop`
  (`ScheduleWakeup {stop: true}`), `typed_stop`, `new_start`, `new_conversation` (`/clear`, `/resume`,
  `/branch`), `wakeup_cancelled` (Esc, Ctrl+C), `chain_ended` (a `/loop` replaced the wake-ups),
  `start_interrupted`, `no_looks` (8 passes whose own looks could not tell whether anything changed),
  `unread` (4 unreadable looks), `bypass`, `flag_off`, `repository_hook`, `no_fence`, `other_checkout`,
  `other_base`, `hosted_agent` (a cloud session or PR Steward label appeared), `not_yours`.
- **`left_behind`** (`KRa`, `mod:2681-2685`): called from `tellOfShipLocalWatchLeftBehind` in the main
  bundle. A watch is in-process state; when a session is resumed it is not carried over. The model gets a
  meta row: "the watch of pull request #N wasn't carried over when this session was resumed. No
  check-in will run, and you can't set one: only a /steward line that the user sends starts a watch",
  and the user a warning with the exact command to restart it, pre-filled in the prompt.

When the watch ends, the next pass prompt says why and ends with "Change nothing: no edit, no commit, no
push, no comment" and a summary to the user (`mod:5074-5079`).

### 1.8 Related names

- **`tengu_review_remote_ship_ask`**: in ultrareview's pull-request mode, the launch can itself start a
  cloud session (`ship_ask_started_a_session`) and returns its id and URL (`tengu-new-context.md`,
  entry 130). Cloud-only; no local counterpart.
- **`tengu_proud_cosmos`** (`seg0.deob.js` about 164457-164476): when a local session launches a cloud
  session from a checkout that has commits the remote lacks, the launch appends `<!-- cc-start:1
  <commit> -->` to the cloud session's appended system prompt (`Yio`; the commit is given only when it is
  the revision that was uploaded). In the cloud session (`CLAUDE_CODE_REMOTE`), `AKa` parses the last
  marker and `startBehindNote` compares it with the checkout's `HEAD`; unless it moved, the first turn
  gets a `critical_system_reminder`: "As far as the user's computer could tell, this session started
  without commits that their folder had. At the start of its first turn the checkout was at commit
  ${short}, committed ${date}. Before any tool call, start your first reply with one line that tells the
  user both." Not part of the local ship flow.

## 2. What prime-agent has today

| Need | prime-agent today |
|---|---|
| Open a pull request | `skills/pr/SKILL.md:1-60`: `/pr`, a model-driven prompt template (`disable-model-invocation: true`) that runs `gh pr create`. `skills/commit/` commits. No "put up" done by the host. |
| Review | `skills/code-review/` (`/code-review`, `/review`), CLAUDE.md "Workflows and review". |
| Self-paced wake-ups | `rlm.schedule_wakeup(delay_seconds, prompt, reason, noop=, stop=)` (`prime-agent-runtime/src/rlm/schedule.py:84-114`), the same fields as Claude Code's `ScheduleWakeup`. Host handler `pa_core::cron::tasks::host::schedule_wakeup` (`crates/pa-core/src/cron/tasks/host.rs:122-186`), registered by `register_host_handlers` (`host.rs:189`), whose caller is `wire_session_runtime` (`crates/pa-core/src/session_engine/runtime_wiring.rs:197`, codeflow). The book keeps one pending wake-up: a new one supersedes the old (`crates/pa-core/src/cron/tasks/book.rs:579-588`). Delay clamped to [60, 3600]. |
| Firing | `pa-daemon::session_tasks` (`crates/pa-daemon/src/session_tasks.rs:1-14`): fires only while idle, as an injected `scheduled_task_fire` row on the follow-up lane. |
| Background notices | `FOLDABLE_NOTICE_TYPES` (`crates/pa-daemon/src/worker/steer_fold.rs:63-71`): bash completion, `agent_watch_notice`, monitor events, background cell end, `feature_notice`, RLM child terminal and failure rows. `joinable` (`steer_fold.rs:95`) is called by `take` (`steer_fold.rs:180`, codeflow). |
| Following output | `rlm.monitor(source, url=, pattern=, persistent=)` (`prime-agent-runtime/src/rlm/monitor.py:1-16`, `267`): each batch of lines is a notice that folds into a running turn or wakes an idle one. Ends when the kernel restarts. |
| Feature seams | `SessionFeature` (`crates/pa-core/src/features/mod.rs:412`): `review_tool_call` (`:474`), `review_host_request` (`:514`), `after_host_request` (`:531`), `prompt_context` (`:546`), `before_agent_stop` (`:587`), `on_session_end` (`:639`). Feature notices: `FEATURE_NOTICE_CUSTOM_TYPE = "feature_notice"` (`crates/pa-core/src/features/notice.rs:15`), a foldable row. `review_host_request` is implemented by pa-hooks, pa-permissions, pa-plugins and pa-rules (codeflow lookup). |
| Turn origin in a feature | Not available. `SessionFeatureContext` (`features/mod.rs:139-165`) carries cwd, session id, model, depth, artifact dir; `HostRequestObservation` (`:210-214`) only `request_type` and `data`. A feature cannot tell a typed turn from a wake-up. |
| Force push | `crates/pa-bash/src/guards/force_push.rs:1-6`: judges `git push` only (force flags, `+refspec`, protected targets); `judge_invocation` (`:95`) is called only by `ForcePush::judge` (`:28`, codeflow). No knowledge of `gh`, `glab` or any forge CLI; `gh pr merge` or `gh api -X PUT .../merge` is not a push and is outside its scope. |
| Shared command classifier | `pa_bash::search` (`crates/pa-bash/src/search.rs:1-12`) is the precedent: one public classifier used by the guards, pa-guards' reminders and the Claude Code hook. |
| Telemetry | `pa_telemetry::catalog::SCHEMA_VERSION = 8` (`crates/pa-telemetry/src/catalog.rs:112`). |
| Resume | Sessions resume from their journal; cron tasks persist only when `durable=True` (`schedule.py:15-17`). Nothing tells the model that in-process watch state was lost. |

## 3. Proposed design

### 3.1 Scope

Port the local `/ship` and `/steward` flow for GitHub through `gh`, as Claude Code 2.1.330 has it. Out of
scope: ultrareview's remote ship (`tengu_review_remote_ship_ask`), the cloud PR Steward, and the
`cc-start` marker (no cloud session launch in prime-agent; see Open questions).

### 3.2 Extension points, outermost first

1. **Skill** `skills/ship/` (Python + `SKILL.md`): `/ship` and `/steward` as prompt-producing commands,
   the put-up flow, the pass prompt, the rules text, the poller script. Most of the flow is prompt text
   and `gh`/`git` calls, which a skill can own.
2. **`rlm` functions backed by host requests**: the skill needs host state that outlives a cell and a
   fence that the model cannot switch off from Python. New host requests `ship.start`, `ship.pass`,
   `ship.stop`, `ship.status`, served by the feature crate below.
3. **Session-engine hook** (one small pa-core change): the turn's origin on the feature observations, so
   the fence can be lifted for typed turns only.
4. No core surgery.

### 3.3 Crates and ownership

| Piece | Owner | Notes |
|---|---|---|
| Forge CLI classifier (`ts`, `pr`, `hn`, `mr`, `gr`) | `pa-bash`, new `pub mod forge` beside `search` | Pure function over parsed invocations: "is this a code-host CLI call other than `gh`". New `pub` surface (architectural, stated in the PR). |
| Turn origin | `pa-core::features` | `TurnOrigin { Typed, Queued, Scheduled, Notice, Injected }` on a new `SessionFeatureContext`-adjacent accessor or on the observations. Filled from the admitted row's origin (the daemon already distinguishes `TurnPolicy::Queued`/`Injected` and `scheduled_task_fire`). |
| Watch state, fence, pins, end reasons, telemetry emission | new feature crate `pa-ship` (feature `ship` in pa-cli, default on) | Per `docs/fork-feature-crates.md`: no native crate depends on it. Implements `SessionFeature`: `review_host_request` for `bash.run`/`bash.follow` and `file.edit` (the fence), `prompt_context` (typed `/steward stop`, ends on `/clear`-style conversation changes), `before_agent_stop` (a pass turn that ends with no wake-up armed ends the watch: `no_wakeup`), `on_session_start` (left-behind notice), `after_host_request` on `rlm.schedule_wakeup` (records that a wake-up was armed, or `stop: true` = `model_stop`). Registers the `ship.*` host requests. |
| Feature status ("watching #12, 3 looks") | `pa-ship` through the existing `feature_status` capability | No new TUI code (inferred: the status panel renders any feature's status text). |
| Early wake on change | `skills/ship` poller under `rlm.monitor(persistent=True)` | A Python script (not a shell loop, so the `sleep` guard does not apply) that every 120 s runs `gh pr view`/`gh pr checks`/`git rev-parse HEAD`, prints one line only when the state changes, and holds a line back until 600 s after the last wake. Each printed line is a `monitor` notice that wakes the idle session (`steer_fold.rs:63-71`); the pass then re-arms its own wake-up, which supersedes the pending one (`book.rs:579-588`). |

### 3.4 Flow in prime-agent

1. The user types `/ship [level] [pr] [+bot]`. The skill checks preconditions (git, `gh auth status`,
   github.com remote) and classifies the pull request as in `wn` (§1.2).
2. With no open pull request, the skill commits, pushes and opens one using `/commit` and `/pr` logic,
   but as host-side `bash()` calls rather than model steps, so `putUp` is a fact, not a claim.
3. `ship.start` asks `pa-ship` to start a watch. It refuses (with Claude Code's reasons) when the session
   is in a mode nothing governs (`permissions` bypass mode), when hooks or plugins that answer
   `review_host_request` with an allow-rewrite come from the repository, or when the folder is untrusted.
   It records the pins (§1.5) and returns the terms text.
4. `/ship` runs the review through `skills/code-review` first; `/steward` does not.
5. Each pass: the wake-up fires `/steward --tend N` as a `scheduled_task_fire` row; the skill calls
   `ship.pass`, which re-reads the pull request, updates the binding, logs a look, and returns either the
   pass prompt or the "watch has ended" prompt (`mod:5074-5079`). The model ends the pass with
   `rlm.schedule_wakeup(delay, "/steward --tend N", reason, noop=...)` or `stop=True`.
6. The fence holds on every turn whose origin is not `Typed` while a watch is on.
7. Ends: every reason in §1.7 that applies here. `chain_ended` maps to a `/loop` or another
   `schedule_wakeup` with a different prompt superseding the watch's wake-up; `wakeup_cancelled` to
   Esc/Ctrl+C aborting the pass turn; `new_conversation` to `/new`, `/resume`, `/tree` moves.
8. Resume: the watch is not carried over (Claude Code's behavior). `on_session_start` sees a resumed
   history whose last `ship` state row says a watch was on, and delivers one `feature_notice`: the
   `left_behind` text, plus a status line telling the user to type `/steward N`.

### 3.5 The fence in a kernel-shaped product

Claude Code's fence covers its `Bash` tool; prime-agent's model writes Python. The fence covers
`bash()` (`bash.run`), `file.edit` and MCP/web host requests through `review_host_request`. It does
**not** cover Python run directly in the kernel (`subprocess`, `os.system`, `urllib`), which already
bypasses pa-permissions (CLAUDE.md, "Python run directly in the kernel is not gated"). Claude Code treats
the analogous case (Code Mode, "a script can outlive its turn") as a hole it lists to the user, not a
reason to refuse. Proposed: list it in the terms ("In this session there's a way around these limits:
Python run in the kernel is not checked") and, in the pass prompt's rules, forbid reaching GitHub or git
other than through `bash()` with the listed commands. A stronger option, confining the kernel during
unattended turns through `pa-os-sandbox` (network deny for the kernel process, `gh`/`git` spawned by the
host), is left open (§7).

### 3.6 Forge CLIs and `force_push.rs`

The forge table belongs in a shared classifier (`pa_bash::forge`), used by the ship fence. It should not
be folded into `force_push.rs`: that rule judges `git push` refspecs and targets
(`force_push.rs:1-6`), and Claude Code uses the table only inside a watch to refuse any non-`gh` forge
call, not as a global rule. A separate, global guard against merging a pull request from the agent
(`gh pr merge`, `glab mr merge`, `gh api ... /merge`) is a policy change for every session and is listed
as an open question.

### 3.7 Wire and protocol impact

| Surface | Change | Class |
|---|---|---|
| Kernel host requests | New `ship.start`, `ship.pass`, `ship.stop`, `ship.status` | Backward-compatible: an older runtime never sends them; the bundled skill and the host ship together in one binary (`pa-core/build.rs` embeds skills). Not added to `INTERNAL_HOST_REQUESTS`; documented in the skill's `SKILL.md`. |
| Kernel JSONL protocol | None | `REPL_PROTOCOL_VERSION` stays 6. |
| Ready probe | Unchanged unless an `rlm.ship` namespace is added. Proposed: no `rlm` function; the skill calls `host_request` directly. | n/a |
| Daemon wire | None. The status rides `feature_status`; notices ride `feature_notice` and monitor rows. | Backward-compatible |
| `pa-core::features` API | Turn origin added to the feature observations | Internal `pub` API change (architectural; every in-tree `SessionFeature` keeps compiling because the field is additive and defaulted) |
| Session journal | A `ship` custom state row (`display: false`) per start/end, read on resume | Backward-compatible: unknown custom rows are ignored by older readers (inferred from how other feature rows are handled). |

### 3.8 Settings and switches

- `ship.enabled` (default true) in settings; env `PRIME_AGENT_DISABLE_SHIP=1`. Off: `/ship` and
  `/steward` answer "turned off" and a running watch ends with `flag_off`.
- `ship.pollSeconds` (default 120), `ship.minWakeGapSeconds` (600), `ship.maxDays` (7): Claude Code's
  constants, settable for tests.

### 3.9 Adoption telemetry

Schema 9 (`crates/pa-telemetry/src/catalog.rs:112` is 8): `ship_started {kind, reason, effort_level,
committed, pushed, opened}`, `ship_look {cause, result, count, wait_ms}`, `ship_ended {reason, count,
duration_ms}`, `ship_merge_refused {kind, reason}`. Primitives only: enums and counts, no repository,
branch or pull request names (AGENTS.md, Adoption telemetry). Emitted from `pa-ship` through
`SessionFeatureContext::telemetry` (`features/mod.rs:154`), fire-and-forget.

## 4. Commits

1. `pa-bash: forge CLI classifier` (`pa_bash::forge`, Claude Code's table and subcommand matching, through
   `npx`/`xargs`/`find -exec` wrappers).
2. `pa-core: turn origin on feature observations` (typed, queued, scheduled fire, notice, injected).
3. `pa-ship: watch state, end reasons and ship.* host requests` (new crate, feature `ship`, wired in
   pa-cli; feature status; journal row).
4. `pa-ship: the fence` (`review_host_request` over `bash.run`/`file.edit`, listed commands per binding,
   never-edit files, pins, merge pre-checks with `ship_merge_refused`).
5. `skills/ship: /ship and /steward` (put up, review hand-off, pass and rules prompts, wake-up contract).
6. `skills/ship: change poller under rlm.monitor` (early wake, 600 s gap).
7. `pa-ship: left-behind notice on resume` and `pa-telemetry: schema 9 ship events`.

Seven commits; 3 and 4 are the bulk. Commit 1 can land alone.

## 5. Tests that prove it

Each fails without its commit.

- `pa-bash` (commit 1): `forge::is_forge_call` is true for `glab mr merge 3`, `npx glab mr list`,
  `xargs -I{} tea pr merge {}`, `./bin/bb pr list`, `az repos pr list`, `aws codecommit merge-pull-request`;
  false for `bb build` (a `bb` without a listed subcommand, Babashka), `az vm list`, `gh pr view`, a file
  named `glab.md` passed to `cat`. One table-driven test.
- `pa-core` (commit 2): a feature records the origin it sees; a typed prompt reports `Typed`, a
  `scheduled_task_fire` row `Scheduled`, a folded monitor notice `Notice`.
- `pa-ship` (commits 3-4), unit tests over a fake `gh` on `PATH` and a temp repository (hermetic per
  `.claude/rules/testing.md`: `GIT_CONFIG_GLOBAL=/dev/null`, `TZ=UTC`):
  - With a watch on and a `Scheduled` origin, `bash.run "gh pr merge 12"` is blocked with the listed-
    commands reason; with `Typed` it is allowed.
  - `git push --force origin feature` and `git push origin main` are blocked under the watch; the listed
    `git -c core.hooksPath=/dev/null push origin feature:feature` is allowed.
  - `glab mr merge 3` is blocked with the forge reason.
  - A base merge whose diff touches `.mcp.json` is blocked and emits `ship_merge_refused {kind: "base"}`;
    the watch stays on.
  - A pass turn that ends with no `rlm.schedule_wakeup` ends the watch with `no_wakeup`; one that calls
    `schedule_wakeup(stop=True)` ends it with `model_stop`.
  - Changing `.git/hooks/pre-push` between passes ends the watch with `mark_changed`.
  - A watch older than `ship.maxDays` ends with `time_limit` at the next pass.
- Daemon e2e (`crates/pa-daemon/tests/`, faux provider): `/steward 12` arms a wake-up with prompt
  `/steward --tend 12`; the fire arrives as a `scheduled_task_fire` row and runs a pass; a second
  `schedule_wakeup` with another prompt supersedes it and the watch ends with `chain_ended`.
- Resume (commit 7): resuming a session whose journal shows an open watch delivers exactly one
  `feature_notice` with the left-behind text and starts no wake-up.
- Telemetry catalog test lists the four new events at schema 9.
- Skill (commit 5-6), Python unittest in `skills/ship/tests`: the poller prints nothing while the fake
  `gh` output is unchanged, one line when a check turns red, and holds that line until 600 s after the
  last wake (injected clock).

## 6. Risks

- **Main risk: the fence is weaker than Claude Code's.** Python in the kernel can reach `gh`, `git` and
  the network without `bash()`, and the watch runs unattended for days with the user's credentials. The
  terms must say so, and the pass rules must forbid it; enforcement for real needs kernel confinement
  (§3.5). Shipping the watch without that says something the product does not hold.
- The pass and rules prompts are long and tuned for Claude Code's tools (`Read`, `ScheduleWakeup`,
  `PushNotification`); translating them to `rlm` names must keep their limits exact.
- Turn origin through the daemon's lanes: a folded notice joining a typed turn must not inherit `Typed`
  (Claude Code lifts the fence for "whatever joins" a typed turn, `mod:5579`; inferred that this
  includes background results, and prime-agent should decide this explicitly).

## 7. Open questions

1. Kernel confinement during unattended watch turns (`pa-os-sandbox`): worth it for v1, or terms-only?
2. A global guard against merging a pull request from the agent (`gh pr merge`, forge equivalents), using
   `pa_bash::forge`, for every session and not only under a watch?
3. Forges other than GitHub: Claude Code refuses them ("only works with pull requests on github.com for
   now"). Keep that, or let the binding take `glab`?
4. The `cc-start` marker: prime-agent has no cloud launch, but RLM children in worktrees
   (`pa_core::worktree`) start from a base commit. A "started without commits your folder had" note for a
   worktree child whose base is behind the parent's `HEAD` would be the local analog. Separate design.
5. Should the watch survive a daemon restart (durable wake-up) instead of `left_behind`? Claude Code
   chose not to carry it; prime-agent's sessions outlive the client, which makes surviving more natural,
   but the pins and attended/unattended state would need to be journaled and re-checked.
6. Whether the project's steward instructions should also be read from `.prime/skills/steward/SKILL.md`.

## Not read

- The 120 s background look's own code (`v29` passed to `Ds.begin`, `mod:4776`) and how it pulls the
  wake-up forward: described here from the pass prompt's "Waiting" text, not traced.
- The put-up internals (`hr`, `Ji`, `jo`), the integrity pin computation (`Ln`), and the own-branch and
  base merge checks (`Ki`, `Fi`) beyond their call sites.
- The values of the pass's own wake cause (`ft` in `mod:5051`).
