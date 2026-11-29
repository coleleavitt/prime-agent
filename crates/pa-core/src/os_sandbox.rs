//! The session's OS sandbox (the `sandbox` setting, `--sandbox <mode>`): which policy applies,
//! what the model and the user are told about it, and the confined spawns (the Python kernel and
//! the `!` user-bash lane). Plan mode tightens it to `read-only` while it is on
//! ([`SessionSandbox::for_plan_mode`]). The enforcement itself is `pa-os-sandbox`'s.
//!
//! Resolution: the global `sandbox` block is the user's choice; a project file may only tighten
//! it (a stricter `mode`, a stricter `network`, more `deniedHosts`) and never adds writable roots
//! or allowed hosts; the CLI flag replaces the mode for one run (`--sandbox off` included).
//!
//! Network: `true` (everything), `false` (unix sockets and pipes only), or `"allowlist"`: TCP to
//! a host-filtering proxy on loopback only, which reaches `allowedHosts` and asks the user about
//! the rest ([`network`]). An enabled sandbox this machine cannot
//! enforce is reported as unavailable and refuses to spawn: nothing runs unconfined while the
//! user asked for confinement.

mod network;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use network::HostNetwork;
use network::NetworkChoice;
pub use pa_os_sandbox::SandboxMode;
use pa_os_sandbox::{
    Assessment,
    Confinement,
    NetworkAccess,
    SandboxError,
    SandboxPaths,
    SandboxPolicy,
};

use crate::settings::{SandboxSettings, SettingsManager};

/// A session's enabled sandbox: the policy and what this machine can enforce of it.
#[derive(Debug, Clone)]
pub struct SessionSandbox {
    policy: SandboxPolicy,
    support: Result<Assessment, SandboxError>,
    /// Directories writable on top of the policy's scratch: plan mode's user cache directory.
    extra_scratch: Vec<PathBuf>,
    /// The `allowlist` network (the policy's network is then `Proxy`, its port filled in when
    /// the proxy starts); shared by every clone.
    hosts: Option<Arc<HostNetwork>>,
}

/// The configured mode of one scope: unset is `off`, an unrecognized value fails closed.
fn scope_mode(scope: Option<&SandboxSettings>) -> SandboxMode {
    scope
        .and_then(|sandbox| sandbox.mode.as_deref())
        .map_or(SandboxMode::Off, |mode| {
            SandboxMode::from_wire(mode).unwrap_or(SandboxMode::ReadOnly)
        })
}

/// A configured writable root: `~/` expands to the home directory, a relative path resolves
/// against `cwd`.
fn expand_root(root: &str, cwd: &Path) -> Option<PathBuf> {
    let root = root.trim();
    if root.is_empty() {
        return None;
    }
    if root == "~" {
        return pa_types::platform::home_dir();
    }
    if let Some(rest) = root.strip_prefix("~/") {
        return pa_types::platform::home_dir().map(|home| home.join(rest));
    }
    Some(cwd.join(root))
}

impl SessionSandbox {
    /// The session's sandbox, or `None` when the effective mode is `off`.
    #[must_use]
    pub fn resolve(
        settings: &SettingsManager,
        cli_mode: Option<SandboxMode>,
        cwd: &Path,
    ) -> Option<Self> {
        let global = settings.global_settings().sandbox.as_ref();
        let project = settings.project_settings().sandbox.as_ref();
        let mode = cli_mode.unwrap_or_else(|| scope_mode(global).stricter(scope_mode(project)));
        let confinement = mode.confinement()?;
        let hosts = match NetworkChoice::resolve(global, project) {
            NetworkChoice::Allowlist => {
                let list =
                    |scope: Option<&SandboxSettings>,
                     pick: fn(&SandboxSettings) -> Option<&Vec<String>>| {
                        scope.and_then(pick).cloned().unwrap_or_default()
                    };
                let allowed = list(global, |scope| scope.allowed_hosts.as_ref());
                let mut denied = list(global, |scope| scope.denied_hosts.as_ref());
                denied.extend(list(project, |scope| scope.denied_hosts.as_ref()));
                Some(Arc::new(HostNetwork::new(allowed, denied)))
            }
            NetworkChoice::Allowed | NetworkChoice::Denied => None,
        };
        let network = match NetworkChoice::resolve(global, project) {
            NetworkChoice::Allowed => NetworkAccess::Allowed,
            NetworkChoice::Denied => NetworkAccess::Denied,
            // The port is the proxy's, known once it starts (`prepare`).
            NetworkChoice::Allowlist => NetworkAccess::Proxy { port: 0 },
        };
        let mut writable_roots: Vec<PathBuf> = global
            .and_then(|sandbox| sandbox.writable_roots.as_deref())
            .unwrap_or_default()
            .iter()
            .filter_map(|root| expand_root(root, cwd))
            .collect();
        // `/tmp` is writable under `workspace-write` like the Codex CLI's default (`$TMPDIR`
        // is part of every mode's scratch).
        writable_roots.push(PathBuf::from("/tmp"));
        let policy = SandboxPolicy {
            confinement,
            network,
            writable_roots,
        };
        let support = pa_os_sandbox::assess(&policy);
        Some(Self {
            policy,
            support,
            extra_scratch: Vec::new(),
            hosts,
        })
    }

    /// The `allowlist` network, when the session has one.
    #[must_use]
    pub fn host_network(&self) -> Option<&Arc<HostNetwork>> {
        self.hosts.as_ref()
    }

    /// Ask `session_id`'s user about hosts off the allow list (a no-op without an `allowlist`
    /// network). Every clone of this sandbox shares the answer.
    pub fn attach_session(&self, session_id: &str) {
        if let Some(hosts) = &self.hosts {
            hosts.attach_session(session_id);
        }
    }

    /// The sandbox plan mode runs under: `configured` tightened to `read-only`, keeping its
    /// network rule; with no configured sandbox, `read-only` with network allowed, since plan
    /// mode never blocked the network. The user cache directory stays writable (tools fill it
    /// during a dry run, and plan mode's messages promise temp and cache writes), except under
    /// a configured `read-only` sandbox, which plan mode never loosens: it is used unchanged.
    #[must_use]
    pub fn for_plan_mode(configured: Option<&SessionSandbox>) -> SessionSandbox {
        let assess = pa_os_sandbox::assess;
        let policy = match configured {
            Some(configured) if configured.policy.confinement == Confinement::ReadOnly => {
                return SessionSandbox {
                    support: assess(&configured.policy),
                    ..configured.clone()
                };
            }
            Some(configured) => SandboxPolicy {
                confinement: Confinement::ReadOnly,
                ..configured.policy.clone()
            },
            None => SandboxPolicy {
                confinement: Confinement::ReadOnly,
                network: NetworkAccess::Allowed,
                writable_roots: Vec::new(),
            },
        };
        let support = assess(&policy);
        SessionSandbox {
            policy,
            support,
            extra_scratch: user_cache_dir().into_iter().collect(),
            hosts: configured.and_then(|configured| configured.hosts.clone()),
        }
    }

    /// Whether granting `scratch` as writable would make `workspace` writable under a
    /// `read-only` sandbox: `scratch` is the workspace or one of its ancestors (compared
    /// canonically; a path that does not exist exposes nothing).
    #[must_use]
    pub fn exposes_workspace(&self, scratch: &Path, workspace: &Path) -> bool {
        if self.policy.confinement != Confinement::ReadOnly {
            return false;
        }
        match (scratch.canonicalize(), workspace.canonicalize()) {
            (Ok(scratch), Ok(workspace)) => workspace.starts_with(scratch),
            (Err(_), _) | (_, Err(_)) => false,
        }
    }

    /// The same sandbox with `root` writable too (the session's auto-memory
    /// directory: the model writes its memory files there). A `read-only`
    /// sandbox stays as it is: it never grows a writable root.
    #[must_use]
    pub fn with_writable_root(mut self, root: PathBuf) -> Self {
        if self.policy.confinement == Confinement::ReadOnly
            || self.policy.writable_roots.contains(&root)
        {
            return self;
        }
        self.policy.writable_roots.push(root);
        self.support = pa_os_sandbox::assess(&self.policy);
        self
    }

    /// Whether `other` enforces the same policy (a spawn under either is confined alike).
    #[must_use]
    pub fn same_policy(&self, other: &SessionSandbox) -> bool {
        let same_hosts = match (&self.hosts, &other.hosts) {
            (Some(mine), Some(theirs)) => mine.same_lists(theirs),
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        };
        self.policy == other.policy && self.extra_scratch == other.extra_scratch && same_hosts
    }

    /// Why this machine cannot enforce the sandbox, or `None` when it can (perhaps degraded).
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<String> {
        self.support.as_ref().err().map(ToString::to_string)
    }

    /// The enforced mode (never [`SandboxMode::Off`]).
    #[must_use]
    pub fn mode(&self) -> SandboxMode {
        self.policy.confinement.mode()
    }

    /// The adoption-telemetry category of an optional sandbox (`off` when none).
    #[must_use]
    pub fn telemetry_mode(sandbox: Option<&SessionSandbox>) -> &'static str {
        sandbox
            .map_or(SandboxMode::Off, SessionSandbox::mode)
            .telemetry_name()
    }

    /// The short status the TUI tray shows after `sandbox `: the mode, `+net` when network is
    /// allowed, and `(degraded)` / `(unavailable)` when this machine cannot enforce all of it.
    #[must_use]
    pub fn status_label(&self) -> String {
        let mut label = self.mode().wire_name().to_string();
        match self.policy.network {
            NetworkAccess::Allowed => label.push_str("+net"),
            NetworkAccess::Proxy { .. } => label.push_str("+hosts"),
            NetworkAccess::Denied => {}
        }
        match &self.support {
            Ok(assessment) if assessment.is_degraded() => label.push_str(" (degraded)"),
            Ok(_) => {}
            Err(_) => label.push_str(" (unavailable)"),
        }
        label
    }

    /// The one system-prompt line telling the model what the sandbox refuses.
    #[must_use]
    pub fn prompt_line(&self) -> String {
        let mode = self.mode().wire_name();
        let assessment = match &self.support {
            Ok(assessment) => assessment,
            Err(error) => {
                return format!(
                    "OS sandbox: `{mode}` was requested but cannot be enforced here ({error}), so \
                     the Python kernel will not start until the user turns it off (`--sandbox off` \
                     or the `sandbox.mode` setting)."
                );
            }
        };
        let writes = match self.policy.confinement {
            Confinement::WorkspaceWrite => {
                "the kernel and every command it runs can write only inside the working \
                 directory, the temp directories and the configured writable roots"
            }
            Confinement::ReadOnly => {
                "the kernel and every command it runs cannot write files outside the temp \
                 directory and the session's own state"
            }
        };
        let network = match self.policy.network {
            NetworkAccess::Allowed => "Network access is allowed.",
            NetworkAccess::Denied => {
                "Network access is blocked (only pipes and unix sockets work)."
            }
            NetworkAccess::Proxy { .. } => {
                "Network access goes through a host allow list: commands reach the network only \
                 through the proxy already set in HTTP_PROXY, HTTPS_PROXY and ALL_PROXY; a host \
                 off the list is refused (HTTP 403 with an `x-proxy-error` header) unless the \
                 user approves it, and direct connections fail."
            }
        };
        let mut line = format!(
            "OS sandbox: `{mode}` ({}): {writes}; other writes fail with a permission error \
             (EACCES). {network}",
            assessment.mechanism
        );
        if assessment.is_degraded() {
            line.push_str(" Not enforced on this machine: ");
            line.push_str(&assessment.gaps.join("; "));
            line.push('.');
        }
        line
    }

    /// A `Command` running `program` confined to this sandbox, with `workspace` writable under
    /// `workspace-write` and `scratch` (the process's own temp and state directories) writable in
    /// every mode.
    ///
    /// # Errors
    ///
    /// The sandbox is unavailable on this machine, or its rules cannot be built.
    pub fn command(
        &self,
        program: impl AsRef<OsStr>,
        workspace: &Path,
        scratch: Vec<PathBuf>,
    ) -> Result<std::process::Command, SandboxError> {
        Ok(self.prepare(workspace, scratch)?.command(program))
    }

    /// This sandbox prepared for `workspace` and `scratch`, for any number of
    /// spawns: the kernel and the `bash()` commands the host runs for it share
    /// one restriction.
    ///
    /// Under `read-only` a scratch directory that contains the workspace (a checkout inside
    /// `$TMPDIR`) is not granted: Landlock cannot deny a path beneath a directory it allows,
    /// so granting it would make the workspace writable. The process loses that scratch
    /// instead (see [`Self::exposes_workspace`] for choosing a private one).
    ///
    /// # Errors
    ///
    /// The sandbox is unavailable on this machine, or its rules cannot be built.
    pub fn prepare(
        &self,
        workspace: &Path,
        scratch: Vec<PathBuf>,
    ) -> Result<pa_os_sandbox::PreparedSandbox, SandboxError> {
        if let Err(error) = &self.support {
            return Err(error.clone());
        }
        let mut scratch = scratch;
        for dir in &self.extra_scratch {
            // The sandbox only grants directories that exist when it is built.
            let _ = std::fs::create_dir_all(dir);
            scratch.push(dir.clone());
        }
        if self.policy.confinement == Confinement::ReadOnly {
            scratch.retain(|dir| {
                let exposes = self.exposes_workspace(dir, workspace);
                if exposes {
                    tracing::warn!(
                        target: "pa_core::kernel",
                        scratch = %dir.display(),
                        workspace = %workspace.display(),
                        "read-only sandbox: not granting a scratch directory that contains the workspace"
                    );
                }
                !exposes
            });
        }
        let paths = SandboxPaths {
            workspace: workspace.to_path_buf(),
            scratch,
        };
        let Some(hosts) = &self.hosts else {
            return pa_os_sandbox::prepare(&self.policy, &paths);
        };
        let proxy = hosts.proxy().map_err(|error| SandboxError::Setup {
            context: "network proxy",
            message: error.to_string(),
        })?;
        let policy = SandboxPolicy {
            network: NetworkAccess::Proxy { port: proxy.port() },
            ..self.policy.clone()
        };
        pa_os_sandbox::prepare(&policy, &paths)
    }
}

/// The user cache directory tools like `uv` and `pip` write: an absolute `XDG_CACHE_HOME`, else
/// `~/Library/Caches` on macOS and `~/.cache` elsewhere.
fn user_cache_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
    {
        return Some(xdg);
    }
    let home = pa_types::platform::home_dir()?;
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Caches")
    } else {
        home.join(".cache")
    })
}

/// The temp directory a child sees: its `TMPDIR` when set, else the host's.
#[must_use]
pub fn temp_dir_for(env_tmpdir: Option<&str>) -> PathBuf {
    env_tmpdir
        .filter(|dir| !dir.is_empty())
        .map_or_else(std::env::temp_dir, PathBuf::from)
}
