# Design: `rlm.spawn(..., agent="fork")`

Recommendation 5 of `docs/claude-code-delegation.md`: a child that inherits the parent's context
(system prompt, tools, message history) and shares its prompt cache, as Claude Code 2.1.330's fork
subagent does. Written 2026-11-21 against this checkout. Location notation for Claude Code follows
`claude-code-delegation.md` (`chunk@S:L`, `seg:L`, `@N`). Statements marked **(inferred)** were not
read directly.

## 1. What Claude Code does

**Selection and gate.** `Agent` with `subagent_type: "fork"` while the fork gate (`v6n`,
seg:123860-123882) is on, which is the default. The `fork` type (`H9`, seg:123883-123893) is
`model: "inherit"`, `permissionMode: "bubble"`, `maxTurns: 200`, tools `*`, an empty own prompt, and
never appears in the agent menu.

**What the child inherits** (chunk@330598313:1747-1764, 1886-1919):

- `override: { systemPrompt: <the parent's renderedSystemPrompt>, parentSystemPrompt: true }`: the
  parent's rendered system prompt, unchanged.
- `availableTools: Ine(parent)` plus `useExactTools: true`: the parent's exact tool pool. In the
  runner (chunk@330243223:3508, 3656) `useExactTools` also keeps the parent's thinking config
  (`thinkingConfig: ji(options, useExactTools, ...)`) and passes `stickyBetas`, so the beta headers
  match.
- `forkContextMessages: parent.messages`: the whole message list.
- `querySource: parent.options.querySource ?? <agent source>` (chunk@330598313:1898), set on the
  child's options only under `useExactTools` (chunk@330243223:3542).

**The fork's own messages** (`Cli`/`Rli`, seg:123905-123968). A copy of the parent's assistant
message that holds the `Agent` call, then one user message that answers every `tool_use` in it:

- the fork's own `Agent` call: "Fork started — that fork is you."
- a non-Agent tool that started the fork (a code tool): "This call started a fork, and that fork is
  you. The call's other work and its result belong to the parent."
- any other call: "This is the parent's call, not yours. It may not have run yet, and its result
  goes to the parent."
- then the directive (`_vt`, seg:123830-123846): "You are a worker fork. The transcript above is
  the parent's history — inherited reference, not your situation ... Execute ONE directive, then
  stop", hard rules (no `Agent` spawns, one shot), guidelines (stay in scope, restate the task in
  one line, be concise, list commit hashes). The wrapper tag and the directive prefix are two
  constants (`l6t`, `nra`) defined in a chunk that was not extracted; their text is not known.

**Model and effort** are the parent's; the call's `model` and `effort` are ignored
(chunk@330598313:1596-1620).

**No re-fork.** `Sr` (chunk@330598313:2830-2842) refuses `fork` inside a fork: "Fork is not
available inside a forked worker. Complete your task directly using your tools."
(`subagent_recursive_fork`). The directive repeats it. A fork with `isolation: "remote"` is refused.

**Permission prompts** go to the parent: `permissionMode: "bubble"`. **(inferred** from the name;
the bubble path was not traced.)

**The cache claim.** The prompt says "Forks are cheap because they share your prompt cache." What
the request builder shows:

- System prompt: the parent's rendered bytes (`renderedSystemPrompt`), not re-rendered.
- Tools: the parent's exact pool, in its order (`useExactTools`).
- Thinking config and beta headers: the parent's (`ji(..., useExactTools)`, `stickyBetas`).
- Messages: the parent's list, then the copied assistant message, then the new user message.
- Cache lifetime: `eVn` (raw seg @2376183) gives one hour only to query sources in
  `["repl_main_thread*","sdk","auto_mode","memdir_relevance"]` (plus the GrowthBook allowlist
  `tengu_prompt_cache_1h_config`, `UUe` @3166700); everything else gets five minutes. The fork's
  query source is the parent's `options.querySource` when set. Whether the main loop's options
  carry `repl_main_thread` was not traced, so whether a fork of the main thread requests with the
  same one-hour `cache_control` as its parent is **(inferred)**.

Conclusion: the code deliberately holds system prompt, tools, thinking config, betas and message
prefix equal to the parent's, so the fork's first request repeats the parent's last request as a
prefix. Whether the bytes match all the way down to the `cache_control` TTL markers is
**(inferred)**; the final serializer was not traced.

## 2. What prime-agent has

**Admission.** `rlm.spawn` (kernel `rlm/__init__.py:268`) sends host request `rlm.run`. Its one
handler is `register_run` (`session_engine/rlm_host.rs:796`), which calls
`RlmHostBridge::spawn_from_payload` (`rlm_host.rs:814`); the factory's `ports::spawn`
(`factory/executor/ports.rs:155`, call at 170) is the only other caller (codeflow callers).
`spawn_from_payload` validates kwargs (`spawn_request_from_payload`, `rlm_host.rs:905`), resolves
`agent=` (`resolve_spawn_agent`, `rlm_spawn_agent.rs:68`), applies the plan-mode, placement and
anchor gates, cuts a worktree, and calls `RlmSubagentHost::spawn` (`rlm_host.rs:883`).

**The three child hosts** (each implements `RlmSubagentHost::spawn`):

| host | where | how the child's session and requests are built |
|---|---|---|
| daemon | `SupervisorChildSessions::spawn`, `pa-daemon/src/rlm_children/host.rs:138` | depth gate, child id, name reservation, model through `resolve_child_model_allowlisted` (`host.rs:53`; the parent's model when none is asked), thinking from the parent, child dir, then `create_child` (`rlm_children/lifecycle.rs:102`) sends `DaemonCommand::Create` with a JSON `config` (`cwd`, `sessionDir`, `rlmDepth`, `parentSessionPath`, `agentDefinition` ...). The supervisor starts a new worker process. The worker opens its store (`worker/create.rs:384` `open_create_store`: an existing `sessionPath` is reopened, else a fresh file), and `agent_engine/lifecycle.rs:1211` builds the pa-core engine with `create_session`, whose system prompt comes from `build_system_prompt` (`engine.rs:1051`). The task is sent by a detached task as soon as the child is registered as an `agent_message` row `"[task from parent]\n\n{prompt}"` (`host.rs:350-465`). |
| resident in-process | `InProcessRlmHost`, `rlm_in_process/spawn.rs:22` (`admission` at 127) | builds a `SessionManager::persisted` in the child dir, `new_session` at depth+1, `create_session` in the same process, and `run_child_task` (`rlm_in_process/run.rs:38`) prompts the raw task text. |
| print runtime inline | `InlineHost::spawn`, `rlm_in_process/inline.rs:798` | children driven turn by turn by the print runtime's quiescence loop through `headless::boundary`, kickoff as a custom row. |

**What a child's first request looks like today.** System prompt: `system_prompt_breakdown`
(`prompts/system_prompt.rs`) with the depth's `session-role` tail ("Recursive agent depth: 1 (not
root)", the reply doctrine), so it differs from the parent's. Messages: none of the parent's; the
first-turn `session_context` row, then the task. Tools: `python_repl` (and the engine's own), the
same set as the parent's. Origin: `provider_adapter::prompt_cache_stream_fn` marks a child's turns
`RequestOrigin::Subagent` (the daemon's `is_child` is `rlm_depth > 0`,
`agent_engine/lifecycle.rs:1055`), so `pa-ai` `anthropic::cache_policy::decide` gives a subscriber
child five minutes against the parent's one hour.

**Seams that already exist.**

- `SessionManager::fork_from` (`session/manager/lifecycle.rs:230`) copies a session file under a
  fresh header with `parentSession` (used by `/fork`). It keeps the source's RLM depth.
- A reopened worker rebuilds the conversation from the file (`rebuilt_context_after_compaction`,
  `engine.rs:1165` for in-process; the worker store for daemon children).
- `agent_definition_in_session_file` (`agents/mod.rs:59`): a child's session file carries what it
  runs as, so a worker revived from the file (passivation wake) restores it. The fork inheritance
  follows the same pattern.
- `context_rows::announced` (`session_engine/context_rows.rs:53`): a conversation that already
  carries a full `session_context` row gets only a delta row, so a forked history does not get a
  second full context row.
- `pa_ai::conversation_cache::lifetime_ms(session_id)`: the lifetime the session's last
  main-conversation request was sent with.
- Confirmations (`features/confirm.rs`): an `Ask` goes to the asking session's own surface; a
  child's pending question is published on its own feature status (the roster shows it).

## 3. Design

### 3.1 Admission (pa-core, one place for every host)

`agent="fork"` is a reserved value of the existing `agent` kwarg, handled in
`spawn_from_payload` before `resolve_spawn_agent`; a definition named `fork` is shadowed. No new
kwarg, so the kernel wire and `rlm.run`'s kwarg allowlist are unchanged.

1. **No re-fork.** A session that is itself a fork refuses: "rlm.spawn agent=\"fork\": Fork is not
   available inside a forked worker. Complete your task directly using your tools." (Claude Code's
   text).
2. **Refused combinations.** `isolation=`, `cwd=` and the factory's `factory` kwarg are refused with
   `agent="fork"` in this change (Claude Code supports a worktree fork with a path-translation
   note; that is a follow-up). `model=` and `thinking=` are ignored, as in Claude Code: a fork runs
   the parent's model and thinking level.
3. **The seed.** The bridge holds a `ForkSource` set by `create_session` once the engine exists: the
   session's rendered system prompt, its session file, its session id, whether it is a fork, and
   its persistence (flushed before the copy). It fills a new `RlmSpawnRequest::fork:
   Option<RlmForkSeed>`: `{ parent_session_file, system_prompt, cache_retention }`, where
   `cache_retention` is the lifetime `pa_ai::conversation_cache` recorded for the parent's last
   main-conversation request (`None`: the parent is a subagent or not on Anthropic; the fork's
   default is then the parent's default).
4. The kickoff text is the fork directive (3.3), not `[task from parent]`.

### 3.2 The child's session (shared pa-core helper `session_engine::rlm_fork`)

`seed_fork_session(seed, child_dir, cwd, depth)`:

- copies the parent's session file with `SessionManager::fork_from` generalized to take the
  child's depth (the header gets `rlmDepth = parent + 1` and `parentSession = parent file`) and to
  drop entries that belong to the parent's run: `git_state` (already dropped) and the goal state
  (`thread_goal_state`, so a fork never adopts and continues the parent's goal);
- answers every tool call of the branch's last assistant message that has no result yet with a
  `toolResult` row: the spawning `python_repl` cell gets "This cell started a fork, and that fork
  is you. The cell's other work and its result belong to the parent."; any other gets Claude
  Code's "This is the parent's call, not yours ...". The parent's assistant row is persisted at
  `message_end`, before the cell runs, so the spawning cell is always in the copy;
- appends a durable custom entry `rlm_fork` with `{ systemPrompt, parentSessionFile,
  cacheRetention }`.

`fork_inheritance_in_session_file(file)` reads the newest `rlm_fork` entry back (the
`agent_definition_in_session_file` pattern). `SessionEngineConfig::fork: Option<ForkInheritance>`:

- the engine's system prompt is the inherited one, verbatim, instead of `build_system_prompt`;
- every request without its own lifetime carries the inherited one
  (`StreamRequestOptions::cache_retention`), so a subscriber's fork of the main thread requests
  with the parent's one-hour `cache_control` while staying a `Subagent` origin: no cache keepalive
  (`pa-anthropic-auth` `cache_touch` arms only for `MainThread`), its own `cache_watch` key. The
  environment overrides (`DISABLE_PROMPT_CACHING`, `FORCE_PROMPT_CACHING_5M`, the subagent TTL
  variables) still win, as `cache_policy::decide` orders them;
- the bridge's `ForkSource` says the session is a fork, which is what refuses a re-fork.

Hosts:

- **daemon**: `SupervisorChildSessions::spawn` seeds the file in the child dir and creates the
  child with `sessionPath` (the worker's existing reopen path) and `agentType: "fork"` in the
  runtime metadata; the worker's engine build reads the inheritance from the file
  (`agent_engine/lifecycle.rs`, beside `agent_definition_in_session_file`), so a passivated fork
  revived from its file keeps the parent's prompt and lifetime.
- **resident in-process**: `rlm_in_process::spawn::admission` seeds the file, opens it with
  `SessionManager::open`, and passes the inheritance in `SessionEngineConfig::fork`.
- **print inline**: refuses `agent="fork"` ("rlm.spawn agent=\"fork\" needs a daemon-backed
  session ..."). Its children are driven by the print runtime's boundary loop with custom kickoff
  rows and in-memory state; forking there needs its own change with e2e evidence (the same reason
  `CLAUDE.md` keeps the two in-process hosts separate).

### 3.3 The directive

Claude Code's `_vt` text adapted to the kernel surface: the transcript is inherited reference; one
directive, then stop; do not spawn subagents with `rlm.spawn`; one shot; the final message is the
report and reaches the parent as a `<task-notification>` (the settle's final answer, already
delivered for a child that ends without replying), so no `agent_message.send` and no report files;
the parent's goals and progress duties are not the fork's; the scope, restate, concise and
commit-hash guidelines. Wrapped in `<fork-directive>` tags (Claude Code's tag constant is unknown),
followed by `Directive: <prompt>`.

### 3.4 How the prompt cache lines up

The parent's last request before the spawn was `[system S, tools T, messages M]` and its response
was assistant `A` (the `python_repl` call that spawns). The fork's first request is
`[S, T, M, A, toolResult(cell), user(directive)]`:

- `S`: the parent's rendered prompt, verbatim (3.2). Without this the depth-1 `session-role` tail
  alone breaks the prefix at the system prompt.
- `T`: the same tool set; both sessions build `python_repl` from the same engine code and
  settings. A fork whose parent runs as an agent definition inherits that definition from the
  copied file (`agent_definition_in_session_file`), so its tool gates match too.
- `M, A`: rebuilt from the copied rows with the same conversion (`convert_to_llm`) the parent
  uses. The regression test pins this equality on the context the provider receives.
- Model and thinking: the parent's (3.1). Lifetime: the parent's (3.2).
- Breakpoints: pa-ai marks the last messages; Anthropic looks back from a breakpoint for an
  earlier cache entry, so the fork's breakpoint at the directive reads the entry the parent wrote
  at the end of `M` (the fork adds a handful of blocks).

`cache_watch` keys by session and origin, so it cannot compare the fork's first request with the
parent's; the fork's first response's `cacheRead` usage is the observable hit. Known limits, not
handled here: a feature's request transform that rewrites history per session (`pa-context`'s
tags and drops) can make `M` differ; a parent mid-compaction copies its pre-compaction file.

### 3.5 Depth, recursion, permissions

- Depth: a fork is an ordinary child one level down (`rlmMaxDepth` applies, default 2). It may
  spawn plain children below the cap, as a Claude Code fork keeps `Agent`; the directive asks it not
  to.
- Re-fork: refused in code (3.1) and in the directive. The fork flag is durable (the `rlm_fork`
  entry), so a revived fork still refuses.
- Permissions: in this change unchanged from other children (a fork's `Ask` is published on its
  own confirmation status). Claude Code's `bubble` (routing to the parent's prompt) followed in its
  own change: section 6.

### 3.6 Wire and protocol impact (`.claude/rules/security.md`)

| surface | change | class |
|---|---|---|
| kernel JSONL (protocol 6) | none: `agent` is an existing kwarg, `"fork"` a new value | backward-compatible |
| `rlm.run` host request | new accepted value; an older host answers "agent \"fork\" not found" | backward-compatible |
| ready probe | asserts `rlm.FORK_AGENT == "fork"` so a stale runtime is re-bootstrapped | probe change, no protocol bump |
| daemon wire (protocol 7) | `Create` gains nothing new: `sessionPath` and `runtimeMetadata.agentType` exist; supervisor and worker are one binary | backward-compatible |
| session file | new custom entry `rlm_fork`; readers that do not know it ignore custom entries | backward-compatible, additive |
| `RlmSpawnRequest` (pa-core pub) | new field `fork` | in-workspace API change |

## 4. Commits and tests

1. `docs: design for rlm.spawn(agent="fork")` (this file).
2. `pa-core: rlm.spawn(agent="fork") forks the parent's conversation`:
   `session_engine::rlm_fork` (seed, directive, inheritance), `fork_from_with` (depth and dropped
   entries), the engine's inherited prompt and lifetime, the daemon worker reading the inheritance
   from its file, the bridge admission and refusals, the resident host's fork, the inline host's
   refusal, and a temporary refusal in the daemon's child host. Tests:
   - `rlm_in_process::tests::a_fork_child_starts_from_the_parents_request`: a parent turn on a
     scripted provider, then a fork through `RlmHostBridge::spawn_from_payload` (the `rlm.run`
     handler's path) with a `model=` that is ignored; the child's first provider context has the
     parent's system prompt and tools, starts with the parent's last request's messages plus the
     parent's reply (compared without the local `timestamp` field, which no provider receives:
     a row rebuilt from the file carries its persist time), and ends with the directive. A
     re-fork from the child is refused with Claude Code's text. Without the change the spawn
     fails with `agent "fork" not found`.
   - `rlm_fork::tests::the_seed_answers_the_pending_cell_and_records_the_inheritance`: a dangling
     `python_repl` call in the copied branch is answered, the goal state is dropped, the header
     carries the child's depth and the parent edge, and the inheritance reads back from the file.
3. `pa-daemon: fork children through the supervisor`: the seed (named after the child, since the
   worker reopens the file and keeps its name) and a `Create` with `sessionPath`, `agentType:
   "fork"`, and the directive as the kickoff. Test:
   `spawn_name_reservation_tests::a_fork_child_is_created_over_a_copy_of_the_parents_conversation`:
   on the gated supervisor double, the fork's `Create` names a file that holds the parent's rows,
   the child's name and the `rlm_fork` entry; without the change the spawn ends before any create.
4. `pa-core, prime-agent-runtime: document agent="fork"`: `rlm.FORK_AGENT`, the `spawn` docstring,
   `core.md`'s `rlm.spawn` line, the ready probe, the golden system prompt regenerated through its
   test. Gates: `prompt_guards`, `golden_system_prompt`, ruff and the runtime unittests.

## 5. Not in this change

- Claude Code's worktree fork (`isolation="worktree"` with a path-translation message).
- The `bubble` permission routing: done since, section 6.
- The print runtime's inline host.
- A live check of the cache hit against the Anthropic API: the tests prove the request prefix
  (system prompt, tools, messages) on the provider seam; the hit itself shows in the fork's first
  response `cacheRead` usage.

## 6. Bubble permission routing

Added 2026-11-21. Claude Code's fork type is `permissionMode: "bubble"` (seg:123889); this section
ports what that mode does for a fork's permission prompts.

### 6.1 What Claude Code does

**Where the mode is applied.** `Hi` (chunk@330243223:2759-2830) derives a subagent's
`toolPermissionContext` from the parent's on every `getAppState` read (`Io`, chunk@330243223:3040;
the agent runner `GH` at 2961 passes `canRouteToLeaderDialog: toolUseContext.requestDialog !==
undefined` and the caller's `canShowPermissionPrompts`). For `agentPermissionMode === "bubble"`:

- **The mode a fork runs in.** The declared mode applies only when the parent's mode is not one of
  `bypassPermissions`/`acceptEdits`/`auto`/`plan` (`YIo`, chunk@311396776, minified): a fork of a
  parent in those modes keeps the parent's mode. A parent in `plan` or `dontAsk` hands its mode to a
  bubble child (2784: `v40 === "bubble" && (mode === "plan" || mode === "dontAsk")`). Otherwise the
  child's mode is `"bubble"`, which every permission check treats like `"default"`: `WUo`'s mode
  switch (seg:246045-246061) puts `"bubble"` with `default`/`dontAsk`/`acceptEdits`/
  `bypassPermissions`; `d0i` (seg:245622) counts it as a manual-approval mode. It is not a user
  mode: a remote session never pushes `bubble` as its `set_permission_mode` (chunk c321563043,
  minified), and a workflow or remote agent maps it to "no mode" (`Ks`, chunk@339038711:3415-3419;
  `jjt`, seg:230329).
- **Prompts are not suppressed.** `ve` (2797) is the "avoid permission prompts" verdict:
  `canShowPermissionPrompts !== undefined ? !canShowPermissionPrompts : (bubble || canRouteToLeaderDialog
  || hostApprover) ? false : isAsync`. An ordinary background agent gets
  `shouldAvoidPermissionPrompts: true` (its asks are auto-denied, `pYt`, seg:2716-2720); a bubble
  agent does not, even when async. An async agent that may prompt gets
  `awaitAutomatedChecksBeforeDialog: true` (2803): hooks and the classifier answer first, the
  dialog only after.
- **Whose dialog.** A subagent's tool-use context is built by `ito` (seg:122718-122830): it shares
  the parent's `requestDialog` (seg:122826) and `setSessionToolPermissionContext` (seg:122799), and
  reads app state through the parent's `getAppState`. So a bubble child's ask is shown on the same
  dialog surface the parent uses, which is the root REPL's for a child of a child too (each level
  copies the field). **(inferred)** The dialog is the parent's tool-use confirm queue; the queue
  item carries the child's tool use, so the user sees the child's tool and input. No separate
  "agent X asks" label was found in 2.1.330 for in-process subagents; teammates (swarm workers) do
  get one (`${name} needs permission for ${tool}`, `worker_permission_prompt`, chunk c321563043).
- **When nobody can answer.** `UUo` (seg:245849-245860): a prompt is attended only when the session
  is not non-interactive and the live context does not avoid prompts; otherwise the ask is not
  shown and the tool call is denied (print mode, `-p`). There is no further hop: the root's dialog
  is the end of the chain.
- **Always-allow.** The child's `setSessionToolPermissionContext` is the parent's (seg:122799), and
  the child's context is re-derived from the parent's state on every read (`Io`), so a "don't ask
  again" answer given on a bubbled prompt lands in the root session's rules and applies to the
  parent and every child from then on. **(inferred)** A rule saved to a settings file follows the
  same destination logic as a main-thread answer (the update path itself was not traced).

### 6.2 prime-agent today

- An `Ask` verdict (a hook's, a plugin's, a `pa-permissions` rule's) calls
  `pa_core::features::confirm_offering(session_id, ...)` (`features/confirm.rs:289`): the session's
  permission reviewer answers first (`permission_request::review`), else the question is queued on
  `session_id`'s own surface and published as that session's `confirmation` feature status. With no
  surface the answer is `Unavailable` and the call is refused.
- Daemon: every worker's engine gets the worker's feature status sink, which registers the surface
  (`SessionEngine::set_feature_status_sink`, `engine/operations.rs:14`, applied in
  `agent_engine/lifecycle.rs:1383`). A child's question waits on the child's own status; the user
  sees it only by opening the child (the roster summary carries it) and answers with
  `answer_feature_confirmation` addressed to the child (capability `feature_confirmation`).
- Resident in-process host: child engines get no status sink (`rlm_in_process/spawn.rs`
  `admission`), so a child's `Ask` ends `Unavailable` and is refused.
- Print runtime: refuses forks (3.1), and has no surface.

### 6.3 Design

**One seam in pa-core, `features::confirm`.** A session may have a *confirmation route*: where its
questions go instead of its own surface.

- `ConfirmationRequest` gains `agent: Option<String>`, the agent asking when that is not the session
  publishing the question (serialized as `agent`, omitted when `None`). The status line reads
  `waiting for your confirmation (<agent>): <action>`.
- `route_confirmations(session_id, route) -> ConfirmationRoute` registers a route while the guard
  lives. A route is `Fn(ConfirmationRequest, Duration) -> FeatureFuture<Option<ConfirmationAnswer>>`;
  `None` means the target could not be reached, and the question falls back to the session's own
  surface with the time left.
- `confirm_offering` runs the session's own permission reviewer first (Claude Code's "automated
  checks before the dialog"), then the route if one is registered, else its surface.
- `ask_confirmation(session_id, request, timeout)` puts an already-built question to `session_id`'s
  user without a second review: re-identified with a fresh id (ids are unique per process only),
  through `session_id`'s own route if it has one, else its surface. A bubbled question therefore
  goes where the parent's own question would go; a parent that is itself routed passes it on, which
  is Claude Code's "the dialog of the root" for any chain of bubbling sessions.

**Who is routed.** The engine registers the route only for a fork (`SessionEngineConfig::fork` is
set) and only when the host supplies one (`SessionEngineConfig::confirmation_route`): the policy
("a fork bubbles") is in pa-core, the hosts supply the channel. Plain children keep today's
behavior. A fork of a fork is refused (3.1), so a chain is one hop unless a future change lets other
agents bubble.

**Resident in-process host.** `admission` passes a route that calls
`ask_confirmation(parent_session_id, request with agent = child name)`. The parent engine's surface
is in the same process, so the question appears on the parent's `confirmation` status and the
parent's `answer_pending` settles the child's request.

**Daemon.** The child is another worker process. The child worker passes a route that sends a new
session-plane command to its parent (`parentActiveSessionId`, known from the create's
`runtimeMetadata`) over its supervisor link:

```json
{"type": "ask_parent_confirmation", "activeSessionId": "<parent>", "childActiveSessionId": "<fork>",
 "action": "...", "reason": "...", "remember": "Bash(npm test *)", "timeoutMs": 300000}
```

The parent worker accepts it only from one of its own fork children: it looks the child up in its
`SupervisorChildSessions` registry by active session id and takes the child's name from its own
record (the payload's claim names no label). It then runs `ask_confirmation` on its own durable
session id and answers `{"answer": "allowed" | "allowedAlways" | "denied" | "unavailable" |
"timedOut"}`. The child maps that back to `ConfirmationAnswer`; a transport failure, an unknown
child, or an older worker that does not know the command returns `None` and the question falls
back to the fork's own surface (today's behavior). The child's link timeout is the question's
timeout plus a grace, so the parent's own timeout ends the question first.

**What the user sees and answers.** The parent's `confirmation` status lists the fork's question
with `agent` set to the fork's name; the TUI's yes/no panel shows "<agent> asks:" above the action
(a client that does not know `agent` still shows the action and answers it). Answering on the
parent (`answer_feature_confirmation` to the parent) settles the fork's waiting call.

**Always-allow.** The parent's panel offers the fork's `remember` rule; taking it returns
`AllowedAlways` to the fork, whose `pa-permissions` state saves the rule exactly as for its own
question: into the project's `.prime/agent/settings.local.json` when the workspace is trusted
(other sessions, the parent among them, pick it up through the file stamp check on their next
decision), else as a session rule of the fork. Claude Code's rule lands in the root session's
context; prime-agent's local-file rule reaches the parent too, a session-only rule (untrusted
workspace) stays the fork's. Noted, not changed: making a fork's session rules the parent's would
need a cross-process rule channel.

**Not interactive.** A daemon parent always has a surface; an unwatched parent times the question
out after `CONFIRMATION_TIMEOUT` like any other. The print runtime refuses forks. A resident parent
with no surface answers `Unavailable`, and the fork's call is refused, Claude Code's
non-interactive deny.

### 6.4 Wire and protocol impact (`.claude/rules/security.md`)

| surface | change | class |
|---|---|---|
| `confirmation` feature status | each confirmation may carry `agent` | backward-compatible, additive (clients ignore unknown keys) |
| daemon wire (protocol 7) | new session-plane command `ask_parent_confirmation`, capability `parent_confirmation` | capability-gated; sent only worker to worker (one binary); an older peer answers "unknown command", which falls back |
| kernel JSONL (protocol 6) | none | unchanged |
| `pa_core::features` (pub) | `ConfirmationRequest::agent`, `route_confirmations`, `ConfirmationRoute`, `ask_confirmation` | in-workspace API change |
| `SessionEngineConfig` (pub) | `confirmation_route` | in-workspace API change |

Trust: the command is session-plane like `answer_feature_confirmation`; anyone who can reach the
socket is the user. The parent names the asking agent from its own child registry and refuses a
session that is not its fork child, so a session cannot label a question as another agent's.

### 6.5 Out of scope

- Structured questions (`rlm.ask_user`, plan approval) stay on the asking session's surface; Claude
  Code's bubble covers permission prompts.
- MCP project-server approvals: a child never asks them (`ask_project_mcp_approvals`).
- Bubbling for plain children or typed agents (`permissionMode` in a definition is not mapped to
  routing).
- The print runtime's inline host (refuses forks).

### 6.6 Implementation and tests

- pa-core `features/confirm.rs`: `ConfirmationRequest::agent`, `route_confirmations` /
  `ConfirmationRoute` / `ConfirmationRouteFn`, `ask_confirmation`, and `confirm_offering` going
  through `route_or_ask`. Test
  `features::confirm::tests::a_routed_session_asks_through_its_route_and_falls_back_when_unreachable`.
- pa-core engine: `SessionEngineConfig::confirmation_route`, registered in `create_session` only
  when `fork` is set. Resident host: `rlm_in_process/spawn.rs` `bubble_to_parent`. Test
  `rlm_in_process::tests::a_fork_childs_question_goes_to_the_parents_user`: a fork's
  `confirm_offering` appears on the parent's `confirmation` status (`agent: "forked"`, the status
  line names it), the parent's remembering answer returns `AllowedAlways` to the fork, and a plain
  child's question stays `Unavailable` with nothing on the parent. It fails without the engine's
  registration (the question never reaches the parent) and when every child is routed (the plain
  child's question times out on the parent).
- pa-types `DaemonCommand::AskParentConfirmation`; pa-daemon `parent_confirmation.rs` (the fork's
  route over the supervisor link, the parent's `ask_for_child`, the worker handler),
  `SupervisorChildSessions::fork_child_name` (the record's session file carries the fork entry),
  the engine trait's `fork_child_name`, the worker's parent lookup
  (`AgentSessionEngine::set_confirmation_parent`) and the build's route. Tests:
  `parent_confirmation::tests::the_parent_names_its_fork_child_and_refuses_any_other_session`,
  `parent_confirmation::tests::a_forks_question_is_answered_on_the_parent_over_the_link` (the
  fork's `confirm_offering` crosses a socket to a server that runs the parent's handler; with no
  parent the fork asks on its own surface),
  `spawn_name_reservation_tests::a_fork_child_is_created_over_a_copy_of_the_parents_conversation`
  (now also: the registry names its fork child, not a plain child or a stranger), and
  `protocol::tests::parent_confirmations_route_to_the_parent_session`.
- End to end, `pa-daemon/tests/fork_bubble_e2e.rs`
  `a_fork_childs_question_is_answered_on_the_parent`: the real supervisor, a parent worker whose
  kernel runs `rlm.spawn(..., agent="fork")`, and a fork worker whose kernel sends `goal.propose`
  (it asks through `features::confirm`). The question appears on the parent's `confirmation`
  status (`agent: "forked"`), `answer_feature_confirmation` on the parent declines it, and the
  fork's conversation gets the declined notice. With the worker's route not built it fails: no
  question reaches the parent. Needs the sandbox kernel venv (skips without one).
- pa-tui `session_ui/feature_confirm.rs`: `agent` parsed, "<agent> asks:" above the action.
- The print runtime's inline host (refuses forks).

### 6.7 The fork's permission mode

Claude Code's `Hi` (6.1) keeps a parent's `bypassPermissions`/`acceptEdits`/`auto`/`plan` for a
bubble child and hands it a parent's `plan`/`dontAsk`; a parent in `default` leaves the child in
`"bubble"`, which checks like `default`. Every case comes to "the fork runs in its parent's
mode" (prime-agent has no `auto`). Port:

- `ForkSource::seed` records the parent's mode as its permissions feature last published it
  (`features::session_permission_mode`; `default` when none is installed) in the seed and the fork
  entry (`ForkInheritance::permission_mode`, additive, absent in older files). Both hosts read the
  entry into `SessionEngineConfig::fork`.
- `create_session` publishes it as the session fact `session_inherited_permission_mode`.
- `pa-permissions` starts the session in it (`SessionState::inherit_parent_mode`) before an agent
  definition's narrowing; a `bypassPermissions` this session's settings disable is not taken.
- Tests: `pa-permissions` `tests::a_fork_starts_in_its_parents_mode` (with the `ask` fallback an
  edit asks and is refused without a surface in `default`, runs in a fork of a parent in
  `acceptEdits`, is refused in a fork of a parent in `plan`, whose mode fact reads `plan`; fails
  without the change: the `acceptEdits` fork's edit is refused), the in-process fork test (the
  fork's inherited fact is the parent's `acceptEdits`, a plain child has none), and the
  `rlm_fork` seed test (the mode round-trips through the fork entry the daemon worker reads).

Difference from Claude Code: its child re-derives the mode from the parent's live state on every
check, so a parent's later mode change reaches a running fork; here the fork takes the mode at
spawn and changes it on its own afterwards (a daemon fork is another process).
