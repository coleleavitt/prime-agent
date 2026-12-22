//! The per-session kernel provisioner: owns one kernel manager, guards its
//! startup, revives the saved namespace before the runtime bootstrap, and
//! disposes/kills on demand. Reader tasks hold only weak references, so no
//! kernel outlives its provisioner; `dispose()` flushes the snapshot first.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::anyhow;

use crate::kernel::bootstrap::{
    KernelBootstrapProgressHandler,
    KernelPythonSkill,
    UnavailablePythonSkills,
    build_rlm_bootstrap_code,
    parse_unavailable_python_skills,
};
use crate::kernel::cancellation::AbortSignal;
use crate::kernel::manager::{KernelStartOptions, ReplKernelManager};
use crate::kernel::shared::{
    BOOTSTRAP_EXECUTION_TIMEOUT_MS,
    ExecuteOptions,
    ExecuteStatus,
    HostRequestHandlers,
    KernelManagerOptions,
    KernelShutdownOptions,
    KernelSnapshotConfig,
};
use crate::kernel::state_snapshot::{RestoreResult, manifest_path_in, snapshot_path_in};

/// Above core count because boots are IO-bound, capped so a fan-out can't
/// thrash the FS past the ready-handshake window.
fn default_kernel_boot_concurrency() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    16.min((cores * 2).max(4))
}

fn resolve_kernel_boot_concurrency() -> usize {
    let Ok(raw) = std::env::var("PRIME_AGENT_MAX_CONCURRENT_KERNEL_BOOTS") else {
        return default_kernel_boot_concurrency();
    };
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return default_kernel_boot_concurrency();
    }
    let parsed: usize = raw.parse().unwrap_or(0);
    if parsed < 1 {
        return default_kernel_boot_concurrency();
    }
    parsed.min(64)
}

/// Semaphore bounding concurrent kernel boots. Resolved lazily on first boot so
/// an env override set before the first kernel starts is honored.
static BOOT_PERMITS: Mutex<Option<Arc<tokio::sync::Semaphore>>> = Mutex::new(None);

async fn with_kernel_boot_permit<F, Fut>(boot: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    let permits = {
        let mut guard = BOOT_PERMITS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get_or_insert_with(|| {
                Arc::new(tokio::sync::Semaphore::new(
                    resolve_kernel_boot_concurrency(),
                ))
            })
            .clone()
    };
    let _permit = permits.acquire().await;
    boot().await
}

/// Resolves once another kernel sharing the snapshot dir has flushed its final snapshot.
pub type KernelReadyGate = Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// Publishes the restore outcome once the kernel is usable.
pub type RestoreCallback = Arc<dyn Fn(&RestoreResult) + Send + Sync>;

/// Publishes the skills that failed to import into a freshly started
/// kernel (import name -> import error), once the kernel is usable.
pub type UnavailableSkillsCallback = Arc<dyn Fn(&UnavailablePythonSkills) + Send + Sync>;

/// Outcome of one full kernel bootstrap (spawn + handshake + namespace
/// restore + runtime bootstrap), reported once per actual boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelBootstrapOutcome {
    /// The kernel process is running, revived, and runtime-bootstrapped.
    Ready,
    /// Any stage failed; the kernel was torn down before the error surfaced.
    Error,
}

/// One kernel boot's facts for the `kernel_bootstrap_*` session counters.
#[derive(Debug, Clone, Copy)]
pub struct KernelBootstrapStats {
    /// No prior namespace snapshot existed to restore (fresh session vs a
    /// revived one).
    pub cold: bool,
    pub outcome: KernelBootstrapOutcome,
    /// Wall time of the whole bootstrap, milliseconds.
    pub duration_ms: u64,
}

/// Reports kernel bootstrap results (the `kernel_bootstrap_*` session counters).
pub type KernelBootstrapResultHandler = Arc<dyn Fn(KernelBootstrapStats) + Send + Sync>;

#[derive(Default, Clone)]
pub struct IpythonKernelProvisionerOptions {
    /// Python override. Must have prime-agent-runtime installed.
    pub python: Option<PathBuf>,
    /// Default time limit for user `python_repl` cells, in milliseconds
    /// (`None`: never armed; `0`: disabled). The daemon engine resolves it
    /// from settings and disarms it for daemonless sessions; a cell's own
    /// `timeout` argument replaces it. The runtime bootstrap and internal
    /// state ops never arm it.
    pub cell_timeout_ms: Option<u64>,
    pub env: HashMap<String, String>,
    /// Command prefix prepended to every kernel `bash()` invocation.
    pub command_prefix: Option<String>,
    /// Trusted shell path injected for kernel `bash()`; `None` on platforms
    /// without one, where the runtime's teaching error fires instead.
    pub shell_path: Option<PathBuf>,
    pub session_id: Option<String>,
    pub host_handlers: HostRequestHandlers,
    pub python_skills: Vec<KernelPythonSkill>,
    /// Artifact directory of a persistent session; the revivable snapshot and
    /// the stderr log live there. `None` for ephemeral sessions.
    pub snapshot_dir: Option<PathBuf>,
    /// Await (e.g. a previous provisioner's dispose) before reading the snapshot.
    pub ready_gate: Option<KernelReadyGate>,
    /// Publishes the restore outcome once the kernel is usable.
    pub on_restore: Option<RestoreCallback>,
    /// Fires when the kernel's last live background `bash()` handle
    /// settles, so owed continuations can resume.
    pub on_background_work_settled: Option<crate::kernel::shared::BackgroundWorkSettledCallback>,
    /// Fires once per kernel start when installed Python skills failed to import into the kernel,
    /// so the session can tell the model before it wastes turns calling them.
    pub on_unavailable_skills: Option<UnavailableSkillsCallback>,
    /// Publishes the per-boot result for the `kernel_bootstrap_*` counters.
    /// Telemetry only; kernel behavior never depends on it.
    pub on_bootstrap_result: Option<KernelBootstrapResultHandler>,
    /// The host-environment inheritance policy (`kernel.environment`).
    pub environment: crate::kernel::shared::KernelEnvironment,
    /// The session's plan mode: every booted kernel starts under its
    /// confinement while it is on, and a toggle restarts a running kernel into
    /// the new policy (see [`crate::kernel::plan_guard`]).
    pub plan_mode: Option<crate::kernel::plan_guard::PlanMode>,
    /// The session's OS sandbox (`sandbox` setting); `None` spawns the
    /// kernel unconfined.
    pub sandbox: Option<crate::os_sandbox::SessionSandbox>,
    /// The bash edit diff's switch and snapshot directory (`None`: off).
    pub bash_edit_diff: Option<crate::kernel::shared::BashEditDiffOptions>,
}

/// Why and how long one startup failed, published through the shared startup
/// watch so every joined `ensure()` caller sees the same cause and duration
/// instead of a bare "kernel startup failed".
#[derive(Clone)]
struct StartupFailure {
    /// Full error chain (`{:#}` formatting).
    message: String,
    duration_ms: u64,
}

type StartupResult = Result<ReplKernelManager, StartupFailure>;

/// How one boot's settle publishes: the normal park, one of the two
/// teardown rejects (a racing dispose; a memo generation invalidated by
/// `kill()`), or the boot's own failure.
enum Settle {
    /// The boot's manager parked into the provisioner.
    Published(ReplKernelManager),
    /// A dispose raced the boot: tear the kernel down with the dispose's
    /// snapshot policy and reject with its cause.
    TearDownForDispose {
        manager: ReplKernelManager,
        snapshot: bool,
        duration_ms: u64,
    },
    /// The memo this boot armed was cleared underneath it (`kill()`, or a
    /// defunct clear superseding the generation): never publish a kernel
    /// into a memo generation the boot no longer owns - kill it instead.
    TearDownForKill {
        manager: ReplKernelManager,
        duration_ms: u64,
    },
    /// The boot failed on its own; its failure already carries the cause
    /// and duration.
    Failed(StartupFailure),
}

/// One `stop_kernel` call's starting point.
enum StopArm {
    /// Neither a live kernel nor an in-flight boot: nothing to stop.
    Nothing,
    /// This stop's own gate, installed atomically with the manager take
    /// (direct) or the in-flight boot it joins.
    Armed {
        manager: Option<ReplKernelManager>,
        startup: Option<tokio::sync::watch::Receiver<Option<StartupResult>>>,
        stop_tx: tokio::sync::watch::Sender<bool>,
        /// The gate this arm superseded. The stop task waits it before
        /// opening its own, so a revival gated on this stop's gate can
        /// never cross before the superseded stop's final snapshot flush
        /// settles; and because every task waits only a gate OLDER than
        /// its own arm, the waits cannot form a cycle (the
        /// wait-the-installed-gate shape admitted both the missed
        /// supersede window and a three-task deadlock).
        previous_stop: Option<tokio::sync::watch::Receiver<bool>>,
    },
}

struct ProvisionerState {
    manager: Option<ReplKernelManager>,
    /// Shared result of the in-flight boot. Joined callers retain its manager
    /// even when a concurrent stop takes the provisioner's live owner.
    startup: Option<tokio::sync::watch::Receiver<Option<StartupResult>>>,
    startup_listeners: Vec<KernelBootstrapProgressHandler>,
    last_startup_message: Option<String>,
    last_restore: Option<RestoreResult>,
    disposed: bool,
    /// Snapshot policy of the dispose that aborted a startup, honored by
    /// the failed startup's own teardown.
    dispose_snapshot: bool,
    /// The in-flight `stop_kernel` shutdown (TS #2483's `pendingStop`): a
    /// revival boot waits for it to finish flushing its final snapshot
    /// before reading that snapshot back, so the two kernels never race
    /// over the same on-disk file. The receiver yields `true` once the
    /// recorded stop settles (a settled stop awaits instantly; a dead
    /// sender errs and unblocks the same way); each stop supersedes the
    /// previous.
    pending_stop: Option<tokio::sync::watch::Receiver<bool>>,
    /// The startup memo the installed pending-stop gate is armed against;
    /// `None` when the gate was armed with a directly-taken manager. The
    /// failed-boot teardown consults it to keep the gate of a stop
    /// ACTIVELY armed for its own boot (that stop's task waits the boot's
    /// memo, which settles only after the teardown): the teardown's flush
    /// is already covered, so it installs no replacement gate.
    pending_stop_for_startup: Option<tokio::sync::watch::Receiver<Option<StartupResult>>>,
    /// Startup memos `kill()` invalidated but whose boots have not settled
    /// yet. The memo's generation is dead (the boot tears down with `kill()`
    /// semantics) yet the boot's kernel still exists, so a later
    /// `dispose()` must wait its settle the same way it waits an armed
    /// memo — without the park, a kill followed by a dispose skips the
    /// doomed boot entirely and can orphan its kernel at worker exit.
    /// Each parked memo is spent by its own boot's settle.
    doomed_startups: Vec<tokio::sync::watch::Receiver<Option<StartupResult>>>,
    /// The unexpected exit of a kernel this provisioner replaced, not yet
    /// surfaced to the model (TS `takeUnreportedExit`).
    unreported_exit: Option<crate::kernel::shared::KernelUnexpectedExit>,
    /// The tool killed the kernel to restart it: the boot's restore outcome is
    /// reported in a tool result (see `take_restart_restore`), not parked as a
    /// next-turn row.
    report_restore_inline: bool,
    /// The latest restore outcome of such a boot, until a tool result takes it.
    inline_restore: Option<RestoreResult>,
    /// A boot's restore outcome handed to `on_restore` (parked as a next-turn
    /// row) that no consumer has claimed yet. A tool result that finds it
    /// withdraws the parked row and reports the outcome itself, so the notice
    /// lands in the turn whose cell booted the kernel and never on a later,
    /// unrelated turn.
    unclaimed_restore: Option<RestoreResult>,
}

/// Withdraws a parked restore notice; true when it was still parked (nobody
/// admitted it with a turn yet).
pub type RestoreWithdraw = Arc<dyn Fn() -> bool + Send + Sync>;

/// Owns one kernel for one session: starts it, memoizes the startup so concurrent callers join the
/// same boot.
///
/// Cloning shares the same kernel and startup state.
#[derive(Clone)]
pub struct IpythonKernelProvisioner {
    inner: Arc<ProvisionerInner>,
}

struct ProvisionerInner {
    /// The session cwd a kernel start uses; `/cwd` retargets it.
    cwd: Mutex<PathBuf>,
    options: IpythonKernelProvisionerOptions,
    state: Mutex<ProvisionerState>,
    dispose_signal: AbortSignal,
    /// Told about the files each finished cell opened.
    file_access_sink: std::sync::OnceLock<crate::kernel::shared::FileAccessSink>,
    /// Withdraws the parked next-turn restore notice (first install wins).
    restore_withdraw: std::sync::OnceLock<RestoreWithdraw>,
}

impl IpythonKernelProvisioner {
    pub fn new(cwd: impl Into<PathBuf>, options: IpythonKernelProvisionerOptions) -> Self {
        Self {
            inner: Arc::new(ProvisionerInner {
                cwd: Mutex::new(cwd.into()),
                options,
                state: Mutex::new(ProvisionerState {
                    manager: None,
                    startup: None,
                    startup_listeners: Vec::new(),
                    last_startup_message: None,
                    last_restore: None,
                    disposed: false,
                    dispose_snapshot: true,
                    pending_stop: None,
                    pending_stop_for_startup: None,
                    unreported_exit: None,
                    report_restore_inline: false,
                    inline_restore: None,
                    unclaimed_restore: None,
                    doomed_startups: Vec::new(),
                }),
                dispose_signal: AbortSignal::new(),
                file_access_sink: std::sync::OnceLock::new(),
                restore_withdraw: std::sync::OnceLock::new(),
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ProvisionerState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The kernel manager, once a startup has completed successfully.
    #[must_use]
    pub fn manager(&self) -> Option<ReplKernelManager> {
        self.lock_state().manager.clone()
    }

    /// Hear about the files every finished cell opened (first install wins).
    pub fn set_file_access_sink(&self, sink: crate::kernel::shared::FileAccessSink) {
        let _ = self.inner.file_access_sink.set(sink);
    }

    /// The installed file-access listener, if any.
    #[must_use]
    pub fn file_access_sink(&self) -> Option<crate::kernel::shared::FileAccessSink> {
        self.inner.file_access_sink.get().cloned()
    }

    /// The unexpected exit of a kernel this provisioner replaced with a fresh
    /// one, handed out once: the caller explains to the model, one time, why
    /// live state changed.
    #[must_use]
    pub fn take_unreported_exit(&self) -> Option<crate::kernel::shared::KernelUnexpectedExit> {
        self.lock_state().unreported_exit.take()
    }

    /// Kill the kernel for a restart the calling tool result reports: the revive
    /// that follows is handed to that result (`take_restart_restore`) instead of
    /// being parked as a next-turn notice that would contradict it.
    pub fn kill_for_restart(&self) {
        self.lock_state().report_restore_inline = true;
        tracing::info!(
            session_id = self.session_id_for_log(),
            "kernel.restore_notice.kill_for_restart"
        );
        self.kill();
    }

    /// Install the callback that withdraws the parked restore notice (first
    /// install wins).
    pub fn set_restore_withdraw(&self, withdraw: RestoreWithdraw) {
        let _ = self.inner.restore_withdraw.set(withdraw);
    }

    /// The owning session's id for log lines (empty when unset).
    #[must_use]
    pub fn session_id_for_log(&self) -> &str {
        self.inner.options.session_id.as_deref().unwrap_or_default()
    }

    /// The restore outcome a tool result should report, handed out once: the
    /// boot that followed `kill_for_restart`, else a parked notice no turn has
    /// admitted yet (the boot finished after the turn's admission, e.g. a resume
    /// prewarm racing the first prompt). Claiming that one withdraws the parked
    /// row, so whichever consumer comes first wins and the other sees nothing.
    #[must_use]
    pub fn take_restart_restore(&self) -> Option<RestoreResult> {
        let session_id = self.session_id_for_log();
        let unclaimed = {
            let mut state = self.lock_state();
            if let Some(inline) = state.inline_restore.take() {
                state.unclaimed_restore = None;
                tracing::info!(session_id, "kernel.restore_notice.stash_taken");
                return Some(inline);
            }
            state.unclaimed_restore.take()
        };
        let Some(unclaimed) = unclaimed else {
            tracing::debug!(session_id, "kernel.restore_notice.stash_taken_none");
            return None;
        };
        let withdrawn = self
            .inner
            .restore_withdraw
            .get()
            .is_some_and(|withdraw| withdraw());
        tracing::info!(
            session_id,
            withdrawn,
            "kernel.restore_notice.stash_taken_parked"
        );
        withdrawn.then_some(unclaimed)
    }

    /// No tool result will report an unclaimed restart restore: park it as the
    /// usual next-turn notice.
    pub fn release_restart_restore(&self) {
        let restore = self.lock_state().inline_restore.take();
        tracing::info!(
            session_id = self.session_id_for_log(),
            had_stash = restore.is_some(),
            "kernel.restore_notice.stash_released"
        );
        if let (Some(restore), Some(on_restore)) = (restore, &self.inner.options.on_restore) {
            self.lock_state().unclaimed_restore = Some(restore.clone());
            on_restore(&restore);
        }
    }

    /// The default time limit the kernel executor arms for user cells
    /// (`None`: never armed).
    #[must_use]
    pub fn cell_timeout_ms(&self) -> Option<u64> {
        self.inner.options.cell_timeout_ms
    }

    /// The session's private tasks directory (`PRIME_AGENT_TASKS_DIR` in the
    /// kernel env), when the wiring named one.
    #[must_use]
    pub fn tasks_dir(&self) -> Option<PathBuf> {
        self.inner
            .options
            .env
            .get(crate::session_engine::scratch::TASKS_ENV)
            .map(PathBuf::from)
    }

    /// Result of reviving a prior session's namespace on the last kernel start.
    #[must_use]
    pub fn last_restore(&self) -> Option<RestoreResult> {
        self.lock_state().last_restore.clone()
    }

    /// Retarget the session's kernel directory (upstream #2528): the next
    /// start uses `cwd`, and a started kernel changes directory now.
    ///
    /// # Errors
    ///
    /// Returns an error when the running kernel refuses the change.
    pub async fn set_cwd(&self, cwd: &std::path::Path) -> anyhow::Result<()> {
        *self
            .inner
            .cwd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cwd.to_path_buf();
        match self.manager() {
            Some(manager) => manager.set_cwd(cwd).await,
            None => Ok(()),
        }
    }

    /// Retarget only where the kernel (re)starts, leaving a running kernel's
    /// directory alone: for a move the kernel makes itself (it is inside a
    /// cell that awaits the host, so no other cell can run the chdir).
    pub fn set_start_cwd(&self, cwd: &std::path::Path) {
        *self
            .inner
            .cwd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cwd.to_path_buf();
        if let Some(manager) = self.manager() {
            manager.set_start_cwd(cwd);
        }
    }

    /// Whether a kernel has finished starting and is currently running.
    #[must_use]
    pub fn has_running_kernel(&self) -> bool {
        self.manager().is_some_and(|m| m.is_running())
    }

    /// Start the kernel in the background. Failures are swallowed here and
    /// surface on the next `ensure()`.
    pub fn prewarm(&self) {
        let provisioner = self.clone();
        tokio::spawn(async move {
            let _ = provisioner.ensure(None, None).await;
        });
    }

    /// The kernel manager, starting it first when necessary. Concurrent callers join one startup.
    ///
    /// # Errors
    ///
    /// Returns an error when the abort signal is already cancelled or fires
    /// during the wait, when the provisioner was disposed, or when the kernel
    /// startup fails (all joined callers see the same failure).
    ///
    /// # Panics
    ///
    /// Panics if the shared startup watch settles without publishing a
    /// result; the publisher always sends the result before clearing the
    /// memo, so this is a construction invariant rather than a runtime
    /// path.
    pub async fn ensure(
        &self,
        on_progress: Option<KernelBootstrapProgressHandler>,
        signal: Option<AbortSignal>,
    ) -> anyhow::Result<ReplKernelManager> {
        if let Some(signal) = &signal
            && signal.is_aborted()
        {
            return Err(anyhow!("Python execution aborted"));
        }
        // The guard is strictly scoped to this decision block: a
        // conditionally-dropped non-Send MutexGuard would make ensure()
        // non-Send.
        let mut startup = {
            let mut state = self.lock_state();
            if state.disposed {
                return Err(anyhow!("Kernel provisioner disposed"));
            }
            if let Some(manager) = &state.manager
                && manager.is_defunct()
            {
                // A kernel that died on its own is replaced by the boot
                // below; its exit is kept for the one-time notice.
                if let Some(exit) = manager.unexpected_exit() {
                    state.unreported_exit = Some(exit);
                }
                state.manager = None;
                state.startup = None;
            }
            if let Some(manager) = state.manager.clone() {
                return Ok(manager);
            }
            if let Some(progress) = &on_progress {
                if let Some(message) = state.last_startup_message.as_deref() {
                    progress(message);
                }
                state.startup_listeners.push(progress.clone());
            }
            if let Some(startup) = &state.startup {
                startup.clone()
            } else {
                let (done_tx, done_rx) = tokio::sync::watch::channel(None);
                let inner = Arc::clone(&self.inner);
                let pending_stop = state.pending_stop.clone();
                let startup_progress = on_progress.clone();
                let startup_memo = done_rx.clone();
                tokio::spawn(async move {
                    let boot = tokio::spawn(run_startup(
                        inner.clone(),
                        startup_progress,
                        pending_stop,
                        startup_memo.clone(),
                    ));
                    let result = match boot.await {
                        Ok(result) => result,
                        Err(error) => {
                            // A panicked boot never reached its own settle;
                            // the settle below still runs so the listener
                            // state clears and the next ensure() boots fresh.
                            Err(StartupFailure {
                                message: format!("kernel startup task failed: {error}"),
                                duration_ms: 0,
                            })
                        }
                    };
                    // Atomic settle/publish: the disposed check, the
                    // memo-generation check, the listener teardown, and the
                    // manager publication share ONE lock scope. Separate
                    // scopes let a dispose or a kill land between the check
                    // and the publish - the boot would park a live kernel
                    // into a provisioner that already reported itself torn
                    // down.
                    let settle = {
                        let mut state = inner
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mine = state
                            .startup
                            .as_ref()
                            .is_some_and(|memo| memo.same_channel(&startup_memo));
                        // The listener state belongs to the ACTIVE memo
                        // generation: a doomed boot settling against a
                        // newer memo must not wipe the newer boot's
                        // progress listeners or its replayed stage. With
                        // no memo armed at all the entries are stale
                        // (their waiters already hold results) - clear.
                        if mine || state.startup.is_none() {
                            state.startup_listeners.clear();
                            state.last_startup_message = None;
                        }
                        match result {
                            Ok((manager, duration_ms)) => {
                                park_or_tear_down(&mut state, mine, manager, duration_ms)
                            }
                            Err(failure) => Settle::Failed(failure),
                        }
                    };
                    let settled = match settle {
                        Settle::Published(manager) => Ok(manager),
                        Settle::TearDownForDispose {
                            manager,
                            snapshot,
                            duration_ms,
                        } => {
                            // A dispose raced the boot: tear the kernel down
                            // with the dispose's snapshot policy and reject
                            // with its abort error instead of handing joined
                            // callers a manager that is already dead.
                            let _ = manager
                                .shutdown(KernelShutdownOptions {
                                    snapshot,
                                    drain_host_requests: true,
                                })
                                .await;
                            Err(StartupFailure {
                                message: "Kernel provisioner disposed during startup".to_string(),
                                duration_ms,
                            })
                        }
                        Settle::TearDownForKill {
                            manager,
                            duration_ms,
                        } => {
                            // TS kill() settles the pending startup and kills
                            // the manager it produced.
                            if !manager.is_defunct() {
                                manager.kill();
                            }
                            Err(StartupFailure {
                                message: "Kernel provisioner killed during startup".to_string(),
                                duration_ms,
                            })
                        }
                        Settle::Failed(failure) => Err(failure),
                    };
                    // Publish the completed result before clearing the memo:
                    // joined waiters keep the manager even if stop takes it.
                    let _ = done_tx.send(Some(settled));
                    // Clear only the memo this task installed (TS ensure()'s
                    // `managerPromise === startup` guard): a boot's manager
                    // can turn defunct inside the park->publish->clear window
                    // and another ensure() defunct-clears it and arms a NEWER
                    // memo already; an unconditional clear would wipe that
                    // memo mid-boot and arm a transient duplicate kernel.
                    let mut state = inner
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if state
                        .startup
                        .as_ref()
                        .is_some_and(|memo| memo.same_channel(&startup_memo))
                    {
                        state.startup = None;
                    }
                    release_spent_stop_arm(&mut state, &startup_memo);
                    // A memo kill() parked for this boot is spent with the
                    // settle the dispose() parker waits on.
                    state
                        .doomed_startups
                        .retain(|parked| !parked.same_channel(&startup_memo));
                });
                state.startup = Some(done_rx.clone());
                done_rx
            }
        };
        // Aborting one waiter leaves the shared startup alive for other
        // callers, like TS raceWithAbort(managerPromise, signal).
        let wait = async { startup.wait_for(Option::is_some).await };
        let completion = match &signal {
            Some(signal) => tokio::select! {
                result = wait => result,
                () = signal.cancelled() => return Err(anyhow!("Python execution aborted")),
            },
            None => wait.await,
        };
        if let Some(signal) = &signal
            && signal.is_aborted()
        {
            return Err(anyhow!("Python execution aborted"));
        }
        completion.map_err(|error| anyhow!("kernel startup task closed: {error}"))?;
        let settled = startup
            .borrow()
            .clone()
            .expect("settled startup has a result");
        match settled {
            Ok(manager) => Ok(manager),
            Err(failure) => Err(anyhow!(
                "kernel startup failed after {}ms: {}",
                failure.duration_ms,
                failure.message
            )),
        }
    }

    /// Remove live variables above the snapshot's per-variable size limit.
    pub async fn prune_oversized_variables(&self) -> Option<Vec<String>> {
        let manager = self.manager()?;
        manager
            .prune_oversized_variables()
            .await
            .and_then(|r| r.pruned)
    }

    /// Apply the plan-mode switch's current state to this provisioner's
    /// kernel: the running one, or the one an in-flight boot produces (a boot
    /// that read the switch before a toggle must not keep the old state). No
    /// kernel at all is fine: the next boot reads the switch.
    ///
    /// Under an OS sandbox the kernel cannot loosen (or reliably tighten) its
    /// own confinement, so a toggle that changes the effective policy stops
    /// the kernel with a final snapshot and boots its replacement under the
    /// new one, which restores the namespace; an unchanged policy keeps the
    /// kernel. A kernel running a cell or background `bash()` commands is not
    /// restarted (that would abort them): the toggle is refused instead. The
    /// in-kernel fallback guard switches in place.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is busy, or the runtime cannot apply
    /// the guard, or the replacement kernel fails to start.
    pub async fn sync_plan_mode(
        &self,
    ) -> anyhow::Result<crate::kernel::plan_guard::PlanModeApplied> {
        use crate::kernel::plan_guard::PlanModeApplied;
        let Some(plan) = &self.inner.options.plan_mode else {
            return Ok(PlanModeApplied::InPlace);
        };
        let (manager, startup) = {
            let state = self.lock_state();
            (state.manager.clone(), state.startup.clone())
        };
        let manager = match (manager, startup) {
            (Some(manager), _) => Some(manager),
            (None, Some(mut startup)) => {
                let _ = startup.wait_for(Option::is_some).await;
                let settled = startup.borrow().clone();
                settled.and_then(Result::ok)
            }
            (None, None) => None,
        };
        let Some(manager) = manager.filter(|manager| !manager.is_defunct()) else {
            return Ok(PlanModeApplied::InPlace);
        };
        match &plan.enforcement {
            crate::kernel::plan_guard::PlanEnforcement::KernelGuard { .. } => {
                manager.sync_plan_guard().await?;
            }
            crate::kernel::plan_guard::PlanEnforcement::Sandbox(_) => {
                let wanted = plan.spawn_sandbox(self.inner.options.sandbox.as_ref());
                let unchanged = match (manager.sandbox(), wanted.as_ref()) {
                    (Some(running), Some(wanted)) => running.same_policy(wanted),
                    (None, None) => true,
                    (Some(_), None) | (None, Some(_)) => false,
                };
                if unchanged {
                    return Ok(PlanModeApplied::InPlace);
                }
                if let Some(busy) = manager.busy() {
                    let (what, until) = match busy {
                        crate::kernel::manager::KernelBusy::Cell => {
                            ("a cell is running", "it finishes")
                        }
                        crate::kernel::manager::KernelBusy::BackgroundBash => {
                            ("background bash() commands are running", "they finish")
                        }
                    };
                    return Err(anyhow!(
                        "the Python kernel is busy ({what}); switching plan mode restarts it \
                         under a different OS sandbox. Try again once {until}."
                    ));
                }
                self.stop_kernel(None).await;
                self.ensure(None, None).await?;
                return Ok(if self.inner.options.snapshot_dir.is_some() {
                    PlanModeApplied::Restarted
                } else {
                    PlanModeApplied::RestartedWithoutSnapshot
                });
            }
        }
        Ok(PlanModeApplied::InPlace)
    }

    /// Live user-defined names in the kernel namespace, or `None` if listing
    /// failed or no kernel is running.
    pub async fn list_namespace_names(&self, signal: Option<AbortSignal>) -> Option<Vec<String>> {
        let manager = self.manager()?;
        manager.list_namespace_names(signal).await
    }

    /// Stop the owned kernel without marking the provisioner disposed (TS
    /// #2483's `stopKernel`): the shutdown flushes the final snapshot, and
    /// the next `ensure()` boots a fresh kernel gated on this stop (the
    /// pending-stop revival gate), so a follow-up turn revives from the
    /// flushed snapshot instead of racing the flush over the same on-disk
    /// file. A kernel still starting up is joined first and shut down the
    /// same way (the TS `managerPromise` arm - the boot is not left
    /// resident); with neither a live kernel nor an in-flight boot there
    /// is nothing to stop.
    ///
    /// Concurrent stops of one in-flight boot chain instead of racing: each
    /// stop arms its own gate superseding the previous, and every stop task
    /// waits the strictly older gate it superseded before opening its own,
    /// so a revival gated on any of them cannot cross before the final
    /// snapshot flush settles.
    ///
    /// Best-effort by construction: a failed shutdown leaves no manager
    /// and the next `ensure()` boots fresh.
    pub async fn stop_kernel(&self, options: Option<KernelShutdownOptions>) {
        let snapshot = options.is_none_or(|o| o.snapshot);
        match self.arm_stop(snapshot) {
            StopArm::Nothing => {}
            StopArm::Armed {
                manager,
                startup,
                stop_tx,
                previous_stop,
                ..
            } => {
                let inner = Arc::clone(&self.inner);
                let stop = tokio::spawn(async move {
                    let manager = if let Some(manager) = manager {
                        Some(manager)
                    } else {
                        if let Some(mut startup) = startup {
                            let _ = startup.wait_for(Option::is_some).await;
                        }
                        inner
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .manager
                            .take()
                    };
                    if let Some(manager) = manager {
                        let _ = manager
                            .shutdown(KernelShutdownOptions {
                                snapshot,
                                drain_host_requests: true,
                            })
                            .await;
                    }
                    // Chained gate (the #3257 shape, kept under the join):
                    // open ours only after the gate THIS arm superseded
                    // settles - never the currently-installed one. A
                    // revival gated on ours then cannot cross before the
                    // superseded stop's final snapshot flush, whether this
                    // task shut its own kernel down or lost the manager
                    // take to the stop that gate belongs to; and because
                    // each task waits only a strictly older gate, the
                    // waits cannot form a cycle.
                    if let Some(mut previous) = previous_stop {
                        let _ = previous.wait_for(|done| *done).await;
                    }
                    let _ = stop_tx.send(true);
                });
                let _ = stop.await;
            }
        }
    }

    /// Claim one stop: take a live manager directly, or arm this stop's
    /// own gate for the in-flight boot's parked kernel. The gate is
    /// installed under the same lock `ensure()` uses to select its
    /// startup, so no revival can miss this stop; a second stop of the
    /// same boot simply supersedes the first's gate, and the stops chain
    /// through their superseded gates.
    fn arm_stop(&self, snapshot: bool) -> StopArm {
        let mut state = self.lock_state();
        state.dispose_snapshot = snapshot;
        let manager = state.manager.take();
        let startup = state.startup.clone();
        if manager.is_none() && startup.is_none() {
            return StopArm::Nothing;
        }
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let previous_stop = state.pending_stop.replace(stop_rx);
        // A gate armed with a directly-taken manager guards that manager's
        // shutdown, not a boot; the failed-boot teardown consults this
        // record to leave a stop ACTIVELY armed for the tearing-down boot
        // alone (its own task already covers the flush).
        state.pending_stop_for_startup = if manager.is_some() {
            None
        } else {
            startup.clone()
        };
        StopArm::Armed {
            manager,
            startup,
            stop_tx,
            previous_stop,
        }
    }

    pub async fn dispose(&self, options: Option<KernelShutdownOptions>) {
        let snapshot = options.is_none_or(|o| o.snapshot);
        let (mut startup, mut doomed) = {
            let mut state = self.lock_state();
            state.dispose_snapshot = snapshot;
            state.disposed = true;
            (state.startup.clone(), state.doomed_startups.clone())
        };
        self.inner.dispose_signal.abort();
        // A boot `kill()` invalidated settles like an armed one: the
        // dispose must not return while its kernel is still settling, or a
        // worker exit could orphan it.
        if let Some(startup) = &mut startup {
            let _ = startup.wait_for(Option::is_some).await;
        }
        for memo in &mut doomed {
            let _ = memo.wait_for(Option::is_some).await;
        }
        let manager = self.lock_state().manager.take();
        if let Some(manager) = manager {
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot,
                    drain_host_requests: true,
                })
                .await;
        }
    }

    /// Kill the owned kernel without a final snapshot (busy-kernel restart).
    /// A kernel still starting up has not been published yet: like TS
    /// `kill()`, the startup memo leaves the generation (invalidation), so
    /// the doomed boot's own settle kills its kernel instead of parking
    /// it, and the next `ensure()` boots fresh - a kill racing a boot
    /// leaves no resident kernel behind. The invalidated memo is PARKED
    /// for `dispose()`: the doomed boot's kernel still exists until its
    /// settle, and a dispose racing the kill must wait it out.
    pub fn kill(&self) {
        let manager = {
            let mut state = self.lock_state();
            // The stop gate armed against the boot this kill invalidates
            // is spent with it.
            if let Some(armed_for) = state.startup.clone() {
                release_spent_stop_arm(&mut state, &armed_for);
            }
            if let Some(doomed) = state.startup.take() {
                state.doomed_startups.push(doomed);
            }
            // The shared progress state belongs to the memo generation
            // kill() just invalidated: its own emits already skip shared
            // writes, and the next ensure() must neither replay the
            // killed boot's stale stage to a fresh handler nor fan the
            // newer boot's stages out to the killed generation's
            // listeners.
            state.startup_listeners.clear();
            state.last_startup_message = None;
            state.manager.take()
        };
        if let Some(manager) = manager {
            manager.kill();
        }
    }
}

/// Release the stop gate armed for `memo`'s boot, if any. The arm's
/// memo receiver is a strong handle to the settled result's manager, and
/// a stale one keeps a parked-or-failed kernel alive past `stop_kernel()`,
/// so a later failed shutdown's process would leak with it as the sole
/// owner. Both spenders call this: the boot's settle and the `kill()` that
/// invalidates the boot.
fn release_spent_stop_arm(
    state: &mut ProvisionerState,
    memo: &tokio::sync::watch::Receiver<Option<StartupResult>>,
) {
    if state
        .pending_stop_for_startup
        .as_ref()
        .is_some_and(|armed| armed.same_channel(memo))
    {
        state.pending_stop_for_startup = None;
    }
}

/// The settled boot's disposition: apply the settle decision under the
/// settle's own lock scope.
fn park_or_tear_down(
    state: &mut ProvisionerState,
    mine: bool,
    manager: ReplKernelManager,
    duration_ms: u64,
) -> Settle {
    match settle_decision(state, mine) {
        SettleDecision::Kill => Settle::TearDownForKill {
            manager,
            duration_ms,
        },
        SettleDecision::Dispose => Settle::TearDownForDispose {
            manager,
            snapshot: state.dispose_snapshot,
            duration_ms,
        },
        SettleDecision::Publish => {
            state.manager = Some(manager.clone());
            Settle::Published(manager)
        }
    }
}

/// The settle's disposition order, isolated because the ORDER is the
/// contract: the generation check comes FIRST — a boot `kill()` doomed
/// tears down with `kill()` semantics (no flush) even when a dispose raced
/// in behind the kill, because the dispose's own snapshot policy cannot
/// resurrect a generation `kill()` invalidated (a killed+disposed boot
/// reaching Ok must never flush, and kill→ensure→dispose must never
/// overlap two flushes on one `snapshot_dir`). Only a live generation
/// honors the dispose.
fn settle_decision(state: &ProvisionerState, mine: bool) -> SettleDecision {
    if !mine {
        SettleDecision::Kill
    } else if state.disposed {
        SettleDecision::Dispose
    } else {
        SettleDecision::Publish
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SettleDecision {
    Kill,
    Dispose,
    Publish,
}

/// The snapshot policy for a failed boot's teardown: the provisioner's
/// dispose policy while the boot's memo generation is still armed, but
/// NEVER a flush for a boot `kill()` invalidated — the replacement
/// generation is already restoring from the same on-disk payload, and a
/// failed doomed boot's teardown flushing over it would rewrite a healthy
/// snapshot (and the kernel stderr log) out from under the new kernel.
/// `dispose()` does not clear the memo, so a disposed boot keeps the
/// dispose's own policy.
///
/// When the policy still flushes, this ALSO installs a pending-stop gate
/// for the teardown's own flush — the decision and the gate share ONE
/// lock scope, so a `kill()` landing between the decision and the flush
/// still leaves the replacement boot gated on this teardown: it restores
/// only after the flush settles (the same revival gate `stop_kernel`
/// arms against its own flush). A stop actively armed for this boot
/// already covers the flush (its task waits this boot's memo, which
/// settles only after the teardown), so the gate stays untouched in
/// that one case; any older, merely installed gate - including one long
/// settled and left in place - covers nothing and is replaced. Hold the
/// returned sender across the shutdown — the gate opens when the
/// teardown scope drops it (a dead sender unblocks the waiters the same
/// way a settled one does).
#[must_use]
fn hold_snapshot_flush_gate(
    inner: &Arc<ProvisionerInner>,
    memo: &tokio::sync::watch::Receiver<Option<StartupResult>>,
) -> (bool, Option<tokio::sync::watch::Sender<bool>>) {
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let flush = state
        .startup
        .as_ref()
        .is_some_and(|armed| armed.same_channel(memo))
        && state.dispose_snapshot;
    // A stop actively armed for THIS boot covers the teardown's flush
    // through its own memo wait (the stop's task waits this boot's
    // settle, which happens only after the teardown); a merely
    // installed older gate - including one long settled and left in
    // place - covers nothing, so this teardown's gate replaces it.
    let covered_by_active_stop = state
        .pending_stop_for_startup
        .as_ref()
        .is_some_and(|armed_for| armed_for.same_channel(memo));
    if !flush || covered_by_active_stop {
        return (flush, None);
    }
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    state.pending_stop = Some(gate_rx);
    (flush, Some(gate_tx))
}

/// The boot's memo is still the armed startup generation AND the
/// provisioner is not disposed: a failed attempt may retry, and a
/// restore may surface. `kill()` (or a newer boot's defunct-clear)
/// invalidating the memo makes a further attempt stale work whose
/// kernel the settle would only have to kill.
fn boot_generation_is_live(
    inner: &Arc<ProvisionerInner>,
    memo: &tokio::sync::watch::Receiver<Option<StartupResult>>,
) -> bool {
    let state = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    !state.disposed
        && state
            .startup
            .as_ref()
            .is_some_and(|armed| armed.same_channel(memo))
}

fn emit_startup_progress(
    inner: &Arc<ProvisionerInner>,
    on_progress: Option<&KernelBootstrapProgressHandler>,
    memo: &tokio::sync::watch::Receiver<Option<StartupResult>>,
    message: &str,
) {
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The shared stage belongs to the ACTIVE memo generation: a boot
    // kill() invalidated must not overwrite the newer boot's replayed
    // stage nor fire the newer generation's listeners with its own
    // (the boot's own handler below is its caller's, not shared
    // state, so it keeps firing).
    if state
        .startup
        .as_ref()
        .is_some_and(|armed| armed.same_channel(memo))
    {
        state.last_startup_message = Some(message.to_string());
        for listener in &state.startup_listeners {
            listener(message);
        }
    }
    if let Some(on_progress) = on_progress {
        on_progress(message);
    }
}

/// Extra startup attempts beyond the first. The promise here is resilience against a wedged boot,
/// not masking a broken setup.
const DEFAULT_STARTUP_RETRIES: u32 = 1;
const DEFAULT_STARTUP_BUDGET_MS: u64 = 90_000;
const RETRY_BACKOFF_MS: [u64; 4] = [250, 1_000, 2_500, 5_000];

fn resolve_startup_retries() -> u32 {
    match std::env::var("PRIME_AGENT_KERNEL_STARTUP_RETRIES") {
        Ok(raw) => raw
            .trim()
            .parse::<u32>()
            .map_or(DEFAULT_STARTUP_RETRIES, |n| n.min(5)),
        Err(_) => DEFAULT_STARTUP_RETRIES,
    }
}

fn resolve_startup_budget_ms() -> u64 {
    match std::env::var("PRIME_AGENT_KERNEL_STARTUP_BUDGET_MS") {
        Ok(raw) => raw
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_STARTUP_BUDGET_MS),
        Err(_) => DEFAULT_STARTUP_BUDGET_MS,
    }
}

/// A failed boot the provisioner may retry on its own: transient spawn or
/// ready-handshake problems. Structural failures never auto-retry.
fn startup_failure_is_retryable(error: &anyhow::Error) -> bool {
    const FATAL_MARKERS: [&str; 10] = [
        "provisioner disposed",
        "provisioner killed",
        "aborted",
        "Failed to set up the Python kernel runtime",
        "PRIME_AGENT_KERNEL_PYTHON points to a Python",
        "Failed to initialize rlm runtime",
        "Update prime-agent-runtime in the kernel Python",
        "host/runtime version skew",
        "Kernel start superseded",
        "Kernel was disposed during startup",
    ];
    let chain = format!("{error:#}");
    !FATAL_MARKERS.iter().any(|marker| chain.contains(marker))
}

/// Boot the kernel, retrying transient failures with backoff until the
/// retry allowance or the hard startup budget runs out. Returns the booted
/// manager with the boot's duration, or the failure; the publisher task's
/// atomic settle decides whether the manager may park.
async fn run_startup(
    inner: Arc<ProvisionerInner>,
    on_progress: Option<KernelBootstrapProgressHandler>,
    pending_stop: Option<tokio::sync::watch::Receiver<bool>>,
    memo: tokio::sync::watch::Receiver<Option<StartupResult>>,
) -> Result<(ReplKernelManager, u64), StartupFailure> {
    let started = std::time::Instant::now();
    let budget = std::time::Duration::from_millis(resolve_startup_budget_ms());
    let mut remaining_retries = resolve_startup_retries();
    let mut attempt: u32 = 0;
    let outcome = loop {
        attempt += 1;
        match start_kernel(&inner, on_progress.as_ref(), pending_stop.clone(), &memo).await {
            Ok(manager) => break Ok(manager),
            Err(error) => {
                // A boot whose memo generation kill() (or a newer boot's
                // defunct-clear) invalidated must not retry: each attempt
                // spawns an interpreter and runs restore/bootstrap, and a
                // stale attempt's restore would surface notifications and
                // state a fresher generation never asked for.
                if !boot_generation_is_live(&inner, &memo)
                    || !startup_failure_is_retryable(&error)
                    || remaining_retries == 0
                    || started.elapsed() >= budget
                {
                    break Err(error);
                }
                remaining_retries -= 1;
                let backoff_ms =
                    RETRY_BACKOFF_MS[(attempt as usize - 1).min(RETRY_BACKOFF_MS.len() - 1)];
                emit_startup_progress(
                    &inner,
                    on_progress.as_ref(),
                    &memo,
                    &format!("Kernel start failed; retrying in {backoff_ms}ms…"),
                );
                tokio::select! {
                    () = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {}
                    () = inner.dispose_signal.cancelled() => break Err(error),
                }
                // Re-check after the backoff: kill() can invalidate the
                // generation while this task sleeps it out.
                if !boot_generation_is_live(&inner, &memo) {
                    break Err(error);
                }
            }
        }
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    // The settle (disposed check, memo-generation check, park-or-reject)
    // runs in the publisher task's atomic scope; this task only reports
    // the boot's own outcome and duration.
    match outcome {
        Ok(manager) => Ok((manager, duration_ms)),
        Err(error) => Err(StartupFailure {
            message: format!("{error:#}"),
            duration_ms,
        }),
    }
}

/// A fresh private temp directory for a `read-only` kernel whose workspace is
/// inside the shared one: `kernel-tmp` in the session artifact dir, else under
/// the agent dir's `tmp`. Emptied at each start (the previous kernel is gone);
/// `None` when neither can be made without exposing the workspace.
fn private_kernel_tmp(
    options: &IpythonKernelProvisionerOptions,
    snapshot_dir: Option<&std::path::Path>,
    sandbox: &crate::os_sandbox::SessionSandbox,
    cwd: &std::path::Path,
) -> Option<PathBuf> {
    let session = options
        .session_id
        .clone()
        .unwrap_or_else(|| std::process::id().to_string());
    let candidates = snapshot_dir
        .map(|dir| dir.join("kernel-tmp"))
        .into_iter()
        .chain(
            options
                .env
                .get("PRIME_AGENT_CODING_AGENT_DIR")
                .map(|agent_dir| {
                    PathBuf::from(agent_dir)
                        .join("tmp")
                        .join(format!("kernel-{session}"))
                }),
        );
    for candidate in candidates {
        let _ = std::fs::remove_dir_all(&candidate);
        if std::fs::create_dir_all(&candidate).is_ok()
            && crate::platform::perms::restrict_dir(&candidate).is_ok()
            && !sandbox.exposes_workspace(&candidate, cwd)
        {
            return Some(candidate);
        }
    }
    None
}

/// Boot one kernel, restore the prior namespace, then run the runtime bootstrap. Reports the result
/// through `on_bootstrap_result` once per actual boot.
async fn start_kernel(
    inner: &Arc<ProvisionerInner>,
    on_progress: Option<&KernelBootstrapProgressHandler>,
    pending_stop: Option<tokio::sync::watch::Receiver<bool>>,
    memo: &tokio::sync::watch::Receiver<Option<StartupResult>>,
) -> anyhow::Result<ReplKernelManager> {
    let started = std::time::Instant::now();
    let cold = !inner
        .options
        .snapshot_dir
        .as_ref()
        .is_some_and(|dir| snapshot_path_in(dir).exists());
    let result = start_kernel_impl(inner, on_progress, pending_stop, memo).await;
    if let Some(report) = &inner.options.on_bootstrap_result {
        report(KernelBootstrapStats {
            cold,
            duration_ms: started.elapsed().as_millis() as u64,
            outcome: match &result {
                Ok(_) => KernelBootstrapOutcome::Ready,
                Err(_) => KernelBootstrapOutcome::Error,
            },
        });
    }
    result
}

/// The bootstrap itself; see [`start_kernel`].
async fn start_kernel_impl(
    inner: &Arc<ProvisionerInner>,
    on_progress: Option<&KernelBootstrapProgressHandler>,
    mut pending_stop: Option<tokio::sync::watch::Receiver<bool>>,
    memo: &tokio::sync::watch::Receiver<Option<StartupResult>>,
) -> anyhow::Result<ReplKernelManager> {
    let options = &inner.options;
    let cwd = inner
        .cwd
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let dispose_signal = inner.dispose_signal.clone();
    // The boot-permit closure moves its own clone; the bootstrap below runs
    // on the same shared signal.
    let permit_dispose_signal = dispose_signal.clone();
    // Wait for this provisioner's own in-flight stop_kernel() — and its
    // final snapshot flush — before reading that snapshot back (TS #2483's
    // `pendingStop` gate; a completed stop awaits instantly and each stop
    // supersedes the previous). `ready_gate` stays the cross-provisioner
    // /reload arm.
    if let Some(stop_gate) = &mut pending_stop {
        if !*stop_gate.borrow() {
            emit_startup_progress(
                inner,
                on_progress,
                memo,
                "Waiting for the previous kernel to stop...",
            );
        }
        let _ = stop_gate.wait_for(|done| *done).await;
    }
    // Wait for a previous provisioner (e.g. on /reload) to finish disposing —
    // and flushing its final snapshot — before reading that snapshot back.
    if let Some(gate) = options.ready_gate.clone() {
        gate().await;
    }
    let snapshot_dir = options.snapshot_dir.clone();
    let bootstrap_code = build_rlm_bootstrap_code(&options.python_skills);
    let mut env = options.env.clone();
    if let Some(shell_path) = &options.shell_path {
        env.insert(
            "PRIME_AGENT_BASH_SHELL".into(),
            shell_path.to_string_lossy().to_string(),
        );
    }
    if let Some(command_prefix) = &options.command_prefix {
        env.insert(
            "PRIME_AGENT_BASH_COMMAND_PREFIX".into(),
            command_prefix.clone(),
        );
    }
    let snapshot = snapshot_dir.as_ref().map(|dir| KernelSnapshotConfig {
        path: snapshot_path_in(dir),
        manifest_path: manifest_path_in(dir),
        max_bytes: None,
        max_variable_bytes: None,
        debounce_ms: None,
    });
    let stderr_log_path = snapshot_dir
        .as_ref()
        .map(|dir| dir.join("kernel-stderr.log"));
    // While plan mode is on (and OS-enforced) the kernel boots under plan
    // mode's policy instead of the configured one.
    let sandbox = match &options.plan_mode {
        Some(plan) => plan.spawn_sandbox(options.sandbox.as_ref()),
        None => options.sandbox.clone(),
    };
    // A `read-only` kernel whose workspace sits inside its temp directory
    // cannot be granted that temp directory (it would make the workspace
    // writable): it gets a private one beside its own state instead.
    if let Some(sandbox) = &sandbox {
        let shared_tmp = crate::os_sandbox::temp_dir_for(
            env.get("TMPDIR")
                .cloned()
                .or_else(|| std::env::var("TMPDIR").ok())
                .as_deref(),
        );
        if sandbox.exposes_workspace(&shared_tmp, &cwd) {
            if let Some(private) =
                private_kernel_tmp(options, snapshot_dir.as_deref(), sandbox, &cwd)
            {
                env.insert("TMPDIR".into(), private.to_string_lossy().into_owned());
            } else {
                tracing::warn!(
                    target: "pa_core::kernel",
                    workspace = %cwd.display(),
                    "the workspace is inside the temp directory and no private temp \
                     directory is available: the read-only kernel runs without a writable one"
                );
            }
        }
    }
    let manager = ReplKernelManager::new(KernelManagerOptions {
        python: options.python.clone(),
        cwd: Some(cwd.clone()),
        env,
        session_id: options.session_id.clone(),
        host_handlers: options.host_handlers.clone(),
        python_skills: options.python_skills.clone(),
        on_background_work_settled: options.on_background_work_settled.clone(),
        snapshot,
        bootstrap_code: Some(bootstrap_code.clone()),
        stderr_log_path,
        environment: options.environment,
        // The in-kernel fallback guard (no OS sandbox for plan mode here): the
        // guarded kernel still writes its namespace snapshot into the session
        // artifact dir; the workspace stays read-only even when it sits under
        // a temp dir.
        plan_guard: options.plan_mode.as_ref().and_then(|plan| {
            plan.fallback_reason()
                .map(|reason| crate::kernel::plan_guard::KernelPlanGuard {
                    mode: plan.switch.clone(),
                    writable_roots: snapshot_dir.iter().cloned().collect(),
                    protected_roots: vec![cwd.clone()],
                    no_sandbox_reason: reason.to_string(),
                })
        }),
        // The kernel's own state stays writable under every mode: the
        // snapshot and local harness (the artifact dir) and the global
        // harness store `rlm.harness` writes directly.
        sandbox: sandbox.map(|sandbox| {
            let global_harness = options
                .env
                .get("PRIME_AGENT_CODING_AGENT_DIR")
                .map(|agent_dir| {
                    crate::refinement::get_global_harness_state_dir(std::path::Path::new(agent_dir))
                });
            crate::kernel::shared::KernelSandbox {
                sandbox,
                state_dirs: snapshot_dir.iter().cloned().chain(global_harness).collect(),
            }
        }),
        bash_edit_diff: options.bash_edit_diff.clone(),
    });

    emit_startup_progress(inner, on_progress, memo, "Starting Python kernel...");
    // Only the process spawn + ready handshake contends for OS resources under
    // a fan-out, and it is bounded by start()'s own timeout — so the permit
    // covers only start(). Restore/bootstrap run per-kernel afterwards.
    let start = manager.start(KernelStartOptions {
        signal: None,
        on_bootstrap_progress: on_progress.cloned(),
    });
    let permit_inner = Arc::clone(inner);
    let permit_memo = memo.clone();
    let boot = async {
        with_kernel_boot_permit(move || async move {
            // Disposed, or its memo generation kill() invalidated, while
            // queued for the permit — don't spawn a kernel nobody wants.
            // The permit frees after the stop/ready gates below, so a boot
            // that waited those gates rechecks liveness here, the last
            // point before the interpreter spawn.
            if permit_dispose_signal.is_aborted() {
                return Err(anyhow!("Kernel provisioner disposed before start"));
            }
            if !boot_generation_is_live(&permit_inner, &permit_memo) {
                return Err(anyhow!("Kernel provisioner killed before start"));
            }
            start.await
        })
        .await
    };
    if let Err(error) = boot.await {
        // Never leak the kernel process if startup fails after spawn — and
        // never surface the failure before the teardown (final snapshot flush
        // included) finished.
        let (snapshot_policy, _teardown_gate) = hold_snapshot_flush_gate(inner, memo);
        let _ = manager
            .shutdown(KernelShutdownOptions {
                snapshot: snapshot_policy,
                drain_host_requests: true,
            })
            .await;
        // The drained stderr tail is the only extra evidence a failed boot
        // leaves; attach it to the cause.
        let stderr_tail = {
            let tail = manager.kernel_stderr();
            let chars: Vec<char> = tail.chars().collect();
            let start = chars.len().saturating_sub(2048);
            chars[start..].iter().collect::<String>()
        };
        let error = if stderr_tail.trim().is_empty() {
            error.context("kernel start")
        } else {
            error.context(format!(
                "kernel start; kernel stderr tail:
{stderr_tail}"
            ))
        };
        return Err(error);
    }

    // Revive a prior session's namespace before the bootstrap, so the
    // bootstrap then overwrites live handles (rlm, skills) on top of anything restored.
    let mut pending_restore: Option<RestoreResult> = None;
    let mut snapshot_existed = false;
    let mut restore_started: Option<std::time::Instant> = None;
    if let Some(dir) = &snapshot_dir {
        snapshot_existed = snapshot_path_in(dir).exists();
        emit_startup_progress(inner, on_progress, memo, "Restoring Python state...");
        restore_started = Some(std::time::Instant::now());
        let restore = manager.restore_state().await;
        if snapshot_existed {
            pending_restore = Some(restore.unwrap_or_default());
        }
    }
    emit_startup_progress(inner, on_progress, memo, "Preparing Python runtime...");
    // The bootstrap runs on the dispose signal (TS startKernel races every
    // boot stage against the dispose-linked abort): a dispose mid-bootstrap
    // settles the cell aborted, and the aborted-status arm below tears the
    // kernel down instead of leaking it into a disposed provisioner.
    let bootstrap = manager
        .execute_bounded(
            &bootstrap_code,
            ExecuteOptions {
                signal: Some(dispose_signal.clone()),
                ..Default::default()
            },
            Some(BOOTSTRAP_EXECUTION_TIMEOUT_MS),
        )
        .await;
    match bootstrap {
        Ok(bootstrap) if bootstrap.status == ExecuteStatus::Ok && dispose_signal.is_aborted() => {
            // The cell completed, but the provisioner was disposed under it:
            // the same teardown as the aborted-status arm, with the honest
            // disposed-startup cause (TS startKernel's abort error).
            let (snapshot_policy, _teardown_gate) = hold_snapshot_flush_gate(inner, memo);
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot: snapshot_policy,
                    drain_host_requests: true,
                })
                .await;
            return Err(anyhow!("Kernel provisioner disposed during startup"));
        }
        Ok(bootstrap) if bootstrap.status == ExecuteStatus::Ok => {
            if snapshot_existed {
                // The just-restored namespace is fresh: the debounced
                // auto-snapshot would rewrite identical content.
                manager.mark_restored_namespace_fresh();
            }
            // Broken skill imports stay importable-looking placeholders;
            // report them so the model learns before its first call, not
            // from the placeholder's error (TS startKernel) - but only a
            // LIVE generation may report: the callback shares the restore
            // notice's mailbox, and a boot kill() invalidated must not
            // append stale skills-unavailable rows the next turn shows the
            // model. Same contract as the restore gate below: the
            // generation check and the callback share ONE lock scope, and
            // the callbacks must not re-enter the provisioner.
            let unavailable = parse_unavailable_python_skills(&bootstrap.stdout);
            if let Some(errors) = unavailable {
                let state = inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !state.disposed
                    && state
                        .startup
                        .as_ref()
                        .is_some_and(|armed| armed.same_channel(memo))
                    && let Some(on_unavailable_skills) = &inner.options.on_unavailable_skills
                {
                    on_unavailable_skills(&errors);
                }
            }
        }
        Ok(bootstrap) => {
            // The kernel booted but its runtime did not initialize: the venv is the prime suspect,
            // so drop the memoized runtime-ready result.
            match manager.resolved_python() {
                Some(python) => {
                    crate::kernel::bootstrap::invalidate_runtime_probe_cache_for(&python);
                }
                None => crate::kernel::bootstrap::invalidate_runtime_probe_cache(),
            }
            let details = [bootstrap.stderr.clone()]
                .into_iter()
                .chain(bootstrap.error.iter().map(|e| e.traceback.join("\n")))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            // TS startKernel's catch shuts the failed boot down with the
            // dispose snapshot policy (default true), not `false`.
            let (snapshot_policy, _teardown_gate) = hold_snapshot_flush_gate(inner, memo);
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot: snapshot_policy,
                    drain_host_requests: true,
                })
                .await;
            // An aborted bootstrap with a live dispose signal is the bound
            // firing on a kernel that stopped answering: name the lost
            // bootstrap instead of a bare runtime failure.
            let error = if bootstrap.status == ExecuteStatus::Aborted
                && !dispose_signal.is_aborted()
            {
                anyhow!(
                    "Failed to initialize rlm runtime in the Python kernel: \
                     the runtime bootstrap did not finish within {BOOTSTRAP_EXECUTION_TIMEOUT_MS}ms:\n{details}"
                )
            } else {
                anyhow!("Failed to initialize rlm runtime in the Python kernel:\n{details}")
            };
            return Err(error);
        }
        Err(error) => {
            let (snapshot_policy, _teardown_gate) = hold_snapshot_flush_gate(inner, memo);
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot: snapshot_policy,
                    drain_host_requests: true,
                })
                .await;
            return Err(error);
        }
    }

    // Only tell the model what was revived once the kernel is actually usable —
    // a notice claiming restored state must never outlive a failed bootstrap,
    // and only a LIVE generation may surface it: a boot kill() invalidated
    // restores its snapshot only for the settle to kill its kernel, so its
    // restore must not fire the notification nor pollute last_restore for
    // the fresher generation. The liveness check, the write, AND the
    // callback share ONE lock scope (this provisioner invokes its
    // callbacks under the state lock - the startup-progress listeners
    // already do - and they must not re-enter the provisioner), so a
    // kill() can no longer slip between the check and the notice.
    if let Some(restore) = pending_restore {
        let mut state = inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session_id = inner.options.session_id.as_deref().unwrap_or_default();
        let disposed = state.disposed;
        let generation_live = state
            .startup
            .as_ref()
            .is_some_and(|armed| armed.same_channel(memo));
        let boot_reason = if state.report_restore_inline {
            "tool_restart"
        } else if state.last_restore.is_some() {
            "reboot"
        } else {
            "first_boot"
        };
        let outcome = if disposed {
            "suppressed_disposed"
        } else if !generation_live {
            "suppressed_stale_generation"
        } else if state.report_restore_inline {
            "inline_stash"
        } else if inner.options.on_restore.is_some() {
            "parked_next_turn_row"
        } else {
            "no_callback"
        };
        tracing::info!(
            session_id,
            snapshot_existed,
            restored = restore.restored.len(),
            failed = restore.failed.len(),
            stale = restore.stale.len(),
            capture_incomplete = restore.capture_incomplete,
            duration_ms = restore_started.map_or(0, |started| {
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
            }),
            generation_live,
            boot_reason,
            outcome,
            "kernel.restore_notice.boot_restore"
        );
        if !disposed && generation_live {
            state.last_restore = Some(restore.clone());
            if state.report_restore_inline {
                // A tool restarted the kernel: its result carries this outcome.
                state.report_restore_inline = false;
                if state.inline_restore.replace(restore.clone()).is_some() {
                    tracing::info!(session_id, "kernel.restore_notice.stash_replaced");
                }
                tracing::info!(session_id, "kernel.restore_notice.stash_set");
            } else if let Some(on_restore) = &inner.options.on_restore {
                state.unclaimed_restore = Some(restore.clone());
                on_restore(&restore);
            }
        }
    } else {
        tracing::debug!(
            session_id = inner.options.session_id.as_deref().unwrap_or_default(),
            snapshot_existed,
            "kernel.restore_notice.boot_restore_none"
        );
    }
    Ok(manager)
}

/// Same as [`IpythonKernelProvisioner::new`] for a `Path`-shaped cwd.
#[must_use]
pub fn provisioner_for_path(
    cwd: &Path,
    options: IpythonKernelProvisionerOptions,
) -> IpythonKernelProvisioner {
    IpythonKernelProvisioner::new(cwd.to_path_buf(), options)
}
