#[cfg(unix)]
use std::sync::Arc;
use std::time::Duration;

#[cfg(unix)]
use pa_types::daemon::DaemonWorkerDescriptor;
#[cfg(unix)]
use pa_types::platform::transport::TransportStream;
#[cfg(unix)]
use serde_json::json;
use tokio::io::AsyncBufReadExt as _;

#[cfg(unix)]
use super::*;
#[cfg(unix)]
use crate::supervisor::SupervisorOptions;

/// A response-write failure can retire the serve loop while an accepted
/// shutdown task has not claimed its owner yet. Keep the receiver alive
/// through that cleanup window, then release the real shutdown dispatch.
#[tokio::test]
async fn a_late_shutdown_cannot_send_into_a_retired_client_queue() {
    let dir = tempfile::TempDir::new().unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            tcp_port: None,
            tcp_bind_host: None,
            remote_agent_mesh: None,
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: dir.path().join("agent"),
        })
        .expect("supervisor"),
    );
    let (dispatch_tx, mut dispatch_rx) = tokio::sync::mpsc::channel(1);
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let late_dispatch = {
        let supervisor = Arc::clone(&supervisor);
        tokio::spawn(async move {
            release_rx.await.expect("release the in-flight dispatch");
            let effective = Arc::new(std::sync::Mutex::new("shutdown-client".to_string()));
            let (targeted_tx, _targeted_rx) = tokio::sync::mpsc::channel(1);
            let attached =
                subscribers::ClientSubscriptions::new("shutdown-client".to_string(), targeted_tx);
            let roster = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let connection = Arc::new(crate::input_pause_lease::ClientConnectionState::new());
            let command = json!({
                "type": "command", "id": "late-stop",
                "protocol": { "name": "prime-agent.daemon", "version": 7 },
                "command": { "type": "shutdown", "force": true }
            })
            .to_string();
            let (lines, stop) = supervisor
                .dispatch_client(
                    &command,
                    &effective,
                    &attached,
                    &roster,
                    &connection,
                    "shutdown-client",
                    &dispatch_tx,
                )
                .await;
            assert!(stop, "the real shutdown dispatch accepted the stop");
            let rejected = dispatch_tx.send((lines, stop)).await.is_err();
            if rejected {
                supervisor.start_shutdown_if_owner("shutdown-client").await;
            }
            rejected
        })
    };
    assert!(supervisor.shutdown_owner.lock().unwrap().is_none());
    supervisor
        .retire_client_dispatches(&mut dispatch_rx, "shutdown-client")
        .await;
    assert!(!supervisor.accept_exit.load(Ordering::SeqCst));
    release_tx.send(()).expect("resume the in-flight shutdown");
    let rejected = tokio::time::timeout(Duration::from_secs(5), late_dispatch)
        .await
        .expect("late dispatch settles")
        .expect("late dispatch task");
    assert!(
        rejected,
        "a retired response queue accepted the shutdown bundle"
    );
    assert!(supervisor.shutting_down.load(Ordering::SeqCst));
    assert!(supervisor.shutdown_started.load(Ordering::SeqCst));
    assert!(
        supervisor.accept_exit.load(Ordering::SeqCst),
        "the failed-send fallback completed the stop pass"
    );
    // The caller still owns the receiver during this cleanup window.
    assert!(dispatch_rx.recv().await.is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn a_shutdown_request_logs_its_client() {
    let dir = tempfile::TempDir::new().unwrap();
    let options = SupervisorOptions {
        tcp_port: None,
        tcp_bind_host: None,
        remote_agent_mesh: None,
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let log_path = crate::paths::daemon_log_path(&options.socket_path, &options.agent_dir);
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
    let connection = {
        let supervisor = Arc::clone(&supervisor);
        let stream: Box<dyn TransportStream> = Box::new(server_side);
        tokio::spawn(async move {
            supervisor
                .handle_client(stream, crate::supervisor::ClientTrust::Local)
                .await
        })
    };
    // The greeting arrives before the loop reads: consume it first.
    let (client_read, mut client_write) = client_side.into_split();
    let mut client = BufReader::new(client_read);
    let mut hello = String::new();
    client.read_line(&mut hello).await.expect("hello line");
    assert!(
        hello.contains("\"type\":\"daemon_hello\""),
        "the greeting: {hello}"
    );
    let envelope = json!({
        "type": "command",
        "id": "installer-stop",
        "protocol": {"name": "prime-agent.daemon", "version": 7},
        "clientId": "install-rust-sh",
        "command": {"type": "shutdown", "force": true, "id": "installer-stop"},
    });
    client_write
        .write_all((serde_json::to_string(&envelope).unwrap() + "\n").as_bytes())
        .await
        .expect("send the shutdown envelope");
    // The drain commits synchronously with the log line, so the log is the wait
    // point; the response and daemon_closing follow on their own schedule.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let log = loop {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if log.contains("shutdown requested by client") {
            break log;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the shutdown request was never logged; log: {log}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        log.contains("shutdown requested by client install-rust-sh (command installer-stop)"),
        "the log names the requesting client and its command: {log}"
    );
    connection.abort();
}

/// Upstream #830: a local (unix-socket) client that streams bytes without a newline is cut at
/// the local line cap instead of growing the supervisor's memory without limit.
#[cfg(unix)]
#[tokio::test]
async fn a_local_client_line_past_the_cap_closes_the_connection() {
    let dir = tempfile::TempDir::new().unwrap();
    let options = SupervisorOptions {
        tcp_port: None,
        tcp_bind_host: None,
        remote_agent_mesh: None,
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let log_path = crate::paths::daemon_log_path(&options.socket_path, &options.agent_dir);
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    supervisor.pin_local_line_cap_for_tests(1024);
    let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
    let connection = {
        let supervisor = Arc::clone(&supervisor);
        let stream: Box<dyn TransportStream> = Box::new(server_side);
        tokio::spawn(async move {
            supervisor
                .handle_client(stream, crate::supervisor::ClientTrust::Local)
                .await
        })
    };
    let (client_read, mut client_write) = client_side.into_split();
    let mut client = BufReader::new(client_read);
    let mut hello = String::new();
    client.read_line(&mut hello).await.expect("hello line");
    client_write
        .write_all(&[b'x'; 4096])
        .await
        .expect("send the unterminated stream");
    let outcome = tokio::time::timeout(Duration::from_secs(10), connection)
        .await
        .expect("the connection closes at the cap instead of buffering")
        .expect("connection task")
        .map_err(|error| error.to_string());
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert_eq!(
        (
            outcome,
            log.contains("Refused local command line longer than 1024 bytes")
        ),
        (
            Err("local command line exceeded the length bound".to_string()),
            true
        )
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_lagged_client_event_stream_is_logged() {
    use tokio::io::AsyncReadExt as _;
    let dir = tempfile::TempDir::new().unwrap();
    let options = SupervisorOptions {
        tcp_port: None,
        tcp_bind_host: None,
        remote_agent_mesh: None,
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let log_path = crate::paths::daemon_log_path(&options.socket_path, &options.agent_dir);
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
    // The write half stays held so the connection's writes fail only when the test ends.
    let (client_read, _client_write) = client_side.into_split();
    let connection = {
        let supervisor = Arc::clone(&supervisor);
        let stream: Box<dyn TransportStream> = Box::new(server_side);
        tokio::spawn(async move {
            supervisor
                .handle_client(stream, crate::supervisor::ClientTrust::Local)
                .await
        })
    };
    // The handshake greeting arrives before the loop's first poll.
    let mut client = BufReader::new(client_read);
    let mut hello = String::new();
    client.read_line(&mut hello).await.expect("hello line");
    assert!(
        hello.contains("\"type\":\"daemon_hello\""),
        "the greeting: {hello}"
    );
    // The greeting is written BEFORE the loop subscribes to the event ring, so the
    // flood waits for the subscription — sends into a receiver-less ring are dropped.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while supervisor.events.receiver_count() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the connection loop never subscribed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Flood the ring past its capacity with frames too big for the client's socket
    // buffer: the loop parks in its event write and its receiver falls out of the
    let capacity = crate::backpressure::EVENT_RING_CAPACITY;
    let padding = "x".repeat(2048);
    let flood = capacity + 2048;
    for index in 0..flood {
        let _ = supervisor.events.send((
            ClientRouting::Broadcast,
            std::sync::Arc::new(json!({
                "type": "session_event", "index": index, "padding": padding
            })),
        ));
    }
    // Drain the parked connection while watching for the log line: the loop unparks
    // as the reader frees the buffer, and its next event read reports the dropped span.
    let mut buffer = vec![0u8; 64 * 1024];
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let log = loop {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if log.contains("lagged on the event ring") {
            break log;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the lagged drain was never logged; log: {log}"
        );
        match tokio::time::timeout(Duration::from_millis(150), client.read(&mut buffer)).await {
            Ok(Ok(_) | Err(_)) => {}
            Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    };
    let line = log
        .lines()
        .rev()
        .find(|line| line.contains("lagged on the event ring"))
        .expect("the lag line");
    assert!(
        line.contains("events dropped"),
        "the log names the dropped count: {line}"
    );
    connection.abort();
}

// One real connection speaking for `client_id`, driven through its
// first response so the envelope id is the connection's effective
// id before it closes. "Closed" = drop the write half (EOF) and
// await the connection task, which runs the disconnect cleanup.
async fn connect_as(
    supervisor: &Arc<Supervisor>,
    client_id: &str,
) -> (
    tokio::task::JoinHandle<Result<()>>,
    tokio::net::unix::OwnedWriteHalf,
) {
    let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
    let connection = {
        let supervisor = Arc::clone(supervisor);
        let stream: Box<dyn TransportStream> = Box::new(server_side);
        tokio::spawn(async move {
            supervisor
                .handle_client(stream, crate::supervisor::ClientTrust::Local)
                .await
        })
    };
    let (client_read, mut client_write) = client_side.into_split();
    let mut client = BufReader::new(client_read);
    let mut hello = String::new();
    client.read_line(&mut hello).await.expect("hello line");
    let envelope = json!({
        "type": "command",
        "id": format!("{client_id}-command"),
        "protocol": {"name": "prime-agent.daemon", "version": 7},
        "clientId": client_id,
        "command": {"type": "roster_unsubscribe", "id": format!("{client_id}-command")},
    });
    client_write
        .write_all((serde_json::to_string(&envelope).unwrap() + "\n").as_bytes())
        .await
        .expect("send the id envelope");
    let mut response = String::new();
    client.read_line(&mut response).await.expect("the response");
    assert!(
        response.contains("\"success\":true"),
        "the roster_unsubscribe response: {response}"
    );
    (connection, client_write)
}

/// Reconnecting while an expired timer waits on the descriptor must
/// prevent a stop. The first connectivity check already happened when
/// the slot clears, but the descriptor read can yield to a new client.
#[cfg(unix)]
#[tokio::test]
async fn reconnect_during_expired_cleanup_keeps_owned_worker() {
    let dir = tempfile::TempDir::new().unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            tcp_port: None,
            tcp_bind_host: None,
            remote_agent_mesh: None,
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: dir.path().join("agent"),
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
        "version": 2,
        "workerId": "w-reconnect",
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "token",
        "rootActiveSessionId": "w-reconnect",
        "ownerClientId": "acp:reconnect",
        "createdAt": "t",
        "updatedAt": "t",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-reconnect".to_string(),
        descriptor,
        dir.path().join("w-reconnect.json"),
    );
    supervisor.registry.insert(Arc::clone(&resident)).await;
    let (first, first_write) = connect_as(&supervisor, "acp:reconnect").await;
    drop(first_write);
    first.await.expect("first connection").unwrap();
    assert!(resident.owner_cleanup.lock().unwrap().is_some());

    // Hold the descriptor AFTER arming, while the expired timer passes
    // its first client_connected check and waits to read ownership.
    let guard = resident.descriptor.lock().await;
    tokio::time::pause();
    tokio::time::advance(OWNED_WORKER_DISCONNECT_GRACE + Duration::from_secs(1)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        resident.owner_cleanup.lock().unwrap().is_none(),
        "timer expired"
    );
    let (reconnected, reconnected_write) = connect_as(&supervisor, "acp:reconnect").await;
    drop(guard);
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        supervisor.registry.get("w-reconnect").await.is_some(),
        "reconnected owner keeps worker even when old timer expired"
    );
    assert!(
        resident.descriptor.lock().await.stop_requested_at.is_none(),
        "reconnect must veto the stop tombstone"
    );
    drop(reconnected_write);
    reconnected.await.expect("reconnected connection").unwrap();
}

/// A client-owned worker stops 30 seconds after its owner's LAST
/// connection closes (the TS `scheduleOwnedWorkerCleanup` port): a
/// second connection of the same client id (one process, several
/// connections) keeps the worker, an owner that reconnects inside
/// the grace keeps it, and the stop waits out the full grace instead
/// of firing at the disconnect.
#[cfg(unix)]
#[tokio::test]
async fn a_client_owned_worker_stops_after_its_owner_s_last_connection_closes() {
    let dir = tempfile::TempDir::new().unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            tcp_port: None,
            tcp_bind_host: None,
            remote_agent_mesh: None,
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: dir.path().join("agent"),
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
        "version": 2,
        "workerId": "w-owned",
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "token",
        "rootActiveSessionId": "w-owned",
        "ownerClientId": "acp:1",
        "createdAt": "t",
        "updatedAt": "t",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-owned".to_string(),
        descriptor,
        dir.path().join("w-owned.json"),
    );
    supervisor.registry.insert(Arc::clone(&resident)).await;

    // Phase 1: two connections speak for acp:1; closing one must leave
    // the worker alone while the other still holds the id.
    let (a, a_write) = connect_as(&supervisor, "acp:1").await;
    let (b, b_write) = connect_as(&supervisor, "acp:1").await;
    drop(a_write);
    a.await.expect("connection a's task").unwrap();
    // Phase 2: the last connection closes -> the grace timer is armed.
    drop(b_write);
    b.await.expect("connection b's task").unwrap();
    // Phase 3: the owner reconnects well inside the grace.
    let (c, c_write) = connect_as(&supervisor, "acp:1").await;
    // Phase 4: the timer expires with the reconnected owner live, so
    // it must leave the worker alone.
    tokio::time::pause();
    tokio::time::advance(OWNED_WORKER_DISCONNECT_GRACE + Duration::from_secs(1)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        resident.owner_cleanup.lock().unwrap().is_none(),
        "the expiry ran"
    );
    assert!(
        supervisor.registry.get("w-owned").await.is_some(),
        "the reconnecting owner keeps its worker"
    );
    // Phase 5: the last connection closes with no timer pending, so a
    // fresh grace runs: the worker keeps running a grace-minus-a-
    // second past the disconnect, then stops.
    drop(c_write);
    c.await.expect("connection c's task").unwrap();
    tokio::time::advance(OWNED_WORKER_DISCONNECT_GRACE.saturating_sub(Duration::from_secs(1)))
        .await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        supervisor.registry.get("w-owned").await.is_some(),
        "the worker keeps running inside the grace"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    let stopped = tokio::time::timeout(Duration::from_secs(5), async {
        while supervisor.registry.get("w-owned").await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(stopped.is_ok(), "the owned worker was never stopped");
}

/// A remote peer that authenticates, then stalls its reads, parks the
/// daemon's response write in flow control (a response the peer never
/// reads cannot drain the transport window). The expired arm only
/// fires while the select loop polls, and a write parked inside an
/// arm body never yields to it, so the deadline must cut the parked
/// write itself - otherwise the stalled peer pins its
/// `DAEMON_TCP_MAX_CONNECTIONS` slot past every window (the Bugbot
/// "idle deadline misses blocked writes" round). The idle window is
/// pinned short (the production 10 minutes is pinned by
/// `admission_budgets_pin_the_ts_values`); the response line rides a
/// command id far larger than the duplex pipe, so the write parks the
/// moment it starts and the pinned window must close it.
#[cfg(unix)]
#[tokio::test]
async fn a_stalled_write_is_cut_at_the_admission_deadline() {
    use pa_types::platform::transport::{AsyncReadHalf, AsyncWriteHalf};

    struct DuplexTransport(tokio::io::DuplexStream);
    impl TransportStream for DuplexTransport {
        fn split(self: Box<Self>) -> (Box<dyn AsyncReadHalf>, Box<dyn AsyncWriteHalf>) {
            let (reader, writer) = tokio::io::split(self.0);
            (Box::new(reader), Box::new(writer))
        }
    }

    let dir = tempfile::TempDir::new().unwrap();
    let options = SupervisorOptions {
        tcp_port: None,
        tcp_bind_host: None,
        remote_agent_mesh: None,
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    supervisor.pin_tcp_idle_timeout_for_tests(Duration::from_millis(300));
    // A 64KB duplex pipe: the greeting (<1KB) lands; a response line
    // carrying a ~700KB command id can never fit, so the daemon's
    // response write parks in flow control against the stalled peer.
    let (server_side, mut client_side) = tokio::io::duplex(64 * 1024);
    let connection = {
        let supervisor = Arc::clone(&supervisor);
        let stream: Box<dyn TransportStream> = Box::new(DuplexTransport(server_side));
        tokio::spawn(async move {
            supervisor
                .handle_client(
                    stream,
                    crate::supervisor::ClientTrust::Remote {
                        auth_token: "token".to_string(),
                    },
                )
                .await
        })
    };
    // Authenticate with a `list` whose echoed id dwarfs the pipe: the
    // authenticated line re-arms the idle window, the dispatch answers
    // a response the peer never reads, and the write parks.
    let big_id = "i".repeat(700 * 1024);
    let line = format!(
        "{{\"type\":\"command\",\"id\":\"{big_id}\",\"protocol\":{{\"name\":\"{}\",\"version\":{}}},\"command\":{{\"type\":\"list\"}},\"auth\":{{\"token\":\"token\"}}}}\n",
        crate::protocol::DAEMON_PROTOCOL_NAME,
        crate::protocol::DAEMON_PROTOCOL_VERSION,
    );
    let armed = std::time::Instant::now();
    client_side.write_all(line.as_bytes()).await.unwrap();
    // The pinned window must cut the parked write: the connection
    // resolves closed, instead of parking until this timeout fails.
    let closed = tokio::time::timeout(Duration::from_secs(10), connection)
        .await
        .expect("the idle window must cut the stalled write, not park forever");
    let outcome = closed.expect("the connection task must end");
    assert!(
        outcome.is_err(),
        "a stalled write closes the connection with an error"
    );
    assert!(
        armed.elapsed() <= Duration::from_secs(4),
        "the cut must ride the pinned 300ms window, not another timeout (closed after {:?})",
        armed.elapsed()
    );
}

/// A bundle's per-write renewal must ride the ONE deadline signal the
/// expiry watchdog arms - a private `write_deadline` copy desyncs the
/// write path from the watchdog (the Bugbot "write deadline desyncs
/// from watchdog" round): the watchdog, still armed at the ORIGINAL
/// idle window, fired and exited for good while the bundle's writes
/// kept riding the local copy's renewals, so a later stalled write
/// outlived the window the expired arm committed and - the live-peer
/// harm - the leftover expiry signal dropped a slow-but-live peer at
/// the next select. This drives one saved-catalog [item, progress]
/// bundle (two writes in ONE dispatched arm body) over a paced drain
/// that keeps every write live while crossing the original armed
/// window, then pins that the connection keeps serving afterwards.
#[cfg(unix)]
#[tokio::test]
async fn a_slow_but_live_bundle_survives_crossing_the_armed_window() {
    use pa_types::platform::transport::{AsyncReadHalf, AsyncWriteHalf};
    use tokio::io::AsyncReadExt as _;

    struct DuplexTransport(tokio::io::DuplexStream);
    impl TransportStream for DuplexTransport {
        fn split(self: Box<Self>) -> (Box<dyn AsyncReadHalf>, Box<dyn AsyncWriteHalf>) {
            let (reader, writer) = tokio::io::split(self.0);
            (Box::new(reader), Box::new(writer))
        }
    }

    // Read one newline-terminated frame off the duplex, retaining any
    // bytes read past the newline for the next frame (the daemon is
    // the only writer, so a chunk cannot overrun into a frame that
    // does not exist yet; the retention keeps the drain byte-exact).
    async fn drain_frame(
        stream: &mut tokio::io::DuplexStream,
        carry: &mut Vec<u8>,
    ) -> serde_json::Value {
        loop {
            if let Some(newline) = carry.iter().position(|byte| *byte == b'\n') {
                let mut frame: Vec<u8> = carry.drain(..=newline).collect();
                frame.pop();
                let text = String::from_utf8_lossy(&frame);
                return serde_json::from_str(&text)
                    .unwrap_or_else(|error| panic!("a daemon frame is not JSON: {error}"));
            }
            let mut chunk = vec![0u8; 64 * 1024];
            let read = stream
                .read(&mut chunk)
                .await
                .expect("the client pipe stayed readable");
            assert!(
                read > 0,
                "the daemon closed the connection before the frame arrived"
            );
            carry.extend_from_slice(&chunk[..read]);
        }
    }

    let dir = tempfile::TempDir::new().unwrap();
    let options = SupervisorOptions {
        tcp_port: None,
        tcp_bind_host: None,
        remote_agent_mesh: None,
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    supervisor.pin_tcp_idle_timeout_for_tests(Duration::from_millis(750));
    // One valid saved session in its own scan dir: `list_saved_sessions`
    // streams a per-file [item, progress] bundle - two writes in ONE
    // dispatched arm body, the multi-write surface whose renewal must
    // reach the watchdog.
    let scan_dir = tempfile::TempDir::new().unwrap();
    let mut session = crate::session_store::SessionFile::create("/tmp", None, 0);
    session.append_session_info("slow-live-bundle");
    session.set_path(
        scan_dir
            .path()
            .join(crate::session_store::session_file_name(
                session.session_id(),
            )),
    );
    session.rewrite().unwrap();
    // A 64KB duplex pipe: every catalog frame (each embeds the echoed
    // ~350KB command id) dwarfs it, so each of the bundle's two writes
    // parks until the client drains.
    let (server_side, mut client_side) = tokio::io::duplex(64 * 1024);
    let connection = {
        let supervisor = Arc::clone(&supervisor);
        let stream: Box<dyn TransportStream> = Box::new(DuplexTransport(server_side));
        tokio::spawn(async move {
            supervisor
                .handle_client(
                    stream,
                    crate::supervisor::ClientTrust::Remote {
                        auth_token: "token".to_string(),
                    },
                )
                .await
        })
    };
    let mut carry: Vec<u8> = Vec::new();
    let hello = drain_frame(&mut client_side, &mut carry).await;
    assert_eq!(hello["type"], "daemon_hello", "the greeting: {hello}");
    // The paced-drain schedule (the idle window pinned to 750ms): the
    // item frame drains at t=500ms - live, inside the original window -
    // and the progress frame at t=1000ms - past the original 750ms
    // armed instant, inside the window the item's completion renewed.
    // Every write stays live; the bundle crosses the armed window.
    let envelope = serde_json::json!({
        "type": "command",
        "id": "i".repeat(350 * 1024),
        "protocol": {
            "name": crate::protocol::DAEMON_PROTOCOL_NAME,
            "version": crate::protocol::DAEMON_PROTOCOL_VERSION,
        },
        "command": {
            "type": "list_saved_sessions",
            "cwd": "/tmp",
            "sessionDir": scan_dir.path().to_string_lossy(),
        },
        "auth": { "token": "token" },
    });
    client_side
        .write_all((serde_json::to_string(&envelope).unwrap() + "\n").as_bytes())
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;
    let item = drain_frame(&mut client_side, &mut carry).await;
    assert_eq!(
        item["type"], "session_list_item",
        "the bundle's first write"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let progress = drain_frame(&mut client_side, &mut carry).await;
    assert_eq!(
        progress["type"], "session_list_progress",
        "the bundle's second write"
    );
    // The bundle finished past the original armed window while every
    // write stayed live: a desynced watchdog has already fired and
    // left its expiry signal behind, so the harm lands HERE - the next
    // select must not drop this live peer.
    let completion = drain_frame(&mut client_side, &mut carry).await;
    assert_eq!(
        completion["type"], "session_list_progress",
        "the scan's completion frame after the bundle"
    );
    assert_eq!(
        completion["loaded"], 1,
        "the completion frame reaches the scan's file total"
    );
    let response = drain_frame(&mut client_side, &mut carry).await;
    assert_eq!(response["type"], "response", "the terminal response");
    assert_eq!(response["success"], true, "the catalog answer: {response}");
    // Liveness past the crossed window, the direct live-peer proof: a
    // follow-up command round-trips on the SAME connection.
    let follow_up = serde_json::json!({
        "type": "command",
        "id": "after-the-window",
        "protocol": {
            "name": crate::protocol::DAEMON_PROTOCOL_NAME,
            "version": crate::protocol::DAEMON_PROTOCOL_VERSION,
        },
        "command": { "type": "list" },
        "auth": { "token": "token" },
    });
    client_side
        .write_all((serde_json::to_string(&follow_up).unwrap() + "\n").as_bytes())
        .await
        .expect("the connection stays writable for the follow-up command");
    let after = drain_frame(&mut client_side, &mut carry).await;
    assert_eq!(
        after["type"], "response",
        "a frame after the crossed window"
    );
    assert_eq!(
        after["success"], true,
        "a command answered after the crossed window: {after}"
    );
    connection.abort();
}

/// An RLM parent's sliced `wait_for_child` gives up on a busy child and drops its link
/// connection; the parked `wait_for_idle` it left behind must release the child's
/// in-flight slot with the connection. Leaked slots accumulate one per poll until the
/// bound is full and every route to the child (message delivery, kill, shutdown)
/// times out.
#[cfg(unix)]
#[tokio::test]
async fn a_closed_client_releases_its_parked_wait_slot() {
    use crate::backpressure::WORKER_INFLIGHT_CAPACITY;
    use crate::registry::{ResidentWorker, WorkerRequest};

    let dir = tempfile::TempDir::new().unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            tcp_port: None,
            tcp_bind_host: None,
            remote_agent_mesh: None,
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: dir.path().join("agent"),
        })
        .expect("supervisor"),
    );
    let descriptor: pa_types::daemon::DaemonWorkerDescriptor = serde_json::from_value(json!({
        "version": 2,
        "workerId": "w-busy-child",
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "test",
        "rootActiveSessionId": "w-busy-child",
        "createdAt": "t",
        "updatedAt": "t",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = Arc::new(ResidentWorker::new(
        "w-busy-child".to_string(),
        descriptor,
        dir.path().join("w-busy-child.descriptor.json"),
    ));
    // A child that stays busy: its worker takes the wait and never answers.
    let (cmd_tx, mut cmd_rx) =
        tokio::sync::mpsc::channel::<WorkerRequest>(WORKER_INFLIGHT_CAPACITY);
    resident
        .install_command_channel(resident.begin_connection(), cmd_tx)
        .await;
    supervisor.registry.insert(Arc::clone(&resident)).await;
    resident.transition(crate::registry::WorkerTransition::SessionReady);

    let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
    let connection = {
        let supervisor = Arc::clone(&supervisor);
        let stream: Box<dyn TransportStream> = Box::new(server_side);
        tokio::spawn(async move {
            supervisor
                .handle_client(stream, crate::supervisor::ClientTrust::Local)
                .await
        })
    };
    let (client_read, mut client_write) = client_side.into_split();
    let mut client = BufReader::new(client_read);
    let mut hello = String::new();
    client.read_line(&mut hello).await.expect("hello line");
    let envelope = json!({
        "type": "command",
        "id": "link-0",
        "protocol": {"name": "prime-agent.daemon", "version": 7},
        "command": {
            "type": "wait_for_idle",
            "activeSessionId": "w-busy-child",
            "waitForRlmQuiescence": true,
        },
    });
    client_write
        .write_all((serde_json::to_string(&envelope).unwrap() + "\n").as_bytes())
        .await
        .expect("send the wait");
    let landed = tokio::time::timeout(Duration::from_secs(5), cmd_rx.recv())
        .await
        .expect("the wait reaches the worker")
        .expect("the worker channel stays open");
    assert_eq!(landed.command_type, "wait_for_idle");
    assert_eq!(
        resident.inflight.available_permits(),
        WORKER_INFLIGHT_CAPACITY - 1,
        "the parked wait holds one slot while its client waits"
    );

    // The parent's budget ran out: it drops the connection.
    drop(client);
    drop(client_write);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let released = resident.inflight.available_permits() == WORKER_INFLIGHT_CAPACITY;
        let cleared = resident.pending.lock().await.is_empty();
        if released && cleared {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the abandoned wait still holds the slot (released {released}, reply slot cleared {cleared})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    connection.abort();
}

/// The stop pass flips `shutting_down` before it tells each worker to shut
/// down; a worker's child-close cascade (`rlmCloseReason`) must still reach
/// the supervisor, while a plain client kill is refused.
#[test]
fn the_shutdown_gate_admits_only_child_close_kills() {
    let kill = |rest: serde_json::Map<String, Value>| DaemonCommand::Kill {
        id: None,
        active_session_id: "child".to_string(),
        rest,
    };
    let mut marked = serde_json::Map::new();
    marked.insert("rlmCloseReason".to_string(), json!("shutdown"));
    assert!(is_child_close_cascade(&kill(marked)));
    assert!(!is_child_close_cascade(&kill(serde_json::Map::new())));
}
