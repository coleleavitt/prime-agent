//! Worker -> supervisor link for cross-worker requests. Each command uses
//! an independent JSONL socket so a long-running supervisor request cannot
//! serialize roster and message admission behind its response.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use pa_types::platform::transport::{AsyncReadHalf, AsyncWriteHalf, connect_transport};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::protocol::{DaemonResponse, current_protocol_info};

/// Sentinel for command-level timeouts.
#[derive(Debug, thiserror::Error)]
#[error("supervisor link request timed out")]
struct LinkTimeout;

/// Marker for write-phase failures: the command never reached the supervisor, so a
/// transparent reconnect-and-retry is safe.
#[derive(Debug, thiserror::Error)]
#[error("supervisor link write failed before the request was sent")]
struct LinkWriteFailed;

/// One request/response exchange over the supervisor client socket.
struct LinkClient {
    reader: BufReader<Box<dyn AsyncReadHalf>>,
    writer: Box<dyn AsyncWriteHalf>,
    next_id: u64,
}

impl LinkClient {
    /// Send one command envelope and read the line that answers its id (broadcast lines
    /// are skipped); a write failure is tagged [`LinkWriteFailed`].
    async fn request(&mut self, command: Value, timeout: Duration) -> Result<DaemonResponse> {
        let id = format!("link-{}", self.next_id);
        self.next_id += 1;
        let envelope = json!({
            "type": "command",
            "id": id,
            "protocol": current_protocol_info(),
            "command": command,
        });
        let mut line = serde_json::to_string(&envelope).context("serialize link command")?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|error| anyhow::Error::new(LinkWriteFailed).context(error))?;
        self.writer
            .flush()
            .await
            .map_err(|error| anyhow::Error::new(LinkWriteFailed).context(error))?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let mut line = String::new();
            let read = tokio::time::timeout_at(deadline, self.reader.read_line(&mut line))
                .await
                .map_err(|_| LinkTimeout)?
                .context("supervisor link closed")?;
            if read == 0 {
                return Err(anyhow!("supervisor link closed"));
            }
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(line.trim())
                .with_context(|| format!("invalid link response: {line}"))?;
            if value.get("id").and_then(Value::as_str) == Some(id.as_str()) {
                return serde_json::from_value(value)
                    .map_err(|error| anyhow!("invalid link response: {error}"));
            }
        }
    }
}

/// Supervisor connection endpoint for a daemon worker: each request uses its own
/// socket, so a slow worker cannot block roster or message admission.
pub struct SupervisorLink {
    socket_path: PathBuf,
}

impl SupervisorLink {
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    #[must_use]
    pub fn socket_path(&self) -> &PathBuf {
        &self.socket_path
    }

    /// Send one request over an independent connection (a failed write reconnects once).
    ///
    /// # Errors
    ///
    /// Returns an error when the connect fails, the deadline passes, or the write/read fails.
    pub async fn request(&self, command: Value, timeout: Duration) -> Result<DaemonResponse> {
        // Include connect and the supervisor hello in the caller's deadline:
        // a socket that accepts but never greets must not stall this request.
        let deadline = tokio::time::Instant::now() + timeout;
        tokio::time::timeout_at(deadline, async {
            let mut client = self.connect().await?;
            match client.request(command.clone(), timeout).await {
                Err(error) if error.downcast_ref::<LinkWriteFailed>().is_some() => {
                    self.connect().await?.request(command, timeout).await
                }
                outcome => outcome,
            }
        })
        .await
        .map_err(|_| LinkTimeout)?
    }

    /// Consume the supervisor hello and hand back a live client.
    async fn connect(&self) -> Result<LinkClient> {
        let stream = connect_transport(&self.socket_path)
            .await
            .with_context(|| format!("connect supervisor {}", self.socket_path.display()))?;
        let (reader, writer) = stream.split();
        let mut client = LinkClient {
            reader: BufReader::new(reader),
            writer,
            next_id: 0,
        };
        let mut line = String::new();
        client
            .reader
            .read_line(&mut line)
            .await
            .context("read supervisor hello")?;
        let hello: Value = serde_json::from_str(line.trim())
            .with_context(|| format!("invalid supervisor hello: {line}"))?;
        if hello.get("type").and_then(Value::as_str) != Some("daemon_hello") {
            return Err(anyhow!("supervisor link handshake failed"));
        }
        Ok(client)
    }

    /// Send a request and require a successful response; returns its data.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails or the response reports failure.
    pub async fn request_success(&self, command: Value, timeout: Duration) -> Result<Value> {
        let response = self.request(command, timeout).await?;
        if !response.success {
            return Err(anyhow!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "request failed".to_string())
            ));
        }
        Ok(response.data.unwrap_or(Value::Null))
    }
}
