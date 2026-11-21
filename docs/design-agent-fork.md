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
| daemon | `SupervisorChildSessions::spawn`, `pa-daemon/src/rlm_children/host.rs:138` | depth gate, child id, name reservation, model through `resolve_child_model_allowlisted` (`host.rs:53`; the parent's model when none is asked), thinking from the parent, child dir, then `create_child` (`rlm_children/lifecycle.rs:102`) sends `DaemonCommand::Create` with a JSON `config` (`cwd`, `sessionDir`, `rlmDepth`, `parentSessionPath`, `agentDefinition` ...). The supervisor starts a new worker process. The worker opens its store (`worker/create.rs:384` `open_create_store`: an existing `sessionPath` is reopened, else a fresh file), and `agent_engine/lifecycle.rs:1211` builds the pa-core engine with `create_session`, whose system prompt comes from `build_system_prompt` (`engine.rs:1051`). The task is sent detached after the parent's turn ends as an `agent_message` row `"[task from parent]\n\n{prompt}"` (`host.rs:350-465`). |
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
- Permissions: unchanged from other children. A fork's `Ask` is published on its own
  confirmation status, as for every child today; Claude Code's `bubble` (routing to the parent's
  prompt) is not ported in this change.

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

- Claude Code's worktree fork (`isolation="worktree"` with a path-translation message) and the
  `bubble` permission routing.
- The print runtime's inline host.
- A live check of the cache hit against the Anthropic API: the tests prove the request prefix
  (system prompt, tools, messages) on the provider seam; the hit itself shows in the fork's first
  response `cacheRead` usage.
