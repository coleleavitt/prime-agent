------------------------------ MODULE SteerFold ------------------------------
(***************************************************************************)
(* Delivery of queued user steers: folded into the running turn at a      *)
(* boundary, or starting the next turn; parked by an abort.               *)
(*                                                                         *)
(* Code:                                                                   *)
(*  - crates/pa-daemon/src/worker/steer_fold.rs `WorkerSteeringFold::take`*)
(*    pops the lane's joinable front items into `steer_fold.taken` and     *)
(*    `publish`es -- a recovery-journal checkpoint WITHOUT them -- only    *)
(*    while the turn runs (`busy`, not `abort_requested`, not suspended).  *)
(*    `settled(Ok)` hands the waiter to the turn; `settled(Err)` pushes    *)
(*    the item back to the lane's front.                                    *)
(*  - crates/pa-core/src/session_engine/steering_fold.rs                   *)
(*    `fold_queued_steers`: admit each taken steer, `agent.steer(batch)`   *)
(*    (a user row) and `settled`.                                           *)
(*  - crates/pa-agent/src/agent.rs: the steering queue is drained by the   *)
(*    next model call; `execute_claimed_run`'s finish parks the user's     *)
(*    queued rows when the run was aborted (`user_rows_parked`);           *)
(*    `claim_run_slot` (a prompt's run) unparks and folds them.            *)
(*  - crates/pa-daemon/src/worker/turn.rs `TurnRunner::run` picks the lane *)
(*    up as a new turn when idle and not suspended; `settle_lanes`.        *)
(*  - crates/pa-daemon/src/worker/commands.rs `request_abort` sets         *)
(*    `abort_requested` and `queued_input_suspended`; resume sites clear   *)
(*    the suspension (worker/lifecycle.rs `resume_queue`, also with no     *)
(*    queued work; worker/input.rs a new prompt).                          *)
(*  - crates/pa-daemon/src/worker/lifecycle.rs `handle_shutdown` returns   *)
(*    the agent's unread user steers to the journaled lane                 *)
(*    (`take_unread_user_steers`): before gap 2's fix only a daemon-wide   *)
(*    shutdown (`daemonShutdown: true`) did (`StopHandsBack` below).       *)
(*  - Idle passivation (`TurnRunner::idle_passivation_window`,             *)
(*    `maybe_request_idle_passivation`) is gated on empty lanes and no     *)
(*    suspension; it stops the worker with `shutdown {}` (not daemon-wide)  *)
(*    and the stop retires the recovery journal                            *)
(*    (supervisor/worker_lifecycle.rs `retire_worker_after_stop`).          *)
(*    `GateParked` (the F5 fix, docs/tla-lifecycle.md): both gates and the  *)
(*    fire's post-await recheck also refuse while the agent's queue holds  *)
(*    rows (`SessionEngine::holds_parked_input`, pa-agent                  *)
(*    `has_queued_messages`). FALSE models the code before the fix.        *)
(*                                                                         *)
(*  - `StopHandsBack` (docs/tla-lifecycle.md, gap 2 after F5): every       *)
(*    graceful `shutdown`, not only a daemon-wide one, returns the agent's *)
(*    unread user steers to the steering lane (journaled, and broadcast to *)
(*    the attached clients' queue).  FALSE models the code before.         *)
(*  - `Durable` (gap 3, `SteerFold_crash`): the fold journals the steers it *)
(*    takes as folded records (`queue_snapshot.folded`, with the session   *)
(*    entry they were folded after) until a settled run leaves the agent   *)
(*    with no queued rows; a relaunched worker's create re-queues every    *)
(*    folded record the transcript does not show as a user row after its  *)
(*    anchor (`delivered`), so a crash neither drops nor repeats one.      *)
(*    FALSE models the code before.                                         *)
(*                                                                         *)
(* Modelling assumption: a turn's own prompt row persists when the turn    *)
(* starts and the journal drops it then (the regular lane is not the       *)
(* subject here).                                                           *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Msgs,        \* user steers
    MaxAborts, MaxPrompts, MaxRestarts,
    MaxStops,    \* idle passivations (non-daemon-wide stops)
    MaxCrashes,
    MaxUserStops, \* graceful per-session stops (`shutdown {}` from `stop_worker`)
    GateParked,  \* the passivation gates count the agent's parked rows (F5 fix)
    StopHandsBack, \* every graceful stop hands the agent's unread steers back (gap 2)
    Durable      \* folded steers stay journaled until consumed (gap 3)

VARIABLES
    lane,       \* core.steering
    journal,    \* the recovery journal's lane snapshot
    busy, abortReq, suspended,
    taken,      \* steer_fold.taken
    agentQ,     \* pa-agent's steering queue (user rows)
    parked,     \* user_rows_parked
    delivered,  \* delivered[m]: rows of m in the transcript
    queued,     \* steers ever queued
    lost,       \* ghost: dropped by a graceful (non-crash) exit
    crashLost,  \* ghost: dropped by a crash
    aborts, prompts, restarts, stops, crashes,
    jfolded,    \* the journal's folded records (`queue_snapshot.folded`)
    ustops

vars == <<lane, journal, busy, abortReq, suspended, taken, agentQ, parked,
          delivered, queued, lost, crashLost, aborts, prompts, restarts, stops,
          crashes, jfolded, ustops>>

Range(s) == {s[i] : i \in 1..Len(s)}

TypeOK ==
    /\ lane \in Seq(Msgs) /\ journal \in Seq(Msgs) /\ agentQ \in Seq(Msgs)
    /\ busy \in BOOLEAN /\ abortReq \in BOOLEAN /\ suspended \in BOOLEAN
    /\ parked \in BOOLEAN
    /\ taken \subseteq Msgs /\ queued \subseteq Msgs
    /\ lost \subseteq Msgs /\ crashLost \subseteq Msgs
    /\ delivered \in [Msgs -> Nat]
    /\ jfolded \in Seq(Msgs)

Init ==
    /\ lane = <<>> /\ journal = <<>> /\ agentQ = <<>>
    /\ busy = FALSE /\ abortReq = FALSE /\ suspended = FALSE /\ parked = FALSE
    /\ taken = {} /\ queued = {} /\ lost = {} /\ crashLost = {}
    /\ delivered = [m \in Msgs |-> 0]
    /\ aborts = 0 /\ prompts = 0 /\ restarts = 0 /\ stops = 0 /\ crashes = 0
    /\ jfolded = <<>> /\ ustops = 0

Deliver(s) == [m \in Msgs |-> IF m \in Range(s) THEN delivered[m] + 1 ELSE delivered[m]]

Counters == <<aborts, prompts, restarts, stops, crashes>>

Without(q, m) == SelectSeq(q, LAMBDA x : x # m)
Undelivered(q) == SelectSeq(q, LAMBDA x : delivered[x] = 0)

-----------------------------------------------------------------------------
(* A client queues a steer on the session (journaled at admission).          *)
Enqueue(m) ==
    /\ m \notin queued
    /\ lane' = Append(lane, m) /\ journal' = Append(lane, m)
    /\ queued' = queued \cup {m}
    /\ UNCHANGED <<jfolded, ustops, busy, abortReq, suspended, taken, agentQ, parked, delivered,
                   lost, crashLost, Counters>>

(* A user prompt (worker/input.rs): a resume site; its run claims the slot   *)
(* (`claim_run_slot`), which unparks the parked rows.                         *)
Prompt ==
    /\ ~busy /\ prompts < MaxPrompts
    /\ busy' = TRUE /\ abortReq' = FALSE /\ suspended' = FALSE /\ parked' = FALSE
    /\ prompts' = prompts + 1
    /\ UNCHANGED <<jfolded, ustops, lane, journal, taken, agentQ, delivered, queued, lost,
                   crashLost, aborts, restarts, stops, crashes>>

(* `TurnRunner::run`: an idle, unsuspended session takes the lane as a turn;  *)
(* its prompt rows persist as the turn starts.                                 *)
Pickup ==
    /\ ~busy /\ ~suspended /\ lane # <<>>
    /\ delivered' = Deliver(lane)
    /\ lane' = <<>> /\ journal' = <<>>
    /\ busy' = TRUE /\ abortReq' = FALSE /\ parked' = FALSE
    /\ UNCHANGED <<jfolded, ustops, suspended, taken, agentQ, queued, lost, crashLost, Counters>>

(* `WorkerSteeringFold::take` at a boundary of the running turn.               *)
Take ==
    /\ busy /\ ~abortReq /\ ~suspended /\ lane # <<>>
    /\ taken' = taken \cup Range(lane)
    /\ lane' = <<>>
    /\ journal' = <<>>                      \* publish(): "steer_folded" checkpoint
    /\ jfolded' = IF Durable THEN jfolded \o lane ELSE jfolded
    /\ UNCHANGED <<ustops, busy, abortReq, suspended, agentQ, parked, delivered, queued,
                   lost, crashLost, Counters>>

(* `fold_queued_steers`: admitted -> agent.steer + settled(Ok).                *)
AdmitOk(m) ==
    /\ m \in taken
    /\ agentQ' = Append(agentQ, m)
    /\ taken' = taken \ {m}
    /\ UNCHANGED <<jfolded, ustops, lane, journal, busy, abortReq, suspended, parked, delivered,
                   queued, lost, crashLost, Counters>>

(* refused (a feature's prompt review) -> settled(Err): back to the front.    *)
AdmitRefused(m) ==
    /\ m \in taken
    /\ lane' = <<m>> \o lane /\ journal' = <<m>> \o lane
    /\ taken' = taken \ {m}
    /\ jfolded' = Without(jfolded, m)
    /\ UNCHANGED <<ustops, busy, abortReq, suspended, agentQ, parked, delivered, queued,
                   lost, crashLost, Counters>>

(* The next model call of the run drains the steering queue into the context. *)
ModelCall ==
    /\ busy /\ ~abortReq /\ ~parked /\ agentQ # <<>>
    /\ delivered' = Deliver(agentQ)
    /\ agentQ' = <<>>
    /\ UNCHANGED <<jfolded, ustops, lane, journal, busy, abortReq, suspended, taken, parked,
                   queued, lost, crashLost, Counters>>

(* `request_abort`.                                                             *)
Abort ==
    /\ busy /\ ~abortReq /\ aborts < MaxAborts
    /\ abortReq' = TRUE /\ suspended' = TRUE
    /\ aborts' = aborts + 1
    /\ UNCHANGED <<jfolded, ustops, lane, journal, busy, taken, agentQ, parked, delivered, queued,
                   lost, crashLost, prompts, restarts, stops, crashes>>

(* The run ends (the boundary hook has settled every taken steer).  A natural *)
(* end has drained the steering queue; an aborted one parks the user's rows.  *)
RunEnd ==
    /\ busy /\ taken = {}
    /\ abortReq \/ agentQ = <<>>
    /\ busy' = FALSE /\ abortReq' = FALSE
    /\ parked' = (agentQ # <<>>)
    \* The settle's checkpoint drops the folded records once the agent holds no
    \* queued rows (every folded steer was read or refused).
    /\ jfolded' = IF agentQ = <<>> THEN <<>> ELSE jfolded
    /\ UNCHANGED <<ustops, lane, journal, suspended, taken, agentQ, delivered, queued,
                   lost, crashLost, Counters>>

(* `resume_queue`: clears the suspension even when nothing is queued.          *)
ResumeQueue ==
    /\ suspended
    /\ suspended' = FALSE
    /\ UNCHANGED <<jfolded, ustops, lane, journal, busy, abortReq, taken, agentQ, parked, delivered,
                   queued, lost, crashLost, Counters>>

(* A daemon-wide graceful shutdown and the next boot's revival: the unread    *)
(* user steers return to the journaled lane (take_unread_user_steers).         *)
DaemonRestart ==
    /\ restarts < MaxRestarts /\ taken = {}
    /\ lane' = agentQ \o lane /\ journal' = agentQ \o lane
    /\ agentQ' = <<>> /\ parked' = FALSE
    /\ busy' = FALSE /\ abortReq' = FALSE /\ suspended' = FALSE
    /\ restarts' = restarts + 1
    /\ jfolded' = <<>>
    /\ UNCHANGED <<ustops, taken, delivered, queued, lost, crashLost, aborts, prompts,
                   stops, crashes>>

(* Idle passivation: gated on idle, empty lanes, no suspension; `shutdown {}`  *)
(* is not daemon-wide, so the agent's memory goes with the process; the       *)
(* session revives later from its (retired) journal.                            *)
Passivate ==
    /\ stops < MaxStops
    /\ ~busy /\ lane = <<>> /\ ~suspended /\ taken = {}
    /\ GateParked => agentQ = <<>>
    /\ lost' = lost \cup Range(agentQ)
    /\ agentQ' = <<>> /\ parked' = FALSE
    /\ journal' = <<>>
    /\ stops' = stops + 1
    /\ jfolded' = <<>>
    /\ UNCHANGED <<ustops, lane, busy, abortReq, suspended, taken, delivered, queued,
                   crashLost, aborts, prompts, restarts, crashes>>

(* SIGKILL / OOM: the revived worker reads the journal.                        *)
(* With `Durable` the relaunched worker's create re-queues the folded records  *)
(* the transcript does not show as delivered, in front of the journaled lane   *)
(* (the next checkpoint journals that lane with no folded records; until then  *)
(* a second crash restores the same lane again).                               *)
Crash ==
    LET restored == IF Durable THEN Undelivered(jfolded) ELSE <<>>
    IN
    /\ crashes < MaxCrashes
    /\ crashLost' = crashLost \cup ((Range(agentQ) \cup taken
                    \cup (Range(lane) \ Range(journal))) \ Range(restored))
    /\ lane' = restored \o journal
    /\ journal' = restored \o journal
    /\ jfolded' = <<>>
    /\ agentQ' = <<>> /\ taken' = {} /\ parked' = FALSE
    /\ busy' = FALSE /\ abortReq' = FALSE /\ suspended' = FALSE
    /\ crashes' = crashes + 1
    /\ UNCHANGED <<ustops, delivered, queued, lost, aborts, prompts, restarts, stops>>

(* A graceful per-session stop (`shutdown {}`: an owner's complete, an owner   *)
(* disconnect, a parent's death).  Its abort settles the run first.  Before    *)
(* gap 2's fix only a daemon-wide shutdown handed the agent's unread steers    *)
(* back; with it every graceful stop returns them to the lane the clients see. *)
UserStop ==
    /\ ustops < MaxUserStops /\ taken = {}
    /\ IF StopHandsBack
       THEN /\ lane' = agentQ \o lane /\ journal' = agentQ \o lane
            /\ UNCHANGED lost
       ELSE /\ lost' = lost \cup Range(agentQ)
            /\ UNCHANGED <<lane, journal>>
    /\ agentQ' = <<>> /\ parked' = FALSE /\ jfolded' = <<>>
    /\ busy' = FALSE /\ abortReq' = FALSE
    /\ ustops' = ustops + 1
    /\ UNCHANGED <<suspended, taken, delivered, queued, crashLost, Counters>>

Next ==
    \/ \E m \in Msgs : Enqueue(m) \/ AdmitOk(m) \/ AdmitRefused(m)
    \/ Prompt \/ Pickup \/ Take \/ ModelCall \/ Abort \/ RunEnd \/ ResumeQueue
    \/ DaemonRestart \/ Passivate \/ Crash \/ UserStop
    \/ UNCHANGED vars

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* A steer reaches the transcript at most once.
AtMostOnce == \A m \in Msgs : delivered[m] <= 1

\* No graceful exit (daemon restart, idle passivation, a per-session stop) drops a steer.
NoGracefulLoss == lost = {}

\* A crash drops no steer (the code documents this gap as known).
NoCrashLoss == crashLost = {}

\* Every queued steer is somewhere: delivered, queued, taken, in the agent, or
\* counted as dropped.
Accounted == \A m \in queued :
    \/ delivered[m] >= 1 \/ m \in Range(lane) \/ m \in taken
    \/ m \in Range(agentQ) \/ m \in lost \/ m \in crashLost

=============================================================================
