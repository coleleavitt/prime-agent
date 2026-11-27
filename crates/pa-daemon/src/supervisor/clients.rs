//! Client connections: the per-connection task - read loop, dispatch,
//! and the parsed-command execution surface.
use anyhow::anyhow;
use pa_types::sync::MutexExt;

use super::{
    Arc,
    AsyncWriteExt,
    BufReader,
    ClientRouting,
    ClientTrust,
    DAEMON_SCHEMA_ID,
    DAEMON_SCHEMA_REVISION,
    DaemonCommand,
    DaemonOutbound,
    DaemonRuntimeIdentity,
    Duration,
    EnvelopeParseError,
    Map,
    Ordering,
    Outbound,
    ROUTE_TIMEOUT_MS,
    ResidentWorker,
    Result,
    RouteAdmission,
    Supervisor,
    TransportStream,
    TypedCreateRejection,
    UPDATE_PREPARING_MESSAGE,
    Value,
    app_version,
    broadcast,
    command_type_name,
    current_protocol_info,
    daemon_closing_shutdown_event,
    input_admission_id,
    json,
    parse_supervisor_command_line,
    response_failure,
    response_line,
    response_success,
    salvage_command_type,
    salvage_id,
    subscribers,
    update_gate_refuses,
    util,
};

/// TS `OWNED_WORKER_DISCONNECT_GRACE_MS`: how long a client-owned worker
/// keeps running after its owner's last connection closes.
const OWNED_WORKER_DISCONNECT_GRACE: Duration = Duration::from_secs(30);

async fn write_line<W: AsyncWriteExt + Unpin>(writer: &mut W, value: &Value) -> Result<usize> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    let bytes = line.len();
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(bytes)
}

/// Write one pre-serialized client line (the byte relay's raw form
/// already carries its trailing newline).
async fn write_raw_line<W: AsyncWriteExt + Unpin>(writer: &mut W, line: &[u8]) -> Result<usize> {
    let bytes = line.len();
    writer.write_all(line).await?;
    writer.flush().await?;
    Ok(bytes)
}

/// One client write bounded by the connection's scheduled admission
/// deadline - the same watch value the expiry watchdog arms (the
/// pre-ready budget, the auth window, or the traffic-renewed idle
/// window). A remote peer that stops reading parks `write_all` in flow
/// control, and the select loop never returns to the expired arm while a
/// write waits, so the deadline must cut the parked write itself: a
/// stalled authenticated peer otherwise pins its
/// `DAEMON_TCP_MAX_CONNECTIONS` slot past every window. Local
/// connections carry no deadline: their writes pass through unbounded,
/// exactly as before.
async fn deadline_write<F>(deadline: Option<tokio::time::Instant>, write: F) -> Result<usize>
where
    F: std::future::Future<Output = Result<usize>>,
{
    let Some(deadline) = deadline else {
        return write.await;
    };
    match tokio::time::timeout_at(deadline, write).await {
        Ok(written) => written,
        Err(_stalled) => Err(anyhow!(
            "TCP admission deadline expired while a client write was stalled"
        )),
    }
}

/// A `kill` carrying the `rlmCloseReason` marker is a worker closing its RLM
/// children while its own routed shutdown runs (`ChildCloseReason::Shutdown`
/// or `Replaced`); the shutdown gate lets it through.
fn is_child_close_cascade(command: &DaemonCommand) -> bool {
    matches!(
        command,
        DaemonCommand::Kill { rest, .. } if rest.contains_key("rlmCloseReason")
    )
}

pub(crate) fn client_command_payload(
    command: &DaemonCommand,
    client_id: &str,
) -> Result<(&'static str, Value)> {
    let type_name = command_type_name(command);
    let mut payload = serde_json::to_value(command)?;
    if let Some(object) = payload.as_object_mut() {
        object.insert("clientId".to_string(), json!(client_id));
        // The supervisor always attaches slim; the client's OWN capability set rides
        // alongside as `clientCapabilities`, which the worker echoes into the attach result.
        if let DaemonCommand::Attach { capabilities, .. }
        | DaemonCommand::Reattach { capabilities, .. } = command
        {
            object.insert(
                "capabilities".to_string(),
                json!(["attach_snapshot", "event_sequence", "slim_attach"]),
            );
            object.insert(
                "clientCapabilities".to_string(),
                json!(crate::snapshot_stream::attach_client_capabilities(
                    capabilities.as_deref()
                )),
            );
        }
        // Create carries its fields under `config`; the worker reads them flat.
        if let Some(config) = object.remove("config")
            && let Some(config) = config.as_object()
        {
            for (key, value) in config {
                object.insert(key.clone(), value.clone());
            }
        }
    }
    Ok((type_name, payload))
}

impl Supervisor {
    /// The authenticated idle window (TS #2517's
    /// `DAEMON_TCP_IDLE_TIMEOUT_MS`): the supervisor's pinned value when
    /// one is set, else the production constant.
    pub(crate) fn tcp_idle_timeout(&self) -> Duration {
        self.tcp_idle_timeout_budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unwrap_or(crate::tcp::DAEMON_TCP_IDLE_TIMEOUT)
    }

    /// The per-line byte cap for one client connection.
    fn connection_line_cap(&self, trust: &crate::supervisor::ClientTrust) -> usize {
        match trust {
            crate::supervisor::ClientTrust::Remote { .. } => crate::tcp::DAEMON_TCP_MAX_LINE_CHARS,
            crate::supervisor::ClientTrust::Local => self
                .local_line_cap_budget
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .unwrap_or(crate::bounded_line::LOCAL_COMMAND_MAX_LINE_BYTES),
        }
    }

    /// Test-only: pin this supervisor's local line cap so the overflow path is exercised
    /// without streaming the production 256 MiB (the test drives a unix socket pair).
    #[cfg(all(test, unix))]
    pub(crate) fn pin_local_line_cap_for_tests(&self, cap: usize) {
        *self
            .local_line_cap_budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cap);
    }

    /// Test-only: pin this supervisor's TCP idle window so the deadline
    /// state machine's tests can exercise the idle expiry without
    /// sleeping the production 10 minutes.
    #[cfg(test)]
    pub(crate) fn pin_tcp_idle_timeout_for_tests(&self, timeout: Duration) {
        *self
            .tcp_idle_timeout_budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(timeout);
    }
}

impl Supervisor {
    /// Register the connection, serve it, then deregister and arm the
    /// owner-disconnect cleanup (TS socket `cleanup`) on every exit path.
    pub(super) async fn handle_client(
        self: Arc<Self>,
        stream: Box<dyn TransportStream>,
        trust: ClientTrust,
    ) -> Result<()> {
        let connection_id = util::new_display_id();
        let effective_client_id = Arc::new(std::sync::Mutex::new(connection_id.clone()));
        self.client_connections
            .lock_or_recover()
            .insert(connection_id.clone(), Arc::clone(&effective_client_id));
        let served = Arc::clone(&self)
            .serve_client(
                stream,
                trust,
                connection_id.clone(),
                Arc::clone(&effective_client_id),
            )
            .await;
        self.client_connections
            .lock_or_recover()
            .remove(&connection_id);
        let owner = effective_client_id.lock_or_recover().clone();
        self.schedule_owned_worker_cleanup_for_client(&owner).await;
        served
    }

    async fn serve_client(
        self: Arc<Self>,
        stream: Box<dyn TransportStream>,
        trust: ClientTrust,
        connection_id: String,
        effective_client_id: Arc<std::sync::Mutex<String>>,
    ) -> Result<()> {
        let (reader, mut writer) = stream.split();
        // The untrusted admission deadline (TS #2517's review rounds):
        // an absolute pre-ready budget armed from ACCEPT - BEFORE the
        // greeting write - so a peer that accepts but never reads the
        // banner is still bounded by the budget (the write below, and
        // everything else, run inside it). The budget re-arms to the short
        // auth window at `daemon_hello` (the handshake write below), and
        // switches to the traffic-resetting idle window on the first
        // authenticated line. The deadline is an explicit timer, not a
        // socket timeout: a peer dribbling bytes without ever completing
        // a line must not renew its own admission window.
        let mut tcp_deadline_tx = None;
        let mut tcp_expired_rx = None;
        // The write-side view of the same deadline: a second watch
        // receiver for the loop's writes to borrow (the expired arm owns
        // the mpsc signal; the writes must observe the SAME scheduled
        // instant the watchdog fires at, so a parked write is cut at the
        // exact moment the expired arm would have honored).
        let mut tcp_deadline_rx = None;
        let mut tcp_authenticated = false;
        if let ClientTrust::Remote { .. } = trust {
            let (deadline_tx, deadline_rx) = tokio::sync::watch::channel(
                tokio::time::Instant::now() + crate::tcp::DAEMON_TCP_PRE_READY_TIMEOUT,
            );
            let (expired_tx, expired_rx) = tokio::sync::mpsc::channel::<()>(1);
            let watchdog = tokio::spawn(async move {
                let mut deadline_rx = deadline_rx;
                loop {
                    let deadline = *deadline_rx.borrow_and_update();
                    let changed = tokio::time::timeout_at(deadline, deadline_rx.changed()).await;
                    match changed {
                        Err(_expired) => {
                            let _ = expired_tx.send(()).await;
                            return;
                        }
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => return,
                    }
                }
            });
            // The watchdog ends with its channel ends: this connection
            // dropping its deadline sender makes `changed()` error and the
            // task return (the TS `clearTimeout` on close). Dropping the
            // handle does not abort the spawned task.
            drop(watchdog);
            tcp_deadline_rx = Some(deadline_tx.subscribe());
            tcp_deadline_tx = Some(deadline_tx);
            tcp_expired_rx = Some(expired_rx);
        }

        // The factory lane's advertisement gate reads the settings file
        // (metadata plus a locked read on a cache miss) — off the
        // executor thread, the same spawn_blocking posture as the daemon's
        // other settings reads. The read stays fresh per connection, so a
        // `/factory on` toggle surfaces on the next client start.
        let agent_dir = self.options.agent_dir.clone();
        let factory_capabilities = tokio::task::spawn_blocking(move || {
            crate::factory_activity::advertised_server_capabilities(&agent_dir)
        })
        .await
        .map_err(|error| anyhow::anyhow!("the factory settings read failed: {error:#}"))?;
        // The connect greeting's trust split (TS #2517 `daemonHello`): a
        // TCP peer is untrusted until it authenticates, so it receives the
        // protocol banner only - the supervisor's ownership token, pid,
        // process start id, and local paths describe this machine's
        // local-trust domain and are useless to a remote client. Local
        // connections skip TCP auth entirely and keep the full identity.
        let local = matches!(trust, ClientTrust::Local);
        let hello = DaemonOutbound::DaemonHello {
            socket_path: local.then(|| self.options.socket_path.to_string_lossy().to_string()),
            protocol: current_protocol_info(),
            schema_id: Some(DAEMON_SCHEMA_ID.to_string()),
            schema_revision: Some(DAEMON_SCHEMA_REVISION),
            app_version: Some(app_version().to_string()),
            runtime: local.then(|| DaemonRuntimeIdentity {
                build_id: concat!("pa-daemon-rs-", env!("CARGO_PKG_VERSION")).to_string(),
                executable_path: std::env::current_exe()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default(),
                entrypoint_path: None,
                launcher_path: None,
            }),
            supervisor_generation: local.then(|| format!("sup:{}", std::process::id())),
            supervisor_pid: local.then(|| u64::from(std::process::id())),
            supervisor_owner_token: local.then(|| uuid::Uuid::new_v4().to_string()),
            supervisor_process_start_id: if local {
                crate::protocol::process_start_id(std::process::id())
            } else {
                None
            },
            supervisor_socket_path: local
                .then(|| self.options.socket_path.to_string_lossy().to_string()),
            update_resume: local.then(|| self.restore.hello_resume()),
            client_id: connection_id.clone(),
            server_capabilities: factory_capabilities,
            rest: Map::default(),
        };
        // The greeting write rides the pre-ready budget (the hello round's
        // settled claim - "the budget still has a real job: bounding a
        // wedged write" - is only true if the parked write observes the
        // budget): a peer that wedges the banner write is closed at the
        // budget instead of parking outside the loop where the expired
        // arm cannot reach it.
        let write_deadline = tcp_deadline_rx.as_ref().map(|rx| *rx.borrow());
        deadline_write(
            write_deadline,
            write_line(&mut writer, &serde_json::to_value(&hello)?),
        )
        .await?;
        // `daemon_hello` is written: the admission deadline re-arms to the
        // short auth window (TS #2517's review fix: the auth window runs
        // from the handshake, not from accept, so a pre-ready client is
        // not closed before it ever saw the greeting).
        if let Some(deadline_tx) = tcp_deadline_tx.as_ref()
            && !tcp_authenticated
        {
            deadline_tx
                .send_replace(tokio::time::Instant::now() + crate::tcp::DAEMON_TCP_AUTH_TIMEOUT);
        }
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        let mut events = self.events.subscribe();
        // Session events ride this per-connection queue (the subscriber
        // registry resolves delivery at publish time, TS `handleWorkerFrame`
        // parity); broadcast-class events keep the ring above.
        let (targeted_tx, mut targeted_rx) = tokio::sync::mpsc::channel::<Arc<Value>>(
            crate::backpressure::TARGETED_EVENT_QUEUE_CAPACITY,
        );
        // Connection state shared with the per-command dispatch tasks (the registry
        // insertion is the delivery boundary).
        let attached = subscribers::ClientSubscriptions::new(connection_id.clone(), targeted_tx);
        // Every exit from this loop (EOF, error, `?`) cancels the connection's
        // parked waits; their detached dispatch tasks would otherwise hold a
        // worker in-flight slot until the session idles.
        let _cancel_parked_waits = attached.closed().clone().drop_guard();
        // Roster subscription flag shared with the per-command dispatch
        // tasks (`roster_subscribe` flips it; the event arm filters pushes).
        let roster_subscribed: Arc<std::sync::atomic::AtomicBool> =
            Arc::new(std::sync::atomic::AtomicBool::new(false));
        let connection = Arc::new(crate::input_pause_lease::ClientConnectionState::new());
        // Completed dispatches flow back through this channel so the loop keeps
        // writing: a long command must not block this client's events or its other
        // commands. Bounded so a slow client stalls only its own dispatch tasks.
        let (dispatch_tx, mut dispatch_rx) = tokio::sync::mpsc::channel::<(Vec<Outbound>, bool)>(
            crate::backpressure::CLIENT_OUTBOUND_CAPACITY,
        );
        // One dispatch slot per concurrent command. The read arm is armed only while a
        // slot is free — at the bound the loop stops reading the client's socket
        // (transport-level flow control, not unbounded task spawn).
        let dispatch_slots = Arc::new(tokio::sync::Semaphore::new(
            crate::backpressure::CLIENT_DISPATCH_CONCURRENCY,
        ));
        let mut line_bytes: Vec<u8> = Vec::new();
        // Every client line is bounded: untrusted TCP at the remote cap, local (unix socket /
        // named pipe) peers at the local cap, so a newline-free stream cannot grow memory.
        let line_cap = self.connection_line_cap(&trust);
        // Whether this connection has an admission deadline at all (untrusted
        // TCP only): a precomputed bool keeps the select arm's precondition
        // from borrowing the shared option the arm's future mutates.
        let tcp_admission_armed = tcp_expired_rx.is_some();
        // Whether the CURRENT iteration's wake moved bytes on the socket:
        // an inbound line, a dispatched response, or a delivered event.
        // Broadcast wakes the connection does not receive (and lagged-ring
        // notices) write nothing, so they must not renew the idle window
        // (TS #2517: `socket.setTimeout` counts only socket traffic; a
        // busy mesh's chatter must not keep a silent peer's cap slot
        // open past its idle window).
        let mut saw_socket_traffic = false;
        // The loop yields the connection's result; a write failure parks the
        // error and falls through the shared exit tail below.
        let served: Result<()> = 'serve: loop {
            line.clear();
            // An authenticated TCP socket's idle window resets on socket
            // traffic only (the pre-auth windows stay absolute - nothing
            // re-arms them, so a dribbling peer cannot renew its
            // admission).
            if let Some(deadline_tx) = tcp_deadline_tx.as_mut()
                && tcp_authenticated
                && saw_socket_traffic
            {
                deadline_tx.send_replace(tokio::time::Instant::now() + self.tcp_idle_timeout());
            }
            saw_socket_traffic = false;
            // The deadline this iteration's client writes are bounded by:
            // the same watch value the expiry watchdog fires at, so a
            // write parked on a stalled peer is cut at the identical
            // instant the expired arm would have honored it. None on
            // local connections: their writes stay unbounded as before.
            let mut write_deadline = tcp_deadline_rx.as_ref().map(|rx| *rx.borrow());
            tokio::select! {
                biased;
                read = crate::bounded_line::read_bounded_line(&mut reader, &mut line, &mut line_bytes, line_cap), if dispatch_slots.available_permits() > 0 => {
                    match read {
                        Err(_error) => break 'serve Ok(()),
                        Ok(crate::bounded_line::BoundedLine::Overflow) => {
                            let transport = if trust.tcp_auth_token().is_some() { "TCP" } else { "local" };
                            self.log_line(&format!(
                                "Refused {transport} command line longer than {line_cap} bytes; closing connection"
                            ));
                            break 'serve Err(anyhow!("{transport} command line exceeded the length bound"));
                        }
                        Ok(crate::bounded_line::BoundedLine::Eof) => break 'serve Ok(()),
                        Ok(crate::bounded_line::BoundedLine::Line) => {}
                    }
                    saw_socket_traffic = true;
                    let trimmed = line.trim().to_string();
                    if trimmed.is_empty() {
                        continue;
                    }
                    // The per-line auth gate for untrusted TCP peers (TS
                    // #2517 `authorizeDaemonTcpLine`): a refused line
                    // answers with a correlatable `tcp_auth_failed`
                    // failure naming the real command and the socket
                    // closes. The first authenticated line clears the
                    // admission deadline and switches to the idle window.
                    if let ClientTrust::Remote { auth_token } = &trust {
                        let verdict =
                            crate::tcp::check_daemon_tcp_line_auth(&trimmed, auth_token);
                        if !verdict.ok {
                            let failure = crate::supervisor::tcp::tcp_refusal_lines(&self, &verdict);
                            // The refusal write rides the pre-auth window
                            // like every other unauthenticated write.
                            let _ =
                                deadline_write(write_deadline, write_line(&mut writer, &failure))
                                    .await;
                            break 'serve Err(anyhow!(
                                "TCP authentication failed ({}); closing connection",
                                verdict.reason
                            ));
                        }
                        if !tcp_authenticated {
                            tcp_authenticated = true;
                        }
                    }
                    // The arm's guard proved a slot free (this loop is the only slot
                    // acquirer), so the non-blocking take always succeeds.
                    let dispatch_slot = Arc::clone(&dispatch_slots)
                        .try_acquire_owned()
                        .expect("the read arm's guard held a dispatch slot");
                    let supervisor = Arc::clone(&self);
                    let effective_client_id = Arc::clone(&effective_client_id);
                    let attached = Arc::clone(&attached);
                    let roster_subscribed = Arc::clone(&roster_subscribed);
                    let connection = Arc::clone(&connection);
                    let dispatch_tx = dispatch_tx.clone();
                    // A streaming command (list_saved_sessions) writes its progress frames
                    // through the SAME channel the response later takes, so they stay ordered.
                    let stream_tx = dispatch_tx.clone();
                    let connection_id = connection_id.clone();
                    tokio::spawn(async move {
                        let (lines, stop) = supervisor
                            .dispatch_client(
                                &trimmed,
                                &effective_client_id,
                                &attached,
                                &roster_subscribed,
                                &connection,
                                &connection_id,
                                &stream_tx,
                            )
                            .await;
                        if dispatch_tx.send((lines, stop)).await.is_err() && stop {
                            // Only a terminal shutdown owns the descriptor-deleting stop pass; an
                            // update restart must leave its descriptors for the successor.
                            supervisor
                                .start_shutdown_if_owner(&connection_id)
                                .await;
                        }
                        // The slot frees only once the bundle is in the queue.
                        drop(dispatch_slot);
                    });
                }
                targeted = targeted_rx.recv() => {
                    // A session event routed by the subscriber registry at
                    // publish time: the delivery decision already ran, the
                    // frame only writes (the queue preserves per-session
                    // publish order). The arm polls ahead of the response
                    // arm, so an event published before a response bundle
                    // is queued is written first - the worker's own
                    // event-before-response socket order survives the hop.
                    if let Some(payload) = targeted {
                        saw_socket_traffic = true;
                        let written =
                            deadline_write(write_deadline, write_line(&mut writer, &payload)).await;
                        // The drain point: a connection that lost session frames while
                        // its queue was full learns it now, behind every frame that did fit.
                        if written.is_ok() && targeted_rx.is_empty() {
                            attached.queue_pending_resyncs();
                        }
                        if let Err(error) = written {
                            // An event-write failure exits through the shared cleanup below.
                            break 'serve Err(error);
                        }
                    } else {
                        break 'serve Ok(());
                    }
                }
                // A frame dropped after the queue already drained (the publisher's lag
                // mark raced the writer's drain check): queue the resync now.
                () = attached.lagged().notified() => {
                    if targeted_rx.is_empty() {
                        attached.queue_pending_resyncs();
                    }
                }
                dispatched = dispatch_rx.recv() => {
                    let Some((lines, stop)) = dispatched else { break 'serve Ok(()) };
                    for outbound in lines {
                        let written = match &outbound {
                            Outbound::Line(value) => {
                                deadline_write(write_deadline, write_line(&mut writer, value))
                                    .await
                            }
                            Outbound::Raw(line) => {
                                deadline_write(write_deadline, write_raw_line(&mut writer, line))
                                    .await
                            }
                        };
                        let bytes = match written {
                            Ok(bytes) => bytes,
                            Err(error) => {
                                // A failed response write must not strand the
                                // shutdown: the stop pass still has to run.
                                if stop {
                                    self.ensure_shutdown_started().await;
                                }
                                break 'serve Err(error);
                            }
                        };
                        // A large outbound response freed big transients: return the heap to
                        // the OS instead of letting the arenas hold the phase's peak.
                        drop(outbound);
                        pa_types::memory_release::trim_freed_heap_if_large(bytes);
                        saw_socket_traffic = true;
                        // A completed write is socket traffic: the next
                        // line of the same bundle rides a fresh idle
                        // window (TS `socket.setTimeout` resets on every
                        // socket write), so a slow-but-live reader is
                        // never cut mid-bundle while a stalled one parks
                        // and is closed at the armed deadline. The fresh
                        // window rides the ONE signal the expiry watchdog
                        // arms - never a private copy: the watchdog
                        // re-arms to the same instant the write path
                        // honors, so a later stalled write is cut at the
                        // window the expired arm committed, and a
                        // slow-but-live bundle that crosses the original
                        // armed window leaves no fired watchdog (no
                        // leftover expiry signal to drop the live peer at
                        // the next select).
                        if let Some(deadline_tx) = tcp_deadline_tx.as_ref()
                            && tcp_authenticated {
                                let renewed =
                                    tokio::time::Instant::now() + self.tcp_idle_timeout();
                                deadline_tx.send_replace(renewed);
                                write_deadline = Some(renewed);
                            }
                    }
                    if stop {
                        // The initiating client's response and daemon_closing lines are flushed
                        // above; only now may the stop pass end the runtime (the accept loop
                        // stays up until begin_shutdown sets accept_exit).
                        self.ensure_shutdown_started().await;
                        break 'serve Ok(());
                    }
                }
                expired = async { match tcp_expired_rx.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } }, if tcp_admission_armed => {
                    // The admission deadline fired: an unauthenticated
                    // TCP peer held its window without authenticating
                    // (dribbled partial lines renew nothing), or an
                    // authenticated one went silent past the idle window.
                    // Destroy the connection like the TS timers do.
                    let _ = expired;
                    if tcp_authenticated {
                        self.log_line("Closed idle TCP client connection");
                    } else {
                        self.log_line("Closed unauthenticated TCP client connection");
                    }
                    break 'serve Err(anyhow!("TCP admission deadline expired"));
                }
                event = events.recv() => {
                    match event {
                        Ok((routing, payload)) => {
                            let deliver = match &routing {
                                ClientRouting::Broadcast => true,
                                ClientRouting::BroadcastExcept {
                                    connection_id: excluded,
                                } => excluded.as_str() != connection_id.as_str(),
                                ClientRouting::RosterSubscribers => {
                                    roster_subscribed.load(std::sync::atomic::Ordering::SeqCst)
                                }
                            };
                            if deliver {
                                saw_socket_traffic = true;
                                if let Err(error) =
                                    deadline_write(write_deadline, write_line(&mut writer, &payload))
                                        .await
                                {
                                    // An event-write failure exits through the shared cleanup below.
                                    break 'serve Err(error);
                                }
                            }
                        }
                        // A lagged receiver means the ring dropped this many events for THIS
                        // connection: the loss is the defined backpressure, but never invisible —
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            self.log_line(&format!(
                                "client {connection_id} lagged on the event ring: {skipped} events dropped"
                            ));
                        }
                        Err(broadcast::error::RecvError::Closed) => break 'serve Ok(()),
                    }
                }
            }
        };
        // Only the connection that accepted the shutdown may run the stop pass from this
        // fallback: another client disconnecting in the response window must not preempt the
        // acknowledgement. Every exit path lands here, including the write failures.
        self.retire_client_dispatches(&mut dispatch_rx, &connection_id)
            .await;
        // Detach from every attached session on disconnect (a TUI exit does not
        // stop the session). The registry entries go first — no session event may
        // be enqueued for a connection whose loop has exited.
        attached.detach_all(&self.session_subscribers);
        let attached_sessions = attached.session_ids();
        for active_session_id in &attached_sessions {
            if let Ok(resident) = self.registry.resolve(active_session_id).await {
                let payload = json!({ "type": "detach", "clientId": effective_client_id.lock().unwrap().clone() });
                let _ = self
                    .route_command_typed(
                        &resident,
                        "detach",
                        payload,
                        ROUTE_TIMEOUT_MS,
                        RouteAdmission::SupervisorInternal,
                    )
                    .await;
            }
        }
        // The disconnect's pause-lease cleanup: in-flight acquisitions invalidate, every held
        // lease releases, and waiting prompt admissions cancel with the TS cancellation error.
        self.release_all_client_pauses(&connection).await;
        connection.prompt_admissions.cancel_all_waiting();
        served
    }

    /// Retire a connection's response path before its asynchronous cleanup.
    async fn retire_client_dispatches(
        self: &Arc<Self>,
        dispatch_rx: &mut tokio::sync::mpsc::Receiver<(Vec<Outbound>, bool)>,
        connection_id: &str,
    ) {
        // Cleanup below awaits worker replies. A shutdown that claims this
        // connection later must fail its send and run the owner fallback,
        // rather than successfully enqueueing into a loop that has exited.
        dispatch_rx.close();
        self.start_shutdown_if_owner(connection_id).await;
    }

    /// The accepted-shutdown fallback on a connection's exit: only the
    /// connection that accepted the shutdown may start the stop pass, so
    /// another client disconnecting in the response window cannot preempt
    /// the acknowledgement.
    async fn start_shutdown_if_owner(self: &Arc<Self>, connection_id: &str) {
        let is_shutdown_owner =
            self.shutdown_owner.lock_or_recover().as_deref() == Some(connection_id);
        if is_shutdown_owner
            && self.shutting_down.load(Ordering::SeqCst)
            && !self.accept_exit.load(Ordering::SeqCst)
        {
            self.ensure_shutdown_started().await;
        }
    }

    /// Whether any live connection still speaks for `client_id` (one
    /// process may hold several connections).
    fn client_connected(&self, client_id: &str) -> bool {
        self.client_connections
            .lock_or_recover()
            .values()
            .any(|effective| *effective.lock_or_recover() == client_id)
    }

    /// TS `scheduleOwnedWorkerCleanupForClient`.
    async fn schedule_owned_worker_cleanup_for_client(self: &Arc<Self>, client_id: &str) {
        for resident in self.registry.list().await {
            let owner = resident.descriptor.lock().await.owner_client_id.clone();
            if owner.as_deref() == Some(client_id) {
                self.schedule_owned_worker_cleanup(&resident).await;
            }
        }
    }

    /// Stop a client-owned worker [`OWNED_WORKER_DISCONNECT_GRACE`] after
    /// its owner's last connection closed (TS `scheduleOwnedWorkerCleanup`).
    /// A later arm replaces a pending timer; an owner connected at expiry
    /// keeps the worker.
    pub(super) async fn schedule_owned_worker_cleanup(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
    ) {
        let owner = resident.descriptor.lock().await.owner_client_id.clone();
        let Some(owner) = owner else { return };
        if self.client_connected(&owner) {
            return;
        }
        let supervisor = Arc::clone(self);
        let timer_resident = Arc::clone(resident);
        let deadline = tokio::time::Instant::now() + OWNED_WORKER_DISCONNECT_GRACE;
        let task = tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            // Clear this timer's own handle first, so a later arm can only
            // abort a sleeping timer, never a stop in progress. A newer arm's
            // handle in the slot means this timer was replaced (and aborted).
            {
                let mut slot = timer_resident.owner_cleanup.lock_or_recover();
                if slot.as_ref().map(tokio::task::AbortHandle::id) != Some(tokio::task::id()) {
                    return;
                }
                slot.take();
            }
            if supervisor.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            if supervisor.client_connected(&owner) {
                return;
            }
            if timer_resident
                .descriptor
                .lock()
                .await
                .owner_client_id
                .as_deref()
                != Some(owner.as_str())
            {
                return;
            }
            // Skip if the worker was stopped or replaced since the arm.
            let Some(current) = supervisor.registry.get(&timer_resident.worker_id).await else {
                return;
            };
            if !Arc::ptr_eq(&current, &timer_resident) {
                return;
            }
            // Descriptor and registry reads can yield while the owner
            // reconnects. Recheck immediately before claiming the stop.
            if supervisor.client_connected(&owner) {
                return;
            }
            match supervisor.stop_worker(&timer_resident).await {
                Ok(()) => supervisor.log_line(&format!(
                    "stopped client-owned worker {} after its owner {owner} disconnected",
                    timer_resident.worker_id
                )),
                Err(error) => supervisor.log_line(&format!(
                    "could not clean up client-owned worker {}: {error:#}",
                    timer_resident.worker_id
                )),
            }
        });
        let previous = resident
            .owner_cleanup
            .lock_or_recover()
            .replace(task.abort_handle());
        if let Some(previous) = previous {
            previous.abort();
        }
    }

    /// Handle one client command line: returns outbound lines in order and
    /// whether this client connection should stop.
    #[expect(
        clippy::too_many_arguments,
        reason = "the per-connection stream sender rides the same context bundle (lint budget +1)"
    )]
    async fn dispatch_client(
        self: &Arc<Self>,
        line: &str,
        effective_client_id: &Arc<std::sync::Mutex<String>>,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        roster_subscribed: &Arc<std::sync::atomic::AtomicBool>,
        connection: &Arc<crate::input_pause_lease::ClientConnectionState>,
        connection_id: &str,
        stream: &tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>,
    ) -> (Vec<Outbound>, bool) {
        let envelope = match parse_supervisor_command_line(line) {
            Ok(envelope) => envelope,
            Err(error) => {
                let id = salvage_id(line);
                // TS has two failure spellings: envelope/protocol failures answer
                // `command: "parse"`, while a known envelope holding an unknown or
                // malformed command type echoes that type.
                let salvaged_type = salvage_command_type(line);
                let type_name = if matches!(
                    error,
                    EnvelopeParseError::UnknownCommand(_) | EnvelopeParseError::Invalid(_)
                ) {
                    salvaged_type.as_deref().unwrap_or("parse")
                } else {
                    "parse"
                };
                return (
                    vec![Outbound::Line(response_line(&response_failure(
                        id.as_deref(),
                        type_name,
                        &error.to_string(),
                        None,
                    )))],
                    false,
                );
            }
        };
        let command_id = envelope.id.clone();
        // THE REQUEST'S OWN CLIENT ID, captured at parse time: the shutdown
        // attribution must name the client that SENT the shutdown, not whoever
        // spoke next (an envelope without a clientId rides the sticky id).
        let request_client_id = envelope
            .client_id
            .clone()
            .unwrap_or_else(|| effective_client_id.lock_or_recover().clone());
        if let Some(client_id) = envelope.client_id.clone() {
            *effective_client_id.lock_or_recover() = client_id;
        }
        // A prompt carrying an admissionId reserves it before dispatch (TS parse-time);
        // duplicates and empty ids answer the TS parse errors with `command: "parse"`.
        if let Some(admission_id) = crate::prompt_admission::input_admission_id(&envelope.command) {
            let active_session_id = crate::protocol::command_active_session_id(&envelope.command)
                .unwrap_or_default()
                .to_string();
            if let Err(error) = connection
                .prompt_admissions
                .register(&active_session_id, admission_id)
            {
                return (
                    vec![Outbound::Line(response_line(&response_failure(
                        Some(&command_id),
                        "parse",
                        &error,
                        None,
                    )))],
                    false,
                );
            }
        }
        let type_name = command_type_name(&envelope.command).to_string();
        // Terminal shutdown admission gate: once `shutting_down` has flipped, no later
        // client command may reach a worker (the stop pass may already be retiring it).
        // A worker closing its RLM children as part of its own routed shutdown is
        // the stop pass in motion, not a new client command: refusing it would
        // leave the children running after their parent exits.
        if self.shutting_down.load(Ordering::SeqCst) && !is_child_close_cascade(&envelope.command) {
            return (
                vec![Outbound::Line(response_line(&response_failure(
                    Some(&command_id),
                    &type_name,
                    "Supervisor is shutting down",
                    None,
                )))],
                false,
            );
        }
        // Update-prepare watchdog on any later command (spec §5): an expired marker
        // returns the supervisor to Serving before the command is served.
        if let Some(abort) = self.update_prepare.abort_if_expired(util::now_ms()) {
            self.finish_update_abort(&abort);
        }
        // Admission gate: mutating commands are refused while a prepare transaction is
        // active, except the drain commands during `Draining`.
        let is_update_driver = matches!(
            &envelope.command,
            DaemonCommand::PrepareUpdateRestart { .. } | DaemonCommand::CommitUpdateRestart { .. }
        );
        if !is_update_driver
            && let Some(state) = self.update_prepare.active_state()
            && update_gate_refuses(state, &type_name)
        {
            return (
                vec![Outbound::Line(response_line(&response_failure(
                    Some(&command_id),
                    &type_name,
                    UPDATE_PREPARING_MESSAGE,
                    // The typed `update_restarting` info rides beside the plain message,
                    // so clients can recognize the transient state and wait through it.
                    Some(pa_types::daemon::DaemonErrorInfo::UpdateRestarting),
                )))],
                false,
            );
        }
        // Mutating commands count against the prepare transaction's drain.
        let mutating =
            !is_update_driver && pa_types::daemon::is_daemon_mutating_command(&type_name);
        if mutating {
            self.mutation_drain.begin();
        }
        let outcome = self
            .execute_parsed_command(
                &envelope.command,
                effective_client_id,
                &request_client_id,
                attached,
                roster_subscribed,
                connection,
                connection_id,
                command_id,
                type_name,
                stream,
            )
            .await;
        if mutating {
            self.mutation_drain.end();
        }
        (
            outcome
                .0
                .into_iter()
                .map(Outbound::Line)
                .collect::<Vec<_>>(),
            outcome.1,
        )
    }
    /// The parsed-command match of [`Self::dispatch_client`], executed under
    /// the mutation-drain latch by that wrapper.
    #[expect(
        clippy::too_many_arguments,
        reason = "the parsed-command match needs the client, its routing and each latch the wrapper holds; a struct would only shuttle them"
    )]
    async fn execute_parsed_command(
        self: &Arc<Self>,
        command: &DaemonCommand,
        effective_client_id: &Arc<std::sync::Mutex<String>>,
        request_client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        roster_subscribed: &Arc<std::sync::atomic::AtomicBool>,
        connection: &Arc<crate::input_pause_lease::ClientConnectionState>,
        connection_id: &str,
        command_id: String,
        type_name: String,
        stream: &tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>,
    ) -> (Vec<Value>, bool) {
        match command {
            DaemonCommand::AckResult { .. } => (Vec::new(), false),
            DaemonCommand::Restart { .. } | DaemonCommand::Shutdown { .. } => {
                // WHO asked: the request's client id and command id land in the daemon log
                // the moment the drain commits, so the client that stopped the daemon is
                // nameable from the log alone. Both values are newline-stripped: a
                // client-chosen id carrying \n must not forge attribution lines.
                let logged_client = request_client_id.replace(['\n', '\r'], " ");
                let logged_command = command_id.replace(['\n', '\r'], " ");
                self.log_line(&format!(
                    "{type_name} requested by client {logged_client} (command {logged_command})"
                ));
                let response = response_success(Some(&command_id), &type_name, None);
                let mut lines = vec![response_line(&response)];
                // daemon_closing goes to every client before the exit.
                let closing = daemon_closing_shutdown_event();
                let _ = self.events.send((
                    ClientRouting::BroadcastExcept {
                        connection_id: connection_id.to_string(),
                    },
                    std::sync::Arc::new(closing.clone()),
                ));
                lines.push(closing);
                // Answer first, then shut down: the client receives the response and
                // daemon_closing before the stop pass can end the process. The gate flips
                // synchronously here, so no create dispatched after the shutdown can slip past it.
                *self.shutdown_owner.lock_or_recover() = Some(connection_id.to_string());
                self.shutting_down.store(true, Ordering::SeqCst);
                (lines, true)
            }
            DaemonCommand::List {
                all,
                cwd,
                session_dir,
                include_remote_mesh,
                ..
            } => {
                let response = self
                    .handle_list(
                        command_id,
                        type_name,
                        *all,
                        cwd.clone(),
                        session_dir.clone(),
                        include_remote_mesh.unwrap_or(false),
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::ListSavedSessions { .. } => {
                let lines = self
                    .handle_saved_session_list(command, &command_id, stream)
                    .await;
                (lines, false)
            }
            DaemonCommand::ListExternalSessions { .. } => {
                let response = self
                    .handle_list_external_sessions(command, &command_id, &type_name)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::ImportExternalSession { .. } => {
                let response = self
                    .handle_import_external_session(command, &command_id, &type_name)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::RosterSubscribe { .. } => {
                roster_subscribed.store(true, std::sync::atomic::Ordering::SeqCst);
                let response = self.handle_roster_subscribe(&command_id, &type_name).await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::RosterUnsubscribe { .. } => {
                roster_subscribed.store(false, std::sync::atomic::Ordering::SeqCst);
                let response = Self::handle_roster_unsubscribe(&command_id, &type_name);
                (vec![response_line(&response)], false)
            }
            DaemonCommand::WorkerIdlePassivation {
                worker_token,
                idle_minutes,
                ..
            } => {
                let response = self
                    .handle_worker_idle_passivation(
                        &command_id,
                        &type_name,
                        worker_token,
                        *idle_minutes,
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::WorkerRosterDelta {
                worker_token,
                summary,
                removed,
                sequence,
                worker_instance_id,
                ..
            } => {
                let response = self
                    .handle_worker_roster_delta(
                        &command_id,
                        &type_name,
                        crate::supervisor_roster::WorkerRosterDelta {
                            worker_token: worker_token.clone(),
                            summary: summary.clone(),
                            removed: removed.clone().unwrap_or_default(),
                            sequence: *sequence,
                            worker_instance_id: worker_instance_id.clone(),
                        },
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::Create { .. } => {
                let client_id = effective_client_id.lock_or_recover().clone();
                match self.handle_create(command, client_id).await {
                    Ok(summary) => (
                        vec![response_line(&response_success(
                            Some(&command_id),
                            &type_name,
                            Some(summary),
                        ))],
                        false,
                    ),
                    Err(error) => {
                        // A typed worker rejection carries its wire info to the client.
                        let (message, error_info) =
                            match error.downcast_ref::<TypedCreateRejection>() {
                                Some(rejection) => (
                                    rejection.message.clone(),
                                    Some(rejection.error_info.clone()),
                                ),
                                None => (error.to_string(), None),
                            };
                        (
                            vec![response_line(&response_failure(
                                Some(&command_id),
                                &type_name,
                                &message,
                                error_info,
                            ))],
                            false,
                        )
                    }
                }
            }
            DaemonCommand::GetDirectWorkerTransport {
                active_session_id, ..
            } => {
                // Direct-attach ticket: a single-use grant for a registered session, handed to
                // the client with the worker's own socket; it stays out of the streaming path.
                let response = self
                    .handle_get_direct_worker_transport(&command_id, &type_name, active_session_id)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::SendMessage { .. } => {
                let client_id = effective_client_id.lock_or_recover().clone();
                let response = self
                    .handle_send_message(&command_id, &client_id, command)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::GetWorkerPeerTransport {
                worker_token,
                target_active_session_id,
                ..
            } => {
                // Worker-to-worker peer ticket: a single-use `worker` grant pushed into
                // the target worker's memory, so the delivery bypasses this route plane.
                let response = self
                    .handle_get_worker_peer_transport(
                        &command_id,
                        &type_name,
                        worker_token,
                        target_active_session_id,
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::WorkerRegister { .. } => {
                // Worker self-registration: rebuilds the roster entry from the worker's
                // own identity instead of routing to a session.
                let response = self
                    .handle_worker_register(&command_id, &type_name, command)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::CommitUpdateRestart { .. } => {
                // The coordinator's commit (spec §5 `Prepared -> Stopping`): consume the
                // prepared transaction, stop the workers in budget, and exit or abandon it.
                self.handle_commit_update_restart(&command_id, &type_name, command)
                    .await
            }
            DaemonCommand::PrepareUpdateRestart { .. } => {
                // The update-flow coordinator's prepare RPC: accepts (or idempotently
                // polls) the supervisor-side prepare transaction (spec §5).
                let response = self
                    .handle_prepare_update_restart(&command_id, &type_name, command)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::UpdateRestoreStatus { .. } => {
                // The boot restore pass's live snapshot (spec §6/§9): the successor
                // coordinator's `Restoring` report polls this for real counts and failures.
                let data = self.restore_status_body();
                (
                    vec![response_line(&response_success(
                        Some(&command_id),
                        &type_name,
                        Some(data),
                    ))],
                    false,
                )
            }
            DaemonCommand::ListPersistentShells { .. } => {
                // The machine-wide persistent shells, each with its assigned session id.
                let agent_dir = self.options.agent_dir.clone();
                let line = crate::persistent_shells::respond(&command_id, &type_name, move || {
                    Ok(Some(
                        json!({ "activities": crate::persistent_shells::shell_rows(&agent_dir) }),
                    ))
                })
                .await;
                (vec![line], false)
            }
            DaemonCommand::TailPersistentShell {
                shell_id, lines, ..
            } => {
                let agent_dir = self.options.agent_dir.clone();
                let (shell_id, lines) = (shell_id.clone(), *lines as usize);
                let line = crate::persistent_shells::respond(&command_id, &type_name, move || {
                    crate::persistent_shells::output_tail(&agent_dir, &shell_id, lines)
                        .map(|tail| tail.map(|tail| json!({ "shellId": shell_id, "tail": tail })))
                })
                .await;
                (vec![line], false)
            }
            DaemonCommand::KillPersistentShell { shell_id, .. } => {
                let agent_dir = self.options.agent_dir.clone();
                let shell_id = shell_id.clone();
                let line = crate::persistent_shells::respond(&command_id, &type_name, move || {
                    crate::persistent_shells::kill_shell(&agent_dir, &shell_id)
                        .map(|known| known.then(|| json!({ "shellId": shell_id })))
                })
                .await;
                (vec![line], false)
            }
            DaemonCommand::Prompt {
                active_session_id, ..
            }
            | DaemonCommand::PromptAndWait {
                active_session_id, ..
            } if input_admission_id(command).is_some_and(|id| !id.is_empty()) => {
                // An admitted prompt: the cancellation checks, the admission-id rewrite,
                // and the owned commit around the routed prompt.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.route_prompt_with_admission(
                    connection,
                    command,
                    &client_id,
                    attached,
                    command_id,
                    type_name,
                    active_session_id,
                )
                .await
            }
            DaemonCommand::CancelPromptAdmission { .. } => {
                // The supervisor's status ladder over the admission registry.
                self.handle_cancel_prompt_admission(connection, command, &command_id, &type_name)
                    .await
            }
            DaemonCommand::CompleteOwnedSession { .. } => {
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_complete_owned_session(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::PromoteOwnedSession { .. } => {
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_promote_owned_session(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::RetryWorker { .. } => {
                // The recovery is a supervisor arm — the worker never sees the command.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_retry_worker(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::AbortCompaction { .. } => {
                // The supervisor answers the abort itself: a wedged worker must not turn
                // the abort into its own 30s route timeout and a loader that never clears.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_abort_compaction(command, &client_id, attached, &command_id, &type_name)
                    .await
            }
            DaemonCommand::AcquireSessionInputPause { .. } => {
                // The supervisor-owned lease path: resolve, rewrite the lease key, forward, record.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_acquire_session_input_pause(
                    connection,
                    command,
                    &client_id,
                    &command_id,
                    &type_name,
                )
                .await
            }
            DaemonCommand::ReleaseSessionInputPause { .. } => {
                self.handle_release_session_input_pause(
                    connection,
                    command,
                    &command_id,
                    &type_name,
                )
                .await
            }
            DaemonCommand::Detach {
                active_session_id, ..
            } => {
                // Detach carries the pause-lease bookkeeping: mark the detaching sessions and
                // bump the epoch BEFORE the routed detach, then release the client's leases.
                let client_id = effective_client_id.lock_or_recover().clone();
                let attached_ids = attached.session_ids();
                let marked = Self::begin_detach_pause_bookkeeping(
                    connection,
                    active_session_id.as_deref(),
                    &attached_ids,
                );
                let outcome = self
                    .route_client_command(
                        command,
                        &client_id,
                        attached,
                        command_id.clone(),
                        type_name.clone(),
                        Some(stream),
                    )
                    .await;
                // A selector that resolves to nothing detaches nothing and still answers success.
                if outcome.0.first().is_some_and(|line| {
                    line.get("success").and_then(Value::as_bool) == Some(false)
                        && line
                            .get("error")
                            .and_then(Value::as_str)
                            .is_some_and(|error| error.starts_with("Unknown active session:"))
                }) {
                    return (
                        vec![response_line(&response_success(
                            Some(&command_id),
                            &type_name,
                            None,
                        ))],
                        false,
                    );
                }
                let succeeded = outcome
                    .0
                    .first()
                    .is_some_and(|line| line.get("success").and_then(Value::as_bool) == Some(true));
                if succeeded {
                    self.release_client_pauses_for_sessions(connection, &marked)
                        .await;
                }
                outcome
            }
            DaemonCommand::Reattach {
                active_session_id,
                target_active_session_id,
                ..
            } => {
                // Reattach clears the detach marks for the reattached sessions (TS
                // reattach arm): a reattached session may acquire pauses again.
                let client_id = effective_client_id.lock_or_recover().clone();
                let outcome = self
                    .route_client_command(
                        command,
                        &client_id,
                        attached,
                        command_id,
                        type_name,
                        Some(stream),
                    )
                    .await;
                let mut cleared = vec![active_session_id.clone(), target_active_session_id.clone()];
                if let Ok(resident) = self.registry.resolve(target_active_session_id).await {
                    cleared.push(resident.worker_id.clone());
                }
                Self::clear_detaching_after_reattach(connection, &cleared);
                outcome
            }
            DaemonCommand::AgentMessagesStatus {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `agent_messages_status`: the first live worker answers,
                // else the TS empty-status object.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_agent_messages_status_broadcast(
                    command,
                    &client_id,
                    &command_id,
                    &type_name,
                )
                .await
            }
            DaemonCommand::ListAgentPeers { .. } => {
                // `list_agent_peers`: the worker-token-authenticated peer roster.
                self.handle_list_agent_peers(command, &command_id, &type_name)
                    .await
            }
            DaemonCommand::RenameSavedSession { .. } => {
                // `rename_saved_session`: reservation ladder, then catalog rename or worker route.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_rename_saved_session(
                    command,
                    &client_id,
                    attached,
                    &command_id,
                    &type_name,
                )
                .await
            }
            DaemonCommand::DeleteSavedSession {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `delete_saved_session`: the supervisor's catalog delete.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_delete_saved_session(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::CronList {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `cron_list`: merge the live workers' jobs with the passive ones.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_cron_list_catalog(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::HeartbeatsList {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `heartbeats_list`: the merged heartbeat catalog.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_heartbeats_list_catalog(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::CronCancel {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `cron_cancel`: the owner-worker search, then the passive
                // store, then the TS error.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_cron_cancel_catalog(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::HeartbeatManage { .. } => {
                // `heartbeat_manage`: passive jobs are managed against their durable store,
                // live ones route to their worker.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_heartbeat_manage_catalog(
                    command,
                    &client_id,
                    attached,
                    &command_id,
                    &type_name,
                )
                .await
            }
            DaemonCommand::CronAdd { .. } => {
                // `cron_add`: the routed add plus the ownership promotion the command may
                // ask for.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_cron_add_catalog(command, &client_id, attached, &command_id, &type_name)
                    .await
            }
            DaemonCommand::HeartbeatSet { .. } => {
                // `heartbeat_set`: the same forward-and-promote path as `cron_add`.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_heartbeat_set_catalog(
                    command,
                    &client_id,
                    attached,
                    &command_id,
                    &type_name,
                )
                .await
            }
            DaemonCommand::AgentMessagesPause {
                active_session_id, ..
            }
            | DaemonCommand::AgentMessagesResume {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less pause/resume: the broadcast to every live worker.
                let client_id = effective_client_id.lock_or_recover().clone();
                self.handle_agent_messages_pause_resume_broadcast(
                    command,
                    &client_id,
                    &command_id,
                    &type_name,
                )
                .await
            }
            command => {
                let client_id = effective_client_id.lock_or_recover().clone();
                self.route_client_command(
                    command,
                    &client_id,
                    attached,
                    command_id,
                    type_name,
                    Some(stream),
                )
                .await
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
