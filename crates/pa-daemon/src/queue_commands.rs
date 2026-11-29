//! Queue-lane mutation command: `mutate_queued_message`.
//! Wire contract: `get_queue` and the
//! `session_action_update` events expose each lane's message previews,
//! and a mutation addresses one preview by `lane` + `index` + `expectedText`.

use pa_types::sync::MutexExt;
use serde_json::Value;

use crate::protocol::{DaemonResponse, response_failure, response_success};
use crate::worker::{Lane, TurnSettle, Worker, parse_prompt_images};

/// The wire lane names: `"steering"` and `"followUp"`.
fn wire_lane(value: Option<&Value>) -> Option<Lane> {
    match value.and_then(Value::as_str) {
        Some("steering") => Some(Lane::Steering),
        Some("followUp") => Some(Lane::FollowUp),
        _ => None,
    }
}

impl Worker {
    /// `mutate_queued_message { lane, index, expectedText, mutation }`:
    /// apply one delete/move/replace against the queue preview.
    /// Rejections are statuses, not errors; only a malformed request fails the command.
    pub(crate) fn handle_mutate_queued_message(&self, payload: &Value) -> DaemonResponse {
        // The delete error the rejected waiter sees; a prompt_and_wait
        // caller surfaces it as the command failure.
        const DELETED: &str = crate::worker::QUEUED_PROMPT_DELETED;
        if let Err(response) = self.require_created("mutate_queued_message") {
            return response;
        }
        let Some(lane) = wire_lane(payload.get("lane")) else {
            return response_failure(
                None,
                "mutate_queued_message",
                "mutate_queued_message requires lane \"steering\" or \"followUp\"",
                None,
            );
        };
        let Some(index) = payload.get("index").and_then(Value::as_u64) else {
            return response_failure(
                None,
                "mutate_queued_message",
                "mutate_queued_message requires an index",
                None,
            );
        };
        let expected = payload
            .get("expectedText")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(mutation) = payload.get("mutation") else {
            return response_failure(
                None,
                "mutate_queued_message",
                "mutate_queued_message requires a mutation",
                None,
            );
        };
        let mutation_type = mutation
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(mutation_type, "delete" | "move" | "replace") {
            return response_failure(
                None,
                "mutate_queued_message",
                "mutate_queued_message requires mutation.type \"delete\", \"move\", or \"replace\"",
                None,
            );
        }
        let index = index as usize;
        let (status, queue_changed): (&'static str, bool) = {
            let mut core = self.core.lock_or_recover();
            let status = match lane {
                Lane::Steering => mutate_lane(
                    &mut core.steering,
                    index,
                    expected,
                    mutation,
                    mutation_type,
                    DELETED,
                ),
                Lane::FollowUp => mutate_lane(
                    &mut core.follow_up,
                    index,
                    expected,
                    mutation,
                    mutation_type,
                    DELETED,
                ),
            };
            if status == "applied" {
                // A replace onto another lane is an arrival there: the item
                // keeps its priority and enqueues by it. The non-overlapping
                // direction pairs only - `target != lane` holds for every reached arm.
                if mutation_type == "replace"
                    && let Some(target) =
                        wire_lane(mutation.get("lane")).filter(|target| *target != lane)
                {
                    let item = match (lane, target) {
                        (Lane::Steering, Lane::FollowUp) => core.steering.remove(index),
                        (Lane::FollowUp, Lane::Steering) => core.follow_up.remove(index),
                        _ => None,
                    };
                    if let Some(item) = item {
                        let target_lane = match target {
                            Lane::Steering => &mut core.steering,
                            Lane::FollowUp => &mut core.follow_up,
                        };
                        crate::worker::enqueue_priority(target_lane, item);
                    }
                }
                crate::worker::clear_withdrawn_progress_note(&core, self.engine.as_ref());
                (status, true)
            } else {
                (status, false)
            }
        };
        // Every applied mutation resumes the suspension (TS's delete and
        // replace arms call resumeQueuedWork).
        if status == "applied" {
            self.resume_queued_input();
        }
        let response = response_success(
            None,
            "mutate_queued_message",
            Some(serde_json::json!({ "status": status })),
        );
        if !queue_changed {
            return response;
        }
        // Same post-mutation flow as the admission paths: persist the lanes,
        // push the projection, and wake the turn runner.
        let core = self.core.lock_or_recover();
        let snapshot = Self::snapshot_locked(&core);
        drop(core);
        // The edit refreshed the lanes: the verdict follows them (a delete
        // of the last queued item settles the session back to idle).
        self.checkpoint_queue(crate::worker::QueueCheckpoint::Settle {
            operation: "queue_mutated",
        });
        let _ = self.emit_action_update(&snapshot);
        if mutation_type != "move" {
            self.work_notify.notify_one();
        }
        response
    }
}

/// Apply one mutation to a lane; the caller owns the cross-lane move a
/// replace-with-lane-change implies.
fn mutate_lane(
    lane: &mut std::collections::VecDeque<crate::worker::QueuedItem>,
    index: usize,
    expected: &str,
    mutation: &Value,
    mutation_type: &str,
    deleted_message: &str,
) -> &'static str {
    let Some(item) = lane.get_mut(index) else {
        return "rejected";
    };
    // The visible preview is the row the client saw in
    // `get_queue`/`session_action_update`: the labeled preview when
    // present, else the message text.
    if item.preview.as_deref().unwrap_or(item.message.as_str()) != expected {
        return "rejected";
    }
    match mutation_type {
        "delete" => {
            if let Some(mut item) = lane.remove(index)
                && let Some(done) = item.done.take()
            {
                let _ = done.send(TurnSettle::Withdrawn(deleted_message.to_string()));
            }
        }
        "move" => {
            let direction = mutation
                .get("direction")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let target = index as i64 + direction;
            if target < 0 || target as usize >= lane.len() || direction == 0 {
                return "rejected";
            }
            lane.swap(index, target as usize);
        }
        "replace" => {
            // A replace is rejected when the turn's primary delivery record
            // is not a plain user message: editing only `message` would
            // leave the turn delivering the old injected row.
            if item.custom_message.is_some() || item.agent_message.is_some() {
                return "rejected";
            }
            let Some(text) = mutation.get("text").and_then(Value::as_str) else {
                return "rejected";
            };
            item.message = text.to_string();
            // The edited row loses its labeled preview: the client's
            // own text becomes the preview.
            item.preview = None;
            // `images` present clears or replaces the attachments; absent keeps them.
            if mutation.get("images").is_some() {
                item.images = parse_prompt_images(mutation);
            }
        }
        _ => return "rejected",
    }
    "applied"
}
