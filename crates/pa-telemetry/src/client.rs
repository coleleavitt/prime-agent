//! The telemetry client: non-blocking `track`, background queue + batch flush.
//! `track()` never blocks, never panics, and never fails the agent: events
//! flow over an unbounded FIFO channel to a single background task that
//! flushes when a batch fills, on the interval, or on `flush()`/`shutdown()`.
//! Every event is normalized through [`crate::catalog::sanitize`] before any sink sees it.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::catalog::sanitize;
use crate::event::TelemetryEvent;
use crate::properties::Properties;
use crate::sink::{SinkOutcome, TelemetrySink};

pub const DEFAULT_BATCH_SIZE: usize = 20;
pub const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(10);
pub const DEFAULT_QUEUE_CAPACITY: usize = 256;
/// The batch byte cap (wire-body estimate).
pub const DEFAULT_MAX_BATCH_BYTES: usize = 30_000;
/// Retention: older entries expire on the next flush.
pub const MAX_AGE: Duration = Duration::from_hours(24);

/// The bounded delivery retry policy.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Total send attempts per entry before it expires (1 = no retry).
    pub max_attempts: u32,
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            max_backoff: Duration::from_secs(60),
        }
    }
}

/// One queued event per sink channel.
struct QueueEntry {
    event: TelemetryEvent,
    attempts: u32,
}

/// One sink's delivery channel: its own bounded queue and backoff state, so
/// a retried batch never re-delivers to a sink that already accepted it.
struct Channel {
    sink: Arc<dyn TelemetrySink>,
    queue: VecDeque<QueueEntry>,
    /// When the next retry may run (`None` = no failed batch waiting).
    next_retry_at: Option<tokio::time::Instant>,
}

/// Client configuration.
#[derive(Clone)]
pub struct TelemetryClientConfig {
    /// Pseudonymous installation id (the analytics body's
    /// `installation_id`). Load via [`crate::install_id`].
    pub install_id: String,
    /// Base properties merged under every event's own properties
    /// (version, os, execution mode...).
    pub base_properties: Properties,
    pub batch_size: usize,
    pub flush_interval: Duration,
    /// In-memory queue cap per sink; oldest events drop on overflow.
    pub queue_capacity: usize,
    /// The batch byte cap (wire-body estimate).
    pub max_batch_bytes: usize,
    /// The bounded retry policy.
    pub retry: RetryPolicy,
    /// Fan-out sinks: every sink receives every event.
    pub sinks: Vec<Arc<dyn TelemetrySink>>,
    /// The live on/off switch, asked for every tracked event and before
    /// every delivery pass: while it answers false, new and queued events
    /// are dropped unsent (a mid-session opt-out applies without a
    /// restart). `None` is always on.
    pub enabled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl TelemetryClientConfig {
    pub fn new(install_id: impl Into<String>) -> Self {
        Self {
            install_id: install_id.into(),
            base_properties: Properties::new(),
            batch_size: DEFAULT_BATCH_SIZE,
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
            retry: RetryPolicy::default(),
            sinks: Vec::new(),
            enabled: None,
        }
    }
}

#[expect(
    clippy::missing_fields_in_debug,
    reason = "sinks and RetryPolicy have no Debug surface; the config rows above are the debug surface"
)]
impl std::fmt::Debug for TelemetryClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryClientConfig")
            .field("install_id", &self.install_id)
            .field("base_properties", &self.base_properties)
            .field("batch_size", &self.batch_size)
            .field("flush_interval", &self.flush_interval)
            .field("queue_capacity", &self.queue_capacity)
            .field("max_batch_bytes", &self.max_batch_bytes)
            .field("sinks", &self.sinks.len())
            .finish()
    }
}

/// The client handle. `Clone` shares one background worker.
#[derive(Clone)]
pub struct TelemetryClient {
    tx: mpsc::UnboundedSender<Cmd>,
    /// Events dropped (queue overflow, worker gone, entry expired).
    dropped: Arc<AtomicU64>,
    /// Copy of the config base properties so `track` merges lock-free.
    base_properties: Properties,
    install_id: String,
}

enum Cmd {
    Track(TelemetryEvent),
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

impl TelemetryClient {
    /// A client that counts every track as dropped. Fallback for
    /// environments without a tokio runtime (telemetry must never fail the
    /// caller or pretend events were sent).
    #[must_use]
    pub fn inert() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        Self {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
            base_properties: Properties::new(),
            install_id: "inert".to_string(),
        }
    }

    /// Spawn the background worker.
    ///
    /// # Errors
    ///
    /// Returns an error only when there is no tokio runtime on the current thread.
    pub fn spawn(mut config: TelemetryClientConfig) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let dropped = Arc::new(AtomicU64::new(0));
        let base_properties = config.base_properties.clone();
        let install_id = config.install_id.clone();
        let sinks = std::mem::take(&mut config.sinks);
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|error| anyhow::anyhow!("no tokio runtime on this thread: {error}"))?;
        runtime.spawn(
            Worker {
                channels: sinks
                    .into_iter()
                    .map(|sink| Channel {
                        sink,
                        queue: VecDeque::new(),
                        next_retry_at: None,
                    })
                    .collect(),
                config,
                queue_dropped: Arc::clone(&dropped),
                rx,
            }
            .run(),
        );
        Ok(Self {
            tx,
            dropped,
            base_properties,
            install_id,
        })
    }

    /// Enqueue an event. The config base properties are merged under the
    /// event properties. Never blocks; if the worker is gone the event is
    /// dropped and counted.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "workspace API consumed across crates (pa-cli, pa-core); the by-value signature is fleet-wide"
    )]
    pub fn track(&self, name: impl Into<String>, properties: Properties) {
        let mut merged = self.base_properties.clone();
        merged.merge(&properties);
        let event = TelemetryEvent::new(name, merged);
        if self.tx.send(Cmd::Track(event)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Drain and flush everything tracked so far. Returns when the batches
    /// have been handed to every sink (or dropped by their policy).
    ///
    /// # Errors
    ///
    /// Returns an error when the worker stopped before the flush finished.
    pub async fn flush(&self) -> anyhow::Result<()> {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Cmd::Flush(tx)).is_err() {
            return Ok(());
        }
        rx.await
            .map_err(|_| anyhow::anyhow!("telemetry worker stopped before flush"))
    }

    /// Flush once and stop the worker. Subsequent `track` calls are counted as
    /// dropped.
    ///
    /// # Errors
    ///
    /// Returns an error when the worker stopped before the shutdown handshake completed.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Cmd::Shutdown(tx)).is_err() {
            return Ok(());
        }
        rx.await
            .map_err(|_| anyhow::anyhow!("telemetry worker stopped before shutdown"))
    }

    /// Events dropped so far (queue overflow / worker gone / expiry).
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// The installation id this client reports as.
    #[must_use]
    pub fn install_id(&self) -> &str {
        &self.install_id
    }
}

/// Background worker: owns the per-sink channels, batching, interval, and
/// sink fan-out.
struct Worker {
    channels: Vec<Channel>,
    config: TelemetryClientConfig,
    queue_dropped: Arc<AtomicU64>,
    rx: mpsc::UnboundedReceiver<Cmd>,
}

impl Worker {
    async fn run(mut self) {
        let mut next_deadline = tokio::time::Instant::now() + self.config.flush_interval;
        loop {
            tokio::select! {
                cmd = self.rx.recv() => {
                    let Some(cmd) = cmd else {
                        // Every client handle is gone: one final best-effort drain so a one-shot
                        // client's events are not lost.
                        self.flush_final().await;
                        break;
                    };
                    match cmd {
                        Cmd::Track(event) => {
                            // An event recorded while the switch is off is
                            // dropped now, so turning telemetry back on
                            // never sends what happened while it was off.
                            if self.drop_while_disabled() {
                                self.queue_dropped.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            self.enqueue(&event);
                            if self.channels.iter().any(|channel| {
                                channel.queue.len() >= self.config.batch_size
                                    && channel.ready_for_send(tokio::time::Instant::now())
                            }) {
                                self.flush_pass().await;
                                next_deadline = self.next_deadline();
                            }
                        }
                        Cmd::Flush(tx) => {
                            self.flush_pass().await;
                            let _ = tx.send(());
                            next_deadline = self.next_deadline();
                        }
                        Cmd::Shutdown(tx) => {
                            // The final drain never waits on a backoff and
                            // never retries: bounded shutdown, best effort.
                            self.flush_final().await;
                            let _ = tx.send(());
                            break;
                        }
                    }
                }
                () = tokio::time::sleep_until(next_deadline) => {
                    self.flush_pass().await;
                    next_deadline = self.next_deadline();
                }
            }
        }
    }

    /// The next flush deadline: the base interval, stretched by the largest
    /// pending retry backoff, so a failing channel never request-storms.
    fn next_deadline(&self) -> tokio::time::Instant {
        let now = tokio::time::Instant::now();
        let max_attempts = self
            .channels
            .iter()
            .flat_map(|channel| channel.queue.iter().map(|entry| entry.attempts))
            .max()
            .unwrap_or(0);
        let mut delay = self.config.flush_interval;
        if max_attempts > 0 {
            let backoff = self
                .config
                .flush_interval
                .saturating_mul(1 << max_attempts.min(16));
            delay = delay.max(backoff.min(self.config.retry.max_backoff));
        }
        now + delay
    }

    /// Ask the live switch; when it is off, drop every queued event
    /// (counted) and report true so the pass sends nothing.
    fn drop_while_disabled(&mut self) -> bool {
        if self.config.enabled.as_ref().is_none_or(|enabled| enabled()) {
            return false;
        }
        for channel in &mut self.channels {
            self.queue_dropped
                .fetch_add(channel.queue.len() as u64, Ordering::Relaxed);
            channel.queue.clear();
            channel.next_retry_at = None;
        }
        true
    }

    fn enqueue(&mut self, event: &TelemetryEvent) {
        for channel in &mut self.channels {
            if channel.queue.len() >= self.config.queue_capacity {
                channel.queue.pop_front();
                self.queue_dropped.fetch_add(1, Ordering::Relaxed);
            }
            channel.queue.push_back(QueueEntry {
                event: event.clone(),
                attempts: 0,
            });
        }
    }

    /// One delivery pass over every channel: expire, batch, send, retry.
    async fn flush_pass(&mut self) {
        if self.drop_while_disabled() {
            return;
        }
        let now = std::time::SystemTime::now();
        let now_epoch_ms = now
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        for channel in &mut self.channels {
            channel.expire(
                now_epoch_ms,
                self.config.retry.max_attempts,
                &self.queue_dropped,
            );
            if !channel.ready_for_send(tokio::time::Instant::now()) {
                continue;
            }
            channel.next_retry_at = None;
            let mut retry_after: Option<u32> = None;
            while !channel.queue.is_empty() {
                // Up to `batch_size` events within the byte budget (a
                // single over-budget event still ships).
                let mut take = 0usize;
                let mut bytes = 0usize;
                for entry in channel.queue.iter().take(self.config.batch_size) {
                    let size = entry.event.wire_size_estimate();
                    if take > 0 && bytes + size > self.config.max_batch_bytes {
                        break;
                    }
                    bytes += size;
                    take += 1;
                }
                let mut entries: Vec<QueueEntry> = Vec::with_capacity(take);
                for _ in 0..take {
                    if let Some(entry) = channel.queue.pop_front() {
                        entries.push(entry);
                    }
                }
                let mut events: Vec<TelemetryEvent> =
                    entries.iter().map(|entry| entry.event.clone()).collect();
                for event in &mut events {
                    sanitize(&event.name, &mut event.properties);
                }
                let outcome = channel
                    .sink
                    .send_batch(&self.config.install_id, events)
                    .await;
                match outcome {
                    SinkOutcome::Sent => {}
                    SinkOutcome::Dropped => {
                        // Requeue (front, in order) with attempts+1; the
                        // attempt cap expires the entries on a later pass.
                        let max_attempts_after = entries
                            .iter()
                            .map(|entry| entry.attempts + 1)
                            .max()
                            .unwrap_or(1);
                        for entry in entries.into_iter().rev() {
                            channel.queue.push_front(QueueEntry {
                                event: entry.event,
                                attempts: entry.attempts + 1,
                            });
                        }
                        retry_after = Some(max_attempts_after);
                        break;
                    }
                }
            }
            if let Some(attempts) = retry_after {
                channel.next_retry_at =
                    Some(tokio::time::Instant::now() + self.config.retry_backoff(attempts));
            }
        }
    }

    /// The shutdown drain: every channel, one pass, no retry bookkeeping
    /// (bounded shutdown; a hard exit may lose reports).
    async fn flush_final(&mut self) {
        if self.drop_while_disabled() {
            return;
        }
        for channel in &mut self.channels {
            while !channel.queue.is_empty() {
                // The final drain honors the same batch byte cap as the
                // interval path.
                let mut take = 0usize;
                let mut bytes = 0usize;
                for entry in channel.queue.iter().take(self.config.batch_size) {
                    let size = entry.event.wire_size_estimate();
                    if take > 0 && bytes + size > self.config.max_batch_bytes {
                        break;
                    }
                    bytes += size;
                    take += 1;
                }
                let mut events: Vec<TelemetryEvent> = Vec::with_capacity(take);
                for _ in 0..take {
                    if let Some(entry) = channel.queue.pop_front() {
                        events.push(entry.event);
                    }
                }
                for event in &mut events {
                    sanitize(&event.name, &mut event.properties);
                }
                let _ = channel
                    .sink
                    .send_batch(&self.config.install_id, events)
                    .await;
            }
        }
    }
}

impl Channel {
    /// True when the channel may send now (`next_retry_at` passed or no
    /// failed batch waiting).
    fn ready_for_send(&self, now: tokio::time::Instant) -> bool {
        self.next_retry_at.is_none_or(|at| now >= at)
    }

    /// Drop entries past the attempt cap or age; count them as dropped.
    fn expire(&mut self, now_epoch_ms: u64, max_attempts: u32, dropped: &AtomicU64) {
        let before = self.queue.len();
        self.queue.retain(|entry| {
            entry.attempts < max_attempts
                && now_epoch_ms.saturating_sub(entry.event.timestamp_ms)
                    < MAX_AGE.as_millis() as u64
        });
        let expired = before - self.queue.len();
        if expired > 0 {
            dropped.fetch_add(expired as u64, Ordering::Relaxed);
        }
    }
}

impl TelemetryClientConfig {
    /// The backoff after `attempts` failed sends:
    /// `min(max_backoff, flush_interval * 2^attempts)`.
    fn retry_backoff(&self, attempts: u32) -> Duration {
        self.flush_interval
            .saturating_mul(1 << attempts.min(16))
            .min(self.retry.max_backoff)
    }
}
