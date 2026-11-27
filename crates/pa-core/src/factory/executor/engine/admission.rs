//! Admission: preparing ready entries, spawning instances, budget and
//! child-cap pauses, and the rate-limit backoff.

use std::sync::Arc;

use serde_json::Value;

use super::{
    Admission,
    BACKOFF_BASE_SECONDS,
    BACKOFF_CAP_SECONDS,
    BACKOFF_MAX_ATTEMPTS,
    MilestoneCall,
    Slot,
    record_cancellation,
    seconds_text,
};
use crate::factory::executor::binding::is_rate_limit_error;
use crate::factory::executor::model::{EventAt, RunState, Status, kind};
use crate::factory::executor::ports::FactorySpawn;
use crate::factory::executor::{Inner, RunCell};
use crate::factory::labels::spawn_label;
use crate::session_engine::rlm_host::{RLM_ADMISSION_UNKNOWN, RLM_CHILD_LOST, RlmFactoryTag};

impl Inner {
    /// Prepare ready entries and admit pending instances up to
    /// `max_parallel`. The run budget and the run-wide child budget are
    /// enforced BEFORE each admission (this phase runs from `run()` and
    /// `resume()` too); admission is skipped while a rate-limit backoff
    /// deadline is outstanding. Answers the states that had an instance
    /// admitted here.
    pub(super) async fn spawn_ready(
        &self,
        cell: &Arc<RunCell>,
        generation: u64,
        allow_backoff: bool,
    ) -> Vec<String> {
        enum Next {
            Stop,
            PauseBudget,
            PauseChildren,
            Admit(Slot, bool),
        }
        let mut started: Vec<String> = Vec::new();
        while cell.with(|run| run.loop_alive(generation)) {
            self.prepare_ready_entries(cell).await;
            let now = self.clock.now();
            let next = cell.with(|run| {
                if !run.loop_alive(generation) {
                    return Next::Stop;
                }
                if run.run_budget_exceeded(now) {
                    return Next::PauseBudget;
                }
                if run.backoff_active(now) {
                    return Next::Stop;
                }
                if run.running_instance_count() as u64 >= run.max_parallel {
                    return Next::Stop;
                }
                let Some(slot) = run.next_pending_instance() else {
                    return Next::Stop;
                };
                // A python call is no child: it never counts toward
                // max_children.
                let python = run.runs_python(slot.state);
                // A re-driven admission is not a new child.
                let redrive = run.slot_instance(slot).pending_child.is_some();
                if !python && !redrive && run.children_budget_exceeded() {
                    return Next::PauseChildren;
                }
                Next::Admit(slot, python)
            });
            match next {
                Next::Stop => break,
                Next::PauseBudget => {
                    self.pause_for_budget(cell).await;
                    break;
                }
                Next::PauseChildren => {
                    self.pause_for_children(cell).await;
                    break;
                }
                Next::Admit(slot, python) => {
                    let state_id = cell.with(|run| run.states[slot.state].state_id.clone());
                    let admission = if python {
                        self.start_python(cell, slot).await
                    } else {
                        self.admit(cell, slot, allow_backoff).await
                    };
                    match admission {
                        Admission::Admitted => {
                            if !started.contains(&state_id) {
                                started.push(state_id);
                            }
                        }
                        // The run left "running" mid-admission, or a rate
                        // limit (usually global) deferred admission.
                        Admission::Stopped | Admission::Deferred => break,
                        // The failure policy owns the run state now; the
                        // loop condition re-checks it.
                        Admission::Failed => {}
                    }
                }
            }
        }
        started
    }

    /// Pause at the budget boundary (the milestone fires once; resuming is
    /// an explicit operator decision, so no further budget pauses fire).
    pub(super) async fn pause_for_budget(&self, cell: &Arc<RunCell>) {
        let now = self.clock.now();
        let announce = cell.with(|run| {
            let elapsed_ms = (now - run.started_at) * 1000.0;
            run.state = RunState::Paused;
            run.pause_reason = Some("run budget exceeded".to_string());
            run.budget_reported = true;
            run.touch();
            MilestoneCall {
                kind: "budget_exceeded",
                detail: format!(
                    "run budget_ms {} exceeded after {}ms; no new spawns; resume with await rlm.factory.resume('{}')",
                    run.run_budget_ms.unwrap_or_default(),
                    elapsed_ms as i64,
                    run.run_id
                ),
                node: None,
            }
        });
        self.milestone(cell, announce).await;
    }

    /// Pause at the child-budget boundary: `max_children` bounds every
    /// admission over the run's life (foreach expansions and retries
    /// included); the milestone fires once.
    async fn pause_for_children(&self, cell: &Arc<RunCell>) {
        let announce = cell.with(|run| {
            run.state = RunState::Paused;
            run.pause_reason = Some("max_children exceeded".to_string());
            run.max_children_reported = true;
            run.touch();
            MilestoneCall {
                kind: "max_children_exceeded",
                detail: format!(
                    "run max_children {} exceeded after {} children; no new spawns; resume with await rlm.factory.resume('{}')",
                    run.max_children, run.spawn_count, run.run_id
                ),
                node: None,
            }
        });
        self.milestone(cell, announce).await;
    }

    /// Bind inputs and create instances for every entry whose input
    /// sources have settles.
    async fn prepare_ready_entries(&self, cell: &Arc<RunCell>) {
        let mut position = 0;
        loop {
            let mut entry_index = 0;
            loop {
                enum Prepared {
                    Done,
                    NextEntry,
                    Failed(String),
                }
                let prepared = cell.with(|run| {
                    let Some(state) = run.states.get(position) else {
                        return Prepared::Done;
                    };
                    let Some(entry) = state.entries.get(entry_index) else {
                        return Prepared::Done;
                    };
                    if entry.status != Status::Pending {
                        return Prepared::NextEntry;
                    }
                    match run.prepare_entry(position) {
                        Err(reason) => Prepared::Failed(reason),
                        Ok(None) => Prepared::NextEntry,
                        Ok(Some(instances)) => {
                            let node = run.states[position].state_id.clone();
                            let entry = &mut run.states[position].entries[entry_index];
                            let count = instances.len();
                            let index = entry.index;
                            entry.instances = instances;
                            let detail = if count > 0 {
                                entry.status = Status::Running;
                                format!("{count} instance(s) prepared")
                            } else {
                                entry.status = Status::Done;
                                "foreach expanded to zero items; nothing to run".to_string()
                            };
                            run.record(
                                kind::NODE_READY,
                                EventAt {
                                    node: Some(&node),
                                    entry: Some(index),
                                    instance: None,
                                    detail: Some(&detail),
                                },
                                Vec::new(),
                            );
                            if count == 0 {
                                run.queue_settle(position, entry_index);
                            }
                            Prepared::NextEntry
                        }
                    }
                });
                match prepared {
                    Prepared::Done => break,
                    Prepared::NextEntry => {}
                    Prepared::Failed(reason) => {
                        self.apply_entry_failure_policy(cell, position, entry_index, &reason)
                            .await;
                        if cell.with(|run| run.state != RunState::Running) {
                            return;
                        }
                    }
                }
                entry_index += 1;
            }
            position += 1;
            if cell.with(|run| position >= run.states.len()) {
                return;
            }
        }
    }

    /// Spawn one instance. Rate-limited admissions never sleep here: the
    /// loop path records an exponential backoff deadline (doubling from
    /// 1s, capped at 60s) and defers; the admission phase (`run()`/`resume()`)
    /// defers without one. At most [`BACKOFF_MAX_ATTEMPTS`] consecutive
    /// rate-limited admissions fail the instance; any other admission error
    /// fails it immediately. A spawn that lands after `stop()` is retracted.
    async fn admit(&self, cell: &Arc<RunCell>, slot: Slot, allow_backoff: bool) -> Admission {
        let (request, redrive) = cell.with(|run| {
            let (run_id, spec_id) = (run.run_id.clone(), run.spec_id.clone());
            let state = &run.states[slot.state];
            let (name, model, thinking, state_id) = (
                state.name.clone(),
                state.model.clone(),
                state.thinking.clone(),
                state.state_id.clone(),
            );
            let instance = run.slot_instance(slot);
            // A re-driven admission (its id was recorded before a restart)
            // keeps its attempt; a fresh one picks a new id, recorded before
            // the spawn below.
            let redrive = instance.pending_child.is_some();
            if !redrive {
                instance.attempt += 1;
                instance.pending_child = Some(format!(
                    "sub-{}",
                    &uuid::Uuid::new_v4().simple().to_string()[..12]
                ));
            }
            let child_id = instance.pending_child.clone().unwrap_or_default();
            let label = spawn_label(
                name.as_deref(),
                &run_id,
                &state_id,
                instance.index as i64,
                instance.attempt,
            );
            let request = FactorySpawn {
                child_id,
                prompt: instance.prompt.clone(),
                name: label,
                model,
                thinking,
                factory: RlmFactoryTag {
                    run_id,
                    spec_id,
                    state_id,
                },
            };
            run.touch();
            (request, redrive)
        });
        // Write-before-effect: the picked id is on disk before the host can
        // admit a child under it, so a crash anywhere after this point
        // re-drives the same admission instead of spawning a second child.
        if let Some(store) = &self.store {
            store.flush().await;
        }
        let child_name = request.name.clone();
        let spawned = self.children.spawn(request).await;
        let child_id = match spawned {
            Ok(child_id) => child_id,
            Err(error) if error.contains(RLM_ADMISSION_UNKNOWN) => {
                // The host keeps no record of the recorded child, but its
                // admission may have run: the user decides, never a silent
                // re-run (resume admits the instance afresh).
                let announce = cell.with(|run| {
                    let instance = run.slot_instance(slot);
                    instance.admission_unknown = true;
                    let child = instance.pending_child.clone().unwrap_or_default();
                    run.record_at(
                        kind::ADMISSION_UNKNOWN,
                        slot,
                        Some(&error),
                        vec![("child", Value::from(child))],
                    );
                    if run.state != RunState::Running {
                        return None;
                    }
                    let node = run.states[slot.state].state_id.clone();
                    run.state = RunState::Paused;
                    run.pause_reason = Some(error.clone());
                    run.touch();
                    Some(MilestoneCall {
                        kind: "paused",
                        detail: format!(
                            "state {node}: {error}; resume with await rlm.factory.resume('{}') to admit it afresh",
                            run.run_id
                        ),
                        node: Some(node),
                    })
                });
                if let Some(announce) = announce {
                    self.milestone(cell, announce).await;
                }
                return Admission::Stopped;
            }
            Err(error) if error.contains(RLM_CHILD_LOST) => {
                // The re-driven child did not survive the restart: the
                // interrupted path (re-queue, pause, delete on resume).
                let announce = cell.with(|run| {
                    let instance = run.slot_instance(slot);
                    instance.interrupted_child = instance.pending_child.take();
                    instance.spawned_at = None;
                    let child = instance.interrupted_child.clone().unwrap_or_default();
                    run.record_at(
                        kind::INTERRUPTED,
                        slot,
                        Some("the child did not survive the host restart; re-queued for admission"),
                        vec![("child", Value::from(child))],
                    );
                    run.touch();
                    if run.state != RunState::Running {
                        return None;
                    }
                    crate::factory::executor::store::pause_interrupted(run, 1);
                    let (_, detail) = crate::factory::executor::interruption_notice(run)?;
                    Some(MilestoneCall {
                        kind: crate::factory::executor::notice::INTERRUPTED_MILESTONE,
                        detail,
                        node: None,
                    })
                });
                if let Some(announce) = announce {
                    self.milestone(cell, announce).await;
                }
                return Admission::Stopped;
            }
            Err(error) => {
                // The host answered: no child runs under the picked id, so
                // the next admission picks a new one.
                cell.with(|run| {
                    run.slot_instance(slot).pending_child = None;
                    run.touch();
                });
                let reason = format!("spawn admission failed: {error}");
                if !is_rate_limit_error(&error) {
                    self.apply_instance_failure(cell, slot, reason, /*retry*/ false)
                        .await;
                    return Admission::Failed;
                }
                let now = self.clock.now();
                let exhausted = cell.with(|run| {
                    if !allow_backoff {
                        let detail = format!("rate limited at admission: {error}");
                        run.record_at(kind::SPAWN_DEFERRED, slot, Some(&detail), Vec::new());
                        return false;
                    }
                    let instance = run.slot_instance(slot);
                    instance.rate_limit_streak += 1;
                    let streak = instance.rate_limit_streak;
                    if streak >= BACKOFF_MAX_ATTEMPTS {
                        return true;
                    }
                    let delay = (BACKOFF_BASE_SECONDS * 2f64.powi(streak as i32 - 1))
                        .min(BACKOFF_CAP_SECONDS);
                    let deadline = now + delay;
                    if run
                        .admission_backoff_until
                        .is_none_or(|until| deadline > until)
                    {
                        run.admission_backoff_until = Some(deadline);
                    }
                    let detail = format!("rate limited; retrying in {}s", seconds_text(delay));
                    run.record_at(kind::SPAWN_BACKOFF, slot, Some(&detail), Vec::new());
                    false
                });
                if exhausted {
                    self.apply_instance_failure(cell, slot, reason, /*retry*/ false)
                        .await;
                    return Admission::Failed;
                }
                return Admission::Deferred;
            }
        };
        let now = self.clock.now();
        let stopped = cell.with(|run| {
            let running = run.state == RunState::Running;
            let instance = run.slot_instance(slot);
            instance.child_id = Some(child_id.clone());
            instance.pending_child = None;
            if !running {
                run.touch();
                return true;
            }
            instance.status = Status::Running;
            instance.rate_limit_streak = 0;
            let attempt = instance.attempt;
            if redrive {
                // An adopted child keeps its first admission time.
                instance.spawned_at.get_or_insert(now);
                run.record_at(
                    kind::ADOPTED,
                    slot,
                    None,
                    vec![("child", Value::from(child_id.clone()))],
                );
                return false;
            }
            instance.spawned_at = Some(now);
            run.spawn_count += 1;
            run.record_at(
                kind::SPAWNED,
                slot,
                None,
                vec![
                    ("attempt", Value::from(attempt)),
                    ("child", Value::from(child_id.clone())),
                    ("name", Value::from(child_name.clone())),
                ],
            );
            false
        });
        if stopped {
            // stop() ran while the spawn was in flight: its cancellation
            // pass could not see this child, so retract it here.
            self.retract_admission(cell, slot, redrive).await;
            return Admission::Stopped;
        }
        Admission::Admitted
    }

    /// Cancel an admission that landed after the run left `running`.
    ///
    /// A run that was paused (not stopped) meanwhile resumes later: the
    /// retracted instance goes back to the queue with its attempt unspent
    /// (a re-driven admission never spent one), so the resume admits it
    /// again instead of leaving its entry running with nothing to run.
    async fn retract_admission(&self, cell: &Arc<RunCell>, slot: Slot, redrive: bool) {
        let child_id =
            cell.with(|run| run.slot_instance(slot).child_id.clone().unwrap_or_default());
        let deleted = self.children.delete(child_id.clone()).await;
        cell.with(|run| {
            record_cancellation(run, slot, &child_id, deleted.err());
            let paused = run.state == RunState::Paused;
            let instance = run.slot_instance(slot);
            if paused {
                if !redrive {
                    instance.attempt = instance.attempt.saturating_sub(1);
                }
                instance.child_id = None;
                instance.spawned_at = None;
                instance.status = Status::Pending;
            } else {
                instance.status = Status::Cancelled;
            }
            run.touch();
        });
    }
}
