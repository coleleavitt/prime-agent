//! Settlement: evaluating settled entries' transitions, applying a
//! child's result, and the instance and entry failure policies.

use std::sync::Arc;

use serde_json::Value;

use super::{MilestoneCall, Slot, binding_lane};
use crate::factory::executor::binding::{ANSWER_CAPTURE_CAP, char_prefix, guard_passes, json_repr};
use crate::factory::executor::model::{
    EventAt,
    FactoryRun,
    JoinMark,
    PendingEvaluation,
    RunState,
    Status,
    kind,
};
use crate::factory::executor::{Inner, RunCell};
use crate::factory::pyvalue::py_str_repr;
use crate::factory::spec::NODE_RETRIES_DEFAULT;
use crate::session_engine::rlm_host::RlmChildResult;

impl Inner {
    /// Evaluate every queued settle's outgoing transitions once: every
    /// passing guard fires (fan-out is legal), a join fires once per
    /// source-settle combination, a fire enters the target unless it is
    /// out of `max_entries` (`transition_blocked`). Exceeding
    /// `max_transitions` pauses the run once with the settle unconsumed and
    /// the transition index recorded, so resume never re-fires.
    pub(super) async fn evaluate_settles(&self, cell: &Arc<RunCell>) {
        let pause = cell.with(|run| {
            while run.state == RunState::Running {
                let Some(pending) = run.pending_evaluations.pop_front() else {
                    break;
                };
                let Some(position) = run.position(&pending.state_id) else {
                    continue;
                };
                let entry_index = pending.entry;
                {
                    let entry = &mut run.states[position].entries[entry_index];
                    if entry.consumed || !entry.is_settle {
                        continue;
                    }
                    entry.consumed = true;
                }
                let outputs = run.states[position].entries[entry_index]
                    .outputs
                    .clone()
                    .unwrap_or_default();
                let transitions = run
                    .transitions_from
                    .get(&pending.state_id)
                    .cloned()
                    .unwrap_or_default();
                for (local_index, transition_index) in transitions.iter().enumerate() {
                    if local_index < pending.resume_from {
                        continue;
                    }
                    let transition = run.transition(*transition_index).clone();
                    let from_field = transition.get("from").cloned().unwrap_or(Value::Null);
                    let target_id = transition
                        .get("to")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let mut join: Option<JoinMark> = None;
                    if let Value::Array(sources) = &from_field {
                        let mut signature = Vec::with_capacity(sources.len());
                        let mut complete = true;
                        for source in sources.iter().filter_map(Value::as_str) {
                            let latest = run
                                .position(source)
                                .and_then(|src| run.states[src].latest_settle())
                                .map(|entry| entry.index);
                            if let Some(index) = latest {
                                signature.push((source.to_string(), index));
                            } else {
                                complete = false;
                                break;
                            }
                        }
                        if !complete {
                            continue;
                        }
                        signature.sort();
                        let already = run.join_fired.iter().any(|mark| {
                            mark.transition == *transition_index
                                && mark.to == target_id
                                && mark.signature == signature
                        });
                        if already {
                            continue;
                        }
                        join = Some(JoinMark {
                            transition: *transition_index,
                            to: target_id.clone(),
                            signature,
                        });
                    } else if let Some(when) = transition.get("when").filter(|when| !when.is_null())
                        && !guard_passes(when, &outputs) {
                            continue;
                        }
                    let Some(target) = run.position(&target_id) else {
                        continue;
                    };
                    let claim = |run: &mut FactoryRun, join: Option<JoinMark>| {
                        if let Some(mark) = join {
                            run.join_fired
                                .retain(|old| !(old.transition == mark.transition && old.to == mark.to));
                            run.join_fired.push(mark);
                        }
                    };
                    let (entries_used, max_entries) =
                        (run.states[target].entries_used, run.states[target].max_entries);
                    if entries_used >= max_entries {
                        claim(run, join);
                        let detail = format!(
                            "state {} is at max_entries {max_entries}; transition {} -> {} blocked",
                            py_str_repr(&target_id),
                            json_repr(&from_field),
                            py_str_repr(&target_id)
                        );
                        run.record(
                            kind::TRANSITION_BLOCKED,
                            EventAt {
                                detail: Some(&detail),
                                ..EventAt::none()
                            },
                            vec![("from", from_field.clone()), ("to", Value::from(target_id.clone()))],
                        );
                        continue;
                    }
                    if run.transitions_fired >= run.max_transitions && !run.max_transitions_reported {
                        run.max_transitions_reported = true;
                        run.states[position].entries[entry_index].consumed = false;
                        run.pending_evaluations.push_front(PendingEvaluation {
                            state_id: pending.state_id.clone(),
                            entry: entry_index,
                            resume_from: local_index,
                        });
                        run.state = RunState::Paused;
                        run.pause_reason = Some("max_transitions exceeded".to_string());
                        return Some(MilestoneCall {
                            kind: "max_transitions_exceeded",
                            detail: format!(
                                "max_transitions {} exceeded; no new entries; resume with await rlm.factory.resume('{}')",
                                run.max_transitions, run.run_id
                            ),
                            node: None,
                        });
                    }
                    claim(run, join);
                    run.transitions_fired += 1;
                    let mut fired = vec![("from", from_field.clone()), ("to", Value::from(target_id.clone()))];
                    if let Some(when) = transition.get("when").filter(|when| !when.is_null()) {
                        fired.push(("when", when.clone()));
                    }
                    let detail = format!("{} -> {}", json_repr(&from_field), py_str_repr(&target_id));
                    run.record(
                        kind::TRANSITION_FIRED,
                        EventAt {
                            detail: Some(&detail),
                            ..EventAt::none()
                        },
                        fired,
                    );
                    run.enter_state(target, Some(&pending.state_id));
                }
            }
            None
        });
        if let Some(announce) = pause {
            self.milestone(cell, announce).await;
        }
    }

    pub(super) async fn apply_settlement(
        &self,
        cell: &Arc<RunCell>,
        slot: Slot,
        result: &RlmChildResult,
    ) {
        enum Outcome {
            Ignore,
            Fail(String, bool),
            Done,
        }
        let now = self.clock.now();
        let outcome = cell.with(|run| {
            let budget_ms = run.states[slot.state].spec.get("budget_ms").and_then(Value::as_u64);
            let instance = run.slot_instance(slot);
            if instance.status != Status::Running {
                return Outcome::Ignore; // cancelled while the collect was in flight
            }
            instance.duration_ms = result.duration_ms;
            instance.tool_uses = result.tool_use_count.unwrap_or(0);
            let tool_uses = instance.tool_uses;
            let spawned_at = instance.spawned_at;
            run.settle_count += 1;
            run.tool_use_total += tool_uses;
            let child_reason = match result.status {
                "done" => None,
                "error" => Some(
                    result
                        .error
                        .clone()
                        .filter(|error| !error.is_empty())
                        .unwrap_or_else(|| "child settled with status 'error'".to_string()),
                ),
                "cancelled" => Some("child was cancelled".to_string()),
                other => Some(format!("child settled with unexpected status {}", py_str_repr(other))),
            };
            if let Some(reason) = child_reason {
                // The exit capture (upstream #3462's M4): whatever the exit
                // envelope carried is a PROVISIONAL answer, kept on the
                // instance so the state reads needs-verify instead of the
                // exit silently counting as settled work.
                let exit_answer = binding_lane(result);
                if exit_answer.is_some() {
                    let instance = run.slot_instance(slot);
                    instance.answer = exit_answer;
                    instance.provisional = true;
                }
                // Child failures retry (same prompt, attempts + 1) while
                // attempts remain; then the entry failure policy applies.
                return Outcome::Fail(reason, true);
            }
            if let (Some(budget_ms), Some(spawned_at)) = (budget_ms, spawned_at) {
                let elapsed_ms = (now - spawned_at) * 1000.0;
                if elapsed_ms > budget_ms as f64 {
                    return Outcome::Fail(
                        format!(
                            "state budget_ms {budget_ms} exceeded ({}ms from admission to settlement)",
                            elapsed_ms as i64
                        ),
                        false,
                    );
                }
            }
            let instance = run.slot_instance(slot);
            instance.status = Status::Done;
            // The settle's full answer is the binding lane; a real settle
            // supersedes any exit capture.
            instance.answer = binding_lane(result);
            instance.provisional = false;
            let duration = instance.duration_ms;
            let captured = instance
                .answer
                .as_deref()
                .map(|answer| char_prefix(answer, ANSWER_CAPTURE_CAP).to_string());
            run.record_at(
                kind::SETTLED,
                slot,
                None,
                vec![
                    ("status", Value::from("done")),
                    ("duration_ms", duration.map_or(Value::Null, Value::from)),
                ],
            );
            if let Some(answer) = captured {
                let at = run.slot_at(slot);
                let (node, entry, instance) = (at.node.map(str::to_string), at.entry, at.instance);
                run.event(
                    kind::ANSWER_CAPTURED,
                    EventAt {
                        node: node.as_deref(),
                        entry,
                        instance,
                        detail: None,
                    },
                    "arrived",
                    vec![("answer", Value::from(answer))],
                );
            }
            let entry = &mut run.states[slot.state].entries[slot.entry];
            if entry.status == Status::Running
                && !entry.instances.is_empty()
                && entry.instances.iter().all(|instance| instance.status == Status::Done)
            {
                entry.status = Status::Done;
                run.join_entry_answer(slot.state, slot.entry);
                run.capture_outputs(slot.state, slot.entry);
                let node = run.states[slot.state].state_id.clone();
                let index = run.states[slot.state].entries[slot.entry].index;
                for port in run.unbound_outputs(slot.state, slot.entry) {
                    let error = run.states[slot.state].entries[slot.entry]
                        .output_errors
                        .as_ref()
                        .and_then(|errors| errors.get(&port))
                        .and_then(Value::as_str)
                        .map_or_else(
                            || {
                                format!(
                                    "output {} captured no value from the upstream answer",
                                    py_str_repr(&port)
                                )
                            },
                            str::to_string,
                        );
                    let detail = format!("output {} did not bind", py_str_repr(&port));
                    run.record(
                        kind::OUTPUT_CAPTURE_FAILED,
                        EventAt {
                            node: Some(&node),
                            entry: Some(index),
                            instance: None,
                            detail: Some(&detail),
                        },
                        vec![("port", Value::from(port)), ("error", Value::from(error))],
                    );
                }
                run.queue_settle(slot.state, slot.entry);
            }
            Outcome::Done
        });
        match outcome {
            Outcome::Fail(reason, retry) => {
                self.apply_instance_failure(cell, slot, reason, retry).await;
            }
            Outcome::Ignore | Outcome::Done => {}
        }
    }

    pub(in crate::factory::executor) async fn apply_instance_failure(
        &self,
        cell: &Arc<RunCell>,
        slot: Slot,
        reason: String,
        retry: bool,
    ) {
        let retried = cell.with(|run| {
            let retries = run.states[slot.state].spec_u64("retries", NODE_RETRIES_DEFAULT as u64);
            let entry_running =
                run.states[slot.state].entries[slot.entry].status == Status::Running;
            let instance = run.slot_instance(slot);
            instance.status = Status::Error;
            instance.error = Some(reason.clone());
            let duration = instance.duration_ms;
            let attempt = instance.attempt;
            run.record_at(
                kind::SETTLED,
                slot,
                None,
                vec![
                    ("status", Value::from("error")),
                    ("error", Value::from(reason.clone())),
                    ("duration_ms", duration.map_or(Value::Null, Value::from)),
                ],
            );
            // A retry is queued only while the entry can re-admit it: a
            // sibling failing after its entry went terminal would sit
            // pending forever.
            if retry && u64::from(attempt) <= retries && entry_running {
                let instance = run.slot_instance(slot);
                instance.status = Status::Pending;
                instance.error = None;
                let detail = format!("attempt {attempt} failed; re-spawning (retries {retries})");
                run.record_at(kind::RETRY, slot, Some(&detail), Vec::new());
                return true;
            }
            false
        });
        if !retried {
            // The instance failed permanently, so the entry fails NOW (a
            // foreach entry does not wait for its remaining instances).
            self.apply_entry_failure_policy(cell, slot.state, slot.entry, &reason)
                .await;
        }
    }

    pub(super) async fn apply_entry_failure_policy(
        &self,
        cell: &Arc<RunCell>,
        position: usize,
        entry_index: usize,
        reason: &str,
    ) {
        let policy = cell.with(|run| {
            // The verify mark is oversight, not failure-policy bookkeeping:
            // a later foreach sibling can exit with a provisional answer
            // AFTER its entry went terminal, so the mark runs before the
            // terminal guard; it stays one-shot per entry.
            let marked = &run.states[position].entries[entry_index];
            if !marked.needs_verify
                && marked
                    .instances
                    .iter()
                    .any(|instance| instance.provisional && instance.answer.is_some())
            {
                run.states[position].entries[entry_index].needs_verify = true;
                let node = run.states[position].state_id.clone();
                let index = run.states[position].entries[entry_index].index;
                run.record(
                    kind::NEEDS_VERIFY,
                    EventAt {
                        node: Some(&node),
                        entry: Some(index),
                        instance: None,
                        detail: Some(
                            "child exit captured a provisional answer - verify the remote state",
                        ),
                    },
                    Vec::new(),
                );
            }
            let state = &run.states[position];
            if state.entries[entry_index].status.terminal() {
                return None; // the policy already ran for this entry
            }
            let policy = state.failure_policy().to_string();
            let node = state.state_id.clone();
            let state = &mut run.states[position];
            state.error = Some(reason.to_string());
            let entry = &mut state.entries[entry_index];
            entry.status = Status::Error;
            entry.error = Some(reason.to_string());
            let index = entry.index;
            run.last_error = Some(format!("state {} failed: {reason}", py_str_repr(&node)));
            let detail = format!("failure_policy {policy}");
            run.record(
                kind::NODE_ERROR,
                EventAt {
                    node: Some(&node),
                    entry: Some(index),
                    instance: None,
                    detail: Some(&detail),
                },
                vec![("error", Value::from(reason))],
            );
            // The entry is terminal: its prepared-but-never-admitted
            // instances can never run now.
            let pending: Vec<usize> = run.states[position].entries[entry_index]
                .instances
                .iter()
                .enumerate()
                .filter(|(_, instance)| instance.status == Status::Pending)
                .map(|(instance, _)| instance)
                .collect();
            for instance in pending {
                let slot = Slot {
                    state: position,
                    entry: entry_index,
                    instance,
                };
                run.slot_instance(slot).status = Status::Cancelled;
                run.record_at(
                    kind::CANCELLED,
                    slot,
                    Some("entry failed before admission"),
                    Vec::new(),
                );
            }
            // The failed entry settles too: guard-less transitions (the
            // compiled dag's depends_on edges) fire from error settles.
            run.queue_settle(position, entry_index);
            if run.state != RunState::Running {
                return None; // stop() (or another transition) owns the run
            }
            Some((policy, node))
        });
        let Some((policy, node)) = policy else {
            return;
        };
        match policy.as_str() {
            "fail_fast" => {
                self.halt_nonterminal(cell, "run failed (fail_fast)").await;
                let announce = cell.with(|run| {
                    if run.state != RunState::Running {
                        return None; // stop() landed during the cancellations
                    }
                    let cancelled = run
                        .instances()
                        .filter(|(_, _, instance)| instance.status == Status::Cancelled)
                        .count();
                    run.state = RunState::Failed;
                    run.touch();
                    Some(MilestoneCall {
                        kind: "failed",
                        detail: format!("state {node} failed: {reason}; cancelled {cancelled} in-flight child(ren)"),
                        node: Some(node.clone()),
                    })
                });
                if let Some(announce) = announce {
                    self.milestone(cell, announce).await;
                }
            }
            "continue" => {}
            _ => {
                let announce = cell.with(|run| {
                    run.state = RunState::Paused;
                    run.pause_reason = Some(reason.to_string());
                    run.touch();
                    MilestoneCall {
                        kind: "paused",
                        detail: format!(
                            "state {node} failed: {reason}; resume with await rlm.factory.resume('{}')",
                            run.run_id
                        ),
                        node: Some(node.clone()),
                    }
                });
                self.milestone(cell, announce).await;
            }
        }
    }

    /// Delete every running child and cancel every non-terminal entry;
    /// never-entered states are marked cancelled. A state participates when
    /// ANY entry is non-terminal (a re-entered state can keep an earlier
    /// entry in flight).
    pub(super) async fn halt_nonterminal(&self, cell: &Arc<RunCell>, reason: &str) -> Vec<String> {
        let stopped: Vec<String> = cell.with(|run| {
            run.states
                .iter()
                .filter(|state| {
                    state.entries.iter().any(|entry| entry.status.in_flight())
                        || (state.entries.is_empty() && state.status() == Status::Pending)
                })
                .map(|state| state.state_id.clone())
                .collect()
        });
        self.cancel_running(cell).await;
        cell.with(|run| {
            for state_id in &stopped {
                let Some(position) = run.position(state_id) else {
                    continue;
                };
                let state = &run.states[position];
                if !(state.entries.iter().any(|entry| entry.status.in_flight())
                    || state.entries.is_empty())
                {
                    continue;
                }
                run.states[position].cancelled = true;
                for entry_index in 0..run.states[position].entries.len() {
                    let entry = &mut run.states[position].entries[entry_index];
                    if !entry.status.in_flight() {
                        continue;
                    }
                    entry.status = Status::Cancelled;
                    let index = entry.index;
                    run.record(
                        kind::NODE_CANCELLED,
                        EventAt {
                            node: Some(state_id),
                            entry: Some(index),
                            instance: None,
                            detail: Some(reason),
                        },
                        Vec::new(),
                    );
                    for instance in 0..run.states[position].entries[entry_index].instances.len() {
                        let slot = Slot {
                            state: position,
                            entry: entry_index,
                            instance,
                        };
                        if run.slot_instance(slot).status == Status::Pending {
                            run.slot_instance(slot).status = Status::Cancelled;
                            run.record_at(
                                kind::CANCELLED,
                                slot,
                                Some("cancelled before admission"),
                                Vec::new(),
                            );
                        }
                    }
                }
            }
        });
        stopped
    }
}
