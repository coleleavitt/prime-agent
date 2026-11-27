//! Execution bookkeeping: request writes, interrupts, abort forcing, and
//! active-execution resolution plus late-sent agent message handlers.

use std::fmt::Write as _;

use super::{
    AGENT_MESSAGE_DISPLAY_MIME,
    AbortSignal,
    ActiveExecution,
    Arc,
    AsyncWriteExt,
    Duration,
    ExecuteResult,
    ExecuteStatus,
    Inner,
    Instant,
    InternalExecuteResult,
    KERNEL_BUSY_INTERRUPT_INTERVAL_MS,
    KERNEL_BUSY_REUSE_WAIT_MS,
    KernelBusyAfterInterruptError,
    LateSentAgentMessageCallback,
    MAX_BACKGROUND_OUTPUT_CHARS,
    MAX_LATE_SENT_AGENT_MESSAGE_HANDLERS,
    Request,
    Value,
    anyhow,
    json,
    lock,
    parse_sent_agent_message,
};

impl Inner {
    /// Write one JSON-lines request frame; completes when the OS accepted the bytes.
    pub(crate) async fn write_line(&self, frame: &Value) -> anyhow::Result<()> {
        let stdin = {
            let child = lock(&self.child);
            child
                .as_ref()
                .map(|c| c.stdin.clone())
                .ok_or_else(|| anyhow!("Kernel stdin is not connected"))?
        };
        let mut guard = stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(anyhow!("Kernel stdin is not connected"));
        };
        let mut line = frame.to_string();
        line.push('\n');
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    pub(crate) async fn interrupt(&self, id: Option<&str>) -> anyhow::Result<()> {
        let mut frame = json!({ "type": "interrupt" });
        if let Some(id) = id {
            frame["id"] = json!(id);
        }
        self.write_line(&frame).await
    }

    /// Whether `execution` is still the active cell (not yet settled, moved,
    /// or replaced).
    pub(crate) fn is_active(&self, execution: &Arc<ActiveExecution>) -> bool {
        let g = lock(&self.guarded);
        matches!(g.active_execution.as_ref(), Some(active) if Arc::ptr_eq(active, execution))
    }

    /// Ask the runtime to move the still-active `execution` to the background
    /// (one `detach` frame) and mark it auto-backgrounded. `false` when the cell
    /// already settled or the write failed: nothing was asked. A cell that cannot
    /// yield to the event loop ignores the frame and stays active.
    pub(crate) async fn detach_active(&self, execution: &Arc<ActiveExecution>) -> bool {
        if !self.is_active(execution) {
            return false;
        }
        let mut frame = Request::Detach.to_json();
        frame["id"] = json!(execution.request_id);
        if self.write_line(&frame).await.is_err() {
            return false;
        }
        lock(&execution.buffers).auto_backgrounded = true;
        true
    }

    /// Resolves once `execution` is no longer the active cell.
    pub(crate) async fn settled(&self, execution: &Arc<ActiveExecution>) {
        loop {
            // Created before the check: `notify_waiters` reaches it from here on.
            let idle = self.busy_notify.notified();
            if !self.is_active(execution) {
                return;
            }
            idle.await;
        }
    }

    pub(crate) fn force_abort(&self, execution: &Arc<ActiveExecution>) {
        if !self.is_active(execution) {
            return;
        }
        {
            let mut buffers = lock(&execution.buffers);
            buffers.status = ExecuteStatus::Aborted;
            buffers.force_aborted = true;
        }
        self.resolve_execution(execution, false);
    }

    /// Wait until no execution is active, interrupting a busy cell, bounded by
    /// the busy-reuse window.
    pub(crate) async fn wait_for_active_execution_to_clear_for_reuse(
        self: &Arc<Self>,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        let started = Instant::now();
        loop {
            let notified = self.busy_notify.notified();
            {
                let g = lock(&self.guarded);
                if g.active_execution.is_none() {
                    return Ok(());
                }
                if g.lifecycle.is_shut_down() {
                    return Err(anyhow!("Kernel has been shut down"));
                }
            }
            // A host-internal request (a debounced snapshot) the kernel never
            // settled is not a cell anyone interrupted: its own bounded window
            // already sent the interrupt and force-aborted it. Let it go instead
            // of interrupting again (a late SIGINT lands in the next cell) or
            // reporting the kernel busy, which makes the tool kill it.
            if self.abandon_settled_internal_execution() {
                return Ok(());
            }
            let elapsed = started.elapsed();
            if elapsed >= Duration::from_millis(KERNEL_BUSY_REUSE_WAIT_MS) {
                break;
            }
            let wait_ms = (KERNEL_BUSY_REUSE_WAIT_MS - elapsed.as_millis() as u64)
                .min(KERNEL_BUSY_INTERRUPT_INTERVAL_MS);
            let wait = tokio::time::sleep(Duration::from_millis(wait_ms.max(1)));
            let active_id = lock(&self.guarded)
                .active_execution
                .as_ref()
                .map(|a| a.request_id.clone());
            let interrupt = {
                let inner = Arc::clone(self);
                tokio::spawn(async move {
                    let _ = inner.interrupt(active_id.as_deref()).await;
                })
            };
            tokio::select! {
                () = notified => {}
                () = wait => {}
                () = async {
                    match signal {
                        Some(signal) => signal.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => {
                    interrupt.abort();
                    return Ok(());
                }
            }
        }
        if lock(&self.guarded).active_execution.is_some() {
            return Err(anyhow::Error::new(KernelBusyAfterInterruptError));
        }
        Ok(())
    }

    /// Drop the active execution when it is a host-internal request that already
    /// settled on the host side (force-aborted by its own time limit) while the
    /// kernel is still working through it. Its late events carry its own request id
    /// and match no active execution, so they are ignored (output buffered as
    /// background output); the next request queues behind it in the kernel's pipe.
    /// `true` when an execution was dropped.
    fn abandon_settled_internal_execution(&self) -> bool {
        // Buffers before `guarded`, the order `resolve_execution` takes them in.
        let Some(active) = lock(&self.guarded).active_execution.clone() else {
            return false;
        };
        if !active.opts.internal || !lock(&active.buffers).settled {
            return false;
        }
        let dropped = {
            let mut g = lock(&self.guarded);
            matches!(g.active_execution.as_ref(), Some(current) if Arc::ptr_eq(current, &active))
                .then(|| g.active_execution = None)
                .is_some()
        };
        if dropped {
            tracing::warn!(
                target: "pa_core::kernel",
                request_type = active.request_type,
                request_id = %active.request_id,
                "abandoned a host-internal request the kernel never settled; the kernel is kept"
            );
            self.notify_active_execution_idle();
        }
        dropped
    }

    fn notify_active_execution_idle(&self) {
        self.busy_notify.notify_waiters();
    }

    pub(crate) fn reject_active_execution(&self, message: &str) {
        self.reject_active_execution_with(anyhow!("{message}"));
    }

    pub(crate) fn reject_active_execution_with(&self, error: anyhow::Error) {
        let execution = {
            let mut g = lock(&self.guarded);
            g.active_execution.take()
        };
        if let Some(execution) = execution {
            if let Some(tx) = lock(&execution.result_tx).take() {
                let _ = tx.send(Err(error));
            }
            // A rejected execution never settles: release its watcher too.
            execution.settled_notify.notify_waiters();
            self.notify_active_execution_idle();
        }
    }

    pub(crate) fn finish_active_execution(&self, execution: &Arc<ActiveExecution>) {
        if !self.is_active(execution) {
            return;
        }
        self.resolve_execution(execution, true);
    }

    fn resolve_execution(&self, execution: &Arc<ActiveExecution>, clear_active: bool) {
        let did_clear_active = if clear_active {
            let mut g = lock(&self.guarded);
            matches!(g.active_execution.as_ref(), Some(active) if Arc::ptr_eq(active, execution))
                .then(|| {
                    g.active_execution = None;
                    true
                })
                .unwrap_or(false)
        } else {
            false
        };
        let mut buffers = lock(&execution.buffers);
        if !buffers.settled {
            buffers.settled = true;
            execution.settled_notify.notify_waiters();
            {
                let mut g = lock(&self.guarded);
                g.completed_executions += 1;
                if !execution.opts.internal {
                    g.user_executions += 1;
                }
                // The freshness memo describes the namespace as of its commit. A settled request
                // that runs user-namespace code or replaces the namespace ends that description.
                if execution.namespace_code || execution.restores_namespace {
                    g.capture_freshness = None;
                    g.freshness_epoch += 1;
                }
            }
            if let Some(callback) = execution.opts.on_late_sent_agent_message.clone() {
                self.register_late_sent_agent_message_handler(&execution.request_id, callback);
            }

            let stdout = std::mem::take(&mut buffers.stdout).finish(execution.max_chars);
            let stderr = std::mem::take(&mut buffers.stderr).finish(execution.max_chars);
            let mut result = buffers.result.take();
            let mut status = buffers.status;
            if let Some(text) = &result
                && let Some((end, _)) = text.char_indices().nth(execution.max_chars)
            {
                // Match the Unicode-scalar limit used for stdout and stderr.
                let mut clipped = text[..end].to_string();
                let _ = write!(
                    clipped,
                    "\n[... output truncated at {} chars ...]",
                    execution.max_chars
                );
                result = Some(clipped);
            }
            let user_aborted = execution
                .opts
                .signal
                .as_ref()
                .is_some_and(AbortSignal::is_aborted);
            if user_aborted {
                status = ExecuteStatus::Aborted;
            }
            // A user abort wins over the limit (plain Ctrl+C: no timeout text, no
            // kill), and a cell that completed ok as its limit fired keeps its ok outcome.
            let timed_out_after_ms = buffers.timed_out_after_ms.filter(|_| {
                !user_aborted
                    && settled_by_interrupt(
                        status,
                        buffers.error.as_ref().map(|e| e.ename.as_str()),
                    )
            });

            let mut background_output = std::mem::take(&mut buffers.background_output);
            buffers.background_output_chars = 0;
            if buffers.background_output_truncated {
                let _ = write!(
                    background_output,
                    "\n[... background output truncated at {MAX_BACKGROUND_OUTPUT_CHARS} chars ...]",
                );
            }
            let done_fields = buffers.done_fields.take();
            let result = ExecuteResult {
                stdout,
                stderr,
                result,
                diffs: (!buffers.diffs.is_empty()).then(|| std::mem::take(&mut buffers.diffs)),
                bash_edit_diffs: std::mem::take(&mut buffers.bash_edit_diffs),
                attachments: (!buffers.attachments.is_empty())
                    .then(|| std::mem::take(&mut buffers.attachments)),
                sent_agent_messages: (!buffers.sent_agent_messages.is_empty())
                    .then(|| std::mem::take(&mut buffers.sent_agent_messages)),
                bash_commands: buffers.bash_commands.take(),
                executed_bash_commands: done_fields
                    .as_ref()
                    .map(crate::kernel::shared::KernelExecutedBashCommand::parse_done_frame)
                    .unwrap_or_default(),
                file_access: done_fields
                    .as_ref()
                    .map(crate::kernel::shared::KernelFileAccess::parse_done_frame)
                    .unwrap_or_default(),
                transcript_reads: (!buffers.transcript_reads.is_empty())
                    .then(|| std::mem::take(&mut buffers.transcript_reads)),
                background_output: (!background_output.is_empty()).then_some(background_output),
                ended_turn: buffers.ended_turn,
                status,
                error: buffers.error.take(),
                duration_ms: execution.started.elapsed().as_millis() as u64,
                timed_out: false,
                kernel_unresponsive: buffers.force_aborted,
                auto_backgrounded: buffers.auto_backgrounded,
                timed_out_after_ms,
            };
            drop(buffers);
            if let Some(tx) = lock(&execution.result_tx).take() {
                let _ = tx.send(Ok(InternalExecuteResult {
                    result,
                    done_fields,
                }));
            }
        }
        if did_clear_active {
            self.notify_active_execution_idle();
        }
    }

    fn register_late_sent_agent_message_handler(
        &self,
        request_id: &str,
        callback: LateSentAgentMessageCallback,
    ) {
        let mut g = lock(&self.guarded);
        g.late_handlers
            .retain(|(existing, _)| existing != request_id);
        g.late_handlers
            .push_back((request_id.to_string(), callback));
        while g.late_handlers.len() > MAX_LATE_SENT_AGENT_MESSAGE_HANDLERS {
            g.late_handlers.pop_front();
        }
    }

    pub(crate) fn dispatch_late_sent_agent_message(
        &self,
        request_id: Option<&str>,
        data: &Value,
    ) -> bool {
        let Some(request_id) = request_id else {
            return false;
        };
        let Some(payload) = data.get(AGENT_MESSAGE_DISPLAY_MIME) else {
            return false;
        };
        let Some(message) = parse_sent_agent_message(payload) else {
            return false;
        };
        let callback = {
            let mut g = lock(&self.guarded);
            let Some(position) = g.late_handlers.iter().position(|(id, _)| id == request_id) else {
                return false;
            };
            let callback = g
                .late_handlers
                .remove(position)
                .expect("position checked")
                .1;
            // Refresh recency, matching the TS map delete+set.
            g.late_handlers
                .push_back((request_id.to_string(), callback.clone()));
            callback
        };
        callback(message);
        true
    }
}

/// Whether a settled cell's outcome is the one the cell-timeout watcher caused: a force-abort,
/// or the `KeyboardInterrupt` the runtime reports for an interrupted cell. A cell that finished
/// ok, or raised its own exception after the label, keeps its own outcome and error.
fn settled_by_interrupt(status: ExecuteStatus, ename: Option<&str>) -> bool {
    match status {
        ExecuteStatus::Ok => false,
        ExecuteStatus::Aborted => true,
        ExecuteStatus::Error => ename == Some("KeyboardInterrupt"),
    }
}

#[cfg(test)]
mod tests {
    use super::{ExecuteStatus, settled_by_interrupt};

    #[test]
    fn the_timeout_label_survives_only_an_interrupt_settle() {
        assert!(!settled_by_interrupt(ExecuteStatus::Ok, None));
        assert!(settled_by_interrupt(ExecuteStatus::Aborted, None));
        assert!(settled_by_interrupt(
            ExecuteStatus::Error,
            Some("KeyboardInterrupt")
        ));
        assert!(!settled_by_interrupt(
            ExecuteStatus::Error,
            Some("ValueError")
        ));
        assert!(!settled_by_interrupt(ExecuteStatus::Error, None));
    }
}
