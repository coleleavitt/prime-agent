//! The run's controller hooks: the proposer, judge and gate calls the RAVO controller drives, and the
//! commit that lands an admitted refinement.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;

use pa_core::refinement::planner::{
    ApplyOptions,
    apply_refinement_proposal,
    count_valid_refinement_edits,
};
use pa_core::refinement::{
    HarnessScope,
    HarnessState,
    RefinementAction,
    load_harness_state,
    save_harness_state,
};
use pa_ledger::{failure_opponent_id, format_failure_ledger_for_prompt};
use serde_json::Value;

use super::context::{BoundedContextView, render_context};
use super::controller::{
    ChildCallOptions,
    ChildFuture,
    ChildResult,
    ControllerCheckpoint,
    ControllerHooks,
    ControllerProposal,
    DiagnosticFeedback,
    EvaluatorKind,
    EvaluatorSpec,
    GateOutcome,
    InspectionFindings,
    Observation,
    ProgressEvent,
    RavoPhase,
    RavoPlan,
    SupervisorAdvice,
    SupervisorSignal,
};
use super::{
    CHILD_RETRIES,
    JSON_ONLY,
    JUDGE_HEADER,
    JudgeVerdict,
    PROPOSAL_SHAPE,
    RunHooks,
    RunStores,
    addressed_fingerprints_of,
    certificate_summary,
    event_value,
    format_feedback,
    lock,
    object,
    overview,
    proposal_of,
    string_list,
    validate_artifact,
    validate_judge,
};
use crate::authority::{
    failure_opponent_fingerprint,
    is_failure_opponent_id,
    normalize_assisted_ravo_state,
};
use crate::gate::{
    RAVO_DEFAULT_CONFIG,
    RAVO_KEY,
    RAVO_SEED_CRITERIA,
    carry_observed_recurrences,
    ravo_fast_screen,
    set_stored_ravo_state,
    stored_ravo_state,
    without_observed_recurrences,
};
use crate::js::canonical_json;
use crate::reducer::{
    GateStatus,
    RavoCriterionObservation,
    RavoEvaluation,
    RavoGateCertificate,
    RavoOpponentPool,
    RavoProposal,
    RavoState,
    ravo_mark_provisional,
    ravo_step,
};
use crate::referee::{
    RefereeVerdict,
    RefereeVerdictStatus,
    adjudicate_failure_claims,
    failure_opponent_passed,
    is_referee_opponent_id,
    referee_detail,
    referee_opponent_fingerprint,
    referee_opponent_id,
    referee_opponent_passed,
    referee_verdict_is_evidence,
    skill_imports_of,
};
use crate::trust::{TRUST_KEY, empty_entry_trust};

impl RunHooks {
    /// Prompt the model and validate its strict-JSON reply, retrying once
    /// on an invalid reply; tokens are summed across attempts.
    async fn structured<T>(
        &self,
        prompt: String,
        validate: impl Fn(&Value) -> Result<T, String>,
        options: &ChildCallOptions,
    ) -> ChildResult<T> {
        let mut spent = 0u64;
        let mut attempt = 0;
        loop {
            let reply = self
                .service
                .deps
                .model
                .complete(prompt.clone(), options.token_budget, options.cancel.clone())
                .await;
            let (status, tokens, error) = match reply {
                Ok(reply) if spent + reply.tokens > options.token_budget => {
                    spent += reply.tokens;
                    ("budget_exceeded".to_string(), 0, None)
                }
                Ok(reply) => {
                    spent += reply.tokens;
                    let parsed = serde_json::from_str::<Value>(reply.text.trim())
                        .map_err(|error| format!("child output is not valid JSON: {error}"))
                        .and_then(|value| validate(&value));
                    match parsed {
                        Ok(value) => {
                            return ChildResult::Completed {
                                value,
                                tokens: spent,
                            };
                        }
                        Err(error) => ("error".to_string(), 0, Some(error)),
                    }
                }
                Err(failure) => {
                    spent += failure.tokens;
                    (failure.status, failure.tokens, failure.error)
                }
            };
            let _ = tokens;
            if status != "error" || attempt >= CHILD_RETRIES || options.cancel.is_cancelled() {
                return ChildResult::Failed {
                    status,
                    tokens: spent,
                    error,
                };
            }
            attempt += 1;
        }
    }

    fn next_proposal_id(&self) -> String {
        let mut counters = lock(&self.counters);
        counters.0 += 1;
        format!("{}-p{}", self.run_id, counters.0)
    }

    fn next_plan_id(&self) -> String {
        let mut counters = lock(&self.counters);
        counters.1 += 1;
        format!("{}-plan{}", self.run_id, counters.1)
    }

    fn proposal_prompt(
        &self,
        kind: &str,
        context: &BoundedContextView,
        inspection: Option<&InspectionFindings>,
        plan: &RavoPlan,
        candidate: Option<&ControllerProposal>,
        feedback: Option<&DiagnosticFeedback>,
    ) -> String {
        let mut parts = vec![
            format!("# RAVO {kind}"),
            "Everything you need is in this message. Do not search, browse, or call tools; write the answer directly.".to_string(),
            if kind == "implement" {
                "Produce the refinement proposal that executes the plan.".to_string()
            } else {
                "Repair the rejected proposal so every finding below is resolved. Keep what was right; change only what the findings require.".to_string()
            },
            render_context(context),
        ];
        if let Some(inspection) = inspection {
            parts.push(format!(
                "<inspection>\n{}\n</inspection>",
                inspection.summary
            ));
        }
        let mut steps: Vec<String> = plan.steps.iter().map(|step| format!("- {step}")).collect();
        if let Some(advice) = &plan.supervisor_advice {
            steps.push(format!("Supervisor: {advice}"));
        }
        parts.push(format!("<plan>\n{}\n</plan>", steps.join("\n")));
        if let Some(candidate) = candidate {
            parts.push(format!(
                "<rejected_proposal>\n{}\n</rejected_proposal>",
                serde_json::to_string(&candidate.artifact).unwrap_or_default()
            ));
        }
        if let Some(feedback) = feedback {
            parts.push(format!(
                "<rejection>\n{}\n</rejection>",
                format_feedback(feedback)
            ));
        }
        let fingerprints: Vec<&str> = self
            .recurring
            .iter()
            .map(|record| record.fingerprint.id.as_str())
            .collect();
        if !fingerprints.is_empty() {
            parts.push(format!(
                "Recurring failure fingerprints that must be addressed (list the ones you fix in addressedFingerprints): {}",
                fingerprints.join(", ")
            ));
        }
        parts.push(format!(
            "Return JSON with this shape:\n{PROPOSAL_SHAPE}\n{JSON_ONLY}"
        ));
        parts.join("\n\n")
    }

    fn judge_prompt(&self, proposal: &ControllerProposal, context: &BoundedContextView) -> String {
        let criteria: Vec<String> = RAVO_SEED_CRITERIA
            .iter()
            .map(|(id, description)| format!("- {id}: {description}"))
            .collect();
        let mut parts = vec![
            JUDGE_HEADER.to_string(),
            format!("<criteria>\n{}\n</criteria>", criteria.join("\n")),
        ];
        if !self.recurring.is_empty() {
            parts.push(format!(
                "<recurring_failures>\n{}\n</recurring_failures>",
                format_failure_ledger_for_prompt(&self.recurring, 12)
            ));
        }
        parts.push(format!(
            "<current_harness_state>\n{}\n</current_harness_state>",
            overview(&self.state)
        ));
        parts.push(render_context(context));
        parts.extend(pa_core::refinement::extension::judge_guidance());
        parts.push(format!(
            "<proposal>\n{}\n</proposal>",
            serde_json::to_string_pretty(&proposal.artifact).unwrap_or_default()
        ));
        parts.push(format!("Return JSON: {{ \"verdict\": \"pass\"|\"fail\"|\"abstain\", \"score\": 0-100, \"failedCriteria\": [\"id\"], \"addressedFingerprints\": [\"fingerprint id\"], \"rationale\": \"one or two sentences\" }}. {JSON_ONLY}"));
        parts.join("\n\n")
    }

    /// The judge's verdict on `proposal`, called once; later readers spend
    /// no tokens.
    async fn judge(
        &self,
        proposal: &ControllerProposal,
        context: &BoundedContextView,
        options: &ChildCallOptions,
    ) -> ChildResult<JudgeVerdict> {
        let cached = lock(&self.judged).get(&proposal.id).cloned();
        if let Some(cached) = cached {
            return match cached {
                Ok(value) => ChildResult::Completed { value, tokens: 0 },
                Err((status, error)) => ChildResult::Failed {
                    status,
                    tokens: 0,
                    error: Some(error),
                },
            };
        }
        let result = self
            .structured(
                self.judge_prompt(proposal, context),
                validate_judge,
                options,
            )
            .await;
        let stored = match &result {
            ChildResult::Completed { value, .. } => {
                let claims = judged_claims(
                    &proposal.artifact,
                    &self
                        .recurring
                        .iter()
                        .map(|record| record.fingerprint.id.clone())
                        .collect::<Vec<_>>(),
                    &value.addressed_fingerprints,
                );
                lock(&self.claims).insert(proposal.id.clone(), claims);
                Ok(value.clone())
            }
            ChildResult::Failed { status, error, .. } => {
                Err((status.clone(), error.clone().unwrap_or_default()))
            }
        };
        lock(&self.judged).insert(proposal.id.clone(), stored);
        result
    }

    /// One referee pass per proposal, shared by the paired opponents and
    /// the commit gate.
    async fn referee(&self, proposal: &ControllerProposal) -> HashMap<String, RefereeVerdict> {
        if let Some(cached) = lock(&self.refereed).get(&proposal.id).cloned() {
            return cached;
        }
        let refinement = proposal_of(&proposal.artifact);
        let verdicts = adjudicate_failure_claims(
            &self.recurring,
            &addressed_fingerprints_of(&proposal.artifact),
            &skill_imports_of(&refinement.edits),
            &self.service.deps.replay_sys_path,
            self.service.deps.runner.as_ref(),
        )
        .await;
        let verdicts: HashMap<String, RefereeVerdict> = verdicts
            .into_iter()
            .map(|verdict| (verdict.fingerprint_id.clone(), verdict))
            .collect();
        lock(&self.refereed).insert(proposal.id.clone(), verdicts.clone());
        verdicts
    }

    fn log_outcome(
        &self,
        proposal_id: &str,
        decision: &str,
        certificate: &RavoGateCertificate,
        cause: &str,
    ) {
        let claimed = lock(&self.claims)
            .get(proposal_id)
            .cloned()
            .unwrap_or_default();
        let addressed = if decision == "commit" {
            credited_claims(&claimed, certificate)
        } else {
            claimed.clone()
        };
        crate::outcome::log_refinement_outcome(&crate::outcome::RefinementOutcome {
            proposal_id,
            decision,
            addressed: &addressed,
            deep_score: certificate.deep.score.unwrap_or(0),
            missed: certificate.missed_criterion_ids.len(),
            claimed: claimed.len(),
            reason: "ravo_run",
            scope: crate::gate::scope_name(self.scope),
            cause: Some(cause),
        });
    }

    fn commit_inputs(
        &self,
        proposal: &ControllerProposal,
        stepped: &RavoState,
        verdicts: HashMap<String, RefereeVerdict>,
    ) -> CommitInputs {
        CommitInputs {
            stores: self.service.deps.stores.clone(),
            scope: self.scope,
            state: self.state.clone(),
            base_pool: self.base_pool.clone(),
            base_baseline: self.base_baseline.clone(),
            active_failure_ids: self.active_failure_ids.clone(),
            proposal: proposal.clone(),
            stepped: stepped.clone(),
            verdicts,
        }
    }
}

/// What the commit gate's blocking write needs.
struct CommitInputs {
    stores: RunStores,
    scope: HarnessScope,
    state: HarnessState,
    base_pool: RavoOpponentPool,
    base_baseline: String,
    active_failure_ids: Vec<String>,
    proposal: ControllerProposal,
    stepped: RavoState,
    verdicts: HashMap<String, RefereeVerdict>,
}

/// Apply the committed proposal and persist the stepped state, under
/// the target store's lock (blocking).
#[expect(
    clippy::too_many_lines,
    reason = "one read-modify-write under one lock: splitting it would spread the window between the read and the save"
)]
fn commit(inputs: &CommitInputs) -> Result<CommitOutcome, String> {
    let CommitInputs {
        stores,
        proposal,
        stepped,
        verdicts,
        ..
    } = inputs;
    let dir = stores.dir(inputs.scope).clone();
    let guard = match inputs.scope {
        HarnessScope::Global => {
            Some(pa_ledger::acquire_harness_state_lock(&dir).map_err(|error| error.to_string())?)
        }
        HarnessScope::Local => None,
    };
    let mut current = load_harness_state(&dir, inputs.scope);
    let stored = normalize_assisted_ravo_state(current.extensions.get(RAVO_KEY));
    let baseline = canonical_json(
        &serde_json::to_value(without_observed_recurrences(&stored)).unwrap_or(Value::Null),
    );
    if baseline != inputs.base_baseline {
        return Ok(CommitOutcome::Stale);
    }
    let mut refinement = proposal_of(&proposal.artifact);
    // Server-side fingerprint matcher (`project_trust_loop_fix` option 3):
    // attach fingerprints the refiner model omitted but whose cause the
    // edit's content covers. Deterministic, additive — model citations are
    // never removed. The matcher runs before apply so the apply-side union
    // into `HarnessEntry.targets_fingerprints` sees the attachments, and
    // the committed artifact's top-level `addressedFingerprints` is
    // reconciled below.
    let matcher_attached =
        pa_core::refinement::fingerprint_matcher::attach_server_side_fingerprints(
            &mut refinement,
            &current,
        );
    // Rebuild the artifact's `addressedFingerprints` from the matched
    // proposal when the matcher added anything, unioned with whatever
    // top-level claim the model already carried so the matcher never
    // shrinks a model citation. A locally owned clone of the artifact
    // carries the reconciled shape — `inputs.proposal` is behind a shared
    // borrow, and the trust-claim read below uses this adjusted copy.
    let adjusted_artifact: Value = if matcher_attached > 0 {
        let rebuilt = crate::gate::proposal_artifact(&refinement);
        let model_cited: BTreeSet<String> = addressed_fingerprints_of(&proposal.artifact)
            .into_iter()
            .collect();
        let mut artifact = proposal.artifact.clone();
        if let Some(object) = artifact.as_object_mut() {
            let mut union: BTreeSet<String> =
                addressed_fingerprints_of(&rebuilt).into_iter().collect();
            union.extend(model_cited);
            object.insert(
                "addressedFingerprints".to_string(),
                Value::Array(union.into_iter().map(Value::String).collect::<Vec<Value>>()),
            );
            if let Some(edits) = rebuilt.get("edits").and_then(Value::as_array).cloned() {
                object.insert("edits".to_string(), Value::Array(edits));
            }
        }
        artifact
    } else {
        proposal.artifact.clone()
    };
    let mut result = apply_refinement_proposal(
        &mut current,
        &refinement,
        ApplyOptions {
            id: proposal.id.clone(),
            rollback_of: None,
            scope: Some(inputs.scope),
            baseline_state: Some(inputs.state.clone()),
            factory_enabled: pa_core::refinement::factory_enabled(&stores.agent_dir),
            package_state: None,
        },
    );
    let failed: Vec<String> = result
        .applied_edits
        .iter()
        .filter(|edit| !edit.applied)
        .map(|edit| {
            format!(
                "{} {}:{}: {}",
                serde_json::to_value(edit.action)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default(),
                serde_json::to_value(edit.kind)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default(),
                edit.id,
                edit.error.as_deref().unwrap_or("not applied")
            )
        })
        .collect();
    if !failed.is_empty() {
        return Ok(CommitOutcome::Failed(failed.join("; ")));
    }
    // The fingerprints this proposal claims to address, filtered to ones
    // still active this run. Reads the matcher-adjusted artifact so a
    // server-side attachment is visible to the trust-claim path.
    let claimed: Vec<String> = addressed_fingerprints_of(&adjusted_artifact)
        .into_iter()
        .filter(|fingerprint| {
            inputs
                .active_failure_ids
                .contains(&failure_opponent_id(fingerprint))
        })
        .collect();
    // Every entry an apply writes carries a trust record (TS
    // `applyRefinementProposal`) AND inherits the proposal's filtered
    // `claimed` fingerprints into its own `targets_fingerprints`, so the
    // recurrence probe and the opponent exclusion in
    // `recurring_failures_excluding` see coverage without a manual edit.
    for edit in &mut result.applied_edits {
        if edit.action == RefinementAction::Delete {
            continue;
        }
        // Only the fingerprints this edit itself cites (its own
        // `targetsFingerprints`, which apply already copied onto the entry)
        // stay on the entry, limited to ones still active this run. The
        // proposal-wide `claimed` list is not spread over every entry the
        // proposal wrote: that tied unrelated memories to hundreds of
        // failures and hid those failures from the refiner.
        let cited: Vec<String> = refinement
            .edits
            .iter()
            .find(|planned| planned.id.as_deref() == Some(edit.id.as_str()))
            .and_then(|planned| planned.targets_fingerprints.clone())
            .unwrap_or_default()
            .into_iter()
            .filter(|fingerprint| claimed.contains(fingerprint))
            .collect();
        if let Some(entry) = current
            .entries
            .get_mut(&edit.kind)
            .and_then(|records| records.get_mut(&edit.id))
        {
            let trust =
                serde_json::to_value(empty_entry_trust(&entry.updated_at)).unwrap_or(Value::Null);
            entry
                .extensions
                .entry(TRUST_KEY.to_string())
                .or_insert(trust);
            for fingerprint in cited {
                if !entry.targets_fingerprints.contains(&fingerprint) {
                    entry.targets_fingerprints.push(fingerprint);
                }
            }
        }
    }
    // A referee opponent this run added is persisted only when a
    // replay adjudicated it.
    let persisted: Vec<&str> = inputs
        .base_pool
        .criteria
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    let pool = RavoOpponentPool {
        criteria: stepped
            .opponents
            .criteria
            .iter()
            .filter(|criterion| {
                !is_referee_opponent_id(&criterion.id)
                    || persisted.contains(&criterion.id.as_str())
                    || referee_verdict_is_evidence(
                        referee_opponent_fingerprint(&criterion.id)
                            .and_then(|fingerprint| verdicts.get(fingerprint)),
                    )
            })
            .cloned()
            .collect(),
    };
    let marked = ravo_mark_provisional(
        &RavoState {
            opponents: pool,
            ..stepped.clone()
        },
        &proposal.id,
        &claimed,
        None,
    );
    let next = carry_observed_recurrences(&marked, stored_ravo_state(&current).as_ref());
    set_stored_ravo_state(&mut current, &next);
    // A lock reclaimed mid-commit is another writer's now: never save over
    // its read-modify-write.
    if let Some(guard) = &guard {
        guard.ensure_owned().map_err(|error| error.to_string())?;
    }
    save_harness_state(&dir, &current).map_err(|error| error.to_string())?;
    Ok(CommitOutcome::Applied(result.applied_edits.len()))
}

enum CommitOutcome {
    Stale,
    Failed(String),
    Applied(usize),
}

/// The fingerprints a `ravo.run` proposal is logged as claiming: claimed by
/// the proposal, recurring in this run's ledger, and named by the judge.
fn judged_claims(
    artifact: &Value,
    recurring: &[String],
    judge_addressed: &[String],
) -> Vec<String> {
    let judged: Vec<&str> = judge_addressed
        .iter()
        .map(|id| failure_opponent_fingerprint(id).unwrap_or(id))
        .collect();
    crate::js::sorted_unique(
        addressed_fingerprints_of(artifact)
            .into_iter()
            .filter(|id| recurring.contains(id) && judged.contains(&id.as_str())),
    )
}

/// The claims a certificate credited.
fn credited_claims(claimed: &[String], certificate: &RavoGateCertificate) -> Vec<String> {
    claimed
        .iter()
        .filter(|id| {
            !certificate
                .missed_criterion_ids
                .contains(&failure_opponent_id(id))
                && !certificate
                    .missed_criterion_ids
                    .contains(&referee_opponent_id(id))
        })
        .cloned()
        .collect()
}

fn evaluation_from_certificate(certificate: &RavoGateCertificate) -> RavoEvaluation {
    RavoEvaluation {
        proposal_id: certificate.proposal_id.clone(),
        screen: certificate.screen.clone(),
        deep: certificate.deep.clone(),
        criteria: certificate
            .criteria
            .iter()
            .map(|item| RavoCriterionObservation {
                criterion_id: item.criterion_id.clone(),
                status: item.status,
                detail: item.detail.clone(),
            })
            .collect(),
    }
}

fn decision_name(certificate: &RavoGateCertificate) -> &'static str {
    certificate_summary(certificate)
        .get("status")
        .and_then(Value::as_str)
        .map_or("reject_criteria", |status| match status {
            "commit" => "commit",
            "reject_screen" => "reject_screen",
            "reject_deep" => "reject_deep",
            _ => "reject_criteria",
        })
}

fn rejection_cause(decision: &str, certificate: &RavoGateCertificate) -> &'static str {
    if decision == "reject_screen" {
        "screen"
    } else if certificate.deep.status == GateStatus::Error {
        "judge_unavailable"
    } else {
        "gate"
    }
}

fn completed<T>(value: T) -> ChildResult<T> {
    ChildResult::Completed { value, tokens: 0 }
}

fn pass_or_fail(passed: bool) -> GateStatus {
    if passed {
        GateStatus::Pass
    } else {
        GateStatus::Fail
    }
}

impl ControllerHooks for RunHooks {
    fn inspect<'a>(
        &'a self,
        context: &'a BoundedContextView,
        options: ChildCallOptions,
    ) -> ChildFuture<'a, InspectionFindings> {
        let prompt = [
            "# RAVO inspect".to_string(),
            "Inspect the continual harness state and failure ledger below. Report what relates to the task: relevant entries, gaps, duplicates, and recurring failures.".to_string(),
            render_context(context),
            format!("Return JSON: {{ \"summary\": \"one paragraph\", \"facts\": [\"short concrete fact\", ...] }}. {JSON_ONLY}"),
        ]
        .join("\n\n");
        Box::pin(async move {
            self.structured(
                prompt,
                |value| {
                    let record = object(value);
                    let summary = record
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_string();
                    if summary.is_empty() {
                        return Err("inspect output requires a summary".to_string());
                    }
                    Ok(InspectionFindings {
                        summary,
                        facts: string_list(record.get("facts")),
                    })
                },
                &options,
            )
            .await
        })
    }

    fn plan<'a>(
        &'a self,
        context: &'a BoundedContextView,
        inspection: &'a InspectionFindings,
        feedback: Option<&'a DiagnosticFeedback>,
        options: ChildCallOptions,
    ) -> ChildFuture<'a, RavoPlan> {
        let facts: Vec<String> = inspection
            .facts
            .iter()
            .map(|fact| format!("- {fact}"))
            .collect();
        let mut parts = vec![
            "# RAVO plan".to_string(),
            "Plan a minimal continual-harness refinement for the task. Each step names the edit (action, kind, id) and the evidence for it.".to_string(),
            render_context(context),
            format!("<inspection>\n{}\n{}\n</inspection>", inspection.summary, facts.join("\n")),
        ];
        if let Some(feedback) = feedback {
            parts.push(format!(
                "<rejection>\n{}\n</rejection>\nThe plan must fix every finding above.",
                format_feedback(feedback)
            ));
        }
        parts.push(format!(
            "Return JSON: {{ \"steps\": [\"step\", ...] }}. {JSON_ONLY}"
        ));
        let prompt = parts.join("\n\n");
        Box::pin(async move {
            self.structured(
                prompt,
                |value| {
                    Ok(RavoPlan {
                        id: String::new(),
                        steps: string_list(object(value).get("steps")),
                        supervisor_advice: None,
                    })
                },
                &options,
            )
            .await
            .map_plan(|plan| RavoPlan {
                id: self.next_plan_id(),
                ..plan
            })
        })
    }

    fn implement<'a>(
        &'a self,
        context: &'a BoundedContextView,
        inspection: &'a InspectionFindings,
        plan: &'a RavoPlan,
        options: ChildCallOptions,
    ) -> ChildFuture<'a, ControllerProposal> {
        let prompt = self.proposal_prompt("implement", context, Some(inspection), plan, None, None);
        Box::pin(async move {
            self.structured(prompt, validate_artifact, &options)
                .await
                .map_plan(|artifact| ControllerProposal {
                    id: self.next_proposal_id(),
                    parent_id: None,
                    repair_of: None,
                    artifact,
                })
        })
    }

    fn repair<'a>(
        &'a self,
        context: &'a BoundedContextView,
        candidate: &'a ControllerProposal,
        feedback: &'a DiagnosticFeedback,
        plan: &'a RavoPlan,
        options: ChildCallOptions,
    ) -> ChildFuture<'a, ControllerProposal> {
        let prompt = self.proposal_prompt(
            "repair",
            context,
            None,
            plan,
            Some(candidate),
            Some(feedback),
        );
        Box::pin(async move {
            self.structured(prompt, validate_artifact, &options)
                .await
                .map_plan(|artifact| ControllerProposal {
                    id: self.next_proposal_id(),
                    parent_id: Some(candidate.id.clone()),
                    repair_of: Some(candidate.id.clone()),
                    artifact,
                })
        })
    }

    fn evaluators(&self) -> Vec<EvaluatorSpec> {
        let spec = |id: String, kind, criterion: Option<String>| EvaluatorSpec {
            id,
            kind,
            criterion_id: criterion,
        };
        let mut evaluators = vec![
            spec(
                "fast:structural-dry-run".to_string(),
                EvaluatorKind::Fast,
                None,
            ),
            spec("deep:judge".to_string(), EvaluatorKind::Deep, None),
        ];
        let mut observed: Vec<String> = Vec::new();
        for (id, _) in RAVO_SEED_CRITERIA {
            evaluators.push(spec(
                format!("opponent:{id}"),
                EvaluatorKind::Opponent,
                Some(id.to_string()),
            ));
            observed.push(id.to_string());
        }
        for criterion in &self.initial_pool.criteria {
            if is_failure_opponent_id(&criterion.id) || is_referee_opponent_id(&criterion.id) {
                evaluators.push(spec(
                    format!("opponent:{}", criterion.id),
                    EvaluatorKind::Opponent,
                    Some(criterion.id.clone()),
                ));
                observed.push(criterion.id.clone());
            }
        }
        for criterion in &self.initial_pool.criteria {
            if !observed.contains(&criterion.id) {
                evaluators.push(spec(
                    format!("opponent:{}", criterion.id),
                    EvaluatorKind::Opponent,
                    Some(criterion.id.clone()),
                ));
            }
        }
        evaluators
    }

    fn evaluate<'a>(
        &'a self,
        evaluator: &'a EvaluatorSpec,
        proposal: &'a ControllerProposal,
        context: &'a BoundedContextView,
        options: ChildCallOptions,
    ) -> ChildFuture<'a, Observation> {
        Box::pin(async move {
            match evaluator.kind {
                EvaluatorKind::Fast => {
                    let refinement = proposal_of(&proposal.artifact);
                    let valid = count_valid_refinement_edits(&refinement);
                    let score = ravo_fast_screen(&refinement, valid);
                    let invalid = refinement.edits.len() - valid;
                    let mut detail = format!(
                        "{valid}/{} edits pass the structural screen and dry-run",
                        refinement.edits.len()
                    );
                    if invalid > 0 {
                        detail = format!("{detail}; {invalid} structurally invalid");
                    }
                    completed(Observation {
                        status: pass_or_fail(score >= RAVO_DEFAULT_CONFIG.screen_threshold),
                        score: Some(score),
                        detail: Some(detail),
                    })
                }
                EvaluatorKind::Deep => {
                    self.judge(proposal, context, &options)
                        .await
                        .map_plan(|judged| Observation {
                            status: judged.verdict,
                            score: Some(judged.score),
                            detail: Some(judged.rationale),
                        })
                }
                EvaluatorKind::Opponent => {
                    let criterion = evaluator.criterion_id.clone().unwrap_or_default();
                    if RAVO_SEED_CRITERIA.iter().any(|(id, _)| *id == criterion) {
                        return self
                            .judge(proposal, context, &options)
                            .await
                            .map_plan(|judged| Observation {
                                status: pass_or_fail(!judged.failed_criteria.contains(&criterion)),
                                score: None,
                                detail: Some(judged.rationale),
                            });
                    }
                    if let Some(fingerprint) = failure_opponent_fingerprint(&criterion) {
                        if !self.active_failure_ids.contains(&criterion) {
                            return completed(Observation {
                                status: GateStatus::Pass,
                                score: None,
                                detail: Some(
                                    "dormant: fingerprint is not currently recurring".to_string(),
                                ),
                            });
                        }
                        let claimed = addressed_fingerprints_of(&proposal.artifact)
                            .iter()
                            .any(|id| id == fingerprint);
                        let verdicts = self.referee(proposal).await;
                        let verdict = verdicts.get(fingerprint);
                        let detail = match verdict {
                            Some(verdict)
                                if verdict.status != RefereeVerdictStatus::NotApplicable =>
                            {
                                format!("{fingerprint}: {}", verdict.detail)
                            }
                            _ if claimed => format!("proposal claims to address {fingerprint}"),
                            _ => format!(
                                "recurring failure {fingerprint} is not addressed (set addressedFingerprints)"
                            ),
                        };
                        return completed(Observation {
                            status: pass_or_fail(failure_opponent_passed(claimed, verdict)),
                            score: None,
                            detail: Some(detail),
                        });
                    }
                    if let Some(fingerprint) = referee_opponent_fingerprint(&criterion) {
                        let claimed = addressed_fingerprints_of(&proposal.artifact)
                            .iter()
                            .any(|id| id == fingerprint);
                        let verdicts = self.referee(proposal).await;
                        let verdict = verdicts.get(fingerprint);
                        return completed(Observation {
                            status: pass_or_fail(referee_opponent_passed(claimed, verdict)),
                            score: None,
                            detail: Some(referee_detail(verdict, claimed)),
                        });
                    }
                    completed(Observation {
                        status: GateStatus::Pass,
                        score: None,
                        detail: Some("dormant: not evaluated by this run".to_string()),
                    })
                }
            }
        })
    }

    fn should_consult_supervisor(&self, _signal: &SupervisorSignal) -> bool {
        *lock(&self.rejected_since_commit) >= 2
    }

    fn supervisor<'a>(
        &'a self,
        signal: &'a SupervisorSignal,
        options: ChildCallOptions,
    ) -> ChildFuture<'a, SupervisorAdvice> {
        let steps: Vec<String> = signal
            .plan
            .steps
            .iter()
            .map(|step| format!("- {step}"))
            .collect();
        let trajectory: Vec<String> = signal
            .trajectory
            .iter()
            .map(|certificate| {
                if certificate.committed {
                    format!("{}: commit", certificate.proposal_id)
                } else {
                    let rejection = certificate
                        .rejection
                        .and_then(|rejection| serde_json::to_value(rejection).ok())
                        .and_then(|value| value.as_str().map(str::to_string))
                        .unwrap_or_else(|| "gate".to_string());
                    format!(
                        "{}: rejected ({rejection}) missed={}",
                        certificate.proposal_id,
                        certificate.missed_criterion_ids.join(",")
                    )
                }
            })
            .collect();
        let prompt = [
            "# RAVO supervisor".to_string(),
            "Several proposals were rejected. Decide whether the plan needs redirecting and give one concrete piece of advice if so.".to_string(),
            format!("<plan>\n{}\n</plan>", steps.join("\n")),
            format!("<trajectory>\n{}\n</trajectory>", trajectory.join("\n")),
            format!("Return JSON: {{ \"intervene\": true|false, \"advice\": \"one or two sentences\" }}. {JSON_ONLY}"),
        ]
        .join("\n\n");
        Box::pin(async move {
            self.structured(
                prompt,
                |value| {
                    let record = object(value);
                    Ok(SupervisorAdvice {
                        intervene: record.get("intervene") == Some(&Value::Bool(true)),
                        advice: record
                            .get("advice")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|advice| !advice.is_empty())
                            .map(str::to_string),
                    })
                },
                &options,
            )
            .await
        })
    }

    fn commit_gate<'a>(
        &'a self,
        proposal: &'a ControllerProposal,
        certificate: &'a RavoGateCertificate,
    ) -> Pin<Box<dyn Future<Output = GateOutcome> + Send + 'a>> {
        Box::pin(async move {
            let mirror = lock(&self.mirror).clone();
            let stepped = ravo_step(
                &mirror,
                &RavoProposal {
                    id: proposal.id.clone(),
                    artifact: proposal.artifact.clone(),
                },
                &evaluation_from_certificate(certificate),
                &RAVO_DEFAULT_CONFIG,
            );
            if !stepped.certificate.committed {
                let decision = decision_name(&stepped.certificate);
                self.log_outcome(
                    &proposal.id,
                    decision,
                    &stepped.certificate,
                    rejection_cause(decision, &stepped.certificate),
                );
                return GateOutcome {
                    accepted: false,
                    detail: Some("reducer replay rejected".to_string()),
                    stale: false,
                };
            }
            let verdicts = self.referee(proposal).await;
            let inputs = self.commit_inputs(proposal, &stepped.state, verdicts);
            let committed = tokio::task::spawn_blocking(move || commit(&inputs))
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
            match committed {
                Ok(CommitOutcome::Stale) => {
                    self.log_outcome(
                        &proposal.id,
                        "reject_deep",
                        &stepped.certificate,
                        "baseline_changed",
                    );
                    GateOutcome {
                        accepted: false,
                        detail: Some("the stored RAVO state changed during the run".to_string()),
                        stale: true,
                    }
                }
                Ok(CommitOutcome::Failed(detail)) | Err(detail) => {
                    self.log_outcome(&proposal.id, "partial", &stepped.certificate, "gate");
                    GateOutcome {
                        accepted: false,
                        detail: Some(detail),
                        stale: false,
                    }
                }
                Ok(CommitOutcome::Applied(edits)) => {
                    *lock(&self.mirror) = stepped.state;
                    self.log_outcome(&proposal.id, "commit", &stepped.certificate, "none");
                    GateOutcome {
                        accepted: true,
                        detail: Some(format!("applied {edits} edits")),
                        stale: false,
                    }
                }
            }
        })
    }

    fn on_progress(&self, event: &ProgressEvent) {
        if let ProgressEvent::Evaluation {
            proposal_id,
            certificate,
        } = event
            && !certificate.committed
        {
            *lock(&self.rejected_since_commit) += 1;
            lock(&self.mirror)
                .evaluated_proposal_ids
                .push(proposal_id.clone());
            let decision = decision_name(certificate);
            self.log_outcome(
                proposal_id,
                decision,
                certificate,
                rejection_cause(decision, certificate),
            );
        }
        let value = event_value(event);
        if let ProgressEvent::Stopped { .. } = event {
            self.service
                .update(|status| status.last_event = Some(value), false);
            return;
        }
        self.service.update(
            |status| {
                match event {
                    ProgressEvent::Phase { phase, round } => {
                        if *phase == RavoPhase::Diagnose {
                            status.repairs += 1;
                        }
                        status.phase = *phase;
                        status.round = *round;
                    }
                    ProgressEvent::Proposal { proposal_id, .. } => {
                        status.candidate_id = Some(proposal_id.clone());
                    }
                    ProgressEvent::Evaluation { certificate, .. } => {
                        status.last_certificate = Some(certificate_summary(certificate));
                    }
                    ProgressEvent::Supervisor { .. } | ProgressEvent::Stopped { .. } => {}
                }
                status.last_event = Some(value);
            },
            true,
        );
    }

    fn on_checkpoint(&self, checkpoint: &ControllerCheckpoint) {
        // A checkpoint that will not serialize must not replace the last good
        // one with an empty file, and a crash mid-write must not leave half
        // of one: write beside it and rename.
        let text = match serde_json::to_string_pretty(checkpoint) {
            Ok(text) => format!("{text}\n"),
            Err(error) => {
                tracing::warn!(%error, "RAVO checkpoint not serialized; keeping the previous one");
                return;
            }
        };
        let mut temp = self.checkpoint_path.as_os_str().to_os_string();
        temp.push(".tmp");
        let temp = std::path::PathBuf::from(temp);
        let written = std::fs::write(&temp, text)
            .and_then(|()| std::fs::rename(&temp, &self.checkpoint_path));
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temp);
            tracing::debug!(%error, "RAVO checkpoint not written");
        }
        let _ = (&self.request, &self.cancel);
    }
}

/// Map a completed child's value.
trait MapPlan<T> {
    fn map_plan<U>(self, map: impl FnOnce(T) -> U) -> ChildResult<U>;
}

impl<T> MapPlan<T> for ChildResult<T> {
    fn map_plan<U>(self, map: impl FnOnce(T) -> U) -> ChildResult<U> {
        match self {
            ChildResult::Completed { value, tokens } => ChildResult::Completed {
                value: map(value),
                tokens,
            },
            ChildResult::Failed {
                status,
                tokens,
                error,
            } => ChildResult::Failed {
                status,
                tokens,
                error,
            },
        }
    }
}
