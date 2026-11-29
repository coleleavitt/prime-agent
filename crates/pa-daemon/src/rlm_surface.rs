//! The RLM child-management surface: the worker arms for
//! `cancel_rlm_child`, `delete_rlm_subagent`, and `set_rlm_max_depth`.
//! Each handler answers the exact TS wire shape; the behavior lives in
//! the engine seams and the supervisor-backed children registry.

use serde_json::{Value, json};

use crate::protocol::{DaemonResponse, response_failure, response_success};
use crate::worker::Worker;

impl Worker {
    /// `cancel_rlm_child`: cancel one live child run by id. The TS wire contract is `{ cancelled:
    /// boolean }` - an unknown or already-settled child id answers `false`, never an error.
    pub(crate) async fn handle_cancel_rlm_child(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("cancel_rlm_child") {
            return response;
        }
        let Some(child_id) = payload.get("childId").and_then(Value::as_str) else {
            return response_failure(
                None,
                "cancel_rlm_child",
                "cancel_rlm_child requires a childId",
                None,
            );
        };
        let cancelled = self.engine.cancel_rlm_child(child_id).await;
        response_success(
            None,
            "cancel_rlm_child",
            Some(json!({ "cancelled": cancelled })),
        )
    }

    /// `delete_rlm_subagent`: delete one inactive child by id. The TS
    /// wire contract is `{ deleted: boolean }`, plus `reason: "running"`
    /// when a live child refused the delete; a teardown failure surfaces as the command failure.
    pub(crate) async fn handle_delete_rlm_subagent(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("delete_rlm_subagent") {
            return response;
        }
        let Some(child_id) = payload.get("childId").and_then(Value::as_str) else {
            return response_failure(
                None,
                "delete_rlm_subagent",
                "delete_rlm_subagent requires a childId",
                None,
            );
        };
        match self.engine.delete_rlm_subagent(child_id).await {
            Ok("deleted") => response_success(
                None,
                "delete_rlm_subagent",
                Some(json!({ "deleted": true })),
            ),
            Ok("running") => response_success(
                None,
                "delete_rlm_subagent",
                Some(json!({ "deleted": false, "reason": "running" })),
            ),
            Ok(_) => response_success(
                None,
                "delete_rlm_subagent",
                Some(json!({ "deleted": false })),
            ),
            Err(error) => response_failure(None, "delete_rlm_subagent", &error.to_string(), None),
        }
    }

    /// `set_rlm_max_depth`: set the session's recursion bound, optionally persisting it as the
    /// global settings default. The response is the TS `SetRlmMaxDepthResult` wire object.
    pub(crate) async fn handle_set_rlm_max_depth(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_rlm_max_depth") {
            return response;
        }
        let Some(max_depth) = payload.get("maxDepth").and_then(Value::as_u64) else {
            return response_failure(
                None,
                "set_rlm_max_depth",
                "RLM max depth must be a non-negative integer.",
                None,
            );
        };
        let global = payload.get("global").and_then(Value::as_bool) == Some(true);
        // The engine call blocks on the engine runtime (the durable
        // `rlm_max_depth_state` write takes the engine session lock), so it
        // runs on a blocking thread — a direct call would `block_on` from
        // inside the worker's runtime and die.
        let engine = std::sync::Arc::clone(&self.engine);
        let result =
            tokio::task::spawn_blocking(move || engine.set_rlm_max_depth(max_depth, global))
                .await
                .unwrap_or_else(|error| Err(anyhow::anyhow!("RLM max depth task failed: {error}")));
        match result {
            Ok(result) => response_success(None, "set_rlm_max_depth", Some(result)),
            Err(error) => response_failure(None, "set_rlm_max_depth", &error.to_string(), None),
        }
    }
}
