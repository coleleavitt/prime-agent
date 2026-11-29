//! Request plumbing: enqueue/execute state machine, signal enum, and failure
//! description helpers.

use super::{
    AbortSignal,
    ActiveExecution,
    Arc,
    AsyncWriteExt,
    DEFAULT_MAX_OUTPUT_CHARS,
    Duration,
    ExecBuffers,
    ExecuteOptions,
    ExecuteResult,
    ExecuteStatus,
    Instant,
    InternalExecuteResult,
    KERNEL_ABORT_GRACE_MS,
    KernelStartOptions,
    Mutex,
    Notify,
    ReplKernelManager,
    Request,
    anyhow,
    json,
    lock,
    merge_signals,
    oneshot,
};
pub(crate) use crate::platform::process::Signal;

/// Granularity of the host-request-aware execution timer: how often it
/// checks whether the kernel is waiting on the host.
const HOST_AWARE_TIMER_TICK: Duration = Duration::from_millis(250);

/// Abort `fired` once `budget` has elapsed, unless `settled` aborts first.
/// With `inner`, time while the kernel has a host request in flight (a
/// sub-agent run, a collect) does not count against the budget.
async fn run_execution_timer(
    budget: Duration,
    inner: Option<std::sync::Weak<super::Inner>>,
    fired: AbortSignal,
    settled: AbortSignal,
) {
    let Some(inner) = inner else {
        tokio::select! {
            () = tokio::time::sleep(budget) => fired.abort(),
            () = settled.cancelled() => {}
        }
        return;
    };
    let mut used = Duration::ZERO;
    while used < budget {
        let step = budget.saturating_sub(used).min(HOST_AWARE_TIMER_TICK);
        tokio::select! {
            () = tokio::time::sleep(step) => {}
            () = settled.cancelled() => return,
        }
        let Some(inner) = inner.upgrade() else {
            return;
        };
        if lock(&inner.guarded).host_request_cancellations.is_empty() {
            used += step;
        }
    }
    fired.abort();
}

/// Append stream text up to `max_chars` Unicode scalars, keeping the buffered count in sync.
pub(crate) fn append_truncated(
    buffer: &mut String,
    truncated: &mut bool,
    chars: &mut usize,
    text: &str,
    max_chars: usize,
) {
    if *chars >= max_chars {
        if !text.is_empty() {
            // The buffer filled exactly on an earlier frame; the dropped
            // remainder still counts as truncation.
            *truncated = true;
        }
        return;
    }
    let remaining = max_chars - *chars;
    let text_chars = text.chars().count();
    if text_chars <= remaining {
        buffer.push_str(text);
        *chars += text_chars;
    } else {
        let end = text
            .char_indices()
            .nth(remaining)
            .map_or(text.len(), |(i, _)| i);
        buffer.push_str(&text[..end]);
        *chars = max_chars;
        *truncated = true;
    }
}

/// A bounded cell-stream buffer that keeps the head AND the tail of its text.
/// Python prints its verdicts last — tracebacks, summaries, exit status — so a
/// failing run loses exactly its outcome to a head-only cap.
///
/// The first three quarters of the stream's cap fill the head; later text
/// rolls through a tail window of the last quarter, and the dropped middle is
/// counted for the marker. Every cut goes through `char_indices`/char counts,
/// so both cut points sit on char boundaries by construction.
#[derive(Default)]
pub(crate) struct HeadTailBuffer {
    head: String,
    head_chars: usize,
    tail: String,
    tail_chars: usize,
    /// Chars dropped from the middle, named by [`Self::finish`].
    omitted: usize,
}

impl HeadTailBuffer {
    /// The stream's head and tail budgets within `max_chars`: the tail gets a
    /// quarter, the head the rest. The one owner of the split.
    fn split_cap(max_chars: usize) -> (usize, usize) {
        let tail_cap = max_chars / 4;
        (max_chars - tail_cap, tail_cap)
    }

    /// Whether any text was kept.
    pub(crate) fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty()
    }

    /// Buffer stream text within `max_chars`: fill the head, then roll the
    /// tail window at its cap, counting the chars that fall out of it.
    pub(crate) fn push(&mut self, text: &str, max_chars: usize) {
        let (head_cap, tail_cap) = Self::split_cap(max_chars);
        if self.head_chars < head_cap {
            let remaining = head_cap - self.head_chars;
            let text_chars = text.chars().count();
            if text_chars <= remaining {
                self.head.push_str(text);
                self.head_chars += text_chars;
                return;
            }
            let end = text
                .char_indices()
                .nth(remaining)
                .map_or(text.len(), |(i, _)| i);
            self.head.push_str(&text[..end]);
            self.head_chars = head_cap;
            self.push_tail(&text[end..], tail_cap);
        } else {
            self.push_tail(text, tail_cap);
        }
    }

    /// Roll text into the tail window. A frame at or over the window's size
    /// displaces the old tail in place — buffering such a frame whole (then
    /// draining it) would keep its allocation resident until settle. Smaller
    /// frames accumulate, compacting the front once the window grows past
    /// twice its cap (amortized linear, bounded memory).
    fn push_tail(&mut self, text: &str, tail_cap: usize) {
        let text_chars = text.chars().count();
        if text_chars == 0 {
            return;
        }
        if text_chars >= tail_cap {
            self.omitted += self.tail_chars + text_chars - tail_cap;
            // Keep the window's worth of the frame's END. The None case is
            // tail_cap == 0: keep nothing.
            let keep_from = text
                .char_indices()
                .nth(text_chars - tail_cap)
                .map_or(text.len(), |(i, _)| i);
            self.tail.clear();
            self.tail.push_str(&text[keep_from..]);
            self.tail_chars = tail_cap;
            return;
        }
        self.tail.push_str(text);
        self.tail_chars += text_chars;
        if self.tail_chars > 2 * tail_cap {
            self.drop_tail_front(self.tail_chars - tail_cap);
        }
    }

    /// Drop the first `chars` chars off the tail, counting them omitted.
    fn drop_tail_front(&mut self, chars: usize) {
        let end = self
            .tail
            .char_indices()
            .nth(chars)
            .map_or(self.tail.len(), |(i, _)| i);
        self.tail.drain(..end);
        self.tail_chars -= chars;
        self.omitted += chars;
    }

    /// Resolve the buffered text: trim the tail to its cap, then return head,
    /// marker, and tail. Text that fit the cap passes through unchanged.
    pub(crate) fn finish(mut self, max_chars: usize) -> String {
        let (_, tail_cap) = Self::split_cap(max_chars);
        if self.tail_chars > tail_cap {
            self.drop_tail_front(self.tail_chars - tail_cap);
        }
        if self.omitted == 0 {
            let mut text = self.head;
            text.push_str(&self.tail);
            return text;
        }
        format!(
            "{}\n[... {} chars omitted ...]\n{}",
            self.head, self.omitted, self.tail
        )
    }
}

pub(crate) fn describe_failure(result: &ExecuteResult) -> String {
    if let Some(error) = &result.error {
        if error.evalue.is_empty() {
            return error.ename.clone();
        }
        return format!("{}: {}", error.ename, error.evalue);
    }
    result.stderr.trim_end().to_string()
}

impl ReplKernelManager {
    /// Queue one protocol request (execute or state op) behind every other request.
    pub(crate) async fn enqueue_request(
        &self,
        request: Request,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> anyhow::Result<InternalExecuteResult> {
        let started = Instant::now();
        if let Some(signal) = &opts.signal
            && signal.is_aborted()
        {
            return Ok(InternalExecuteResult::aborted(started));
        }
        self.start(KernelStartOptions {
            signal: opts.signal.clone(),
            on_bootstrap_progress: None,
        })
        .await?;
        if lock(&self.inner.guarded).lifecycle.is_shut_down() {
            return Err(anyhow!("Kernel has been shut down"));
        }
        if lock(&self.inner.guarded).flushing_snapshot_for_dispose && !opts.internal {
            return Err(anyhow!("Kernel is shutting down"));
        }
        if !opts.protocol_repair {
            self.ensure_kernel_rebootstrapped(opts.signal.as_ref())
                .await?;
        }
        // Aborted while waiting on the re-bootstrap: settle now instead of
        // parking on the queue slot behind the still-running bootstrap.
        if let Some(signal) = &opts.signal
            && signal.is_aborted()
        {
            return Ok(InternalExecuteResult::aborted(started));
        }
        // Re-check: a final flush may have started while this request awaited the lazy
        // re-bootstrap; admitting it now would splice it between the flush\'s captured queue
        // and the final snapshot, unbounding the teardown.
        if lock(&self.inner.guarded).flushing_snapshot_for_dispose && !opts.internal {
            return Err(anyhow!("Kernel is shutting down"));
        }

        let queue_guard = self.inner.execution_queue.lock().await;

        // A repair started while this request was queued or busy-waiting: release the slot
        // so the repair\'s own restore can run, then requeue behind it.
        if lock(&self.inner.guarded).protocol_repair.is_some() && !opts.protocol_repair {
            drop(queue_guard);
            self.wait_for_protocol_repair(opts.signal.as_ref()).await?;
            return Box::pin(self.enqueue_request(request, opts, execution_timeout_ms)).await;
        }

        self.wait_for_active_execution_to_clear_for_reuse(opts.signal.as_ref())
            .await?;
        if let Some(signal) = &opts.signal
            && signal.is_aborted()
        {
            return Ok(InternalExecuteResult::aborted(started));
        }
        if lock(&self.inner.guarded).lifecycle.is_shut_down() {
            return Err(anyhow!("Kernel has been shut down"));
        }

        // Bound the execution with an out-of-band abort (interrupt + grace).
        // The timer aborts `fired`; `settled` stops it once the cell is done.
        let timeout = execution_timeout_ms.map(|ms| {
            let fired = AbortSignal::new();
            let settled = AbortSignal::new();
            let inner = opts
                .timeout_excludes_host_requests
                .then(|| Arc::downgrade(&self.inner));
            tokio::spawn(run_execution_timer(
                Duration::from_millis(ms),
                inner,
                fired.clone(),
                settled.clone(),
            ));
            (fired, settled)
        });
        let merged = merge_signals(
            opts.signal.as_ref(),
            timeout.as_ref().map(|(fired, _)| fired.clone()),
        );
        let mut opts = opts;
        opts.signal = merged;
        let mut result = self.execute_inner(request, opts, started).await;
        if let Some((fired, settled)) = &timeout {
            settled.abort();
            if fired.is_aborted()
                && let Ok(settled) = &mut result
                && settled.result.status == ExecuteStatus::Aborted
            {
                settled.result.timed_out = true;
            }
        }
        result
    }

    /// One protocol request as a `kernel.execute` span: it is current while the frame is
    /// written, so the frame's `traceparent` names it and the runtime's `kernel.cell` nests
    /// under it; the outcome is recorded as `kernel.status`.
    #[expect(
        clippy::too_many_lines,
        reason = "one request's round trip: write, await, settle and trace, kept in order in one body"
    )]
    #[tracing::instrument(
        level = "info",
        name = "kernel.execute",
        skip_all,
        fields(
            kernel.request_id = tracing::field::Empty,
            kernel.request_type = request.type_name(),
            kernel.status = tracing::field::Empty,
            kernel.timeout_ms = tracing::field::Empty,
            error = tracing::field::Empty,
        )
    )]
    async fn execute_inner(
        &self,
        request: Request,
        opts: ExecuteOptions,
        started: Instant,
    ) -> anyhow::Result<InternalExecuteResult> {
        let max_chars = opts.max_output_chars.unwrap_or(DEFAULT_MAX_OUTPUT_CHARS);
        let request_id = uuid::Uuid::new_v4().to_string();
        let span = tracing::Span::current();
        span.record("kernel.request_id", request_id.as_str());
        let settle = |result: anyhow::Result<InternalExecuteResult>| {
            match &result {
                Ok(settled) => {
                    span.record("kernel.status", settled.result.status.as_str());
                    if let Some(limit_ms) = settled.result.timed_out_after_ms {
                        span.record("kernel.timeout_ms", limit_ms)
                            .record("error", "TimeoutError: cell execution timed out");
                    }
                }
                Err(error) => {
                    span.record("kernel.status", "error")
                        .record("error", format!("{error:#}"));
                }
            }
            result
        };

        if let Some(signal) = &opts.signal
            && signal.is_aborted()
        {
            return settle(Ok(InternalExecuteResult::aborted(started)));
        }
        if lock(&self.inner.guarded).active_execution.is_some() {
            return settle(Err(anyhow!("Kernel already has an active execution")));
        }

        let (result_tx, mut result_rx) =
            oneshot::channel::<anyhow::Result<InternalExecuteResult>>();
        let mut buffers = ExecBuffers {
            status: ExecuteStatus::Ok,
            ..ExecBuffers::default()
        };
        {
            let mut g = lock(&self.inner.guarded);
            buffers.background_output = std::mem::take(&mut g.pending_background_output);
            buffers.background_output_chars =
                std::mem::take(&mut g.pending_background_output_chars);
            buffers.background_output_truncated =
                std::mem::replace(&mut g.pending_background_output_truncated, false);
            g.active_execution = None; // reset below with the execution in hand
        }
        let (namespace_code, restores_namespace) = match &request {
            Request::Execute { .. } => (true, false),
            Request::Restore { .. } => (false, true),
            _ => (false, false),
        };
        let execution = Arc::new(ActiveExecution {
            request_id: request_id.clone(),
            request_type: request.type_name(),
            started,
            max_chars,
            namespace_code,
            restores_namespace,
            buffers: Mutex::new(buffers),
            result_tx: Mutex::new(Some(result_tx)),
            settled_notify: Arc::new(Notify::new()),
            opts,
        });
        {
            let mut g = lock(&self.inner.guarded);
            g.active_execution = Some(execution.clone());
        }

        // Abort watcher: on an abort, or when the cell outlives its time limit,
        // interrupts the kernel out-of-band, then force-aborts after the grace
        // window if the runtime did not settle the cell. At the limit a user
        // cell is first asked to move to the background, like the
        // auto-background timer does: only a cell that cannot move (synchronous
        // work holding the event loop) is interrupted. The limit's clock starts
        // here, as the request goes on the wire (no await separates the two):
        // queue wait and kernel boot are excluded.
        let cell_timeout_ms = execution.opts.cell_timeout_ms.filter(|ms| *ms > 0);
        let movable = execution.request_type == "execute" && !execution.opts.internal;
        if execution.opts.signal.is_some() || cell_timeout_ms.is_some() {
            let signal = execution.opts.signal.clone();
            // Weak on both sides: a never-fired signal leaves this watcher pending forever, and a
            // strong manager would pin the kernel past the last manager's drop.
            let inner = Arc::downgrade(&self.inner);
            let weak_exec = Arc::downgrade(&execution);
            tokio::spawn(async move {
                let timed_out_after_ms = tokio::select! {
                    () = async {
                        match &signal {
                            Some(signal) => signal.cancelled().await,
                            None => std::future::pending().await,
                        }
                    } => None,
                    () = async {
                        match cell_timeout_ms {
                            Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                            None => std::future::pending().await,
                        }
                    } => cell_timeout_ms,
                    // The cell settled on its own: nothing left to watch. Parks on the notify, not the execution.
                    () = settled_or_dropped(weak_exec.clone()) => return,
                };
                let Some(execution) = weak_exec.upgrade() else {
                    return;
                };
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                if let Some(limit_ms) = timed_out_after_ms {
                    // A detach the auto-background timer already sent and the
                    // cell ignored will not land now either.
                    let detach_tried = lock(&execution.buffers).auto_backgrounded;
                    if movable && !detach_tried && inner.detach_active(&execution).await {
                        let grace = Duration::from_millis(KERNEL_ABORT_GRACE_MS);
                        if tokio::time::timeout(grace, inner.settled(&execution))
                            .await
                            .is_ok()
                        {
                            return;
                        }
                    }
                    label_timed_out(&mut lock(&execution.buffers), limit_ms);
                }
                // A blocked request write holds the stdin mutex. Do not let an
                // interrupt queued behind it postpone the force-abort forever.
                // Dropping the interrupt at this deadline cannot tear its
                // frame: the ~60-byte frame is one write on a non-blocking
                // pipe, all-or-nothing below PIPE_BUF.
                let deadline =
                    tokio::time::Instant::now() + Duration::from_millis(KERNEL_ABORT_GRACE_MS);
                tokio::select! {
                    _ = inner.interrupt(Some(&execution.request_id)) => {},
                    () = tokio::time::sleep_until(deadline) => {}
                }
                tokio::time::sleep_until(deadline).await;
                // The execution stays active until its done event arrives;
                // clearing it early would let a new cell race the interrupted
                // one (see busy-after-interrupt).
                inner.force_abort(&execution);
            });
        }

        // Auto-background timer (Claude Code's `fHe` setTimeout shape): after
        // the budget elapses, write one `detach` frame for this request so
        // the kernel's `_run_guarded` returns "detached" and the cell keeps
        // running on the event loop in `_detached_bodies`. A cell that cannot
        // yield to the loop (synchronous blocking work) stays active and the
        // detach is a no-op there; the hard `cell_timeout_ms` still fires.
        // Only `Request::Execute` is eligible, and only when the caller is
        // not synthetic (`internal: false`) — state ops (snapshot/restore,
        // list_names, mcp_status) have no detach future in the kernel.
        if movable && let Some(ms) = execution.opts.auto_background_ms.filter(|ms| *ms > 0) {
            let inner = Arc::downgrade(&self.inner);
            let weak_exec = Arc::downgrade(&execution);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                let Some(execution) = weak_exec.upgrade() else {
                    return;
                };
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                // A cell that settled under budget has nothing to move; a
                // failed write leaves it to the time limit or the caller's
                // abort signal.
                if inner.detach_active(&execution).await {
                    tracing::info!(
                        target: "pa_core::kernel::auto_background",
                        budget_ms = ms,
                        request_id = %execution.request_id,
                        "cell auto-backgrounded by wall-clock timer",
                    );
                }
            });
        }

        let mut frame = request.to_json();
        frame["id"] = json!(request_id);
        if let Some(traceparent) = pa_types::trace_context::current_traceparent() {
            frame[pa_types::trace_context::TRACEPARENT_FIELD] = json!(traceparent);
        }

        let (mut send_task, stdin_retire) = {
            let writer = lock(&self.inner.child).as_ref().map(|c| c.stdin.clone());
            let Some(stdin) = writer else {
                {
                    let mut g = lock(&self.inner.guarded);
                    g.active_execution = None;
                }
                return settle(Err(anyhow!("Kernel stdin is not connected")));
            };
            let mut line = frame.to_string();
            line.push('\n');
            // The retire handle below must name this exact kernel's stream;
            // re-deriving it from `child` later could reach a restarted
            // kernel's stdin.
            let stdin_retire = stdin.clone();
            let send_task = tokio::spawn(async move {
                let mut guard = stdin.lock().await;
                let Some(stdin) = guard.as_mut() else {
                    return Err(anyhow!("Kernel stdin is not connected"));
                };
                stdin.write_all(line.as_bytes()).await?;
                stdin.flush().await?;
                Ok(())
            });
            (send_task, stdin_retire)
        };

        let mut settled_result: Option<anyhow::Result<InternalExecuteResult>> = None;
        let send_outcome: anyhow::Result<()> = {
            let send_promise = &mut send_task;
            tokio::select! {
                r = send_promise => r.unwrap_or_else(|e| Err(anyhow!("{e}"))),
                settled = &mut result_rx => {
                    // The cell settled before the write completed (fast runtime). Only an aborted
                    // status may skip waiting for the write; a failed write on a successful cell
                    // must surface.
                    let settled: anyhow::Result<InternalExecuteResult> = match settled {
                        Ok(result) => result,
                        Err(_) => Err(anyhow!("Kernel has been shut down")),
                    };
                    let early_settle = matches!(&settled, Ok(result) if result.result.status == ExecuteStatus::Aborted);
                    if early_settle {
                        // A blocked request writer would otherwise retain stdin's
                        // mutex after the caller returned, wedging shutdown too.
                        send_task.abort();
                        // A cancelled write leaves the request unsent or
                        // torn: the runtime never sees it, its execution never
                        // settles, and every later request fails as busy.
                        // Retire stdin so the kernel is replaced.
                        if matches!(send_task.await, Err(e) if e.is_cancelled()) {
                            // Detached: a queued stdin writer must not park this request.
                            tokio::spawn(async move {
                                *stdin_retire.lock().await = None;
                            });
                        }
                        settled_result = Some(settled);
                    } else {
                        // Surfacing a failed write outranks the settled cell.
                        if let Err(error) = (&mut send_task).await.unwrap_or_else(|e| Err(anyhow!("{e}"))) {
                            settled_result = Some(Err(error));
                        } else {
                            settled_result = Some(settled);
                        }
                    }
                    Ok(())
                }
            }
        };

        settle(match settled_result.take() {
            Some(result) => result,
            None => match send_outcome {
                Err(error) => {
                    {
                        let mut g = lock(&self.inner.guarded);
                        if matches!(g.active_execution.as_ref(), Some(active) if Arc::ptr_eq(active, &execution))
                        {
                            g.active_execution = None;
                        }
                    }
                    Err(error)
                }
                Ok(()) => match result_rx.await {
                    Ok(result) => result,
                    Err(_) => Err(anyhow!("Kernel has been shut down")),
                },
            },
        })
    }
}

/// Resolves once the execution settles or is dropped. Holds no strong handle across the wait, so
/// a watcher whose signal and limit never fire does not keep the execution alive.
async fn settled_or_dropped(execution: std::sync::Weak<ActiveExecution>) {
    let Some(notify) = execution.upgrade().map(|e| Arc::clone(&e.settled_notify)) else {
        return;
    };
    super::wait_for_notify_flag(&notify, || {
        execution
            .upgrade()
            .is_none_or(|e| lock(&e.buffers).settled || lock(&e.result_tx).is_none())
    })
    .await;
}

/// Labels a cell that is still running as having outlived its time limit. A cell that
/// settled first (its own result, error or abort) keeps that outcome: the limit did not end it.
fn label_timed_out(buffers: &mut ExecBuffers, limit_ms: u64) {
    if !buffers.settled {
        buffers.timed_out_after_ms = Some(limit_ms);
    }
}
