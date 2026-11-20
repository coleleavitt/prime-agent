# TLA+ models of the daemon lifecycle

`specs/tla/` holds TLA+ models of the supervisor, worker and session lifecycle, checked with TLC.
`make tla` (or `specs/tla/run.sh [cfg filter]`) downloads the pinned `tla2tools.jar` (v1.7.4,
SHA-256 checked, kept out of git) and runs every configuration against its expected outcome: `pass`,
or `violation:<Invariant>` for a counterexample this document records. The target is separate from
`make check` because it needs Java.

Each action in a module is commented with the code function it stands for. Each module has a
boolean constant for the fix of its finding (`Owned`, `Pinned` and `Occupied`, `Serialized`,
`Reserved`, `GateParked`, `StopHandsBack`, `Durable`): TRUE models the code as it is now, FALSE the code before the fix. The pre-fix
configurations keep documenting each counterexample; a `*_fixed` configuration checks the same
world against the fixed code. Time is abstract: a lock
or guard ages past its staleness window only while its holder is dead or stalled (SIGSTOP, laptop
suspend, a frozen VM). The `*_stall` configurations allow one such stall. Constants are scaled down,
for example `MAX_CONSECUTIVE_FAILURES` 5 to 2 and `RLM_RESTART_ADOPTIONS_MAX` 5 to 2. Each `.cfg`
file says why.

## Modules

| module | code | checks |
|---|---|---|
| `SupervisorLease` | `socket.rs` `SocketLease::acquire` (refresh thread), `prepare_socket_path_with_lease`, `unlink_stale_socket_with_lease`, `cleanup_socket_path`; `pa-core` `LockDir::acquire`/`judge_and_reclaim`; `Supervisor::run` | `NoTwoActiveServers`, `LiveLeaseNeverReclaimed`, `LiveSocketNeverUnlinked`, `PathServedByHolder`; liveness `StartSettles` (a starting supervisor serves or exits) |
| `SessionLease` | `lease.rs` `acquire_runtime_session_lease`, `with_lease_guard`, `reclaim_stale` (and its hollow-lease repair), `SessionLease::release` | `SingleLiveOwner`, `OwnerRecorded`, `GuardExclusive` |
| `WorkerRelaunch` | `supervision.rs` `watch_worker_owned`, `relaunch_worker`, `spawn_worker_process`, `connect_worker`; `ownership.rs` retry; `worker/connection.rs` `Worker::serve`; `worker/create.rs` `handle_create`; `boot_reap::reap_abandoned_workers` | `OneBoundWorker`, `NoHealthyGiveUp`, `NoOrphanWorker`; liveness `Recovers` (`<>[]` served) |
| `ChildAdoption` | `rlm_children/host.rs` `SupervisorChildSessions::spawn`; `rlm_children/registry.rs` `reseed_from_ledger`; `supervisor/sessions.rs` `handle_create` name reservation | `NoDoubleSpawn`, `CapHolds`, `LostOnlyIfGone`, `IdempotentAnswer` |
| `SteerFold` | `worker/steer_fold.rs` `take`/`settled`/`publish`; `session_engine/steering_fold.rs` `fold_queued_steers`; `pa-agent` parking (`execute_claimed_run`, `claim_run_slot`); `worker/turn.rs` pickup, settle and idle passivation; `worker/lifecycle.rs` `handle_shutdown`, `handle_resume_queue`; `worker/folded_steers.rs` and `worker/create.rs` (the crash restore) | `AtMostOnce`, `NoGracefulLoss`, `NoCrashLoss`, `Accounted` |

## Results (TLC 2.19, `-workers auto`)

| cfg | fix constant | expect | states / distinct | depth |
|---|---|---|---|---|
| SupervisorLease | `Owned` | pass (with `StartSettles`) | 1,578 / 576 | 18 |
| SupervisorLease_stall | pre-fix | LiveLeaseNeverReclaimed | 1,252 / 384 | 9 |
| SupervisorLease_stall_serving | pre-fix | NoTwoActiveServers | 9,867 / 2,903 | 16 |
| SupervisorLease_stall_unlink | pre-fix | LiveSocketNeverUnlinked | 3,871 / 1,164 | 11 |
| SupervisorLease_stall_fixed | `Owned` | pass (all four invariants, `StartSettles`) | 6,677 / 1,992 | 21 |
| SessionLease | `Pinned`, `Occupied` | pass | 50,571 / 21,099 | 35 |
| SessionLease_stall | pre-fix | SingleLiveOwner | 175,436 / 59,564 | 21 |
| SessionLease_window | `Pinned` only | SingleLiveOwner | 4,759,864 / 1,389,429 | 25 |
| SessionLease_stall_fixed | `Pinned`, `Occupied` (4 workers) | pass (`SingleLiveOwner`, `OwnerRecorded`) | 59,437,454 / 22,551,016 | 58 |
| WorkerRelaunch | `Serialized` | pass (with `Recovers`) | 45 / 39 | 20 |
| WorkerRelaunch_retry | pre-fix | NoHealthyGiveUp | 753 / 383 | 34 |
| WorkerRelaunch_retry_fixed | `Serialized` | pass (with `NoOrphanWorker`, `Recovers`) | 66 / 41 | 11 |
| ChildAdoption | `Reserved` | pass | 46,518 / 12,766 | 20 |
| ChildAdoption_concurrent | pre-fix | pass | 1,575 / 540 | 14 |
| ChildAdoption_concurrent_answer | pre-fix | IdempotentAnswer | 896 / 386 | 11 |
| ChildAdoption_concurrent_unknown | pre-fix | NoConcurrentUnknown | 891 / 357 | 12 |
| ChildAdoption_concurrent_fixed | `Reserved` | pass (with `IdempotentAnswer`, `NoConcurrentUnknown`) | 868 / 291 | 13 |
| SteerFold | all | pass | 3,844 / 1,042 | 13 |
| SteerFold_passivate | pre-fix (`GateParked`) | NoGracefulLoss | 4,550 / 1,435 | 11 |
| SteerFold_passivate_fixed | all | pass | 7,733 / 2,084 | 14 |
| SteerFold_crash | pre-fix (`Durable`) | NoCrashLoss | 777 / 339 | 8 |
| SteerFold_crash_fixed | all (2 crashes) | pass (with `AtMostOnce`) | 13,614 / 3,126 | 15 |
| SteerFold_stop | pre-fix (`StopHandsBack`) | NoGracefulLoss | 1,013 / 411 | 8 |
| SteerFold_stop_fixed | all | pass | 3,844 / 1,042 | 14 |

Every run takes about a second, except `SessionLease_window` (about 4 s) and
`SessionLease_stall_fixed` (about 50 s: four workers, so a third acquirer can race the reclaim). A `*_fixed` pass was checked for reach: the fixed
`WorkerRelaunch_retry_fixed` world does run a retry relaunch to its create replay (a scratch
invariant over that state is violated). `SteerFold_stop_fixed` does reach its stop (a scratch
`ustops = 0` invariant is violated), and a `SteerFold_crash_fixed` whose restore skips the
transcript check (re-queues every folded record) violates `AtMostOnce`. For the violation runs, the state counts are where TLC stopped, and
they vary with the worker count. As a check that `Recovers` can fail at all, three crashes against
the scaled cap of 2 do violate it.

## Findings

### F1. A live supervisor's socket lease can be reclaimed (stall-only)

`SocketLease` sits on `LockDir::acquire` (`socket.rs:118`), a lock directory with no owner record.
`judge_and_reclaim` (`lock_dir.rs:468`, `:505`) reclaims it on mtime age alone
(`LOCK_STALE_AFTER` = 5 s, `socket.rs:44`). A supervisor stalled for more than 5 s therefore loses its
lease while it is still alive.

Trace (`SupervisorLease_stall_serving`):
1. s1 locks, binds and serves.
2. s1 stalls, and the lock ages.
3. s2 reclaims and creates the lock.
4. s2 probes s1's socket. A stalled listener with a full backlog does not accept, so the probe sees
   the socket as dead (`socket.rs:386`).
5. s2 unlinks s1's live socket and binds its own.
6. s1 resumes and is serving until its refresh thread sees `LockState::Replaced` (up to 1 s,
   `socket.rs:155`). Only then does `wait_compromised` (`supervisor.rs:693`) relinquish.

While the backlog accepts, step 4 refuses instead: s2 exits and its `Drop` removes the lock, and
s1's refresh retakes it as `Missing` (`socket.rs:144`). Neither process removes the other's socket
or lock after compromise. The model checks those guards and they hold. The crash-only world passes
every invariant.

**Proposed fix:** take the lease with `LockDir::acquire_owned` (pid plus token), so
`judge_and_reclaim` refuses a stale lock whose owner process is alive. The caveat is on-disk
compatibility with tools that expect an empty proper-lockfile directory.

**Fixed:** `SocketLease::acquire` takes its lock through `acquire_lease_lock`
(`LockDir::acquire_owned`, same 600 x 25 ms budget), keeps the owner record, writes it again when
the refresh thread retakes a vanished directory (`LockDir::retake_owned`), and its `Drop` removes
its own `owner` file before the directory. A dead owner's lock is now reclaimed at once
(`owner_exited`) instead of after 5 s. For pid reuse, `LockDir::new_owner` adds the process start
identity as a third field (`{pid} {token} {start}`), and `owner_dead` treats a live pid with
another start identity as gone. Older readers see the field as part of the token, and older
records without it fall back to the pid check. Tests: `socket::tests::a_paused_live_holder_keeps_its_lease_past_the_stale_window`
(before the fix the successor acquired the lease), `socket::tests::a_dead_holders_lease_is_reclaimed`,
`platform::lock_dir::tests::a_recycled_owner_pid_does_not_keep_the_lock`. Not changed:
`lease_is_live` (the client's default-socket resolution) still reads the lock's mtime, so it treats
a paused supervisor's socket as a leftover. That is a resolution heuristic and does not unlink
anything. The lock directory now holds an `owner` file, so a TS-era proper-lockfile reader that
`rmdir`s a stale lock cannot remove a live Rust supervisor's lock.

### F2. Two processes can both own a session lease (stall-only)

The guard steal in `with_lease_guard` (`lease.rs:268`, rule at `:303`-`:310`) checks the lease
owner, not the guard holder. With no lease directory yet (`Ok(None) => true`, `lease.rs:307`) or a
dead owner, a guard whose live holder is stalled for more than 5 s is stolen. The holder later
removes whatever guard exists (`lease.rs:326`), and `reclaim_stale` renames away whatever lease
directory is there now (`lease.rs:210`, called at `:565`).

Trace (`SessionLease_stall`, condensed):
1. w1 takes the guard and stalls.
2. The guard ages, and w2 steals it (no lease dir yet).
3. w1 resumes and renames its lease in (owner w1). w2 takes the guard, and w1 then leaves the guard,
   removing w2's.
4. w1 takes the guard again to release, while w2 is still inside it. w2's rename hits contention.
5. w1 releases its lease and w2's `read_owner` sees no owner.
6. w3 takes the guard and creates its lease, and w2's `reclaim_stale` renames w3's lease away.
7. w2 renames its own lease in. Now w2 and w3 both hold `SessionLease` and both append to one
   journal.

`with_owned_mutation` checks only the in-memory `released` flag. The crash-only world passes
`SingleLiveOwner`, `OwnerRecorded` and `GuardExclusive`.

**Proposed fix:**
- Make `reclaim_stale` compare-and-reclaim. After the rename, read the moved directory's
  `owner.json`. If its token is not the dead owner's that was read, rename it back and refuse.
- Pin the guard's identity, as `SocketLease` does, so a holder only removes its own guard.

**Fixed:** `reclaim_stale(directory, expected_token)` reads the moved directory's `owner.json` and,
when its token is not the one the caller judged, renames it back and reports failure. All three
callers pass the token they read (`acquire_runtime_session_lease`, `SessionLease::release`,
`reclaim_dead_owner_leases`). `with_lease_guard` pins its guard with an open descriptor
(`HeldGuard`, unix) and removes only that inode; the open descriptor keeps the inode from being
reused. Tests: `lease::tests::a_stale_reclaim_never_removes_a_lease_it_did_not_judge` and
`lease::tests::a_guard_holder_never_removes_a_guard_it_does_not_hold` (both failed before the
fix), plus `lease::tests::a_stale_reclaim_removes_the_lease_it_judged`. The guard steal rule
itself (keyed on the lease owner, `Ok(None) => true`) is unchanged.

That fix left a window: between `reclaim_stale`'s rename aside and its rename back the lease
path was empty. A third process that renamed its own lease in during that window kept it, and
the moved lease stayed aside as `*.lock.stale-*`, so its live owner was displaced and two
processes owned the session. `SessionLease_window` (four workers, one stall, `Occupied` FALSE)
reaches it.

**Fixed:** `reclaim_stale` never moves the lease directory. It renames the directory's
`owner.json` aside inside it (`owner.json.reclaim-<pid>-<uuid>`) and compares that record, so the
directory stays non-empty and no acquirer's `rename(candidate, lease)` can take the path while a
record is out of place. A judged record is removed, then the directory with a non-recursive
`rmdir` (an acquirer that renamed onto the emptied directory keeps its lease); any other record
is hard-linked back (never overwriting a record already there). A directory without
`owner.json` is hollow: a live reclaimer's is left alone (the acquire refuses or retries), a dead
reclaimer's record is linked back so the next judgement sees the real owner. Only a directory
with no owner record and no aside record falls back to the old move-aside reclaim (nothing this
code writes looks like that). Tests: `lease::tests::a_reclaim_never_frees_the_path_under_a_live_lease`
(before the fix the third acquirer's rename succeeded: `left: Some(true)`, `right: Some(false)`)
and `lease::tests::a_hollow_lease_is_repaired_only_when_its_reclaimer_is_dead`. Model:
`SessionLease_stall_fixed` (`Occupied`, four workers) passes `SingleLiveOwner` and
`OwnerRecorded`, where `OwnerRecorded` also accepts a record that a reclaim holds aside inside the
occupied directory. Compatibility: `owner.json` is unchanged and the lease directory may briefly
hold an aside record. While a reclaim compares, `read_owner` reads no owner (a reader such as
`live_lease_owner` sees none for that instant). An older binary that meets a hollow directory
judges it ownerless and moves the whole directory aside, as it always did; mixed binaries racing
a reclaim on one agent dir keep the old window. `*.lock.stale-*` leftovers from older binaries
are still swept by `reclaim_dead_owner_leases`.

### F3. A client `retry` during a crash relaunch can make the supervisor kill the healthy worker

`retry` (`ownership.rs:215`-`:233`) relaunches whenever the resident is not connected. Connected
stays false for all of `relaunch_worker`. That includes a crash watch that already passed its
`superseded` check (`supervision.rs:352`, `:355`). Nothing serializes two relaunches of one
resident, and both use the one worker socket path.

Trace (`WorkerRelaunch_retry`):
1. Worker 1 crashes. The watch (epoch 1) counts failure 1, backs off and spawns worker 2.
2. The client retries (epoch 2, failures reset). Retry spawns worker 3.
3. Worker 2 binds. Worker 3 finds the socket in use and exits (`worker/connection.rs:242`).
4. Retry's probe and connect reach worker 2 (`supervision.rs:735`). Its create takes the session
   lease, and retry's relaunch returns Ok with child 3, which is already dead.
5. `spawn_monitor` arms epoch 3 on child 3, so the epoch-1 watch that is actually watching worker 2
   is superseded.
6. The epoch-3 monitor sees child 3 dead and counts a failure. It relaunches worker 4, which exits
   the same way. The probe again reaches worker 2, which answers the replayed create idempotently
   (`worker/create.rs:63`).
7. This repeats until failures exceed the cap (`supervision.rs:280`). The give-up removes the
   resident and runs `reap_abandoned_workers` (`supervision.rs:335`). Only registered residents'
   pids are protected, and that resident was just removed, so the sweep kills worker 2: a healthy
   worker serving the session. The session ends `Failed`.

Without retry, the model passes `NoHealthyGiveUp`, `NoOrphanWorker` and `Recovers` with two
crashes.

**Proposed fix:**
- Give the resident a relaunch mutex, or claim a "relaunching" transition that `retry` refuses
  ("Session worker is recovering").
- Independently, re-check `superseded` after `relaunch_worker` returns. Have `spawn_worker_process`
  confirm that the process answering the probe is its own child (compare the pid in the auth
  handshake).

Correction from the regression test: `connected` turns true once the relaunch's auth handshake
answers, not at the end of `relaunch_worker`. A `retry` that lands during the create replay
therefore did not relaunch. It answered success and marked the resident `Ready` while the replay
was still pending. A `retry` during the spawn, probe or handshake started a second relaunch, as
the trace says.

**Fixed:** the resident has a relaunch claim (`ResidentWorker::claim_relaunch` /
`try_claim_relaunch`, a `tokio::sync::Mutex<()>` in `registry.rs`) held for a whole relaunch.
`relaunch_worker` and `relaunch_supervised` claim it (the adoption revival and the update abandon
wait for it). The crash watch claims it after its backoff and re-checks `superseded` under it.
`retry_worker` takes it with `try_claim_relaunch` before resetting anything. While a relaunch runs,
retry is refused with "Session worker is recovering; retry after it finishes" and keeps the claim
through its own relaunch (`relaunch_supervised_claimed`). Test:
`supervisor::handshake_tests::a_retry_during_a_crash_relaunch_is_refused_instead_of_relaunching_twice`.
It holds a real relaunch at the worker-auth handshake through a fake worker socket. Before the fix
the retry spawned a second worker and failed with "session worker w-race did not come up in time".
Not done: the post-relaunch `superseded` re-check (a registration re-arm of the relaunched worker
legitimately bumps the epoch, and the existing exit-time check already handles that case), and the
pid comparison in the auth handshake (a wire change to `worker_auth`).

### F4. A concurrent same-id `rlm.spawn` gets a name error, not the handle (minor)

`SupervisorChildSessions::spawn` checks its registry and the dir (`host.rs:159`, `:175`), awaits,
and registers last (`host.rs:317`). Two in-flight requests with one id both pass. The second spawn
is still refused: the supervisor's subagent name reservation (`supervisor/sessions.rs:690`, `:695`)
rejects it, because the host derives the same name from prompt and id. So `NoDoubleSpawn` holds.
`IdempotentAnswer` fails: the second caller gets "Agent name ... is unavailable".

For an ephemeral parent (no session id), that failed spawn's `discard_ephemeral_child_dir(child_id)`
removes the first child's temp dir, which shares the key. This is from reading the code; the model
does not cover it.

**Proposed fix:** reserve the child id synchronously before the first await, as
`reserve_spawn_name` does for explicit names. A concurrent request then waits for the first
admission and answers its handle.

Correction from the regression test: the second caller usually got neither the handle nor the name
error. The first admission creates the child dir (`child_session_dir`) before its `create`
request, so a second caller that checks after that answers "admission unknown" (and a workflow
pauses for the user). The configuration `ChildAdoption_concurrent_unknown` records it
(`NoConcurrentUnknown`).

**Fixed:** `rlm_children/child_id_reservation.rs`. A caller-picked id is reserved synchronously
before the registry and dir checks and held until the admission settles (the record is pushed
first). A concurrent spawn of that id waits on the reservation's watch channel, then checks again:
it adopts the registered child, or admits the id itself when the first failed. Because the second
caller never admits concurrently, its failure can no longer remove the first child's temp dir.
Test: `rlm_children::spawn_name_reservation_tests::a_concurrent_same_id_spawn_answers_the_first_spawns_handle`.
Before the fix it failed with "rlm.spawn: admission unknown: child wf-agent-1 may have been
admitted before a restart".

### F5. A folded steer parked by an abort is dropped by idle passivation

`take` removes steers from the lane and checkpoints the journal without them (`steer_fold.rs:161`,
`:193`). After an abort, an admitted but unread steer exists only in pa-agent's parked queue
(`agent.rs:1018`). Only a daemon-wide shutdown hands it back (`take_unread_user_steers`,
`worker/lifecycle.rs:151`-`:152`). `resume_queue` clears the suspension even with nothing queued
(`worker/lifecycle.rs:489`). The idle-passivation gate (`worker/turn.rs:214`, `:267`) looks at
lanes and suspension, not the agent's parked rows. Its stop is `shutdown {}` and retires the
journal (`supervisor/worker_lifecycle.rs:927`).

Trace (`SteerFold_passivate`):
1. The user queues m1, and a prompt starts a turn.
2. `take` folds m1 and the admission hands it to the agent.
3. The user aborts. The run ends and parks m1.
4. `resume_queue` clears the suspension.
5. The client is detached and the idle threshold passes. Passivation stops the worker, and m1 is
   gone.

The model takes "unattached" as given. The crash variant (`SteerFold_crash`) is the gap the worker
test `a_folded_unread_steer_survives_a_graceful_daemon_shutdown` already documents.

**Proposed fix:** count the agent's parked user rows as queued work in both passivation gates. As
an alternative, run `take_unread_user_steers` for every graceful shutdown, not only daemon-wide.

**Fixed:** `SessionEngine::holds_parked_input` (default `false`). `AgentSessionEngine` answers it
from the built agent's `has_queued_messages`; at idle those are the rows an abort parked. The
window (`idle_passivation_window`), the fire's fence and its post-await recheck
(`maybe_request_idle_passivation`) all refuse while it is true. Test:
`worker::turn_stream_tests::park::idle_passivation_refuses_while_the_agent_holds_a_parked_steer`
(before the fix the window armed).

**Fixed (stop):** every graceful `shutdown`, not only a daemon-wide one, runs
`take_unread_user_steers` (`worker/lifecycle.rs` `handle_shutdown`): the agent's unread user
steers return to the steering lane (behind a continuation, if any), the lane is journaled, and
the attached clients get a `session_action_update` with them queued before the stop's frame
flush. Test: `worker::tests::folded_steer_tests::a_per_session_stop_hands_a_parked_steer_back_to_the_queue`
(before the fix the lane stayed empty: `left: []`). Model: `SteerFold_stop` (pre-fix) violates
`NoGracefulLoss`, `SteerFold_stop_fixed` passes. Not changed: a per-session stop still retires
the worker's recovery journal (`retire_worker_after_stop(_, false)`), the same as for any
steer queued in the lane, so after the stop the steer survives in the client's queue, not on
disk for a later revival. A kill (`kill`) still discards the lanes on purpose.

**Fixed (crash):** the fold journals every user steer it takes as a folded record
(`queue_snapshot.folded`: the item, the last session entry id when it was taken, and the user
row text it was admitted as) until a settled run leaves the agent with no queued rows
(`settle_lanes`) or a graceful stop hands the steers back. pa-core's `FoldedSteer.admitted`
carries the expanded text, and the worker journals it before the model call can persist the
row when expansion changed it. A relaunched worker's `create` re-queues, at the lane's front,
each folded record whose user row the transcript does not hold after that entry
(`worker/folded_steers.rs` `unconsumed_after_restart`, one row per record in fold order), so the
transcript row is the commit and a crash neither drops nor repeats the steer. Test:
`worker::tests::folded_steer_tests::a_folded_steer_survives_a_worker_crash_exactly_once` (two
folded steers, the first read with an expanded row; before the fix the relaunch's lane was
`[]`, after it is exactly `["unread steer"]`), plus `worker::folded_steers::tests`. Model:
`SteerFold_crash_fixed` (two crashes) passes `NoCrashLoss` and `AtMostOnce`. Compatibility:
`folded` is omitted when empty (older snapshot records and checkpoint-transaction digests stay
byte-identical) and an older binary ignores it, losing a folded steer on a crash as before.
Limits: only user steers are journaled (host notices and agent messages that join a turn keep the
old crash behavior), and a new prompt with exactly a parked steer's text, persisted before that
steer's own row, would be taken for it.

## Model corrections made while checking

- `ChildAdoption` first lacked the supervisor's subagent name reservation. TLC then reported a
  double spawn that the code does not allow. After reading `supervisor/sessions.rs:671`-`:760`, the
  model refuses a second create for a held name, and `NoDoubleSpawn` holds.
- `SupervisorLease` first flagged `PathServedByHolder` in the stall world on a transient state that
  heals: the old server's refresh retakes a lock the refused successor dropped. That invariant
  stays in the crash-only configuration. The stall configurations check the consequences that
  matter: two active servers, and an unlinked live socket.

## Not modelled

- The startup fence and shutdown admission (`supervisor_ownership.rs`), and the boot reap of a
  wedged predecessor (`boot_reap::reap_predecessors`). That reap could end F1's overlap sooner.
- Descriptor adoption after a supervisor restart (`supervisor/adoption.rs`), update restarts, and
  the TCP listener.
- Client attach and detach. No detach path reaches `stop_worker`. Detach only arms idle passivation,
  which F5 covers. `SteerFold`'s `UserStop` is a per-session stop with the lane as the clients'
  queue; it does not model the journal's retirement after the stop.
- The regular lanes' crash recovery. The model assumes a turn's prompt row persists, and leaves the
  journal, as the turn starts.
- Factory run records and workflow journals beyond "the id is durable before the spawn". Kernel
  cells, compaction, and the stable-lifetime failure reset (`STABLE_LIFETIME_MS`) are not modelled
  either.
