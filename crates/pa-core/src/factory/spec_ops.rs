//! The spec-operation surface the kernel's validator functions call.
//!
//! One request shape serves both transports: the in-kernel blocking
//! `factory.spec` host request (harness writes run synchronously inside a
//! cell) and the out-of-kernel `prime-agent --prime-agent-harness-request`
//! one-shot (a runtime process with no serving kernel). Both hand the same
//! JSON to [`run_spec_op`].

use serde_json::{Value, json};

use super::pyvalue::{decode_node_table, encode_node_table};
use super::spec::{
    canonicalize_factory_spec,
    compile_factory_dag,
    topological_order,
    validate_factory_machine,
    validate_factory_spec,
};

/// Run one spec operation: `{"op": <name>, "value": <node table>}`.
///
/// Replies: `validate_spec`/`validate_machine` -> `{"errors": [...]}`;
/// `compile_dag` -> `{"machine": <table> | null, "errors": [...]}`;
/// `canonicalize` -> `{"machine": <table>}` or `{"error": <sentence>}`;
/// `topological_order` -> `{"order": [...]}` or `{"error": <sentence>}`.
/// Domain failures are data (the kernel raises them as `ValueError`).
///
/// # Errors
///
/// Returns an error for a malformed request (unknown op, bad node table).
pub fn run_spec_op(request: &Value) -> anyhow::Result<Value> {
    let op = request
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("factory.spec op must be a string"))?;
    let table = request
        .get("value")
        .ok_or_else(|| anyhow::anyhow!("factory.spec value is required"))?;
    let value = decode_node_table(table)?;
    Ok(match op {
        "validate_spec" => json!({ "errors": validate_factory_spec(&value) }),
        "validate_machine" => json!({ "errors": validate_factory_machine(&value) }),
        "compile_dag" => {
            let (machine, errors) = compile_factory_dag(&value);
            json!({
                "machine": machine.as_ref().map(encode_node_table),
                "errors": errors,
            })
        }
        "canonicalize" => match canonicalize_factory_spec(&value) {
            Ok(machine) => json!({ "machine": encode_node_table(&machine) }),
            Err(error) => json!({ "error": error }),
        },
        "topological_order" => match topological_order(&value) {
            Ok(order) => json!({ "order": order }),
            Err(error) => json!({ "error": error }),
        },
        other => anyhow::bail!("unknown factory.spec op {other:?}"),
    })
}
