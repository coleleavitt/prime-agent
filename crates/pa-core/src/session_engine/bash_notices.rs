//! The kernel notice seam (the TS async-bash-completion wake): the
//! `bash.completed`/`bash.consumed` notices plus the `factory.progress`
//! run-milestone notice that rides the same steering delivery. Here live
//! the shared notice types, the TS payload validation, and the
//! host-handler registration, plus the in-process sinks a daemonless
//! embedding uses — the notice row steers onto the session's own agent
//! and the embedding's wake fires.

use std::sync::{Arc, Mutex, Weak};

use pa_agent::types::AgentMessage;
use pa_types::session::CustomMessage;
use serde_json::Value;

use super::messages::{
    self,
    ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
    ASYNC_BASH_COMPLETION_PREVIEW_LABEL,
    FACTORY_PROGRESS_PREVIEW_LABEL,
};
use super::{SessionAgentMessage, session_message_to_loop};
use crate::kernel::shared::{
    BASH_BACKGROUND_REQUEST_TYPE,
    BASH_COMPLETED_REQUEST_TYPE,
    HostRequestHandlers,
    host_handler,
};

/// One kernel notice the host admits as a steering row (TS
/// `_promptInjectedMessage` with `streamingBehavior: "steer"`,
/// `queueIfBusy`, and `resumeIfIdle`): a detached bash completion
/// (`bash.completed`) or a factory run milestone (`factory.progress`).
#[derive(Debug, Clone)]
pub struct KernelNotice {
    /// The durable custom row the woken or steered turn carries.
    pub row: CustomMessage,
    /// The queue strip's label for the row's preview.
    pub preview_label: &'static str,
}

impl KernelNotice {
    /// The `[bash-done]` notice for one finished detached command.
    #[must_use]
    pub fn bash_completion(pid: u32, command: &str, exit_code: i64) -> Self {
        Self::bash_completion_with_output(pid, command, exit_code, None, None)
    }

    /// [`Self::bash_completion`] with the end of the output and the run
    /// time the kernel reported.
    #[must_use]
    pub fn bash_completion_with_output(
        pid: u32,
        command: &str,
        exit_code: i64,
        output: Option<&messages::BashCompletionOutput>,
        duration_ms: Option<u64>,
    ) -> Self {
        Self {
            row: messages::create_async_bash_completion_message_with_output(
                pid,
                command,
                exit_code,
                output,
                duration_ms,
                crate::autonomous::now_millis(),
            ),
            preview_label: ASYNC_BASH_COMPLETION_PREVIEW_LABEL,
        }
    }
}

/// The queue-admission seam for one kernel notice (the daemon worker's
/// steering lane + runner wake + recovery busy-evidence; the in-process
/// sinks below steer onto the session's own agent).
pub type KernelNoticeSink = Arc<dyn Fn(KernelNotice) + Send + Sync>;

/// The kernel read a finished command's result before its notice
/// delivered (the `bash.consumed` host request): the queued notice is stale.
#[derive(Debug, Clone)]
pub struct BashConsumedNotice {
    pub pid: u32,
    pub command: String,
}

/// The queue-withdrawal seam for one consumed notice.
pub type BashConsumedSink = Arc<dyn Fn(BashConsumedNotice) + Send + Sync>;

/// The daemonless embedding's wake (TS `resumeIfIdle`): fires after a
/// notice admits its row, so the embedding resumes the idle run.
pub type BashNoticeWake = Arc<dyn Fn() + Send + Sync>;

/// The `bash.completed`/`bash.consumed`/`factory.progress` kernel host
/// handlers (TS `createAsyncBashCompletionHostHandler`,
/// `createAsyncBashConsumedHostHandler`, `createFactoryProgressHostHandler`).
pub fn register_kernel_notice_host_handlers(
    notice: KernelNoticeSink,
    consumed: BashConsumedSink,
    handlers: &mut HostRequestHandlers,
) {
    let completion = Arc::clone(&notice);
    handlers.register(
        BASH_COMPLETED_REQUEST_TYPE,
        host_handler(move |payload| {
            let completion = completion.clone();
            Box::pin(async move {
                let notice = validate_completion(&payload.data)?;
                // Any closed-session gate is the sink's (the daemon
                // worker refuses injections after kill/shutdown like TS
                // `_disposed`; the in-process sinks bind a weak agent).
                completion(notice);
                Ok(serde_json::json!({}))
            })
        }),
    );
    // The kernel asks before a command that may run git goes on in the
    // background (its `bash(timeout=)` expired, or its cell ended without
    // awaiting it): the session's features review the request, and a
    // refusal makes the kernel kill the command instead. Allowed, it needs
    // nothing more from the host.
    handlers.register(
        BASH_BACKGROUND_REQUEST_TYPE,
        host_handler(|_payload| Box::pin(async { Ok(serde_json::json!({})) })),
    );
    handlers.register(
        "bash.consumed",
        host_handler(move |payload| {
            let consumed = consumed.clone();
            Box::pin(async move {
                let notice = validate_consumed(&payload.data)?;
                consumed(notice);
                Ok(serde_json::json!({}))
            })
        }),
    );
    handlers.register(
        "factory.progress",
        host_handler(move |payload| {
            let notice = notice.clone();
            Box::pin(async move {
                notice(validate_factory_progress(&payload.data)?);
                Ok(serde_json::json!({}))
            })
        }),
    );
}

/// TS `createAsyncBashCompletionHostHandler` validation: a positive
/// integer pid, a non-empty string command, an integer exit code. The
/// output's end (`outputTail`, `outputBytes`, `outputPath`) and the run time
/// (`durationMs`) are optional: an older runtime sends neither.
fn validate_completion(data: &Value) -> anyhow::Result<KernelNotice> {
    let consumed = validate_consumed(data)?;
    let exit_code = data
        .get("exitCode")
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("bash.completed exitCode must be an integer"))?;
    let output =
        data.get("outputTail")
            .and_then(Value::as_str)
            .map(|tail| messages::BashCompletionOutput {
                tail: tail.to_string(),
                bytes: data
                    .get("outputBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(tail.len() as u64),
                file: data
                    .get("outputPath")
                    .and_then(Value::as_str)
                    .filter(|path| !path.is_empty())
                    .map(str::to_string),
            });
    Ok(KernelNotice::bash_completion_with_output(
        consumed.pid,
        &consumed.command,
        exit_code,
        output.as_ref(),
        data.get("durationMs").and_then(Value::as_u64),
    ))
}

/// TS `createAsyncBashConsumedHostHandler` validation: a positive integer pid and a
/// non-empty command (pids are reused across handles, so the command disambiguates).
fn validate_consumed(data: &Value) -> anyhow::Result<BashConsumedNotice> {
    let pid = data
        .get("pid")
        .and_then(Value::as_u64)
        .filter(|pid| *pid > 0 && u32::try_from(*pid).is_ok())
        .ok_or_else(|| anyhow::anyhow!("bash.completed pid must be a positive integer"))?
        as u32;
    let command = data
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| !command.is_empty())
        .ok_or_else(|| anyhow::anyhow!("bash.completed command must be a non-empty string"))?
        .to_string();
    Ok(BashConsumedNotice { pid, command })
}

/// The kernel factory executor's milestone payload (`FactoryExecutor._milestone`
/// in `rlm/factory.py`): non-empty `run_id`, `kind`, and `detail` strings, and
/// an optional non-empty `node` string.
fn validate_factory_progress(data: &Value) -> anyhow::Result<KernelNotice> {
    let text = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| anyhow::anyhow!("factory.progress {key} must be a non-empty string"))
    };
    let node = data
        .get("node")
        .is_some()
        .then(|| text("node"))
        .transpose()?;
    Ok(KernelNotice {
        row: messages::create_factory_progress_message(
            text("run_id")?,
            text("kind")?,
            node,
            text("detail")?,
            crate::autonomous::now_millis(),
        ),
        preview_label: FACTORY_PROGRESS_PREVIEW_LABEL,
    })
}

/// The session's agent through which the in-process sinks steer and
/// withdraw: late-bound because the handlers register before the agent
/// exists, and weak so the handler -> agent -> kernel -> handler graph
/// stays acyclic (a dropped session's handlers bind nothing).
pub type BashNoticeAgentSlot = Arc<Mutex<Option<Weak<pa_agent::agent::Agent>>>>;

/// The in-process sinks over one session's own agent (the daemonless
/// embeddings): a notice steers its row (`[bash-done]` or
/// `[factory-progress]`) onto the agent's steering queue and fires the
/// embedding's wake (TS `queueIfBusy: true` + `resumeIfIdle: true` — the
/// row rides the steering lane and the embedding resumes the idle run); a
/// consumed notice withdraws the queued completion row.
pub fn register_in_process_kernel_notice_handlers(
    wake: &BashNoticeWake,
    agent_slot: &BashNoticeAgentSlot,
    handlers: &mut HostRequestHandlers,
) {
    let notice_wake = Arc::clone(wake);
    let notice_slot = Arc::clone(agent_slot);
    let notice: KernelNoticeSink = Arc::new(move |notice| {
        let Some(agent) = bound_agent(&notice_slot) else {
            return;
        };
        let Some(row) = session_message_to_loop(&SessionAgentMessage::Custom(notice.row)) else {
            return;
        };
        agent.steer(row);
        notice_wake();
    });
    let consumed_slot = Arc::clone(agent_slot);
    let consumed: BashConsumedSink = Arc::new(move |notice| {
        let Some(agent) = bound_agent(&consumed_slot) else {
            return;
        };
        // One read withdraws one notice (TS 5865-5869; the daemon's
        // front-most rule): pid reuse can queue an identical key twice
        // and the read belongs to the older handle.
        let withdrawn = std::cell::Cell::new(false);
        agent.remove_queued_messages(|row| {
            !withdrawn.get() && is_queued_completion_row(row, &notice) && {
                withdrawn.set(true);
                true
            }
        });
    });
    register_kernel_notice_host_handlers(notice, consumed, handlers);
}

/// The bound agent behind the late slot, when the session still lives.
fn bound_agent(slot: &BashNoticeAgentSlot) -> Option<Arc<pa_agent::agent::Agent>> {
    slot.lock()
        .expect("bash notice agent slot lock")
        .as_ref()
        .and_then(Weak::upgrade)
}

/// Whether one queued loop row is the completion notice for this
/// pid+command (the row's details carry both — pids alone are reused).
fn is_queued_completion_row(row: &AgentMessage, notice: &BashConsumedNotice) -> bool {
    let AgentMessage::Custom(custom) = row else {
        return false;
    };
    custom.payload.get("customType").and_then(Value::as_str)
        == Some(ASYNC_BASH_COMPLETION_CUSTOM_TYPE)
        && custom
            .payload
            .pointer("/details/pid")
            .and_then(Value::as_u64)
            == Some(u64::from(notice.pid))
        && custom
            .payload
            .pointer("/details/command")
            .and_then(Value::as_str)
            == Some(notice.command.as_str())
}
