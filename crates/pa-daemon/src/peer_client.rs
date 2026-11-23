//! The worker-side half of worker-to-worker peer delivery: a one-shot
//! private-frame client for another worker's direct socket. The supervisor
//! mints a single-use `worker` grant; this client burns it and delivers
//! `worker_deliver_message` straight to the target, one round trip then
//! close.

use anyhow::{Context, Result, anyhow};
use pa_types::daemon::DaemonPeerTransportTicket;
use pa_types::platform::transport::connect_transport;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::framing::{DEFAULT_PRIVATE_FRAME_LIMITS, PrivateFrameReader, encode_private_frame};
use crate::peer::PEER_PURPOSE_WORKER;
use crate::protocol::DaemonResponse;

/// One delivery round trip: hello, `peer_auth`, `worker_deliver_message`.
const DELIVERY_TIMEOUT_MS: u64 = 15_000;

/// The outcome of one direct-delivery attempt. The distinction matters
/// because the grant burns on first use: nothing may be retried once the
/// delivery command has been sent.
pub(crate) enum PeerDeliveryOutcome {
    /// The target answered this response (a failure response is final
    /// too - the target refused the delivery). Boxed: the response's
    /// insertion-ordered JSON maps (`preserve_order`, wire parity) would
    /// dwarf the empty variants (`large_enum_variant`).
    Answered(Box<DaemonResponse>),
    /// The link could not be established (connect, hello, or the grant
    /// burn failed at the door): nothing was delivered, a fallback may
    /// take over.
    NotEstablished,
    /// The delivery command was sent but no answer arrived; the delivery
    /// may have landed, so the attempt is final either way.
    Lost,
}

/// Burn the ticket's grant on the target worker's socket and deliver one
/// agent message directly, addressed to the session the ticket's grant is
/// bound to (the supervisor's resolution of the selector).
pub(crate) async fn deliver_message_over_peer_transport(
    ticket: &DaemonPeerTransportTicket,
    message: &str,
    sender: &Value,
    delivery_mode: Option<&str>,
) -> PeerDeliveryOutcome {
    let mut delivery_started = false;
    let future = deliver_once(
        ticket,
        message,
        sender,
        delivery_mode,
        &mut delivery_started,
    );
    match tokio::time::timeout(
        std::time::Duration::from_millis(DELIVERY_TIMEOUT_MS),
        future,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) if delivery_started => PeerDeliveryOutcome::Lost,
        Err(_) => PeerDeliveryOutcome::NotEstablished,
    }
}

async fn deliver_once(
    ticket: &DaemonPeerTransportTicket,
    message: &str,
    sender: &Value,
    delivery_mode: Option<&str>,
    delivery_started: &mut bool,
) -> PeerDeliveryOutcome {
    // Link establishment: connect, hello, and the grant burn. Any failure
    // here means nothing was delivered.
    let Ok(stream) = connect_transport(std::path::Path::new(&ticket.socket_path)).await else {
        return PeerDeliveryOutcome::NotEstablished;
    };
    let (reader, mut writer) = stream.split();
    let mut reader = PrivateFrameReader::new(reader, DEFAULT_PRIVATE_FRAME_LIMITS);
    // Consume the daemon hello (every connection gets one immediately).
    if read_frame(&mut reader).await.is_err() {
        return PeerDeliveryOutcome::NotEstablished;
    }
    // Burn the grant: peer_auth with the `worker` purpose.
    let Ok(auth) = request(
        &mut writer,
        &mut reader,
        "peer_auth",
        &json!({
            "type": "peer_auth",
            "grantId": ticket.grant_id,
            "token": ticket.token,
            "workerInstanceId": ticket.worker_instance_id,
            "purpose": PEER_PURPOSE_WORKER,
        }),
    )
    .await
    else {
        return PeerDeliveryOutcome::NotEstablished;
    };
    if !auth.success {
        return PeerDeliveryOutcome::NotEstablished;
    }
    // Delivery: the command is sent, so every outcome from here is final.
    let mut payload = json!({
        "type": "worker_deliver_message",
        "targetActiveSessionId": ticket.active_session_id,
        "message": message,
        "sender": sender,
    });
    if let Some(mode) = delivery_mode {
        payload["deliveryMode"] = json!(mode);
    }
    // A timeout during the write may still leave a complete frame at the target.
    *delivery_started = true;
    match request(&mut writer, &mut reader, "worker_deliver_message", &payload).await {
        Ok(response) => PeerDeliveryOutcome::Answered(Box::new(response)),
        Err(_) => PeerDeliveryOutcome::Lost,
    }
}

/// One command frame with a fresh request id, then the matching response.
async fn request(
    writer: &mut Box<dyn pa_types::platform::transport::AsyncWriteHalf>,
    reader: &mut PrivateFrameReader<Box<dyn pa_types::platform::transport::AsyncReadHalf>>,
    command_type: &str,
    payload: &Value,
) -> Result<DaemonResponse> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let frame = encode_private_frame(
        &json!({
            "kind": "command",
            "requestId": request_id,
            "commandType": command_type,
        }),
        &serde_json::to_vec(payload).context("serialize peer command")?,
        DEFAULT_PRIVATE_FRAME_LIMITS,
    )?;
    writer
        .write_all(&frame)
        .await
        .context("write peer command")?;
    writer.flush().await?;
    loop {
        let frame = read_frame(reader).await?;
        let matches = frame
            .header
            .get("requestId")
            .and_then(Value::as_str)
            .is_some_and(|id| id == request_id)
            && frame.header.get("outboundType").and_then(Value::as_str) == Some("response");
        if matches {
            let response: DaemonResponse =
                serde_json::from_slice(&frame.payload).context("parse peer response")?;
            return Ok(response);
        }
    }
}

/// Read one private frame; a clean EOF between requests is a broken link.
async fn read_frame(
    reader: &mut PrivateFrameReader<Box<dyn pa_types::platform::transport::AsyncReadHalf>>,
) -> Result<crate::framing::PrivateFrame> {
    reader
        .read_frame()
        .await?
        .ok_or_else(|| anyhow!("peer worker closed the connection"))
}

#[cfg(test)]
mod tests {
    use pa_types::platform::transport::bind_transport;

    use super::*;

    #[tokio::test]
    async fn a_peer_timeout_allows_fallback_only_before_delivery_starts() {
        for after_send in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("worker.sock");
            let listener = bind_transport(&socket).await.unwrap();
            let ticket = serde_json::from_value(json!({
                "purpose": "worker",
                "socketPath": socket,
                "socketIdentity": { "dev": 1, "ino": 1 },
                "workerInstanceId": "worker",
                "activeSessionId": "target",
                "grantId": "grant",
                "token": "token",
                "expiresAt": "2026-01-01T00:00:30.000Z",
            }))
            .unwrap();
            let send = tokio::spawn(async move {
                deliver_message_over_peer_transport(&ticket, "hello", &json!({}), None).await
            });
            let (reader, mut writer) = listener.accept().await.unwrap().split();
            if after_send {
                let limits = DEFAULT_PRIVATE_FRAME_LIMITS;
                let hello = encode_private_frame(
                    &json!({ "kind": "outbound", "outboundType": "daemon_hello" }),
                    b"{}",
                    limits,
                )
                .unwrap();
                writer.write_all(&hello).await.unwrap();
                let mut reader = PrivateFrameReader::new(reader, limits);
                let auth = read_frame(&mut reader).await.unwrap();
                let request_id = auth.header["requestId"].as_str().unwrap();
                let response =
                    crate::protocol::response_success(Some(request_id), "peer_auth", None);
                let frame = encode_private_frame(
                    &json!({ "outboundType": "response", "requestId": request_id }),
                    &serde_json::to_vec(&response).unwrap(),
                    limits,
                )
                .unwrap();
                writer.write_all(&frame).await.unwrap();
                let delivery = read_frame(&mut reader).await.unwrap();
                assert_eq!(delivery.header["commandType"], "worker_deliver_message");
            }
            tokio::time::pause();
            tokio::time::advance(std::time::Duration::from_millis(DELIVERY_TIMEOUT_MS)).await;
            let outcome = send.await.unwrap();
            tokio::time::resume();
            assert!(matches!(
                (after_send, outcome),
                (false, PeerDeliveryOutcome::NotEstablished) | (true, PeerDeliveryOutcome::Lost)
            ));
        }
    }
}
