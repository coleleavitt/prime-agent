# How Claude Code delegates (2.1.330), and what prime-agent should take from it

Reference for prime-agent's subagent work. Read from the Claude Code **2.1.330** binary
(`~/.local/share/claude/versions/2.1.330`, a Bun standalone build) on 2026-11-21. The binary holds
about 3,500 Bun chunks, each starting with `// @bun @bytecode`; `bun_extract.py` writes only the
five largest as segments, so most delegation code was cut out chunk by chunk and deobfuscated with
`jsbeautify -d` (both re-parse checks passed for every chunk used).

Location notation:

- `@N` is a byte offset in the binary.
- `chunk@S:L` is line `L` of the deobfuscated chunk whose header starts at byte `S`.
- `seg:L` is line `L` of the deobfuscated main segment (`seg_381061297.deob.js`, header at
  381061297).

Function names are mangled per build. They are given only as search handles. Statements marked
**(inferred)** were not read directly. Companion documents: `claude-code-teams.md` (agent teams,
`SendMessage` transport, what replaced `TeamCreate`/`TeamDelete`), `claude-code-worktrees.md`,
`claude-code-2.1.329-330-flags.md`.

## 0. The short version

Claude Code does not delegate better because of one clever prompt. Five pieces work together:

1. **One tool and a typed menu.** `Agent` takes `subagent_type`. With no type it runs
   `general-purpose`. Built-in `Explore` (read-only search) and `Plan` (read-only architect) cover
   the two most common reasons to delegate. Each type in the menu comes with a `whenToUse` sentence
   and a tool summary, rendered as `- type: whenToUse (Tools: ...)`.
2. **A cheap path through `fork`.** On by default in interactive sessions. A fork gets the
   parent's rendered system prompt, the parent's exact tool list and the parent's whole message
   history, so its first request reuses the parent's prompt cache. Only a short directive is new.
   The prompt says so outright: "Forks are cheap because they share your prompt cache."
3. **Results come back on their own.** A foreground agent's final message is the tool result. A
   background agent's final message comes back as a `<task-notification>` with `<usage>`. The child
   is told: "Do NOT write report/summary/findings/analysis .md files. Return findings directly as
   your final assistant message".
4. **The prompt is about cost and the brief.** "A fresh agent costs more than it looks", "When in
   doubt, don't spawn", "brief it like the peer it is", "Never delegate understanding". There are
   explicit rules for when not to delegate and for writing the prompt, plus worked examples.
5. **Hard limits in code, not in prose.** Depth cap 3, 20 concurrent subagents (raisable to 64 by a
   flag), a budget stop, a subagent tool filter, no recursive forks, and a refusal on an unknown
   type that lists the available ones.

prime-agent has the mechanics: `rlm.spawn`, typed definitions, worktree isolation, messaging,
`<task-notification>`, `rlm.workflow`. What it lacks is everything around them: no built-in types,
no fork, a child that must reply by calling a function (or "write files" for fan-in), a full
45 KB root prompt for every child, and a prompt that lists function signatures but gives almost no
guidance on when and how to delegate.

## 1. The `Agent` tool

### 1.1 Input schema

Declared in the embedded plugin typings (`declare module 'claude-code'`, embedded file
`380595057`) and built in chunk@330598313:1056-1113:

| field | meaning (quoted from the schema text where it says it) |
|---|---|
| `description` | "A short (3-5 word) description of the task" |
| `prompt` | "The task for the agent to perform" |
| `subagent_type` | "The type of specialized agent to use for this task". Omitted means `general-purpose`. |
| `model` | `sonnet` \| `opus` \| `haiku` \| `fable`. "Takes precedence over the agent definition's model frontmatter and the configured default subagent model ... Ignored for subagent_type: "fork" — forks always inherit the parent model." In coordinator mode: "Set this only when EXPLICITLY asked by the user for a specific model, never because the task seems small, simple, or cheap". |
| `effort` | `low`..`max`. "Set this ONLY when the user, or instructions such as CLAUDE.md or a skill, explicitly ask". Behind `tengu_snappy_pelican` the field also takes `lower` / `higher`: one step from the effort the agent would otherwise use (chunk@330598313:1100). |
| `run_in_background` | "Agents run in the background by default ... Set to false only when your very next action depends on this agent's result". |
| `name` | "Makes it addressable via SendMessage({to: name}) while running." `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`. Reserved: `main`, `team-lead`, `user`, `system`, and anything shaped like an agent or session id (chunk@330598313:1066-1072). |
| `team_name` | "Deprecated; ignored. The session has a single implicit team." |
| `mode` | "Deprecated; ignored. Subagents inherit the parent session's permission mode; agent-definition frontmatter may override it." |
| `isolation` | `worktree` \| `remote` |
| `cwd` | internal schema only; the model-facing schema omits it (`Xo().omit({cwd:true})`, chunk@330598313:1082). |

Schema variants (chunk@330598313:1081-1113): `run_in_background` is removed when background agents
are disabled or when every agent is forced into the background (`tZt()`, below). `model` is removed
under `CLAUDE_CODE_SUBAGENT_MODEL_FORCE`. `effort` is removed when `CLAUDE_CODE_EFFORT_LEVEL` is set.

The result is one of three shapes (embedded `380595057`, `BuiltinToolResults.Agent`):

- `completed`: `content`, `totalTokens`, `totalToolUseCount`, `totalDurationMs`, `usage`,
  `toolStats` (reads, searches, bash calls, edits, lines added and removed), `worktreePath` and
  `worktreeBranch`, `canContinueAgent`
- `async_launched`: `agentId`, `outputFile`, `canReadOutputFile`, `sharesCwd`,
  `waitsAtPermissionPrompt`
- `remote_launched`: `taskId`, `sessionUrl`, `outputFile`

### 1.2 How `subagent_type` resolves

The call handler (`sn`, chunk@330598313:1209) runs these steps in order:

1. **Depth cap** (chunk@330598313:1228-1230). Refused when the depth reaches `PP()`:
   "Subagent nesting limit reached (depth N of M). Complete this task directly using your tools
   instead of spawning another agent." `PP()` (@320710458) is `CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH`,
   else GrowthBook `tengu_hazel_trellis`, else **3**.
2. **Teammate checks** (chunk@330598313:1265-1268). See `claude-code-teams.md`.
3. **Permission rules on the type**: a rule such as `Agent(<type>)` from settings can deny a type
   (chunk@330598313:1276-1280). An `allowedAgentTypes` list (from `Agent(a,b)` in a definition's
   `tools`) refuses other types and lists the available ones.
4. **Fork** when `subagent_type` normalizes to `"fork"` and the fork gate is on (`vr`,
   chunk@330598313:2796). It is refused with `isolation: "remote"`, and refused inside a fork:
   "Fork is not available inside a forked worker. Complete your task directly using your tools."
   (`Sr`, chunk@330598313:2830-2842).
5. **Otherwise** the type is `subagent_type ?? "general-purpose"` (chunk@330598313:1425).
   - A miss is matched case- and punctuation-insensitively (`wQ`). One match is used and logged as
     `tengu_subagent_type_normalized`.
   - Several matches are refused as ambiguous, with "Use the exact name: ...".
   - No match is refused with "Agent type 'x' not found. Available agents: ...", logged as
     `tengu_subagent_type_miss`.
   - With `general-purpose` unavailable, an omitted type is refused with "subagent_type is required:
     the general-purpose agent is not available in this session" (chunk@330598313:1416-1424).
6. **Concurrency** (`kr`, chunk@330598313:2808-2819), checked when a slot is taken. See section 4.
7. **Budget**: with `--max-budget-usd` spent: "Budget limit reached ($x spent of the $y maximum).
   New agents cannot be started." (chunk@330598313:1295)
8. **Plugin `agent.spawn` hook** (`yqo`): it may deny, rewrite the prompt, type, model or cwd, or
   background the call. Every rewrite is re-checked against permission rules
   (chunk@330598313:1514-1565).
9. **Model** (`LF`, chunk@330598313:1577; resolver `Q7o`, seg:93951). Order of precedence: the call's
   `model`, then frontmatter `model`, then `CLAUDE_CODE_SUBAGENT_MODEL`, then the parent's model
   ("inherit").
   - Inside a workflow run, a workflow env model wins (`iLe()`).
   - A model outside the `availableModels` allowlist steps down to the newest allowed model of
     the same family, else to the parent model (`d7r`).
   - Explore gets an inherit cap: when the parent's model is above `opus`, Explore runs on `opus`
     (`qJt`, `P9t="opus"`, seg:11810-11823). `CLAUDE_CODE_DISABLE_EXPLORE_INHERIT_CAP` turns the cap
     off.
10. **Effort** (`t6r`): frontmatter `effort`, then the call's `effort`. `lower` / `higher` shift one
    step (`VWt`). A fork always runs at the parent's effort (chunk@330598313:1596-1620).

### 1.3 Agent kinds

**Built-in list** (`B_t`, @383846252):

```js
function B_t(){let e=xHe();if(e==="none")return[];if(e==="coordinator"){...return getCoordinatorAgents()}
  let o=[$U];if(!as())o.push(A5n);if(!rDn()){...o.push(CLAUDE_AGENT)}if(t9())o.push(GL,TAe);
  if(FJ())o.push(iZt);if(s.CLAUDE_CODE_ENTRYPOINT!=="sdk-ts"&&...!=="sdk-cli")o.push(C5n);return o}
```

| type | where | tools | model | notes |
|---|---|---|---|---|
| `general-purpose` (`$U`) | seg:3352-3378 | `*` | default resolution | Always present unless `CLAUDE_AGENT_SDK_DISABLE_BUILTIN_AGENTS` is set in a non-interactive session (`xHe()`, @383110782). Its system prompt is quoted in section 6. |
| `statusline-setup` (`A5n`) | seg | Read, Edit | | Omitted in safe mode (`as()`, @310676552). |
| `claude` (`CLAUDE_AGENT`) | chunk `dkexdx1w` | `*` | | Catch-all used as the agent view's (FleetView's) default. Omitted when the agent view is disabled (`CLAUDE_CODE_DISABLE_AGENT_VIEW`, `disableAgentView`, @321311379). |
| `Explore` (`GL`) | seg:11785-11806 | all but Agent, Artifact\*, ExitPlanMode, Edit, Write, NotebookEdit | inherit, with the opus cap | `omitClaudeMd: true`. Prompt: "file search specialist ... READ-ONLY MODE ... fast agent ... spawn multiple parallel tool calls". |
| `Plan` (`TAe`) | seg:11881-11895 | same as Explore | inherit | `omitClaudeMd: true`. The prompt ends with a required "### Critical Files for Implementation" list. |
| web-fetch (`iZt`) | @383845200 | WebFetch only | haiku when `tengu_nimble_wren` (default on) and the conditions hold, else inherit | `maxTurns: 15`. Stands in for WebFetch when the main loop lacks it. |
| `claude-code-guide` (`C5n`) | @383813833 | Read, Glob, Grep (or Bash find/grep), WebFetch, WebSearch | haiku | `permissionMode: "dontAsk"`. Its `whenToUse` says to continue a running or finished guide through `SendMessage` instead of spawning a new one. Not added for SDK entry points. |
| `worker` (coordinator only) | @342135047 | `*` | | `maxTurns: 500`, `permissionMode: "bubble"`. The only agent in coordinator mode. |
| `fork` (`H9`) | seg:123883-123893 | `*` (the exact parent pool) | `inherit` | `maxTurns: 200`, `permissionMode: "bubble"`, empty own prompt. Not in the menu; selected only by name. |

Explore and Plan are on unless `CLAUDE_CODE_DISABLE_EXPLORE_PLAN_AGENTS` is set (`X3t`,
@381263388). For Explore and Plan the result mapper returns only the content, with no `agentId`,
continue hint or `<usage>` trailer: they are one-shot (`G1n=new Set(["Explore","Plan"])`,
chunk@315957028; chunk@330598313:2764).

There is **no built-in verifier**. Verification lives in custom definitions and in the
coordinator prompt: "When calling Agent, prefer a specialized `subagent_type` when the task matches
its described trigger (e.g. a reviewer, verifier, or planner" (@320743651). The workflow prompt adds
"adversarially verify" patterns.

**Custom definitions** come from `.claude/agents/*.md` (user and project), plugins, SDK or `--agents`
(`flagSettings`) and managed policy (`Lbs`, @383850611).
- Later sources win in the order built-in, plugin, user, project, flag, policy (**inferred** for the
  middle four from the merge order `[flag-with-isEnabled, o, r, g, y, flag, policy]`).
- Duplicate names are logged.

The parser (`aPn`, @383855636) reads:

- `name`, `description` (becomes `whenToUse`), `tools`, `disallowedTools`
- `model` (`inherit` allowed), `effort`, `permissionMode`, `maxTurns`, `autoCompactWindow`,
  `cacheTtl`
- `background` (`true` makes the agent always async), `omitClaudeMd`
- `memory`: `user` \| `project` \| `local`; it adds Write, Edit and Read to `tools` and appends the
  memory prompt
- `isolation`: `worktree` \| `remote`
- `skills`, `initialPrompt`, `mcpServers`, `hooks`, `color`
- the observer keys `observer`, `observerMessage`, `observeSubagents`, `observeToolResults`

The Markdown body **is** the agent's system prompt (`getSystemPrompt` returns the body, plus the
memory section).

### 1.4 Fork

The fork gate is `v6n()` (seg:123860-123882):

```js
if(R3e())return"disabled"; if(Vp().forkSubagentDisabled)return"disabled";
if(CLAUDE_CODE_FORK_SUBAGENT===false)return"disabled";
if(CLAUDE_CODE_FORK_SUBAGENT!==true && Se() && Ht("tengu_federated_ullman",false))return"disabled";
return CLAUDE_CODE_FORK_SUBAGENT===true?"env":"default";   // logs tengu_fork_subagent_enabled
```

So fork is **on by default**. GrowthBook `tengu_federated_ullman` can turn it off for
non-interactive sessions (`Se()` is the non-interactive check, **inferred** as in the teams
document).

What the fork gets (chunk@330598313:1747-1764, 1907-1919):

```js
if (v32 /* fork */) {
  xt = v34.renderedSystemPrompt ?? Rye({...parent's system prompt pieces...});
  Oe = Rli(prompt, Cli(assistantMessage, {description, prompt}, ...), toolUseId);
}
...
override: v32 ? { systemPrompt: xt, parentSystemPrompt: true } : ...,
availableTools: v32 ? Ine(v34) : zr,
forkContextMessages: v32 ? v34.messages : undefined,
...v32 && { useExactTools: true },
```

- **Messages.** The parent's full message list. Then a copy of the parent's assistant message that
  holds the `Agent` call (`Cli` rewrites the call's input to `subagent_type: "fork"`). Then one user
  message (`Rli`, seg:123940-123968) that answers each `tool_use` in that message:
  - the fork's own call is answered "Fork started — that fork is you."
  - any other call is answered "This is the parent's call, not yours. It may not have run yet, and
    its result goes to the parent."
  - then comes the directive, wrapped by `_vt` (seg:123830-123846).
- **Prompt cache.** Same system prompt bytes, same tool list (`useExactTools`) and the same message
  prefix, so the first request reads the parent's cache. The Agent prompt states it: "A fork beats
  a fresh subagent for this — it inherits context and shares your cache. Forks are cheap because
  they share your prompt cache." **(inferred:** that the bytes match exactly enough for a cache hit
  depends on the request builder, which was not traced; the code's evident intent and the prompt
  claim it.)
- **Model and effort**: always the parent's. `model` and `effort` are ignored.
- **Re-delegation**: refused in code (`Sr`, "subagent_recursive_fork") and in the directive:

```
You are a worker fork. The transcript above is the parent's history — inherited reference, not
your situation. You are NOT a continuation of that agent. Execute ONE directive, then stop.
Hard rules:
- Do NOT spawn subagents with the Agent tool. The "default to forking" guidance is for the parent;
  you ARE the fork, execute directly.
- One shot: report once and stop. No follow-up questions, no proposed next steps, no waiting ...
Guidelines (your directive may override any of these):
- Stay in scope. Other forks may be handling adjacent work ...
- Open with one line restating your task, so the parent can spot scope drift at a glance.
- Be concise ... - If you committed changes, list the paths and commit hashes in your report.
```

- **Permission mode**: `bubble`, so permission asks go up to the parent. **(inferred** from the
  name and from `f4a`; the bubble path itself was not traced.)
- **Worktree**: a fork with `isolation: "worktree"` gets an extra message (`xli`, seg:123975)
  translating the inherited paths to the worktree root.
- **Cannot be remote**: "a remote session cannot inherit the conversation context".

### 1.5 Foreground, background, worktree, remote, name

`ao()` (chunk@330598313:333-347) decides:

```js
const v25 = isCoordinator && !teammate || forceAsync || !headlessOrTeammate && wantsBackground !== false;
const v27 = wantsBackground === true || agent.background === true || !isWebFetchAgent(agent) && v25;
return { shouldRunAsync: isRemote || v27 && !backgroundTasksDisabled, ... };
```

- **Default is background.** `run_in_background: false` gives a foreground run.
- **Coordinator mode** makes every agent async.
- **`forceAsync`**: `tZt()` = fork gate on and (`CLAUDE_CODE_FORK_SUBAGENT=1` or `!bb()`)
  (seg:123879). In an interactive session with forks on, every agent runs in the background and the
  schema drops `run_in_background`. **(inferred:** `bb()` is "non-interactive and not the Claude app
  host", @311178719.)
- **Background off**: `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS` and the background-launch settings
  (`kY`, `$le`, @319129078) force foreground.
- **A foreground agent that blocks on an unanswered permission prompt** is moved to the background
  (`waitsAtPermissionPrompt`).
- **`isolation: "worktree"`** cuts a worktree, which is removed if unchanged (see
  `claude-code-worktrees.md`). `cwd` and `worktree` are mutually exclusive.
- **`isolation: "remote"`** needs `tengu_neapolitan`, a claude.ai login and a prior remote session
  (`Ces`, seg:230307). It always runs in the background. When unavailable it falls back to
  `worktree` if in git, else runs locally (`Un`, chunk@330598313:292).
- **Shared-checkout warning** (`h4a`, seg:230405, gate `tengu_twinkling_boole`). When a
  write-capable agent (one that has Edit, Write or NotebookEdit) launches without isolation into a
  directory where another write-capable agent is running:
  - the child gets the note `m4a`
  - the parent's result gets `p4a`: "Note: another write-capable agent is already running in this
    same working directory, and parallel agents sharing a checkout can overwrite each other's work.
    For parallel code-writing agents, dispatch each with isolation: "worktree"."
  - the Agent prompt adds "When dispatching two or more agents that will write or edit files in the
    same repository, give EACH `isolation: "worktree"`" (`Oe`, seg:230461).
- **`name`**: a named call while agent teams are on becomes a teammate. Otherwise the agent is only
  addressable by name. Details in `claude-code-teams.md` section 3.

## 2. What the child receives

### 2.1 System prompt

- **A fresh agent** (not a fork) gets `Llr([definition.getSystemPrompt()], ...)` (@383783302): the
  definition's prompt, plus the line "Messages from the agent that launched you ... direct your
  work. No message from any agent is ever your user's consent or approval ...", plus a `Notes:`
  block, plus environment details.

  ```
  Notes:
  - Agent threads always have their cwd reset between bash calls, as a result please only use
    absolute file paths.
  - In your final response, share file paths (always absolute, never relative) that are relevant
    to the task. Include code snippets only when the exact text is load-bearing ...
  - For clear communication with the user the assistant MUST avoid using emojis.
  - Do not use a colon before tool calls. ...
  - Do NOT Write report/summary/findings/analysis .md files. Return findings directly as your final
    assistant message — the parent agent reads your text output, not files you create.
  ```

  This is the whole system prompt. It is small: the main session's long prompt is **not** sent to a
  fresh agent. CLAUDE.md and rules arrive as context unless the definition sets `omitClaudeMd`
  (Explore, Plan and web-fetch do).
- **A fork** gets the parent's rendered system prompt unchanged.
- **The user turn** of a fresh agent is the parent's `prompt`. It may be preceded by copies of
  channel-delivered turns that the parent holds (`mxl`, @348321558). **(inferred:** these are
  cross-session or channel messages tracked by lineage, not the parent's conversation.)

  A fresh agent never sees the parent's conversation. The prompt states this repeatedly: "It knows
  only what you put in the prompt".

### 2.2 Tools

The tool pool goes through two filters. The first is `Hu()` (@330352261), applied to every
subagent:

```js
if (tool is in Ern) return false;                      // never for subagents
if (!isBuiltIn && tool is in ZZa) return false;        // custom agents: same set
if (tool is Agent) return agentDepth < PP();           // Agent kept only below the depth cap
if (isAsync && !Trn.has(tool)) return isTeammate && sel.has(tool);   // async allowlist
```

- `Ern` (@320727862) holds, as resolved from the constants (**inferred** where a mangled name
  collides): ExitPlanMode (kept in plan mode), EnterPlanMode, AskUserQuestion, the account memory
  tools, ConnectGitHub, OfferChromeSetup, propose_skills, WrapUp, WaitForMcpServers,
  RefreshMcpTools, Workflow (external builds), ScheduleWakeup, ReadNotifications, SetGoal,
  PauseGoal, GetGoal, PublishPlugin, EndConversation, the continue-in-projects and MCP-resume tools,
  AppifactRepl.
- `Trn` is the allowlist for background agents: Read, WebSearch, TodoWrite, Grep, WebFetch, Glob,
  Bash/PowerShell, Edit, Write, NotebookEdit, Skill, StructuredOutput, ToolSearch,
  Enter/ExitWorktree, REPL, Poll, Yield, LSP, Monitor, TaskStop, SendMessage, Artifact, plugin and
  skill search. MCP tools pass earlier (`qf(x)`).

The second filter is `zH()` (@330357936), the definition's `tools` / `disallowedTools`:
- `*` means everything that is left.
- `Agent(type1,type2)` restricts which types this agent may spawn.
- A list that resolves to nothing is refused: "Agent 'x' would be spawned with zero tools —
  refusing." (`tengu_subagent_zero_tools`).
- When depth removes `Agent`, it is reported as `agentToolRemovedByDepth`.

So **a subagent can spawn subagents** until depth 3, and the general-purpose prompt asks it not to
pass the whole job on: "You are already the dedicated agent for this task. Do the work directly —
do not re-delegate your entire assignment to another single subagent." Explore and Plan cannot
spawn at all.

### 2.3 Permission mode

Subagents inherit the parent's mode. Frontmatter `permissionMode` may only narrow it in some cases
(`f4a`, seg:230335: under `auto` only a `plan` declaration takes effect). Fork and worker use
`bubble`. The `mode` input is deprecated and ignored.

## 3. How results come back

- **Foreground**: the agent's final text is the tool result, followed by a trailer:
  `agentId: x (use SendMessage with to: 'x', summary: '<5-10 word recap>' to continue this agent)`
  and `<usage>subagent_tokens: N\ntool_uses: N\nduration_ms: N</usage>`. Explore and Plan get no
  trailer. An empty result becomes "(Subagent completed but returned no output.)"
  (chunk@330598313:2753-2790).
- **Background**: the launch result says (chunk@330598313:2734-2743):

  > Async agent launched successfully. ... The agent is working in the background. You will be
  > notified automatically when it completes. You know nothing about its results until that
  > notification arrives — do not report, assume, or predict them ... Do not duplicate this agent's
  > work ... Do NOT Read or tail this file via the shell tool — it is the full subagent JSONL
  > transcript and reading it will overflow your context.

  The end arrives as a `<task-notification>` with `<task-id>`, `<status>`
  (`completed|failed|killed|blocked`), `<summary>`, `<result>` and
  `<usage><subagent_tokens/><tool_uses/><duration_ms/></usage>` (format documented to the
  coordinator at @320743002).
- **`SubagentHandback`**: a tool through which a subagent can hand in its report. "One report per
  result". Auto mode reviews the report, and a flagged report carries a security warning
  (`handback: send|flagged|withheld`, chunk@315957028). `tengu_purring_pine` makes the handback end
  the turn.
- **Continue**: `SendMessage({to: agentId or name})` resumes the agent from its transcript with its
  context intact (chunk@330501648 is the resume path). Stopped and finished agents can be resumed.
  After a user Stop, resuming is gated by `tengu_gleaming_spindle` / `tengu_tender_feather`.
- **`ListAgents`** lists addressable agents, including cross-session ones when
  `tengu_harbor_kite` is on. **`TaskStop({task_id})`** stops one.
- **The output file** is the full JSONL transcript, and the prompt forbids reading it.

## 4. Concurrency, depth, budgets, Workflow

| limit | value | where |
|---|---|---|
| spawn depth | `CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH`, else `tengu_hazel_trellis`, else **3** | `PP`, @320710458 |
| concurrent subagents | `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS`, else **20** (`WHt`, seg:175018). Above 20 the cap is `tengu_valiant_reef` when it is an integer in (20, 1000], clamped to 64. Remote and cowork sessions stay at 20. `tengu_amber_kestrel` removes the cap; ultracode is exempt. | `kr` / `_r`, chunk@330598313:996-1010, 2808-2819 |
| refusal text | "Concurrent subagent limit reached. You can run N subagents at once. Do not retry." | same |
| budget | `--max-budget-usd` stops new agents | chunk@330598313:1295 |
| per-agent token budget note | `tengu_streamed_bumblebee`: the prompt gains "Each agent you launch has a budget of {N} tokens" | `br`, chunk@330598313:979 |
| fork turns | 200 (40 in a variant `Tli`) | seg:123883 |
| workflow concurrency | `CLAUDE_CODE_WORKFLOW_MAX_CONCURRENT_AGENTS`, else `min(16, max(2, cpus - 2))` | chunk@339038711:1595, 1889 |
| workflow agent cap | 1000 `agent()` calls per run | @339071753 |
| workflow token budget | `budget.total`: stops further `agent()` calls when spent | same |
| workflow size warning | 25 agents or 1.5M tokens, from `tengu_ochre_gantry`, the `workflowSizeGuideline` setting, or `CLAUDE_CODE_WORKFLOW_SIZE_WARNING_{AGENTS,TOKENS}`; suppressed under ultracode | `QV`, @322308252 |

**Workflow** (`Workflow` tool; prompt at @353637571):
- Gates: the org policy `allow_workflows`, `CLAUDE_CODE_DISABLE_WORKFLOWS`, the `enableWorkflows`
  setting, `CLAUDE_CODE_WORKFLOWS`, and `tengu_workflows_enabled` (default on). It is **default-on
  except on the Pro plan** (`defaultOn: ar()!=="pro"`, @315917497).
- The tool returns a task id at once; the end arrives as a `<task-notification>` whose `<usage>`
  includes `<agent_count>` and per-agent done, error, skipped and empty counts (@332368691).
- Opt-in rule, quoted:

  > ONLY call this tool when the user has explicitly opted into multi-agent orchestration.
  > Workflows can spawn dozens of agents and consume a large amount of tokens; the user must request
  > that scale, not have it inferred. Explicit opt-in means one of: the keyword "ultracode" ...;
  > Ultracode is on for the session ...; the user directly asked ... in their own words ...; a skill
  > or slash command whose instructions tell you to call Workflow; a specific named or saved
  > workflow. For any other task — even one that would clearly benefit from parallelism — do NOT
  > call this tool. Use the Agent tool ... or briefly describe what a multi-agent workflow could do
  > and how much it would roughly cost, and ask the user whether to run it.

- The keyword `ultracode` in a typed prompt adds a `workflow_keyword_request` attachment
  (`tengu_workflow_keyword`): "The user included the keyword "ultracode", opting this turn into
  multi-agent orchestration — use the Workflow tool to fulfill the request." (@387118683). The
  `workflowKeywordTriggerEnabled` setting turns this off.
- Standing ultracode (`ultracode` setting, `/effort ultracode`): "optimize for the most exhaustive,
  correct answer — not the fastest or cheapest. Use the Workflow tool on every substantive task;
  token cost is not a constraint."
- Either trigger auto-loads the `workflow-authoring` skill
  (`tengu_workflow_authoring_skill_autoload`, chunk@357814244).
- Workflow agents get their own prompt: "Your final text response is returned **verbatim** as a
  string to the calling script" (@339072790).

## 5. `tengu_*` gates around delegation

Gates read with a default (events are not listed):

| gate | default | effect |
|---|---|---|
| `tengu_hazel_trellis` | 3 (number) | subagent spawn depth |
| `tengu_valiant_reef` | unset (number) | raises the concurrent-subagent cap above 20, up to 64 |
| `tengu_amber_kestrel` | false | removes the concurrency cap |
| `tengu_federated_ullman` | false | disables fork in non-interactive sessions |
| `tengu_peppy_starlight` (env `CLAUDE_CODE_PEPPY_STARLIGHT`) | true | coordinator prompt adds "An agent handed your hypothesis tends to return it confirmed. For an independent check, give it the problem, not your conclusion." (seg:93931, p2) |
| `tengu_twinkling_boole` | false | worktree advice for parallel writers and the shared-checkout notes `m4a` / `p4a` |
| `tengu_snappy_pelican` (env `CLAUDE_CODE_SNAPPY_PELICAN`) | false | `effort: "lower"/"higher"` and the "fan out at effort lower" advice (seg:94081) |
| `tengu_streamed_bumblebee` (+`_text`) | env | per-agent token-budget sentence in the Agent prompt |
| `tengu_neapolitan` | false | `isolation: "remote"` available |
| `tengu_nimble_wren` | true | web-fetch agent on haiku |
| `tengu_humming_moth` | false | strip widget and visualize MCP tools from subagents |
| `tengu_velvety_sprout` | false | preserve tool-use results in subagents |
| `tengu_quizzical_piglet` | false | on resume from a coordinator or peer, re-check permission rules on the Agent tool and type |
| `tengu_purring_pine` | true | `SubagentHandback` ends the subagent's turn |
| `tengu_gleaming_spindle` / `tengu_tender_feather` | false | resume background agents after the user pressed Stop |
| `tengu_eager_oasis` | config `{mode: off\|shadow\|on, moves:[...]}` | moves subagents between models by lead and agent (**inferred** from schema and the `tengu_subagent_model_move` event) |
| `tengu_workflows_enabled` | true | Workflow tool available |
| `tengu_ochre_gantry` | `{}` | workflow size-warning thresholds or off |
| `tengu_jade_compass` | true | Workflow input coercion and repair |
| `tengu_amber_ledger` | (safe read) | workflow runner setting, not traced |
| `tengu_amber_flint`, `tengu_harbor_kite` | true | agent teams and cross-session messaging (`claude-code-teams.md`) |

Environment switches: `CLAUDE_CODE_FORK_SUBAGENT`, `CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH`,
`CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS`, `CLAUDE_CODE_SUBAGENT_MODEL[_FORCE]`,
`CLAUDE_CODE_SUBAGENT_EFFORT`, `CLAUDE_CODE_DISABLE_EXPLORE_PLAN_AGENTS`,
`CLAUDE_CODE_DISABLE_EXPLORE_INHERIT_CAP`, `CLAUDE_AGENT_SDK_DISABLE_BUILTIN_AGENTS`,
`CLAUDE_CODE_DISABLE_BACKGROUND_TASKS`, `CLAUDE_CODE_WORKFLOWS`,
`CLAUDE_CODE_WORKFLOW_MAX_CONCURRENT_AGENTS`, `CLAUDE_CODE_COORDINATOR_FORCE_WORKER_INHERIT_MODEL`.

**Plan-level switch, not a flag:** on the **Pro** plan (`Xwe()`, seg:230241) the Agent prompt
replaces its "When to use" with "**Do not spawn agents unless the user asks.** Each spawn starts
cold and re-derives context you already have — it's the expensive path on this plan. A task with
"multiple angles," "thorough," or several parts is not a request to spawn" (`V$o`, seg:230442).
`CLAUDE_CODE_WITTY_DEWDROP` forces the same text. Workflows are also default-off on Pro. Claude Code
tunes delegation by what the user pays for.

**What replaced teams.** `TeamCreate` and `TeamDelete` are in the removed-tools set. Every session
now has one implicit team, created at startup when agent teams are on. A named `Agent` call becomes
a teammate, and `SendMessage`, `ListAgents` and `TaskStop` cover the rest
(`claude-code-teams.md` sections 0-4). For ordinary work, the fork plus background-by-default plus
`SendMessage` continuation took over what teams used to provide.

## 6. The prompt side

The `Agent` description is assembled by `_4a` (seg:230453-230664). Its text depends on the model:
- `C0()` picks the **lean** variant, `leanPrompt ?? ome(model)` (@315862564). The lean variant is
  the one in this session's own tool list.
- Coordinator mode gets a third, shorter variant.

Sections:

- **Header**: "Launch a new agent to handle complex, multi-step tasks. Each agent type has specific
  capabilities and tools available to it. Available agent types are listed in <system-reminder>
  messages" (the menu is a reminder attachment, so the tool description stays byte-stable for
  caching). Then: "specify a subagent_type to select an agent: `"fork"` forks yourself ...; any
  other type — or omitting it — starts a fresh agent (general-purpose by default)."
- **When to use** (lean variant: `GHn`, seg:93938):

  > A fresh agent costs more than it looks. It knows only what you put in the prompt, and you see
  > only the summary it sends back — both handoffs drop detail ... Its mistakes come back in the same
  > confident register as its findings, and an agent handed your hypothesis tends to return it
  > confirmed. Several at once spend tokens in a burst the user didn't ask for. ...
  > Reach for this when you have independent work to run in parallel, when the user asks for a side
  > quest that shouldn't block your main thread, or when answering would mean reading across several
  > files — delegate that and you keep the conclusion, not the file dumps.
  > Do the work yourself when it is a handful of tool calls or a lookup whose target you already
  > know ... When in doubt, don't spawn.
  > When you do spawn one, brief it like the peer it is ...

- **When to fork** (full variant, fork on; `$e`, seg:230461-230475): "Fork yourself ... when the
  intermediate tool output isn't worth keeping in your context. The criterion is qualitative — "will
  I need this output again" — not task size. Fork open-ended questions. If research can be broken
  into independent questions, launch parallel forks in one message. ... Forks are cheap because
  they share your prompt cache." Plus **Don't peek** (do not read the output file), **Don't race**
  (never fabricate results), and **Writing a fork prompt** ("the prompt is a *directive* — what to
  do, not what the situation is").
- **Writing the prompt** (`qe`): "Brief the agent like a smart colleague who just walked into the
  room ... Explain what you're trying to accomplish and why. Describe what you've already learned or
  ruled out. ... Lookups: hand over the exact command. Investigations: hand over the question ...
  Terse command-style prompts produce shallow, generic work."
- **When not to use** (full variant, fork off): "If the target is already known, use the direct
  tool: Read for a known path, Grep for a specific symbol".
- **Usage notes**:
  - "Trust but verify: an agent's summary describes what it intended to do, not necessarily what it
    did."
  - background by default, with **Foreground vs background** and **Don't race**
  - "If the user specifies that they want you to run agents "in parallel", you MUST send a single
    message with multiple Agent tool use content blocks"
  - "If the agent description mentions that it should be used proactively, then you should try
    your best to use it"
  - "Clearly tell the agent whether you expect it to write code or just to do research"
- **Never delegate understanding** (seg:230660): "Don't write "based on your findings, fix the
  bug" ... Write prompts that prove you understood: include file paths, line numbers, what
  specifically to change."
- **Examples**: a ship-readiness audit (forked or fresh), a mid-wait "is it done?" answered with
  status, and a second-opinion review via a named reviewer type whose prompt carries full context.
- **Session-lifetime note** (`it`): a background agent keeps a hosted session alive only while it
  is working, so long commands should run in the foreground with a timeout.

Other delegation text:
- **General-purpose system prompt** (`$4o`, seg:3352): "You are an agent for Claude Code ...
  Complete the task fully—don't gold-plate, but don't leave it half-done. When you complete the
  task, respond with a concise report ... the caller will relay this to the user", followed by
  strengths, guidelines, and "do not re-delegate your entire assignment".
- **Explore** (`lrr`, seg:11752): read-only rules, then "You are meant to be a fast agent ...
  spawn multiple parallel tool calls". `whenToUse` (full): "Fast read-only search agent for locating
  code ... Do NOT use it for code review, design-doc auditing, cross-file consistency checks, or
  open-ended analysis — it reads excerpts rather than whole files". The caller states breadth:
  "quick" / "medium" / "very thorough".
- **Plan** (`frr`, seg:11826): architect, read-only, ends with "Critical Files for Implementation".
- **Reminders**: the agent-type menu; `m4a` / `p4a` (another write-capable agent in this directory);
  the background launch text; `<task-notification>`; the workflow keyword and ultracode reminders;
  the Workflow opt-in rule.

## 7. prime-agent today

Checked against this checkout on 2026-11-21. Structural claims come from
`codeflow cfg --callers 2`.

| topic | prime-agent | Claude Code |
|---|---|---|
| entry point | `rlm.spawn(prompt, *, name, model, thinking, agent, isolation, cwd)` in the kernel (`core.md:59`); always returns at once | `Agent` tool; foreground or background |
| who resolves a type | `resolve_spawn_agent` (`session_engine/rlm_spawn_agent.rs:68`), called only from `rlm_host::spawn_from_payload` (rlm_host.rs:838; callers `register_run` rlm_host.rs:802 and the factory's `ports::spawn` ports.rs:170) | `sn` in the Agent tool |
| default type | none: no `agent` means a plain child with the full harness prompt | `general-purpose` |
| built-in types | none; `AgentSource` is `Project`, `User`, `CliArg` (`agents/definition.rs:17-26`) | general-purpose, Explore, Plan, web-fetch, claude-code-guide, statusline-setup, claude, fork |
| unknown type | refused with the known types (rlm_spawn_agent.rs:80-91); no fuzzy match | fuzzy single match, ambiguous refusal, list |
| frontmatter honored | `tools` / `disallowedTools` only for Bash, Agent and SendMessage (host-request gate, `agents/policy.rs`); model, effort, isolation, memory, skills, maxTurns, initialPrompt; `permissionMode`, `hooks`, `mcpServers` ignored (definition.rs:6-9) | all of them, plus `omitClaudeMd`, `background`, `autoCompactWindow`, `cacheTtl` |
| child system prompt | `build_system_prompt` → `system_prompt_breakdown`: the same core/usage/opinionated/packages layers as the root (core.md is 45 KB), plus a `session-role` tail (`session_role_section`, system_prompt.rs:279, called only from `system_prompt_breakdown` line 215) | a short task prompt and notes; the long main prompt is not sent |
| child context | none of the parent's messages | the same, except `fork` inherits everything |
| fork | none | default on, shares the cache |
| depth | `rlmMaxDepth`, default **2** (`rlm_host.rs:426`) | 3 |
| concurrent children | no cap on `rlm.spawn` (factory runs have `max_children`) | 20 (up to 64) |
| result delivery | the child is told to "reply explicitly with `await agent_message.send(message, receiver_role="parent")`" (system_prompt.rs:319); a child that ends without replying arrives as `<task-notification>` with the settle's final answer | the final message is the result, always |
| fan-in advice | "Have children write files and read those files for fan-in." (usage.md:34) | "Do NOT Write report/summary/findings/analysis .md files." |
| continue | `rlm.send_message` / `agent_message.send` wakes a settled child | `SendMessage` |
| usage in the notice | `subagent_tokens` / `tool_uses` in `<usage>` | same, plus `duration_ms` and tool stats |
| shared-checkout warning | none | `m4a` / `p4a` |
| workflow | `rlm.workflow` mirrors Workflow: same opt-in rule (core.md:152), `min(16, cpus-2)` concurrency (workflow_script.py:1196; CC uses `max(2, ...)`), 1000-agent cap; no token budget, no size warning | as in section 4 |
| coordinator | ported, off (`session_engine/coordinator.rs`) | unreleased, off |
| prompt guidance | `core.md` "Subagents": a signature list; usage.md:17 "assigns independent substantive tasks to separate workers"; usage.md:35 "Delegate parallel context-heavy research or independent implementation; do a single known lookup, edit, or command inline." | sections 6 and 1 above |

## 8. Why Claude Code delegates better

1. **Delegating is cheap, so the model does it.** A fork costs the directive plus whatever the
   fork reads. In prime-agent every child starts cold: the 45 KB harness prompt plus whatever
   context the parent remembers to restate. The static prefix is cached across sessions
   (`cached_prefix_is_stable_across_sessions`), but the conversation is not inherited. Nothing tells
   the model that a child is cheap, and nothing makes it cheap.
2. **Typed defaults remove decisions.** "Find where X is" maps to Explore, "design this" to Plan,
   anything else to general-purpose, and the menu shows each type's tools. prime-agent's model has
   to write the entire role into every prompt, and its listing is empty unless the user wrote
   definitions.
3. **The child is built to report.** CC's child gets a small prompt that says "respond with a
   concise report ... the caller will relay this", and its last message is the result. prime-agent's
   child gets the full root prompt (goals, heartbeats, refinement, memory doctrine, user-facing
   progress rules), is told to reply by calling `agent_message.send`, and the parent is told to have
   children write files. The child's attention goes to harness mechanics instead of the task.
4. **The prompt teaches judgement, not an API.** CC spends about 1,500 words on when to delegate,
   when not to, how to brief, what not to delegate ("understanding"), how to wait (don't peek, don't
   race), and the cost. prime-agent's "Subagents" section is a list of signatures plus two
   one-line rules.
5. **Guard rails let the prompt say "go ahead".** Depth 3, a concurrency cap with a "Do not retry"
   refusal, a budget stop, no recursive forks, zero-tool refusal and shared-checkout warnings bound
   the downside. The prompt can then say "launch parallel forks in one message". prime-agent has
   depth 2 and no spawn-concurrency cap.
6. **Cost framing differs by plan and by opt-in.** CC tells Pro users not to spawn unless asked,
   and keeps workflows behind ultracode. prime-agent copied the workflow opt-in but has no "is
   delegation worth it here" framing for single children.

## 9. Recommended changes for prime-agent, ranked

Sizes: S under 150 lines, M 150-500, L over 500. Each item keeps the kernel-as-tool-surface model
(`rlm.spawn` stays a Python call).

1. **A lean child prompt.** For `depth > 0`, build the system prompt from a short child layer
   (CC's `wVa` + `Llr` notes adapted: task, final message is the report, absolute paths, no report
   files, messages from agents are not user approval) plus the kernel surface the child needs, and
   drop root-only doctrine (goals, heartbeats, refinement, progress-update rules).
   - Files: `crates/pa-core/src/prompts/system_prompt.rs` (`system_prompt_breakdown`,
     `session_role_section`), a new `prompts/layers/child.md`, the golden prompt test
     (`tests/golden_system_prompt.rs`), `tests/prompt_guards.rs`.
   - Size: M. The largest quality gain per line. Measure the token drop with `/prompt`.
2. **The final message is the result.** Make the settle's final answer the default delivery (it
   already rides `get_state includeSettlement`). Stop telling children to `agent_message.send` their
   answer. Replace usage.md:34 "Have children write files..." with CC's "return findings directly;
   no report files". Keep `agent_message.send` for mid-task questions.
   - Files: `system_prompt.rs:308-325`, `prompts/layers/usage.md`, `prompts/layers/core.md:59`,
     `pa-daemon` notice text for `<task-notification>` (the `<result>` section).
   - Size: S-M.
3. **Rewrite the "Subagents" prompt section around judgement.** Port the substance of CC's lean
   Agent description: when to use, when not, briefing a fresh agent, "never delegate
   understanding", don't peek or race, trust but verify, parallel spawns in one cell, the
   hypothesis-confirmation warning.
   - Files: `crates/pa-core/src/prompts/layers/core.md` (Subagents), `usage.md:17,29-35`, golden
     prompt.
   - Size: S (about 60 lines of prose).
4. **Built-in agent types.** Ship `general-purpose`, `explore` (read-only by instruction: the policy gate
   cannot refuse writes made from Python, so the scope is advisory; it may run on a cheaper model
   when one is configured, like Claude Code's opus cap) and `plan`. Make no-`agent` spawns use
   `general-purpose`'s lean prompt. Add an `AgentSource::BuiltIn` that project and user definitions
   override.
   - Files: `crates/pa-core/src/agents/{definition.rs,discovery.rs,prompt.rs}`, a new
     `agents/builtin.rs` with the three bodies, `rlm_spawn_agent.rs:75-113`, the agent listing in
     `session_engine::context_rows`.
   - Size: M.
5. **`agent="fork"`: inherit the parent's context.** Spawn a child whose first request carries the
   parent's system prompt and message history byte-for-byte, then a fork directive (CC's `_vt`
   text). Refuse nested forks. This is the cache-sharing path.
   - Needs a new spawn mode in the RLM host. The child session is seeded with the parent's branch
     (the session file already supports branches; `navigate_tree` / fork-session code is the closest
     seam). It also needs the pa-ai request builder to keep the prefix identical (`cache_watch`
     can verify the hit).
   - Files: `session_engine/rlm_host.rs` (`spawn_from_payload`), `rlm_spawn_agent.rs`,
     `session_engine/rlm_in_process/spawn.rs`, `pa-daemon` `rlm_children.rs`, `prime-agent-runtime`
     `rlm/__init__.py` (`spawn`), `core.md`, the ready probe if a new kwarg is added.
   - Size: L. Do it after items 1-4, with a design doc first (per the 4+ commit rule).
6. **Spawn guard rails.** A concurrent-children cap (default 20, setting plus env) with a "Do not
   retry" refusal. Raise the default depth to 3. Add the shared-checkout warning: a write-capable
   child spawned without isolation into a directory where another write-capable child runs gets
   CC's `p4a` note in the spawn handle and the parent's next reminder.
   - Files: `session_engine/rlm_host.rs` (admission, `DEFAULT_RLM_MAX_DEPTH`),
     `pa-daemon/src/rlm_children.rs`, `settings/types.rs`, `session_engine/reminders`.
   - Size: S-M.
7. **Honor more frontmatter.** `permissionMode` (narrow only, through pa-permissions' mode for the
   child), `omitClaudeMd` (skip the instruction loader for the child), `background`, `mcpServers`.
   Add fuzzy single-match type resolution.
   - Files: `agents/definition.rs:6-9`, `rlm_spawn_agent.rs`, `resources::instructions` call site
     for children, `pa-permissions` child mode.
   - Size: M.
8. **Workflow cost controls.** Port `budget.total` (an output-token cap that stops new `agent()`
   calls) and the size warning (25 agents or 1.5M tokens, a setting). Set concurrency to
   `max(2, ...)` to match CC.
   - Files: `prime-agent-runtime/src/rlm/workflow_script.py` (lines 117, 557, 1196),
     `rlm/workflow.py`, the TUI workflow row.
   - Size: M. CLAUDE.md records that budgets were removed on purpose, so ask before restoring them.

Items 1-3 are prompt and assembly changes. They need no protocol bump and would close most of the
gap the user sees. Item 5 is the one structural feature prime-agent lacks.

## Not yet read

- The request builder for forks (whether the bytes match the parent's request exactly).
- `SubagentHandback`'s auto-mode review path in full.
- How the agent-type menu reminder is rendered and when it is refreshed.
- The `bubble` permission path end to end.
