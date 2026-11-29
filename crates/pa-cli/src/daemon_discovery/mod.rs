//! Daemon discovery: find every product daemon in this state root and probe
//! it for identity and session count — the OS census of listening sockets
//! plus a sweep of the default socket dir (orphaned files included).
//! Everything is scoped to one [`DaemonStateRoot`]; the binary always manages
//! the daemon in its own default socket dir.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use pa_types::daemon::DaemonCommand;
use serde::{Deserialize, Serialize};

use crate::config;
use crate::daemon_client::DaemonClient;

mod format;
mod kill;
pub(crate) mod plan;
pub(crate) mod scan;
pub(crate) mod stop;

pub(crate) use format::format_daemon_list_table;
pub(crate) use stop::{run_ps, run_reap, run_shutdown_all};

#[derive(Debug, Clone)]
pub(crate) struct DiscoveredDaemonProcess {
    pub pid: u32,
    pub socket_path: PathBuf,
    pub uptime_seconds: Option<u64>,
}

/// The state root an invocation reads: the agent dir and the daemon socket
/// it points at (flag > env > default). Deliberate TS divergence: TS pins
/// the root to the shared default socket dir regardless of the pin, so an
/// isolated daemon's `shutdown` also stops the shared daemon.
#[derive(Debug, Clone)]
pub(crate) struct DaemonStateRoot {
    pub agent_dir: PathBuf,
    /// The product-default socket dir, `Some` only when the resolved
    /// socket is the product default. A root pinned elsewhere owns its
    /// socket, never the pinned socket's directory.
    pub socket_dir: Option<PathBuf>,
    pub default_socket_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum DaemonStatus {
    Current,
    Stale,
    Unreachable,
    OrphanFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PidSource {
    Listener,
    Hello,
}

/// One discovered daemon, probed; field order matches the TS JSON shape.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonInfo {
    pub socket_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid_source: Option<PidSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_count: Option<u64>,
    pub status: DaemonStatus,
    pub is_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_tracked_workers: Option<bool>,
}

/// The root this invocation reads, from the same socket resolution every
/// other mode uses (flag > env > default). The root always owns the
/// resolved socket and the agent dir; the product-default socket dir joins
/// the root only when the resolved socket IS the product default (an
/// explicit pin to the default included) — a pinned root owns its socket,
/// never the pinned socket's directory (two isolated daemons in one shared
/// directory would otherwise stop each other).
pub(crate) fn current_state_root() -> DaemonStateRoot {
    let default_socket_path = config::resolve_daemon_socket_path(None);
    let socket_dir = (default_socket_path == pa_daemon::platform::default_daemon_socket_path())
        .then_some(pa_daemon::platform::socket_dir());
    DaemonStateRoot {
        agent_dir: config::get_agent_dir(),
        socket_dir,
        default_socket_path,
    }
}

/// A socket belongs to the root when it is the resolved default path, sits
/// in the product-default socket dir (a pinned root has none), or anywhere
/// inside the agent dir (TS ownership registry not ported).
fn state_root_matches(root: &DaemonStateRoot, socket_path: &Path) -> bool {
    #[cfg(windows)]
    {
        // Windows daemons share one named pipe per machine, so there is
        // nothing to scope.
        let _ = (root, socket_path);
        true
    }
    #[cfg(not(windows))]
    {
        let legacy = pa_daemon::platform::legacy_socket_dir();
        if socket_path == root.default_socket_path
            || root.socket_dir.as_ref().is_some_and(|dir| {
                socket_path.parent() == Some(dir) || socket_path.parent() == Some(legacy.as_path())
            })
        {
            return true;
        }
        inside(socket_path.parent(), &root.agent_dir)
    }
}

#[cfg(not(windows))]
fn inside(directory: Option<&Path>, parent: &Path) -> bool {
    let Some(directory) = directory else {
        return false;
    };
    match directory.strip_prefix(parent) {
        Ok(rest) => !rest.as_os_str().is_empty() || directory == parent,
        Err(_) => false,
    }
}

/// Worker sockets: `worker-*.sock` in the given socket dir (never the
/// supervisor's own). Callers pass the actual worker directory, which need
/// not be owned by the discovery root.
pub(crate) fn is_worker_socket_path(socket_path: &Path, socket_dir: &Path) -> bool {
    if socket_path.parent() != Some(socket_dir) {
        return false;
    }
    let Some(name) = socket_path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.starts_with("worker-")
        && std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext == "sock")
}

/// Listening daemons in this state root. The census is filtered to the root
/// inside the scan: a scan from one root can never see another root's
/// daemon. Worker sockets never appear: a worker belongs to its supervisor
/// and stops through its tracked descriptors, so every consumer — discovery,
/// the shutdown actions, and the `--force` residual sweep — acts on
/// supervisors only. The worker directory is independent of the optional
/// discovery directory: an agent-dir override can contain the shared worker
/// directory even when the root is pinned elsewhere.
pub(crate) fn scan_listening_daemons(root: &DaemonStateRoot) -> Vec<DiscoveredDaemonProcess> {
    let worker_socket_dirs = socket_dirs(&pa_daemon::platform::socket_dir());
    scan::scan_all_listening_daemons(config::APP_NAME, root)
        .into_iter()
        .filter(|daemon| {
            !worker_socket_dirs
                .iter()
                .any(|dir| is_worker_socket_path(&daemon.socket_path, dir))
        })
        .collect()
}

/// True when the pid still listens on exactly this socket: a fresh scan against
/// the same root, so a re-probe sees the discovery's listener set.
pub(crate) fn is_daemon_process_listening(
    pid: u32,
    socket_path: &Path,
    root: &DaemonStateRoot,
) -> bool {
    scan_listening_daemons(root)
        .iter()
        .any(|daemon| daemon.pid == pid && daemon.socket_path == socket_path)
}

/// The current socket dir, then the legacy one a daemon of an earlier build may still sit in
/// (the same dir off unix, where there is only one).
fn socket_dirs(current: &Path) -> Vec<PathBuf> {
    let legacy = pa_daemon::platform::legacy_socket_dir();
    if legacy == current {
        vec![current.to_path_buf()]
    } else {
        vec![current.to_path_buf(), legacy]
    }
}

/// Socket files in the root's socket dir: live daemons and orphaned files
/// alike. A pinned root has no socket dir: the caller sweeps nothing but
/// its own socket file.
#[cfg(unix)]
fn scan_socket_dir(socket_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(socket_dir) else {
        return Vec::new();
    };
    let mut sockets = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if is_socket_file(&path) {
            sockets.push(path);
        }
    }
    sockets
}

/// Windows daemon endpoints are named pipes: there is no socket directory to
/// sweep, and discovery comes from tracked worker descriptors and the
/// default pipe (see [`discover_daemons_with`]; TS `scanSocketDir` returns
/// [] on win32).
#[cfg(not(unix))]
fn scan_socket_dir(_socket_dir: &Path) -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(unix)]
fn is_socket_file(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

#[derive(Debug, Clone)]
pub(crate) struct TrackedWorker {
    pub descriptor_path: PathBuf,
    pub supervisor_socket_path: PathBuf,
    pub worker_socket_path: PathBuf,
    pub pid: u32,
    pub process_start_id: Option<String>,
    pub recovery_journal_path: PathBuf,
}

/// Every tracked worker recorded in this agent dir: `daemon-workers/*/<worker>.json`
/// descriptors (`supervisor-config` has no `.json` and is skipped).
pub(crate) fn find_all_tracked_workers(agent_dir: &Path) -> Vec<TrackedWorker> {
    let root = agent_dir.join("daemon-workers");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut workers = Vec::new();
    for directory in entries.flatten() {
        if !directory.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(directory.path()) else {
            continue;
        };
        for file in files.flatten() {
            if file.file_name().to_string_lossy().ends_with(".json")
                && let Some(worker) = read_tracked_worker(&file.path())
            {
                workers.push(worker);
            }
        }
    }
    workers
}

/// Parse one descriptor file; invalid or concurrently removed descriptors
/// are not safe shutdown targets and are skipped.
fn read_tracked_worker(path: &Path) -> Option<TrackedWorker> {
    let content = std::fs::read_to_string(path).ok()?;
    let descriptor: serde_json::Value = serde_json::from_str(&content).ok()?;
    let pid = descriptor.get("pid")?.as_u64()?;
    if pid == 0 {
        return None;
    }
    let worker_id = descriptor.get("workerId")?.as_str()?;
    if worker_id.is_empty() {
        return None;
    }
    Some(TrackedWorker {
        descriptor_path: path.to_path_buf(),
        supervisor_socket_path: PathBuf::from(descriptor.get("supervisorSocketPath")?.as_str()?),
        worker_socket_path: PathBuf::from(descriptor.get("socketPath")?.as_str()?),
        pid: pid as u32,
        process_start_id: descriptor
            .get("processStartId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        recovery_journal_path: PathBuf::from(descriptor.get("recoveryJournalPath")?.as_str()?),
    })
}

#[derive(Debug, Default)]
pub(crate) struct ProbeResult {
    version: Option<String>,
    protocol_version: Option<u64>,
    schema_id: Option<String>,
    build_id: Option<String>,
    executable_path: Option<String>,
    session_count: Option<u64>,
    supervisor_pid: Option<u32>,
    supervisor_process_start_id: Option<String>,
    reachable: bool,
}

/// Probe one socket: connect (300ms), read the hello (1500ms), and ask for the
/// session count over `list` (30s when greeted, else 1500ms).
pub(crate) fn probe_daemon(socket_path: &Path) -> ProbeResult {
    let Ok(mut client) = DaemonClient::connect_probe(socket_path) else {
        return ProbeResult::default();
    };
    let mut probe = ProbeResult {
        reachable: true,
        ..ProbeResult::default()
    };
    let greeted = client.wait_for_hello(HELLO_TIMEOUT_MS).ok().map(|hello| {
        probe.version = hello
            .get("appVersion")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        probe.protocol_version = hello
            .get("protocol")
            .and_then(|protocol| protocol.get("version"))
            .and_then(serde_json::Value::as_u64);
        probe.schema_id = hello
            .get("schemaId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        if let Some(runtime) = hello.get("runtime") {
            probe.build_id = runtime
                .get("buildId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            probe.executable_path = ["launcherPath", "entrypointPath", "executablePath"]
                .iter()
                .find_map(|key| {
                    runtime
                        .get(*key)
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                });
        }
        probe.supervisor_pid = hello
            .get("supervisorPid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok());
        probe.supervisor_process_start_id = hello
            .get("supervisorProcessStartId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
    });
    let timeout_ms = if greeted.is_some() {
        LIST_TIMEOUT_MS
    } else {
        HELLO_TIMEOUT_MS
    };
    let list = DaemonCommand::List {
        id: None,
        all: None,
        cwd: None,
        session_dir: None,
        include_client_owned: None,
        include_remote_mesh: None,
        rest: serde_json::Map::default(),
    };
    if let Ok(response) = client.request_with_timeout(list, timeout_ms)
        && response.success
    {
        probe.session_count = response
            .data
            .as_ref()
            .and_then(|data| data.get("sessions"))
            .and_then(serde_json::Value::as_array)
            .map(|sessions| sessions.len() as u64);
    }
    probe
}

const HELLO_TIMEOUT_MS: u64 = 1_500;
const LIST_TIMEOUT_MS: u64 = 30_000;

/// Reachable daemons are `current` only when the protocol, schema, and
/// app version all match this build.
fn classify_reachable(probe: &ProbeResult) -> DaemonStatus {
    if probe.protocol_version == Some(pa_types::daemon::DAEMON_PROTOCOL_VERSION)
        && probe.schema_id.as_deref() == Some(pa_types::daemon::DAEMON_SCHEMA_ID)
        && probe.version.as_deref() == Some(config::version())
    {
        DaemonStatus::Current
    } else {
        DaemonStatus::Stale
    }
}

/// The hello's supervisor pid, but only when it is alive and its process
/// identity still matches (the start-id gate defeats pid reuse).
pub(crate) fn verify_hello_supervisor_pid(
    pid: Option<u32>,
    expected_process_start_id: Option<&str>,
) -> Option<u32> {
    let pid = pid?;
    if pid == 0 {
        return None;
    }
    match pa_types::platform::process::is_process_alive(pid) {
        Ok(true) => {}
        // EPERM-equivalent: the process exists but is not ours to signal.
        Ok(false) | Err(_) => return None,
    }
    if let Some(expected) = expected_process_start_id
        && pa_types::platform::process::process_start_id(pid).as_deref() != Some(expected)
    {
        return None;
    }
    Some(pid)
}

/// Discover every daemon in this state root and probe each. The root is
/// explicit (the CLI passes the env-resolved root; tests pass fixture dirs).
pub(crate) fn discover_daemons(root: &DaemonStateRoot) -> Vec<DaemonInfo> {
    discover_daemons_with(root, cfg!(windows))
}

/// [`discover_daemons`] with the endpoint model explicit. With
/// `named_pipes` (Windows) there is no listener census and no socket dir to
/// sweep, so the fixed daemon pipe is always probed: an idle daemon with no
/// tracked workers is otherwise invisible and `shutdown` would report
/// success without stopping it. A pipe exists only while its server holds
/// it, so an unanswered one with no listener or tracked worker is simply
/// absent - there is no orphan file to report or remove.
fn discover_daemons_with(root: &DaemonStateRoot, named_pipes: bool) -> Vec<DaemonInfo> {
    // The census itself excludes worker sockets (see [`scan_listening_daemons`]).
    let process_by_socket: std::collections::HashMap<PathBuf, DiscoveredDaemonProcess> =
        scan_listening_daemons(root)
            .into_iter()
            .map(|daemon| (daemon.socket_path.clone(), daemon))
            .collect();
    let tracked = find_all_tracked_workers(&root.agent_dir);
    let worker_sockets: BTreeSet<PathBuf> = tracked
        .iter()
        .map(|worker| worker.supervisor_socket_path.clone())
        .collect();
    // The product-default socket dir's orphan sweep (worker socket files
    // belong to their supervisors); a pinned root has no dir to sweep and
    // considers only its own socket file, so a dead pinned daemon's stale
    // file is still found and removable.
    #[cfg(unix)]
    let pinned_socket_file = is_socket_file(&root.default_socket_path);
    #[cfg(not(unix))]
    let pinned_socket_file = false;
    let orphan_files: Vec<PathBuf> = root
        .socket_dir
        .as_deref()
        .map(|current| {
            socket_dirs(current)
                .iter()
                .flat_map(|dir| {
                    scan_socket_dir(dir)
                        .into_iter()
                        .filter(|path| !is_worker_socket_path(path, dir))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut sockets: BTreeSet<PathBuf> = process_by_socket
        .keys()
        .cloned()
        .chain(orphan_files)
        .chain(worker_sockets.iter().cloned())
        .chain(named_pipes.then(|| root.default_socket_path.clone()))
        .chain(pinned_socket_file.then(|| root.default_socket_path.clone()))
        .collect();
    sockets.retain(|path| state_root_matches(root, path));

    let mut infos: Vec<DaemonInfo> = sockets
        .into_iter()
        .filter_map(|socket_path| {
            let proc = process_by_socket.get(&socket_path);
            let probe = probe_daemon(&socket_path);
            let pid = proc.map(|daemon| daemon.pid).or_else(|| {
                verify_hello_supervisor_pid(
                    probe.supervisor_pid,
                    probe.supervisor_process_start_id.as_deref(),
                )
            });
            let has_tracked_workers = worker_sockets.contains(&socket_path);
            let status = if probe.reachable {
                classify_reachable(&probe)
            } else if proc.is_some() || has_tracked_workers {
                DaemonStatus::Unreachable
            } else if named_pipes {
                return None;
            } else {
                DaemonStatus::OrphanFile
            };
            Some(DaemonInfo {
                pid_source: pid.map(|_| {
                    if proc.is_some() {
                        PidSource::Listener
                    } else {
                        PidSource::Hello
                    }
                }),
                is_default: socket_path == root.default_socket_path,
                socket_path,
                pid,
                uptime_seconds: proc.and_then(|daemon| daemon.uptime_seconds),
                version: probe.version,
                protocol_version: probe.protocol_version,
                schema_id: probe.schema_id,
                build_id: probe.build_id,
                executable_path: probe.executable_path,
                session_count: probe.session_count,
                status,
                has_tracked_workers: has_tracked_workers.then_some(true),
            })
        })
        .collect();
    sort_daemons(&mut infos);
    infos
}

/// Default first, then by status severity, then by socket path.
pub(crate) fn sort_daemons(infos: &mut [DaemonInfo]) {
    infos.sort_by(|left, right| {
        right
            .is_default
            .cmp(&left.is_default)
            .then(left.status.cmp(&right.status))
            .then(left.socket_path.cmp(&right.socket_path))
    });
}

/// The quiet-period decision for the shutdown residual sweep: a sweep
/// completes once no listener has been seen for a full quiet period.
pub(crate) fn evaluate_shutdown_quiet_period(now_ms: u128, quiet_since_ms: Option<u128>) -> bool {
    quiet_since_ms
        .is_some_and(|quiet_since| now_ms.saturating_sub(quiet_since) >= SHUTDOWN_QUIET_PERIOD_MS)
}

/// How long the residual sweep must see no listener before it succeeds.
const SHUTDOWN_QUIET_PERIOD_MS: u128 = 1_000;
