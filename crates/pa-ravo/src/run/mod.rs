//! `ravo.run` (TS `ravo/run-service.ts`): the full RAVO controller loop
//! over one continual-harness refinement proposal, one run per session at
//! a time, in the background.
//!
//! Children (inspect, plan, implement, repair, judge, supervisor) are
//! JSON-only prompts to the session's model, one provider call each (TS
//! ran them as tool-less `RunAgent` children); the fast screen is the
//! structural screen; the deep gate and the five hygiene opponents share
//! ONE memoized judge call per proposal; recurring failure fingerprints are
//! opponents that pass iff the proposal claims them and the referee fails
//! to refute the claim by re-running the recorded replay case. The commit
//! gate applies the proposal to the target store and persists the stepped
//! reducer state into its `ravo` key (a global run under the harness state
//! lock), refusing, and stopping the run as `stale_cas`, when the stored
//! RAVO state changed since the run read it.

pub mod archive;
pub mod context;
pub mod controller;
mod hooks;

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use pa_core::refinement::planner::{RefinementProposal, normalize_refinement_proposal};
use pa_core::refinement::ranking::{HarnessStatePromptOptions, format_harness_state_for_prompt};
use pa_core::refinement::{
    HarnessScope,
    HarnessState,
    already_targeted_fingerprints,
    load_harness_state,
};
use pa_ledger::{
    FailureRecord,
    failure_opponent_id,
    format_failure_ledger_for_prompt,
    recurring_failures_excluding,
};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use self::context::{
    ContextArchive,
    ContextAtom,
    ContextAtomKind,
    ContextViewLimits,
    build_bounded_context_view,
};
use self::controller::{
    ControllerOptions,
    DiagnosticFeedback,
    ProgressEvent,
    RavoPhase,
    RavoStopReason,
    empty_error_budget,
    run_ravo_controller,
    stop_name,
};
use crate::authority::normalize_assisted_ravo_state;
use crate::gate::{
    RAVO_DEFAULT_CONFIG,
    RAVO_KEY,
    parse_judge_verdict,
    without_observed_recurrences,
};
use crate::js::{canonical_json, js_round, sha256_hex};
use crate::reducer::{
    GateStatus,
    RavoGateCertificate,
    RavoOpponentPool,
    RavoState,
    ravo_extend_opponents,
};
use crate::referee::{RefereeVerdict, ReplayRunner, referee_opponent_id};

/// The run's defaults (TS `RAVO_RUN_DEFAULTS`).
pub const RAVO_RUN_MAX_ROUNDS: u64 = 4;
pub const RAVO_RUN_MAX_REPAIRS: u64 = 3;
pub const RAVO_RUN_DEADLINE: Duration = Duration::from_mins(20);
pub const RAVO_RUN_TOKEN_BUDGET: u64 = 1_500_000;
const RESERVATION_PER_CALL: u64 = 60_000;

const CONTEXT_LIMITS: ContextViewLimits = ContextViewLimits {
    max_tokens: 24_000,
    max_bytes: 96_000,
    max_items: 16,
    lineage_depth: 3,
    max_artifact_bytes_per_item: 32_000,
};

const CHILD_RETRIES: u32 = 1;
const JSON_ONLY: &str =
    "Return exactly one JSON object and nothing else: no prose, no code fences.";

/// What a run is asked to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RavoRunRequest {
    pub task: String,
    pub instructions: Option<String>,
    pub global: bool,
    pub max_rounds: Option<u64>,
    pub max_repairs: Option<u64>,
    pub deadline_ms: Option<u64>,
    pub token_budget: Option<u64>,
}

/// One model reply to a child prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelReply {
    pub text: String,
    pub tokens: u64,
}

/// A child's model failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFailure {
    /// `error`, `aborted`, `budget_exceeded`.
    pub status: String,
    pub tokens: u64,
    pub error: Option<String>,
}

/// The model a run's children talk to: one provider call per prompt.
pub trait RavoModel: Send + Sync {
    /// One call; `token_budget` is what the child may still spend.
    fn complete(
        &self,
        prompt: String,
        token_budget: u64,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<ModelReply, ModelFailure>> + Send>>;
}

/// A harness store a run reads and commits into.
#[derive(Debug, Clone)]
pub struct RunStores {
    pub local_dir: PathBuf,
    pub global_dir: PathBuf,
    /// The settings root the factory opt-in is read from.
    pub agent_dir: PathBuf,
}

impl RunStores {
    fn dir(&self, scope: HarnessScope) -> &PathBuf {
        match scope {
            HarnessScope::Local => &self.local_dir,
            HarnessScope::Global => &self.global_dir,
        }
    }
}

/// Told every status change.
pub type StatusListener = Arc<dyn Fn(&Value) + Send + Sync>;

/// The run service's collaborators.
#[derive(Clone)]
pub struct RunServiceDeps {
    pub model: Arc<dyn RavoModel>,
    pub runner: Arc<dyn ReplayRunner>,
    pub replay_sys_path: Vec<String>,
    pub stores: RunStores,
    pub on_update: StatusListener,
}

/// The status a run reports (TS `RavoRunStatus`), as its JSON.
#[derive(Debug, Clone, PartialEq)]
struct Status {
    run_id: String,
    phase: RavoPhase,
    round: u64,
    repairs: u64,
    last_event: Option<Value>,
    stop_reason: Option<RavoStopReason>,
    started_at: u64,
    updated_at: u64,
    candidate_id: Option<String>,
    last_certificate: Option<Value>,
    error: Option<String>,
}

impl Status {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("runId".into(), json!(self.run_id));
        map.insert("phase".into(), json!(self.phase));
        map.insert("round".into(), json!(self.round));
        map.insert("repairs".into(), json!(self.repairs));
        if let Some(event) = &self.last_event {
            map.insert("lastEvent".into(), event.clone());
        }
        if let Some(reason) = self.stop_reason {
            map.insert("stopReason".into(), json!(stop_name(reason)));
        }
        map.insert("startedAt".into(), json!(self.started_at));
        map.insert("updatedAt".into(), json!(self.updated_at));
        if let Some(id) = &self.candidate_id {
            map.insert("candidateId".into(), json!(id));
        }
        if let Some(certificate) = &self.last_certificate {
            map.insert("lastCertificate".into(), certificate.clone());
        }
        if let Some(error) = &self.error {
            map.insert("error".into(), json!(error));
        }
        Value::Object(map)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct Slot {
    status: Option<Status>,
    cancel: Option<CancellationToken>,
    running: bool,
}

/// One session's RAVO runs: a single slot.
#[derive(Clone)]
pub struct RavoRunService {
    deps: RunServiceDeps,
    slot: Arc<Mutex<Slot>>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

/// Why a run did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotStarted(pub String);

/// The certificate as the status reports it (TS `certificateSummary`).
#[must_use]
pub fn certificate_summary(certificate: &RavoGateCertificate) -> Value {
    let status = if certificate.committed {
        "commit"
    } else {
        match certificate.rejection {
            Some(crate::reducer::RavoRejection::Screen) => "reject_screen",
            Some(crate::reducer::RavoRejection::Deep) => "reject_deep",
            _ => "reject_criteria",
        }
    };
    let mut map = Map::new();
    map.insert("proposalId".into(), json!(certificate.proposal_id));
    map.insert("status".into(), json!(status));
    map.insert(
        "screenScore".into(),
        json!(certificate.screen.score.unwrap_or(0)),
    );
    if let Some(deep) = certificate.deep.score {
        map.insert("deepScore".into(), json!(deep));
    }
    map.insert("missed".into(), json!(certificate.missed_criterion_ids));
    Value::Object(map)
}

fn event_value(event: &ProgressEvent) -> Value {
    match event {
        ProgressEvent::Phase { phase, round } => {
            json!({ "type": "phase", "phase": phase, "round": round })
        }
        ProgressEvent::Proposal {
            proposal_id,
            parent_id,
            repair_of,
        } => json!({
            "type": "proposal", "proposalId": proposal_id, "parentId": parent_id, "repairOf": repair_of
        }),
        ProgressEvent::Evaluation {
            proposal_id,
            certificate,
        } => json!({ "type": "evaluation", "proposalId": proposal_id, "certificate": certificate }),
        ProgressEvent::Supervisor { intervened, detail } => {
            let mut value = json!({ "type": "supervisor", "intervened": intervened });
            if let Some(detail) = detail {
                value["detail"] = json!(detail);
            }
            value
        }
        ProgressEvent::Stopped { reason } => {
            json!({ "type": "stopped", "reason": stop_name(*reason) })
        }
    }
}

impl RavoRunService {
    /// A service with no run yet.
    #[must_use]
    pub fn new(deps: RunServiceDeps) -> Self {
        Self {
            deps,
            slot: Arc::default(),
            now: Arc::new(pa_ledger::now_millis),
        }
    }

    /// Whether a run is in progress.
    #[must_use]
    pub fn running(&self) -> bool {
        lock(&self.slot).running
    }

    /// The latest run's status (`None` before the first run).
    #[must_use]
    pub fn status(&self) -> Option<Value> {
        lock(&self.slot).status.as_ref().map(Status::to_value)
    }

    /// Ask the running run to stop; `false` when none runs.
    #[must_use]
    pub fn cancel(&self) -> bool {
        let slot = lock(&self.slot);
        match (&slot.cancel, slot.running) {
            (Some(cancel), true) => {
                cancel.cancel();
                true
            }
            _ => false,
        }
    }

    fn update(&self, patch: impl FnOnce(&mut Status), emit: bool) {
        let value = {
            let mut slot = lock(&self.slot);
            let Some(status) = slot.status.as_mut() else {
                return;
            };
            patch(status);
            status.updated_at = (self.now)();
            status.to_value()
        };
        if emit {
            (self.deps.on_update)(&value);
        }
    }

    /// Start a run in the background (on the current tokio runtime);
    /// answers its id at once. The returned handle settles with the final
    /// status.
    ///
    /// # Errors
    ///
    /// [`NotStarted`] when a run is already in progress or the task is
    /// empty.
    pub fn start(
        &self,
        request: RavoRunRequest,
    ) -> Result<(String, tokio::task::JoinHandle<Value>), NotStarted> {
        if request.task.trim().is_empty() {
            return Err(NotStarted("RAVO run requires a task".to_string()));
        }
        let now = (self.now)();
        let run_id = new_run_id(now);
        let cancel = CancellationToken::new();
        {
            let mut slot = lock(&self.slot);
            if slot.running {
                let current = slot.status.as_ref().map(|status| status.run_id.clone());
                return Err(NotStarted(current.map_or_else(
                    || "a RAVO run is already in progress".to_string(),
                    |id| format!("RAVO run {id} is already in progress"),
                )));
            }
            slot.running = true;
            slot.cancel = Some(cancel.clone());
            slot.status = Some(Status {
                run_id: run_id.clone(),
                phase: RavoPhase::Idle,
                round: 0,
                repairs: 0,
                last_event: None,
                stop_reason: None,
                started_at: now,
                updated_at: now,
                candidate_id: None,
                last_certificate: None,
                error: None,
            });
        }
        let service = self.clone();
        let id = run_id.clone();
        let handle = tokio::spawn(async move {
            let outcome = service.run(&id, &request, cancel).await;
            if let Err(error) = outcome {
                service.update(
                    |status| {
                        status.phase = RavoPhase::Stopped;
                        status.error = Some(error);
                    },
                    true,
                );
            }
            {
                let mut slot = lock(&service.slot);
                slot.running = false;
                slot.cancel = None;
            }
            service.status().unwrap_or(Value::Null)
        });
        Ok((run_id, handle))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one RAVO round's phases share the checkpoint they advance; splitting would pass it between helpers used once"
    )]
    async fn run(
        &self,
        run_id: &str,
        request: &RavoRunRequest,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let scope = if request.global {
            HarnessScope::Global
        } else {
            HarnessScope::Local
        };
        let base_dir = self.deps.stores.dir(scope).clone();
        let runs_dir = base_dir.join("ravo").join("runs");
        let checkpoint_path = runs_dir.join(format!("{run_id}.json"));
        std::fs::create_dir_all(&runs_dir).map_err(|error| error.to_string())?;
        let state = load_harness_state(self.deps.stores.dir(scope), scope);
        let failures = state
            .extensions
            .get(pa_ledger::FAILURES_KEY)
            .map(pa_ledger::normalize_failure_ledger)
            .unwrap_or_default();
        let already_targeted_owned = already_targeted_fingerprints(&state);
        let already_targeted: std::collections::HashSet<&str> =
            already_targeted_owned.iter().map(String::as_str).collect();
        let recurring = recurring_failures_excluding(&failures, None, &already_targeted);
        let mut active_failure_ids: Vec<String> = Vec::new();
        let mut referee_ids: Vec<String> = Vec::new();
        for record in &recurring {
            let failure = failure_opponent_id(&record.fingerprint.id);
            if !active_failure_ids.contains(&failure) {
                active_failure_ids.push(failure);
            }
            if record.verified_replay_cases().last().is_some() {
                let referee = referee_opponent_id(&record.fingerprint.id);
                if !referee_ids.contains(&referee) {
                    referee_ids.push(referee);
                }
            }
        }
        let base_ravo = normalize_assisted_ravo_state(state.extensions.get(RAVO_KEY));
        let baseline_of = |ravo: &RavoState| {
            canonical_json(
                &serde_json::to_value(without_observed_recurrences(ravo)).unwrap_or(Value::Null),
            )
        };
        let base_baseline = baseline_of(&base_ravo);
        let mut extended = active_failure_ids.clone();
        extended.extend(referee_ids.iter().cloned());
        let initial_state = RavoState {
            opponents: ravo_extend_opponents(&base_ravo.opponents, &extended),
            ..base_ravo.clone()
        };
        let context_archive = build_context_archive(request, &state, &recurring, &initial_state);
        let context = build_bounded_context_view(&context_archive, &CONTEXT_LIMITS);
        let archive = archive::RavoArchive::new(&base_dir, "ravo/archive");
        let hooks = RunHooks {
            service: self.clone(),
            run_id: run_id.to_string(),
            scope,
            request: request.clone(),
            state: state.clone(),
            recurring: recurring.clone(),
            active_failure_ids,
            base_pool: base_ravo.opponents.clone(),
            base_baseline,
            initial_pool: initial_state.opponents.clone(),
            mirror: Mutex::new(initial_state.clone()),
            judged: Mutex::new(HashMap::new()),
            claims: Mutex::new(HashMap::new()),
            refereed: Mutex::new(HashMap::new()),
            counters: Mutex::new((0, 0)),
            rejected_since_commit: Mutex::new(0),
            checkpoint_path: checkpoint_path.clone(),
            cancel: cancel.clone(),
        };
        let token_budget = request.token_budget.unwrap_or(RAVO_RUN_TOKEN_BUDGET);
        let options = ControllerOptions {
            run_id: run_id.to_string(),
            context,
            initial_state,
            reducer_config: RAVO_DEFAULT_CONFIG,
            archive: &archive,
            error_budget: empty_error_budget(),
            max_rounds: request.max_rounds.unwrap_or(RAVO_RUN_MAX_ROUNDS),
            max_repairs: request.max_repairs.unwrap_or(RAVO_RUN_MAX_REPAIRS),
            deadline: request
                .deadline_ms
                .map_or(RAVO_RUN_DEADLINE, Duration::from_millis),
            token_budget,
            reservation_per_call: RESERVATION_PER_CALL.min(token_budget / 8).max(1),
            cancel: cancel.clone(),
        };
        let result = match run_ravo_controller(&options, &hooks).await {
            Ok(result) => result,
            Err(error) if !cancel.is_cancelled() => return Err(error),
            Err(_) => {
                self.update(
                    |status| {
                        status.phase = RavoPhase::Stopped;
                        status.stop_reason = Some(RavoStopReason::Cancelled);
                        status.last_event =
                            Some(json!({ "type": "stopped", "reason": "cancelled" }));
                    },
                    true,
                );
                return Ok(());
            }
        };
        if result.reason == RavoStopReason::Accepted {
            let _ = std::fs::remove_file(&checkpoint_path);
        }
        let reason = result.reason;
        let checkpoint = result.checkpoint;
        self.update(
            |status| {
                status.phase = if reason == RavoStopReason::Accepted {
                    RavoPhase::Accepted
                } else {
                    RavoPhase::Stopped
                };
                status.stop_reason = Some(reason);
                status.round = checkpoint.round;
                status.repairs = checkpoint.repairs;
                status.last_event = Some(json!({ "type": "stopped", "reason": stop_name(reason) }));
                if let Some(candidate) = &checkpoint.candidate {
                    status.candidate_id = Some(candidate.id.clone());
                }
            },
            true,
        );
        Ok(())
    }
}

fn new_run_id(now_millis: u64) -> String {
    let stamp: String = pa_ledger::iso_from_millis(now_millis)
        .chars()
        .filter(char::is_ascii_digit)
        .take(14)
        .collect();
    let nonce = sha256_hex(&format!(
        "{now_millis}:{}:{:?}",
        std::process::id(),
        std::time::SystemTime::now()
    ));
    format!("ravo_{stamp}_{}", &nonce[..8])
}

/// The dormant entries leave the run's harness overview too (TS
/// `formatHarnessStateForPrompt`).
fn overview(state: &HarnessState) -> String {
    format_harness_state_for_prompt(
        state,
        &HarnessStatePromptOptions {
            include_ipython_examples: Some(false),
            include_shell_examples: false,
            adjustment: Some(crate::feature::dormant_adjustment(state)),
            ..HarnessStatePromptOptions::default()
        },
    )
}

fn summary_of(artifact: &Value) -> String {
    artifact
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("(no summary)")
        .to_string()
}

fn build_context_archive(
    request: &RavoRunRequest,
    state: &HarnessState,
    recurring: &[FailureRecord],
    ravo: &RavoState,
) -> ContextArchive {
    let scope_policy = if request.global {
        "Scope: global. Only stable cross-session lessons, durable user preferences, reusable skills/subagents, or project-qualified facts."
    } else {
        "Scope: local. Session progress and coordination facts for this session only. Record a transient condition (an open blocker, a pending rename, a service not yet registered) only together with how to re-check it, and update or delete it once it changes."
    };
    let constraint = |id: &str, text: String| ContextAtom {
        id: id.to_string(),
        kind: ContextAtomKind::Constraint,
        text,
    };
    let mut task = vec![request.task.trim().to_string()];
    if let Some(instructions) = &request.instructions {
        task.push(format!("Instructions: {}", instructions.trim()));
    }
    ContextArchive {
        current_task: ContextAtom {
            id: "task".to_string(),
            kind: ContextAtomKind::CurrentTask,
            text: task.join("\n"),
        },
        champion: ravo.lineage.last().map(|champion| ContextAtom {
            id: format!("champion:{}", champion.proposal_id),
            kind: ContextAtomKind::Champion,
            text: format!(
                "Current champion {} (score {}): {}",
                champion.proposal_id,
                champion.score,
                summary_of(&champion.artifact)
            ),
        }),
        constraints: vec![
            constraint("scope-policy", scope_policy.to_string()),
            constraint("harness-overview", overview(state)),
            constraint(
                "failure-ledger",
                format!(
                    "Recurring failures (opponent criteria failure:<fingerprint>):\n{}",
                    format_failure_ledger_for_prompt(recurring, 12)
                ),
            ),
        ],
    }
}

const PROPOSAL_SHAPE: &str = r#"{
  "summary": "one line",
  "rationale": "why, citing concrete evidence",
  "expectedOutcome": "one line",
  "addressedFingerprints": ["recurring failure fingerprint ids this proposal genuinely fixes"],
  "edits": [{ "action": "create|update|delete", "kind": "prompt|memory|skill|subagent", "id": "existing id (update/delete)", "title": "...", "content": "...", "path": "area/topic", "reference": { "type": "python", "import": "module", "callable": "fn" }, "arguments": {}, "reason": "..." }]
}
Rules: cite evidence for every edit; keep edits minimal and non-duplicating; skill edits need a python reference and arguments; never edit base_system_prompt; an empty edits list is a non-candidate."#;

const JUDGE_HEADER: &str = r#"# RAVO judge
You are the RAVO deep evaluator for Prime Agent's /refine subsystem. Score a proposed continual-harness refinement against the evidence. Judge the QUALITY OF THE RESULTING HARNESS STATE, not prose style.
Each criterion below is an opponent; list the ids the proposal fails in "failedCriteria". A recurring failure counts as addressed only if the edits would plausibly prevent that exact failure from recurring; never list a fingerprint the proposal merely mentions, and never one whose failure is outside the harness's control (a provider outage, a user denial, a flaky network) -- but a fix that stops the harness from calling a tool that is unavailable, unregistered, or erroring (by routing to a working alternative) does address the fingerprint, because the outage is uncontrollable while the repeated doomed call is not. A fingerprint marked replay=verified is re-executed after you answer when a skill the proposal writes imports the module its replay case probes, so a claim on one whose failure has not actually stopped loses the gate.
"verdict" is your decision on the deep gate: "pass" if this candidate is at least as good a harness state as the current champion, "fail" if it is worse, "abstain" if the evidence given cannot decide. A non-pass verdict rejects the candidate whatever it scored."#;

fn format_feedback(feedback: &DiagnosticFeedback) -> String {
    let mut lines = vec![format!("rejection: {}", feedback.rejection)];
    for finding in &feedback.findings {
        let status = serde_json::to_value(finding.status)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default();
        lines.push(format!(
            "- {} [{status}]: {}",
            finding.source, finding.detail
        ));
    }
    lines.join("\n")
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// A judge call's memoized outcome: the verdict, or (status, error).
type JudgeOutcome = Result<JudgeVerdict, (String, String)>;

/// The judge's reply.
#[derive(Debug, Clone, PartialEq, Eq)]
struct JudgeVerdict {
    verdict: GateStatus,
    score: u64,
    failed_criteria: Vec<String>,
    addressed_fingerprints: Vec<String>,
    rationale: String,
}

fn validate_judge(value: &Value) -> Result<JudgeVerdict, String> {
    let record = object(value);
    let raw = match record.get("score") {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|score| score.is_finite())
    .ok_or_else(|| "judge output requires a numeric score".to_string())?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the score is finite, rounded and clamped to [0, 100] before the cast"
    )]
    let score = js_round(raw).clamp(0.0, 100.0) as u64;
    let verdict_value = match record.get("verdict") {
        None | Some(Value::Null) => record.get("status"),
        some => some,
    };
    Ok(JudgeVerdict {
        verdict: parse_judge_verdict(verdict_value),
        score,
        failed_criteria: string_list(record.get("failedCriteria")),
        addressed_fingerprints: string_list(record.get("addressedFingerprints")),
        rationale: record
            .get("rationale")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

/// The implement/repair output as the run's artifact: the normalized
/// proposal plus `addressedFingerprints` (TS `validateArtifact`).
///
/// The top-level `addressedFingerprints` is the UNION of the proposal's
/// per-edit `targetsFingerprints` (hoisted by `proposal_artifact`) and any
/// top-level `addressedFingerprints` the model wrote. The previous shape
/// let the model's unverified top-level list OVERRIDE the hoisted union,
/// which is what [`project_trust_loop_fix`]'s Gap 5 flagged — a bluff
/// citation on the top level could open a trust window on a fingerprint
/// no edit actually targets. Unioning instead keeps the stricter hoist
/// signal while preserving model citations the hoist missed.
fn validate_artifact(value: &Value) -> Result<Value, String> {
    let record = object(value);
    if !record.get("edits").is_some_and(Value::is_array) {
        return Err("proposal output requires an edits array".to_string());
    }
    let proposal = normalize_refinement_proposal(value);
    let mut artifact = crate::gate::proposal_artifact(&proposal);
    // Union hoisted tfs (`proposal_artifact`'s output) with the model's
    // own top-level `addressedFingerprints` in a stable, deduped order.
    let hoisted: BTreeSet<String> = artifact
        .get("addressedFingerprints")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let top_level: Vec<String> = string_list(record.get("addressedFingerprints"));
    let mut union = hoisted;
    union.extend(top_level);
    if let Some(map) = artifact.as_object_mut() {
        if union.is_empty() {
            map.remove("addressedFingerprints");
        } else {
            map.insert(
                "addressedFingerprints".into(),
                json!(union.into_iter().collect::<Vec<_>>()),
            );
        }
    }
    Ok(artifact)
}

fn proposal_of(artifact: &Value) -> RefinementProposal {
    normalize_refinement_proposal(artifact)
}

fn addressed_fingerprints_of(artifact: &Value) -> Vec<String> {
    string_list(artifact.get("addressedFingerprints"))
}

/// The run's hooks into the controller.
struct RunHooks {
    service: RavoRunService,
    run_id: String,
    scope: HarnessScope,
    request: RavoRunRequest,
    /// The target store as the run read it.
    state: HarnessState,
    recurring: Vec<FailureRecord>,
    active_failure_ids: Vec<String>,
    base_pool: RavoOpponentPool,
    base_baseline: String,
    initial_pool: RavoOpponentPool,
    /// The controller's reducer state, replayed by the commit gate.
    mirror: Mutex<RavoState>,
    /// One judge call per proposal.
    judged: Mutex<HashMap<String, JudgeOutcome>>,
    /// The fingerprints the judge credited, per proposal.
    claims: Mutex<HashMap<String, Vec<String>>>,
    /// One referee pass per proposal.
    refereed: Mutex<HashMap<String, HashMap<String, RefereeVerdict>>>,
    /// (proposals, plans) minted.
    counters: Mutex<(u64, u64)>,
    rejected_since_commit: Mutex<u64>,
    checkpoint_path: PathBuf,
    cancel: CancellationToken,
}

/// Parse a `ravo.run` payload (TS `parseRavoRunPayload`).
///
/// # Errors
///
/// The TS messages for a missing task and malformed fields; `arc_agi` is
/// refused: the ARC-AGI evaluator is benchmark code outside the product.
pub fn parse_ravo_run_payload(payload: &Value) -> Result<RavoRunRequest, String> {
    let task = payload
        .get("task")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|task| !task.is_empty())
        .ok_or_else(|| "ravo.run task must be a non-empty string".to_string())?;
    let instructions = match payload.get("instructions") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().to_string()).filter(|text| !text.is_empty()),
        Some(_) => return Err("ravo.run instructions must be a string when provided".to_string()),
    };
    let global = match payload.get("global") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("ravo.run global must be a boolean when provided".to_string()),
    };
    let positive = |key: &str| -> Result<Option<u64>, String> {
        match payload.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .filter(|value| *value >= 1)
                .map(Some)
                .ok_or_else(|| format!("ravo.run {key} must be a positive integer when provided")),
        }
    };
    if !matches!(payload.get("arc_agi"), None | Some(Value::Null)) {
        return Err(
            "ravo.run arc_agi is not available: the ARC-AGI evaluator is not part of this build"
                .to_string(),
        );
    }
    Ok(RavoRunRequest {
        task: task.to_string(),
        instructions,
        global,
        max_rounds: positive("max_rounds")?,
        max_repairs: positive("max_repairs")?,
        deadline_ms: positive("deadline_ms")?,
        token_budget: positive("token_budget")?,
    })
}

#[cfg(test)]
mod validate_artifact_tests {
    use serde_json::{Value, json};

    use super::validate_artifact;

    /// Gap 5 regression: per-edit `targetsFingerprints` hoisted by
    /// `proposal_artifact` AND a disjoint model-provided top-level
    /// `addressedFingerprints` both end up on the committed artifact.
    /// The previous shape let the model's unverified top-level list
    /// OVERRIDE the hoist, which could open a trust window on a
    /// fingerprint no edit actually targets.
    #[test]
    fn addressed_fingerprints_unions_per_edit_tfs_with_top_level() {
        let proposal = json!({
            "summary": "s",
            "rationale": "r",
            "expectedOutcome": "e",
            "edits": [
                {
                    "action": "create",
                    "kind": "memory",
                    "title": "Fix note",
                    "content": "Addresses this failure.",
                    "targetsFingerprints": ["cafef00d12345678"],
                }
            ],
            "addressedFingerprints": ["deadbeefdeadbeef"],
        });
        let artifact = validate_artifact(&proposal).unwrap();
        let addressed: Vec<String> = artifact
            .get("addressedFingerprints")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        assert!(
            addressed.contains(&"cafef00d12345678".to_string()),
            "per-edit hoist kept"
        );
        assert!(
            addressed.contains(&"deadbeefdeadbeef".to_string()),
            "top-level model citation preserved"
        );
        assert_eq!(addressed.len(), 2, "sorted + deduped union");
    }

    /// No per-edit tfs and no top-level addressed → the key is ABSENT,
    /// not an empty array (an empty-claim window should never open).
    #[test]
    fn addressed_fingerprints_absent_when_neither_source_cites_any() {
        let proposal = json!({
            "summary": "s",
            "rationale": "r",
            "expectedOutcome": "e",
            "edits": [
                {
                    "action": "create",
                    "kind": "memory",
                    "title": "Fix note",
                    "content": "Addresses this failure.",
                }
            ],
        });
        let artifact = validate_artifact(&proposal).unwrap();
        assert!(
            artifact.get("addressedFingerprints").is_none(),
            "absent, not an empty array"
        );
    }

    /// Overlap between per-edit tfs and model top-level dedupes.
    #[test]
    fn addressed_fingerprints_dedupes_overlap() {
        let proposal = json!({
            "summary": "s",
            "rationale": "r",
            "expectedOutcome": "e",
            "edits": [
                {
                    "action": "create",
                    "kind": "memory",
                    "title": "Fix note",
                    "content": "Addresses this failure.",
                    "targetsFingerprints": ["abc12345abc12345"],
                }
            ],
            "addressedFingerprints": ["abc12345abc12345"],
        });
        let artifact = validate_artifact(&proposal).unwrap();
        let addressed: Vec<String> = artifact
            .get("addressedFingerprints")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        assert_eq!(addressed, vec!["abc12345abc12345".to_string()]);
    }
}
