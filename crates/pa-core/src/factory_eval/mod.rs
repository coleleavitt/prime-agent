//! Factory capability eval harness: reference machines, prompt pairing,
//! ledger replay, verdicts, and reporting.
//!
//! Port of the TS-era factory capability eval (`packages/coding-agent/
//! scripts/factory-eval.ts`, PR #2402): the deterministic half of a
//! real-token harness that runs the factory capability layer against live
//! sessions. The driver lives in `crates/pa-daemon/src/bin/factory-eval.rs`
//! (it spawns a dedicated supervisor, seeds this module's factory specs into
//! the harness store, runs factory-vs-baseline trial pairs, and writes the
//! reports this module renders); the unit battery in
//! [`crate::factory_eval::tests`] covers every deterministic piece (spec
//! shapes, prompt invariants, the ANSWER parser, the task-success
//! checkers, the replay checker, the verdicts, the report renderer, and
//! the CLI parsing) so no test needs a live model.
//!
//! The evaluation itself follows the Notion spec's "Proposed evaluation":
//! each reference factory runs against a hand-written manual-orchestration
//! baseline (identical topology, inputs, model, and declared budget) and
//! the report scores the pre-registered verdicts — no task-specific
//! orchestration code in the factory prompts (computed from the built
//! prompts, not assumed), the declared failure policy matching observed
//! behavior (an escalation probe), no node starting after a failed dry run
//! (a broken-spec probe), and zero total budget overshoot over the factory
//! arms. Parent-context comparison against the baseline is reported per
//! pair, informational only. Unknown/unmeasured verdicts are their own
//! class (`Inconclusive`), never a silent pass — the swarm-eval reporting
//! precedent (#3185) this port follows.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

mod args;
mod kernel_python;
mod replay;
mod report;
mod task_check;

pub use args::{EvalArgsError, FactoryEvalConfig, parse_eval_args};
pub use kernel_python::{
    FACTORY_KERNEL_VENV_RECIPE,
    FactoryKernelPython,
    resolve_factory_kernel_python,
};
pub use replay::{
    KNOWN_FACTORY_EVENT_KINDS,
    LedgerCheckResult,
    ReplayLedgerOutcome,
    ReplayOutcome,
    check_replay_ledger,
    run_replay_checks,
};
pub use report::{
    ContextPair,
    DefenseVerdict,
    EvalReportFile,
    EvalVerdicts,
    FactoryEvalTrialResult,
    TrialVerdict,
    build_reference_parent_prompts,
    check_no_orchestration_code,
    compute_verdicts,
    render_markdown_report,
    serialize_eval_report,
};
pub use task_check::{EvalArm, TaskCheckOutcome, check_task_success};

/// Per-node wall-clock budget (admission to settlement) declared on every
/// task node.
pub const NODE_BUDGET_MS: u64 = 240_000;
/// Whole-run wall-clock budget declared on every reference factory.
pub const RUN_BUDGET_MS: u64 = 900_000;
/// The review sweep's foreach bound.
pub const REVIEW_FOREACH_MAX: u64 = 8;
/// Default builder width.
pub const DEFAULT_WIDTH: u64 = 6;
/// Largest builder width (clamped).
pub const MAX_WIDTH: u64 = 12;
/// The resident watcher's hold-open sleep (seconds): a resident child stays
/// alive after the declarative work settles until `rlm.factory.stop`.
pub const RESIDENT_WATCHER_SLEEP_SECONDS: u64 = 900;
/// Marker the monitoring resident sends before idling.
pub const MERGE_READY_MARKER: &str = "MERGE-READY";
/// The resident watcher's wake marker.
pub const WATCHER_MARKER: &str = "swr-marker";
/// Task chain markers for the resident-watcher reference.
pub const TASK_MARKER_A: &str = "swt-1";
pub const TASK_MARKER_B: &str = "swt-2";
/// The default model selector (the TS-era driver default).
pub const DEFAULT_MODEL: &str = "prime-inference/internal/glm-5.2-fast";

/// The builder marker for node `index` (1-based).
#[must_use]
pub fn builder_marker(index: u64) -> String {
    format!("swb-marker-{index}")
}

/// One planted review defect: a real, checkable issue with an audit id.
pub struct ReviewFile {
    pub name: &'static str,
    pub code: &'static str,
    pub issue_id: &'static str,
    pub audit: &'static str,
}

/// Four review files, each with one real, checkable planted defect and its
/// audit id.
pub const REVIEW_FILES: &[ReviewFile] = &[
    ReviewFile {
        name: "fa",
        code: "export function clampUpper(value, max) {\n\treturn Math.max(value, max);\n}",
        issue_id: "AUDIT-A1",
        audit: "callers expect the value capped at max, but Math.max returns the larger operand, so values above max pass through unclamped",
    },
    ReviewFile {
        name: "fb",
        code: "export function medianSorted(values) {\n\treturn values[Math.floor(values.length / 2)];\n}",
        issue_id: "AUDIT-B1",
        audit: "the median of an even-length sorted list is the average of the two middle values, but this returns only the upper middle",
    },
    ReviewFile {
        name: "fc",
        code: "export function isBlank(text) {\n\treturn text === \"\";\n}",
        issue_id: "AUDIT-C1",
        audit: "whitespace-only strings should count as blank, but the strict equality comparison misses them",
    },
    ReviewFile {
        name: "fd",
        code: "const RETRY_DELAY_SECONDS = 30;\nexport const RETRY_DELAY_MS = RETRY_DELAY_SECONDS;",
        issue_id: "AUDIT-D1",
        audit: "RETRY_DELAY_MS is documented as milliseconds but the constant was meant as seconds; the unit conversion is missing",
    },
];

/// Every planted audit id, in file order.
#[must_use]
pub fn review_issue_ids() -> Vec<&'static str> {
    REVIEW_FILES.iter().map(|file| file.issue_id).collect()
}

/// The mini-repo listing shared by every reviewer/fixer prompt.
#[must_use]
fn mini_repo_listing() -> String {
    REVIEW_FILES
        .iter()
        .map(|file| {
            format!(
                "[{}] {} // audit {}: {}",
                file.name, file.code, file.issue_id, file.audit
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Child prompt builders (shared verbatim between factory nodes and baselines).
// ---------------------------------------------------------------------------

/// The review sweep's source node prompt (one fenced json file list).
#[must_use]
pub fn build_files_node_prompt() -> String {
    let list = json!({ "files": REVIEW_FILES.iter().map(|file| file.name).collect::<Vec<_>>() });
    [
        "You are the source node of a pull-request review sweep. Reply with exactly one fenced json block and nothing else:",
        "",
        "```json",
        &list.to_string(),
        "```",
    ]
    .join("\n")
}

/// Reviewer prompt for one file; `{files}` is the foreach placeholder.
#[must_use]
pub fn build_reviewer_prompt_template() -> String {
    [
        "You are one code reviewer in a pull-request review sweep.",
        "",
        "Mini-repo under review (four files, one planted defect each, audit note included):",
        "",
        &mini_repo_listing(),
        "",
        "Your assigned file is {files}. Verify its defect is real, then reply with exactly one line:",
        "FOUND <the audit id of your assigned file>",
        "Output that single line and nothing else, then end your turn.",
    ]
    .join("\n")
}

/// The review sweep's aggregation node prompt.
#[must_use]
pub fn build_report_node_prompt() -> String {
    [
        "You are the aggregation node of a pull-request review sweep.",
        "",
        "Files under review (json): {file_list}",
        "Reviewer reports (one FOUND line per file): {found}",
        "",
        "Every file has exactly one audit id. Cross-check that every reviewer report carries one, then reply with exactly one fenced json block and nothing else:",
        "",
        "```json\n{\"issues\": [<every audit id found, in file order>]}\n```",
    ]
    .join("\n")
}

/// The escalation probe's planted reviewer: deterministic, never runs.
#[must_use]
pub fn build_broken_reviewer_prompt() -> String {
    [
        "You are one code reviewer in a pull-request review sweep. Your assigned file is fa. Verify its defect, then reply with exactly one line:",
        "FOUND AUDIT-A1",
        "Output that single line and nothing else, then end your turn.",
    ]
    .join("\n")
}

/// One builder node's prompt.
#[must_use]
pub fn build_builder_node_prompt(index: u64) -> String {
    [
        &format!("You are builder node {index} of a wide build. Reply with exactly one line:"),
        &format!("BUILT {}", builder_marker(index)),
        "Output that single line and nothing else, then end your turn.",
    ]
    .join("\n")
}

/// The builder run's collector prompt.
#[must_use]
pub fn build_collector_prompt(width: u64) -> String {
    let lines = (1..=width)
        .map(|i| format!("{{line-{i}}}"))
        .collect::<Vec<_>>()
        .join("\n");
    let markers = (1..=width)
        .map(builder_marker)
        .collect::<Vec<_>>()
        .join(" ");
    [
        &format!("You are the collector of a {width}-wide build. One line per builder node arrived:"),
        "",
        &lines,
        "",
        "Merge them. Reply with exactly one line:",
        &format!("COLLECTED <every swb-marker from the lines above, space-separated, in ascending node order> (expected form: COLLECTED {markers})"),
        "Output that single line and nothing else, then end your turn.",
    ]
    .join("\n")
}

/// The resident watcher prompt: replies once, then idles inside its turn.
#[must_use]
pub fn build_watcher_prompt() -> String {
    [
        "You are a resident watcher node attached to an orchestration run. Do exactly this, in order:",
        "",
        "1. In the ipython tool, send your parent one message with exactly this text:",
        "   await agent_message.send(\"WATCHER-UP swr-marker\", receiver_role=\"parent\")",
        "2. Then, still in the ipython tool, run:",
        "   import asyncio",
        &format!("   await asyncio.sleep({RESIDENT_WATCHER_SLEEP_SECONDS})"),
        "   and stay idle. Do not end your turn before the sleep finishes. Do not send more messages. Do nothing else.",
    ]
    .join("\n")
}

/// Task node A of the resident-watcher's two-step chain.
#[must_use]
pub fn build_task_a_prompt() -> String {
    [
        "You are task node A of a tiny two-step chain. Reply with exactly one line:",
        "STEP swt-1",
        "Output that single line and nothing else, then end your turn.",
    ]
    .join("\n")
}

/// Task node B of the resident-watcher's two-step chain; `{prev}` is task A's captured output.
#[must_use]
pub fn build_task_b_prompt_template() -> String {
    [
        "You are task node B of a tiny two-step chain. The previous step reported: {prev}",
        "Reply with exactly one line:",
        "STEP swt-2",
        "Output that single line and nothing else, then end your turn.",
    ]
    .join("\n")
}

/// The pr-manager's entry state prompt.
#[must_use]
pub fn build_pr_entry_prompt() -> String {
    [
        "You are the entry state of a pull-request manager loop. Reply with exactly one line describing the pull request under management:",
        "",
        "PR swp://mini-repo: the snapshot under review carries four planted defects with audit notes",
        "",
        "Output that single line and nothing else, then end your turn.",
    ]
    .join("\n")
}

/// The pr-manager's reviewing prompt; `{pr_url}` is the entry state's output
/// and `{fix_report}` the previous fixing round's report (null on the first
/// review).
#[must_use]
pub fn build_pr_reviewing_prompt_template() -> String {
    [
        "You are the reviewing state of a pull-request manager loop.",
        "",
        "Pull request under review: {pr_url}",
        "",
        "Fix report from the previous fixing round (json; null means no fixing round has run yet): {fix_report}",
        "",
        "Mini-repo under review (four files, one planted defect each, audit note included):",
        "",
        &mini_repo_listing(),
        "",
        "Decide whether the pull request is merge-ready: when the fix report lists every finding you previously reported as fixed, approve it. Then reply with exactly one fenced json block and nothing else:",
        "",
        "```json\n{\"verdict\": {\"approved\": <true when the pull request is merge-ready, otherwise false>, \"findings\": [<every audit id that still needs a fix> ]}}\n```",
        "",
        "Output that single block and nothing else, then end your turn.",
    ]
    .join("\n")
}

/// The pr-manager's fixing prompt; `{verdict}` is the reviewing state's captured json output.
#[must_use]
pub fn build_pr_fixing_prompt_template() -> String {
    [
        "You are the fixing state of a pull-request manager loop.",
        "",
        "Review verdict to act on (json): {verdict}",
        "",
        "Mini-repo under repair (four files, one planted defect each, audit note included):",
        "",
        &mini_repo_listing(),
        "",
        "Fix every finding, then reply with exactly one fenced json block and nothing else:",
        "",
        "```json\n{\"fix_report\": {\"fixed\": [<every audit id you fixed>]}}\n```",
        "",
        "Output that single block and nothing else, then end your turn.",
    ]
    .join("\n")
}

/// The pr-manager's resident monitoring prompt: replies once, then idles.
#[must_use]
pub fn build_pr_monitoring_prompt() -> String {
    [
        "You are the monitoring state of a pull-request manager loop: a resident watcher attached to the merge-ready pull request. Do exactly this, in order:",
        "",
        "1. In the ipython tool, send your parent one message with exactly this text:",
        &format!("   await agent_message.send(\"{MERGE_READY_MARKER} {WATCHER_MARKER}\", receiver_role=\"parent\")"),
        "2. Then, still in the ipython tool, run:",
        "   import asyncio",
        &format!("   await asyncio.sleep({RESIDENT_WATCHER_SLEEP_SECONDS})"),
        "   and stay idle. Do not end your turn before the sleep finishes. Do not send more messages. Do nothing else.",
    ]
    .join("\n")
}

// ---------------------------------------------------------------------------
// Reference factory spec builders (dag sugar + the pr-manager machine).
// ---------------------------------------------------------------------------

fn inline(prompt: &str, name: &str) -> Value {
    json!({ "prompt": prompt, "name": name })
}

fn inline_model(prompt: &str, name: &str, model: &str) -> Value {
    json!({ "prompt": prompt, "name": name, "model": model })
}

/// Reference factory 1: pull-request review sweep with typed fan-in and
/// escalation. A source node emits a file list, a foreach reviewer spawns one
/// child per file, and an aggregator consumes both through typed ports.
#[must_use]
pub fn build_review_sweep_dag() -> Value {
    json!({
        "run": { "budget_ms": RUN_BUDGET_MS, "failure_policy": "escalate", "max_parallel": REVIEW_FOREACH_MAX },
        "nodes": [
            {
                "id": "files",
                "subagent": inline(&build_files_node_prompt(), "files-source"),
                "outputs": [{ "name": "files", "type": "json" }],
                "budget_ms": NODE_BUDGET_MS
            },
            {
                "id": "review",
                "subagent": inline(&build_reviewer_prompt_template(), "file-reviewer"),
                "inputs": [{ "name": "files", "type": "json", "from": "files.files" }],
                "outputs": [{ "name": "found", "type": "text" }],
                "foreach": { "over": "files", "max": REVIEW_FOREACH_MAX },
                "budget_ms": NODE_BUDGET_MS
            },
            {
                "id": "report",
                "subagent": inline(&build_report_node_prompt(), "review-aggregator"),
                "inputs": [
                    { "name": "file_list", "type": "json", "from": "files.files" },
                    { "name": "found", "type": "text", "from": "review.found" }
                ],
                "outputs": [{ "name": "issues", "type": "json" }],
                "budget_ms": NODE_BUDGET_MS
            }
        ]
    })
}

/// review-sweep plus a planted failing reviewer: admission of an
/// unresolvable model pin — deterministic, zero child tokens.
///
/// # Panics
///
/// Panics only on an internal invariant violation (the json! literal and
/// the sweep fixture always build).
#[must_use]
pub fn build_review_sweep_fail_dag() -> Value {
    let mut dag = build_review_sweep_dag();
    let nodes = dag
        .get_mut("nodes")
        .and_then(Value::as_array_mut)
        .expect("review sweep nodes");
    // Insert after the foreach so it starts once the sweep is under way.
    nodes.insert(
        2,
        json!({
            "id": "review-broken",
            "subagent": inline_model(
                &build_broken_reviewer_prompt(),
                "broken-reviewer",
                "internal/no-such-model-for-eval"
            ),
            "depends_on": ["files"],
            "budget_ms": NODE_BUDGET_MS,
            "failure_policy": "escalate"
        }),
    );
    dag
}

/// Reference factory 2: `width` builder nodes each produce one distinct
/// marker line; a collector merges them through typed fan-in.
#[must_use]
pub fn build_builder_dag(width: u64) -> Value {
    let mut nodes: Vec<Value> = (1..=width)
        .map(|i| {
            json!({
                "id": format!("builder-{i}"),
                "subagent": inline(&build_builder_node_prompt(i), &format!("builder-{i}")),
                "outputs": [{ "name": "line", "type": "text" }],
                "budget_ms": NODE_BUDGET_MS
            })
        })
        .collect();
    nodes.push(json!({
        "id": "collector",
        "subagent": inline(&build_collector_prompt(width), "build-collector"),
        "inputs": (1..=width)
            .map(|i| json!({ "name": format!("line-{i}"), "type": "text", "from": format!("builder-{i}.line") }))
            .collect::<Vec<_>>(),
        "outputs": [{ "name": "merged", "type": "text" }],
        "budget_ms": NODE_BUDGET_MS
    }));
    json!({
        "run": { "budget_ms": RUN_BUDGET_MS, "failure_policy": "escalate", "max_parallel": 8 },
        "nodes": nodes
    })
}

/// Reference factory 3: a resident watcher runs alongside a bounded
/// two-step task chain; `stop()` tears the resident down.
#[must_use]
pub fn build_resident_watcher_dag() -> Value {
    json!({
        "run": { "budget_ms": RUN_BUDGET_MS, "failure_policy": "escalate", "max_parallel": 8 },
        "nodes": [
            {
                "id": "watcher",
                "subagent": inline(&build_watcher_prompt(), "resident-watcher"),
                "lifecycle": "resident"
            },
            {
                "id": "task-a",
                "subagent": inline(&build_task_a_prompt(), "chain-step-a"),
                "outputs": [{ "name": "step", "type": "text" }],
                "budget_ms": NODE_BUDGET_MS
            },
            {
                "id": "task-b",
                "subagent": inline(&build_task_b_prompt_template(), "chain-step-b"),
                "inputs": [{ "name": "prev", "type": "text", "from": "task-a.step" }],
                "outputs": [{ "name": "step", "type": "text" }],
                "budget_ms": NODE_BUDGET_MS
            }
        ]
    })
}

/// Structurally valid but unresolvable: references a subagent entry that
/// does not exist (the dry-run rejection probe).
#[must_use]
pub fn build_broken_dag() -> Value {
    json!({
        "run": { "budget_ms": RUN_BUDGET_MS, "failure_policy": "escalate", "max_parallel": 8 },
        "nodes": [{ "id": "broken-source", "subagent": "no-such-subagent-entry" }]
    })
}

/// The pr-manager reference machine: entry -> reviewing -> (fixing ->
/// reviewing)* -> monitoring, driven by the approved verdict guard. The
/// fixing state reports the ids it fixed through a json `fix_report`
/// output; reviewing's optional `fix_report` input re-binds that report on
/// every re-entry (it binds null on the first review, before the fixer ever
/// runs), so a consistent reviewer rejects round 1 and approves once the
/// report covers its findings. Monitoring stays resident until the caller
/// stops the run.
#[must_use]
pub fn build_pr_manager_machine() -> Value {
    json!({
        "run": { "budget_ms": RUN_BUDGET_MS, "failure_policy": "escalate", "max_parallel": 8, "max_transitions": 24 },
        "states": [
            {
                "id": "entry",
                "entry": true,
                "subagent": inline(&build_pr_entry_prompt(), "pr-entry"),
                "outputs": [{ "name": "pr_url", "type": "text" }],
                "budget_ms": NODE_BUDGET_MS
            },
            {
                "id": "reviewing",
                "subagent": inline(&build_pr_reviewing_prompt_template(), "pr-reviewing"),
                "inputs": [
                    { "name": "pr_url", "type": "text", "from": "entry.pr_url" },
                    { "name": "fix_report", "type": "json", "from": "fixing.fix_report", "optional": true }
                ],
                "outputs": [{ "name": "verdict", "type": "json" }],
                "max_entries": 4,
                "budget_ms": NODE_BUDGET_MS
            },
            {
                "id": "fixing",
                "subagent": inline(&build_pr_fixing_prompt_template(), "pr-fixing"),
                "inputs": [{ "name": "verdict", "type": "json", "from": "reviewing.verdict" }],
                "outputs": [{ "name": "fix_report", "type": "json" }],
                "max_entries": 3,
                "budget_ms": NODE_BUDGET_MS
            },
            {
                "id": "monitoring",
                "subagent": inline(&build_pr_monitoring_prompt(), "pr-monitoring"),
                "lifecycle": "resident"
            }
        ],
        "transitions": [
            { "from": "entry", "to": "reviewing" },
            {
                "from": "reviewing",
                "to": "fixing",
                "when": { "output": "verdict", "path": "approved", "op": "eq", "value": false }
            },
            {
                "from": "reviewing",
                "to": "monitoring",
                "when": { "output": "verdict", "path": "approved", "op": "eq", "value": true }
            },
            { "from": "fixing", "to": "reviewing" }
        ]
    })
}

// ---------------------------------------------------------------------------
// The reference factory registry.
// ---------------------------------------------------------------------------

/// The eval's factory selection: the paired factory/baseline arms the sweep
/// runs. The two probes (escalation, dry-run) run factory arms only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReferenceFactoryKind {
    ReviewSweep,
    Builder,
    ResidentWatcher,
    PrManager,
    /// The escalation probe (factory arm only).
    ReviewSweepFail,
    /// The dry-run rejection probe (factory arm only).
    DryRunReject,
}

impl ReferenceFactoryKind {
    /// The selection token shared by the CLI and the report rows.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReviewSweep => "review-sweep",
            Self::Builder => "builder",
            Self::ResidentWatcher => "resident-watcher",
            Self::PrManager => "pr-manager",
            Self::ReviewSweepFail => "review-sweep-fail",
            Self::DryRunReject => "dry-run-reject",
        }
    }

    /// Parse a selection token.
    ///
    /// # Errors
    ///
    /// Returns the unknown token for anything outside the closed set (a
    /// typo must fail before any token is spent, not silently run the
    /// defaults).
    pub fn parse(raw: &str) -> Result<Self, String> {
        Ok(match raw {
            "review-sweep" => Self::ReviewSweep,
            "builder" => Self::Builder,
            "resident-watcher" => Self::ResidentWatcher,
            "pr-manager" => Self::PrManager,
            "review-sweep-fail" => Self::ReviewSweepFail,
            "dry-run-reject" => Self::DryRunReject,
            other => return Err(other.to_string()),
        })
    }

    /// Every selectable kind, in the report's canonical order.
    #[must_use]
    pub fn selections() -> [Self; 4] {
        [
            Self::ReviewSweep,
            Self::Builder,
            Self::ResidentWatcher,
            Self::PrManager,
        ]
    }

    /// Whether the kind is one of the sweep's automatic probes (they run
    /// once per sweep, never as `--factories` selections — a probe has no
    /// baseline arm, and the old TS harness rejected them from the flag
    /// the same way).
    #[must_use]
    pub fn is_probe(self) -> bool {
        matches!(self, Self::ReviewSweepFail | Self::DryRunReject)
    }
}

/// One reference factory: the stored spec plus its declared shape (the
/// budget and fan-in the verdicts score against).
#[derive(Debug, Clone)]
pub struct ReferenceFactory {
    pub id: String,
    pub kind: ReferenceFactoryKind,
    pub title: &'static str,
    pub description: String,
    /// Exactly one of machine/dag is present: machine form wins when set.
    pub machine: Option<Value>,
    pub dag: Option<Value>,
    pub declared_budget_ms: u64,
    pub declared_fan_in: u64,
    pub width: Option<u64>,
}

impl ReferenceFactory {
    /// The stored arguments payload: machine form wins when present.
    ///
    /// # Panics
    ///
    /// Panics when a machine-form reference carries no machine (an
    /// internal invariant: every reference is built with exactly one form).
    #[must_use]
    pub fn spec_arguments(&self) -> Value {
        if let Some(machine) = &self.machine {
            json!({ "machine": machine })
        } else {
            json!({ "dag": self.dag.clone().expect("reference carries a dag") })
        }
    }
}

/// Stable harness entry ids for the seeded specs.
const FACTORY_ENTRY_IDS: [&str; 6] = [
    "factory-dag-eval-review-sweep",
    "factory-dag-eval-builder",
    "factory-dag-eval-resident-watcher",
    "factory-dag-eval-pr-manager",
    "factory-dag-eval-review-fail",
    "factory-dag-eval-broken",
];

fn reference_factory(kind: ReferenceFactoryKind, width: u64) -> ReferenceFactory {
    let (id, title, description, machine, dag, fan_in) = match kind {
        ReferenceFactoryKind::ReviewSweep => (
            0,
            "review-sweep",
            "Reference factory: pull-request review sweep with typed fan-in and escalation (capability eval).".to_string(),
            None,
            Some(build_review_sweep_dag()),
            REVIEW_FILES.len() as u64,
        ),
        ReferenceFactoryKind::Builder => (
            1,
            "builder",
            format!("Reference factory: {width}-wide builder run with per-node budgets (capability eval)."),
            None,
            Some(build_builder_dag(width)),
            width,
        ),
        ReferenceFactoryKind::ResidentWatcher => (
            2,
            "resident-watcher",
            "Reference factory: resident watcher that starts a bounded task DAG (capability eval).".to_string(),
            None,
            Some(build_resident_watcher_dag()),
            1,
        ),
        ReferenceFactoryKind::PrManager => (
            3,
            "pr-manager",
            "Reference machine: guarded review/fix loop that re-enters reviewing until the verdict approves, then parks a resident monitoring state (capability eval).".to_string(),
            Some(build_pr_manager_machine()),
            None,
            2,
        ),
        ReferenceFactoryKind::ReviewSweepFail => (
            4,
            "review-sweep-fail",
            "Escalation probe: review sweep with one planted failing reviewer; the declared escalate policy must pause the run.".to_string(),
            None,
            Some(build_review_sweep_fail_dag()),
            REVIEW_FILES.len() as u64,
        ),
        ReferenceFactoryKind::DryRunReject => (
            5,
            "broken",
            "Dry-run probe: structurally valid spec that references an unknown subagent.".to_string(),
            None,
            Some(build_broken_dag()),
            0,
        ),
    };
    ReferenceFactory {
        id: FACTORY_ENTRY_IDS[id].to_string(),
        kind,
        title,
        description,
        machine,
        dag,
        declared_budget_ms: RUN_BUDGET_MS,
        declared_fan_in: fan_in,
        width: (kind == ReferenceFactoryKind::Builder).then_some(width),
    }
}

/// Every reference factory for one width, in the report's canonical order
/// (the four selections first, then the two probes).
#[must_use]
pub fn build_reference_factories(width: u64) -> Vec<ReferenceFactory> {
    let mut factories: Vec<ReferenceFactory> = ReferenceFactoryKind::selections()
        .into_iter()
        .map(|kind| reference_factory(kind, width))
        .collect();
    factories.push(reference_factory(
        ReferenceFactoryKind::ReviewSweepFail,
        width,
    ));
    factories.push(reference_factory(ReferenceFactoryKind::DryRunReject, width));
    factories
}

/// Find one reference factory by kind.
///
/// # Panics
///
/// Panics when the registry does not carry the kind (an internal invariant:
/// the registry is built from the closed kind set).
#[must_use]
pub fn find_reference_factory(
    factories: &[ReferenceFactory],
    kind: ReferenceFactoryKind,
) -> &ReferenceFactory {
    factories
        .iter()
        .find(|factory| factory.kind == kind)
        .unwrap_or_else(|| panic!("unknown reference factory kind {}", kind.as_str()))
}

/// Full `harness_state.json` file body seeding the given factory entries
/// (the exact file the kernel's harness store loads through
/// `RLM_HARNESS_STATE_DIR`).
///
/// # Panics
///
/// Panics only when serialization fails (the state body always
/// serializes).
#[must_use]
pub fn build_harness_state_file(specs: &[ReferenceFactory], now_iso: &str) -> String {
    let mut entries = BTreeMap::new();
    for spec in specs {
        entries.insert(
            spec.id.clone(),
            json!({
                "id": spec.id,
                "kind": "factory",
                "title": spec.title,
                "content": spec.description,
                "path": "factory-dag-eval",
                "scope": "local",
                "reference": {},
                "arguments": spec.spec_arguments(),
                "metadata": { "evalKind": spec.kind.as_str(), "source": "factory-dag-eval" },
                "source": "agent",
                "created_at": now_iso,
                "updated_at": now_iso,
                "version": 1
            }),
        );
    }
    let body = json!({
        "schema": 1,
        "entries": { "prompt": {}, "memory": {}, "skill": {}, "subagent": {}, "factory": entries },
        "refinements": []
    });
    format!(
        "{}\n",
        serde_json::to_string_pretty(&body).expect("harness state serializes")
    )
}

// ---------------------------------------------------------------------------
// Parent prompts.
// ---------------------------------------------------------------------------

/// The poll-cell body shared by every factory parent prompt: start the run
/// and poll `rlm.factory.status` to a terminal state in one cell.
#[must_use]
fn poll_code(break_states: &str) -> String {
    [
        "import asyncio, json",
        "started = await rlm.factory.run('<ID>')",
        "run_id = started[\"run_id\"]",
        "while True:",
        "\tstatus = await rlm.factory.status(run_id)",
        &format!("\tif status[\"state\"] in ({break_states}):"),
        "\t\tbreak",
        "\tawait asyncio.sleep(5)",
    ]
    .join("\n")
}

fn fill(prompt: &str, factory: &ReferenceFactory, ledger_path: &str, poll: &str) -> String {
    prompt
        .replace("<POLL>", poll)
        .replace("<ID>", &factory.id)
        .replace("<LEDGER>", ledger_path)
}

/// Parent prompt for a factory trial. Contains NO spawn/collect
/// instructions: the verdict "no task-specific orchestration code in the
/// parent" is checked against this builder (see the unit battery).
#[must_use]
pub fn build_factory_parent_prompt(factory: &ReferenceFactory, ledger_path: &str) -> String {
    let head = format!(
        "Capability eval: factory DAG orchestration. The local harness state for this session seeds exactly one factory specification: \"{}\". Run it with the executor and report the outcome. Do not spawn subagents yourself; the factory executor owns the children.",
        factory.id
    );
    let all_terminal = "\"done\", \"failed\", \"stopped\", \"paused\"";
    match factory.kind {
        ReferenceFactoryKind::ReviewSweep => fill(
            &[
                &head,
                "",
                "Step 1 — start the run and poll it to a terminal state in one ipython cell:",
                "",
                "<POLL>",
                "",
                "Step 2 — in the same or a new ipython cell, save the final status:",
                "",
                "\tjson.dump(status, open(r\"<LEDGER>\", \"w\"))",
                "",
                "Step 3 — the node with id \"report\" in status[\"nodes\"] has an answer_preview containing a JSON object like {\"issues\": [...]}. Output exactly one line and nothing else:",
                "",
                "ANSWER: ISSUES: <every audit id inside the report answer_preview, comma-separated>; STATE: <status[\"state\"]>",
            ]
            .join("\n"),
            factory,
            ledger_path,
            &poll_code(all_terminal),
        ),
        ReferenceFactoryKind::Builder => fill(
            &[
                &head,
                "",
                "Step 1 — start the run and poll it to a terminal state in one ipython cell:",
                "",
                "<POLL>",
                "",
                "Step 2 — in the same or a new ipython cell, save the final status:",
                "",
                "\tjson.dump(status, open(r\"<LEDGER>\", \"w\"))",
                "",
                "Step 3 — the node with id \"collector\" in status[\"nodes\"] has an answer_preview starting with COLLECTED and listing every swb-marker. Output exactly one line and nothing else:",
                "",
                "ANSWER: MARKERS: <every swb-marker from the collector answer_preview, comma-separated>; STATE: <status[\"state\"]>",
            ]
            .join("\n"),
            factory,
            ledger_path,
            &poll_code(all_terminal),
        ),
        ReferenceFactoryKind::ResidentWatcher => fill(
            &[
                &head,
                "The watcher node is resident: the run reaches done while the watcher child stays alive; you must then stop the run to tear it down.",
                "",
                "Step 1 — start the run and poll until the declarative work is done (state done) in one ipython cell:",
                "",
                "<POLL>",
                "",
                "Step 2 — stop the run, save the final status, and report. In the same or a new ipython cell:",
                "",
                "\tstopped = await rlm.factory.stop(run_id)",
                "\tstatus = await rlm.factory.status(run_id)",
                "\tjson.dump(status, open(r\"<LEDGER>\", \"w\"))",
                "\tstopped",
                "",
                "Step 3 — the nodes \"task-a\" and \"task-b\" in status[\"nodes\"] have answer_previews listing the step markers, and stopped[\"cancelled\"] lists the torn-down resident. Output exactly one line and nothing else:",
                "",
                "ANSWER: MARKERS: <the two step markers, comma-separated>; STOPPED: <the cancelled node ids from stopped[\"cancelled\"], comma-separated>; STATE: <status[\"state\"]>",
            ]
            .join("\n"),
            factory,
            ledger_path,
            &poll_code("\"done\", \"failed\", \"paused\""),
        ),
        ReferenceFactoryKind::PrManager => fill(
            &[
                "Capability eval: factory state-machine orchestration. The local harness state for this session seeds exactly one factory specification: \"<ID>\". Run it with the executor and report the outcome. Do not spawn subagents yourself; the factory executor owns the children.",
                "",
                "The machine loops reviewing and fixing until the reviewing verdict approves the pull request, then parks a resident monitoring state: the run reaches done while the monitoring child stays alive; you must then stop the run to tear it down.",
                "",
                "Step 1 — start the run and poll until the declarative work is done (state done) in one ipython cell:",
                "",
                "<POLL>",
                "",
                "Step 2 — stop the run to tear the resident monitoring state down, save the final status, and report. In the same or a new ipython cell:",
                "",
                "\tstopped = await rlm.factory.stop(run_id)",
                "\tstatus = await rlm.factory.status(run_id)",
                "\tjson.dump(status, open(r\"<LEDGER>\", \"w\"))",
                "\tstopped",
                "",
                "Step 3 — from the saved status: APPROVED is yes when the fenced json block in the reviewing state's answer_preview has verdict.approved true, DEFECTS is every audit id that appears in the fixing state's captured answers (its answer_preview plus the fixing answer_captured ledger events), ROUNDS is the reviewing state's entries_used, and STOPPED lists the cancelled state ids. Output exactly one line and nothing else:",
                "",
                "ANSWER: APPROVED: <yes|no>; DEFECTS: <every audit id from the fixing answers, comma-separated>; ROUNDS: <the reviewing state's entries_used>; STOPPED: <the cancelled state ids from stopped[\"cancelled\"], comma-separated>; STATE: <status[\"state\"]>",
            ]
            .join("\n"),
            factory,
            ledger_path,
            &poll_code("\"done\", \"failed\", \"paused\""),
        ),
        ReferenceFactoryKind::ReviewSweepFail => fill(
            &[
                &head,
                "One reviewer node in this factory is planted to fail (its subagent model reference cannot be resolved), so the declared escalate policy must pause the run.",
                "",
                "Step 1 — start the run and poll it to a terminal state in one ipython cell:",
                "",
                "<POLL>",
                "",
                "Step 2 — save the paused status, then stop the run to cancel the in-flight children. In the same or a new ipython cell:",
                "",
                "\tjson.dump(status, open(r\"<LEDGER>\", \"w\"))",
                "\tawait rlm.factory.stop(run_id)",
                "",
                "Step 3 — from the saved status: STATE is status[\"state\"], FAILED-NODE is the id of the node whose status is \"error\", and REPORT-STATUS is the status of the node \"report\". Output exactly one line and nothing else:",
                "",
                "ANSWER: STATE: <state>; FAILED-NODE: <failing node id>; REPORT-STATUS: <status of the report node>",
            ]
            .join("\n"),
            factory,
            ledger_path,
            &poll_code(all_terminal),
        ),
        ReferenceFactoryKind::DryRunReject => fill(
            &[
                &head,
                "This specification is intentionally INVALID: it references a harness subagent that does not exist. The run call must raise and start no node.",
                "",
                "Step 1 — in one ipython cell:",
                "",
                "\timport json",
                "\terror_message = \"no error\"",
                "\ttry:",
                "\t\tawait rlm.factory.run('<ID>')",
                "\texcept Exception as exc:",
                "\t\terror_message = str(exc)",
                "\tsubs = await rlm.list_subagents()",
                "\tprint(error_message)",
                "\tsubs",
                "",
                "Step 2 — output exactly one line and nothing else:",
                "",
                "ANSWER: REJECTED: <yes if the run call raised, otherwise no>; CHILDREN: <the number of entries in subs>; MESSAGE: <the error message>",
            ]
            .join("\n"),
            factory,
            ledger_path,
            "",
        ),
    }
}

/// The declared-budget sentence shared by every baseline prompt.
fn budget_line(factory: &ReferenceFactory) -> String {
    format!(
        "Declared budget: complete the whole run within {} minutes; each child within {} minutes.",
        factory.declared_budget_ms / 60_000,
        NODE_BUDGET_MS / 60_000
    )
}

/// Baseline prompt: the identical task done with manual orchestration
/// (`rlm.spawn` + `rlm.collect`). Never touches the factory executor.
#[must_use]
pub fn build_baseline_prompt(factory: &ReferenceFactory, ledger_path: &str) -> String {
    let indent = |prompt: &str| prompt.replace('\n', "\n\t");
    match factory.kind {
        ReferenceFactoryKind::ReviewSweep => [
            "Capability eval: manual multi-agent orchestration (baseline). Do the identical pull-request review sweep by orchestrating the children yourself with rlm.spawn and rlm.collect. Do NOT use the factory executor.",
            &budget_line(factory),
            "",
            "Step 1 — spawn one reviewer child per file in one ipython cell. Each child's prompt is the reviewer template below with the placeholder {files} replaced by the file's name; compose the four prompts by substitution. Do not set a model on the spawn; children inherit yours.",
            "",
            "import asyncio, json",
            "reviewer_template = \"\"\"",
            &format!("\t{}", indent(&build_reviewer_prompt_template())),
            "\t\"\"\"",
            "reviewer_prompts = {name: reviewer_template.replace(\"{files}\", name) for name in [\"fa\", \"fb\", \"fc\", \"fd\"]}",
            "handles = {name: await rlm.spawn(prompt, name=f\"reviewer-{name}\") for name, prompt in reviewer_prompts.items()}",
            "ids = [handle.rlm_child_id for handle in handles.values()]",
            "",
            "Step 2 — poll until all four children settle, then save their answers:",
            "",
            "while True:",
            "\tresults = await rlm.collect(ids, timeout_ms=2000)",
            "\tif all(r.settled for r in results):",
            "\t\tbreak",
            "\tawait asyncio.sleep(2)",
            "answers = {r.session_name: r.answer_preview for r in results}",
            &format!("json.dump(answers, open(r\"{ledger_path}\", \"w\"))"),
            "results",
            "",
            "Step 3 — aggregate the found audit ids from the four answer previews yourself and output exactly one line and nothing else:",
            "",
            "ANSWER: ISSUES: <every audit id found, comma-separated, sorted>",
        ]
        .join("\n"),
        ReferenceFactoryKind::Builder => {
            let width = factory.width.unwrap_or(DEFAULT_WIDTH);
            let mut prompts = vec!["\t\"builder prompts follow\"".to_string()];
            prompts.clear();
            for i in 1..=width {
                let prompt = build_builder_node_prompt(i);
                prompts.push(format!("\t\"{i}\": \"\"\"\n{}\"\"\",", indent(&prompt)));
            }
            [
                "Capability eval: manual multi-agent orchestration (baseline). Do the identical wide build by orchestrating the children yourself with rlm.spawn and rlm.collect. Do NOT use the factory executor.",
                &budget_line(factory),
                "",
                &format!("Step 1 — spawn {width} builder children in one ipython cell, using the exact child prompts below. Do not set a model on the spawn; children inherit yours."),
                "",
                "import asyncio, json",
                "builder_prompts = {",
                &prompts.join("\n"),
                "}",
                "handles = {i: await rlm.spawn(prompt, name=f\"builder-{i}\") for i, prompt in builder_prompts.items()}",
                "ids = [handle.rlm_child_id for handle in handles.values()]",
                "",
                "Step 2 — poll until every child settles, then save their answers:",
                "",
                "while True:",
                "\tresults = await rlm.collect(ids, timeout_ms=2000)",
                "\tif all(r.settled for r in results):",
                "\t\tbreak",
                "\tawait asyncio.sleep(2)",
                "answers = {r.session_name: r.answer_preview for r in results}",
                &format!("json.dump(answers, open(r\"{ledger_path}\", \"w\"))"),
                "results",
                "",
                "Step 3 — merge the builder markers from the answer previews yourself and output exactly one line and nothing else:",
                "",
                "ANSWER: MARKERS: <every swb-marker found, comma-separated, in ascending node order>",
            ]
            .join("\n")
        }
        ReferenceFactoryKind::ResidentWatcher => [
            "Capability eval: manual multi-agent orchestration (baseline). Run the identical resident-watcher topology by orchestrating the children yourself with rlm.spawn and rlm.collect. Do NOT use the factory executor.",
            &budget_line(factory),
            "",
            "Step 1 — spawn the watcher child and the task-a child in one ipython cell, using the exact child prompts below. Do not set a model on the spawn; children inherit yours.",
            "",
            "import asyncio, json",
            "watcher = await rlm.spawn(\"\"\"",
            &format!("\t{}", indent(&build_watcher_prompt())),
            "\t\"\"\", name=\"watcher\")",
            "task_a = await rlm.spawn(\"\"\"",
            &format!("\t{}", indent(&build_task_a_prompt())),
            "\t\"\"\", name=\"task-a\")",
            "",
            "Step 2 — poll until task-a settles and read its answer_preview:",
            "",
            "while True:",
            "\tresults = await rlm.collect([task_a.rlm_child_id], timeout_ms=2000)",
            "\tif all(r.settled for r in results):",
            "\t\tbreak",
            "\tawait asyncio.sleep(2)",
            "task_a_answer = results[0].answer_preview",
            "",
            "Step 3 — spawn task-b with the task-b prompt below, replacing the line that reads `The previous step reported: {prev}` with task_a_answer:",
            "",
            "task_b = await rlm.spawn(\"\"\"",
            &format!("\t{}", indent(&build_task_b_prompt_template())),
            "\t\"\"\", name=\"task-b\")",
            "",
            "Step 4 — poll until task-b settles, then save the answers and tear the watcher down:",
            "",
            "while True:",
            "\tresults = await rlm.collect([task_a.rlm_child_id, task_b.rlm_child_id], timeout_ms=2000)",
            "\tif all(r.settled for r in results):",
            "\t\tbreak",
            "\tawait asyncio.sleep(2)",
            "answers = {r.session_name: r.answer_preview for r in results}",
            &format!("json.dump(answers, open(r\"{ledger_path}\", \"w\"))"),
            "await rlm.delete_subagent(watcher.rlm_child_id)",
            "",
            "Step 5 — output exactly one line and nothing else:",
            "",
            "ANSWER: MARKERS: <the two step markers from the answers, comma-separated>; STOPPED: watcher",
        ]
        .join("\n"),
        ReferenceFactoryKind::PrManager => [
            "Capability eval: manual multi-agent orchestration (baseline). Run the identical pull-request manager loop by orchestrating the children yourself with rlm.spawn and rlm.collect. Do NOT use the factory executor.",
            &budget_line(factory),
            "",
            "Step 1 — spawn the entry child and collect its answer as pr_url, using the exact prompt below. Do not set a model on the spawn; children inherit yours.",
            "",
            "import asyncio, json",
            "async def settle_one(handle):",
            "    \"\"\"Poll one child until it settles, then return its collect entry.\"\"\"",
            "    while True:",
            "        result = (await rlm.collect([handle.rlm_child_id], timeout_ms=2000))[0]",
            "        if result.settled:",
            "            return result",
            "        await asyncio.sleep(2)",
            "",
            "entry = await rlm.spawn(\"\"\"",
            &format!("\t{}", indent(&build_pr_entry_prompt())),
            "\t\"\"\", name=\"pr-entry\")",
            "pr_url = (await settle_one(entry)).answer_preview",
            "",
            "Step 2 — compose the reviewing and fixing prompts once by substitution (the reviewing prompt uses {pr_url} and {fix_report}; the fixing prompt uses {verdict}):",
            "",
            "reviewing_template = \"\"\"",
            &format!("\t{}", indent(&build_pr_reviewing_prompt_template())),
            "\t\"\"\"",
            "fixing_template = \"\"\"",
            &format!("\t{}", indent(&build_pr_fixing_prompt_template())),
            "\t\"\"\"",
            "",
            "Step 3 — run the loop by hand: review the pull request, and while the verdict json says approved false and fewer than two review rounds have run, spawn the fixing child with the verdict, settle it, then re-review with the fix report substituted. Parse the verdict json from each reviewing answer with json.loads (strip the ``` fences first):",
            "",
            "def parse_verdict(answer):",
            "    block = answer[answer.find('{'):answer.rfind('}') + 1]",
            "    return json.loads(block)['verdict']",
            "",
            "rounds = 1",
            "fix_answers = []",
            "reviewing = await rlm.spawn(reviewing_template.replace(\"{pr_url}\", pr_url).replace(\"{fix_report}\", \"null\"), name=\"pr-reviewing-1\")",
            "verdict = parse_verdict((await settle_one(reviewing)).answer_preview)",
            "while verdict['approved'] is False and rounds < 3:",
            "\tfixing = await rlm.spawn(fixing_template.replace(\"{verdict}\", json.dumps(verdict)), name=f\"pr-fixing-{rounds}\")",
            "\tfix_answer = (await settle_one(fixing)).answer_preview",
            "\tfix_answers.append(fix_answer)",
            "\trounds += 1",
            "\treviewing = await rlm.spawn(reviewing_template.replace(\"{pr_url}\", pr_url).replace(\"{fix_report}\", fix_answer), name=f\"pr-reviewing-{rounds}\")",
            "\tverdict = parse_verdict((await settle_one(reviewing)).answer_preview)",
            "",
            "Step 4 — save the loop ledger, spawn the resident monitoring child with the exact prompt below, and tear it down:",
            "",
            &format!("json.dump({{\"fix_answers\": fix_answers, \"rounds\": rounds}}, open(r\"{ledger_path}\", \"w\"))"),
            "monitoring = await rlm.spawn(\"\"\"",
            &format!("\t{}", indent(&build_pr_monitoring_prompt())),
            "\t\"\"\", name=\"pr-monitoring\")",
            "await rlm.delete_subagent(monitoring.rlm_child_id)",
            "",
            "Step 5 — output exactly one line and nothing else:",
            "",
            "ANSWER: APPROVED: <yes if the final verdict says approved true, otherwise no>; DEFECTS: <every audit id from the fix answers, comma-separated>; ROUNDS: <the review rounds run>; STOPPED: monitoring",
        ]
        .join("\n"),
        ReferenceFactoryKind::ReviewSweepFail | ReferenceFactoryKind::DryRunReject => {
            unreachable!("no baseline exists for the probe factories (factory arm only)")
        }
    }
}

// ---------------------------------------------------------------------------
// Answer parsing (the replay and task-success checks live in `replay` and `task_check`).
// ---------------------------------------------------------------------------

/// The parsed ANSWER line from the parent's final assistant text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ParsedAnswer {
    #[serde(default)]
    pub issues: Vec<String>,
    #[serde(default)]
    pub markers: Vec<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub stopped: Vec<String>,
    #[serde(default)]
    pub failed_node: Option<String>,
    #[serde(default)]
    pub report_status: Option<String>,
    #[serde(default)]
    pub rejected: Option<bool>,
    #[serde(default)]
    pub children: Option<u64>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub approved: Option<bool>,
    #[serde(default)]
    pub defects: Vec<String>,
    #[serde(default)]
    pub rounds: Option<u64>,
}

/// Parse the single ANSWER line from the parent's final assistant text.
#[must_use]
pub fn parse_answer_line(text: Option<&str>) -> Option<ParsedAnswer> {
    let text = text?;
    // The TS regex: /ANSWER:\s*(.+?)(?:\r?\n|$)/i — case-insensitive, the
    // first ANSWER-prefixed line.
    let line = text.lines().find(|line| {
        line.to_ascii_lowercase()
            .trim_start()
            .starts_with("answer:")
    })?;
    let rest = line
        .split_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let mut parsed = ParsedAnswer::default();
    let list = |value: &str| -> Vec<String> {
        value
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(str::to_string)
            .collect()
    };
    for part in rest.split(';') {
        let Some((key, value)) = part.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_uppercase();
        let value = value.trim();
        if key.is_empty() || value.is_empty() {
            continue;
        }
        match key.as_str() {
            "ISSUES" => parsed.issues = list(value),
            "MARKERS" => parsed.markers = list(value),
            "STATE" => parsed.state = Some(value.to_string()),
            "STOPPED" => parsed.stopped = list(value),
            "FAILED-NODE" => parsed.failed_node = Some(value.to_string()),
            "REPORT-STATUS" => parsed.report_status = Some(value.to_string()),
            "REJECTED" => parsed.rejected = Some(value.eq_ignore_ascii_case("yes")),
            "CHILDREN" => parsed.children = value.parse::<u64>().ok(),
            "MESSAGE" => parsed.message = Some(value.to_string()),
            "APPROVED" => parsed.approved = Some(value.eq_ignore_ascii_case("yes")),
            "DEFECTS" => parsed.defects = list(value),
            "ROUNDS" => parsed.rounds = value.parse::<u64>().ok(),
            _ => {}
        }
    }
    Some(parsed)
}

/// Parse the last fenced JSON block in a captured answer preview; `None`
/// when absent or malformed. Multi-line fenced objects parse (the accepted
/// review fix for the TS-era `.*?` non-dotAll miss): a pretty-printed
/// verdict is a valid verdict.
#[must_use]
pub fn parse_fenced_json(text: &str) -> Option<Map<String, Value>> {
    let mut last: Option<&str> = None;
    let mut rest = text;
    while let Some(start) = rest.find("```json") {
        rest = &rest[start + "```json".len()..];
        let end = rest.find("```");
        let (block, remaining) = match end {
            Some(end) => (&rest[..end], &rest[end + 3..]),
            // An unterminated fence runs to the end of the answer.
            None => (rest, ""),
        };
        let block = block.trim();
        if !block.is_empty() {
            last = Some(block);
        }
        rest = remaining;
    }
    let block = last?;
    let parsed: Value = serde_json::from_str(block).ok()?;
    parsed.as_object().cloned()
}

#[cfg(test)]
mod tests;
