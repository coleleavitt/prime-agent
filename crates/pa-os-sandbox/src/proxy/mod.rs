//! The host-filtering network proxy behind [`crate::NetworkAccess::Proxy`]
//! (Codex's `network-proxy`, reduced to its host policy).
//!
//! One listener on `127.0.0.1` (a kernel-assigned port) speaks both
//! protocols, told apart by the first byte: SOCKS5 (`0x05`, `CONNECT` only,
//! no authentication) and HTTP (`CONNECT host:port` tunnels and
//! absolute-form `http://` requests). Each target host is checked against
//! the [`HostPolicy`]: a deny match is refused (`403`, `x-proxy-error:
//! blocked-by-denylist`), an allow match connects, and an unlisted host goes
//! to the [`Approver`] (the user) when there is one, else is refused
//! (`blocked-by-allowlist`). Hosts approved for the session are remembered
//! here; concurrent connections to a host share one pending question.
//!
//! A host allowed by a wildcard pattern must resolve to public addresses
//! only (Codex's local-network protection): a name under an allowed domain
//! pointing at the local network is refused. The connection uses the
//! addresses checked, so a second lookup cannot swap them. Loopback and
//! private targets are reachable only when listed or approved exactly.
//!
//! No TLS interception: HTTPS stays end to end, and the policy sees the
//! `CONNECT` host only. Blocking I/O on plain threads (one per client
//! connection, one more per relayed direction): the proxy runs inside the
//! session worker, which needs no async runtime for it, and the crate
//! takes no new dependency.

mod hosts;
mod http;
mod socks5;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

pub use hosts::{HostPattern, HostPolicy, HostVerdict, is_local_address, normalize_host};

/// The program a proxied command is started through, so the proxy
/// variables reach it even when the caller clears the environment: the
/// `env` utility execs the real program with them set.
pub const ENV_PROGRAM: &str = "/usr/bin/env";

/// How long a client may take to send its request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one upstream connect may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// The variables a command behind the proxy at `port` gets (Codex's
/// `apply_proxy_env_overrides`): HTTP clients take the HTTP proxy, SOCKS
/// clients (`ALL_PROXY`) the same port as `socks5h` (names resolve at the
/// proxy), and `NO_PROXY` is empty so loopback and private targets go
/// through the policy too.
#[must_use]
pub fn child_env(port: u16) -> Vec<(&'static str, String)> {
    let http = format!("http://127.0.0.1:{port}");
    let socks = format!("socks5h://127.0.0.1:{port}");
    let mut env: Vec<(&'static str, String)> = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "http_proxy",
        "https_proxy",
        "WS_PROXY",
        "WSS_PROXY",
        "ws_proxy",
        "wss_proxy",
        "npm_config_proxy",
        "npm_config_https_proxy",
        "YARN_HTTP_PROXY",
        "YARN_HTTPS_PROXY",
        "PIP_PROXY",
    ]
    .into_iter()
    .map(|key| (key, http.clone()))
    .collect();
    env.extend(["ALL_PROXY", "all_proxy"].map(|key| (key, socks.clone())));
    env.extend(["NO_PROXY", "no_proxy"].map(|key| (key, String::new())));
    // Node's built-in HTTP clients honor the variables only with this set.
    env.push(("NODE_USE_ENV_PROXY", "1".to_string()));
    env.push(("PRIME_AGENT_NETWORK_PROXY", "1".to_string()));
    env
}

/// The protocol a client asked through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyProtocol {
    /// An HTTP `CONNECT` tunnel (HTTPS, secure web sockets, git over
    /// HTTPS).
    HttpConnect,
    /// A plain `http://` request.
    Http,
    /// A SOCKS5 `CONNECT`.
    Socks5,
}

/// One question for the user: may a sandboxed command reach `host`?
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// Normalized (lowercase, no brackets).
    pub host: String,
    pub port: u16,
    pub protocol: ProxyProtocol,
}

/// The user's answer to an [`ApprovalRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    /// This connection (and the ones that waited on the same question).
    Once,
    /// Every connection to the host for the proxy's lifetime (the session).
    Session,
    /// Refused, with the reason the client is told.
    Deny(String),
}

/// Asks the user about an unlisted host. Called on a proxy thread, which
/// blocks until it returns.
pub type Approver = Arc<dyn Fn(&ApprovalRequest) -> Approval + Send + Sync>;

/// Why a connection was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Blocked {
    /// A deny pattern matched.
    Denylist,
    /// Not allowed, and nobody approved it (the reason says how it ended).
    Allowlist(String),
    /// Allowed by name, refused for where it resolves (or does not).
    Policy(String),
}

impl Blocked {
    /// The `x-proxy-error` value (Codex's names).
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Blocked::Denylist => "blocked-by-denylist",
            Blocked::Allowlist(_) => "blocked-by-allowlist",
            Blocked::Policy(_) => "blocked-by-policy",
        }
    }

    /// What the client reads.
    pub(crate) fn message(&self, host: &str) -> String {
        match self {
            Blocked::Denylist => format!(
                "prime-agent sandbox: network access to {host} is denied (sandbox.deniedHosts)"
            ),
            Blocked::Allowlist(reason) => format!(
                "prime-agent sandbox: {host} is not on the allowed hosts (sandbox.allowedHosts): \
                 {reason}"
            ),
            Blocked::Policy(reason) => format!("prime-agent sandbox: {host}: {reason}"),
        }
    }
}

/// One pending question, shared by the connections that wait on it.
#[derive(Default)]
struct PendingAsk {
    answer: Mutex<Option<Approval>>,
    answered: Condvar,
}

/// The state every connection thread shares.
struct Shared {
    policy: HostPolicy,
    approver: Option<Approver>,
    session_hosts: Mutex<HashSet<String>>,
    pending: Mutex<HashMap<String, Arc<PendingAsk>>>,
    stopped: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// Whether `host` may be reached: `Ok(public_only)` (a wildcard allow
    /// must resolve to public addresses), else why not.
    fn admit(&self, host: &str, port: u16, protocol: ProxyProtocol) -> Result<bool, Blocked> {
        match self.policy.verdict(host) {
            HostVerdict::Denied => return Err(Blocked::Denylist),
            HostVerdict::Allowed { exact } => return Ok(!exact),
            HostVerdict::Unlisted => {}
        }
        if lock(&self.session_hosts).contains(host) {
            return Ok(false);
        }
        let Some(approver) = &self.approver else {
            return Err(Blocked::Allowlist(
                "no one can approve it from here".to_string(),
            ));
        };
        let (ask, asking) = {
            let mut pending = lock(&self.pending);
            if let Some(ask) = pending.get(host) {
                (Arc::clone(ask), false)
            } else {
                let ask = Arc::new(PendingAsk::default());
                pending.insert(host.to_string(), Arc::clone(&ask));
                (ask, true)
            }
        };
        let answer = if asking {
            let answer = approver(&ApprovalRequest {
                host: host.to_string(),
                port,
                protocol,
            });
            if answer == Approval::Session {
                lock(&self.session_hosts).insert(host.to_string());
            }
            *lock(&ask.answer) = Some(answer.clone());
            lock(&self.pending).remove(host);
            ask.answered.notify_all();
            answer
        } else {
            let mut answer = lock(&ask.answer);
            while answer.is_none() {
                answer = ask
                    .answered
                    .wait(answer)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            answer.clone().unwrap_or(Approval::Deny(String::new()))
        };
        match answer {
            Approval::Once | Approval::Session => Ok(false),
            Approval::Deny(reason) => Err(Blocked::Allowlist(reason)),
        }
    }

    /// Admit `host`, then connect to it (through the addresses checked).
    fn open(&self, host: &str, port: u16, protocol: ProxyProtocol) -> Result<TcpStream, OpenError> {
        let host = normalize_host(host);
        let public_only = self
            .admit(&host, port, protocol)
            .map_err(OpenError::Blocked)?;
        let addresses: Vec<SocketAddr> = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(OpenError::Unreachable)?
            .collect();
        if public_only
            && let Some(local) = addresses
                .iter()
                .find(|address| is_local_address(address.ip()))
        {
            return Err(OpenError::Blocked(Blocked::Policy(format!(
                "allowed by a wildcard pattern but resolves to the local address {}; list the \
                 host exactly to allow it",
                local.ip()
            ))));
        }
        let mut last_error = io::Error::new(io::ErrorKind::NotFound, "no address");
        for address in addresses {
            match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
                Ok(stream) => return Ok(stream),
                Err(error) => last_error = error,
            }
        }
        Err(OpenError::Unreachable(last_error))
    }
}

/// Why a target could not be opened.
#[derive(Debug)]
pub(crate) enum OpenError {
    Blocked(Blocked),
    Unreachable(io::Error),
}

/// A running proxy; it stops accepting when dropped (relays already
/// running finish on their own).
pub struct NetProxy {
    address: SocketAddr,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for NetProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetProxy")
            .field("address", &self.address)
            .field("policy", &self.shared.policy)
            .finish_non_exhaustive()
    }
}

impl NetProxy {
    /// Listen on `127.0.0.1` (a kernel-assigned port) and serve `policy`,
    /// asking `approver` about unlisted hosts (`None`: they are refused).
    ///
    /// # Errors
    ///
    /// The listener cannot be bound or its thread cannot start.
    pub fn start(policy: HostPolicy, approver: Option<Approver>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared {
            policy,
            approver,
            session_hosts: Mutex::default(),
            pending: Mutex::default(),
            stopped: AtomicBool::new(false),
        });
        let accepting = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("pa-net-proxy".to_string())
            .spawn(move || accept_loop(&listener, &accepting))?;
        Ok(Self { address, shared })
    }

    /// The listening address (`127.0.0.1:<port>`).
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The listening port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// The hosts approved for the session so far, sorted.
    #[must_use]
    pub fn session_hosts(&self) -> Vec<String> {
        let mut hosts: Vec<String> = lock(&self.shared.session_hosts).iter().cloned().collect();
        hosts.sort();
        hosts
    }
}

impl Drop for NetProxy {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        // Wake the blocking accept so the loop sees the flag.
        let _ = TcpStream::connect_timeout(&self.address, Duration::from_secs(1));
    }
}

fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        let Ok(stream) = stream else {
            continue;
        };
        let shared = Arc::clone(shared);
        let _ = std::thread::Builder::new()
            .name("pa-net-proxy-conn".to_string())
            .spawn(move || {
                let _ = serve(stream, &shared);
            });
    }
}

/// Serve one client connection: SOCKS5 when it opens with `0x05`, else
/// HTTP.
fn serve(mut client: TcpStream, shared: &Shared) -> io::Result<()> {
    client.set_read_timeout(Some(HEAD_TIMEOUT))?;
    let mut first = [0u8; 1];
    client.read_exact(&mut first)?;
    let (upstream, leftover) = if first[0] == socks5::VERSION {
        (socks5::handshake(&mut client, shared)?, Vec::new())
    } else {
        http::handshake(&mut client, first[0], shared)?
    };
    let Some(upstream) = upstream else {
        return Ok(());
    };
    client.set_read_timeout(None)?;
    relay(client, upstream, &leftover)
}

/// Copy bytes both ways until each side closes, after sending `leftover`
/// (bytes the client sent past its request head) upstream.
fn relay(client: TcpStream, mut upstream: TcpStream, leftover: &[u8]) -> io::Result<()> {
    upstream.write_all(leftover)?;
    let mut client_reader = client.try_clone()?;
    let mut upstream_writer = upstream.try_clone()?;
    let outbound = std::thread::Builder::new()
        .name("pa-net-proxy-relay".to_string())
        .spawn(move || {
            let _ = io::copy(&mut client_reader, &mut upstream_writer);
            let _ = upstream_writer.shutdown(Shutdown::Write);
        })?;
    let mut client_writer = client;
    let _ = io::copy(&mut upstream, &mut client_writer);
    // The upstream is done: close the client both ways, which also ends
    // the outbound copy if the client is still holding its side open.
    let _ = client_writer.shutdown(Shutdown::Both);
    let _ = outbound.join();
    Ok(())
}
