----------------------------- MODULE SessionLease -----------------------------
(***************************************************************************)
(* The per-session runtime lease: at most one process owns a session file  *)
(* (and so appends to its journal).                                        *)
(*                                                                         *)
(* Code: crates/pa-daemon/src/lease.rs                                     *)
(*  - `acquire_runtime_session_lease` runs inside `with_lease_guard(...,   *)
(*    GuardWait::ThroughStale)`: up to 3 attempts of                       *)
(*      write a candidate dir with owner.json (pid + start id + token),    *)
(*      `rename(candidate, <lease>.lock)` (fails on an existing lease),    *)
(*      on contention `read_owner`; a live owner refuses                   *)
(*      (`SessionAlreadyActiveError`), a dead one is `reclaim_stale`d      *)
(*      (rename the lease dir away, remove it) and the loop retries.       *)
(*  - `with_lease_guard` serializes those mutations with a bare            *)
(*    `<lease>.lock.guard` mkdir.  A guard older than 5 s is stolen        *)
(*    (`remove_dir_all`) when the LEASE OWNER is provably dead -- the      *)
(*    guard itself carries no holder identity.  The holder removes the     *)
(*    guard with `remove_dir_all` when its action returns, whoever's it is.*)
(*  - `SessionLease::release`: under the guard (Fast), reclaim the lease   *)
(*    dir when its owner token is ours.                                    *)
(*  - `Pinned` (the F2 fix, docs/tla-lifecycle.md): the guard holder pins  *)
(*    its guard dir with an open descriptor (`HeldGuard`) and removes only *)
(*    that inode, and `reclaim_stale` reads the moved dir's owner.json and *)
(*    renames a lease it did not judge back instead of removing it.  FALSE *)
(*    models the code before the fix.  With `Pinned` and not `Occupied`    *)
(*    the reclaim is the two steps the code took after the F2 fix: rename  *)
(*    the lease dir aside (the path is free), then rename a lease it did   *)
(*    not judge back -- which fails when a third process renamed its own   *)
(*    lease into the free path meanwhile, displacing the moved owner.      *)
(*  - `Occupied` (the rest of F2, docs/tla-lifecycle.md): `reclaim_stale`  *)
(*    never moves the lease directory.  It moves the dir's owner.json      *)
(*    aside INSIDE the dir (`owner.json.reclaim-<pid>-<uuid>`), so the     *)
(*    path stays a non-empty dir (`Hollow`: no owner record) that no       *)
(*    acquirer's rename can replace; a judged owner is then removed (the   *)
(*    aside file, then a non-recursive rmdir), any other is linked back.   *)
(*    A hollow dir whose reclaimer died is repaired by the next reclaim    *)
(*    (its aside record is linked back); a live reclaimer's is left alone. *)
(*                                                                         *)
(* The owner check is pid based (`owner_alive`), so without stalls the     *)
(* only staleness is a dead process.  Time is abstract: the guard becomes  *)
(* `guardOld` only while its holder is dead or stalled.                    *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Proc,       \* worker processes opening the same session file
    NoProc,
    Hollow,     \* the lease dir exists with its owner record moved aside
    MaxStalls,
    MaxAttempts, \* the `for _ in 0..3` loop
    Pinned,     \* guard identity and compare-and-reclaim (F2 fix) are in the code
    Occupied    \* the reclaim keeps the path occupied (rest of F2) is in the code

ASSUME NoProc \notin Proc /\ Hollow \notin Proc \cup {NoProc}

Slot == Proc \cup {NoProc, Hollow}

VARIABLES
    pc,         \* pc[w]
    alive, stalled, stalls,
    lease,      \* owner pid recorded in <lease>.lock/owner.json (NoProc: no dir;
                \* Hollow: the dir with its record moved aside)
    aside,      \* aside[w]: the owner record w's reclaim moved aside (NoProc: none)
    hollowBy,   \* whose reclaim made the dir hollow (NoProc: not hollow)
    guard,      \* the guard dir exists
    guardOld,   \* its mtime is older than STALE_GUARD_AFTER
    guardBy,    \* who created the current guard dir (NoProc: none)
    judged,     \* judged[w]: the lease owner w read before its reclaim
    attempts,   \* attempts[w] inside the 3-attempt loop
    owns        \* owns[w]: w returned Ok(SessionLease) and has not released

vars == <<pc, alive, stalled, stalls, lease, aside, hollowBy, guard, guardOld, guardBy,
          judged, attempts, owns>>

Pcs == {"idle", "guardwait", "rename", "readowner", "reclaim", "reclaimcheck",
        "leaveguard_ok", "leaveguard_refused", "owner", "relguard",
        "release", "done", "refused"}

TypeOK ==
    /\ pc \in [Proc -> Pcs]
    /\ alive \in [Proc -> BOOLEAN]
    /\ stalled \in [Proc -> BOOLEAN]
    /\ stalls \in 0..MaxStalls
    /\ lease \in Slot
    /\ aside \in [Proc -> Proc \cup {NoProc}]
    /\ hollowBy \in Proc \cup {NoProc}
    /\ guard \in BOOLEAN
    /\ guardOld \in BOOLEAN
    /\ guardBy \in Proc \cup {NoProc}
    /\ judged \in [Proc -> Slot]
    /\ attempts \in [Proc -> 0..MaxAttempts]
    /\ owns \in [Proc -> BOOLEAN]

Init ==
    /\ pc = [w \in Proc |-> "idle"]
    /\ alive = [w \in Proc |-> TRUE]
    /\ stalled = [w \in Proc |-> FALSE]
    /\ stalls = 0
    /\ lease = NoProc
    /\ aside = [w \in Proc |-> NoProc]
    /\ hollowBy = NoProc
    /\ guard = FALSE
    /\ guardOld = FALSE
    /\ guardBy = NoProc
    /\ judged = [w \in Proc |-> NoProc]
    /\ attempts = [w \in Proc |-> 0]
    /\ owns = [w \in Proc |-> FALSE]

Runs(w) == alive[w] /\ ~stalled[w]
\* `!owner_alive`, or no owner.json (also a hollow dir)
OwnerDead == IF lease \in {NoProc, Hollow} THEN TRUE ELSE ~alive[lease]

\* Who is inside a guarded section (for the guard-age rule).
InGuard(w) == pc[w] \in {"rename", "readowner", "reclaim", "reclaimcheck",
                         "leaveguard_ok", "leaveguard_refused", "release"}

Goto(w, l) == pc' = [pc EXCEPT ![w] = l]

-----------------------------------------------------------------------------
Start(w) ==   \* a worker's create/reopen calls acquire_runtime_session_lease
    /\ Runs(w) /\ pc[w] = "idle"
    /\ Goto(w, "guardwait")
    /\ UNCHANGED <<aside, hollowBy, alive, stalled, stalls, lease, guard, guardOld, guardBy, judged,
                   attempts, owns>>

(* `with_lease_guard`: `create_dir(guard)`.                                   *)
TakeGuard(w) ==
    /\ Runs(w) /\ pc[w] \in {"guardwait", "relguard"}
    /\ ~guard
    /\ guard' = TRUE /\ guardOld' = FALSE /\ guardBy' = w
    /\ Goto(w, IF pc[w] = "guardwait" THEN "rename" ELSE "release")
    /\ attempts' = [attempts EXCEPT ![w] = 0]
    /\ UNCHANGED <<aside, hollowBy, alive, stalled, stalls, lease, judged, owns>>

(* The stale-guard steal: mtime older than 5 s AND the lease owner dead.     *)
StealGuard(w) ==
    /\ Runs(w) /\ pc[w] = "guardwait"
    /\ guard /\ guardOld /\ OwnerDead
    /\ guard' = FALSE /\ guardBy' = NoProc
    /\ UNCHANGED <<aside, hollowBy, pc, alive, stalled, stalls, lease, guardOld, judged, attempts, owns>>

(* ThroughStale deadline: "Could not coordinate session lease".              *)
GuardTimeout(w) ==
    /\ Runs(w) /\ pc[w] = "guardwait" /\ guard
    /\ Goto(w, "refused")
    /\ UNCHANGED <<aside, hollowBy, alive, stalled, stalls, lease, guard, guardOld, guardBy, judged,
                   attempts, owns>>

(* `fs::rename(&candidate, &directory)`.                                      *)
Rename(w) ==
    /\ Runs(w) /\ pc[w] = "rename"
    /\ IF lease = NoProc
       THEN /\ lease' = w
            /\ owns' = [owns EXCEPT ![w] = TRUE]
            /\ Goto(w, "leaveguard_ok")
       ELSE /\ Goto(w, "readowner")      \* EEXIST/ENOTEMPTY: contention
            /\ UNCHANGED <<aside, hollowBy, lease, owns>>
    /\ UNCHANGED <<aside, hollowBy, alive, stalled, stalls, guard, guardOld, guardBy, judged, attempts>>

(* `read_owner` + `lease_reclaimable`.                                        *)
ReadOwner(w) ==
    /\ Runs(w) /\ pc[w] = "readowner"
    /\ IF OwnerDead
       THEN Goto(w, "reclaim")
       ELSE Goto(w, "leaveguard_refused")  \* SessionAlreadyActiveError
    /\ judged' = [judged EXCEPT ![w] = lease]
    /\ UNCHANGED <<aside, hollowBy, alive, stalled, stalls, lease, guard, guardOld, guardBy, attempts, owns>>

NextAttempt(w) ==
    /\ attempts' = [attempts EXCEPT ![w] = attempts[w] + 1]
    /\ Goto(w, IF attempts[w] + 1 < MaxAttempts THEN "rename" ELSE "leaveguard_refused")

(* `reclaim_stale` before the F2 fix: renames away WHATEVER lease dir is there. *)
ReclaimUnpinned(w) ==
    /\ Runs(w) /\ pc[w] = "reclaim" /\ ~Pinned
    /\ lease' = NoProc
    /\ NextAttempt(w)
    /\ UNCHANGED <<aside, hollowBy, alive, stalled, stalls, guard, guardOld, guardBy, judged, owns>>

(* The first step of the pinned reclaim.  Without `Occupied`: rename the lease *)
(* dir aside, leaving the path free.  With it: move the owner record aside      *)
(* inside the dir (the path stays occupied), or repair a hollow dir whose       *)
(* reclaimer died, or leave a live reclaimer's hollow dir alone.               *)
ReclaimMove(w) ==
    /\ Runs(w) /\ pc[w] = "reclaim" /\ Pinned
    /\ \/ /\ lease = NoProc            \* NotFound: the path is already free
          /\ NextAttempt(w)
          /\ UNCHANGED <<lease, aside, hollowBy>>
       \/ /\ lease \in Proc
          /\ aside' = [aside EXCEPT ![w] = lease]
          /\ lease' = IF Occupied THEN Hollow ELSE NoProc
          /\ hollowBy' = IF Occupied THEN w ELSE hollowBy
          /\ Goto(w, "reclaimcheck")
          /\ UNCHANGED attempts
       \/ /\ lease = Hollow
          /\ IF alive[hollowBy]
             THEN UNCHANGED <<lease, aside, hollowBy>>
             ELSE /\ lease' = aside[hollowBy]
                  /\ aside' = [aside EXCEPT ![hollowBy] = NoProc]
                  /\ hollowBy' = NoProc
          /\ NextAttempt(w)
    /\ UNCHANGED <<alive, stalled, stalls, guard, guardOld, guardBy, judged, owns>>

(* The second step: the moved record is the judged one -> the lease goes; any *)
(* other is put back.  Without `Occupied` the rename back fails when another  *)
(* process renamed its own lease into the free path meanwhile: the moved      *)
(* owner stays aside, displaced.                                              *)
ReclaimCheck(w) ==
    /\ Runs(w) /\ pc[w] = "reclaimcheck"
    /\ IF aside[w] = judged[w]
       THEN lease' = IF Occupied THEN NoProc ELSE lease
       ELSE lease' = IF Occupied \/ lease = NoProc THEN aside[w] ELSE lease
    /\ aside' = [aside EXCEPT ![w] = NoProc]
    /\ hollowBy' = IF Occupied THEN NoProc ELSE hollowBy
    /\ NextAttempt(w)
    /\ UNCHANGED <<alive, stalled, stalls, guard, guardOld, guardBy, judged, owns>>

Reclaim(w) == ReclaimUnpinned(w) \/ ReclaimMove(w) \/ ReclaimCheck(w)

(* The guard's `remove_dir_all` after the action returns: before the fix     *)
(* whoever's guard is there; with it, only the holder's own (`HeldGuard`).     *)
DropGuard(w) ==
    IF Pinned /\ guardBy # w
    THEN UNCHANGED <<aside, hollowBy, guard, guardBy>>
    ELSE guard' = FALSE /\ guardBy' = NoProc

LeaveGuard(w) ==
    /\ Runs(w) /\ pc[w] \in {"leaveguard_ok", "leaveguard_refused"}
    /\ DropGuard(w)
    /\ Goto(w, IF pc[w] = "leaveguard_ok" THEN "owner" ELSE "refused")
    /\ UNCHANGED <<aside, hollowBy, alive, stalled, stalls, lease, guardOld, judged, attempts, owns>>

(* `SessionLease::release` -> `with_lease_guard(Fast)`.                       *)
BeginRelease(w) ==
    /\ Runs(w) /\ pc[w] = "owner"
    /\ Goto(w, "relguard")
    /\ UNCHANGED <<aside, hollowBy, alive, stalled, stalls, lease, guard, guardOld, guardBy, judged,
                   attempts, owns>>

Release(w) ==   \* token match -> reclaim_stale; then the guard goes
    /\ Runs(w) /\ pc[w] = "release"
    /\ lease' = IF lease = w THEN NoProc ELSE lease
    /\ DropGuard(w)
    /\ owns' = [owns EXCEPT ![w] = FALSE]
    /\ Goto(w, "done")
    /\ UNCHANGED <<aside, hollowBy, alive, stalled, stalls, guardOld, judged, attempts>>

Crash(w) ==
    /\ alive[w]
    /\ alive' = [alive EXCEPT ![w] = FALSE]
    /\ stalled' = [stalled EXCEPT ![w] = FALSE]
    /\ owns' = [owns EXCEPT ![w] = FALSE]
    /\ UNCHANGED <<aside, hollowBy, pc, stalls, lease, guard, guardOld, guardBy, judged, attempts>>

Stall(w) ==
    /\ alive[w] /\ ~stalled[w] /\ stalls < MaxStalls
    /\ stalled' = [stalled EXCEPT ![w] = TRUE]
    /\ stalls' = stalls + 1
    /\ UNCHANGED <<aside, hollowBy, pc, alive, lease, guard, guardOld, guardBy, judged, attempts, owns>>

Resume(w) ==
    /\ alive[w] /\ stalled[w]
    /\ stalled' = [stalled EXCEPT ![w] = FALSE]
    /\ UNCHANGED <<aside, hollowBy, pc, alive, stalls, lease, guard, guardOld, guardBy, judged, attempts,
                   owns>>

(* Wall-clock time passes past 5 s while nobody finishes the guarded section. *)
AgeGuard ==
    /\ guard /\ ~guardOld
    /\ \A w \in Proc : InGuard(w) => (~alive[w] \/ stalled[w])
    /\ guardOld' = TRUE
    /\ UNCHANGED <<aside, hollowBy, pc, alive, stalled, stalls, lease, guard, guardBy, judged, attempts,
                   owns>>

Step(w) ==
    \/ Start(w) \/ TakeGuard(w) \/ StealGuard(w) \/ GuardTimeout(w)
    \/ Rename(w) \/ ReadOwner(w) \/ Reclaim(w) \/ LeaveGuard(w)
    \/ BeginRelease(w) \/ Release(w)

Done == (\A w \in Proc : pc[w] \in {"done", "refused"} \/ ~alive[w]) /\ UNCHANGED vars

Next == (\E w \in Proc : Step(w) \/ Crash(w) \/ Stall(w) \/ Resume(w)) \/ AgeGuard \/ Done

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* At most one live process believes it owns the session (and appends to it).
SingleLiveOwner == \A v, w \in Proc : (alive[v] /\ owns[v] /\ alive[w] /\ owns[w]) => v = w

\* Whoever owns the session is the owner recorded on disk (or its record is
\* moved aside inside the occupied dir by a reclaim that will put it back).
OwnerRecorded == \A w \in Proc : (alive[w] /\ owns[w]) =>
    \/ lease = w
    \/ lease = Hollow /\ aside[hollowBy] = w

\* At most one live process is inside the guarded section.
GuardExclusive == \A v, w \in Proc :
    (alive[v] /\ InGuard(v) /\ alive[w] /\ InGuard(w)) => v = w

=============================================================================
