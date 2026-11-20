---------------------------- MODULE ChildAdoption ----------------------------
(***************************************************************************)
(* Idempotent `rlm.spawn(child_id=X)` across parent restarts.              *)
(*                                                                         *)
(* Code:                                                                   *)
(*  - crates/pa-daemon/src/rlm_children/host.rs                            *)
(*    `SupervisorChildSessions::spawn` (RlmSubagentHost): with a caller-   *)
(*    picked id it first scans the in-memory registry: a record with that  *)
(*    id answers its handle (adopt), or `rlm_child_lost` when              *)
(*    `lost_at_restart`; with no record, an existing child session dir     *)
(*    (`rlm_child_session_dir_path`) refuses as `rlm_admission_unknown`.   *)
(*    Otherwise the admission awaits (name check, model resolution), then  *)
(*    `child_session_dir` -> `rlm_child_session_dir` (`create_dir_all`),  *)
(*    `create_child` (the child worker; its ledger spawn edge and display),*)
(*    and only then pushes the record into `children`.                     *)
(*  - crates/pa-daemon/src/rlm_children/registry.rs `reseed_from_ledger`:  *)
(*    a restarted parent relists its ledger children                        *)
(*    (`ledger_child_records`: a display still `running` and not notified  *)
(*    relists `lost_at_restart`), then adopts each one whose worker answers*)
(*    `child_busy`, at most RLM_RESTART_ADOPTIONS_MAX (5) times per child  *)
(*    (the count lives in the child's display).  The worker awaits it      *)
(*    inside `create` (worker/create.rs:274) before any cell can run, so   *)
(*    it is one atomic step here.                                           *)
(*  - crates/pa-daemon/src/supervisor/sessions.rs `handle_create`: a       *)
(*    `kind: "subagent"` create reserves its name for the whole admission  *)
(*    (`reserve_subagent_create_name`) and refuses a name a resident       *)
(*    already has (`assert_session_name_available`).  The host passes the  *)
(*    same name for the same id (`create_default_rlm_subagent_session_name*)
(*    (prompt, child_id)`, or the caller's explicit name), so a second     *)
(*    create for an id is refused there.                                    *)
(*  - The callers (pa-core factory executor, `rlm.workflow`) write the id  *)
(*    durably before the spawn and re-drive it after a restart.            *)
(*  - `Reserved` (the F4 fix, docs/tla-lifecycle.md): the host reserves a  *)
(*    caller-picked id synchronously before its checks                     *)
(*    (`rlm_children/child_id_reservation.rs`) and holds it until the      *)
(*    admission settles; a concurrent spawn of the id waits for the settle *)
(*    and checks again. FALSE models the code before the fix.              *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Ids,          \* caller-picked child ids
    PerId,        \* concurrent spawn requests per id (1: one owner re-driving it)
    MaxRestarts,  \* parent worker restarts
    Cap,          \* RLM_RESTART_ADOPTIONS_MAX (5 in the code; scaled down)
    Reserved      \* the host's child-id reservation (F4 fix) is in the code

\* A request is <<id, n>>: the n-th caller of that id.
Reqs == Ids \X (1..PerId)
Callers == [r \in Reqs |-> r[1]]

VARIABLES
    registry,   \* registry[x] \in {"none", "live", "lost"}: the parent's `children`
    dir,        \* dir[x]: the child session dir exists on disk
    edge,       \* edge[x]: the ledger spawn edge exists
    status,     \* status[x] \in {"none", "running", "done"}: the child's display
    adoptions,  \* adoptions[x]: display.restart_adoptions
    childAlive, \* childAlive[x]: the child worker answers
    spawned,    \* ghost: how many child workers were ever created for x
    named,      \* named[x]: the supervisor holds x's subagent name (reserved or resident)
    pc,         \* pc[r]: the request's progress in `spawn`
    held,       \* held[x]: the request holding x's id reservation ({} or {r})
    raceUnknown, \* ghost: "admission unknown" answered over a concurrent admission
    restarts

vars == <<registry, dir, edge, status, adoptions, childAlive, spawned, named, pc, held,
          raceUnknown, restarts>>

ReqPcs == {"idle", "check", "admit", "create", "register", "killed",
           "adopted", "spawned", "lost", "unknown", "namerefused"}

TypeOK ==
    /\ registry \in [Ids -> {"none", "live", "lost"}]
    /\ dir \in [Ids -> BOOLEAN] /\ edge \in [Ids -> BOOLEAN]
    /\ status \in [Ids -> {"none", "running", "done"}]
    /\ adoptions \in [Ids -> Nat]
    /\ childAlive \in [Ids -> BOOLEAN]
    /\ spawned \in [Ids -> Nat]
    /\ named \in [Ids -> BOOLEAN]
    /\ pc \in [Reqs -> ReqPcs]
    /\ held \in [Ids -> SUBSET Reqs]
    /\ raceUnknown \in BOOLEAN
    /\ restarts \in 0..MaxRestarts

Init ==
    /\ registry = [x \in Ids |-> "none"]
    /\ dir = [x \in Ids |-> FALSE] /\ edge = [x \in Ids |-> FALSE]
    /\ status = [x \in Ids |-> "none"]
    /\ adoptions = [x \in Ids |-> 0]
    /\ childAlive = [x \in Ids |-> FALSE]
    /\ spawned = [x \in Ids |-> 0]
    /\ named = [x \in Ids |-> FALSE]
    /\ pc = [r \in Reqs |-> "idle"]
    /\ held = [x \in Ids |-> {}]
    /\ raceUnknown = FALSE
    /\ restarts = 0

Goto(r, l) == pc' = [pc EXCEPT ![r] = l]
Disk == <<dir, edge, status, adoptions, childAlive, spawned, named>>

-----------------------------------------------------------------------------
(* The caller issues the spawn (first drive, or a re-drive after a restart).   *)
Issue(r) ==
    /\ pc[r] \in {"idle", "killed"}
    /\ Goto(r, "check")
    /\ UNCHANGED <<registry, Disk, held, raceUnknown, restarts>>

(* host.rs: registry scan, then the dir probe.  With the fix, under the id     *)
(* reservation: a request whose id another admission holds waits here, and a  *)
(* request that goes on to admit keeps the reservation.                        *)
Check(r) ==
    /\ pc[r] = "check"
    /\ LET x == Callers[r]
           next == CASE registry[x] = "lost" -> "lost"
                     [] registry[x] = "live" -> "adopted"
                     [] dir[x]               -> "unknown"
                     [] OTHER                -> "admit"
       IN /\ Reserved => held[x] = {}
          /\ Goto(r, next)
          /\ held' = IF Reserved /\ next = "admit"
                     THEN [held EXCEPT ![x] = {r}] ELSE held
          /\ raceUnknown' = (raceUnknown \/
                (next = "unknown" /\ \E q \in Reqs \ {r} :
                    Callers[q] = x /\ pc[q] \in {"admit", "create", "register"}))
    /\ UNCHANGED <<registry, Disk, restarts>>

(* The admission's awaits end in `child_session_dir` (create_dir_all).         *)
MakeDir(r) ==
    /\ pc[r] = "admit"
    /\ dir' = [dir EXCEPT ![Callers[r]] = TRUE]
    /\ Goto(r, "create")
    /\ UNCHANGED <<registry, edge, status, adoptions, childAlive, spawned, named, held,
                   raceUnknown, restarts>>

(* `create_child` -> supervisor `handle_create`: the name reservation, then   *)
(* the child worker, its ledger edge and running display.                      *)
CreateChild(r) ==
    /\ pc[r] = "create"
    /\ LET x == Callers[r] IN
       IF named[x]
       THEN /\ Goto(r, "namerefused")   \* "Agent name ... is unavailable"
            /\ held' = [held EXCEPT ![x] = @ \ {r}]
            /\ UNCHANGED <<spawned, childAlive, edge, status, named>>
       ELSE /\ spawned' = [spawned EXCEPT ![x] = @ + 1]
            /\ childAlive' = [childAlive EXCEPT ![x] = TRUE]
            /\ edge' = [edge EXCEPT ![x] = TRUE]
            /\ status' = [status EXCEPT ![x] = "running"]
            /\ named' = [named EXCEPT ![x] = TRUE]
            /\ Goto(r, "register")
            /\ UNCHANGED held
    /\ UNCHANGED <<registry, dir, adoptions, raceUnknown, restarts>>

(* `this.children.lock().await.push(record)`.                                 *)
Register(r) ==
    /\ pc[r] = "register"
    /\ registry' = [registry EXCEPT ![Callers[r]] = "live"]
    /\ Goto(r, "spawned")
    /\ held' = [held EXCEPT ![Callers[r]] = @ \ {r}]   \* the reservation drops
    /\ UNCHANGED <<Disk, raceUnknown, restarts>>

(* Child side.                                                                 *)
ChildFinish(x) ==   \* the run settles; its terminal notice is claimed
    /\ childAlive[x] /\ status[x] = "running"
    /\ status' = [status EXCEPT ![x] = "done"]
    /\ UNCHANGED <<registry, dir, edge, adoptions, childAlive, spawned, named, pc, held,
                   raceUnknown, restarts>>

ChildDie(x) ==
    /\ childAlive[x]
    /\ childAlive' = [childAlive EXCEPT ![x] = FALSE]
    /\ UNCHANGED <<registry, dir, edge, status, adoptions, spawned, named, pc, held,
                   raceUnknown, restarts>>

(* The parent worker restarts: its in-memory registry and in-flight spawns die;*)
(* the new worker's `create` runs `reseed_from_ledger` (relist + adopt) before *)
(* anything can call `spawn` again.                                             *)
RestartAndReseed ==
    /\ restarts < MaxRestarts
    /\ restarts' = restarts + 1
    /\ pc' = [r \in Reqs |-> IF pc[r] \in {"check", "admit", "create", "register"}
                             THEN "killed" ELSE pc[r]]
    /\ LET adopt(x) == /\ edge[x] /\ status[x] = "running"
                       /\ childAlive[x] /\ adoptions[x] < Cap
       IN /\ registry' = [x \in Ids |->
                 IF ~edge[x] THEN "none"
                 ELSE IF status[x] = "running" /\ ~adopt(x) THEN "lost"
                 ELSE "live"]
          /\ adoptions' = [x \in Ids |-> IF adopt(x) THEN adoptions[x] + 1 ELSE adoptions[x]]
    /\ held' = [x \in Ids |-> {}]   \* reservations are memory only
    /\ UNCHANGED <<dir, edge, status, childAlive, spawned, named, raceUnknown>>

Next ==
    \/ \E r \in Reqs : Issue(r) \/ Check(r) \/ MakeDir(r) \/ CreateChild(r) \/ Register(r)
    \/ \E x \in Ids : ChildFinish(x) \/ ChildDie(x)
    \/ RestartAndReseed
    \/ UNCHANGED vars   \* everything settled

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* A child id is never spawned twice.
NoDoubleSpawn == \A x \in Ids : spawned[x] <= 1

\* The restart adoption cap holds.
CapHolds == \A x \in Ids : adoptions[x] <= Cap

\* "child lost" is only ever answered for a child that is gone (or capped).
LostOnlyIfGone == \A r \in Reqs :
    pc[r] = "lost" => (~childAlive[Callers[r]] \/ adoptions[Callers[r]] >= Cap
                       \/ status[Callers[r]] # "running")

\* Every request for an id ends with the id's own answer (a handle, "child
\* lost" or "admission unknown"), never an unrelated admission error.
IdempotentAnswer == \A r \in Reqs : pc[r] # "namerefused"

\* "admission unknown" is for an id a crash may have admitted, never for one a
\* concurrent request of this same parent is admitting right now (the second
\* caller should get the first's handle).
NoConcurrentUnknown == ~raceUnknown

=============================================================================
