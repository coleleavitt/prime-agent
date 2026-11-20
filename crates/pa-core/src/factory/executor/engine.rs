//! The state machine itself: entries, transitions, binding, admission,
//! settlement, failure policies, completion, and the control loop.
//!
//! Concurrency model: every seam call (spawn, collect, delete, notice,
//! sleep) is an await point at which other callers (`stop()`, `resume()`,
//! the activity lane) may mutate the run, exactly like the original
//! single-threaded asyncio executor. The run lock is held only between
//! awaits ([`RunCell::with`]), and every continuation re-checks the run's
//! state and loop generation before acting on what it saw.

use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::{Map, Value};

use super::binding::{
    ANSWER_BINDING_CAP,
    char_prefix,
    parse_json_output,
    py_json_dumps,
    render_prompt,
    text_of,
};
use super::model::{
    EventAt,
    FactoryRun,
    NodeInstance,
    PendingEvaluation,
    RunState,
    StateEntry,
    Status,
    kind,
};
use super::ports::FactoryNotice;
use super::{Inner, RunCell};
use crate::factory::pyvalue::py_str_repr;
use crate::session_engine::rlm_host::RlmChildResult;

mod admission;
mod settlement;

/// Spawn admissions per instance before a persistent rate limit fails it.
pub const BACKOFF_MAX_ATTEMPTS: u32 = 5;
pub const BACKOFF_BASE_SECONDS: f64 = 1.0;
pub const BACKOFF_CAP_SECONDS: f64 = 60.0;
/// How long each control-loop collect waits for unsettled children.
pub const POLL_TIMEOUT_MS: u64 = 2000;

/// One instance's address: state position, entry index, instance position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Slot {
    pub state: usize,
    pub entry: usize,
    pub instance: usize,
}

/// What one admission attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    Admitted,
    Deferred,
    Failed,
    Stopped,
}

/// The control loop's failure: the Python executor reported a crashed
/// loop as `"<ExceptionType>: <message>"`; host failures were
/// `RuntimeError`s.
#[derive(Debug)]
struct LoopError(String);

/// `{delay:g}` for the backoff detail (whole seconds print bare).
fn seconds_text(seconds: f64) -> String {
    if seconds.fract() == 0.0 && seconds.abs() < 1e15 {
        format!("{}", seconds as i64)
    } else {
        format!("{seconds}")
    }
}

impl FactoryRun {
    pub(super) fn slot_instance(&mut self, slot: Slot) -> &mut NodeInstance {
        &mut self.states[slot.state].entries[slot.entry].instances[slot.instance]
    }

    pub(super) fn slot_at(&self, slot: Slot) -> EventAt<'_> {
        let state = &self.states[slot.state];
        EventAt {
            node: Some(&state.state_id),
            entry: Some(state.entries[slot.entry].index),
            instance: Some(state.entries[slot.entry].instances[slot.instance].index),
            detail: None,
        }
    }

    /// Record one event addressed at an instance slot.
    pub(super) fn record_at(
        &mut self,
        event_kind: &str,
        slot: Slot,
        detail: Option<&str>,
        extra: Vec<(&str, Value)>,
    ) {
        let state = &self.states[slot.state];
        let node = state.state_id.clone();
        let entry = state.entries[slot.entry].index;
        let instance = state.entries[slot.entry].instances[slot.instance].index;
        self.record(
            event_kind,
            EventAt {
                node: Some(&node),
                entry: Some(entry),
                instance: Some(instance),
                detail,
            },
            extra,
        );
    }

    /// Create one new entry of a state (bounded by `max_entries` upstream).
    pub(super) fn enter_state(&mut self, position: usize, from_state: Option<&str>) {
        let state = &mut self.states[position];
        let index = state.entries.len() as u64;
        state.entries.push(StateEntry::new(index));
        state.entries_used += 1;
        let node = state.state_id.clone();
        let detail = from_state.map_or_else(
            || "entry state".to_string(),
            |from| format!("entered from {from}"),
        );
        self.record(
            kind::STATE_ENTRY,
            EventAt {
                node: Some(&node),
                entry: Some(index),
                instance: None,
                detail: Some(&detail),
            },
            Vec::new(),
        );
    }

    pub(super) fn queue_settle(&mut self, position: usize, entry: usize) {
        let state = &mut self.states[position];
        state.entries[entry].is_settle = true;
        let state_id = state.state_id.clone();
        self.pending_evaluations.push_back(PendingEvaluation {
            state_id,
            entry,
            resume_from: 0,
        });
    }

    /// Quiescence: no unevaluated settle, no entry in flight, and no
    /// instance queued or awaiting settlement — except that an admitted
    /// resident instance (alive until `stop()`) never blocks completion,
    /// while a resident's still-queued instance does.
    pub(super) fn run_complete(&self) -> bool {
        if !self.pending_evaluations.is_empty() {
            return false;
        }
        for state in &self.states {
            let resident = state.resident();
            for entry in &state.entries {
                if entry.status.in_flight() && !(resident && entry.status == Status::Running) {
                    return false;
                }
                for instance in &entry.instances {
                    if instance.status == Status::Pending {
                        return false;
                    }
                    if instance.status == Status::Running
                        && !(resident && entry.status == Status::Running)
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn run_budget_exceeded(&self, now: f64) -> bool {
        match self.run_budget_ms {
            Some(budget) if !self.budget_reported => {
                (now - self.started_at) * 1000.0 > budget as f64
            }
            _ => false,
        }
    }

    fn children_budget_exceeded(&self) -> bool {
        !self.max_children_reported && self.spawn_count >= self.max_children
    }

    fn loop_alive(&self, generation: u64) -> bool {
        self.state == RunState::Running && self.loop_generation == generation
    }

    fn backoff_active(&self, now: f64) -> bool {
        self.admission_backoff_until
            .is_some_and(|until| now < until)
    }

    /// The first pending instance of a RUNNING entry: a terminal entry's
    /// queued siblings are never admitted.
    fn next_pending_instance(&self) -> Option<Slot> {
        for (state_position, state) in self.states.iter().enumerate() {
            for (entry_position, entry) in state.entries.iter().enumerate() {
                if entry.status != Status::Running {
                    continue;
                }
                if let Some(instance) = entry
                    .instances
                    .iter()
                    .position(|instance| instance.status == Status::Pending)
                {
                    return Some(Slot {
                        state: state_position,
                        entry: entry_position,
                        instance,
                    });
                }
            }
        }
        None
    }

    /// Every `max_parallel` slot is held by a never-settling resident
    /// instance while instances wait behind the cap.
    fn resident_cap_starved(&self) -> bool {
        let running: Vec<bool> = self
            .instances()
            .filter(|(_, _, instance)| instance.status == Status::Running)
            .map(|(state, _, _)| state.resident())
            .collect();
        if (running.len() as u64) < self.max_parallel || !self.has_pending_instance() {
            return false;
        }
        running.iter().all(|resident| *resident)
    }

    /// Bind inputs, expand foreach, and render one prompt per instance:
    /// `Ok(Some(instances))`, `Ok(None)` while an input source has not
    /// settled yet (the entry stays pending), or `Err(reason)` on a binding
    /// failure (never retried: it would recur on every re-render).
    fn prepare_entry(&mut self, position: usize) -> Result<Option<Vec<NodeInstance>>, String> {
        let spec = self.states[position].spec.clone();
        let foreach = spec.get("foreach").filter(|foreach| !foreach.is_null());
        let over = foreach
            .and_then(|foreach| foreach.get("over"))
            .and_then(Value::as_str);
        let mut values: Vec<(String, String)> = Vec::new();
        // The raw bound values a python state receives (rendered values
        // are the prompt form).
        let mut bound = Map::new();
        let mut items: Option<Vec<Value>> = None;
        let inputs = spec
            .get("inputs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for input in &inputs {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let port_type = input
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let source = input
                .get("from")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (src_id, src_output) = source.split_once('.').unwrap_or((source, ""));
            let latest = self
                .position(src_id)
                .and_then(|src| self.states[src].latest_settle());
            let mut value: Option<Value> = None;
            let mut failure: Option<String> = None;
            if let Some(latest) = latest {
                if latest.status == Status::Error {
                    failure = Some(format!(
                        "input {} from state {} is unavailable (latest settle status 'error')",
                        py_str_repr(name),
                        py_str_repr(src_id)
                    ));
                } else {
                    let errors = latest.output_errors.as_ref();
                    let outputs = latest.outputs.as_ref();
                    if let Some(error) = errors.and_then(|errors| errors.get(src_output)) {
                        failure = Some(format!(
                            "input {}: {}",
                            py_str_repr(name),
                            error.as_str().unwrap_or_default()
                        ));
                    } else if let Some(captured) =
                        outputs.and_then(|outputs| outputs.get(src_output))
                    {
                        value = Some(captured.clone());
                    } else {
                        failure = Some(format!(
                            "input {} from state {} has no captured output {}",
                            py_str_repr(name),
                            py_str_repr(src_id),
                            py_str_repr(src_output)
                        ));
                    }
                }
            }
            let Some(value) = value.filter(|_| latest.is_some() && failure.is_none()) else {
                let optional = input.get("optional").is_some_and(json_truthy);
                // An optional input over a DIFFERENT state with a live entry
                // waits for that source's settle: a sentinel here would spawn
                // the dependent beside its running upstream (upstream #3462's
                // M3). The self-input loop form and a source with no live
                // entry keep the sentinel.
                if optional && latest.is_none() && src_id != self.states[position].state_id {
                    let source_live = self.position(src_id).is_some_and(|src| {
                        self.states[src]
                            .entries
                            .iter()
                            .any(|entry| entry.status.in_flight())
                    });
                    if source_live {
                        return Ok(None);
                    }
                }
                if optional {
                    // Optional inputs bind a null sentinel whenever their
                    // source offers no value; an optional foreach.over
                    // expands to zero items instead.
                    if over == Some(name) {
                        items = Some(Vec::new());
                        continue;
                    }
                    let sentinel = if port_type == "json" { "null" } else { "None" };
                    values.push((name.to_string(), sentinel.to_string()));
                    bound.insert(name.to_string(), Value::Null);
                    continue;
                }
                if latest.is_none() {
                    return Ok(None);
                }
                return Err(failure.unwrap_or_default());
            };
            if port_type == "text" {
                let text = text_of(&value);
                bound.insert(name.to_string(), Value::from(text.clone()));
                values.push((name.to_string(), text));
                continue;
            }
            if over == Some(name) {
                let Value::Array(list) = value else {
                    return Err(format!(
                        "foreach.over input {} is not a JSON list",
                        py_str_repr(name)
                    ));
                };
                items = Some(list);
                continue;
            }
            values.push((name.to_string(), py_json_dumps(&value)));
            bound.insert(name.to_string(), value);
        }
        let python = self.runs_python(position);
        let state = &mut self.states[position];
        if python {
            // One call carrying the raw bound values; re-runs reuse them.
            let mut instance = NodeInstance::new(state.instance_counter, String::new());
            instance.inputs = Some(bound);
            state.instance_counter += 1;
            return Ok(Some(vec![instance]));
        }
        let template = state.prompt_template.clone().unwrap_or_default();
        let Some(foreach) = foreach else {
            let instance =
                NodeInstance::new(state.instance_counter, render_prompt(&template, &values));
            state.instance_counter += 1;
            return Ok(Some(vec![instance]));
        };
        let Some(items) = items else {
            return Err("foreach entry did not resolve its over input".to_string());
        };
        let max = foreach.get("max").and_then(Value::as_u64).unwrap_or(0) as usize;
        let over = over.unwrap_or_default().to_string();
        let mut instances = Vec::new();
        for item in items.iter().take(max) {
            let mut bound = values.clone();
            let item_text = text_of(item);
            match bound.iter_mut().find(|(name, _)| *name == over) {
                Some(existing) => existing.1 = item_text,
                None => bound.push((over.clone(), item_text)),
            }
            let index = state.instance_counter + instances.len() as u64;
            instances.push(NodeInstance::new(index, render_prompt(&template, &bound)));
        }
        state.instance_counter += instances.len() as u64;
        Ok(Some(instances))
    }

    /// Capture the state's declared output ports from the entry's answer:
    /// text ports keep the captured string; json ports parse, with the
    /// parse error recorded on the settle.
    fn capture_outputs(&mut self, position: usize, entry: usize) {
        let spec_outputs = self.states[position]
            .spec
            .get("outputs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let target = &mut self.states[position].entries[entry];
        let truncated_at = target
            .answer
            .as_deref()
            .map(|answer| answer.chars().count())
            .filter(|chars| *chars >= ANSWER_BINDING_CAP);
        let mut outputs = Map::new();
        let mut errors = Map::new();
        for out in &spec_outputs {
            let name = out.get("name").and_then(Value::as_str).unwrap_or_default();
            let port_type = out.get("type").and_then(Value::as_str).unwrap_or_default();
            let Some(answer) = target.answer.as_deref() else {
                continue;
            };
            if port_type == "text" {
                outputs.insert(name.to_string(), Value::from(answer));
                continue;
            }
            match parse_json_output(answer, name) {
                Ok(parsed) => {
                    outputs.insert(name.to_string(), parsed);
                }
                Err(mut error) => {
                    // A capture cut at the binding cap reads as a size
                    // problem, not a missing output.
                    if let Some(chars) = truncated_at {
                        let _ = write!(
                            error,
                            "; the captured answer is truncated at {chars} characters - keep the fenced JSON block compact"
                        );
                    }
                    errors.insert(name.to_string(), Value::from(error));
                }
            }
        }
        target.outputs = Some(outputs);
        target.output_errors = Some(errors);
    }

    /// The declared output ports the entry's capture bound no value for
    /// (presence, never the value: a port that parsed as JSON null bound).
    fn unbound_outputs(&self, position: usize, entry: usize) -> Vec<String> {
        let target = &self.states[position].entries[entry];
        self.states[position]
            .spec
            .get("outputs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|out| out.get("name").and_then(Value::as_str))
            .filter(|name| {
                !target
                    .outputs
                    .as_ref()
                    .is_some_and(|outputs| outputs.contains_key(*name))
            })
            .map(str::to_string)
            .collect()
    }

    /// Join the entry's done instances' captured answers.
    fn join_entry_answer(&mut self, position: usize, entry: usize) {
        let target = &mut self.states[position].entries[entry];
        let answers: Vec<&str> = target
            .instances
            .iter()
            .filter(|instance| instance.status == Status::Done)
            .filter_map(|instance| instance.answer.as_deref())
            .collect();
        target.answer = (!answers.is_empty()).then(|| answers.join("\n\n"));
    }
}

/// Python truthiness of a JSON value.
fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// A milestone queued inside a run lock, delivered after it is released.
pub(super) struct MilestoneCall {
    pub(super) kind: &'static str,
    pub(super) detail: String,
    pub(super) node: Option<String>,
}

/// `(state id, captured answer)` of every final state (no outgoing
/// transition) whose latest settle captured one, in declared order.
fn final_answers(run: &FactoryRun) -> Vec<(String, String)> {
    run.states
        .iter()
        .filter(|state| !run.transitions_from.contains_key(&state.state_id))
        .filter_map(|state| {
            let answer = state.latest_settle()?.answer.as_ref()?;
            Some((state.state_id.clone(), answer.clone()))
        })
        .collect()
}

impl Inner {
    /// Record a run milestone and inject one quiet notice (one per kind).
    /// Every milestone lands in the ledger, repeats included; only the
    /// parent-visible notice is deduped per kind.
    async fn milestone(&self, cell: &Arc<RunCell>, announce: MilestoneCall) {
        self.milestone_once(cell, announce, None).await;
    }

    /// [`Self::milestone`] with an explicit dedupe key (`None`: the kind).
    /// An interruption keys on its own ledger event, so each host restart
    /// that interrupts the run notifies once.
    pub(super) async fn milestone_once(
        &self,
        cell: &Arc<RunCell>,
        announce: MilestoneCall,
        dedupe: Option<String>,
    ) {
        let notice = cell.with(|run| {
            let seq = run.record(
                kind::MILESTONE,
                EventAt {
                    node: announce.node.as_deref(),
                    entry: None,
                    instance: None,
                    detail: Some(&announce.detail),
                },
                vec![("milestone", Value::from(announce.kind))],
            );
            let key = dedupe.unwrap_or_else(|| announce.kind.to_string());
            if !run.milestones.insert(key) {
                return None;
            }
            let answers = if announce.kind == "finished" {
                final_answers(run)
            } else {
                Vec::new()
            };
            Some((
                seq,
                FactoryNotice {
                    run_id: run.run_id.clone(),
                    kind: announce.kind.to_string(),
                    detail: announce.detail.clone(),
                    node: announce.node.clone(),
                    label: run.name.clone().unwrap_or_else(|| run.spec_id.clone()),
                    run_state: run.state.as_str().to_string(),
                    answers,
                },
            ))
        });
        let Some((seq, notice)) = notice else {
            return;
        };
        if self.notices.notify(notice).await.is_ok() {
            cell.with(|run| {
                if let Some(event) = run.events.get_mut(seq as usize - 1) {
                    event["stage"] = Value::from("shown");
                }
                run.touch();
            });
        }
    }

    /// Register a run, enter its entry states, and start the control loop.
    /// Nonblocking: admission enters every entry state up to `max_parallel`
    /// and returns; a background task continues the run.
    pub(super) async fn launch_run(self: &Arc<Self>, cell: &Arc<RunCell>) -> Value {
        let generation = cell.with(|run| {
            let detail = format!(
                "{} states, max_parallel {}",
                run.states.len(),
                run.max_parallel
            );
            run.record(
                kind::RUN_STARTED,
                EventAt {
                    detail: Some(&detail),
                    ..EventAt::none()
                },
                Vec::new(),
            );
            for position in 0..run.states.len() {
                if run.states[position]
                    .spec
                    .get("entry")
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    run.enter_state(position, None);
                }
            }
            run.loop_generation
        });
        let started = self
            .spawn_ready(cell, generation, /*allow_backoff*/ false)
            .await;
        if cell.with(|run| run.run_complete()) {
            self.finalize(cell).await;
        } else if cell.with(|run| run.state == RunState::Running) {
            // A budget pause during the initial admission leaves the run
            // paused with no loop: resuming is the operator's decision.
            self.start_loop(cell);
        }
        cell.with(|run| {
            let mut result = Map::new();
            result.insert("run_id".into(), Value::from(run.run_id.clone()));
            result.insert("spec_id".into(), Value::from(run.spec_id.clone()));
            result.insert(
                "name".into(),
                run.name.clone().map_or(Value::Null, Value::from),
            );
            result.insert("nodes".into(), Value::from(run.states.len()));
            result.insert("max_parallel".into(), Value::from(run.max_parallel));
            result.insert("started".into(), Value::from(started));
            result.insert("pending".into(), Value::from(run.pending_state_ids()));
            Value::Object(result)
        })
    }

    /// Cancel every running child and mark the run stopped. The
    /// transitional `stopping` state is set before the first await, so the
    /// control loop cannot admit or finalize meanwhile; idempotent.
    /// `announce` (a stop the model did not issue: the client's lane)
    /// notifies the session once, as `cancelled`.
    pub(super) async fn stop(&self, cell: &Arc<RunCell>, announce: bool) -> Value {
        let already = cell.with(|run| {
            if matches!(run.state, RunState::Stopping | RunState::Stopped) {
                return Some(serde_json::json!({
                    "run_id": run.run_id,
                    "state": run.state.as_str(),
                    "cancelled": [],
                }));
            }
            run.state = RunState::Stopping;
            run.touch();
            None
        });
        if let Some(result) = already {
            return result;
        }
        let stopped = self.halt_nonterminal(cell, "run stopped").await;
        let (result, detail) = cell.with(|run| {
            run.state = RunState::Stopped;
            let detail = format!("stopped; {} state(s) cancelled", stopped.len());
            run.record(
                kind::RUN_STOPPED,
                EventAt {
                    detail: Some(&detail),
                    ..EventAt::none()
                },
                Vec::new(),
            );
            (
                serde_json::json!({ "run_id": run.run_id, "state": "stopped", "cancelled": stopped }),
                detail,
            )
        });
        if announce {
            self.milestone(
                cell,
                MilestoneCall {
                    kind: super::notice::CANCELLED_MILESTONE,
                    detail: format!("{detail} by the user"),
                    node: None,
                },
            )
            .await;
        }
        result
    }

    /// Resume a paused run (escalate, budget, `max_transitions`,
    /// `max_children`, or a host-restart interruption).
    pub(super) async fn resume(self: &Arc<Self>, cell: &Arc<RunCell>) -> Result<Value, String> {
        let (generation, lost) = cell.with(|run| {
            if run.state != RunState::Paused {
                return Err(format!(
                    "factory run {} is {}, not paused",
                    py_str_repr(&run.run_id),
                    py_str_repr(run.state.as_str())
                ));
            }
            // Bump the generation FIRST: a winding-down pause-path loop
            // must never continue as a second concurrent control loop.
            run.loop_generation += 1;
            run.state = RunState::Running;
            run.pause_reason = None;
            run.touch();
            run.record(
                kind::RESUMED,
                EventAt {
                    detail: Some("resumed by caller"),
                    ..EventAt::none()
                },
                Vec::new(),
            );
            let mut lost = Vec::new();
            for state in &mut run.states {
                for entry in &mut state.entries {
                    for instance in &mut entry.instances {
                        if let Some(child) = instance.interrupted_child.take() {
                            lost.push(child);
                        }
                        // The user resumed past an unknown admission: the
                        // instance is admitted afresh under a new id.
                        if std::mem::take(&mut instance.admission_unknown) {
                            instance.pending_child = None;
                        }
                    }
                }
            }
            Ok((run.loop_generation, lost))
        })?;
        // A host restart lost these children mid-flight: retire them
        // best-effort before their instances re-admit.
        for child in lost {
            let _ = self.children.delete(child).await;
        }
        // Settles first: a paused run may still carry transitions to fire.
        self.evaluate_settles(cell).await;
        let started = self
            .spawn_ready(cell, generation, /*allow_backoff*/ false)
            .await;
        if cell.with(|run| run.run_complete()) {
            self.finalize(cell).await;
        } else if cell.with(|run| run.state == RunState::Running) {
            self.start_loop(cell);
        }
        Ok(cell.with(|run| {
            serde_json::json!({
                "run_id": run.run_id,
                "state": run.state.as_str(),
                "started": started,
                "pending": run.pending_state_ids(),
            })
        }))
    }

    /// Kill every running python call, then delete every running child,
    /// claiming each instance before its delete so a concurrent pass never
    /// deletes one child twice.
    async fn cancel_running(&self, cell: &Arc<RunCell>) {
        self.cancel_python(cell).await;
        loop {
            let claimed = cell.with(|run| {
                for (state_position, state) in run.states.iter().enumerate() {
                    for (entry_position, entry) in state.entries.iter().enumerate() {
                        for (instance_position, instance) in entry.instances.iter().enumerate() {
                            if instance.status == Status::Running
                                && let Some(child) = instance.child_id.clone()
                            {
                                let slot = Slot {
                                    state: state_position,
                                    entry: entry_position,
                                    instance: instance_position,
                                };
                                return Some((slot, child));
                            }
                        }
                    }
                }
                None
            });
            let Some((slot, child_id)) = claimed else {
                return;
            };
            cell.with(|run| {
                run.slot_instance(slot).status = Status::Cancelled;
                run.touch();
            });
            let deleted = self.children.delete(child_id.clone()).await;
            cell.with(|run| record_cancellation(run, slot, &child_id, deleted.err()));
        }
    }

    async fn finalize(&self, cell: &Arc<RunCell>) {
        let announce = cell.with(|run| {
            if run.state != RunState::Running {
                return None; // stop() or a failure policy owns the final state
            }
            let errors: Vec<String> = run
                .states
                .iter()
                .filter(|state| state.entries.iter().any(|entry| entry.status == Status::Error))
                .map(|state| state.state_id.clone())
                .collect();
            run.touch();
            if !errors.is_empty() {
                run.state = RunState::Failed;
                return Some(MilestoneCall {
                    kind: "failed",
                    detail: format!("completed with state error(s): {}", errors.join(", ")),
                    node: None,
                });
            }
            run.state = RunState::Done;
            let residents = run
                .states
                .iter()
                .filter(|state| {
                    state.resident() && state.entries.iter().any(|entry| entry.status == Status::Running)
                })
                .count();
            let mut detail = format!(
                "run complete: {} state(s), {} transition(s) fired",
                run.states.len(),
                run.transitions_fired
            );
            if residents > 0 {
                let _ = write!(
                    detail,
                    "; {residents} resident state(s) still running (stop with await rlm.factory.stop('{}'))",
                    run.run_id
                );
            }
            Some(MilestoneCall {
                kind: "finished",
                detail,
                node: None,
            })
        });
        if let Some(announce) = announce {
            self.milestone(cell, announce).await;
        }
    }

    /// Start the control loop for the run's current generation.
    pub(super) fn start_loop(self: &Arc<Self>, cell: &Arc<RunCell>) {
        let generation = cell.with(|run| run.loop_generation);
        let inner = Arc::clone(self);
        let task_cell = Arc::clone(cell);
        let handle = tokio::spawn(async move {
            inner.control_loop(&task_cell, generation).await;
        });
        cell.set_task(handle);
    }

    async fn control_loop(&self, cell: &Arc<RunCell>, generation: u64) {
        if let Err(LoopError(error)) = self.loop_body(cell, generation).await {
            // A dead bridge or host failure must not wedge the run
            // silently; a concurrent stop() keeps the final state.
            let announce = cell.with(|run| {
                run.record(
                    kind::EXECUTOR_ERROR,
                    EventAt::none(),
                    vec![("error", Value::from(format!("RuntimeError: {error}")))],
                );
                if run.state != RunState::Running {
                    return None;
                }
                run.state = RunState::Failed;
                Some(MilestoneCall {
                    kind: "failed",
                    detail: format!("executor error: {error}"),
                    node: None,
                })
            });
            if let Some(announce) = announce {
                // Children stay supervisor-owned; the python calls have no
                // owner or deadline enforcer once this loop exits.
                self.cancel_python(cell).await;
                self.milestone(cell, announce).await;
            }
        }
    }

    /// Fail the run from a stall the loop can never leave.
    async fn fail_stalled(&self, cell: &Arc<RunCell>, reason: String) {
        cell.with(|run| {
            run.record(
                kind::EXECUTOR_ERROR,
                EventAt::none(),
                vec![("error", Value::from(reason.clone()))],
            );
            run.state = RunState::Failed;
        });
        self.milestone(
            cell,
            MilestoneCall {
                kind: "failed",
                detail: reason,
                node: None,
            },
        )
        .await;
    }

    async fn loop_body(&self, cell: &Arc<RunCell>, generation: u64) -> Result<(), LoopError> {
        // The generation re-checks after every await are the resume-race
        // fix: a resume() landing while this task is suspended bumps the
        // generation, so this task exits at its next check.
        while cell.with(|run| run.loop_alive(generation)) {
            let in_flight: Vec<(Slot, String, bool)> = cell.with(|run| {
                let mut slots = Vec::new();
                for (state_position, state) in run.states.iter().enumerate() {
                    for (entry_position, entry) in state.entries.iter().enumerate() {
                        for (instance_position, instance) in entry.instances.iter().enumerate() {
                            if instance.status == Status::Running
                                && let Some(child) = &instance.child_id
                            {
                                slots.push((
                                    Slot {
                                        state: state_position,
                                        entry: entry_position,
                                        instance: instance_position,
                                    },
                                    child.clone(),
                                    state.resident(),
                                ));
                            }
                        }
                    }
                }
                slots
            });
            let python_calls = cell.with(|run| run.python_slots());
            if !in_flight.is_empty() {
                let targets = in_flight
                    .iter()
                    .map(|(_, child, _)| child.clone())
                    .collect();
                // A child poll must not postpone a python call's deadline.
                let nearest = python_calls
                    .iter()
                    .map(|(_, deadline)| *deadline)
                    .fold(f64::INFINITY, f64::min);
                let until_deadline_ms = ((nearest - self.clock.now()) * 1000.0).ceil().max(0.0);
                let timeout_ms = if until_deadline_ms < POLL_TIMEOUT_MS as f64 {
                    until_deadline_ms as u64
                } else {
                    POLL_TIMEOUT_MS
                };
                let results = self
                    .children
                    .collect(targets, timeout_ms)
                    .await
                    .map_err(LoopError)?;
                for (slot, child, _) in &in_flight {
                    // A GENERATION bump mid-batch drops this collect's
                    // results (the resumed loop re-collects); a pause or
                    // stop this batch triggered does not.
                    if cell.with(|run| run.loop_generation != generation) {
                        return Ok(());
                    }
                    if let Some(result) = results
                        .iter()
                        .find(|result| result.settled && result.rlm_child_id == *child)
                    {
                        self.apply_settlement(cell, *slot, result).await;
                    }
                }
            } else if !python_calls.is_empty() {
                self.wait_python(cell, &python_calls).await;
            }
            for (slot, deadline) in &python_calls {
                if cell.with(|run| run.loop_generation != generation) {
                    return Ok(());
                }
                // stop() or fail_fast may have claimed the call meanwhile;
                // the settle re-checks under the run lock.
                if cell.python.finished(*slot) || self.clock.now() >= *deadline {
                    self.apply_python_exit(cell, *slot).await;
                }
            }
            // stop() (or a policy transition) can land during the collect;
            // a stopped run must never finalize as done.
            if !cell.with(|run| run.loop_alive(generation)) {
                return Ok(());
            }
            self.evaluate_settles(cell).await;
            if !cell.with(|run| run.loop_alive(generation)) {
                return Ok(());
            }
            if cell.with(|run| run.run_complete()) {
                self.finalize(cell).await;
                return Ok(());
            }
            let now = self.clock.now();
            if cell.with(|run| run.run_budget_exceeded(now)) {
                self.pause_for_budget(cell).await;
                return Ok(());
            }
            let started = self
                .spawn_ready(cell, generation, /*allow_backoff*/ true)
                .await;
            if !cell.with(|run| run.loop_alive(generation)) {
                return Ok(());
            }
            let now = self.clock.now();
            let backoff = cell.with(|run| {
                run.admission_backoff_until
                    .filter(|until| now < *until)
                    .map(|until| until - now)
            });
            if let Some(remaining) = backoff {
                // Wait the deadline out in bounded slices, so children that
                // settle meanwhile are collected on the next iteration.
                self.clock
                    .sleep(remaining.min(POLL_TIMEOUT_MS as f64 / 1000.0))
                    .await;
                continue;
            }
            let (cap_starved, max_parallel) = cell.with(|run| {
                (
                    run.pending_evaluations.is_empty() && run.resident_cap_starved(),
                    run.max_parallel,
                )
            });
            if cap_starved {
                let reason = format!(
                    "control loop stalled: resident instances hold every max_parallel {max_parallel} slot; queued instances can never be admitted"
                );
                self.fail_stalled(cell, reason).await;
                return Ok(());
            }
            let resident_only = in_flight.iter().all(|(_, _, resident)| *resident);
            let stall = cell.with(|run| {
                if (in_flight.is_empty() || resident_only)
                    && python_calls.is_empty()
                    && started.is_empty()
                    && !run.has_pending_instance()
                    && run.pending_evaluations.is_empty()
                {
                    let stuck: Vec<String> = run
                        .states
                        .iter()
                        .flat_map(|state| {
                            state
                                .entries
                                .iter()
                                .filter(|entry| entry.status == Status::Pending && entry.instances.is_empty())
                                .map(move |_| py_str_repr(&state.state_id))
                        })
                        .collect();
                    return Some(if stuck.is_empty() {
                        "control loop stalled: no in-flight or pending work".to_string()
                    } else {
                        format!(
                            "control loop stalled: pending entry of state {} is waiting for an input source that never settled",
                            stuck.join(", ")
                        )
                    });
                }
                None
            });
            if let Some(reason) = stall {
                self.fail_stalled(cell, reason).await;
                return Ok(());
            }
            // Yield once per iteration: an instantly settling host must not
            // hot-spin the loop and starve other tasks.
            tokio::task::yield_now().await;
        }
        Ok(())
    }
}

/// The ledger rows of one finished cancellation: `cancelled`, preceded by
/// `cancel_failed` when the delete failed (the slot is released either way).
fn record_cancellation(run: &mut FactoryRun, slot: Slot, child_id: &str, failure: Option<String>) {
    match failure {
        Some(error) => {
            run.record_at(
                kind::CANCEL_FAILED,
                slot,
                None,
                vec![
                    ("child", Value::from(child_id)),
                    ("error", Value::from(error)),
                ],
            );
            run.record_at(
                kind::CANCELLED,
                slot,
                Some("slot released despite the failed delete"),
                vec![("child", Value::from(child_id))],
            );
        }
        None => {
            run.record_at(
                kind::CANCELLED,
                slot,
                None,
                vec![("child", Value::from(child_id))],
            );
        }
    }
}

/// The settle capture's binding lane: the collect envelope's full final
/// answer (the host captures it with the settle), capped at
/// [`ANSWER_BINDING_CAP`]; `None` when empty.
fn binding_lane(result: &RlmChildResult) -> Option<String> {
    let capped = char_prefix(
        result.answer_text.as_deref().unwrap_or_default(),
        ANSWER_BINDING_CAP,
    );
    (!capped.is_empty()).then(|| capped.to_string())
}
