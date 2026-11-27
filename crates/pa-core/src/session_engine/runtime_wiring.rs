//! Wires the session runtime (goal + rlm-heartbeat host bridge) and the Python kernel
//! into the session engine build (the product-path equivalent of the TS `AgentSession`
//! host-request controllers): the kernel provisioner receives the host-handler registry,
//! and the agent loop gains the `ipython` tool backed by that kernel.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::host_requests::SessionBinding;
use super::rlm_host::{RlmHostBridge, RlmSubagentHost, register_rlm_host_handlers};
use super::runtime::{QueuedGoalContextPurge, SessionRuntime};
use crate::kernel::bootstrap::KernelPythonSkill;
use crate::kernel::provisioner::{
    IpythonKernelProvisioner as KernelProvisioner,
    IpythonKernelProvisionerOptions,
};
use crate::kernel::shared::HostRequestHandlers;
use crate::session::manager::SessionManager;
use crate::skills::{Skill, get_python_skill_runtime_info};
use crate::tools::ipython::{
    IpythonKernelProvisioner,
    IpythonToolOptions,
    KernelAttachment,
    KernelErrorInfo,
    KernelExecError,
    KernelExecuteOptions,
    KernelExecutor,
};

/// RLM inputs the session composition supplies: a shared model registry and the daemon
/// child-session host; defaults derive from `agent_dir` or the no-children behavior.
#[derive(Default)]
pub struct RlmWiring {
    /// Registry `rlm.find_models` searches. Defaults to the `agent_dir` catalog.
    pub model_registry: Option<Arc<crate::models::registry::ModelRegistry>>,
    /// Child-session machinery backing `rlm.spawn`/`rlm.create_session` and
    /// the roster/collect/delete surface.
    pub subagent_host: Option<Arc<dyn RlmSubagentHost>>,
    pub usage_store: Option<Arc<dyn super::rlm_usage::RlmChildUsageStore>>,
    /// Announces every accepted `rlm.progress.note`; `None` keeps the store
    /// the only surface.
    pub progress_note_emit: Option<super::rlm_host::RlmProgressNoteEmit>,
    /// The session queue factory run notices land in (the daemon worker's
    /// follow-up lane); `None` keeps milestones in the run ledger only.
    pub factory_notices: Option<Arc<dyn crate::factory::executor::ports::FactoryNotices>>,
}

/// The embedding's cron wiring for the kernel's `rlm_heartbeat.*` host
/// requests: the shared store plus the durable session identity the
/// kernel-created jobs bind to.
#[derive(Clone)]
pub struct KernelCronWiring {
    /// The daemon worker's scheduled-jobs store.
    pub store: std::sync::Arc<crate::cron::store::AgentCronJobStore>,
    /// `None` until the embedding knows it (the engine falls back to the
    /// in-memory manager's identity).
    pub binding: Option<KernelCronBinding>,
    /// The post-mutation seam for kernel `rlm_heartbeat.*` requests;
    /// `None` leaves mutations unannounced (the embedded default).
    pub mutation_hook: Option<super::host_requests::RlmHeartbeatMutationHook>,
    /// The session's Claude Code task book (`rlm.cron.*`, `rlm.schedule_wakeup`,
    /// `/loop`); `None` when the embedding runs no scheduler.
    pub session_tasks: Option<std::sync::Arc<crate::cron::tasks::SessionTasks>>,
}

/// The live/durable session identity for kernel-created rlm heartbeats.
#[derive(Clone, Debug)]
pub struct KernelCronBinding {
    /// The live active session id the daemon routes commands by.
    pub active_session_id: String,
    /// The durable session id the store partitions by.
    pub session_id: String,
    /// The durable session file the rebind pass moves jobs through.
    pub session_file: String,
    /// The session working directory.
    pub cwd: String,
}

// Opaque like the store it carries: the store handle has no meaningful
// debug form, and config structs embedding the wiring derive `Debug`.
impl std::fmt::Debug for KernelCronWiring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelCronWiring")
            .field("binding", &self.binding)
            // `..` documents the deliberately-opaque store + hook.
            .finish_non_exhaustive()
    }
}

/// Session-scoped runtime wiring: the shared session manager handle,
/// the kernel host-handler registry, and the runtime itself.
pub struct SessionKernelWiring {
    pub session: Arc<tokio::sync::Mutex<SessionManager>>,
    pub handlers: HostRequestHandlers,
    pub runtime: Arc<SessionRuntime>,
    /// The RLM bridge: progress-note state the daemon roster reads.
    pub rlm: Arc<RlmHostBridge>,
    /// The child-usage attribution producer the daemon's children
    /// registry drives after the engine is built.
    pub rlm_usage: Arc<super::rlm_usage::RlmChildUsageAttributions>,
    /// The session's factory executor (kernel `factory.*` requests and the
    /// `/factory` lane).
    pub factory: Arc<crate::factory::executor::FactoryExecutor>,
    /// Where the executor's python states run: bound to the session's
    /// kernel provisioner once it exists.
    pub factory_python: Arc<crate::factory::executor::ports::SessionPython>,
}

/// Build the session runtime and register the `goal.*`, `rlm.*`, and —
/// only when `cron_store` wiring exists — the `rlm_heartbeat.*` host
/// handlers; `goal_complete_purge` is the embedding's queued-goal-context purge.
#[must_use]
pub fn wire_session_runtime(
    session: SessionManager,
    agent_dir: &std::path::Path,
    rlm: RlmWiring,
    goal_complete_purge: Option<QueuedGoalContextPurge>,
    cron_store: Option<KernelCronWiring>,
) -> SessionKernelWiring {
    // The embedding's durable session identity overrides the in-memory manager's
    // when supplied: kernel-created rlm heartbeats must bind the live session id the
    // supervisor routes by, plus the durable id + file (the partition the store writes
    // and the rebind pass moves onto live sessions).
    let fallback_binding = || {
        (
            session.get_session_id().to_string(),
            SessionBinding {
                session_id: session.get_session_id().to_string(),
                session_file: session
                    .get_session_file()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
                cwd: session.get_cwd().display().to_string(),
            },
        )
    };
    let (active_session_id, binding) = match cron_store
        .as_ref()
        .and_then(|wiring| wiring.binding.as_ref())
    {
        Some(binding) => (
            binding.active_session_id.clone(),
            SessionBinding {
                session_id: binding.session_id.clone(),
                session_file: binding.session_file.clone(),
                cwd: binding.cwd.clone(),
            },
        ),
        None => fallback_binding(),
    };
    // `rlm.spawn(agent=..., cwd=..., isolation=...)` resolves against the
    // session's directory.
    let spawn_cwd = std::path::PathBuf::from(&binding.cwd);
    // An embedding-owned store replaces the engine-private one, so
    // kernel `rlm_heartbeat.*` writes reach the daemon catalog; the
    // private file store remains the embedded/standalone default.
    let mutation_hook = cron_store
        .as_ref()
        .and_then(|wiring| wiring.mutation_hook.clone());
    let session_tasks = cron_store
        .as_ref()
        .and_then(|wiring| wiring.session_tasks.clone());
    // Heartbeat host handlers register only for an embedding that wired a
    // cron store (the daemon, which runs the scheduler); print/RPC/standalone
    // pass none, so `rlm_heartbeat.*` stays unregistered (no scheduler fires
    // the jobs they would create).
    let cron_store = cron_store.map(|wiring| wiring.store);
    // Factory run records live beside the session's other artifacts, so a
    // restarted host recovers its runs: the persisted session's artifact
    // dir, else the one the embedding's durable session file implies (the
    // daemon worker's engine session is in memory; the worker owns the
    // file). A session with neither keeps its runs in memory.
    let factory_store = session
        .get_session_artifact_dir()
        .or_else(|| {
            Some(binding.session_file.as_str())
                .filter(|file| !file.is_empty())
                .and_then(|file| {
                    super::harness_digest::session_artifact_dir_for_log(std::path::Path::new(file))
                })
        })
        .map(|dir| dir.join(crate::factory::executor::store::FACTORY_RUNS_DIR));
    let mut runtime = SessionRuntime::new(&session, cron_store, active_session_id, binding);
    if let Some(purge) = goal_complete_purge {
        runtime.set_goal_complete_purge(purge);
    }
    if let Some(hook) = mutation_hook {
        runtime.set_cron_mutation_hook(hook);
    }
    let runtime = Arc::new(runtime);
    let session = Arc::new(tokio::sync::Mutex::new(session));
    let mut handlers = HostRequestHandlers::default();
    runtime.register_host_handlers(session.clone(), &mut handlers);
    if let Some(tasks) = &session_tasks {
        crate::cron::tasks::host::register_host_handlers(&mut handlers, tasks);
    }
    // The project scope is the session's auto-memory directory; a session
    // without a working directory, or with auto memory off, has none.
    let project_memory = (!spawn_cwd.as_os_str().is_empty()
        && !crate::resources::auto_memory::disabled_by_env())
    .then(|| crate::resources::auto_memory::memory_dir(agent_dir, &spawn_cwd));
    crate::memory::register_host_handlers(
        &mut handlers,
        crate::memory::personal_dir(agent_dir),
        project_memory,
    );
    crate::models::host::register_host_handlers(&mut handlers, agent_dir);
    let model_registry = rlm.model_registry.unwrap_or_else(|| {
        let auth = crate::auth::AuthStorage::create(agent_dir);
        Arc::new(crate::models::registry::ModelRegistry::create(
            auth,
            agent_dir.join("models.json"),
        ))
    });
    let rlm_usage = Arc::new(super::rlm_usage::RlmChildUsageAttributions::new(
        rlm.usage_store
            .unwrap_or_else(|| Arc::new(super::rlm_usage::SessionUsageStore(session.clone()))),
    ));
    // The daemon supplies the child-session host; an embedding without
    // one keeps the no-children behavior, whose self-rename appends the
    // session's own `session_info` name row.
    let subagent_host = rlm
        .subagent_host
        .unwrap_or_else(|| Arc::new(super::rlm_host::NoRlmChildren::new(session.clone())));
    let factory_notices = rlm.factory_notices;
    let rlm_bridge = Arc::new(RlmHostBridge::new(
        model_registry,
        subagent_host,
        rlm_usage.clone(),
        rlm.progress_note_emit,
    ));
    if !spawn_cwd.as_os_str().is_empty() {
        let _ = rlm_bridge
            .spawn_context
            .set(super::rlm_spawn_agent::SpawnContext {
                search: crate::agents::AgentSearch::for_session(&spawn_cwd, agent_dir),
            });
    }
    register_rlm_host_handlers(&mut handlers, &rlm_bridge);
    // The kernel's `rlm.harness` store calls.
    crate::refinement::store::register_host_handlers(&mut handlers);
    // The factory executor runs host-side over the same child host the
    // kernel's `rlm.spawn` uses: a kernel restart never touches a run.
    let factory_children = Arc::new(crate::factory::executor::ports::SessionChildren::new(
        Arc::clone(&rlm_bridge),
    ));
    let factory_python = Arc::new(crate::factory::executor::ports::SessionPython::default());
    let factory = Arc::new(crate::factory::executor::FactoryExecutor::new(
        crate::factory::executor::FactoryExecutorConfig {
            children: factory_children,
            python: factory_python.clone(),
            notices: factory_notices
                .unwrap_or_else(|| Arc::new(crate::factory::executor::ports::NoNoticeLane)),
            clock: Arc::new(crate::factory::executor::ports::SystemClock),
            store_dir: factory_store,
        },
    ));
    crate::factory::host::register_session_free_factory_handlers(&mut handlers);
    crate::factory::host::register_factory_executor_handlers(&mut handlers, &factory, agent_dir);
    SessionKernelWiring {
        session,
        handlers,
        runtime,
        rlm: rlm_bridge,
        rlm_usage,
        factory,
        factory_python,
    }
}

/// Bundled skills whose kernel host requests are controller-backed: the
/// skill is model-visible only when its host request is registered (the
/// registry decides, like TS `_modelVisibleSkills` reads its controllers).
const CONTROLLER_BACKED_SKILLS: [(&str, &str); 3] = [
    // skills/agent-message sends `agent_message.send`.
    ("agent-message", "agent_message.send"),
    // skills/agent-observe sends `agent_observe.list`.
    ("agent-observe", "agent_observe.list"),
    // skills/rlm-heartbeat sends `rlm_heartbeat.create`.
    ("rlm-heartbeat", "rlm_heartbeat.create"),
];

/// The model-visible skill list for a final host-handler registry: a
/// controller-backed bundled skill whose host request is not registered
/// (print/RPC builds without that wiring) drops out.
#[must_use]
pub fn model_visible_skills(skills: Vec<Skill>, handlers: &HostRequestHandlers) -> Vec<Skill> {
    skills
        .into_iter()
        .filter(|skill| {
            !CONTROLLER_BACKED_SKILLS
                .iter()
                .any(|(name, request)| skill.name == *name && handlers.get(request).is_none())
        })
        .collect()
}

/// Kernel-side Python skill modules, pre-imported at bootstrap.
#[must_use]
pub fn kernel_python_skills(skills: &[Skill]) -> Vec<KernelPythonSkill> {
    get_python_skill_runtime_info(skills)
        .into_iter()
        .map(|info| KernelPythonSkill {
            name: info.name,
            import_name: info.import_name,
            package_path: info.package_path,
            pyproject_path: info.pyproject_path,
        })
        .collect()
}

/// The variables a session's kernel gets on top of what it inherits: its
/// agent dir (an embedding host's ambient one must not leak in, #109).
pub(crate) fn kernel_env_overrides(agent_dir: &std::path::Path) -> HashMap<String, String> {
    HashMap::from([(
        "PRIME_AGENT_CODING_AGENT_DIR".to_string(),
        agent_dir.to_string_lossy().to_string(),
    )])
}

/// The settings' session environment under the kernel's own overrides: a
/// settings file cannot point the kernel at another agent dir.
pub(crate) fn kernel_base_env(
    agent_dir: &std::path::Path,
    settings_env: Vec<(String, String)>,
) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = settings_env.into_iter().collect();
    env.extend(kernel_env_overrides(agent_dir));
    env
}

/// Build the kernel provisioner for a session: host handlers for the goal/heartbeat bridge
/// plus the pre-imported skills. The session's agent dir is propagated into the kernel env
/// (`PRIME_AGENT_CODING_AGENT_DIR`): an embedding host whose ambient env differs must not
/// leak its own paths into the kernel (#109). A persistent session's artifact dir is
/// likewise propagated (`RLM_SESSION_DIR` + `RLM_HARNESS_STATE_DIR`), so kernel-side
/// harness writes land in the session-local store. The session's scratch directories ride
/// `PRIME_AGENT_SCRATCHPAD` and `PRIME_AGENT_TASKS_DIR` (see [`super::scratch`]). The artifact
/// dir is keyed by the durable session id (the session file's stem), exported as
/// `RLM_SESSION_ID` for the persistent `bash()` shells' assignment. `cwd` is the
/// SESSION's working directory.
/// `shell_path` is the session-start-resolved kernel shell: an invalid `shellPath` fails
/// `create_session`, not the kernel boot. `settings_env` is the session environment the
/// settings set (Claude Code's `env`, behind its opt-in): the kernel and every command it
/// runs get it, and the harness's own variables above win over it.
#[expect(
    clippy::too_many_arguments,
    reason = "one wiring funnel, same style as AgentSession::from_session_arc"
)]
#[must_use]
pub fn kernel_provisioner(
    session_id: String,
    handlers: HostRequestHandlers,
    python_skills: Vec<KernelPythonSkill>,
    cwd: std::path::PathBuf,
    agent_dir: &std::path::Path,
    shell_path: Option<std::path::PathBuf>,
    command_prefix: Option<String>,
    websearch_env: Vec<(String, String)>,
    session_artifact_dir: Option<std::path::PathBuf>,
    scratch: &super::scratch::SessionScratch,
    cell_timeout_ms: Option<u64>,
    on_restore: Option<crate::kernel::provisioner::RestoreCallback>,
    on_background_work_settled: Option<crate::kernel::shared::BackgroundWorkSettledCallback>,
    on_unavailable_skills: Option<crate::kernel::provisioner::UnavailableSkillsCallback>,
    on_bootstrap_result: Option<crate::kernel::provisioner::KernelBootstrapResultHandler>,
    environment: crate::kernel::shared::KernelEnvironment,
    plan_mode: crate::kernel::plan_guard::PlanMode,
    sandbox: Option<crate::os_sandbox::SessionSandbox>,
    settings_env: Vec<(String, String)>,
    ready_gate: Option<crate::kernel::provisioner::KernelReadyGate>,
    bash_edit_diff: BashEditDiffSwitch,
) -> Arc<KernelProvisioner> {
    let mut env = kernel_base_env(agent_dir, settings_env);
    env.extend(kernel_harness_env(
        agent_dir,
        session_artifact_dir.as_deref(),
    ));
    // Always set: an unsaved session blanks an inherited id (a run started inside
    // another session's kernel), so its persistent shells never join that session.
    let rlm_session_id = session_artifact_dir
        .as_deref()
        .and_then(std::path::Path::file_name)
        .map(|id| id.to_string_lossy().to_string())
        .unwrap_or_default();
    env.insert("RLM_SESSION_ID".to_string(), rlm_session_id);
    // The scratchpad the model writes temporary files to, and the tasks
    // directory the host's job table persists `bash()` output in.
    env.extend(scratch.kernel_env());
    env.extend(websearch_env);
    // The snapshots' private directories sit beside the tasks directory in
    // the session's scratch root (never the model's scratchpad).
    let bash_edit_diff =
        scratch
            .tasks
            .parent()
            .map(|root| crate::kernel::shared::BashEditDiffOptions {
                dir: root.join(BASH_EDIT_DIFF_DIR),
                explicit: bash_edit_diff.explicit,
                on_outcome: bash_edit_diff.on_outcome,
                file_history: bash_edit_diff.file_history,
            });
    Arc::new(KernelProvisioner::new(
        cwd,
        IpythonKernelProvisionerOptions {
            python: None,
            env,
            command_prefix,
            shell_path,
            session_id: Some(session_id),
            host_handlers: handlers,
            python_skills,
            // Only persistent sessions (which have an artifact dir) get
            // a revivable snapshot (TS `snapshotDir`).
            snapshot_dir: session_artifact_dir,
            // The engine-resolved default cell time limit (`None`: daemonless;
            // the runtime bootstrap and state ops never arm it).
            cell_timeout_ms,
            ready_gate,
            on_restore,
            on_background_work_settled,
            on_unavailable_skills,
            on_bootstrap_result,
            environment,
            plan_mode: Some(plan_mode),
            sandbox,
            bash_edit_diff,
        },
    ))
}

/// The scratch root's directory for the bash edit diff's snapshots.
pub(crate) const BASH_EDIT_DIFF_DIR: &str = "bash-edit-diff";

/// The session's bash edit diff choice and its telemetry seam.
#[derive(Default)]
pub struct BashEditDiffSwitch {
    /// The setting's or environment's explicit choice (`None`: the
    /// permission mode decides per command).
    pub explicit: Option<bool>,
    pub on_outcome: Option<crate::kernel::shared::BashEditDiffOutcomeCallback>,
    /// Where diffed commands' changes are checkpointed for `/rewind`.
    pub file_history: Option<crate::file_history::FileHistory>,
}

/// The harness stores the kernel's `rlm.harness` resolves (TS
/// `agent-session.ts` exports the same variables): the global store, the
/// session's local store when the session persists, and the binary a plain
/// Python process the kernel starts reaches the store through.
fn kernel_harness_env(
    agent_dir: &std::path::Path,
    session_artifact_dir: Option<&std::path::Path>,
) -> Vec<(String, String)> {
    let mut env = vec![(
        "RLM_GLOBAL_HARNESS_STATE_DIR".to_string(),
        crate::refinement::get_global_harness_state_dir(agent_dir)
            .to_string_lossy()
            .to_string(),
    )];
    if let Some(local) = crate::refinement::get_local_harness_state_dir(session_artifact_dir) {
        env.push((
            "RLM_HARNESS_STATE_DIR".to_string(),
            local.to_string_lossy().to_string(),
        ));
    }
    // A store the host process itself was pointed at (an eval harness
    // seeding `RLM_HARNESS_STATE_DIR`) reaches the kernel unchanged.
    env.retain(|(name, _)| {
        std::env::var_os(name).is_none_or(|value| value.to_string_lossy().trim().is_empty())
    });
    // The session's own artifact dir: `rlm.harness` falls back to it when no store is named.
    if let Some(dir) = session_artifact_dir {
        env.push((
            "RLM_SESSION_DIR".to_string(),
            dir.to_string_lossy().to_string(),
        ));
    }
    // Only the product binary serves the one-shot; a test harness or an
    // embedding binary does not.
    if let Ok(executable) = std::env::current_exe()
        && executable
            .file_stem()
            .is_some_and(|stem| stem == "prime-agent")
    {
        env.push((
            "PRIME_AGENT_EXECUTABLE".to_string(),
            executable.to_string_lossy().to_string(),
        ));
    }
    env
}

/// The websearch skill's kernel env, only when a websearch skill is loaded:
/// the selected provider (`PRIME_AGENT_WEBSEARCH_PROVIDER`, so the settings
/// choice stays host-side) and, per TS `_addWebsearchKeyEnv`
/// (agent-session.ts:11137-11158), the provider's stored key under its env
/// var when the ambient env does not already carry a nonblank one and the
/// stored credential is an api key that resolves non-empty. The websearch
/// skill's own `!command` key refs cannot resolve in-kernel, so the host
/// resolves them here; the caller reads the credential and runs this off the
/// async runtime, because a `!command` key can block.
#[must_use]
pub(crate) fn websearch_env(
    skills: &[Skill],
    provider: crate::settings::WebSearchProvider,
    credential: Option<crate::auth::AuthCredential>,
) -> Vec<(String, String)> {
    if !skills.iter().any(|skill| skill.name == "websearch") {
        return Vec::new();
    }
    let mut env = vec![(
        "PRIME_AGENT_WEBSEARCH_PROVIDER".to_string(),
        provider.id().to_string(),
    )];
    if std::env::var(provider.api_key_env()).is_ok_and(|value| !value.trim().is_empty()) {
        return env;
    }
    let key = match credential {
        Some(crate::auth::AuthCredential::ApiKey { key, .. }) => {
            crate::auth::resolve_config_value::resolve_config_value(&key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        }
        _ => None,
    };
    if let Some(key) = key {
        env.push((provider.api_key_env().to_string(), key));
    }
    env
}

impl IpythonKernelProvisioner for KernelProvisioner {
    fn ensure(
        &self,
        on_progress: Option<crate::tools::ipython::BootstrapProgressHandler>,
        signal: Option<crate::tools::tool_definition::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            // The tool contract uses the raw cancellation token; the kernel
            // wraps it in its own abort signal.
            let signal = signal.map(crate::kernel::cancellation::AbortSignal::from_token);
            let manager = this.ensure(on_progress, signal).await?;
            let cell_timeout_ms = this.cell_timeout_ms();
            Ok(Box::new(KernelManagerExecutor {
                manager,
                file_access: this.file_access_sink(),
                cell_timeout_ms,
            }) as Box<dyn KernelExecutor>)
        })
    }

    fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            this.kill_for_restart();
        })
    }

    fn take_restart_restore(&self) -> Option<crate::kernel::state_snapshot::RestoreResult> {
        KernelProvisioner::take_restart_restore(self)
    }

    fn log_session_id(&self) -> String {
        self.session_id_for_log().to_string()
    }

    fn release_restart_restore(&self) {
        KernelProvisioner::release_restart_restore(self);
    }

    fn take_unreported_exit(&self) -> Option<crate::kernel::shared::KernelUnexpectedExit> {
        KernelProvisioner::take_unreported_exit(self)
    }
}

/// Adapts the kernel manager to the ipython tool's executor contract.
struct KernelManagerExecutor {
    manager: crate::kernel::manager::ReplKernelManager,
    /// Told about the files each finished cell opened.
    file_access: Option<crate::kernel::shared::FileAccessSink>,
    /// The session's default cell time limit (`None`: never armed; `0`: disabled).
    cell_timeout_ms: Option<u64>,
}

impl KernelExecutor for KernelManagerExecutor {
    fn execute(
        &self,
        code: &str,
        options: KernelExecuteOptions<'_>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<crate::tools::ipython::ExecuteResult, KernelExecError>>
                + Send,
        >,
    > {
        let manager = self.manager.clone();
        let code = code.to_string();
        let signal = options.signal;
        let execution_timeout_ms = options.execution_timeout_ms;
        let on_late_sent_agent_message = options.on_late_sent_agent_message;
        let file_access = self.file_access.clone();
        let auto_background_ms = options.auto_background_ms;
        // The session decides whether cells are limited at all; the model's
        // per-call `timeout` only replaces the default limit.
        let cell_timeout_ms = self
            .cell_timeout_ms
            .filter(|ms| *ms > 0)
            .map(|default_ms| options.timeout_ms.unwrap_or(default_ms));
        Box::pin(async move {
            let result = manager
                .execute_bounded(
                    &code,
                    crate::kernel::shared::ExecuteOptions {
                        signal: signal.map(crate::kernel::cancellation::AbortSignal::from_token),
                        on_late_sent_agent_message,
                        timeout_excludes_host_requests: true,
                        cell_timeout_ms,
                        auto_background_ms,
                        ..Default::default()
                    },
                    execution_timeout_ms,
                )
                .await
                .map_err(classify_execute_error)?;
            if let Some(sink) = file_access.filter(|_| !result.file_access.is_empty()) {
                sink(&result.file_access);
            }
            Ok(convert_execute_result(result))
        })
    }
}

/// Type the manager's execute failure for the tool: a dead kernel, a kernel
/// still busy with an interrupted cell, or anything else.
fn classify_execute_error(error: anyhow::Error) -> KernelExecError {
    let error = match error.downcast::<crate::kernel::shared::KernelExitedError>() {
        Ok(exited) => return KernelExecError::KernelExited(exited),
        Err(error) => error,
    };
    if error.is::<crate::kernel::shared::KernelBusyAfterInterruptError>() {
        return KernelExecError::BusyAfterInterrupt(
            crate::tools::ipython::KernelBusyAfterInterruptError::default(),
        );
    }
    KernelExecError::Other(error)
}

/// Whether the cell time limit arms for this session. Daemonless sessions
/// keep `await bash()` unbounded by design (#3523): every over-limit cell
/// there would be a sanctioned long await with no background lane to move
/// to, so the limit arms only in daemon-backed sessions.
pub(crate) fn arm_cell_timeout_ms(daemonless: bool, settings_ms: u64) -> Option<u64> {
    if daemonless { None } else { Some(settings_ms) }
}

fn convert_status(
    status: crate::kernel::shared::ExecuteStatus,
) -> crate::tools::ipython::ExecuteStatus {
    match status {
        crate::kernel::shared::ExecuteStatus::Ok => crate::tools::ipython::ExecuteStatus::Ok,
        crate::kernel::shared::ExecuteStatus::Error => crate::tools::ipython::ExecuteStatus::Error,
        crate::kernel::shared::ExecuteStatus::Aborted => {
            crate::tools::ipython::ExecuteStatus::Aborted
        }
    }
}

fn convert_execute_result(
    result: crate::kernel::shared::ExecuteResult,
) -> crate::tools::ipython::ExecuteResult {
    crate::tools::ipython::ExecuteResult {
        status: convert_status(result.status),
        stdout: result.stdout,
        stderr: result.stderr,
        result: result.result,
        duration_ms: Some(result.duration_ms),
        background_output: result.background_output,
        error: result.error.map(|error| KernelErrorInfo {
            ename: error.ename,
            evalue: error.evalue,
            traceback: error.traceback,
        }),
        attachments: result
            .attachments
            .unwrap_or_default()
            .into_iter()
            .map(|attachment| KernelAttachment {
                mime_type: attachment.mime_type,
                data: attachment.data,
            })
            .collect(),
        diffs: result.diffs.unwrap_or_default(),
        bash_edit_diffs: result.bash_edit_diffs,
        sent_agent_messages: result.sent_agent_messages.unwrap_or_default(),
        bash_commands: result.bash_commands,
        executed_bash_commands: result.executed_bash_commands,
        // The one `fileAccess` report feeds both the changed-file reminders
        // (the provisioner's sink) and nested instruction discovery.
        accessed_paths: result.file_access.paths(),
        written_paths: result
            .file_access
            .writes
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        timed_out: result.timed_out,
        kernel_unresponsive: result.kernel_unresponsive,
        auto_backgrounded: result.auto_backgrounded,
        ended_turn: result.ended_turn,
        transcript_reads: result.transcript_reads.unwrap_or_default(),
        timed_out_after_ms: result.timed_out_after_ms,
    }
}

/// Build the ipython tool options for a wired kernel provisioner.
#[must_use]
pub fn ipython_tool_options(
    provisioner: Arc<KernelProvisioner>,
    on_late_sent_agent_message: Option<crate::tools::ipython::LateSentAgentMessageHandler>,
) -> IpythonToolOptions {
    IpythonToolOptions {
        provisioner,
        on_late_sent_agent_message,
        cell_timeout_ms: crate::tools::ipython::resolve_cell_timeout_ms(
            std::env::var(crate::tools::ipython::IPYTHON_CELL_TIMEOUT_ENV)
                .ok()
                .as_deref(),
        ),
        auto_background_ms: crate::tools::ipython::resolve_cell_auto_background_ms(
            std::env::var(crate::tools::ipython::CELL_AUTO_BACKGROUND_ENV)
                .ok()
                .as_deref(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_managers_busy_after_interrupt_failure_reaches_the_tool_typed() {
        // Untyped, the tool's busy-kernel replacement never ran: every
        // later call failed.
        let busy = classify_execute_error(anyhow::Error::new(
            crate::kernel::shared::KernelBusyAfterInterruptError,
        ));
        assert!(busy.is_busy_after_interrupt(), "{}", busy.message());
        let other = classify_execute_error(anyhow::anyhow!("Kernel has been shut down"));
        assert_eq!(
            (other.is_busy_after_interrupt(), other.message()),
            (false, "Kernel has been shut down".to_string())
        );
    }

    /// Claude Code's `env` reaches the kernel; the kernel's own agent dir
    /// still wins.
    #[test]
    fn the_settings_environment_reaches_the_kernel_under_its_own_variables() {
        let agent_dir = std::path::Path::new("/agent");
        let env = kernel_base_env(
            agent_dir,
            vec![
                ("FEATURE_FLAG".to_string(), "on".to_string()),
                (
                    "PRIME_AGENT_CODING_AGENT_DIR".to_string(),
                    "/elsewhere".to_string(),
                ),
            ],
        );
        assert_eq!(
            env,
            HashMap::from([
                ("FEATURE_FLAG".to_string(), "on".to_string()),
                (
                    "PRIME_AGENT_CODING_AGENT_DIR".to_string(),
                    "/agent".to_string()
                ),
            ])
        );
    }
    use serde_json::Value;

    use crate::cron::store::AgentCronJobStore;
    use crate::kernel::shared::{HostRequestHandlers, host_handler};

    fn cron_wiring(dir: &std::path::Path) -> KernelCronWiring {
        KernelCronWiring {
            store: Arc::new(AgentCronJobStore::new(dir.join("jobs.json"))),
            binding: None,
            mutation_hook: None,
            session_tasks: None,
        }
    }

    /// An engine build without cron wiring (print/RPC) serves no
    /// `rlm_heartbeat.*` requests: no scheduler fires the jobs they create.
    #[test]
    fn without_cron_wiring_the_rlm_heartbeat_handlers_stay_unregistered() {
        let dir = tempfile::tempdir().unwrap();
        let session = SessionManager::in_memory(dir.path());
        let wiring = wire_session_runtime(session, dir.path(), RlmWiring::default(), None, None);
        assert!(wiring.handlers.get("rlm_heartbeat.create").is_none());
        assert!(wiring.handlers.get("rlm_heartbeat.list").is_none());
        // The goal surface needs no scheduler and stays registered.
        assert!(wiring.handlers.get("goal.get").is_some());
    }

    #[test]
    fn with_cron_wiring_the_rlm_heartbeat_handlers_register() {
        let dir = tempfile::tempdir().unwrap();
        let session = SessionManager::in_memory(dir.path());
        let wiring = wire_session_runtime(
            session,
            dir.path(),
            RlmWiring::default(),
            None,
            Some(cron_wiring(dir.path())),
        );
        assert!(wiring.handlers.get("rlm_heartbeat.create").is_some());
    }

    fn skill_named(name: &str) -> crate::skills::Skill {
        use crate::skills::{SkillKind, SourceScope, create_synthetic_source_info};
        crate::skills::Skill {
            name: name.to_string(),
            description: "a skill".to_string(),
            file_path: std::path::PathBuf::from("/skills/SKILL.md"),
            base_dir: std::path::PathBuf::from("/skills"),
            source_info: create_synthetic_source_info("/skills", "user", SourceScope::User, None),
            disable_model_invocation: false,
            kind: SkillKind::Markdown,
            python: None,
            when_to_use: None,
            user_invocable: true,
            claude: None,
        }
    }

    /// A controller-backed bundled skill whose host request is not
    /// registered drops out; the registered ones and plain skills stay.
    #[test]
    fn model_visible_skills_follow_the_handler_registry() {
        let skills = vec![
            skill_named("agent-message"),
            skill_named("agent-observe"),
            skill_named("rlm-heartbeat"),
            skill_named("websearch"),
        ];
        let mut handlers = HostRequestHandlers::default();
        handlers.register(
            "agent_message.send",
            host_handler(|_payload| Box::pin(async { Ok(Value::Null) })),
        );
        let visible = model_visible_skills(skills, &handlers);
        let names: Vec<&str> = visible.iter().map(|skill| skill.name.as_str()).collect();
        assert_eq!(names, ["agent-message", "websearch"]);

        handlers.register(
            "agent_observe.list",
            host_handler(|_payload| Box::pin(async { Ok(Value::Null) })),
        );
        handlers.register(
            "rlm_heartbeat.create",
            host_handler(|_payload| Box::pin(async { Ok(Value::Null) })),
        );
        let visible = model_visible_skills(
            vec![
                skill_named("agent-message"),
                skill_named("agent-observe"),
                skill_named("rlm-heartbeat"),
            ],
            &handlers,
        );
        assert_eq!(visible.len(), 3);
    }

    #[test]
    fn cell_timeout_arms_only_in_daemon_backed_sessions() {
        // Daemonless sessions keep `await bash()` unbounded by design
        // (#3523): their over-limit cells are sanctioned long awaits.
        assert_eq!(arm_cell_timeout_ms(true, 60_000), None);
        assert_eq!(arm_cell_timeout_ms(true, 0), None);
        assert_eq!(arm_cell_timeout_ms(false, 60_000), Some(60_000));
        // A zero setting is the explicit disable: it must reach the
        // executor as an armed zero budget, not fall back to a default.
        assert_eq!(arm_cell_timeout_ms(false, 0), Some(0));
    }
}
