//! Codex WebSocket transport: connections and the per-request event loop.
//!
//! Each connection owns a worker task that holds the socket; requests talk to it over a command
//! channel and receive events over a fresh channel per request.

use std::sync::atomic::{AtomicU64, Ordering};

use futures::stream::SplitStream;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::{CapacityError, ProtocolError};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;

use crate::providers::openai_codex_responses::errors::{
    CodexProtocolError,
    CodexStreamError,
    WEBSOCKET_CLOSE_CODE_ABNORMAL,
    WEBSOCKET_CLOSE_CODE_PROTOCOL,
    WEBSOCKET_CLOSE_CODE_STATUS,
    WEBSOCKET_CLOSE_CODE_TOO_BIG,
    WEBSOCKET_CONNECTION_ENDED_REASON,
    WebSocketTransportError,
};
use crate::providers::openai_codex_responses::session::{CachedConnection, session_state};

pub const OPENAI_BETA_RESPONSES_WEBSOCKETS: &str = "responses_websockets=2026-02-06";
pub(crate) const SESSION_WEBSOCKET_CACHE_TTL_MS: u64 = 5 * 60 * 1000;

#[expect(
    unused_imports,
    reason = "re-exported for consumers of the transport module"
)]
pub use crate::providers::openai_codex_responses::session::{
    clear_continuation,
    close_websocket_sessions,
    is_websocket_sse_fallback_active,
    record_request_stats,
    record_websocket_failure,
    record_websocket_sse_fallback,
    schedule_session_websocket_expiry,
    take_continuation_for,
};

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Command sent to a connection's worker task.
pub(crate) enum WorkerCommand {
    /// Send one `response.create` request; events flow over `events`.
    Send {
        body: String,
        events: mpsc::Sender<WorkerEvent>,
        /// This request's own abort signal. A reused connection outlives the request that opened
        /// it, so the worker races each read against the current request's token, never the
        /// opener's (which fires when that first request's stream is dropped).
        signal: Option<CancellationToken>,
    },
    Close,
}

/// Events a worker forwards to the active request.
pub enum WorkerEvent {
    Event(Value),
    /// Terminal marker after the completion event (Ok) or an error (Err).
    Terminal(Result<(), CodexStreamError>),
}

pub struct ContinuationState {
    pub last_request_body: Value,
    pub last_response_id: String,
    pub last_response_items: Vec<Value>,
    /// Id of the connection whose server-side response state this chain is anchored to.
    pub connection_id: u64,
}

/// Debug counters.
#[derive(Debug, Clone, Default)]
pub struct WebSocketDebugStats {
    pub requests: u64,
    pub connections_created: u64,
    pub connections_reused: u64,
    pub cached_context_requests: u64,
    pub store_true_requests: u64,
    pub full_context_requests: u64,
    pub delta_requests: u64,
    pub last_input_items: u64,
    pub last_delta_input_items: Option<u64>,
    pub last_previous_response_id: Option<String>,
    pub websocket_failures: u64,
    pub sse_fallbacks: u64,
    pub websocket_fallback_active: Option<bool>,
    pub last_websocket_error: Option<String>,
}

fn next_connection_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::SeqCst)
}

/// Port of the TS runtime's (bun) WebSocket connect-failure surface, probe-verified against the TS
/// binary: every connect-phase failure is a plain `Error` whose message is `WebSocket connection to
/// '<url>' failed: <cause>` with the runtime's own cause texts.
fn bun_connect_failure(url: &str, error: &WsError) -> WebSocketTransportError {
    let cause = match error {
        WsError::Io(io) => {
            // tokio-tungstenite surfaces the rustls handshake failure as a plain io error, so on
            // wss URLs any socket failure after the refused connect maps to the runtime's
            // TLS-handshake text.
            if url.starts_with("wss://")
                && !matches!(
                    io.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
                )
            {
                "TLS handshake failed".to_string()
            } else {
                "Failed to connect".to_string()
            }
        }
        WsError::Tls(_) => "TLS handshake failed".to_string(),
        WsError::Http(_) => "Expected 101 status code".to_string(),
        // The runtime checks the status code before the HTTP shape, so a response the transport
        // rejects for its version or method carries the same non-101 text.
        WsError::Protocol(ProtocolError::WrongHttpVersion | ProtocolError::WrongHttpMethod) => {
            "Expected 101 status code".to_string()
        }
        WsError::Protocol(ProtocolError::SecWebSocketAcceptKeyMismatch) => {
            "Mismatch websocket accept header".to_string()
        }
        other => other.to_string(),
    };
    WebSocketTransportError::runtime(format!("WebSocket connection to '{url}' failed: {cause}"))
}

/// Port of the TS runtime's (bun) WebSocket read-failure surface, probe-verified against the TS
/// binary: every socket or frame failure surfaces as a close event composing `WebSocket closed
/// {code} {reason}`. Unprobed violations compose the runtime's protocol-error envelope with the
/// transport's own detail text.
fn bun_read_failure(error: &WsError) -> WebSocketTransportError {
    match error {
        // The transport's EOF-without-close-frame error is the same socket death the runtime
        // reports as the 1006 close event.
        WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => {
            WebSocketTransportError::close(
                WEBSOCKET_CLOSE_CODE_ABNORMAL,
                WEBSOCKET_CONNECTION_ENDED_REASON,
            )
        }
        WsError::Capacity(CapacityError::MessageTooLong { .. }) => {
            WebSocketTransportError::close(WEBSOCKET_CLOSE_CODE_TOO_BIG, "")
        }
        WsError::Io(_)
        | WsError::ConnectionClosed
        | WsError::AlreadyClosed
        | WsError::WriteBufferFull(_)
        | WsError::Capacity(_) => WebSocketTransportError::close(
            WEBSOCKET_CLOSE_CODE_ABNORMAL,
            WEBSOCKET_CONNECTION_ENDED_REASON,
        ),
        WsError::Protocol(ProtocolError::NonZeroReservedBits) => {
            WebSocketTransportError::close(1011, "Compression not implemented yet")
        }
        WsError::Protocol(
            ProtocolError::InvalidOpcode(_)
            | ProtocolError::UnknownDataFrameType(_)
            | ProtocolError::UnknownControlFrameType(_),
        ) => WebSocketTransportError::close(
            WEBSOCKET_CLOSE_CODE_PROTOCOL,
            "Protocol error - unsupported control frame",
        ),
        WsError::Protocol(other) => WebSocketTransportError::close(
            WEBSOCKET_CLOSE_CODE_PROTOCOL,
            &format!("Protocol error - {other}"),
        ),
        other => WebSocketTransportError::close(
            WEBSOCKET_CLOSE_CODE_PROTOCOL,
            &format!("Protocol error - {other}"),
        ),
    }
}

async fn spawn_connection_worker(
    url: &str,
    headers: &[(String, String)],
    signal: Option<CancellationToken>,
) -> Result<(mpsc::Sender<WorkerCommand>, u64), CodexStreamError> {
    let mut request = url.into_client_request().map_err(|error| {
        CodexStreamError::Transport(WebSocketTransportError::runtime(format!(
            "WebSocket connection to '{url}' failed: {error}"
        )))
    })?;
    for (name, value) in headers {
        let name = http::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            CodexStreamError::Transport(WebSocketTransportError::runtime(format!(
                "WebSocket connection to '{url}' failed: Invalid WebSocket header {name}"
            )))
        })?;
        let value = http::HeaderValue::from_str(value).map_err(|_| {
            CodexStreamError::Transport(WebSocketTransportError::runtime(format!(
                "WebSocket connection to '{url}' failed: Invalid WebSocket header value"
            )))
        })?;
        request.headers_mut().insert(name, value);
    }

    if signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(CodexStreamError::Aborted);
    }

    let connect = tokio_tungstenite::connect_async_tls_with_config(
        request,
        None,
        false,
        Some(crate::utils_inner::tls::websocket_connector()),
    );
    let (stream, _response) = match signal.as_ref() {
        Some(signal) => {
            tokio::select! {
                () = signal.cancelled() => return Err(CodexStreamError::Aborted),
                result = connect => result,
            }
        }
        None => connect.await,
    }
    .map_err(|error| CodexStreamError::Transport(bun_connect_failure(url, &error)))?;

    let connection_id = next_connection_id();
    let (command_tx, command_rx) = mpsc::channel::<WorkerCommand>(4);
    tokio::spawn(connection_worker(stream, command_rx));
    Ok((command_tx, connection_id))
}

/// The worker parks between requests so a session can reuse one connection.
async fn connection_worker(stream: WsStream, mut commands: mpsc::Receiver<WorkerCommand>) {
    let (mut sink, mut stream) = stream.split();
    loop {
        let Some(command) = commands.recv().await else {
            return;
        };
        match command {
            WorkerCommand::Close => {
                let _ = sink.close().await;
                return;
            }
            WorkerCommand::Send {
                body,
                events,
                signal,
            } => {
                if sink.send(Message::Text(body.into())).await.is_err() {
                    // A dead socket surfaces through its close event (the TS runtime's send on a
                    // closed socket is a silent no-op; the close event carries the failure).
                    let _ = events
                        .send(WorkerEvent::Terminal(Err(CodexStreamError::Transport(
                            WebSocketTransportError::close(
                                WEBSOCKET_CLOSE_CODE_ABNORMAL,
                                WEBSOCKET_CONNECTION_ENDED_REASON,
                            ),
                        ))))
                        .await;
                    let _ = sink.close().await;
                    return;
                }
                let terminal = read_request_events(&mut stream, &events, signal.as_ref()).await;
                if terminal.is_err() {
                    let _ = events.send(WorkerEvent::Terminal(terminal)).await;
                    let _ = sink.close().await;
                    return;
                }
                let _ = events.send(WorkerEvent::Terminal(terminal)).await;
            }
        }
    }
}

/// Read one request's events until completion, close, or error.
async fn read_request_events(
    stream: &mut SplitStream<WsStream>,
    events: &mpsc::Sender<WorkerEvent>,
    signal: Option<&CancellationToken>,
) -> Result<(), CodexStreamError> {
    let mut saw_completion = false;
    loop {
        if signal.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(CodexStreamError::Aborted);
        }
        let next = stream.next();
        let message = match signal {
            Some(signal) => {
                tokio::select! {
                    () = signal.cancelled() => return Err(CodexStreamError::Aborted),
                    message = next => message,
                }
            }
            None => next.await,
        };
        match message {
            // Peer EOF without a close frame: the runtime fires a close event with code 1006
            // ("Connection ended" in the TS runtime).
            None => {
                return Err(CodexStreamError::Transport(WebSocketTransportError::close(
                    WEBSOCKET_CLOSE_CODE_ABNORMAL,
                    WEBSOCKET_CONNECTION_ENDED_REASON,
                )));
            }
            Some(Ok(Message::Text(text))) => {
                let text = text.as_str().to_string();
                match serde_json::from_str::<Value>(&text) {
                    Ok(event) => {
                        let event_type = event.get("type").and_then(Value::as_str);
                        if matches!(
                            event_type,
                            Some("response.completed" | "response.done" | "response.incomplete")
                        ) {
                            saw_completion = true;
                        }
                        if events.send(WorkerEvent::Event(event)).await.is_err() {
                            // The request consumer is gone (its receiver was dropped); nobody
                            // observes this text.
                            return Err(CodexStreamError::Transport(
                                WebSocketTransportError::runtime("WebSocket request cancelled"),
                            ));
                        }
                        if saw_completion {
                            return Ok(());
                        }
                    }
                    // Port of `parseWebSocket`'s JSON failure: a non-transport protocol error,
                    // thrown without SSE fallback.
                    Err(error) => {
                        return Err(CodexStreamError::Protocol(CodexProtocolError {
                            message: format!("Invalid Codex WebSocket JSON: {error}"),
                            payload: Some(Value::String(text)),
                        }));
                    }
                }
            }
            Some(Ok(Message::Binary(bytes))) => {
                // Codex events are JSON text; binary frames decode as UTF-8.
                let text = String::from_utf8_lossy(&bytes).to_string();
                match serde_json::from_str::<Value>(&text) {
                    Ok(event) => {
                        if events.send(WorkerEvent::Event(event)).await.is_err() {
                            return Err(CodexStreamError::Transport(
                                WebSocketTransportError::runtime("WebSocket request cancelled"),
                            ));
                        }
                    }
                    Err(error) => {
                        return Err(CodexStreamError::Protocol(CodexProtocolError {
                            message: format!("Invalid Codex WebSocket JSON: {error}"),
                            payload: Some(Value::String(text)),
                        }));
                    }
                }
            }
            Some(Ok(Message::Close(close))) => {
                if saw_completion {
                    return Ok(());
                }
                // A close frame without a status code surfaces as the runtime's 1005 close event
                // (probe-verified).
                let error = match close {
                    Some(frame) => {
                        WebSocketTransportError::close(u16::from(frame.code), frame.reason.as_str())
                    }
                    None => WebSocketTransportError::close(WEBSOCKET_CLOSE_CODE_STATUS, ""),
                };
                return Err(CodexStreamError::Transport(error));
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
            Some(Err(error)) => {
                return Err(CodexStreamError::Transport(bun_read_failure(&error)));
            }
        }
    }
}

/// A session-acquired connection handle.
pub struct AcquiredConnection {
    worker: mpsc::Sender<WorkerCommand>,
    pub session_id: Option<String>,
    pub reused: bool,
    /// A cache entry backs this connection (continuation is possible).
    pub cached: bool,
    pub connection_id: u64,
}

impl AcquiredConnection {
    /// Send the `response.create` request and return the event channel.
    pub async fn send_request(
        &self,
        body: &Value,
        signal: Option<CancellationToken>,
    ) -> Result<mpsc::Receiver<WorkerEvent>, CodexStreamError> {
        if signal
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(CodexStreamError::Aborted);
        }
        let mut request = body.clone();
        request["type"] = Value::String("response.create".to_string());
        let (event_tx, event_rx) = mpsc::channel(64);
        self.worker
            .send(WorkerCommand::Send {
                body: request.to_string(),
                events: event_tx,
                signal,
            })
            .await
            .map_err(|_| {
                // The worker (socket) is gone; in the TS the socket's close event would surface
                // with the 1006 close text.
                CodexStreamError::Transport(WebSocketTransportError::close(
                    WEBSOCKET_CLOSE_CODE_ABNORMAL,
                    WEBSOCKET_CONNECTION_ENDED_REASON,
                ))
            })?;
        Ok(event_rx)
    }

    /// Ask the worker to close the socket.
    pub async fn close(&self) {
        let _ = self.worker.send(WorkerCommand::Close).await;
    }
}

/// Reuse the session's idle connection when possible, otherwise open a fresh connection (cached per
/// session).
pub async fn acquire_websocket(
    url: &str,
    headers: &[(String, String)],
    session_id: Option<&str>,
    signal: Option<CancellationToken>,
) -> Result<AcquiredConnection, CodexStreamError> {
    let Some(session_id) = session_id else {
        // No session: uncached one-shot connection, closed after the request.
        let (worker, connection_id) = spawn_connection_worker(url, headers, signal).await?;
        return Ok(AcquiredConnection {
            worker,
            session_id: None,
            reused: false,
            cached: false,
            connection_id,
        });
    };

    let cached_worker = {
        let mut state = session_state().lock().ok();
        match state
            .as_mut()
            .and_then(|state| state.connections.get_mut(session_id))
        {
            Some(entry) if !entry.busy => {
                entry.busy = true;
                entry.expiry_generation += 1;
                Some((entry.worker.clone(), entry.connection_id))
            }
            _ => None,
        }
    };
    if let Some((worker, connection_id)) = cached_worker {
        return Ok(AcquiredConnection {
            worker,
            session_id: Some(session_id.to_string()),
            reused: true,
            cached: true,
            connection_id,
        });
    }

    // Fresh connection: cache it for the session unless an entry is busy.
    let entry_busy = session_state().lock().is_ok_and(|state| {
        state
            .connections
            .get(session_id)
            .is_some_and(|entry| entry.busy)
    });
    let (worker, connection_id) = spawn_connection_worker(url, headers, signal).await?;

    let cached = if entry_busy {
        false
    } else {
        let Ok(mut state) = session_state().lock() else {
            return Ok(AcquiredConnection {
                worker,
                session_id: Some(session_id.to_string()),
                reused: false,
                cached: false,
                connection_id,
            });
        };
        state.connections.insert(
            session_id.to_string(),
            CachedConnection {
                worker: worker.clone(),
                busy: true,
                continuation: None,
                expiry_generation: 0,
                connection_id,
            },
        );
        true
    };

    Ok(AcquiredConnection {
        worker,
        session_id: Some(session_id.to_string()),
        reused: false,
        cached,
        connection_id,
    })
}

pub async fn release_connection(
    connection: AcquiredConnection,
    keep: bool,
    continuation: Option<ContinuationState>,
) {
    let session_id = connection.session_id.clone();
    let Some(session_id) = session_id else {
        // Uncached connections always close after the request.
        connection.close().await;
        return;
    };
    if !keep {
        close_websocket_sessions(Some(&session_id));
        return;
    }
    let matched = match session_state().lock() {
        Ok(mut state) => match state.connections.get_mut(&session_id) {
            Some(entry) if entry.connection_id == connection.connection_id => {
                entry.busy = false;
                entry.continuation = continuation;
                true
            }
            _ => false,
        },
        Err(_) => false,
    };
    if matched {
        schedule_session_websocket_expiry(&session_id);
    } else {
        connection.close().await;
    }
}

/// Compute the continuation delta (input items beyond the cached baseline) for an
/// otherwise-identical request body.
pub fn get_cached_websocket_input_delta(
    body: &Value,
    continuation: &ContinuationState,
) -> Option<Vec<Value>> {
    let strip = |value: &Value| -> Value {
        let mut stripped = value.clone();
        if let Some(map) = stripped.as_object_mut() {
            map.remove("input");
            map.remove("previous_response_id");
        }
        stripped
    };
    if strip(body) != strip(&continuation.last_request_body) {
        return None;
    }
    let current_input = body.get("input").and_then(Value::as_array).cloned()?;
    let last_input = continuation
        .last_request_body
        .get("input")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut baseline = last_input;
    baseline.extend(continuation.last_response_items.iter().cloned());
    if current_input.len() < baseline.len() {
        return None;
    }
    let prefix = &current_input[..baseline.len()];
    if prefix != baseline.as_slice() {
        return None;
    }
    Some(current_input[baseline.len()..].to_vec())
}

pub fn build_cached_websocket_request_body(
    continuation: Option<&ContinuationState>,
    body: &Value,
    connection_id: u64,
) -> Value {
    let Some(continuation) = continuation else {
        return body.clone();
    };
    // Continuations are anchored to the connection that produced the response; a different socket
    // cannot resolve their previous_response_id.
    if continuation.connection_id != connection_id {
        return body.clone();
    }
    let delta = get_cached_websocket_input_delta(body, continuation);
    match delta {
        Some(delta) if !continuation.last_response_id.is_empty() => {
            let mut request = body.clone();
            request["previous_response_id"] = json!(continuation.last_response_id);
            request["input"] = Value::Array(delta);
            request
        }
        _ => body.clone(),
    }
}
