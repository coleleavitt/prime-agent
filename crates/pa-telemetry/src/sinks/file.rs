//! Local JSONL mirror sink: everything emitted, written where the user can
//! read it. One JSON object per line at `<agentDir>/telemetry.jsonl`, rotated
//! to `.1` at the size cap.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use anyhow::{Context, Result};
use serde_json::json;

use crate::event::TelemetryEvent;
use crate::sink::{SinkOutcome, TelemetrySink};

/// Default rotation cap: 5 MiB.
pub const DEFAULT_MAX_BYTES: u64 = 5 * 1024 * 1024;
const FILE_NAME: &str = "telemetry.jsonl";

/// Appends each event as one JSONL line: `{"name", "timestamp",
/// "distinct_id", "properties"}`. The transparency mirror: shows exactly
/// what telemetry would leave the machine.
#[derive(Debug, Clone)]
pub struct FileSink {
    path: PathBuf,
    max_bytes: u64,
}

impl FileSink {
    /// Mirror at `<agentDir>/telemetry.jsonl` with the default 5 MiB cap.
    #[must_use]
    pub fn new(agent_dir: &Path) -> Self {
        Self {
            path: agent_dir.join(FILE_NAME),
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }

    /// Current mirror file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    async fn write_batch(&self, install_id: &str, events: Vec<TelemetryEvent>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        self.rotate_if_needed().await?;
        let mut payload = String::new();
        for event in &events {
            let mut value = event.to_value();
            value["distinct_id"] = json!(install_id);
            payload.push_str(&value.to_string());
            payload.push('\n');
        }
        self.append(&payload).await
    }

    async fn rotate_if_needed(&self) -> Result<()> {
        let size = match tokio::fs::metadata(&self.path).await {
            Ok(meta) => meta.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err).with_context(|| format!("stat {}", self.path.display())),
        };
        if size < self.max_bytes {
            return Ok(());
        }
        let rotated = self.path.with_extension("jsonl.1");
        tokio::fs::rename(&self.path, &rotated)
            .await
            .with_context(|| format!("rotate {} -> {}", self.path.display(), rotated.display()))?;
        tracing::info!(from = %self.path.display(), to = %rotated.display(), "telemetry mirror rotated");
        Ok(())
    }

    async fn append(&self, payload: &str) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).append(true);
        let mut file = options
            .open(&self.path)
            .await
            .with_context(|| format!("open {}", self.path.display()))?;
        file.write_all(payload.as_bytes()).await?;
        file.flush().await?;
        self.set_private().await
    }

    /// 0600 on unix; on other platforms the agent dir ACLs apply. The
    /// signature stays async for the shared call site; the non-unix arm
    /// is legitimately await-free (the ACLs carry the restriction).
    #[cfg_attr(
        not(unix),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "the signature stays async for the shared call site; the non-unix arm is await-free (the ACLs carry the restriction)"
        )
    )]
    async fn set_private(&self) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            tokio::fs::set_permissions(&self.path, perms)
                .await
                .with_context(|| format!("chmod 600 {}", self.path.display()))?;
        }
        #[cfg(not(unix))]
        {
            let _ = &self.path;
        }
        Ok(())
    }
}

impl TelemetrySink for FileSink {
    fn send_batch<'a>(
        &'a self,
        install_id: &'a str,
        events: Vec<TelemetryEvent>,
    ) -> Pin<Box<dyn Future<Output = SinkOutcome> + Send + '_>> {
        Box::pin(async move {
            if let Err(err) = self.write_batch(install_id, events).await {
                tracing::warn!(path = %self.path.display(), error = %err, "telemetry mirror write failed");
                return SinkOutcome::Dropped;
            }
            SinkOutcome::Sent
        })
    }
}
