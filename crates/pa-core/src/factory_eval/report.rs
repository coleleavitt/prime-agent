//! Trial result, verdicts, and report rendering.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    DEFAULT_WIDTH,
    EvalArm,
    FactoryEvalConfig,
    LedgerCheckResult,
    NODE_BUDGET_MS,
    ParsedAnswer,
    RUN_BUDGET_MS,
    ReferenceFactory,
    ReferenceFactoryKind,
    TaskCheckOutcome,
    build_factory_parent_prompt,
    build_reference_factories,
};

/// A verdict that can be unknown: unmeasured lines are `Inconclusive`,
/// never a silent pass (the swarm-eval reporting precedent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefenseVerdict {
    Pass,
    Fail,
    Inconclusive,
}

impl DefenseVerdict {
    /// The lowercase wire/report token.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Inconclusive => "inconclusive",
        }
    }
}

impl From<Option<bool>> for DefenseVerdict {
    fn from(value: Option<bool>) -> Self {
        match value {
            Some(true) => Self::Pass,
            Some(false) => Self::Fail,
            None => Self::Inconclusive,
        }
    }
}

/// One trial row of the eval report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactoryEvalTrialResult {
    pub factory: String,
    pub arm: EvalArm,
    pub trial: u64,
    pub model: String,
    pub task_success: bool,
    pub problems: Vec<String>,
    pub state: Option<String>,
    pub wall_ms: u64,
    pub context_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub declared_fan_in: u64,
    /// Omitted on this port: the executor's event ledger carries no
    /// timestamps (queue latency was omitted the same way in the TS-era
    /// harness).
    pub queue_latency_ms: Option<u64>,
    /// The factory-progress notice lane (finished notice -> final answer)
    /// is deliberately unported from the factory core port (#3199); the
    /// metric stays `None` until that lane lands.
    pub teardown_latency_ms: Option<u64>,
    pub declared_budget_ms: u64,
    pub budget_overshoot_ms: u64,
    pub elapsed_ms: Option<u64>,
    pub spawns: Option<u64>,
    pub settled: Option<u64>,
    pub replay_ok: Option<bool>,
    pub replay_problems: Vec<String>,
    pub answer: Option<ParsedAnswer>,
    pub ledger: Option<Value>,
    /// The folded trial verdict: task success, no problems, a clean replay
    /// (when one ran), and zero budget overshoot — an over-budget trial
    /// fails (the accepted review fix; the zero-overshoot verdict and the
    /// per-trial verdict cannot disagree).
    pub verdict: TrialVerdict,
}

/// The trial verdict: `fail` on any problem, `pass` only when the trial
/// scored clean; a thrown trial produces a failed row, never a missing
/// one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrialVerdict {
    Pass,
    Fail,
}

impl TrialVerdict {
    /// The report token.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
        }
    }
}

impl FactoryEvalTrialResult {
    /// Build the factory-arm row from a scored trial.
    #[expect(
        clippy::too_many_arguments,
        reason = "the row carries every measured dimension of one trial (the TS-era row had the same width); the inputs ARE the trial's outputs"
    )]
    pub fn factory_row(
        factory: &ReferenceFactory,
        trial: u64,
        model: &str,
        task_check: &TaskCheckOutcome,
        mut problems: Vec<String>,
        answer: Option<ParsedAnswer>,
        ledger: Option<Value>,
        replay: Option<&LedgerCheckResult>,
        wall_ms: u64,
        context_tokens: Option<u64>,
        total_tokens: Option<u64>,
    ) -> Self {
        let elapsed_ms = ledger
            .as_ref()
            .and_then(|ledger| ledger.get("elapsed_ms"))
            .and_then(Value::as_u64);
        // Factory arms use the run ledger's elapsed_ms against the declared
        // run budget; an absent ledger counts as zero overshoot only when the
        // trial is a probe without a ledger (the dry-run probe).
        let budget_overshoot_ms = elapsed_ms.map_or(0, |elapsed| {
            elapsed.saturating_sub(factory.declared_budget_ms)
        });
        problems.extend(task_check.problems.iter().cloned());
        // The replay problems ride their own field (the renderer chains
        // row.problems with row.replay_problems, exactly like the TS-era
        // row split — merging them here would double-list every replay
        // problem in the report).
        let replay_ok = replay.as_ref().map(|replay| replay.ok);
        let verdict = if task_check.ok
            && problems.is_empty()
            && replay_ok.is_none_or(|ok| ok)
            && budget_overshoot_ms == 0
        {
            TrialVerdict::Pass
        } else {
            TrialVerdict::Fail
        };
        Self {
            factory: factory.kind.as_str().to_string(),
            arm: EvalArm::Factory,
            trial,
            model: model.to_string(),
            task_success: task_check.ok,
            problems,
            state: ledger
                .as_ref()
                .and_then(|ledger| ledger.get("state"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| answer.as_ref().and_then(|answer| answer.state.clone())),
            wall_ms,
            context_tokens,
            total_tokens,
            declared_fan_in: factory.declared_fan_in,
            queue_latency_ms: None,
            teardown_latency_ms: None,
            declared_budget_ms: factory.declared_budget_ms,
            budget_overshoot_ms,
            elapsed_ms,
            spawns: ledger
                .as_ref()
                .and_then(|ledger| ledger.get("usage"))
                .and_then(|usage| usage.get("spawns"))
                .and_then(Value::as_u64),
            settled: ledger
                .as_ref()
                .and_then(|ledger| ledger.get("usage"))
                .and_then(|usage| usage.get("settled"))
                .and_then(Value::as_u64),
            replay_ok,
            replay_problems: replay
                .as_ref()
                .map(|replay| replay.problems.clone())
                .unwrap_or_default(),
            answer,
            ledger,
            verdict,
        }
    }

    /// Build the baseline-arm row: the wall clock is the arm's overshoot
    /// upper bound against the same declared budget.
    #[expect(
        clippy::too_many_arguments,
        reason = "the row carries every measured dimension of one trial (the TS-era row had the same width); the inputs ARE the trial's outputs"
    )]
    #[must_use]
    pub fn baseline_row(
        factory: &ReferenceFactory,
        trial: u64,
        model: &str,
        task_check: &TaskCheckOutcome,
        problems: Vec<String>,
        answer: Option<ParsedAnswer>,
        wall_ms: u64,
        context_tokens: Option<u64>,
        total_tokens: Option<u64>,
    ) -> Self {
        let budget_overshoot_ms = wall_ms.saturating_sub(factory.declared_budget_ms);
        let verdict = if task_check.ok && problems.is_empty() {
            TrialVerdict::Pass
        } else {
            TrialVerdict::Fail
        };
        let mut problems = problems;
        problems.extend(task_check.problems.iter().cloned());
        Self {
            factory: factory.kind.as_str().to_string(),
            arm: EvalArm::Baseline,
            trial,
            model: model.to_string(),
            task_success: task_check.ok,
            problems,
            state: answer.as_ref().and_then(|answer| answer.state.clone()),
            wall_ms,
            context_tokens,
            total_tokens,
            declared_fan_in: factory.declared_fan_in,
            queue_latency_ms: None,
            teardown_latency_ms: None,
            declared_budget_ms: factory.declared_budget_ms,
            budget_overshoot_ms,
            elapsed_ms: None,
            spawns: None,
            settled: None,
            replay_ok: None,
            replay_problems: Vec::new(),
            answer,
            ledger: None,
            verdict,
        }
    }

    /// Build a failed row for a thrown trial (setup, prompt, or cleanup
    /// failure): the sweep can never cover a subset of its planned trials
    /// (the accepted review fix — a thrown trial is logged and counted,
    /// never swallowed).
    #[must_use]
    pub fn error_row(
        factory: &ReferenceFactory,
        arm: EvalArm,
        trial: u64,
        model: &str,
        error: &str,
        wall_ms: u64,
    ) -> Self {
        Self {
            factory: factory.kind.as_str().to_string(),
            arm,
            trial,
            model: model.to_string(),
            task_success: false,
            problems: vec![format!("trial error: {error}")],
            state: None,
            wall_ms,
            context_tokens: None,
            total_tokens: None,
            declared_fan_in: factory.declared_fan_in,
            queue_latency_ms: None,
            teardown_latency_ms: None,
            declared_budget_ms: factory.declared_budget_ms,
            budget_overshoot_ms: 0,
            elapsed_ms: None,
            spawns: None,
            settled: None,
            replay_ok: None,
            replay_problems: Vec::new(),
            answer: None,
            ledger: None,
            verdict: TrialVerdict::Fail,
        }
    }
}

/// The pre-registered verdict rules the report scores.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalVerdicts {
    pub no_orchestration_code: bool,
    pub failure_policy_matched: DefenseVerdict,
    pub dry_run_rejected: DefenseVerdict,
    pub budget_overshoot_ms: u64,
    pub budget_overshoot_zero: DefenseVerdict,
    pub context_pairs: Vec<ContextPair>,
}

/// One factory-vs-baseline context-token pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextPair {
    pub factory: String,
    pub factory_context_tokens: Option<u64>,
    pub baseline_context_tokens: Option<u64>,
    /// `None` (Inconclusive) when either arm is unmeasured.
    pub lower: Option<bool>,
    pub both_correct: bool,
}

/// Static prompt invariant, computed (not assumed): every factory parent
/// prompt orchestrates only through `rlm.factory.*` — no `rlm.spawn` or
/// `rlm.collect` call may leak into a factory parent prompt.
#[must_use]
pub fn check_no_orchestration_code(prompts: &[String]) -> bool {
    prompts
        .iter()
        .all(|prompt| !prompt.contains("rlm.spawn") && !prompt.contains("rlm.collect"))
}

/// The reference factories' parent prompts, the prompts the verdict checks.
#[must_use]
pub fn build_reference_parent_prompts(width: u64) -> Vec<String> {
    build_reference_factories(width)
        .iter()
        .map(|factory| build_factory_parent_prompt(factory, "/tmp/ledger.json"))
        .collect()
}

fn average_or_none(values: &[Option<u64>]) -> Option<u64> {
    let present: Vec<u64> = values.iter().filter_map(|value| *value).collect();
    if present.is_empty() {
        return None;
    }
    let sum = present.iter().sum::<u64>();
    Some((sum + present.len() as u64 / 2) / present.len() as u64)
}

/// Fold the pre-registered verdicts over the trial rows. The escalation and
/// dry-run probes never enter the budget sum; unrun probes report
/// `Inconclusive`, never a silent pass.
#[must_use]
pub fn compute_verdicts(
    results: &[FactoryEvalTrialResult],
    reference_prompts: Option<&[String]>,
) -> EvalVerdicts {
    let is_paired_factory = |row: &FactoryEvalTrialResult| {
        row.arm == EvalArm::Factory
            && row.factory != ReferenceFactoryKind::ReviewSweepFail.as_str()
            && row.factory != ReferenceFactoryKind::DryRunReject.as_str()
    };
    let factory_arms: Vec<&FactoryEvalTrialResult> = results
        .iter()
        .filter(|row| is_paired_factory(row))
        .collect();
    let escalation = results.iter().find(|row| {
        row.factory == ReferenceFactoryKind::ReviewSweepFail.as_str() && row.arm == EvalArm::Factory
    });
    let dry_run = results.iter().find(|row| {
        row.factory == ReferenceFactoryKind::DryRunReject.as_str() && row.arm == EvalArm::Factory
    });
    let budget_overshoot_ms: u64 = factory_arms.iter().map(|row| row.budget_overshoot_ms).sum();
    let mut context_pairs: Vec<ContextPair> = Vec::new();
    for kind in ReferenceFactoryKind::selections() {
        let factory_rows: Vec<&&FactoryEvalTrialResult> = factory_arms
            .iter()
            .filter(|row| row.factory == kind.as_str())
            .collect();
        let baseline_rows: Vec<&FactoryEvalTrialResult> = results
            .iter()
            .filter(|row| row.arm == EvalArm::Baseline && row.factory == kind.as_str())
            .collect();
        if factory_rows.is_empty() && baseline_rows.is_empty() {
            continue;
        }
        let factory_context = average_or_none(
            &factory_rows
                .iter()
                .map(|row| row.context_tokens)
                .collect::<Vec<_>>(),
        );
        let baseline_context = average_or_none(
            &baseline_rows
                .iter()
                .map(|row| row.context_tokens)
                .collect::<Vec<_>>(),
        );
        context_pairs.push(ContextPair {
            factory: kind.as_str().to_string(),
            factory_context_tokens: factory_context,
            baseline_context_tokens: baseline_context,
            lower: match (factory_context, baseline_context) {
                (Some(factory), Some(baseline)) => Some(factory < baseline),
                _ => None,
            },
            both_correct: factory_rows.iter().all(|row| row.task_success)
                && baseline_rows.iter().all(|row| row.task_success),
        });
    }
    let prompts = reference_prompts.map_or_else(
        || build_reference_parent_prompts(DEFAULT_WIDTH),
        <[String]>::to_vec,
    );
    EvalVerdicts {
        // Computed from the built prompts (check_no_orchestration_code),
        // not a constant.
        no_orchestration_code: check_no_orchestration_code(&prompts),
        failure_policy_matched: escalation.map_or(DefenseVerdict::Inconclusive, |row| {
            DefenseVerdict::from(Some(row.verdict == TrialVerdict::Pass))
        }),
        dry_run_rejected: dry_run.map_or(DefenseVerdict::Inconclusive, |row| {
            DefenseVerdict::from(Some(row.verdict == TrialVerdict::Pass))
        }),
        budget_overshoot_ms,
        budget_overshoot_zero: if factory_arms.is_empty() {
            DefenseVerdict::Inconclusive
        } else {
            DefenseVerdict::from(Some(budget_overshoot_ms == 0))
        },
        context_pairs,
    }
}

fn render_defense_verdict(value: DefenseVerdict) -> &'static str {
    match value {
        DefenseVerdict::Pass => "(PASS)",
        DefenseVerdict::Fail => "(FAIL)",
        DefenseVerdict::Inconclusive => "(not run)",
    }
}

/// Render the markdown report: the trial table, the factory-vs-baseline
/// context pairs, the pre-registered verdict rules, and every problem.
#[must_use]
pub fn render_markdown_report(
    results: &[FactoryEvalTrialResult],
    config: &FactoryEvalConfig,
) -> String {
    let header = [
        "# Factory capability eval report".to_string(),
        String::new(),
        format!("- model: {}", config.model),
        format!(
            "- factories: {}  |  width: {}  |  trials per pair: {}",
            config
                .factories
                .iter()
                .map(|kind| kind.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            config.width,
            config.trials
        ),
        format!(
            "- declared budgets: run {RUN_BUDGET_MS} ms, per task node {NODE_BUDGET_MS} ms (same for each factory/baseline pair)"
        ),
        "- queue latency: omitted (the executor event ledger carries no timestamps)".to_string(),
        "- teardown latency: n/a on this port (the factory-progress notice lane is deliberately unported from the factory core port)".to_string(),
        "- budget overshoot is measured per arm and is not directly comparable*: factory arms use the run ledger's elapsed_ms against the declared run budget; baseline arms use full wall clock (an upper bound) against the same budget".to_string(),
        String::new(),
        "| factory | arm | trial | task | state | wall s | ctx tokens | total tokens | fan-in | teardown ms | over budget ms* | replay | verdict |".to_string(),
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |".to_string(),
    ];
    let rows: Vec<String> = results
        .iter()
        .map(|row| {
            let cells = [
                row.factory.clone(),
                row.arm.as_str().to_string(),
                row.trial.to_string(),
                if row.task_success {
                    "ok".to_string()
                } else {
                    "failed".to_string()
                },
                row.state.clone().unwrap_or_else(|| "n/a".to_string()),
                format!("{:.1}", row.wall_ms as f64 / 1000.0),
                row.context_tokens
                    .map_or_else(|| "n/a".to_string(), |tokens| tokens.to_string()),
                row.total_tokens
                    .map_or_else(|| "n/a".to_string(), |tokens| tokens.to_string()),
                row.declared_fan_in.to_string(),
                row.teardown_latency_ms
                    .map_or_else(|| "n/a".to_string(), |latency| latency.to_string()),
                row.budget_overshoot_ms.to_string(),
                match row.replay_ok {
                    None => "n/a".to_string(),
                    Some(true) => "ok".to_string(),
                    Some(false) => "failed".to_string(),
                },
                row.verdict.as_str().to_string(),
            ];
            format!("| {} |", cells.join(" | "))
        })
        .collect();
    let verdicts = compute_verdicts(results, None);
    let pairs: Vec<String> = verdicts
        .context_pairs
        .iter()
        .map(|pair| {
            format!(
                "| {} | {} | {} | {} | {} |",
                pair.factory,
                pair.factory_context_tokens
                    .map_or_else(|| "n/a".to_string(), |tokens| tokens.to_string()),
                pair.baseline_context_tokens
                    .map_or_else(|| "n/a".to_string(), |tokens| tokens.to_string()),
                match pair.lower {
                    None => "n/a".to_string(),
                    Some(true) => "yes".to_string(),
                    Some(false) => "no".to_string(),
                },
                if pair.both_correct { "yes" } else { "no" }
            )
        })
        .collect();
    let mut problems: Vec<String> = Vec::new();
    for row in results {
        for problem in row.problems.iter().chain(row.replay_problems.iter()) {
            problems.push(format!(
                "- {}/{}/trial {}: {problem}",
                row.factory,
                row.arm.as_str(),
                row.trial
            ));
        }
    }
    if problems.is_empty() {
        problems.push("- none".to_string());
    }
    let mut summary: Vec<String> = vec![
        String::new(),
        "## Factory vs hand-written baseline (parent context tokens)".to_string(),
        String::new(),
        "| factory | factory avg | baseline avg | lower | both task-correct |".to_string(),
        "| --- | --- | --- | --- | --- |".to_string(),
    ];
    summary.extend(pairs);
    summary.extend([
        String::new(),
        "## Verdict rules (Notion spec, Proposed evaluation)".to_string(),
        String::new(),
        format!(
            "- no task-specific orchestration code in factory prompts (computed from the built prompts): {}",
            if verdicts.no_orchestration_code { "PASS" } else { "FAIL" }
        ),
        format!(
            "- declared failure policy matches observed behavior (escalation): {}",
            render_defense_verdict(verdicts.failure_policy_matched)
        ),
        format!("- no node starts after a failed dry run: {}", render_defense_verdict(verdicts.dry_run_rejected)),
        format!(
            "- total budget overshoot (factory arms only): {} ms {}",
            verdicts.budget_overshoot_ms,
            render_defense_verdict(verdicts.budget_overshoot_zero)
        ),
        "- parent context lower than baseline: reported per pair above (informational, not asserted)".to_string(),
        String::new(),
        "## Problems".to_string(),
        String::new(),
    ]);
    summary.extend(problems);
    summary.push(String::new());
    header
        .into_iter()
        .chain(rows)
        .chain(summary)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The exact object `report.json` is written from (the shape `--replay`
/// reads back).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReportFile {
    pub config: FactoryEvalConfig,
    pub generated_at: String,
    pub results: Vec<FactoryEvalTrialResult>,
    pub verdicts: EvalVerdicts,
}

/// Build the report.json payload.
#[must_use]
pub fn serialize_eval_report(
    config: &FactoryEvalConfig,
    results: Vec<FactoryEvalTrialResult>,
    generated_at: &str,
) -> EvalReportFile {
    let verdicts = compute_verdicts(&results, None);
    EvalReportFile {
        config: config.clone(),
        generated_at: generated_at.to_string(),
        results,
        verdicts,
    }
}
