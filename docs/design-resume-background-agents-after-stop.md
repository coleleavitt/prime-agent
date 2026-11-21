# Design: resume background agents after Stop

Port of Claude Code 2.1.330's "resume background agents after Stop" (gates `tengu_gleaming_spindle` and
`tengu_tender_feather`) into prime-agent. Companion to `docs/claude-code-2.1.329-330-flags.md`, which lists the
gates; this document reads their code and proposes the port.

Status: **design, not implemented.** Nothing here is built.

## Sources and conventions

- Claude Code 2.1.330, `~/.local/share/claude/versions/2.1.330`. The feature's code is in Bun bytecode chunks
  inside the binary, not in the beautified `seg0.deob.js` segment, so most locations below are **byte offsets in
  that binary** (second bundle copy, around 330.5 MB). The chunk that holds the resume rules is
  `chunk-bkem61am.js` (it exports `gqo`, `ADt`, `LIa`, `CTn`, `o4`, `uue`). Names are the bundle's mangled
  names, which change per build: match them by what they do. `seg0.deob.js` line numbers are approximate.
- prime-agent references are `file:line` in this checkout (branch `coleleavitt`, HEAD `e6a7432db`). Call trees
  come from the codeflow tools; where a claim rests on reading code rather than a call tree it says so.
- **Inferred** marks a statement read from surrounding code rather than stated by it.

## 1. What Claude Code does

### 1.1 The gates

At offset 330523097 (`chunk-bkem61am.js`):

```js
var us="tengu_tender_feather";
function Lo(){return!bb()&&s.CLAUDE_CODE_REMOTE!==!0&&s.CLAUDE_CODE_ENVIRONMENT_KIND===void 0}
function gqo(){return!st()&&b(Lo()?us:ds,!1)}      // ds = "tengu_gleaming_spindle"
function ADt(){return Lo()&&gqo()}
function Do(e){let o=e.filter((r)=>r?.stoppedByUser);
  return o.length>0&&o.every((r)=>r?.sweptByStop===!0)&&gqo()}
```

- `Lo()` is true for a Claude Code process running on the user's machine (not a cloud container:
  `CLAUDE_CODE_REMOTE` unset, no `CLAUDE_CODE_ENVIRONMENT_KIND`). **Inferred:** `bb()` is a further "hosted
  environment" check from `chunk-z0kr610p.js`; it was not read.
- `gqo()` is the feature switch: `tengu_tender_feather` on a local process, `tengu_gleaming_spindle` on a cloud
  one. Both default to off.
- `ADt()` is "local and on". It decides two things below: whether a Stop leaves agents resumable from the
  local Stop paths, and whether the "typed since Stop" check is skipped.

### 1.2 What Stop sweeps, and the markers it leaves

The sweep is `tue` (offset about 330906500, the TaskStop chunk). For every running background task (shell,
agent, workflow; monitors and observers have their own rules) it calls `Zmt(id, registry, storage,
leaveResumable)`, kills the task, and returns the swept agents and workflows that have no live owner agent.
`Zmt` (offset 330908485) writes the markers:

```js
o.update(e,(y)=>Cn(y)?{...y,stoppedByUser:!0,
  sweptByStop:h&&!y.stoppedByUser&&y.agentType!=="main-session"||void 0,
  userStopCount:(y.userStopCount??0)+1}:...)
```

- `stoppedByUser` is set on every swept task. `sweptByStop` is set only when the caller passed
  `leaveResumable`, the agent was not already stopped by the user, and it is not the main session.
- `userStopCount` counts stops, so a resume that started before a second Stop can tell it lost the race.
- The markers are persisted to the agent's metadata sidecar (`$a`, same offset; `seg0.deob.js` about line 13999
  serializes `stoppedByUser`/`sweptByStop`, line 14037 names the marker file `.stopped-by-user`).

Who passes `leaveResumable`:

| Path | Offset | `leaveResumable` |
|---|---|---|
| Session host turn cancel (`zHt`, `H.cancel("remote")`) | 323391078 | `!isNoStop && ADt()` |
| Headless/SDK loop, bridge `onInterrupt` (Remote Control) | 352209261 | `!It.isNoStop && ADt()` |
| Headless/SDK loop, `interrupt` control request (`Cl(wi, dm, js && r instanceof hx && gqo())`) | 352119597 | the gate, when the interrupt came from a person |
| Budget halt, shutdown, held-result flush, agent resumes' own `stopAgents` | 351451904, 351569821, 352062876 | not passed (not resumable) |

**Inferred:** every resumable path is a Stop coming from a client of a session host (the Claude desktop, web or
mobile app, or Remote Control). No call site in the interactive terminal's Escape path passes it, so in the
plain terminal UI a Stop still ends agents for good.

On the same `interrupt` path the session clears `typedSinceStop` (`uue.of(e).typedSinceStop.clear()`, 352119597).

### 1.3 What the main conversation is told at Stop

`Qmt` (offset 330907219) queues one notice per swept agent for the main conversation. The note depends on the
gate and on whether the agent can be continued:

```js
vt="It is no longer running and no result will follow."
Kr=`${vt} Do not start it again unless the user asks.`
Da=`${vt} The stop came before this turn began. Do not start it again unless the user asks.
    If the user asks, send it a message to resume it from its saved transcript.`
Na=`${vt} The stop came before this turn began. If its work is still needed, send it a message
    to resume it from its saved transcript.`
Ma="It had not read your latest messages. If you resume it, repeat what still applies."
```

(offsets 330900445 to 330900861; the template literals are joined here.)

- A swept agent whose owner may continue agents gets `Na` when `ADt()` (local: "if its work is still needed,
  send it a message"), else `Da` (cloud: "only if the user asks"). `Ma` is appended when the agent had unread
  messages from the main conversation.
- Without the sweep marker the note is `Kr` (a client Stop) or `vt` (a service stop). That is the gate-off text.
- Telemetry: `task_swept_agent_notice`.

### 1.4 Who may resume, and the checks

Resume is not automatic. The main conversation's model resumes an agent by sending it a message
(`SendMessage`, the `reply` delivery); the resume function is `ms` (offset 330552441) through the admission
step `po`. The checks, in order (offsets 330532149 to 330532529 in `po`, 330560526 in `ms`):

1. `Ne = D==="reply" && Do([liveTask, sidecar])`: the delivery is a message, every stop marker on the agent is
   a sweep marker, and the gate is on.
2. `Bn = Ne && (no --max-budget-usd, or spend below it) && !stoppedBesideSidecar && !closed.has(id)`. `closed`
   holds agents the user later stopped explicitly with TaskStop (offset 330902733 adds a swept agent to it), so
   an explicit stop after the sweep is final. `Bn` is returned as `liftsSweptStop`.
3. `ao(session, origin, liveTranscript)` (offset 330523576) returns a refusal code or nothing:
   - `not_main`: the sender is not Claude in the main conversation (`origin.kind !== "coordinator"`, or a
     plugin sent it). Another agent cannot resume a swept agent.
   - `not_live`: this turn was stopped, or a newer user message is waiting.
   - when `ADt()` (local) the check passes here.
   - otherwise (cloud) the turn must answer a message the user **typed** after the Stop: the turn's user row
     (or the queued command's source, or the compact summary's sources) must all be in `typedSinceStop`.
     `LIa` (offset 330523414, called from the input loop at 352222932) adds a prompt's uuid to that set when a
     person wrote it. Else `not_typed`.
   - an exception is `check_failed`.
4. A refusal throws `AgentStoppedByUserError` (`o4`) with `io(id, code)`:

| Code | Text (offset 330522138) |
|---|---|
| `not_main` | "Agent X ended when the user pressed Stop, and was not resumed. Only Claude's own message from the main conversation can resume it. Its work stays undone unless the sender does it or the main conversation resumes the agent." |
| `not_live` | "Agent X was not resumed: this turn was stopped, or a newer message from the user is waiting. It can be resumed in the turn that answers that message." |
| `not_typed` | "Agent X ended when the user pressed Stop, and was not resumed. It can be resumed only in answer to a message that the user types in the Claude app (web, desktop or mobile) after the Stop. ..." |
| `check_failed` | "Agent X ended when the user pressed Stop, and was not resumed: the check of whether this turn may resume it failed. Its work stays stopped until the user asks for it." |

   With the gate off, or a non-sweep stop, a stopped agent refuses every message with `CTn`:
   "Agent X was stopped and won't be resumed. Treat its work as cancelled; only launch a new agent if the user
   explicitly asks." (offset 330526296). This is today's behavior and the gate-off behavior.
5. The check runs again after setup (`ms`, offset 330560526): if the agent was stopped again meanwhile
   (`userStopCount` changed) or the check now fails, the resume is refused (`changed_in_set_up`). A swept agent
   whose worktree is gone is refused with `CTn` (`worktree_gone`, offset 330542574).

### 1.5 What the resumed agent is told

When the resume is admitted, `Rn = liftsSweptStop ? Fo : ...` (offset 330556531) and `Fo` is inserted as a
hidden meta row (`isMeta`, `turnCompanion`) ahead of the delivered message:

> The user pressed Stop, which ended every background agent, you among them. You have now been resumed, so a
> line above that tells you to stop and wait no longer holds. A tool call that was running then may have run in
> part or in full, so check before you repeat it. Background commands and agents that you started may have
> ended, and their reports may be lost.

(offset 330521764.) Then (offset 330565963):

- any still-queued stop notice for this agent is removed from the main conversation's queue
  (`userStopNotice`, reason `superseded_by_resume`);
- the agent's pending messages are filtered to those it may still act on;
- the agent leaves the `closed` set, and the `stoppedByUser` marker is cleared on disk;
- telemetry `subagent_resume_after_stop` (refusals log the code as the failure reason).

### 1.6 Side effects of the sweep marker

- An isolated agent's worktree is **kept** while `sweptByStop` is set (offset 330650735: the removal is skipped
  when `J.get(se)?.sweptByStop`), so a later resume finds its files.
- The worktree registry treats a swept agent as occupying its worktree (`hasTaskIn`, offset 349825772).
- `SendMessage` routing shows a swept agent as `agent-stopped`, not `agent-stopped-by-user` (offset 354284645),
  so the message is routed to the resume path.

### 1.7 Summary

| Question | Answer |
|---|---|
| What Stop sweeps | every running background agent, shell and workflow of the session |
| When agents are resumable | the Stop came from a session-host client, the gate is on, the agent was not already stopped by the user, and it is not the main session |
| Who resumes | the main conversation's model, by sending the agent a message; never automatic, never another agent |
| When it may | in a live turn with no newer user message waiting; in a cloud session only in a turn answering a message the user typed after the Stop; never after the user stopped that agent again |
| Main conversation is told | at Stop, a notice per agent ("no longer running ... send it a message to resume it"); on refusal, the `io` text |
| Resumed agent is told | `Fo`: it was stopped, the "stop and wait" line no longer holds, check partial tool calls, its own background work may be gone |
| Gate off | the sweep marks nothing resumable; every message to a stopped agent is refused with `CTn` |

## 2. What prime-agent has today

### 2.1 Stop does not reach RLM children

The TUI's Escape sends `abort_and_send_queued` (or plain `abort`) for the session only
(`crates/pa-tui/src/session_ui/apply.rs:74-115`). In the worker both commands go through `request_abort`
(`crates/pa-daemon/src/worker/commands.rs:406`). codeflow callees of `request_abort`:

```
request_abort  crates/pa-daemon/src/worker/commands.rs:406
├─ user_abort  crates/pa-daemon/src/session_tasks.rs:155   (pending /loop wakeups end)
├─ clear  crates/pa-daemon/src/prompt_admission.rs:541
├─ Withdrawn  crates/pa-daemon/src/worker/queue.rs:97
├─ clear_withdrawn_progress_note  crates/pa-daemon/src/worker/queue.rs:255
├─ abort  crates/pa-daemon/src/compaction.rs:46
├─ abort_in_flight_turn  crates/pa-daemon/src/engine.rs:166
└─ push_roster_delta  crates/pa-daemon/src/worker/summary.rs:96
```

and its callers are `abort_and_send_queued` (`commands.rs:372`) and `handle_abort` (`commands.rs:459`), from
`route_command` (`commands.rs:87`). Nothing in that tree touches the RLM children registry: the in-flight turn
aborts (`SessionEngineImpl::abort_in_flight_turn`, `crates/pa-daemon/src/agent_engine/session_engine_impl.rs:1631`
aborts the turn agent only), and children, which run in their own worker processes, keep running. This matches
the mission ("closing the TUI never stops an agent") but differs from Claude Code, where Stop ends every
background agent.

The one path that does sweep children is the ACP stop: `stop_session_work`
(`crates/pa-daemon/src/acp/daemon.rs:907`) sends `AbortAndClearQueue`, waits idle, then
`cancel_outstanding_rlm_children` (`acp/daemon.rs:936`) sends `CancelRlmChild` for every roster row.
The image-model delegation child is killed when the parent's turn aborts
(`crates/pa-daemon/src/rlm_children/delegation.rs:238-248`), because the parent turn is waiting on it.

### 2.2 Cancelling one child

`cancel_rlm_child` (`crates/pa-daemon/src/rlm_surface.rs:14`) reaches `cancel_child_run`
(`crates/pa-daemon/src/rlm_children/registry.rs:79`), which:

- applies `RunEvent::Cancel { reason: "Cancelled by user" }` (`rlm_children/run_state.rs:75-77`), so the roster
  status becomes `cancelled`;
- sets `notice_delivered = true` (`registry.rs:95-99`): the no-reply terminal notice is suppressed, so the
  parent gets **no** row for a user cancel (read from code; the `Cancelled` notice kind in
  `crates/pa-core/src/session_engine/rlm_notices.rs:176-201` is used for a parent delete);
- sends the child worker a plain `Abort` (`registry.rs:111-119`), which suspends the child's queue like any
  abort;
- records a semantic edge (`record_child_cancelled`, `rlm_children/lifecycle.rs:824`), which is a ledger line,
  not a message to the model.

Child close reasons are `Killed`, `Shutdown`, `Replaced` (`crates/pa-daemon/src/rlm_children.rs:57`); there is
no "stopped by the user, resumable" state, and nothing is persisted that says a cancel came from a Stop.

`rlm.interrupt_subagent` is the softer form: the daemon host aborts only the child's in-flight run with the
`interruptRun` marker and keeps the child for a follow-up (`crates/pa-daemon/src/rlm_children/host.rs:605-611`,
handled in `worker/commands.rs:460-467`); the in-process host does the same
(`crates/pa-core/src/session_engine/rlm_in_process/run.rs:716-724`).

### 2.3 How a stopped child is continued today

`rlm.send_message(to, message)` (`prime-agent-runtime/src/rlm/agents.py:130`) sends `agent_message.send`
(`crates/pa-core/src/session_engine/agent_messaging.rs:420`). In the receiving worker,
`admit_agent_message_into_lane` (`crates/pa-daemon/src/worker/input.rs:515`) clears an idle session's
abort suspension (`input.rs:537-548`) and queues the message, so an idle child, aborted or not, starts a turn.
The docstring states it: "an idle or finished one starts a turn on it in the same session and context".

So any agent, in any turn, can restart a child the user cancelled, and the child is told nothing about the
cancel. **Inferred:** the parent's roster still shows the child `cancelled` after such a restart, because
`RunState` has no transition out of `Verdict(Cancelled)` on `Reclear` (`run_state.rs:101`), only `Adopt` from
`Settled`.

### 2.4 The parent's queue after an abort

`pa-agent` parks the user's queued batches when a run is aborted and lets host batches through
(`crates/pa-agent/src/agent.rs:167-171`, `:205-207`, `:435-440`, the finish section `:1020-1033`). Host
batches are terminal notices and injected rows; `FOLDABLE_NOTICE_TYPES`
(`crates/pa-daemon/src/worker/steer_fold.rs:63-71`) includes `rlm_child_terminal_notice` and
`rlm_child_failure`. Consequence today: after the user presses Escape, a child that finishes later still sends
its notice and wakes the parent, which starts a new turn the user did not ask for. Claude Code avoids that by
sweeping the agents.

### 2.5 What a parent turn knows about its prompt

`pa-agent` already distinguishes host-admitted from user-queued batches (`PendingMessageQueue.host`,
`agent.rs:167-171`), and the worker marks queue items by `TurnPolicy` (`worker/input.rs:714`,
`TurnPolicy::Injected` for agent messages). There is no record of "the user typed a prompt after the last
Stop".

## 3. Proposed design

### 3.1 Scope

prime-agent keeps its default: Escape aborts the session's turn and children keep running. The port adds:

1. A **Stop that sweeps children**, as an explicit choice: the ACP stop (already sweeping), and a new TUI
   action (open question 1 for its key). The sweep marks children `stopped_by_user` and, with the feature on,
   `swept_by_stop`.
2. **Resume by message** from the user-facing session's model only, under Claude Code's checks.
3. The **texts**: the parent's per-child stop notice, the refusal texts, and the resumed child's note.

Not ported: Claude Code's cloud/local split of gates. prime-agent has one switch.

### 3.2 Ownership

| Concern | Crate / module | Seam |
|---|---|---|
| Marker vocabulary (`StopMarker { stopped_by_user, swept_by_stop, user_stop_count }`), refusal codes, all texts | `pa-core::session_engine::rlm_stop` (new module beside `rlm_notices.rs`) | pure functions, no I/O |
| Stop notice row: new `RlmChildTerminalNotice::Stopped { swept: bool, unread_messages: bool }` | `pa-core::session_engine::rlm_notices` | existing `rlm_child_terminal_notice` custom type, `details.kind = "stopped"` |
| Sweep, marker persistence on the child record, worktree kept while swept, `closed` set | `pa-daemon::rlm_children` (`registry.rs` beside `cancel_child_run`, a new `stop_sweep.rs`) | `SupervisorChildSessions::sweep_for_stop(leave_resumable)` |
| Resume admission (the checks) | `pa-daemon::rlm_children` (before routing `agent_message.send` to a child) | the controller behind `register_agent_message_host_handlers` (`agent_messaging.rs:405`) |
| "Typed since Stop" | `pa-daemon::worker` (the session core), fed from `handle_prompt` (`worker/input.rs:57`) for user-typed prompts | one `HashSet<prompt id>` cleared by the sweep |
| Resumed child's note | the child worker: `worker_deliver_message` (`worker/input.rs:297`) inserts a hidden custom row before the message when the payload carries `resumeAfterStop` | hidden row, not displayed |
| In-process hosts (resident guest, print `inline`) | `pa-core::session_engine::rlm_in_process` | same marker and checks through the shared `rlm_stop` module (open question 4) |
| TUI action | `pa-tui` | sends the new command field, behind the capability |
| Switch | `pa-core::settings::experimental` | `experimental.resumeAfterStop`, env `PRIME_AGENT_RESUME_AFTER_STOP`; default off (Claude Code's default) |

No new crate and no new dependency. pa-agent does not change: its parking already holds the user's rows and
the sweep removes the host rows' source (the children).

### 3.3 Flow

**Stop with sweep** (TUI action, ACP stop):

1. The worker runs `request_abort` as today.
2. `sweep_for_stop(leave_resumable = setting on)` walks the roster. For each running child: claim the run as
   in `cancel_child_run`, but with a new `RunVerdict::Stopped { swept }`, send `Abort`, persist the marker
   (`stopped_by_user`, `swept_by_stop` when resumable and not already stopped by the user,
   `user_stop_count + 1`) to the child's record in the spawn ledger, keep an isolated worktree.
3. One stop notice per swept child is queued on the parent's **follow-up** lane as a host row
   (`rlm_child_terminal_notice`, `kind: "stopped"`), with the `Na` text when resumable, `Kr` otherwise, and
   `Ma` appended when the child had unread messages from the parent. Because pa-agent parks only user rows,
   these host rows would wake the session; they are therefore marked `wake: false` and fold into the next turn
   (open question 2).
4. The worker clears `typed_since_stop`.

**Resume** (`rlm.send_message` to a stopped child):

1. Child not stopped: unchanged.
2. Stopped and not resumable (no sweep marker, feature off, later explicit cancel in `closed`): refuse with
   `CTn`'s text. This replaces today's silent restart of a cancelled child; it is a behavior change behind the
   switch only (switch off keeps today's restart).
3. Resumable: refuse with `not_main` unless the sender is the user-facing session (depth 0) and the request
   comes from its own kernel (not a feature or plugin); `not_live` if the sender's turn is aborted or a user
   prompt is parked or queued; `not_typed` unless the sender's current turn answers a prompt in
   `typed_since_stop`. prime-agent applies the typed check always (Claude Code skips it locally) because cron
   wakes, `/loop` and other children's notices can start a parent turn without the user (section 2.4).
4. Admitted: forward the message with `resumeAfterStop: true`; the child worker inserts the `Fo` note as a
   hidden row, then the message; the registry moves the run back to `Running` (new
   `RunEvent::ResumeAfterStop`), clears the marker on disk, drops a still-queued stop notice for that child
   from the parent's queue, and emits telemetry.
5. Re-check after admission: if `user_stop_count` changed between the check and the delivery, refuse.

### 3.4 Wire and protocol impact

| Change | Classification |
|---|---|
| New field `sweepChildren: true` on `abort_and_send_queued` / `abort_and_clear_queue`, advertised by a new daemon capability `stop_sweeps_children`; the TUI sends it only when advertised | capability-gated |
| ACP stop switches from `CancelRlmChild` per row to the sweep (same daemon, same binary) | backward-compatible (daemon-internal) |
| `rlm_child_terminal_notice` with `details.kind = "stopped"` | backward-compatible for the transcript; **inferred:** older TUIs render the content text and ignore an unknown kind (not checked) |
| Child record gains optional `stoppedByUser`, `sweptByStop`, `userStopCount` | backward-compatible (additive keys; older readers ignore them, **inferred** from serde defaults, to be checked against the ledger reader) |
| `resumeAfterStop` in the parent-to-child `worker_deliver_message` payload | backward-compatible: an older child worker ignores the key and the child simply runs without the note (**inferred**: `rest` keys are ignored; to be confirmed by a test) |
| `agent_message.send` refusals carry new error texts | backward-compatible (same error shape) |
| Kernel JSONL protocol, `REPL_PROTOCOL_VERSION`, ready probe | none |

### 3.5 Telemetry

Schema 8 to 9 (new event vocabulary bumps the version, `crates/pa-telemetry/src/catalog.rs:26-29`):

- `subagent_stop_sweep` { `swept`: count, `resumable`: bool }
- `subagent_resume_after_stop` { `outcome`: `resumed` | `not_main` | `not_live` | `not_typed` |
  `check_failed` | `not_resumable` | `changed_in_set_up` }

Primitives only; emitted fire-and-forget from the daemon.

## 4. Commits

1. **pa-core: stop vocabulary and texts.** `session_engine::rlm_stop` (marker, refusal codes, texts),
   `RlmChildTerminalNotice::Stopped`, the setting and env switch. Unit tests for the texts' selection.
2. **pa-daemon: sweep children on Stop.** `sweep_for_stop`, `RunVerdict::Stopped`, persisted markers, worktree
   kept, `closed` set on a later cancel, the stop notices; the ACP stop uses it; the `sweepChildren` field and
   the `stop_sweeps_children` capability.
3. **pa-daemon: resume admission.** The checks in the agent-message route to a child, `typed_since_stop` in the
   worker core, `RunEvent::ResumeAfterStop`, superseded-notice removal, `resumeAfterStop` delivery and the hidden
   note row in the child worker.
4. **pa-core: in-process hosts.** The same marker and checks in `rlm_in_process` (resident and print), or an
   explicit refusal if open question 4 decides to leave them out.
5. **pa-tui: the sweeping Stop.** The key binding, the capability check, the stop notice rendering.
6. **pa-telemetry: schema 9** with the two events, wired at the daemon seams (may fold into commits 2 and 3 per
   `AGENTS.md`'s "ships in the same PR as the feature").

Six commits, one PR per `AGENTS.md`'s one-logical-change rule (or two: sweep, then resume).

## 5. Tests

Each fails without its change.

| Behavior | Test (location) |
|---|---|
| A sweeping Stop aborts every running child and persists `swept_by_stop` when the setting is on, only `stopped_by_user` when off | `pa-daemon` `rlm_children` registry test over the scripted engine: two running children, sweep, assert the whole roster rows and records equal the expected values |
| A swept child's terminal notice does not restart the parent's aborted turn | `pa-daemon/src/worker/tests/abort_boundary_tests.rs`: sweep, child settles, assert the parent stays idle and the stop notice is queued (today the child notice starts a turn) |
| A resumable child resumes on a message from the depth-0 session's model in a turn answering a typed prompt, and its transcript holds the `Fo` row before the message | `pa-daemon` agent-message test (`worker/agent_message_tests.rs`) |
| Refusal codes: message from a sibling or grandchild (`not_main`), with a newer user prompt queued (`not_live`), in a turn woken by a cron fire (`not_typed`), after an explicit cancel (`not_resumable`) | one table-driven test over the admission function in `rlm_children` |
| A second sweep between the check and the delivery refuses (`changed_in_set_up`) | registry test with a hook between check and delivery |
| A swept isolated child keeps its worktree; an explicit cancel then removes it when unchanged | `pa-daemon` worktree-child test |
| Switch off: today's behavior (message to a cancelled child restarts it, no note) | covered by existing `abort_boundary_tests` and agent-message tests staying green; no new negative test |
| Older TUI: `sweepChildren` is sent only with the capability | `pa-tui` request-shape test beside `apply.rs` |

Kernel-backed tests are not needed: the kernel surface does not change.

## 6. Open questions

1. **Which key sweeps.** Escape keeps its meaning (children survive). Candidates: Escape pressed twice while
   children run, a `/stop` command, or the agents view. Claude Code's terminal has no resumable sweep at all
   (section 1.2, inferred), so there is no terminal precedent to copy.
2. **Should a stop notice wake an idle parent?** Claude Code queues it as a pending notification; whether that
   starts a turn on an idle session was not traced. The proposal folds it into the next turn only.
3. **Nested children.** Claude Code only lets the main conversation resume. A grandchild swept by the same Stop
   could be resumed only by the top session reaching through `rlm.send_message`'s name resolution, which today
   resolves direct children and siblings (`agents.py:133-136`). Either extend resolution to descendants for
   this case or resume a child and let it resume its own children (it is told its children "may have ended").
4. **In-process hosts.** The resident guest and print hosts have their own child records
   (`rlm_in_process/mod.rs:465` `close_children_inner`). Print mode has no interactive Stop; the resident guest
   does. Port both, or refuse resume there.
5. **Factory and workflow children.** Claude Code's sweep includes workflows (they get "No result will follow
   unless the user has it resumed"). `pa-core::factory` already pauses and re-runs a lost child on resume; the
   sweep should probably pause a factory run rather than mark its children individually.
6. **`not_typed` locally.** The proposal is stricter than Claude Code's local mode. If it proves annoying
   (the user types "continue" and the model must still be the one to resume), a setting can relax it.

## 7. Not verified

- `bb()`, `st()` and the `hx` class in the interrupt path were not read; their meaning above is inferred from
  context.
- Whether the Claude Code terminal UI has any other path that passes `leaveResumable` was checked only by
  searching the call sites of `tue` and `r0` in the second bundle copy.
- Older TUI rendering of an unknown terminal-notice kind, and older child workers ignoring an unknown
  `worker_deliver_message` key, are inferred, not tested.
