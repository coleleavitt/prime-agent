//! Feature adoption events: the kernel bridge's skill events, the feature crates' adoption events, and settings changes.

use super::{
    EventRule,
    IMAGE_DELEGATION_OUTCOMES,
    MODEL_CATEGORIES,
    PROVIDER_CATEGORIES,
    PropKind,
    boolean,
    count,
    duration,
    enum_rule,
    nullable_enum_rule,
    optional,
    required,
    tokens,
    uuid,
};

/// The settings allowlist guardrail.
pub(super) const MODEL_REFUSED: EventRule = EventRule {
    name: "model refused",
    since: 1,
    properties: &[
        (
            "surface",
            required(enum_rule(
                &[
                    "set_model",
                    "cycle_model",
                    "spawn",
                    "create_session",
                    "session_start",
                ],
                "session_start",
            )),
        ),
        (
            "provider_category",
            optional(enum_rule(PROVIDER_CATEGORIES, "custom")),
        ),
        (
            "model_category",
            optional(enum_rule(MODEL_CATEGORIES, "custom")),
        ),
    ],
};

/// `session archived` (v1): the daemon `kill` path.
pub(super) const SESSION_ARCHIVED: EventRule = EventRule {
    name: "session archived",
    since: 1,
    properties: &[
        ("session_id", required(uuid())),
        ("duration_ms", required(duration())),
    ],
};

/// `computer_use_session_started` (v3): the computer-use skill's first
/// observation per kernel process, emitted through the
/// `telemetry.emit` kernel bridge. Platform only — never app names,
/// window titles, or screen content (the typed property rules enforce
/// it).
pub(super) const COMPUTER_USE_SESSION_STARTED: EventRule = EventRule {
    name: "computer_use_session_started",
    since: 3,
    properties: &[(
        "platform",
        required(enum_rule(&["mac", "linux", "unknown"], "unknown")),
    )],
};

/// `failure_resolution_hint` (v4): a tool result carried the fix of the
/// same failure before (the fork's `pa-ledger`, wired by pa-cli behind its
/// `ledger` feature; the native build never sends it): the cell that fixed a
/// Python exception (`source` `cell`), or an error episode's edits for a
/// keyed failure of a command or the kernel (`episode`, additive). Whether
/// the fix came from this session or the project's store, and its source
/// only — never the fingerprint, the key, the fix, or a path.
pub(super) const FAILURE_RESOLUTION_HINT: EventRule = EventRule {
    name: "failure_resolution_hint",
    since: 4,
    properties: &[
        (
            "origin",
            required(enum_rule(&["session", "store", "unknown"], "unknown")),
        ),
        (
            "source",
            required(enum_rule(&["cell", "episode", "unknown"], "unknown")),
        ),
    ],
};

/// `ravo_gate_decision` (v4): one refinement the fork's RAVO gate judged
/// (the `pa-ravo` feature, wired by pa-cli behind its `ravo` feature),
/// at its final decision. The decision, scope, why the refine ran, the
/// rejection cause, and how many recurring failures it was charged and
/// claimed — never a fingerprint, a proposal, a score, or judge text.
pub(super) const RAVO_GATE_DECISION: EventRule = EventRule {
    name: "ravo_gate_decision",
    since: 4,
    properties: &[
        (
            "decision",
            required(enum_rule(
                &[
                    "commit",
                    "commit_unmeasured",
                    "partial",
                    "reject_screen",
                    "reject_deep",
                    "reject_criteria",
                    "reject_unclaimed",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        (
            "scope",
            required(enum_rule(&["local", "global", "unknown"], "unknown")),
        ),
        (
            "reason",
            required(enum_rule(
                &[
                    "manual",
                    "refine_run",
                    "recurrence",
                    "regression",
                    "turn_interval",
                    "compact",
                    "ravo_run",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        (
            "cause",
            required(enum_rule(
                &[
                    "none",
                    "gate",
                    "screen",
                    "judge_unavailable",
                    "baseline_changed",
                    "stale_evidence",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        ("recurring", required(count())),
        ("claimed", required(count())),
    ],
};

/// `ravo_run` (v4): one `ravo.run` the fork's RAVO run service finished
/// (the `pa-ravo` feature, wired by pa-cli behind its `ravo` feature). How
/// it stopped, its scope, and how many rounds and repairs it took — never
/// the task, a proposal, a fingerprint, or child text.
pub(super) const RAVO_RUN: EventRule = EventRule {
    name: "ravo_run",
    since: 4,
    properties: &[
        (
            "outcome",
            required(enum_rule(
                &[
                    "accepted",
                    "round_limit",
                    "repair_limit",
                    "deadline",
                    "budget",
                    "cancelled",
                    "stale_cas",
                    "error",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        (
            "scope",
            required(enum_rule(&["local", "global", "unknown"], "unknown")),
        ),
        ("rounds", required(count())),
        ("repairs", required(count())),
    ],
};

/// `context_limit_command` (v4): one `/context-limit` session command
/// (upstream #2100's auto-compaction cap): the action and whether the cap
/// in force sits clamped at the anti-thrash floor — never the token count.
pub(super) const CONTEXT_LIMIT_COMMAND: EventRule = EventRule {
    name: "context_limit_command",
    since: 4,
    properties: &[
        ("session_id", required(uuid())),
        (
            "action",
            required(enum_rule(&["status", "set", "clear", "unknown"], "unknown")),
        ),
        ("clamped", required(boolean())),
    ],
};

/// `observability command used` (v4): one `prime-agent trace` /
/// `prime-agent health` run (the fork's trace feature crate, wired by pa-cli
/// behind its `trace` feature; the native build never sends it). The
/// command, its exit class (`ok` 0, `unhealthy` 2, `error` 1), and duration
/// only — never a trace id, a path, or log content.
pub(super) const OBSERVABILITY_COMMAND_USED: EventRule = EventRule {
    name: "observability command used",
    since: 4,
    properties: &[
        (
            "command",
            required(enum_rule(&["trace", "health", "unknown"], "unknown")),
        ),
        (
            "outcome",
            required(enum_rule(
                &["ok", "unhealthy", "error", "unknown"],
                "unknown",
            )),
        ),
        ("duration_ms", optional(duration())),
    ],
};

/// `computer_use_action` (v3): one computer-use skill action per call,
/// emitted through the `telemetry.emit` kernel bridge. Category,
/// outcome, frozen error code, and duration only — never element text,
/// app payload, or screen content. `error_code` is the frozen
/// `ComputerUseError` code vocabulary (null when the outcome is `ok`);
/// an out-of-vocabulary code falls back to `unknown`, so no free string
/// rides the event.
pub(super) const COMPUTER_USE_ACTION: EventRule = EventRule {
    name: "computer_use_action",
    since: 3,
    properties: &[
        (
            "action",
            required(enum_rule(
                &[
                    "click",
                    "drag",
                    "scroll",
                    "press_key",
                    "type_text",
                    "set_value",
                    "select_text",
                    "secondary",
                    "paste",
                    "get_state",
                    "get_app",
                    "activate",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        ("outcome", required(enum_rule(&["ok", "error"], "error"))),
        (
            "error_code",
            optional(nullable_enum_rule(
                &[
                    "APP_NOT_ALLOWED",
                    "PERMISSIONS_NOT_GRANTED",
                    "PERMISSIONS_PENDING",
                    "SCREEN_LOCKED",
                    "USER_STOPPED",
                    "ELEMENT_STALE",
                    "AMBIGUOUS_APP",
                    "APP_NOT_RUNNING",
                    "APP_LAUNCH_FAILED",
                    "ACTION_UNSUPPORTED",
                    "INJECTION_FAILED",
                    "TRANSPORT_ERROR",
                    "INVALID_ARGUMENT",
                ],
                "unknown",
            )),
        ),
        ("duration_ms", required(duration())),
    ],
};

/// `plan mode toggled` (v4): one plan-mode change in a depth-0 session
/// (`/plan`, its key, or `--plan` at start). The new state and where the
/// change came from only — never the session, the prompt, or a path.
pub(super) const PLAN_MODE_TOGGLED: EventRule = EventRule {
    name: "plan mode toggled",
    since: 4,
    properties: &[
        ("enabled", required(boolean())),
        (
            "source",
            required(enum_rule(&["command", "flag"], "command")),
        ),
    ],
};

/// `toolforge publish` (v4): one `rlm.toolforge.publish` attempt (the
/// `pa-toolforge` feature crate). Outcome categories and counts only —
/// never the skill name, its source, its exit test or a path.
pub(super) const TOOLFORGE_PUBLISH: EventRule = EventRule {
    name: "toolforge publish",
    since: 4,
    properties: &[
        (
            "status",
            required(enum_rule(&["published", "rejected"], "rejected")),
        ),
        (
            "rejection",
            optional(nullable_enum_rule(
                &["name", "shape", "negative", "positive", "error"],
                "error",
            )),
        ),
        ("installed", required(boolean())),
        ("gate_run_count", required(count())),
        ("version", optional(count())),
        ("duration_ms", required(duration())),
    ],
};

/// `web search` (v4): one `rlm.web_search` call (the `pa-web` feature
/// crate). The backend, the outcome, whether a domain filter was used, and
/// counts only — never the query, a domain, a URL or a result.
pub(super) const WEB_SEARCH: EventRule = EventRule {
    name: "web search",
    since: 4,
    properties: &[
        (
            "backend",
            required(enum_rule(&["anthropic", "brave", "exa", "none"], "none")),
        ),
        (
            "outcome",
            required(enum_rule(
                &["ok", "error", "no_backend", "invalid", "cancelled"],
                "error",
            )),
        ),
        (
            "domain_filter",
            optional(enum_rule(&["none", "allowed", "blocked"], "none")),
        ),
        ("result_count", optional(count())),
        ("search_count", optional(count())),
        ("duration_ms", required(duration())),
    ],
};

/// `web fetch` (v4): one `rlm.web_fetch` call (the `pa-web` feature crate).
/// The outcome, the body's kind and status, cache and truncation flags, and
/// what became of a prompt — never the URL, the prompt, the page or the
/// answer.
pub(super) const WEB_FETCH: EventRule = EventRule {
    name: "web fetch",
    since: 4,
    properties: &[
        (
            "outcome",
            required(enum_rule(
                &[
                    "page",
                    "redirect",
                    "http_error",
                    "refused",
                    "error",
                    "cancelled",
                ],
                "error",
            )),
        ),
        (
            "kind",
            required(enum_rule(
                &["html", "markdown", "text", "binary", "none"],
                "none",
            )),
        ),
        ("status_code", optional(count())),
        ("cached", optional(boolean())),
        ("truncated", optional(boolean())),
        (
            "prompt",
            required(enum_rule(
                &["none", "given", "answered", "no_model", "failed"],
                "none",
            )),
        ),
        ("duration_ms", required(duration())),
    ],
};

/// `permissions_session` (v5): one session the `pa-permissions` feature
/// governed with rules or a non-default mode, sent when the session ends.
/// The mode at the end, the rule counts by behavior, and the decision counts
/// — never a rule, a command, a path or a tool name.
pub(super) const PERMISSIONS_SESSION: EventRule = EventRule {
    name: "permissions_session",
    since: 5,
    properties: &[
        (
            "mode",
            required(enum_rule(
                &[
                    "default",
                    "acceptEdits",
                    "plan",
                    "bypassPermissions",
                    "dontAsk",
                ],
                "default",
            )),
        ),
        ("allow_rules", optional(count())),
        ("ask_rules", optional(count())),
        ("deny_rules", optional(count())),
        ("allowed_count", optional(count())),
        ("asked_count", optional(count())),
        ("denied_count", optional(count())),
        ("remembered_count", optional(count())),
    ],
};

/// `observer_session` (v5): one session the experimental observer
/// (`pa-observer`) watched, sent when the session ends. Digest, report and
/// failure counts only — never a digest, a report or the observer model.
pub(super) const OBSERVER_SESSION: EventRule = EventRule {
    name: "observer_session",
    since: 5,
    properties: &[
        ("digest_count", optional(count())),
        ("report_count", optional(count())),
        ("failed_count", optional(count())),
    ],
};

/// `advisor_ask` (v5): one experimental `advisor.ask` consultation
/// (`pa-advisor`). The outcome and duration only — never the question, the
/// transcript, the advice or the advisor model.
pub(super) const ADVISOR_ASK: EventRule = EventRule {
    name: "advisor_ask",
    since: 5,
    properties: &[
        (
            "outcome",
            required(enum_rule(&["ok", "error", "invalid"], "error")),
        ),
        ("duration_ms", optional(duration())),
    ],
};

/// `lsp_session` (v6): one session that used the `pa-lsp` feature's
/// language servers (a server started, an `rlm.lsp` call, or a diagnostics
/// delivery), sent when the session ends. Counts only — never a server
/// name or command, a path, a symbol or a diagnostic.
pub(super) const LSP_SESSION: EventRule = EventRule {
    name: "lsp_session",
    since: 6,
    properties: &[
        ("servers_configured", optional(count())),
        ("servers_started", optional(count())),
        ("requests", optional(count())),
        ("request_errors", optional(count())),
        ("diagnostic_deliveries", optional(count())),
        ("diagnostics_delivered", optional(count())),
        ("server_failures", optional(count())),
    ],
};

/// `bash_sleep_refused` (v7): the `sleep` guard refused a command that
/// starts with a long foreground sleep, sent through the `telemetry.emit`
/// kernel bridge. No properties — never the command or the sleep's length.
pub(super) const BASH_SLEEP_REFUSED: EventRule = EventRule {
    name: "bash_sleep_refused",
    since: 7,
    properties: &[],
};

/// `bash_timeout_backgrounded` (v7): a command passed its `timeout` and was
/// moved to the background instead of killed, sent through the
/// `telemetry.emit` kernel bridge. The limit in seconds only — never the
/// command or its output.
pub(super) const BASH_TIMEOUT_BACKGROUNDED: EventRule = EventRule {
    name: "bash_timeout_backgrounded",
    since: 7,
    properties: &[("timeout_seconds", required(count()))],
};

/// `bash_edit_diff` (v9): one `bash()` command whose working-tree changes
/// were diffed for display, or skipped, from the kernel manager's seam.
/// Counts, a millisecond figure and closed vocabularies only — never a
/// path, the command or file content.
pub(super) const BASH_EDIT_DIFF: EventRule = EventRule {
    name: "bash_edit_diff",
    since: 9,
    properties: &[
        (
            "outcome",
            required(enum_rule(
                &[
                    "shown",
                    "empty",
                    "unavailable",
                    "shared",
                    "skipped",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        (
            "skip_reason",
            optional(enum_rule(
                &[
                    "off",
                    "git_operation",
                    "not_a_repo",
                    "given_up",
                    "sandbox",
                    "background",
                    "interrupted",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        ("files_changed", required(count())),
        ("snapshot_ms", required(count())),
    ],
};

/// `monitor_started` (v7): one `rlm.monitor` armed, sent through the
/// `telemetry.emit` kernel bridge. What it follows and whether it has no
/// timeout — never the command, the URL, the pattern or the description.
pub(super) const MONITOR_STARTED: EventRule = EventRule {
    name: "monitor_started",
    since: 7,
    properties: &[
        (
            "source",
            required(enum_rule(
                &["command", "handle", "websocket", "unknown"],
                "unknown",
            )),
        ),
        ("persistent", required(boolean())),
    ],
};

/// `subagent_stop_sweep` (v10): one sweeping Stop (`/stop`, the ACP stop)
/// ended the session's running RLM children. The parent session's id, how
/// many it ended and whether `resumeAfterStop` left them resumable — never
/// child ids, names or tasks.
pub(super) const SUBAGENT_STOP_SWEEP: EventRule = EventRule {
    name: "subagent_stop_sweep",
    since: 10,
    properties: &[
        ("session_id", required(uuid())),
        ("swept", required(count())),
        ("resumable", required(boolean())),
    ],
};

/// `subagent_resume_after_stop` (v10): the parent's model sent a message to
/// a child a sweeping Stop ended. The parent session's id and the outcome
/// (`resumed`, or the refusal code) only.
pub(super) const SUBAGENT_RESUME_AFTER_STOP: EventRule = EventRule {
    name: "subagent_resume_after_stop",
    since: 10,
    properties: &[
        ("session_id", required(uuid())),
        (
            "outcome",
            required(enum_rule(
                &[
                    "resumed",
                    "not_main",
                    "not_live",
                    "not_typed",
                    "check_failed",
                    "not_resumable",
                    "changed_in_set_up",
                ],
                "check_failed",
            )),
        ),
    ],
};

/// `ship_started` (v11): one `/ship` or `/steward` start (`pa-ship`): a
/// watch, a review without one, or neither, why no watch started, the
/// review's level and what the put-up did. Never a repository, branch,
/// pull request or login.
pub(super) const SHIP_STARTED: EventRule = EventRule {
    name: "ship_started",
    since: 11,
    properties: &[
        (
            "kind",
            required(enum_rule(&["watch", "review_only", "no_watch"], "no_watch")),
        ),
        (
            "reason",
            optional(nullable_enum_rule(
                &[
                    "flag_off",
                    "not_typed",
                    "hosted_agent",
                    "no_fence",
                    "bypass",
                    "elsewhere",
                    "other",
                ],
                "other",
            )),
        ),
        (
            "effort_level",
            optional(nullable_enum_rule(
                &["low", "medium", "high", "xhigh", "max", "other"],
                "other",
            )),
        ),
        ("committed", optional(boolean())),
        ("pushed", optional(boolean())),
        ("opened", optional(boolean())),
    ],
};

/// `ship_look` (v11): one watch pass's look at its pull request: what woke
/// it, what it saw, the watch's look count and the time since its last
/// look.
pub(super) const SHIP_LOOK: EventRule = EventRule {
    name: "ship_look",
    since: 11,
    properties: &[
        (
            "cause",
            required(enum_rule(
                &["typed_line", "wakeup", "background_task", "other"],
                "other",
            )),
        ),
        (
            "result",
            required(enum_rule(
                &["not_known", "unread", "ended", "head_moved"],
                "not_known",
            )),
        ),
        ("count", optional(count())),
        ("wait_ms", optional(duration())),
    ],
};

/// `ship_ended` (v11): a watch ended: why, its look count and its length.
pub(super) const SHIP_ENDED: EventRule = EventRule {
    name: "ship_ended",
    since: 11,
    properties: &[
        (
            "reason",
            required(enum_rule(
                &[
                    "merged",
                    "closed",
                    "time_limit",
                    "mark_changed",
                    "no_wakeup",
                    "model_stop",
                    "typed_stop",
                    "new_start",
                    "new_conversation",
                    "wakeup_cancelled",
                    "chain_ended",
                    "start_interrupted",
                    "no_looks",
                    "unread",
                    "flag_off",
                    "other_checkout",
                    "other_base",
                    "other",
                ],
                "other",
            )),
        ),
        ("count", optional(count())),
        ("duration_ms", optional(duration())),
    ],
};

/// `ship_merge_refused` (v11): the watch's pre-merge check refused a
/// listed merge (the base, or the pull request's own branch) and why.
pub(super) const SHIP_MERGE_REFUSED: EventRule = EventRule {
    name: "ship_merge_refused",
    since: 11,
    properties: &[
        (
            "kind",
            required(enum_rule(&["base", "own_branch", "other"], "other")),
        ),
        (
            "reason",
            required(enum_rule(
                &[
                    "never_edit",
                    "symlink",
                    "limit",
                    "unread",
                    "base_unconfirmed",
                    "other",
                ],
                "other",
            )),
        ),
    ],
};

/// `workflow_run_agent` (v4): one Workflow V1 `workflow.run_agent` kernel
/// host request settled by the host (the fork's `pa-workflow` feature).
/// Terminal classification, timing, and token totals only — never the
/// prompt, the result text, node or request ids, or any model id.
pub(super) const WORKFLOW_RUN_AGENT: EventRule = EventRule {
    name: "workflow_run_agent",
    since: 4,
    properties: &[
        (
            "outcome",
            required(enum_rule(
                &["completed", "failed", "cancelled", "execution_unknown"],
                "failed",
            )),
        ),
        (
            "stop_reason",
            required(enum_rule(
                &[
                    "completed",
                    "caller_aborted",
                    "model_resolution_failed",
                    "provider_failed",
                    "result_missing",
                    "result_too_large",
                    "usage_invalid",
                    "unexpected_tool_call",
                    "host_failed",
                    "drain_timeout",
                    "terminal_capture_ambiguous",
                ],
                "host_failed",
            )),
        ),
        (
            "turns_started",
            required(PropKind::Number {
                max: 1,
                integer: true,
                nullable: false,
            }),
        ),
        ("duration_ms", required(duration())),
        ("total_tokens", required(tokens())),
        ("budget_exhausted", required(boolean())),
    ],
};

/// `learning_report` (v4): one parsed `prime-agent learning` invocation (the
/// fork's `pa-learning` feature): which report (or `backfill`, whose `days`
/// counts the day files it wrote; or one of the self-repair loop's
/// `issues`, `show`, `fix`, `accept`, `reject`, additive), how it ended (a p-value or a label
/// reported, everything withheld, or an error), how many sealed days it read
/// and sealed, whether backfill was folded in, and the duration — never
/// a fingerprint, a path, a rate, or a p-value.
pub(super) const LEARNING_REPORT: EventRule = EventRule {
    name: "learning_report",
    since: 4,
    properties: &[
        (
            "subcommand",
            required(enum_rule(
                &[
                    "report",
                    "trajectory",
                    "backfill",
                    "issues",
                    "show",
                    "fix",
                    "accept",
                    "reject",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        (
            "outcome",
            required(enum_rule(&["reported", "withheld", "failed"], "failed")),
        ),
        ("days", required(count())),
        ("sealed", required(count())),
        ("backfill", required(boolean())),
        ("duration_ms", required(duration())),
    ],
};

/// `workspace_trust_decision` (v4): the user decided whether a workspace's
/// project configuration (executable settings keys, system-prompt files,
/// prompt templates, project skills) may load. Where the decision came from
/// and what it was - never the workspace path or what it contains.
pub(super) const WORKSPACE_TRUST_DECISION: EventRule = EventRule {
    name: "workspace_trust_decision",
    since: 4,
    properties: &[
        (
            "source",
            required(enum_rule(
                &["prompt", "flag", "command", "unknown"],
                "unknown",
            )),
        ),
        (
            "decision",
            required(enum_rule(&["trusted", "denied", "unknown"], "unknown")),
        ),
        ("content_changed", required(boolean())),
    ],
};

/// `anthropic_shared_auth` (v4): the shared Anthropic account store
/// (`~/.anthropic-accounts`, the fork's `pa-anthropic-auth`) serving the
/// `anthropic` provider, reported once per process at the end of the first
/// agent run after the store answered a request: how its first credential
/// was obtained (or `failed` when none was), and the process's refresh and
/// failure counts so far, plus (additive) the auth.json logins it moved
/// into the store, the 401s it recovered, the 429s it moved to another
/// login, the usage polls it sent and saw fail, and its routing: requests
/// sent past the first login by quota policy or killswitch, requests
/// refused locally, sticky sessions assigned and moved — never an account
/// id, email, label, session id or token.
pub(super) const ANTHROPIC_SHARED_AUTH: EventRule = EventRule {
    name: "anthropic_shared_auth",
    since: 4,
    properties: &[
        (
            "source",
            required(enum_rule(
                &[
                    "store",
                    "refreshed",
                    "adopted",
                    "claude_code",
                    "failed",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        ("refreshed", required(count())),
        ("failed", required(count())),
        ("migrated", optional(count())),
        ("recovered", optional(count())),
        ("rotated", optional(count())),
        ("polled", optional(count())),
        ("poll_failed", optional(count())),
        ("quota_routed", optional(count())),
        ("blocked", optional(count())),
        ("sticky_assigned", optional(count())),
        ("sticky_migrated", optional(count())),
    ],
};

/// `dream_run` (v4): one parsed `prime-agent dream` invocation (the fork's
/// `pa-dream` feature). Subcommand, task and outcome vocabularies, rollout
/// and probe counts, whether a better policy was adopted, and the duration —
/// never a path, a seed, a tree or policy id, or a score.
pub(super) const DREAM_RUN: EventRule = EventRule {
    name: "dream_run",
    since: 4,
    properties: &[
        (
            "subcommand",
            required(enum_rule(
                &[
                    "loop",
                    "experiment",
                    "rollout",
                    "replay",
                    "improve",
                    "status",
                    "show",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        (
            "task",
            required(enum_rule(
                &[
                    "circle-packing",
                    "sum-difference",
                    "python-speedup",
                    "autocorrelation",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        (
            "outcome",
            required(enum_rule(&["completed", "failed", "unavailable"], "failed")),
        ),
        ("rollouts", required(count())),
        ("probes", required(count())),
        ("improved", required(boolean())),
        ("duration_ms", required(duration())),
    ],
};

/// `dream_session_run` (v4): one in-session Dream-RSI run or experiment
/// (the fork's `pa-dream` feature: the kernel skill's `dream.run` /
/// `dream.experiment` or `/dream`) reaching its end. Kind, surface, task and
/// outcome vocabularies, the two token-spending toggles, the seed count,
/// whether a better policy was adopted, and the duration — never a path, a
/// seed, a model, a run id or a score.
pub(super) const DREAM_SESSION_RUN: EventRule = EventRule {
    name: "dream_session_run",
    since: 4,
    properties: &[
        (
            "kind",
            required(enum_rule(&["run", "experiment", "unknown"], "unknown")),
        ),
        (
            "surface",
            required(enum_rule(&["skill", "command", "unknown"], "unknown")),
        ),
        (
            "task",
            required(enum_rule(
                &[
                    "circle-packing",
                    "sum-difference",
                    "python-speedup",
                    "autocorrelation",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        (
            "outcome",
            required(enum_rule(&["completed", "cancelled", "failed"], "failed")),
        ),
        ("llm_proposer", required(boolean())),
        ("llm_dreamer", required(boolean())),
        ("seeds", required(count())),
        ("improved", required(boolean())),
        ("duration_ms", required(duration())),
    ],
};

/// `cli command used` (v4): one run of a `prime-agent` CLI surface without
/// an event of its own: the named-session flags (`--name` opening or
/// creating, `--list-sessions`, `--delete-session`), `prime-agent create`,
/// and `prime-agent trust --list`. The surface, its outcome, and (for
/// `--name`) whether it created the session — never a session name, id,
/// or path.
pub(super) const CLI_COMMAND_USED: EventRule = EventRule {
    name: "cli command used",
    since: 4,
    properties: &[
        (
            "command",
            required(enum_rule(
                &[
                    "name",
                    "list_sessions",
                    "delete_session",
                    "create",
                    "trust_list",
                    "unknown",
                ],
                "unknown",
            )),
        ),
        (
            "outcome",
            required(enum_rule(&["ok", "error", "unknown"], "unknown")),
        ),
        ("created", optional(boolean())),
    ],
};

/// `acp session load` (v4): one ACP `session/load` request the ACP
/// transport answered. The outcome only — never the session id, its cwd,
/// or its MCP servers.
pub(super) const ACP_SESSION_LOAD: EventRule = EventRule {
    name: "acp session load",
    since: 4,
    properties: &[(
        "outcome",
        required(enum_rule(&["loaded", "failed"], "failed")),
    )],
};

/// `image delegation` (v2): one image-carrying turn delegated to a child
/// running the resolved `settings.imageModel` (the supervisor-backed
/// routing for text-only session models). Outcome only — never the
/// prompt, the child's answer, or any model id.
pub(super) const IMAGE_DELEGATION: EventRule = EventRule {
    name: "image delegation",
    since: 2,
    properties: &[
        ("session_id", required(uuid())),
        (
            "outcome",
            required(enum_rule(IMAGE_DELEGATION_OUTCOMES, "failed")),
        ),
    ],
};

/// `vision read` (v4): one `vision.read` kernel host request (the
/// `attach_image` skill on a text-only session model delegating its images
/// to a child on the resolved `settings.imageModel`). The parent session's
/// id, the outcome (`refused` before any child spawned: no usable image
/// model, blocked images, or the allowlist), and how many images it
/// carried — never the question, the reading, a path, or a model id.
pub(super) const VISION_READ: EventRule = EventRule {
    name: "vision read",
    since: 4,
    properties: &[
        ("session_id", required(uuid())),
        (
            "outcome",
            required(enum_rule(&["answered", "failed", "refused"], "failed")),
        ),
        ("image_count", required(count())),
    ],
};

pub(super) const HARNESS_REFINEMENTS_CHANGED: EventRule = EventRule {
    name: "harness refinements changed",
    since: 2,
    properties: &[("enabled", required(boolean()))],
};

/// Adoption of the web search provider setting: the chosen provider's id only.
pub(super) const WEB_SEARCH_PROVIDER_CHANGED: EventRule = EventRule {
    name: "web search provider changed",
    since: 2,
    properties: &[(
        "provider",
        required(enum_rule(&["serper", "eco"], "serper")),
    )],
};
