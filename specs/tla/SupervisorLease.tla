--------------------------- MODULE SupervisorLease ---------------------------
(***************************************************************************)
(* The supervisor's socket lease: which supervisor process serves the     *)
(* daemon socket.                                                          *)
(*                                                                         *)
(* Code (crates/pa-daemon/src/socket.rs, pa-core/src/platform/lock_dir.rs, *)
(* pa-daemon/src/supervisor.rs `Supervisor::run`):                         *)
(*                                                                         *)
(*  - The lease is a proper-lockfile directory `{socket}.lock` created by  *)
(*    `LockDir::acquire` (mkdir).  It carries NO owner record: staleness   *)
(*    is only its mtime (`LOCK_STALE_AFTER` = 5 s).  `judge_and_reclaim`   *)
(*    removes a directory older than that and retries the mkdir once.      *)
(*  - The holder's refresh thread (`SocketLease::acquire`) bumps the mtime *)
(*    every second, retakes a directory that VANISHED (`LockState::Missing`)*)
(*    and marks the lease compromised when another directory is at the     *)
(*    path (`LockState::Replaced`).                                         *)
(*  - `prepare_socket_path_with_lease` probes the socket file: a peer that *)
(*    accepts (`can_connect`) refuses the start; a dead socket of the      *)
(*    probed inode is unlinked (`unlink_stale_socket_with_lease`).         *)
(*  - `Supervisor::run` binds, asserts the lease, and serves until the     *)
(*    lease is compromised (`wait_compromised`), then relinquishes without *)
(*    touching the successor's socket or lock (`cleanup_socket_path`,     *)
(*    `Drop for SocketLease`).                                             *)
(*                                                                         *)
(* Time is abstract: the lock directory is `lockFresh` while its holder    *)
(* refreshes it.  It can only age (`Age`) when the holder is dead or       *)
(* stalled (SIGSTOP, laptop suspend, a frozen VM): a running refresh       *)
(* thread refreshes far inside the 5 s window.  MaxStalls bounds how many  *)
(* such stalls a behavior may contain; MaxStalls = 0 is the crash-only     *)
(* world.                                                                  *)
(*                                                                         *)
(* `Owned` (the F1 fix, docs/tla-lifecycle.md): the lease is taken with    *)
(* `LockDir::acquire_owned` (owner record: pid, token, start identity), so *)
(* `judge_and_reclaim` reclaims a lock only when its owner process is gone *)
(* -- at once (`owner_exited`), and never a live owner's on age alone.     *)
(* The refresh thread retakes a vanished directory with the same record.   *)
(* FALSE models the code before the fix (no owner record).                 *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Sup,        \* supervisor processes that try to start (each starts once)
    NoProc,     \* "nobody"
    MaxStalls,  \* how many process stalls a behavior may contain
    Owned       \* the lease lock records its owner (F1 fix)

ASSUME NoProc \notin Sup

VARIABLES
    pc,          \* pc[s]: where supervisor s is in `Supervisor::run`
    alive,       \* alive[s]: the process exists
    stalled,     \* stalled[s]: the process (and its refresh thread) is frozen
    lockHolder,  \* who created the `{socket}.lock` directory at the path
    lockFresh,   \* its mtime is inside the 5 s staleness window
    compromised, \* compromised[s]: s's refresh thread raised the flag
    sock,        \* whose socket inode is at the socket path (NoProc: none)
    listening,   \* listening[s]: s's listener fd is open (bound or unlinked)
    probed,      \* probed[s]: the socket inode s probed as stale
    stalls,      \* stalls used so far
    reclaimedLive, \* ghost: a lock of a LIVE holder was reclaimed
    unlinkedLive   \* ghost: a socket with a live listener was unlinked

vars == <<pc, alive, stalled, lockHolder, lockFresh, compromised, sock,
          listening, probed, stalls, reclaimedLive, unlinkedLive>>

Pcs == {"start", "locked", "probed", "prepared", "bound", "serving", "exited"}
HeldPcs == {"locked", "probed", "prepared", "bound", "serving"}

TypeOK ==
    /\ pc \in [Sup -> Pcs]
    /\ alive \in [Sup -> BOOLEAN]
    /\ stalled \in [Sup -> BOOLEAN]
    /\ lockHolder \in Sup \cup {NoProc}
    /\ lockFresh \in BOOLEAN
    /\ compromised \in [Sup -> BOOLEAN]
    /\ sock \in Sup \cup {NoProc}
    /\ listening \in [Sup -> BOOLEAN]
    /\ probed \in [Sup -> Sup \cup {NoProc}]
    /\ stalls \in 0..MaxStalls
    /\ reclaimedLive \in BOOLEAN
    /\ unlinkedLive \in BOOLEAN

Init ==
    /\ pc = [s \in Sup |-> "start"]
    /\ alive = [s \in Sup |-> TRUE]
    /\ stalled = [s \in Sup |-> FALSE]
    /\ lockHolder = NoProc
    /\ lockFresh = FALSE
    /\ compromised = [s \in Sup |-> FALSE]
    /\ sock = NoProc
    /\ listening = [s \in Sup |-> FALSE]
    /\ probed = [s \in Sup |-> NoProc]
    /\ stalls = 0
    /\ reclaimedLive = FALSE
    /\ unlinkedLive = FALSE

\* A process that can take a step of its own.
Runs(s) == alive[s] /\ ~stalled[s]

\* `SocketLease::compromised` / `assert_path_held`: the flag, or a
\* different directory at the lock path (`LockState::Replaced`).  A MISSING
\* directory still passes.
Held(s) == ~compromised[s] /\ lockHolder \in {s, NoProc}

\* `can_connect` against the socket at the path: a live, running listener
\* accepts.  A stalled listener still completes connects from its kernel
\* backlog until the backlog fills, so the probe may go either way.
ConnectAlways(o) == o # NoProc /\ listening[o] /\ ~stalled[o]
ConnectMaybe(o)  == o # NoProc /\ listening[o] /\ stalled[o]

\* Process exit through `Drop for SocketLease`: the lock directory is removed
\* only when the lease is not compromised (and it is still ours).
DropLease(s) ==
    lockHolder' = IF Held(s) /\ lockHolder = s THEN NoProc ELSE lockHolder

Exit(s) ==
    /\ pc' = [pc EXCEPT ![s] = "exited"]
    /\ alive' = [alive EXCEPT ![s] = FALSE]
    /\ listening' = [listening EXCEPT ![s] = FALSE]

-----------------------------------------------------------------------------
(* `SocketLease::acquire` -> `acquire_cleanup_lock` -> `LockDir::acquire`: *)
(* mkdir succeeds on an empty path.                                         *)
CreateLock(s) ==
    /\ Runs(s) /\ pc[s] = "start"
    /\ lockHolder = NoProc
    /\ lockHolder' = s
    /\ lockFresh' = TRUE
    /\ pc' = [pc EXCEPT ![s] = "locked"]
    /\ UNCHANGED <<alive, stalled, compromised, sock, listening, probed,
                   stalls, reclaimedLive, unlinkedLive>>

(* `LockDir::judge_and_reclaim`: before the fix an incumbent older than the *)
(* stale window is removed (no owner record to consult); with it only a     *)
(* dead owner's lock is, stale or not.  The create is retried by the next   *)
(* `CreateLock`.                                                             *)
ReclaimStaleLock(s) ==
    /\ Runs(s) /\ pc[s] = "start"
    /\ lockHolder # NoProc
    /\ IF Owned THEN ~alive[lockHolder] ELSE ~lockFresh
    /\ reclaimedLive' = (reclaimedLive \/ alive[lockHolder])
    /\ lockHolder' = NoProc
    /\ UNCHANGED <<pc, alive, stalled, lockFresh, compromised, sock,
                   listening, probed, stalls, unlinkedLive>>

(* `acquire_cleanup_lock`: 600 retries at 25 ms, then "Timed out waiting   *)
(* for the daemon socket cleanup lock".                                      *)
GiveUp(s) ==
    /\ Runs(s) /\ pc[s] = "start"
    /\ lockHolder # NoProc /\ (lockFresh \/ (Owned /\ alive[lockHolder]))
    /\ Exit(s)
    /\ UNCHANGED <<stalled, lockHolder, lockFresh, compromised, sock, probed,
                   stalls, reclaimedLive, unlinkedLive>>

(* The refresh thread in `SocketLease::acquire`, once a second.             *)
Refresh(s) ==
    /\ Runs(s) /\ pc[s] \in HeldPcs /\ ~compromised[s]
    /\ CASE lockHolder = s ->
              /\ lockFresh' = TRUE
              /\ UNCHANGED <<lockHolder, compromised>>
         [] lockHolder = NoProc ->          \* LockState::Missing: retake_lock_dir
              /\ lockHolder' = s
              /\ lockFresh' = TRUE
              /\ UNCHANGED compromised
         [] OTHER ->                        \* LockState::Replaced
              /\ compromised' = [compromised EXCEPT ![s] = TRUE]
              /\ UNCHANGED <<lockHolder, lockFresh>>
    /\ UNCHANGED <<pc, alive, stalled, sock, listening, probed, stalls,
                   reclaimedLive, unlinkedLive>>

(* `prepare_locked_socket_path`: assert the lease, stat, probe.             *)
Probe(s) ==
    /\ Runs(s) /\ pc[s] = "locked"
    /\ \/ /\ ~Held(s)                       \* lease lost before prepare
          /\ DropLease(s) /\ Exit(s)
          /\ UNCHANGED probed
       \/ /\ Held(s) /\ sock = NoProc         \* nothing to clean up
          /\ pc' = [pc EXCEPT ![s] = "prepared"]
          /\ UNCHANGED <<lockHolder, alive, listening, probed>>
       \/ /\ Held(s) /\ (ConnectAlways(sock) \/ ConnectMaybe(sock))
          /\ DropLease(s) /\ Exit(s)        \* "Daemon socket already in use"
          /\ UNCHANGED probed
       \/ /\ Held(s) /\ sock # NoProc /\ ~ConnectAlways(sock)
          /\ probed' = [probed EXCEPT ![s] = sock]
          /\ pc' = [pc EXCEPT ![s] = "probed"]
          /\ UNCHANGED <<lockHolder, alive, listening>>
    /\ UNCHANGED <<stalled, lockFresh, compromised, sock, stalls,
                   reclaimedLive, unlinkedLive>>

(* The 1 s grace loop and `unlink_stale_socket_with_lease`: re-probe, check *)
(* the inode, assert the lease, unlink.                                       *)
Unlink(s) ==
    /\ Runs(s) /\ pc[s] = "probed"
    /\ \/ /\ sock = NoProc                  \* vanished meanwhile
          /\ pc' = [pc EXCEPT ![s] = "prepared"]
          /\ UNCHANGED <<sock, lockHolder, alive, listening, unlinkedLive>>
       \/ /\ sock # NoProc
          /\ (sock # probed[s] \/ ConnectAlways(sock) \/ ConnectMaybe(sock) \/ ~Held(s))
          /\ DropLease(s) /\ Exit(s)        \* changed ownership / in use / lost lease
          /\ UNCHANGED <<sock, unlinkedLive>>
       \/ /\ sock = probed[s] /\ ~ConnectAlways(sock) /\ Held(s)
          /\ unlinkedLive' = (unlinkedLive \/ (alive[sock] /\ listening[sock]))
          /\ sock' = NoProc
          /\ pc' = [pc EXCEPT ![s] = "prepared"]
          /\ UNCHANGED <<lockHolder, alive, listening>>
    /\ UNCHANGED <<stalled, lockFresh, compromised, probed, stalls, reclaimedLive>>

(* `socket_lease.assert_held()?` then `bind_transport`.                      *)
Bind(s) ==
    /\ Runs(s) /\ pc[s] = "prepared"
    /\ IF Held(s) /\ sock = NoProc
       THEN /\ sock' = s
            /\ listening' = [listening EXCEPT ![s] = TRUE]
            /\ pc' = [pc EXCEPT ![s] = "bound"]
            /\ UNCHANGED <<lockHolder, alive>>
       ELSE /\ DropLease(s) /\ Exit(s)       \* lost lease, or EADDRINUSE
            /\ UNCHANGED sock
    /\ UNCHANGED <<stalled, lockFresh, compromised, probed, stalls,
                   reclaimedLive, unlinkedLive>>

(* The `assert_held()?` calls between bind and `accept_loop::serve`.  A      *)
(* failure returns early: the listener closes, the socket file stays.        *)
Serve(s) ==
    /\ Runs(s) /\ pc[s] = "bound"
    /\ IF Held(s)
       THEN /\ pc' = [pc EXCEPT ![s] = "serving"]
            /\ UNCHANGED <<lockHolder, alive, listening>>
       ELSE DropLease(s) /\ Exit(s)
    /\ UNCHANGED <<stalled, lockFresh, compromised, sock, probed, stalls,
                   reclaimedLive, unlinkedLive>>

(* `wait_compromised` wins the select: close the listener; the cleanup and  *)
(* the lease drop both refuse to touch the successor's files.                *)
Relinquish(s) ==
    /\ Runs(s) /\ pc[s] = "serving" /\ ~Held(s)
    /\ Exit(s)
    /\ UNCHANGED <<stalled, lockHolder, lockFresh, compromised, sock, probed,
                   stalls, reclaimedLive, unlinkedLive>>

(* A normal stop: the accept loop returns, `cleanup_socket_path` unlinks our *)
(* own inode while the lease is held, `Drop` removes our lock directory.     *)
Shutdown(s) ==
    /\ Runs(s) /\ pc[s] = "serving" /\ Held(s)
    /\ sock' = IF sock = s THEN NoProc ELSE sock
    /\ DropLease(s) /\ Exit(s)
    /\ UNCHANGED <<stalled, lockFresh, compromised, probed, stalls,
                   reclaimedLive, unlinkedLive>>

(* Environment.                                                               *)
Crash(s) ==   \* SIGKILL: fds close, the lock directory and socket file stay
    /\ alive[s]
    /\ Exit(s)
    /\ stalled' = [stalled EXCEPT ![s] = FALSE]
    /\ UNCHANGED <<lockHolder, lockFresh, compromised, sock, probed, stalls,
                   reclaimedLive, unlinkedLive>>

Stall(s) ==
    /\ alive[s] /\ ~stalled[s] /\ stalls < MaxStalls
    /\ stalled' = [stalled EXCEPT ![s] = TRUE]
    /\ stalls' = stalls + 1
    /\ UNCHANGED <<pc, alive, lockHolder, lockFresh, compromised, sock,
                   listening, probed, reclaimedLive, unlinkedLive>>

Resume(s) ==
    /\ alive[s] /\ stalled[s]
    /\ stalled' = [stalled EXCEPT ![s] = FALSE]
    /\ UNCHANGED <<pc, alive, lockHolder, lockFresh, compromised, sock,
                   listening, probed, stalls, reclaimedLive, unlinkedLive>>

(* Wall-clock time passes past the 5 s window while nobody refreshes.         *)
Age ==
    /\ lockHolder # NoProc /\ lockFresh
    /\ (~alive[lockHolder] \/ stalled[lockHolder])
    /\ lockFresh' = FALSE
    /\ UNCHANGED <<pc, alive, stalled, lockHolder, compromised, sock,
                   listening, probed, stalls, reclaimedLive, unlinkedLive>>

ProcStep(s) ==
    \/ CreateLock(s) \/ ReclaimStaleLock(s) \/ GiveUp(s) \/ Refresh(s)
    \/ Probe(s) \/ Unlink(s) \/ Bind(s) \/ Serve(s) \/ Relinquish(s)

\* Every supervisor has exited: the behavior ends (stutters).
Done == (\A s \in Sup : pc[s] = "exited") /\ UNCHANGED vars

Next ==
    \/ \E s \in Sup : ProcStep(s) \/ Shutdown(s) \/ Crash(s) \/ Stall(s) \/ Resume(s)
    \/ Age
    \/ Done

Spec ==
    /\ Init /\ [][Next]_vars
    /\ \A s \in Sup : WF_vars(ProcStep(s)) /\ WF_vars(Resume(s))
    /\ WF_vars(Age)

-----------------------------------------------------------------------------
(* Safety.                                                                   *)

\* A supervisor that is running its accept loop with an open listener.
ActiveServer(s) == pc[s] = "serving" /\ alive[s] /\ ~stalled[s] /\ listening[s]

\* Never two supervisors actively serving at once.
NoTwoActiveServers ==
    \A s, t \in Sup : ActiveServer(s) /\ ActiveServer(t) => s = t

\* A live supervisor's lease is never reclaimed by another.
LiveLeaseNeverReclaimed == ~reclaimedLive

\* A socket some live supervisor still listens on is never unlinked.
LiveSocketNeverUnlinked == ~unlinkedLive

\* The socket clients reach belongs to a supervisor whose lease is intact.
PathServedByHolder ==
    \A s \in Sup : (ActiveServer(s) /\ sock = s) => lockHolder \in {s, NoProc}

(* Liveness: a starting supervisor never hangs: it serves or exits.          *)
StartSettles == \A s \in Sup : (pc[s] = "start") ~> (pc[s] \in {"serving", "exited"})

=============================================================================
