---------------------------- MODULE WorkerRelaunch ----------------------------
(***************************************************************************)
(* One resident session in the supervisor: its worker process, the crash   *)
(* watch that restarts it, and the client `retry` that relaunches it.      *)
(*                                                                         *)
(* Code (crates/pa-daemon/src/supervisor/supervision.rs unless noted):     *)
(*  - `watch_worker` / `watch_worker_owned`: each arm takes a new          *)
(*    `monitor_epoch`; on the watched process's exit it returns if         *)
(*    `superseded` (epoch moved, or stopping), else counts a failure       *)
(*    (`next_failure_count`), gives up past MAX_CONSECUTIVE_FAILURES (5)   *)
(*    -- persists `Failed`, removes the resident and kills the id's        *)
(*    same-socket workers (`boot_reap::reap_abandoned_workers`) -- or      *)
(*    sleeps the backoff, re-checks `superseded`, and `relaunch_worker`s.  *)
(*    A relaunch that returned Err leaves pid 0, and the loop falls        *)
(*    straight into the failure arm again.                                 *)
(*  - `relaunch_worker`: `spawn_worker_process` (spawn, write the new pid  *)
(*    into the descriptor, `probe_worker_socket` on the resident's ONE     *)
(*    worker socket path), `connect_worker` (connect to that path,         *)
(*    replace the resident's connection), replay `create` over that        *)
(*    connection; any failure kills the child it spawned.                  *)
(*  - The worker (`worker/connection.rs` `Worker::serve`) refuses to start *)
(*    when a live listener holds its socket (`prepare_socket_path`:        *)
(*    "Daemon socket already in use"); `worker/create.rs` `handle_create`  *)
(*    answers a second create idempotently; a first create takes the       *)
(*    session lease (`lease.rs`, pid based; modelled atomically here, see  *)
(*    SessionLease.tla).                                                   *)
(*  - `ownership.rs` (the `retry` command, TS `retryWorkerRecovery`): when *)
(*    the resident is not connected it resets the failure count, bumps     *)
(*    `monitor_epoch`, and `relaunch_supervised` -> `relaunch_worker` and  *)
(*    `spawn_monitor` (another epoch) for the outcome.                     *)
(*                                                                         *)
(* `Serialized` (the F3 fix, docs/tla-lifecycle.md): the resident's        *)
(* relaunch claim (`registry.rs` `claim_relaunch` / `try_claim_relaunch`)  *)
(* spans a whole `relaunch_worker`. The crash watch takes it after its     *)
(* backoff and re-checks `superseded` under it; `retry` takes it before    *)
(* touching anything and is refused ("Session worker is recovering") while *)
(* a relaunch holds it. FALSE models the code before the fix.              *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxPid,       \* process ids 1..MaxPid (spawns are bounded for TLC)
    MaxFailures,  \* MAX_CONSECUTIVE_FAILURES (5 in the code; scaled down)
    MaxCrashes,   \* environment crashes of a bound worker
    MaxRetries,   \* client `retry` commands
    Slots,        \* task slots (crash watches and retry relaunches)
    Serialized    \* the relaunch claim (F3 fix) is in the code

Pids == 1..MaxPid
NoPid == 0

VARIABLES
    proc,      \* proc[p] \in {"none", "booting", "bound", "exited"}
    wsock,     \* who listens on the worker socket path (NoPid: no file)
    lease,     \* session lease owner recorded on disk (NoPid: none)
    conn,      \* the resident's current connection target (NoPid: none)
    epoch,     \* resident.monitor_epoch
    failures,  \* resident.consecutive_failures
    givenUp,   \* the watch gave up: lifecycle Failed, resident removed
    nextPid,
    task,      \* task[i] = [kind, ep, pc, child]
    crashes, retries,
    claim,     \* the slot holding the resident's relaunch claim (0: none)
    killedHealthy \* ghost: the give-up killed a live worker serving the session

vars == <<proc, wsock, lease, conn, epoch, failures, givenUp, nextPid, task,
          crashes, retries, claim, killedHealthy>>

Kinds == {"free", "monitor", "retry"}
TaskPcs == {"idle", "watch", "exited", "backoff", "claim", "spawn", "probe",
            "connect", "create", "done"}

Free == [kind |-> "free", ep |-> 0, pc |-> "idle", child |-> NoPid]

TypeOK ==
    /\ proc \in [Pids -> {"none", "booting", "bound", "exited"}]
    /\ wsock \in Pids \cup {NoPid}
    /\ lease \in Pids \cup {NoPid}
    /\ conn \in Pids \cup {NoPid}
    /\ epoch \in Nat /\ failures \in Nat
    /\ givenUp \in BOOLEAN
    /\ nextPid \in 1..(MaxPid + 1)
    /\ task \in [Slots -> [kind : Kinds, ep : Nat, pc : TaskPcs, child : Pids \cup {NoPid}]]
    /\ claim \in Slots \cup {0}
    /\ killedHealthy \in BOOLEAN

Live(p) == p # NoPid /\ proc[p] \in {"booting", "bound"}
Bound(p) == p # NoPid /\ proc[p] = "bound"
Connected == Bound(conn)          \* route_state().connected
Healthy == ~givenUp /\ Connected /\ lease = conn

Init ==
    /\ proc = [p \in Pids |-> IF p = 1 THEN "bound" ELSE "none"]
    /\ wsock = 1 /\ lease = 1 /\ conn = 1
    /\ epoch = 1 /\ failures = 0 /\ givenUp = FALSE
    /\ nextPid = 2
    /\ task = [i \in Slots |-> IF i = 1
                 THEN [kind |-> "monitor", ep |-> 1, pc |-> "watch", child |-> 1]
                 ELSE Free]
    /\ crashes = 0 /\ retries = 0
    /\ claim = 0
    /\ killedHealthy = FALSE

Superseded(i) == givenUp \/ task[i].ep # epoch

SetPc(i, l) == task' = [task EXCEPT ![i].pc = l]

\* Kill the child a failed relaunch spawned ("Never leave a spawned-but-unwired
\* worker process behind").
KillChild(i) ==
    proc' = IF task[i].child # NoPid /\ Live(task[i].child)
            THEN [proc EXCEPT ![task[i].child] = "exited"] ELSE proc

FreeSlot == CHOOSE j \in Slots : task[j].kind = "free"
HasFreeSlot == \E j \in Slots : task[j].kind = "free"

-----------------------------------------------------------------------------
(* Worker process side.                                                        *)

(* `Worker::serve`: `prepare_socket_path` then `bind_transport`.              *)
Boot(p) ==
    /\ proc[p] = "booting"
    /\ IF Bound(wsock)
       THEN /\ proc' = [proc EXCEPT ![p] = "exited"]   \* already in use
            /\ UNCHANGED wsock
       ELSE /\ proc' = [proc EXCEPT ![p] = "bound"]     \* stale file unlinked
            /\ wsock' = p
    /\ UNCHANGED <<claim, lease, conn, epoch, failures, givenUp, nextPid, task,
                   crashes, retries, killedHealthy>>

Crash(p) ==
    /\ Bound(p) /\ crashes < MaxCrashes
    /\ proc' = [proc EXCEPT ![p] = "exited"]
    /\ crashes' = crashes + 1
    /\ UNCHANGED <<claim, wsock, lease, conn, epoch, failures, givenUp, nextPid, task,
                   retries, killedHealthy>>

-----------------------------------------------------------------------------
(* Supervisor tasks.                                                            *)

(* `watch_worker_owned`: the watched child exited (or there is none: pid 0).  *)
WatchExit(i) ==
    /\ task[i].kind = "monitor" /\ task[i].pc = "watch"
    /\ IF task[i].child = NoPid THEN TRUE ELSE proc[task[i].child] = "exited"
    /\ SetPc(i, "exited")
    /\ UNCHANGED <<claim, proc, wsock, lease, conn, epoch, failures, givenUp, nextPid,
                   crashes, retries, killedHealthy>>

(* `superseded` check, `next_failure_count`, give-up or backoff.               *)
Count(i) ==
    /\ task[i].kind = "monitor" /\ task[i].pc = "exited"
    /\ IF Superseded(i)
       THEN /\ SetPc(i, "done")
            /\ UNCHANGED <<proc, failures, givenUp, killedHealthy>>
       ELSE IF failures + 1 > MaxFailures
       THEN /\ failures' = failures + 1
            /\ givenUp' = TRUE
            /\ killedHealthy' = (killedHealthy \/ Healthy)
            \* reap_abandoned_workers: the id's same-socket workers die
            /\ proc' = [p \in Pids |-> IF Live(p) THEN "exited" ELSE proc[p]]
            /\ SetPc(i, "done")
       ELSE /\ failures' = failures + 1
            /\ SetPc(i, "backoff")
            /\ UNCHANGED <<proc, givenUp, killedHealthy>>
    /\ UNCHANGED <<claim, wsock, lease, conn, epoch, nextPid, crashes, retries>>

(* After the backoff sleep: "a superseded watch must not relaunch a second    *)
(* worker next to the new owner's".  With the fix, the watch next waits for   *)
(* the relaunch claim.                                                          *)
Backoff(i) ==
    /\ task[i].kind = "monitor" /\ task[i].pc = "backoff"
    /\ SetPc(i, IF Superseded(i) THEN "done"
                 ELSE IF Serialized THEN "claim" ELSE "spawn")
    /\ UNCHANGED <<claim, proc, wsock, lease, conn, epoch, failures, givenUp, nextPid,
                   crashes, retries, killedHealthy>>

(* `claim_relaunch().await`, then `superseded` again under the claim.          *)
ClaimRelaunch(i) ==
    /\ task[i].kind = "monitor" /\ task[i].pc = "claim"
    /\ claim = 0
    /\ IF Superseded(i)
       THEN /\ SetPc(i, "done") /\ UNCHANGED claim
       ELSE /\ SetPc(i, "spawn") /\ claim' = i
    /\ UNCHANGED <<proc, wsock, lease, conn, epoch, failures, givenUp, nextPid,
                   crashes, retries, killedHealthy>>

(* `spawn_worker_process`: spawn, publish the pid in the descriptor.          *)
Spawn(i) ==
    /\ task[i].kind \in {"monitor", "retry"} /\ task[i].pc = "spawn"
    /\ nextPid <= MaxPid
    /\ proc' = [proc EXCEPT ![nextPid] = "booting"]
    /\ task' = [task EXCEPT ![i].child = nextPid, ![i].pc = "probe"]
    /\ nextPid' = nextPid + 1
    /\ UNCHANGED <<claim, wsock, lease, conn, epoch, failures, givenUp, crashes,
                   retries, killedHealthy>>

\* How a relaunch ends.  A monitor keeps watching its child (Ok) or falls into
\* the pid-0 failure arm (Err).  A retry hands the outcome to `spawn_monitor`,
\* which takes a new epoch.
Finish1(i, ok) ==
    IF task[i].kind = "monitor"
    THEN /\ task' = [task EXCEPT ![i].pc = IF ok THEN "watch" ELSE "exited",
                                 ![i].child = IF ok THEN task[i].child ELSE NoPid]
         /\ UNCHANGED epoch
    ELSE /\ HasFreeSlot
         /\ LET j == FreeSlot IN
            task' = [task EXCEPT
                       ![i] = Free,
                       ![j] = [kind |-> "monitor", ep |-> epoch + 1,
                               pc |-> IF ok THEN "watch" ELSE "exited",
                               child |-> IF ok THEN task[i].child ELSE NoPid]]
         /\ epoch' = epoch + 1

Finish(i, ok) ==
    /\ claim' = IF claim = i THEN 0 ELSE claim
    /\ Finish1(i, ok)

(* `probe_worker_socket`: anything listening on the path answers.             *)
Probe(i) ==
    /\ task[i].pc = "probe"
    /\ \/ /\ Bound(wsock)
          /\ SetPc(i, "connect")
          /\ UNCHANGED <<proc, epoch, claim>>
       \/ /\ ~Bound(wsock) /\ proc[task[i].child] = "exited"   \* never comes up
          /\ KillChild(i) /\ Finish(i, FALSE)
    /\ UNCHANGED <<wsock, lease, conn, failures, givenUp, nextPid, crashes,
                   retries, killedHealthy>>

(* `connect_worker`: connect to the path, replace the resident connection.    *)
Connect(i) ==
    /\ task[i].pc = "connect"
    /\ \/ /\ Bound(wsock)
          /\ conn' = wsock
          /\ SetPc(i, "create")
          /\ UNCHANGED <<proc, epoch, claim>>
       \/ /\ ~Bound(wsock)
          /\ KillChild(i) /\ Finish(i, FALSE)
          /\ UNCHANGED conn
    /\ UNCHANGED <<wsock, lease, failures, givenUp, nextPid, crashes, retries,
                   killedHealthy>>

(* The `create` replay over the resident's connection.                         *)
Create(i) ==
    /\ task[i].pc = "create"
    /\ LET q == conn IN
       \/ /\ Bound(q) /\ lease = q                       \* idempotent re-create
          /\ Finish(i, TRUE)
          /\ UNCHANGED <<proc, lease>>
       \/ /\ Bound(q) /\ lease # q /\ ~Live(lease)       \* takes the lease
          /\ lease' = q
          /\ Finish(i, TRUE)
          /\ UNCHANGED proc
       \/ /\ (~Bound(q) \/ (lease # q /\ Live(lease)))   \* route error / refused
          /\ KillChild(i) /\ Finish(i, FALSE)
          /\ UNCHANGED lease
    /\ UNCHANGED <<wsock, conn, failures, givenUp, nextPid, crashes, retries,
                   killedHealthy>>

(* `ownership.rs` retry: not connected and not stopping.                        *)
Retry ==
    /\ ~givenUp /\ ~Connected /\ retries < MaxRetries /\ HasFreeSlot
    \* With the fix a retry under a running relaunch is refused (no state change).
    /\ Serialized => claim = 0
    /\ LET j == FreeSlot IN
       /\ task' = [task EXCEPT ![j] = [kind |-> "retry", ep |-> 0, pc |-> "spawn",
                                        child |-> NoPid]]
       /\ claim' = IF Serialized THEN j ELSE claim
    /\ epoch' = epoch + 1        \* "Retire the crash watch before anything awaits"
    /\ failures' = 0
    /\ retries' = retries + 1
    /\ UNCHANGED <<proc, wsock, lease, conn, givenUp, nextPid, crashes,
                   killedHealthy>>

TaskStep(i) ==
    \/ WatchExit(i) \/ Count(i) \/ Backoff(i) \/ ClaimRelaunch(i) \/ Spawn(i)
    \/ Probe(i) \/ Connect(i) \/ Create(i)

Quiet ==   \* nothing left to do: the behavior ends
    /\ \A i \in Slots : ~ENABLED TaskStep(i)
    /\ \A p \in Pids : proc[p] # "booting"
    /\ UNCHANGED vars

Next ==
    \/ \E i \in Slots : TaskStep(i)
    \/ \E p \in Pids : Boot(p) \/ Crash(p)
    \/ Retry
    \/ Quiet

Spec ==
    /\ Init /\ [][Next]_vars
    /\ \A i \in Slots : WF_vars(TaskStep(i))
    /\ \A p \in Pids : WF_vars(Boot(p))

-----------------------------------------------------------------------------
\* At most one worker process listens on the session's worker socket.
OneBoundWorker == \A p, q \in Pids : Bound(p) /\ Bound(q) => p = q

\* The give-up never kills a worker that is serving the session.
NoHealthyGiveUp == ~killedHealthy

\* Every supervisor-spawned process is eventually either the serving worker
\* or dead (no unsupervised leftovers).
NoOrphanWorker == \A p \in Pids : (Bound(p) /\ ~givenUp) =>
    (conn = p \/ \E i \in Slots : task[i].child = p /\ task[i].kind # "free")

\* With fewer crashes than the give-up cap, the session ends up served.
Recovers == <>[]Healthy

=============================================================================
