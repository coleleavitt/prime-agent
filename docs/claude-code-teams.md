# How Claude Code's agent teams work (2.1.330)

Reference for prime-agent's multi-agent work. Read from the Claude Code **2.1.330** binary
(`~/.local/share/claude/versions/2.1.330`, a Bun standalone build). The JavaScript is split into
Bun chunks, each starting with a `// @bun @bytecode` header; locations below are **byte offsets in
the binary** (`@N`), plus line numbers in chunks deobfuscated with `jsbeautify -d` where that helped
(`chunk@S:L` means the chunk whose header starts at byte S, line L of its deobfuscated form).
Function names in the bundle are mangled per build; they are described by role here, with the
mangled name only as a search handle. Statements marked **(inferred)** were not read directly.

## 0. The short version

"Team" means three unrelated things in this build:

1. **Agent teams** (swarms): the lead session plus *teammates*, named agents that run in-process or
   in their own terminal pane, talk through file mailboxes and share a task list. Off unless
   `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS` or `--agent-teams` is set. This is most of this document.
2. **Team memory**: an org-synced memory store mounted into auto memory
   (`tengu_team_mem_*`). Unrelated to agent teams; section 8.
3. **Team onboarding**: the `/team-onboarding` command and the `ShareOnboardingGuide` tool, which
   share an `ONBOARDING.md` with human coworkers through the claude.ai organization API. Also
   unrelated; section 9. `ShowOnboardingRolePicker` belongs to the guided first-run setup, not to
   teams at all.

`TeamCreate` and `TeamDelete` **no longer exist**. They are listed in the set of *removed* tool
names (`Int`, @383168516):

```js
var Int=new Set(["Frame","FrameRead","TeamCreate","TeamDelete","SuggestBackgroundPR","AutofixPr",
  "TaskOutput","AgentOutputTool","BashOutputTool","AgentOutput","BashOutput"]);
```

That set is used only to soften errors: a `--tools` exclusion or a permission rule naming one of
them logs "names a removed tool" instead of "matches no built-in tool" (@330424933, @330434400),
and a transcript replay treats a call to one as "expected-absent" (@346110849). The model can no
longer create or delete teams. Since then **a session has exactly one implicit team**, created at
startup:

```js
team_name: n().optional().describe("Deprecated; ignored. The session has a single implicit team.")
```

(the `Agent` tool's schema, @330624442). The `TeammateIdle`, `TaskCreated` and `TaskCompleted`
hook inputs still carry `team_name`, described as "@deprecated Sessions have a single implicit
team; this carries the session-derived team name and will be removed in a future release"
(@312872659). When the model's tool schemas are built, `name`, `team_name` and `mode` are stripped
from `Agent` and `launchSwarm`/`teammateCount` from `ExitPlanMode` for models that should not see
them (`Ass` map, @383115089).

## 1. Gates

| Gate | Where | What it turns on |
|---|---|---|
| Agent teams: `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS` env **or** `--agent-teams` argv, **and** GrowthBook `tengu_amber_flint` (default true) | `xi()`, @320628351 | the session team, teammate spawns, the legacy protocol section of `SendMessage`, teammate-mode snapshot |
| Cross-session messaging: `tengu_harbor_kite` (default true; `tengu_harbor_kite_win` on Windows), env override `CLAUDE_CODE_HARBOR_KITE` | `Dl()`, @320548373 | `SendMessage` to other local/remote sessions, `ListAgents` rows for them, `notify_when_idle` |
| Managed setting `messagingBeyondOwnAgentsDisabled` | `Aie()`, @383108275; also forces `Dl("send")` false | `SendMessage` only to agents of this session (plain text, no structured messages) |
| `teammateMode` setting: `auto`, `tmux`, `iterm2`, `in-process` (default `in-process`, `uho`) | snapshot captured once at startup, @334839969; CLI override possible | where a teammate runs |

The startup code creates the team only when teams are on, the session is interactive-capable, and
the process is not itself a teammate (@332073097):

```js
if(xi()&&!Se()&&!o.agentId)try{let{initializeSessionTeam:c}=await import(".../chunk-6va7494r.js");
  H=await c(void 0,y)}catch(c){i(c)}
```

No plan gate was found on agent teams (no `Rn(...)` policy check like the onboarding one); it is an
experimental env/flag feature behind a default-on GrowthBook flag. **(inferred:** `Se()` is the
non-interactive/print check; it is the same function that forces in-process teammates in
`qor()`, @340599921, which logs "non-interactive session".)

## 2. Forming and naming the team

`initializeSessionTeam` (chunk@353076353, deobfuscated names recovered by jsbeautify):

- **Team name** = an inherited name (`existingTeamName`, or the one-shot env
  `CLAUDE_INTERNAL_ASSISTANT_TEAM_NAME`), else `session-<first 8 chars of the session id>`
  (`oUt`, @321127084: `` `${"session"}-${r}` ``).
- **Lead identity**: agent id `team-lead@<team>` (`YZ(e,r)` = `` `${e}@${r}` ``, @348607488);
  `team-lead` is the reserved lead name (`cd`, @313587703).
- **Team file**: written if absent, otherwise only its `leadProcess` is refreshed:

```js
{ name, createdAt, leadAgentId: "team-lead@<team>", leadSessionId, leadProcess: {pid, pidSpace,
  claimedAt, procStart}, members: [{ agentId, name: "team-lead", agentType: "team-lead", joinedAt,
  tmuxPaneId: "leader", cwd, subscriptions: [], backendType: "in-process" }] }
```

- The session's task list is moved from the session-keyed list to the team-keyed one, and the team
  is registered for cleanup at session end (`oTi`).
- In app state it sets `teamContext = { teamName, teamFilePath, leadAgentId, teammates: {lead} }`
  and a colour allocator.

`rekeySessionTeamAtStartup` / `rekeySessionTeamInSession` move a team whose only member is the lead
to the current session's name (after `/clear` or a resume), adopting a team whose recorded lead
process is dead (pid plus start time, same pid namespace). A team with real teammates is not moved.

## 3. Spawning a teammate (`Agent` with `name`)

The `Agent` tool decides (chunk@330598313:1265-1395):

```js
const Lr = xi() ? Br : undefined;          // Br = appState.teamContext
if ((Le || !!iT()) && v25 && !jU()) throw ... "Teammates cannot spawn other teammates — the team
    roster is flat. To spawn a subagent instead, omit the `name` parameter."
if (Lr && v25 && !v32 && !rfe(v29, ke) && !Re && !ge && (... worktree check ...) && !jU()) {
    ... spawnTeammate({ name: v25, prompt, description, plan_mode_required: Je === "plan", model,
                        effort, agent_type, agentDefinition, ... })
    return { data: { status: "teammate_spawned", ... } }
}
```

So a call becomes a **teammate** when teams are on and the session team exists, `name` is set, it
is not a fork (`subagent_type: "fork"`), the agent type can run as a teammate, and neither
`isolation` (`Re`) nor `cwd` (`ge`) is given. Otherwise a named call is an ordinary subagent that
is merely addressable by name ("Name for the spawned agent. Makes it addressable via
SendMessage({to: name}) while running.", `Bbl`, @315957557). In-process teammates cannot spawn
background agents; teammates cannot spawn teammates. A plan-mode lead marks the teammate
`plan_mode_required`.

Name rules (@313587782, @330624368): `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`; not `main` (routes to the
main conversation), not `team-lead`, `user` or `system` in any spelling, not shaped like an agent
id or session id. A clash gets a numeric suffix (`researcher-2`); agent id is `<name>@<team>`.

`spawnTeammate` (chunk@356013594:1268-1306) picks the backend:

- **in-process** when `qor()` says so: a non-interactive session, the managed
  `blockFileToolReadsOutsideWorkingDirectories` permission, `teammateMode: "in-process"`, or `auto`
  outside tmux and iTerm2, or after a pane backend failed. The teammate runs as an
  `in_process_teammate` task inside the lead's process.
- **pane** otherwise (`tmux` or `iterm2`; `auto` inside one of them). It reserves the identity in the
  team file under its lock, creates a pane in the team view (`claude-swarm-<pid>` tmux session
  when the lead is not inside tmux), writes the prompt as the first message in the teammate's
  inbox, then types into the pane a full `claude` command line with
  `--agent-id <name@team> --agent-name <name> --team-name <team> --agent-color <c>
  --parent-session-id <lead session> [--lead-verify-key ...] [--plan-mode-required]
  [--agent-type ...] [--model ...]` plus the lead's permission mode, effort, rules, settings,
  plugin dirs and MCP config (chunk@356013594:1010-1040). `CLAUDE_CODE_TEAMMATE_COMMAND`
  overrides the executable (@313587989). If no pane backend is available and the mode is `auto`,
  it falls back to in-process and tells the user "couldn't open a teammate pane, so the teammate is
  running in this session instead".

A session with no disk refuses teammates ("Teammates are not available in this session.",
@313587826).

## 4. Addressing and messaging (`SendMessage`)

Schema (chunk@354288577:1430-1457; frame127 shows `to: unknown & unknown`, a refined string):

| field | meaning |
|---|---|
| `to` | a teammate name, `"main"` (from a background subagent), a background agent's name or agentId; with cross-session messaging, any `ListAgents` row name, optionally `name [ref]` |
| `summary` | 5-10 word preview, truncated rather than rejected; with cross-session on it is a label for the sender's own transcript row and is **not transmitted** |
| `message` | plain text, or (teams on, legacy) a structured object: `shutdown_request`, `shutdown_response`, `plan_approval_response` |
| `notify_when_idle` | cross-session only, from the main conversation only: subscribe to one `[Cross-session idle notice]` when a local session next goes idle or exits; without `message` it is a pure subscription. Refused for teammates and subagents: "notify_when_idle is only supported for Claude sessions on this machine in this release (not teammates, subagents, Remote Control or cloud sessions)." (chunk@354288577:1573) |

The prompt (`Bs(xi(), Aie(), ...)`, chunk@354288577:1083-1110) tells the model: plain text output
is not visible to other agents, it must call this tool; teammate messages arrive automatically ("you
don't check an inbox"); refer to agents by name, which keeps working after an agent completes ("a
send resumes it from its transcript"), and use the raw `agentId` only when there is no name or a
newer agent took it. With teams on it adds "Protocol responses (legacy)": answer a
`shutdown_request` or `plan_approval_request` with the matching `_response` JSON, echoing
`request_id`; "Approving shutdown terminates your process."

**Transport.** Each member has a JSON inbox file guarded by a lockfile:

```js
function eM(e,r){let o=r||Nf()||"default", ... y=Ee(mPt(),a,"inboxes"), u=Ee(y,`${g}.json`); ...}
```

(@321132464; `mPt()` = `<CLAUDE_CONFIG_DIR or ~/.claude>/teams`, @310675437). A storage-v5 backend
can replace the file (`at.mailbox(team, agent)`). Mailbox frames are typed and validated
(chunk@321103535:2257-2390): `plan_approval_request`, `plan_approval_response`,
`shutdown_request`, `shutdown_approved`, `shutdown_rejected`, `task_assignment`,
`task_completed`, `teammate_terminated`, `idle_notification`, plus `permission_request` /
`permission_response`, `sandbox_permission_*`, `team_permission_update`, `mode_set_request`.
Workers forward permission prompts to the lead through the mailbox ("[PermissionSync] ... to
leader via mailbox", @321549536), so the user answers a teammate's permission ask in the lead.
The model may not forge lifecycle frames: "message text must not be a teammate lifecycle/task frame".

Cross-session delivery (`[uds-messaging]`, chunk@347435552) uses per-session Unix sockets, not the
team mailbox; the receiver sees `<cross-session-message from="...">`, may hold it for its user's
approval in a different permission mode, and is told never to launder a denied action through a
peer.

## 5. What a teammate is told

A teammate gets a `team_context` attachment rendered as a system reminder (@387131676):

```
# Team Coordination
You are a teammate in this session's agent team.
**Your Identity:** - Name: ${agentName}
**Team Resources:** - Team config: ${teamConfigPath} [- Task list: ${taskListPath}]
**Team Leader:** The team lead's name is "team-lead". Send updates and completion notifications to them.
Read the team config to discover your teammates' names. [Check the task list periodically. ...]
**IMPORTANT:** Always refer to active teammates by their NAME ...
```

and, for teammates, a system-prompt section "# Agent Teammate Communication: IMPORTANT: You are
running as an agent in a team. ... use the SendMessage tool ... The user interacts primarily with
the team lead. Your work is coordinated through the task system and teammate messaging." (@353352604).
Incoming mailbox messages are formatted into a meta user message (`teammate_mailbox` attachment,
`formatTeammateMessages`, with a `recipientIsLead` variant).

## 6. Stopping and teardown

- **Polite stop**: the lead sends `{"type":"shutdown_request"}`; the teammate answers
  `shutdown_response` with `approve: true` (its process ends) or `false` with a reason. A
  `shutdown_request` arriving from the lead gets an appended instruction with the exact call to make
  (chunk@321103535:2995-3013). Approvals older than the member's `joinedAt` are ignored.
- **Kill**: the `in_process_teammate` task kind has a `kill` handler (@330852881,
  `killInProcessTeammate`): aborts the run, tears down its pane with a 10 s limit (warning that the
  separate `claude --agent-id` process may still run), drops it from `teamContext.teammates`,
  removes the member from the team file (`removeMemberByAgentId`, only if it joined before the
  kill), schedules eviction and emits a `teammate_terminated` frame to the lead's inbox.
  **(inferred:** the user or model reaches it through the generic task stop path, `TaskStop` or the
  tasks view, since it is registered as the task kind's `kill`.)
- **Idle**: teammates set `isActive` in the team file and send `idle_notification`; the
  `TeammateIdle` hook fires (@386389629).
- **Session end**: `cleanupSessionTeams` (`ZXl`, chunk@321330005) kills every pane this process
  started for the team's members, then deletes each registered team folder: rename to
  `<dir>.deleted-<uuid>`, `rm -rf`, up to three attempts. The retention sweep removes leftover
  `.deleted-*` folders and old inbox messages under `~/.claude/teams` (@334072261).
- The plugin docs' "a teammate that was stopped or runs in a terminal pane of its own" is about
  `$.ui.view({agentId})`: such a teammate cannot be shown in the main view (frame002 line 283).

## 7. On disk

| Path | Content |
|---|---|
| `~/.claude/teams/<team>/config.json` (+ `.lock`) | team file: name, createdAt, leadAgentId, leadSessionId, leadProcess, members `{agentId, name, agentType, color, joinedAt, tmuxPaneId, backendType, cwd, subscriptions, mode, isActive, model, prompt, planModeRequired}` |
| `~/.claude/teams/<team>/inboxes/<name>.json` (+ `.lock`) | that member's mailbox |
| team-keyed task list (`OD(team)`) | the shared task list; moved from the session-keyed one at team creation |

The directory name is the team name lowercased with every non-alphanumeric character turned into
`-` (`chr`, @321331404). Team files are readable by the model without a permission prompt ("Team
files are allowed for reading", @316572883).

## 8. Team memory (not agent teams)

- **On** when auto memory is on and `CLAUDE_MEMORY_STORES` (a JSON array of
  `{path, mode: "rw"|"ro", scope: "team"|"user", mount?, promptIndex?}`, a bare string meaning a
  `rw` team store) names at least one `scope: "team"` store (`Vbe()`/`hasTeamStore`, @316389233;
  parser `zbe`). Setting the variable while auto memory is off logs `tengu_team_memdir_disabled`.
- **Where**: `<auto-memory dir>/team/<mount>/` (`RC()` = `join(wc(), "team")`, `gLr="team"`).
  Keys are checked against traversal, NUL, URL-encoded and NFKC tricks and symlink escapes
  (`Zgl`).
- **Sync**: a memory watcher pulls each store at start and pushes changes
  (`tengu_team_mem_sync_started`, @319907971), held until the org policy verdict is known
  (HIPAA evidence keeps it off). Stores can be organization-wide ("grouping_root") or per project.
  **(inferred:** the stores are the server's memory-store API; the bundled SDK has
  `/v1/memory_stores/{id}/memories` with beta `agent-memory-2026-07-22`, but the watcher's client
  class was not traced to it.)
- **Telemetry and notices** (PostToolUse callback hook, @383073092): `tengu_team_mem_accessed` and
  `_file_read` / `_file_edit` / `_file_write` when Read, Edit or Write touch a team-memory path;
  `tengu_team_mem_conflict_notice_delivered` when a pending sync-conflict notice for that file is
  returned as `additionalContext`; `tengu_team_mem_prompt_index_near_cap` when a write brings the
  store's prompt index near its size cap (the warning text goes back the same way).
- **Prompt**: the memory prompt gains private and team directories; with writable team mounts the
  model is told to save each memory "in the chosen directory (private or team, per the type's
  scope guidance)".

## 9. Team onboarding (not agent teams)

- `/team-onboarding` (built-in prompt command, @384630599): "Help teammates ramp on Claude Code
  with a guide from your usage"; reads N days of usage data (`tengu_flint_harbor_prompt` config,
  default window), drafts `ONBOARDING.md`; allowed tools `Edit(ONBOARDING.md)`, `Bash(ls *)`,
  `ShareOnboardingGuide`. Gated by `tengu_logical_nebula` and the org policy
  `allow_team_onboarding`. Events `tengu_team_onboarding_invoked` / `_generated`.
- `ShareOnboardingGuide({mode: check|update|create|delete, short_code?})` uploads it to
  `/api/organizations/:orgUUID/claude_code/onboarding` and returns a share link "teammates can open
  in Claude Code" (@384616531, tool text in chunk@320352431). Sharing additionally needs
  `tengu_flint_harbor_share` and a claude.ai login. Events `_share_created` / `_updated` /
  `_deleted`.
- `ShowOnboardingRolePicker({})` renders a role chip row in the guided first-run setup
  ("Product management", "Engineering", ...; @373802162). Nothing to do with teams.

## 10. Compared with prime-agent

prime-agent facts checked on 2026-11-21 against: `prime-agent-runtime/src/rlm/agents.py`
(`list_agents`, `send_message`), `crates/pa-core/src/session_engine/agent_messaging.rs`,
`crates/pa-core/src/agents/` (definitions, `memory.rs`; `AgentMemoryScope::parse` is reached from
`memory_request`, which `session_engine::engine::create_session` calls, engine.rs:465 per codeflow),
`crates/pa-core/src/session_engine/coordinator.rs`.

| Topic | Claude Code 2.1.330 | prime-agent |
|---|---|---|
| Roster | one implicit team per session, flat; lead plus named teammates in `config.json` | daemon family routing: parent, siblings (every root session), direct children; no team object |
| Addressing | name (`researcher`), `team-lead`, `main`, agentId; names survive completion and resume the agent | name or session id resolved child, then sibling, then parent; `"parent"`; a message wakes an idle child in the same session |
| Separate-process members | teammates in tmux or iTerm2 panes running their own `claude --agent-id` | children are daemon workers (separate processes, but never a visible pane) |
| Mailbox | file inbox per member with typed lifecycle frames | `agent_message.send` through the daemon; rate limit and pending cap; no typed frames |
| Shutdown handshake | `shutdown_request` / `shutdown_response`, teammate may refuse | none; a parent cancels or deletes a child |
| Plan approval | teammate in plan mode sends `plan_approval_request`, lead approves or rejects with feedback | none between agents |
| Permission forwarding | teammate's permission asks are answered in the lead via the mailbox | each child session confirms on its own surface |
| Shared task list | team-keyed task list, `task_assignment` / `task_completed` frames, `TaskCreated`/`TaskCompleted`/`TeammateIdle` hooks with teammate name | `tasks` skill per session; factory runs keep their own durable record |
| Idle subscription | `notify_when_idle` for local peer sessions | children notify the parent on end (`<task-notification>`); no opt-in idle subscription for peers |
| Typed agents with memory | agent definitions with `memory:` scopes | the same (`pa_core::agents::memory`, user/project/local) |
| Coordinator | unreleased coordinator mode | ported (`session_engine::coordinator`) |
| Org team memory | `CLAUDE_MEMORY_STORES` synced stores under `memory/team/` | none (auto memory and agent memory are local only) |
| Onboarding share | `/team-onboarding`, `ShareOnboardingGuide` | none (claude.ai organization feature) |

What Claude Code's teams have that prime-agent lacks: an explicit lead/teammate roster with stable
names and colours in one file; teammates in their own terminal panes; a typed mailbox protocol
(shutdown and plan-approval handshakes, idle and task frames); a team-shared task list with
assignment frames and teammate-labelled task hooks; permission prompts of every teammate routed to
the lead; `notify_when_idle` subscriptions to peers; and session-end teardown that kills panes and
deletes the team folder. prime-agent's factory and workflows cover planned fan-out, but not an
interactive roster of long-lived peers that coordinate among themselves.

## Not yet read

- The lead's inbox poller in full (how often it polls, how `idle_notification` is shown).
- The in-process teammate run loop and how a teammate resumes after a `SendMessage` to a finished one.
- `ListAgents` row construction for teammates versus cross-session peers.
- The team memory store client class and its exact server endpoints; how conflicts are merged.
- The `--lead-verify-key` check on the teammate side.
