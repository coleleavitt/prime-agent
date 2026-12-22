//! Host request handling: execute-side requests answered by the host
//! (harness/goal/etc.) and their settle/exit waits.

use futures::FutureExt as _;

use super::{
    Arc,
    Duration,
    END_TURN_REQUEST_TYPE,
    HostRequestPayload,
    Inner,
    MAX_HANDLED_HOST_REQUEST_IDS,
    Value,
    anyhow,
    json,
    lock,
};
use crate::kernel::shared::{HostHandlerFuture, with_host_request_cancellation};

/// The runtime's report that a cell moved to the background ended (`detach`, protocol 6).
const CELL_COMPLETED_REQUEST_TYPE: &str = "cell.completed";

impl Inner {
    /// Dispatch one typed request from kernel code and reply over the
    /// protocol: the manager answers `rlm.end_turn` itself, registered
    /// handlers answer the rest, and unhandled requests answer with an error.
    pub(crate) fn start_host_request(
        self: &Arc<Self>,
        request_id: &str,
        data: &Value,
        traceparent: Option<&str>,
    ) {
        let cancellation = tokio_util::sync::CancellationToken::new();
        {
            let mut g = lock(&self.guarded);
            let (seen, order) = &mut g.handled_host_request_ids;
            if seen.contains(request_id) {
                return;
            }
            seen.insert(request_id.to_string());
            order.push_back(request_id.to_string());
            while seen.len() > MAX_HANDLED_HOST_REQUEST_IDS {
                if let Some(oldest) = order.pop_front() {
                    seen.remove(&oldest);
                } else {
                    break;
                }
            }
            g.host_request_cancellations
                .insert(request_id.to_string(), cancellation.clone());
        }
        // A cell moved to the background kept changing the namespace until it ended: the
        // freshness memo no longer describes it, and the snapshot must catch up.
        if data.get("type").and_then(Value::as_str) == Some(CELL_COMPLETED_REQUEST_TYPE) {
            {
                let mut g = lock(&self.guarded);
                g.capture_freshness = None;
                g.freshness_epoch += 1;
            }
            self.schedule_snapshot();
        }
        let handling = with_host_request_cancellation(cancellation, self.host_request_future(data));
        // The handling span (`host.request`) is the runtime's
        // `kernel.host_request` span's child, so the work a handler starts
        // (a child agent, a plugin call, an MCP call) stays in the cell's
        // trace. The kernel's job reads and bookkeeping open none (`bash.run`
        // carries its own `bash.command` span).
        let request_type = data.get("type").and_then(Value::as_str).unwrap_or_default();
        let mut request: HostHandlerFuture = if request_type.starts_with("bash.")
            || matches!(request_type, "model.info" | "telemetry.emit" | "")
        {
            Box::pin(handling)
        } else {
            let span = tracing::info_span!(
                target: "pa_core::kernel",
                "host.request",
                host_request.type = request_type,
                host_request.rid = request_id,
                traceparent = traceparent,
            );
            Box::pin(tracing::Instrument::instrument(handling, span))
        };
        // Run the handler's synchronous prefix in line, before the reader
        // takes the next frame (TS `repl-manager.ts` dispatches through an
        // async IIFE, whose body runs up to its first await immediately).
        // The kernel orders frames on purpose: `bash.consumed` leaves ahead
        // of the reading cell's `done` so its notice is withdrawn before the
        // turn boundary probes the steering lane. Spawning the whole handler
        // let `done` overtake the withdrawal, the probe saw the stale notice
        // and ended the run, and the withdrawal then left the session idle
        // with nothing queued to resume it.
        let ready = (&mut request).now_or_never();
        let inner = Arc::clone(self);
        let request_id = request_id.to_string();
        let task = tokio::spawn(async move {
            let result = match ready {
                Some(result) => result,
                None => request.await,
            };
            let reply = match result {
                Ok(result) => json!({ "status": "ok", "result": result }),
                Err(error) => {
                    inner.append_diagnostic(&format!(
                        "host request failed for {request_id}: {error:#}"
                    ));
                    json!({ "status": "error", "error": format!("{error:#}") })
                }
            };
            // Settled: a late `host_cancel` for this id has nothing to cancel.
            lock(&inner.guarded)
                .host_request_cancellations
                .remove(&request_id);
            let frame = json!({ "type": "host_reply", "id": request_id, "data": reply });
            if let Err(error) = inner.write_line(&frame).await {
                inner.append_diagnostic(&format!(
                    "failed to send host request reply for {request_id}: {error:#}"
                ));
            }
        });
        let mut g = lock(&self.guarded);
        // Completed task handles are dropped so the inflight set stays bounded.
        g.host_inflight.retain(|handle| !handle.is_finished());
        g.host_inflight.push(task);
    }

    /// Resolve the handler for one request and start it: the returned future
    /// owns everything it needs, so the caller can poll it in line first.
    /// With a session gate set, the gate reviews the request first, the
    /// handler is resolved only once it allows it, and the gate observes the
    /// outcome before the reply is sent.
    fn host_request_future(self: &Arc<Self>, data: &Value) -> HostHandlerFuture {
        let handlers = &self.options.host_handlers;
        let request_type = data
            .get("type")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty());
        // The manager's own answer for `rlm.end_turn`: mark the executing
        // cell, and the flag rides the settled result so the turn ends once
        // the batch settles. Answered here before any host-side gate review
        // so the native terminal call cannot be denied by user policy.
        if request_type == Some(END_TURN_REQUEST_TYPE) {
            let guarded = lock(&self.guarded);
            let execution = guarded.active_execution.clone();
            drop(guarded);
            return Box::pin(async move {
                let execution = execution.ok_or_else(|| {
                    anyhow!("rlm.end_turn has no running cell to end the turn for")
                })?;
                let mut buffers = lock(&execution.buffers);
                // A cell that settled between the clone and this write
                // could not carry the flag: answer the error, never a
                // silent no-op.
                if buffers.settled {
                    return Err(anyhow!("rlm.end_turn arrived after its cell settled"));
                }
                buffers.ended_turn = true;
                Ok(json!({ "endedTurn": true }))
            });
        }
        // The edit diff's fields are the host's to set: whatever the kernel
        // sent is replaced.
        let prepared = self.with_edit_diff_fields(data);
        let data = prepared.as_ref().unwrap_or(data);
        let (Some(gate), Some(request_type)) = (handlers.gate().cloned(), request_type) else {
            let dispatched = dispatch_host_request(&self.bash_jobs, handlers, data);
            if !answers_edit_diffs(data) {
                return dispatched;
            }
            let inner = Arc::clone(self);
            let data = data.clone();
            return Box::pin(async move {
                let outcome = dispatched.await;
                inner.attach_bash_edit_diff(&data, &outcome).await;
                outcome
            });
        };
        let review = gate.review_updating(request_type, data);
        let request_type = request_type.to_string();
        let bash_jobs = Arc::clone(&self.bash_jobs);
        let handlers = handlers.clone();
        let inner = Arc::clone(self);
        let mut data = data.clone();
        Box::pin(async move {
            // A review may wait on the user; a `host_cancel` (the cell was
            // interrupted) stops the wait and refuses the request.
            let review = match crate::kernel::shared::host_request_cancellation() {
                Some(token) => tokio::select! {
                    biased;
                    review = review => review,
                    () = token.cancelled() => {
                        Err("the request was cancelled before it was allowed".to_string())
                    }
                },
                None => review.await,
            };
            match review {
                Err(reason) => return Err(anyhow!("{request_type} refused: {reason}")),
                // A rewrite keeps the request's type.
                Ok(Some(Value::Object(mut updated))) => {
                    updated.insert("type".to_string(), Value::String(request_type.clone()));
                    data = Value::Object(updated);
                    if let Some(prepared) = inner.with_edit_diff_fields(&data) {
                        data = prepared;
                    }
                }
                Ok(Some(_) | None) => {}
            }
            let outcome = dispatch_host_request(&bash_jobs, &handlers, &data).await;
            if answers_edit_diffs(&data) {
                inner.attach_bash_edit_diff(&data, &outcome).await;
            }
            let error = outcome
                .as_ref()
                .err()
                .map(|error| format!("{error:#}"))
                .unwrap_or_default();
            let observed = match &outcome {
                Ok(answer) => Ok(answer),
                Err(_) => Err(error.as_str()),
            };
            gate.after(&request_type, &data, observed).await;
            outcome
        })
    }
}

/// Record a command's changed files in the session's file history, each
/// with its content before the command (`/rewind`'s checkpoints).
fn record_bash_writes(
    history: &crate::file_history::FileHistory,
    priors: &[pa_bash::PriorFile],
) -> std::io::Result<()> {
    use crate::file_history::Prior;
    history.record_writes(
        priors.iter().map(|prior| {
            let before = match &prior.before {
                pa_bash::PriorContent::Absent => Prior::Absent,
                pa_bash::PriorContent::Bytes(bytes) => Prior::Content(bytes),
                pa_bash::PriorContent::Unavailable(reason) => Prior::Unknown(reason),
            };
            (prior.path.as_path(), before)
        }),
        crate::file_history::now_ms(),
    )
}

/// A `bash.run` or `bash.follow`: the requests whose reply can report a
/// command's reap, and so its edit diff.
fn answers_edit_diffs(data: &Value) -> bool {
    matches!(
        data.get("type").and_then(Value::as_str),
        Some("bash.run" | "bash.follow")
    )
}

/// `data` (a `bash.run`) with the edit diff fields the host decides:
/// `editDiff: true` and the snapshot directory when `options` is set and
/// on for the session, plus `editDiffPriors: true` when the session keeps
/// file checkpoints; none otherwise (a kernel-sent value never survives).
/// `None` for any other request.
pub(crate) fn edit_diff_request(
    options: Option<&crate::kernel::shared::BashEditDiffOptions>,
    session_id: Option<&str>,
    data: &Value,
) -> Option<Value> {
    if data.get("type").and_then(Value::as_str) != Some("bash.run") {
        return None;
    }
    let mut data = data.clone();
    let fields = data.as_object_mut()?;
    fields.remove("editDiff");
    fields.remove("editDiffDir");
    fields.remove("editDiffPriors");
    if let Some(options) = options
        && crate::kernel::shared::bash_edit_diff_enabled(options.explicit, session_id)
    {
        fields.insert("editDiff".to_string(), Value::Bool(true));
        fields.insert(
            "editDiffDir".to_string(),
            Value::String(options.dir.to_string_lossy().into_owned()),
        );
        if options.file_history.is_some() {
            fields.insert("editDiffPriors".to_string(), Value::Bool(true));
        }
    }
    Some(data)
}

impl Inner {
    fn with_edit_diff_fields(&self, data: &Value) -> Option<Value> {
        edit_diff_request(
            self.options.bash_edit_diff.as_ref(),
            self.options.session_id.as_deref(),
            data,
        )
    }

    /// A `bash.run`/`bash.follow` reply that reports a reap with an
    /// `editDiff`: take the command's diff from the job table, checkpoint
    /// its changed files for `/rewind` (any command, a backgrounded one
    /// too), and add it to the running cell's display. A reply with no
    /// unsettled cell to take it (a command reaped after its cell) drops the
    /// display, as Claude Code shows none for a backgrounded command.
    async fn attach_bash_edit_diff(&self, data: &Value, outcome: &anyhow::Result<Value>) {
        use crate::kernel::shared::BashEditDiffOutcome;
        let Some(options) = &self.options.bash_edit_diff else {
            return;
        };
        let Ok(answer) = outcome else {
            return;
        };
        let Some(summary) = answer.get("editDiff") else {
            return;
        };
        let report = |outcome: BashEditDiffOutcome| {
            if let Some(callback) = &options.on_outcome {
                callback(outcome);
            }
        };
        let snapshot_ms = summary
            .get("snapshotMs")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        if summary.get("skipped").and_then(Value::as_bool) == Some(true) {
            let reason = match summary.get("skipReason").and_then(Value::as_str) {
                Some("git_operation") => "git_operation",
                Some("not_a_repo") => "not_a_repo",
                Some("given_up") => "given_up",
                Some("sandbox") => "sandbox",
                Some(_) | None => "interrupted",
            };
            report(BashEditDiffOutcome {
                outcome: "skipped",
                skip_reason: Some(reason),
                files_changed: 0,
                snapshot_ms,
            });
            return;
        }
        let id = match data.get("type").and_then(Value::as_str) {
            Some("bash.run") => answer.get("job").and_then(|job| job.get("id")),
            _ => data.get("id"),
        };
        let Some(mut diff) = id
            .and_then(Value::as_str)
            .and_then(|id| self.bash_jobs.take_edit_diff(id))
        else {
            return;
        };
        let priors = std::mem::take(&mut diff.priors);
        if let Some(history) = options.file_history.clone()
            && !priors.is_empty()
        {
            let recorded =
                tokio::task::spawn_blocking(move || record_bash_writes(&history, &priors)).await;
            match recorded {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.append_diagnostic(&format!(
                    "file history: recording a bash command's changes failed: {error}"
                )),
                Err(join) => self.append_diagnostic(&format!(
                    "file history: the bash record task failed: {join}"
                )),
            }
        }
        let files_changed = u64::try_from(diff.changed_files.len()).unwrap_or(u64::MAX);
        let outcome = match (diff.unavailable, diff.shared, diff.changed_files.is_empty()) {
            (true, _, _) => "unavailable",
            (false, true, _) => "shared",
            (false, false, true) => "empty",
            (false, false, false) => "shown",
        };
        let execution = lock(&self.guarded).active_execution.clone();
        let attached = execution.is_some_and(|execution| {
            let mut buffers = lock(&execution.buffers);
            if buffers.settled {
                return false;
            }
            buffers.bash_edit_diffs.push(diff);
            true
        });
        report(if attached {
            BashEditDiffOutcome {
                outcome,
                skip_reason: None,
                files_changed,
                snapshot_ms,
            }
        } else {
            BashEditDiffOutcome {
                outcome: "skipped",
                skip_reason: Some("background"),
                files_changed,
                snapshot_ms,
            }
        });
    }
}

/// Resolve the handler for one request and start it.
fn dispatch_host_request(
    bash_jobs: &Arc<pa_bash::JobTable>,
    handlers: &crate::kernel::shared::HostRequestHandlers,
    data: &Value,
) -> HostHandlerFuture {
    let Some(obj) = data.as_object() else {
        return Box::pin(async { Err(anyhow!("host request payload must be an object")) });
    };
    let Some(request_type) = obj
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return Box::pin(async { Err(anyhow!("host request payload must have a string type")) });
    };
    if pa_bash::REQUEST_TYPES.contains(&request_type) {
        // The kernel's bash() commands run here, on the kernel's behalf
        // (its cwd and environment ride on every request). The answer may
        // block (a run or a follow waits for the job's events), so it runs
        // on a blocking thread. A `host_cancel` (the kernel was
        // interrupted while it waited) ends a `bash.run`: its job is
        // killed and the run still answers, once the group is gone; the
        // other requests treat cancellation as advisory.
        let table = Arc::clone(bash_jobs);
        let data = data.clone();
        return Box::pin(async move {
            let cancel = pa_bash::RunCancel::default();
            let canceller = cancel.clone();
            let mut answer = tokio::task::spawn_blocking(move || {
                pa_bash::handle_cancellable(&table, &data, &canceller)
            });
            let token = crate::kernel::shared::host_request_cancellation();
            let reply = match token {
                Some(token) => {
                    tokio::select! {
                        reply = &mut answer => reply,
                        () = token.cancelled() => {
                            cancel.cancel();
                            answer.await
                        }
                    }
                }
                None => answer.await,
            };
            reply.map_err(|error| anyhow!("bash host request failed: {error}"))
        });
    }
    let Some(handler) = handlers.get(request_type).cloned() else {
        let error =
            anyhow!("host request type \"{request_type}\" is not available in this session");
        return Box::pin(async move { Err(error) });
    };
    handler(HostRequestPayload { data: data.clone() })
}

impl Inner {
    /// Wait (bounded) for the in-flight host request tasks to settle.
    pub(crate) async fn wait_for_host_requests_to_settle(
        &self,
        tasks: Vec<tokio::task::JoinHandle<()>>,
        timeout_ms: u64,
    ) {
        let all = async {
            for task in tasks {
                let _ = task.await;
            }
        };
        if tokio::time::timeout(Duration::from_millis(timeout_ms), all)
            .await
            .is_err()
        {
            self.append_diagnostic(&format!(
                "timed out waiting {timeout_ms}ms for host request task(s) during shutdown"
            ));
        }
    }

    pub(crate) async fn wait_for_kernel_exit(&self) {
        let exit_rx = match lock(&self.child).as_ref() {
            Some(child) => child.exit_rx.clone(),
            None => return,
        };
        let mut exit_rx = exit_rx;
        if exit_rx.borrow().is_some() {
            return;
        }
        loop {
            if exit_rx.borrow().is_some() {
                return;
            }
            if exit_rx.changed().await.is_err() {
                return;
            }
        }
    }
}
