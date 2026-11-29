//! Worker -> supervisor self-registration link. Each session worker
//! registers itself on boot and re-registers whenever the connection
//! returns, so a supervisor restart rebuilds its roster without losing
//! sessions. The registration connection doubles as the liveness watch.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use pa_types::daemon::DaemonCommand;
use pa_types::platform::transport::{
    AsyncReadHalf,
    AsyncWriteHalf,
    TransportStream,
    connect_transport,
};
use pa_types::sync::MutexExt;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::protocol::current_protocol_info;
use crate::worker::WorkerConfig;

/// The supervisor's definitive rejection of a registration: no daemon
/// will ever adopt or route to the process again — the worker retires.
pub(crate) const UNKNOWN_SESSION_WORKER_PREFIX: &str = "Unknown session worker";

/// Whether a registration failure is the definitive unknown-worker
/// rejection rather than a transient one.
fn is_definitive_rejection(message: &str) -> bool {
    message.contains(UNKNOWN_SESSION_WORKER_PREFIX)
}

pub(crate) fn tombstoned_registration_refusal(active_session_id: &str) -> String {
    format!(
        "{UNKNOWN_SESSION_WORKER_PREFIX}: {active_session_id} is stopping: the stop was forwarded; registration refused"
    )
}

/// Backoff between failed registration attempts, mirroring the worker-restart backoff.
const BASE_BACKOFF_MS: u64 = 250;
const MAX_BACKOFF_MS: u64 = 30_000;
const CONNECT_TIMEOUT_MS: u64 = 1_000;
const RESPONSE_TIMEOUT_MS: u64 = 10_000;

/// Runtime signals into the registration loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationSignal {
    /// The worker's session was created; re-register so the supervisor's
    /// roster entry carries the persisted session id.
    SessionCreated { session_id: String },
}

/// Handle for the worker runtime to notify the registration loop.
#[derive(Clone)]
pub struct RegistrationHandle {
    session_id: Arc<std::sync::Mutex<Option<String>>>,
    tx: mpsc::UnboundedSender<RegistrationSignal>,
    /// Set when the supervisor definitively rejected this worker's identity: the worker runtime
    /// watches it to retire instead of serving on with no daemon able to reach it.
    retired: Arc<tokio::sync::Notify>,
    /// True while the last registration attempt failed without a definitive verdict: the
    /// supervisor answers, or does not, but never took this worker on.
    failing: Arc<std::sync::atomic::AtomicBool>,
}

impl RegistrationHandle {
    /// Whether the supervisor currently does not accept this worker's registration.
    #[must_use]
    pub fn is_failing(&self) -> bool {
        self.failing.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Record the persisted session id and trigger a re-registration.
    pub fn notify_session_created(&self, session_id: String) {
        *self.session_id.lock_or_recover() = Some(session_id.clone());
        let _ = self
            .tx
            .send(RegistrationSignal::SessionCreated { session_id });
    }

    /// Resolve once the supervisor definitively rejected this identity.
    pub async fn retired(&self) {
        self.retired.notified().await;
    }
}

/// The registration identity a worker presents: its supervisor-issued
/// bootstrap identity plus where its own socket lives (stable across supervisor restarts).
#[derive(Debug, Clone)]
struct Identity {
    active_session_id: String,
    socket_path: String,
    worker_instance_id: String,
    token: String,
}

/// Start the registration loop for a worker spawned under a supervisor;
/// `None` when the worker has no supervisor socket.
#[must_use]
pub fn start(config: &WorkerConfig) -> Option<RegistrationHandle> {
    if config.supervisor_socket_path.as_os_str().is_empty() {
        return None;
    }
    let identity = Identity {
        active_session_id: config.active_session_id.clone(),
        socket_path: config.socket_path.to_string_lossy().to_string(),
        worker_instance_id: config.worker_instance_id.clone(),
        token: config.token.clone(),
    };
    let session_id = Arc::new(std::sync::Mutex::new(None));
    let retired = Arc::new(tokio::sync::Notify::new());
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, rx) = mpsc::unbounded_channel();
    let task = RegistrationTask {
        supervisor_socket_path: PathBuf::from(&config.supervisor_socket_path),
        identity,
        session_id: Arc::clone(&session_id),
        retired: Arc::clone(&retired),
        failing: Arc::clone(&failing),
        signals: rx,
    };
    tokio::spawn(async move {
        task.run().await;
    });
    Some(RegistrationHandle {
        session_id,
        tx,
        retired,
        failing,
    })
}

struct RegistrationTask {
    supervisor_socket_path: PathBuf,
    identity: Identity,
    session_id: Arc<std::sync::Mutex<Option<String>>>,
    /// Shared with the handle: set once the supervisor's rejection of
    /// this identity is definitive, so the worker runtime can retire.
    retired: Arc<tokio::sync::Notify>,
    /// Shared with the handle: the worker's liveness monitor reads it.
    failing: Arc<std::sync::atomic::AtomicBool>,
    signals: mpsc::UnboundedReceiver<RegistrationSignal>,
}

fn current_session_id(session_id: &Arc<std::sync::Mutex<Option<String>>>) -> Option<String> {
    session_id.lock_or_recover().clone()
}

impl RegistrationTask {
    /// Register, hold the connection open as the liveness watch, and repeat with backoff for as
    /// long as the worker lives. The one terminal exit: the definitive unknown-worker rejection.
    async fn run(mut self) {
        let mut backoff = BASE_BACKOFF_MS;
        let mut last_failure: Option<String> = None;
        loop {
            let attempt = self.connect_and_register().await;
            match attempt {
                Ok((reader, writer)) => {
                    backoff = BASE_BACKOFF_MS;
                    last_failure = None;
                    self.failing
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    if let Err(error) = self.hold_connection(reader, writer).await {
                        // The in-place `SessionCreated` re-registration
                        // runs on this connection, so its refusal carries
                        // the same terminal verdict as the initial one.
                        let message = format!("{error:#}");
                        if is_definitive_rejection(&message) {
                            debug_log(&format!(
                                "registration refused for good: {message}; retiring"
                            ));
                            self.retired.notify_one();
                            return;
                        }
                        debug_log(&format!("registration connection lost: {message}"));
                    }
                    // Immediately retry: the supervisor may just have closed
                    // for a restart, and the first reconnect is cheap.
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    if is_definitive_rejection(&message) {
                        debug_log(&format!(
                            "registration refused for good: {message}; retiring"
                        ));
                        self.retired.notify_one();
                        return;
                    }
                    self.failing
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    // A permanent failure retries for as long as the worker lives: one line
                    // per distinct reason keeps the worker log readable.
                    if last_failure.as_deref() != Some(message.as_str()) {
                        eprintln!(
                            "pa-daemon worker {}: registration with the supervisor failed: {message}",
                            std::process::id()
                        );
                        last_failure = Some(message.clone());
                    }
                    debug_log(&format!(
                        "registration failed: {message}; retrying in {backoff}ms"
                    ));
                }
            }
            tokio::time::sleep(Duration::from_millis(backoff)).await;
            backoff = (backoff * 2).min(MAX_BACKOFF_MS);
        }
    }

    /// Connect to the supervisor, consume its hello, and send one
    /// `worker_register` envelope. Returns the open connection on success.
    async fn connect_and_register(
        &self,
    ) -> Result<(BufReader<Box<dyn AsyncReadHalf>>, Box<dyn AsyncWriteHalf>)> {
        let connect = connect_transport(&self.supervisor_socket_path);
        let stream = tokio::time::timeout(Duration::from_millis(CONNECT_TIMEOUT_MS), connect)
            .await
            .map_err(|_| anyhow!("registration connect timed out"))??;
        let stream: Box<dyn TransportStream> = stream;
        let (read_half, mut write_half) = stream.split();
        let mut reader = BufReader::new(read_half);
        // The supervisor writes daemon_hello before reading any command.
        let hello = read_line(&mut reader).await.context("read daemon hello")?;
        if hello.get("type").and_then(Value::as_str) != Some("daemon_hello") {
            bail!("unexpected first line from supervisor");
        }
        let session_id = current_session_id(&self.session_id);
        self.send_register(&mut reader, &mut write_half, session_id.as_deref())
            .await?;
        Ok((reader, write_half))
    }

    async fn send_register(
        &self,
        reader: &mut BufReader<Box<dyn AsyncReadHalf>>,
        writer: &mut Box<dyn AsyncWriteHalf>,
        session_id: Option<&str>,
    ) -> Result<()> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let command = DaemonCommand::WorkerRegister {
            id: Some(request_id.clone()),
            active_session_id: self.identity.active_session_id.clone(),
            session_id: session_id.map(str::to_string),
            socket_path: self.identity.socket_path.clone(),
            worker_instance_id: self.identity.worker_instance_id.clone(),
            token: self.identity.token.clone(),
            pid: u64::from(std::process::id()),
            rest: Map::default(),
        };
        let envelope = json!({
            "type": "command",
            "id": request_id,
            "protocol": current_protocol_info(),
            "command": command,
        });
        let mut line = serde_json::to_string(&envelope)?;
        line.push('\n');
        writer
            .write_all(line.as_bytes())
            .await
            .context("write registration")?;
        writer.flush().await?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(RESPONSE_TIMEOUT_MS);
        loop {
            let response = tokio::time::timeout_at(deadline, read_line(reader)).await;
            let response = match response {
                Ok(response) => response?,
                Err(_) => bail!("registration response timed out"),
            };
            if response.get("id").and_then(Value::as_str) != Some(request_id.as_str()) {
                // A broadcast line; keep reading for our response.
                continue;
            }
            if response.get("success").and_then(Value::as_bool) != Some(true) {
                bail!(
                    "registration rejected: {}",
                    response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                );
            }
            return Ok(());
        }
    }

    /// Hold the registration connection open as the liveness watch (its
    /// death triggers re-registration); ends on close or a session-id signal.
    async fn hold_connection(
        &mut self,
        mut reader: BufReader<Box<dyn AsyncReadHalf>>,
        mut writer: Box<dyn AsyncWriteHalf>,
    ) -> Result<()> {
        loop {
            let mut watch_line = String::new();
            let read = reader.read_line(&mut watch_line);
            tokio::select! {
                read = read => match read {
                    Ok(0) => bail!("supervisor closed the registration connection"),
                    Ok(_) => {
                        // Broadcast lines (daemon_closing, session events);
                        // registration only watches for connection death.
                    }
                    Err(error) => bail!("registration connection error: {error}"),
                },
                signal = self.signals.recv() => match signal {
                    None => {
                        // The worker runtime went away; nothing to watch for.
                        return Ok(());
                    }
                    Some(RegistrationSignal::SessionCreated { session_id }) => {
                        *self.session_id.lock().unwrap() = Some(session_id);
                        let session_id = current_session_id(&self.session_id);
                        self.send_register(&mut reader, &mut writer, session_id.as_deref())
                            .await?;
                    }
                },
            }
        }
    }
}

async fn read_line(reader: &mut BufReader<Box<dyn AsyncReadHalf>>) -> Result<Value> {
    let mut line = String::new();
    let read = reader.read_line(&mut line).await?;
    if read == 0 {
        bail!("connection closed by supervisor");
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        bail!("empty line from supervisor");
    }
    serde_json::from_str(trimmed).context("invalid supervisor line")
}

fn debug_log(message: &str) {
    if std::env::var("PA_DAEMON_DEBUG").is_ok() {
        eprintln!("[worker {} registration] {message}", std::process::id());
    }
}
