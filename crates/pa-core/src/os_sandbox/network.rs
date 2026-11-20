//! The sandbox's network setting (`sandbox.network`, `allowedHosts`, `deniedHosts`) and the
//! `allowlist` mode's host proxy: started on the first confined spawn, shared by every clone of
//! the session's sandbox (plan mode's included), and asking the user about an unlisted host on
//! the session's confirmation surface (yes: this connection; remember: the host for the session).
//!
//! An approval is never written to a settings file: a project scope may only tighten the sandbox,
//! so remembering a host for the project would let a project file widen the network. The user
//! adds a host for good to the global `sandbox.allowedHosts`.

use std::sync::{Arc, Mutex, PoisonError};

use pa_os_sandbox::proxy::{
    Approval,
    ApprovalRequest,
    Approver,
    HostPolicy,
    NetProxy,
    ProxyProtocol,
};

use crate::settings::{SandboxNetworkSetting, SandboxSettings};

/// The network mode a scope asks for, strictest last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NetworkChoice {
    Allowed,
    Allowlist,
    Denied,
}

impl NetworkChoice {
    /// The mode `scope` sets: `None` when it says nothing. An unrecognized mode name fails
    /// closed to [`NetworkChoice::Denied`].
    pub(crate) fn of_scope(scope: Option<&SandboxSettings>) -> Option<Self> {
        let scope = scope?;
        match &scope.network {
            Some(SandboxNetworkSetting::Enabled(true)) => Some(Self::Allowed),
            Some(SandboxNetworkSetting::Enabled(false)) => Some(Self::Denied),
            Some(SandboxNetworkSetting::Mode(mode)) => Some(match mode.as_str() {
                "allowed" => Self::Allowed,
                "allowlist" => Self::Allowlist,
                _ => Self::Denied,
            }),
            None => scope.allowed_hosts.as_ref().map(|_| Self::Allowlist),
        }
    }

    /// The session's mode: the global scope's (default `Denied`), tightened by the project's.
    pub(crate) fn resolve(
        global: Option<&SandboxSettings>,
        project: Option<&SandboxSettings>,
    ) -> Self {
        let user = Self::of_scope(global).unwrap_or(Self::Denied);
        Self::of_scope(project).map_or(user, |project| user.max(project))
    }
}

/// The `allowlist` network of one session: its host lists and, once started, its proxy.
pub struct HostNetwork {
    allowed: Vec<String>,
    denied: Vec<String>,
    policy: HostPolicy,
    /// The session whose confirmation surface approves unlisted hosts (`None`: they are
    /// refused, e.g. the bash host sidecar or before the session id is known).
    session_id: Arc<Mutex<Option<String>>>,
    proxy: Mutex<Option<Arc<NetProxy>>>,
}

impl std::fmt::Debug for HostNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostNetwork")
            .field("allowed", &self.allowed)
            .field("denied", &self.denied)
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl HostNetwork {
    /// The host network of these lists; a pattern that does not parse is logged and left out.
    #[must_use]
    pub fn new(allowed: Vec<String>, denied: Vec<String>) -> Self {
        let (policy, errors) = HostPolicy::from_lists(&allowed, &denied);
        for error in errors {
            tracing::warn!(target: "pa_core::kernel", %error, "sandbox host list: entry ignored");
        }
        Self {
            allowed,
            denied,
            policy,
            session_id: Arc::default(),
            proxy: Mutex::default(),
        }
    }

    /// The configured allow list, as written.
    #[must_use]
    pub fn allowed(&self) -> &[String] {
        &self.allowed
    }

    /// The configured deny list, as written.
    #[must_use]
    pub fn denied(&self) -> &[String] {
        &self.denied
    }

    /// Whether `other` has the same lists.
    #[must_use]
    pub fn same_lists(&self, other: &HostNetwork) -> bool {
        self.allowed == other.allowed && self.denied == other.denied
    }

    /// Ask `session_id`'s user about unlisted hosts from now on.
    pub fn attach_session(&self, session_id: &str) {
        *lock(&self.session_id) = Some(session_id.to_string());
    }

    /// The running proxy, started on first use.
    ///
    /// # Errors
    ///
    /// The proxy's listener cannot be bound.
    pub fn proxy(&self) -> std::io::Result<Arc<NetProxy>> {
        let mut proxy = lock(&self.proxy);
        if let Some(proxy) = proxy.as_ref() {
            return Ok(Arc::clone(proxy));
        }
        let started = Arc::new(NetProxy::start(self.policy.clone(), Some(self.approver()))?);
        tracing::info!(
            target: "pa_core::kernel",
            address = %started.address(),
            allowed = self.allowed.len(),
            denied = self.denied.len(),
            "sandbox network proxy started"
        );
        *proxy = Some(Arc::clone(&started));
        Ok(started)
    }

    /// The approver the proxy calls (on its own thread) for an unlisted host: the session's
    /// confirmation surface, driven on the runtime that started the proxy.
    fn approver(&self) -> Approver {
        let session_id = Arc::clone(&self.session_id);
        let runtime = tokio::runtime::Handle::try_current().ok();
        Arc::new(move |request: &ApprovalRequest| {
            let Some(session_id) = lock(&session_id).clone() else {
                return Approval::Deny("no session can ask the user".to_string());
            };
            let Some(runtime) = &runtime else {
                return Approval::Deny("no session can ask the user".to_string());
            };
            let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(ask_user(&session_id, request))
            }));
            let approval = asked.unwrap_or_else(|_| {
                Approval::Deny("the session stopped while asking the user".to_string())
            });
            tracing::info!(
                target: "pa_core::kernel",
                host = %request.host,
                port = request.port,
                ?approval,
                "sandbox network: unlisted host"
            );
            approval
        })
    }
}

/// The question for one unlisted host, on the confirmation surface.
async fn ask_user(session_id: &str, request: &ApprovalRequest) -> Approval {
    use crate::features::{CONFIRMATION_TIMEOUT, ConfirmationAnswer, confirm_offering};
    let host = &request.host;
    let via = match request.protocol {
        ProxyProtocol::HttpConnect => "HTTPS/CONNECT",
        ProxyProtocol::Http => "HTTP",
        ProxyProtocol::Socks5 => "SOCKS5",
    };
    let action = format!(
        "Network access from the sandbox: {host} port {} ({via})",
        request.port
    );
    let reason = format!(
        "`{host}` is not on the sandbox's allowed hosts (`sandbox.allowedHosts`); Yes allows \
         this connection only"
    );
    let remember = format!("network host `{host}` in this session");
    match confirm_offering(
        session_id,
        &action,
        &reason,
        Some(&remember),
        CONFIRMATION_TIMEOUT,
    )
    .await
    {
        ConfirmationAnswer::Allowed => Approval::Once,
        ConfirmationAnswer::AllowedAlways => Approval::Session,
        ConfirmationAnswer::Denied => Approval::Deny("the user refused it".to_string()),
        ConfirmationAnswer::Unavailable => {
            Approval::Deny("it needs the user's approval, and no client can ask for it".to_string())
        }
        ConfirmationAnswer::TimedOut(after) => Approval::Deny(format!(
            "the user did not answer within {}s",
            after.as_secs()
        )),
        ConfirmationAnswer::Refused(reason) => Approval::Deny(reason),
    }
}
