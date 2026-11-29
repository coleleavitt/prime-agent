//! The factory's kernel host requests: the thin `rlm.factory` client's
//! surface over this session's executor.
//!
//! - `factory.spec` serves the validator functions (and every
//!   `rlm.harness` factory write): one spec operation per request.
//! - `factory.library` serves the machine library functions
//!   ([`super::library`]): one library operation per request.
//! - `factory.run` / `.status` / `.stop` / `.resume` / `.graph` / `.watch`
//!   drive the executor; `factory.machine` serves `export_machine`'s run
//!   lookup.
//!
//! Executor replies are `{"result": ...}`, or `{"error": <sentence>}` for a
//! refusal the kernel raises as `ValueError` (unknown runs, invalid specs,
//! a resume of a run that is not paused); a malformed request is a host
//! error (`RuntimeError`). The executor requests ride the same opt-in gate
//! as the kernel client: while `factory.enabled` is off they refuse with
//! the one disabled sentence.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use super::executor::model::LibraryOrigin;
use super::executor::{FactoryExecutor, FactoryRefusal, ResolvedSubagent, RunRequest};
use super::lane::{FACTORY_DISABLED_MESSAGE, factory_enabled_in};
use super::pyvalue::{PyValue, decode_node_table};
use crate::kernel::shared::{HostRequestHandlers, host_handler};

/// Register `factory.spec` and `factory.library`, which every session
/// serves (neither validation nor the machine library needs an executor).
/// The library's work is blocking file I/O, so it runs on the blocking pool.
pub fn register_session_free_factory_handlers(handlers: &mut HostRequestHandlers) {
    handlers.register(
        "factory.spec",
        host_handler(|payload| async move { super::spec_ops::run_spec_op(&payload.data) }),
    );
    handlers.register(
        "factory.library",
        host_handler(|payload| async move {
            tokio::task::spawn_blocking(move || super::library::handle_request(&payload.data))
                .await
                .map_err(anyhow::Error::from)?
        }),
    );
}

/// Register the executor requests over one session's executor; `agent_dir`
/// holds the `factory.enabled` setting the gate reads.
pub fn register_factory_executor_handlers(
    handlers: &mut HostRequestHandlers,
    executor: &Arc<FactoryExecutor>,
    agent_dir: &Path,
) {
    for request_type in [
        "factory.run",
        "factory.status",
        "factory.stop",
        "factory.resume",
        "factory.graph",
        "factory.watch",
        "factory.machine",
    ] {
        let executor = Arc::clone(executor);
        let agent_dir = agent_dir.to_path_buf();
        handlers.register(
            request_type,
            host_handler(move |payload| {
                let executor = Arc::clone(&executor);
                let agent_dir = agent_dir.clone();
                async move {
                    let reply = handle(&executor, &agent_dir, request_type, &payload.data).await?;
                    Ok(match reply {
                        Ok(result) => json!({ "result": result }),
                        Err(FactoryRefusal(error)) => json!({ "error": error }),
                    })
                }
            }),
        );
    }
}

fn string_field<'a>(data: &'a Value, key: &str, request_type: &str) -> anyhow::Result<&'a str> {
    data.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("{request_type} {key} must be a string"))
}

/// The run request a `factory.run` payload carries: `spec_id`, `name`, and
/// a node table whose root is `{"spec": ..., "subagents": {ref: null |
/// {"content", "model", "thinking"}}}`, plus the library origin of a
/// template run (`machine`, `machine_path`).
fn run_request(data: &Value) -> anyhow::Result<RunRequest> {
    let spec_id = string_field(data, "spec_id", "factory.run")?.to_string();
    let name = data.get("name").and_then(Value::as_str).map(str::to_string);
    let root = decode_node_table(
        data.get("value")
            .ok_or_else(|| anyhow::anyhow!("factory.run value is required"))?,
    )?;
    let mut subagents = HashMap::new();
    if let PyValue::Dict(pairs) = root.get("subagents") {
        for (reference, entry) in pairs {
            let Some(reference) = reference.as_str() else {
                continue;
            };
            let resolved = entry.is_dict().then(|| ResolvedSubagent {
                content: entry.get("content").clone(),
                model: entry.get("model").clone(),
                thinking: entry.get("thinking").clone(),
            });
            subagents.insert(reference.to_string(), resolved);
        }
    }
    let library = data
        .get("machine")
        .and_then(Value::as_str)
        .map(|machine| LibraryOrigin {
            name: machine.to_string(),
            path: data
                .get("machine_path")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    Ok(RunRequest {
        spec_id,
        name,
        spec: root.get("spec").clone(),
        subagents,
        library,
    })
}

async fn handle(
    executor: &FactoryExecutor,
    agent_dir: &std::path::Path,
    request_type: &str,
    data: &Value,
) -> anyhow::Result<Result<Value, FactoryRefusal>> {
    if request_type == "factory.machine" {
        let run_id = string_field(data, "run_id", request_type)?;
        return Ok(Ok(executor.run_machine(run_id).unwrap_or(Value::Null)));
    }
    if !factory_enabled_in(agent_dir) {
        return Ok(Err(FactoryRefusal(FACTORY_DISABLED_MESSAGE.to_string())));
    }
    let reply = match request_type {
        "factory.run" => executor.run(run_request(data)?).await,
        "factory.status" => executor.status(string_field(data, "run_id", request_type)?),
        "factory.stop" => {
            executor
                .stop(string_field(data, "run_id", request_type)?)
                .await
        }
        "factory.resume" => {
            executor
                .resume(string_field(data, "run_id", request_type)?)
                .await
        }
        "factory.watch" => {
            let run_id = string_field(data, "run_id", request_type)?;
            let timeout = data.get("timeout").and_then(Value::as_f64);
            executor.watch(run_id, timeout, compact_view(data)).await
        }
        _ => graph(executor, data),
    };
    // The model now holds the run's state it just read: a notice for that
    // state still queued in the session would only repeat it.
    if reply.is_ok()
        && matches!(
            request_type,
            "factory.status" | "factory.watch" | "factory.stop"
        )
    {
        executor.observed(string_field(data, "run_id", request_type)?);
    }
    Ok(reply)
}

/// The `compact` flag a graph or watch request asks for (the kernel API's
/// default is the full view).
fn compact_view(data: &Value) -> bool {
    data.get("compact")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// `factory.graph`: no `ref` lists every reportable run; a `ref` naming a
/// live run returns its snapshot; otherwise the stored spec the client
/// resolved (`spec_id` + a `spec` node table) answers with its static
/// structure.
fn graph(executor: &FactoryExecutor, data: &Value) -> Result<Value, FactoryRefusal> {
    let reference = data.get("ref").and_then(Value::as_str);
    if let Some(snapshot) = executor.graph(reference, compact_view(data)) {
        return Ok(snapshot);
    }
    let reference = reference.unwrap_or_default();
    let stored = data
        .get("spec")
        .and_then(|table| decode_node_table(table).ok())
        .zip(data.get("spec_id").and_then(Value::as_str));
    let Some((spec, spec_id)) = stored else {
        return Err(FactoryRefusal(format!(
            "unknown factory run or spec {}",
            super::pyvalue::py_str_repr(reference)
        )));
    };
    executor.spec_graph(reference, spec_id, &spec)
}
