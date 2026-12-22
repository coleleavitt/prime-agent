//! Session and run events: `agent started`, `agent run completed`, `agent session ended`, commands, autocompaction.

use super::{
    ERROR_CATEGORIES,
    ERROR_SUBTYPES,
    EventRule,
    MODEL_CATEGORIES,
    PROVIDER_CATEGORIES,
    PropKind,
    RUN_OUTCOMES,
    RUN_TRIGGERS,
    STOP_REASONS,
    TERMINAL_OUTCOMES,
    boolean,
    cost,
    count,
    duration,
    enum_rule,
    free_string,
    nullable_enum_rule,
    optional,
    required,
    tokens,
    uuid,
};

/// Session creation, depth-0 only.
pub(super) const AGENT_STARTED: EventRule = EventRule {
    name: "agent started",
    since: 1,
    properties: &[
        ("session_id", required(uuid())),
        ("skill_count", optional(count())),
        ("python_skill_count", optional(count())),
        // Settings adoption (schema v4, additive): how the session was
        // configured, as categories and counts — never a model id, a
        // budget figure, or a path.
        ("length_continuations", optional(count())),
        (
            "repetition_guard",
            optional(enum_rule(&["off", "reasoning", "all"], "reasoning")),
        ),
        ("fallback_model_count", optional(count())),
        (
            "context_cap_source",
            optional(enum_rule(&["none", "global", "project"], "none")),
        ),
        (
            "kernel_environment",
            optional(enum_rule(&["inherit", "scrub_credentials"], "inherit")),
        ),
        // The effective OS sandbox mode (the `sandbox` setting or
        // `--sandbox`): the category only, never a path or a root count.
        (
            "sandbox_mode",
            optional(enum_rule(&["off", "read_only", "workspace_write"], "off")),
        ),
    ],
};

/// `agent run completed` (v1, enriched in v2): run finalize.
pub(super) const AGENT_RUN_COMPLETED: EventRule = EventRule {
    name: "agent run completed",
    since: 1,
    properties: &[
        ("session_id", required(uuid())),
        ("outcome", required(enum_rule(RUN_OUTCOMES, "error"))),
        ("duration_ms", required(duration())),
        ("visible_ttft_ms", optional(duration())),
        ("first_model_event_ms", optional(duration())),
        ("model_latency_ms", optional(duration())),
        ("max_model_latency_ms", optional(duration())),
        ("model_call_count", optional(count())),
        ("turn_count", optional(count())),
        ("tool_call_count", optional(count())),
        ("tool_error_count", optional(count())),
        ("input_tokens", optional(tokens())),
        ("output_tokens", optional(tokens())),
        ("cache_read_tokens", optional(tokens())),
        ("cache_write_tokens", optional(tokens())),
        ("total_tokens", optional(tokens())),
        ("compaction_count", optional(count())),
        ("retry_count", optional(count())),
        ("failover_count", optional(count())),
        (
            "provider_category",
            optional(enum_rule(PROVIDER_CATEGORIES, "custom")),
        ),
        (
            "model_category",
            optional(enum_rule(MODEL_CATEGORIES, "custom")),
        ),
        (
            "error_category",
            optional(nullable_enum_rule(ERROR_CATEGORIES, "other")),
        ),
        ("run_id", optional(uuid())),
        ("run_index", optional(count())),
        ("trigger", optional(enum_rule(RUN_TRIGGERS, "unknown"))),
        ("stop_reason", optional(enum_rule(STOP_REASONS, "unknown"))),
        (
            "terminal_outcome",
            optional(enum_rule(TERMINAL_OUTCOMES, "unknown")),
        ),
        ("successful_model_call_count", optional(count())),
        ("usage_complete", optional(boolean())),
        ("estimated_cost_usd", optional(cost())),
        (
            "error_subtype",
            optional(enum_rule(ERROR_SUBTYPES, "unknown")),
        ),
        ("first_reasoning_ms", optional(duration())),
        ("run_to_first_text_ms", optional(duration())),
        ("tool_duration_ms", optional(duration())),
        ("retry_wait_ms", optional(duration())),
        ("compaction_duration_ms", optional(duration())),
        ("max_stream_gap_ms", optional(duration())),
        // The folded per-run aggregates (one event per run):
        ("model_latency_p50_ms", optional(duration())),
        ("model_error_count", optional(count())),
        ("error_authentication_count", optional(count())),
        ("error_rate_limit_count", optional(count())),
        ("error_timeout_count", optional(count())),
        ("error_context_limit_count", optional(count())),
        ("error_network_count", optional(count())),
        ("error_provider_unavailable_count", optional(count())),
        ("error_other_count", optional(count())),
        ("tool_read_call_count", optional(count())),
        ("tool_read_error_count", optional(count())),
        ("tool_read_duration_ms", optional(duration())),
        ("tool_read_max_duration_ms", optional(duration())),
        ("tool_write_call_count", optional(count())),
        ("tool_write_error_count", optional(count())),
        ("tool_write_duration_ms", optional(duration())),
        ("tool_write_max_duration_ms", optional(duration())),
        ("tool_edit_call_count", optional(count())),
        ("tool_edit_error_count", optional(count())),
        ("tool_edit_duration_ms", optional(duration())),
        ("tool_edit_max_duration_ms", optional(duration())),
        ("tool_bash_call_count", optional(count())),
        ("tool_bash_error_count", optional(count())),
        ("tool_bash_duration_ms", optional(duration())),
        ("tool_bash_max_duration_ms", optional(duration())),
        ("tool_grep_call_count", optional(count())),
        ("tool_grep_error_count", optional(count())),
        ("tool_grep_duration_ms", optional(duration())),
        ("tool_grep_max_duration_ms", optional(duration())),
        ("tool_find_call_count", optional(count())),
        ("tool_find_error_count", optional(count())),
        ("tool_find_duration_ms", optional(duration())),
        ("tool_find_max_duration_ms", optional(duration())),
        ("tool_ls_call_count", optional(count())),
        ("tool_ls_error_count", optional(count())),
        ("tool_ls_duration_ms", optional(duration())),
        ("tool_ls_max_duration_ms", optional(duration())),
        ("tool_ipython_call_count", optional(count())),
        ("tool_ipython_error_count", optional(count())),
        ("tool_ipython_duration_ms", optional(duration())),
        ("tool_ipython_max_duration_ms", optional(duration())),
        ("mcp_tool_call_count", optional(count())),
        ("mcp_tool_error_count", optional(count())),
        ("mcp_tool_duration_ms", optional(duration())),
        ("mcp_tool_max_duration_ms", optional(duration())),
        ("custom_tool_call_count", optional(count())),
        ("custom_tool_error_count", optional(count())),
        ("custom_tool_duration_ms", optional(duration())),
        ("custom_tool_max_duration_ms", optional(duration())),
        // Runtime behaviours (schema v4, additive): `fallbackModels` taking
        // over (a provider backup serving the same model stays
        // `failover_count` only), repetition-guard trips, and empty final
        // turns the loop discarded and re-requested.
        ("fallback_model_switch_count", optional(count())),
        ("repetition_guard_trip_count", optional(count())),
        ("empty_turn_retry_count", optional(count())),
    ],
};

/// Session dispose.
pub(super) const AGENT_SESSION_ENDED: EventRule = EventRule {
    name: "agent session ended",
    since: 1,
    properties: &[
        ("session_id", required(uuid())),
        ("duration_ms", required(duration())),
        ("prompt_count", optional(count())),
        ("run_count", optional(count())),
        ("successful_run_count", optional(count())),
        ("failed_run_count", optional(count())),
        ("aborted_run_count", optional(count())),
        ("tool_call_count", optional(count())),
        ("compaction_count", optional(count())),
        ("model_call_count", optional(count())),
        ("input_tokens", optional(tokens())),
        ("output_tokens", optional(tokens())),
        ("cache_read_tokens", optional(tokens())),
        ("cache_write_tokens", optional(tokens())),
        ("total_tokens", optional(tokens())),
        (
            "terminal_outcome",
            optional(enum_rule(TERMINAL_OUTCOMES, "unknown")),
        ),
        // The folded per-session counters:
        ("retry_count", optional(count())),
        ("failover_count", optional(count())),
        ("model_error_count", optional(count())),
        ("skill_use_count", optional(count())),
        ("mcp_connector_use_count", optional(count())),
        ("kernel_bootstrap_count", optional(count())),
        ("kernel_bootstrap_cold_count", optional(count())),
        ("kernel_bootstrap_failed_count", optional(count())),
        ("kernel_bootstrap_max_ms", optional(duration())),
        ("rlm_child_usage_count", optional(count())),
        ("rlm_child_input_tokens", optional(tokens())),
        ("rlm_child_output_tokens", optional(tokens())),
        ("rlm_child_cache_read_tokens", optional(tokens())),
        ("rlm_child_cache_write_tokens", optional(tokens())),
        ("rlm_child_cost", optional(cost())),
        ("feature_model_initiated_count", optional(count())),
        ("feature_model_completed_count", optional(count())),
        ("feature_model_failed_count", optional(count())),
        ("feature_model_canceled_count", optional(count())),
        ("feature_model_unavailable_count", optional(count())),
        ("feature_login_initiated_count", optional(count())),
        // Claude Code custom commands (`.claude/commands`, schema v5,
        // additive): admitted prompts a custom command expanded. Never the
        // command's name or text.
        ("custom_command_use_count", optional(count())),
        // Session context rows (schema v5, additive): the first-turn
        // context rows, their deltas, and the per-turn reminder rows that
        // reached the model. Counts only, never the text.
        ("session_context_row_count", optional(count())),
        ("session_context_update_count", optional(count())),
        ("system_reminder_count", optional(count())),
        ("feature_login_completed_count", optional(count())),
        ("feature_login_failed_count", optional(count())),
        ("feature_login_canceled_count", optional(count())),
        ("feature_login_unavailable_count", optional(count())),
        ("feature_logout_initiated_count", optional(count())),
        ("feature_logout_completed_count", optional(count())),
        ("feature_logout_failed_count", optional(count())),
        ("feature_logout_canceled_count", optional(count())),
        ("feature_logout_unavailable_count", optional(count())),
        ("feature_effort_initiated_count", optional(count())),
        ("feature_effort_completed_count", optional(count())),
        ("feature_effort_failed_count", optional(count())),
        ("feature_effort_canceled_count", optional(count())),
        ("feature_effort_unavailable_count", optional(count())),
        ("feature_goal_initiated_count", optional(count())),
        ("feature_goal_completed_count", optional(count())),
        ("feature_goal_failed_count", optional(count())),
        ("feature_goal_canceled_count", optional(count())),
        ("feature_goal_unavailable_count", optional(count())),
        ("feature_new_initiated_count", optional(count())),
        ("feature_new_completed_count", optional(count())),
        ("feature_new_failed_count", optional(count())),
        ("feature_new_canceled_count", optional(count())),
        ("feature_new_unavailable_count", optional(count())),
        ("feature_resume_initiated_count", optional(count())),
        ("feature_resume_completed_count", optional(count())),
        ("feature_resume_failed_count", optional(count())),
        ("feature_resume_canceled_count", optional(count())),
        ("feature_resume_unavailable_count", optional(count())),
        ("feature_fork_initiated_count", optional(count())),
        ("feature_fork_completed_count", optional(count())),
        ("feature_fork_failed_count", optional(count())),
        ("feature_fork_canceled_count", optional(count())),
        ("feature_fork_unavailable_count", optional(count())),
        ("feature_clone_initiated_count", optional(count())),
        ("feature_clone_completed_count", optional(count())),
        ("feature_clone_failed_count", optional(count())),
        ("feature_clone_canceled_count", optional(count())),
        ("feature_clone_unavailable_count", optional(count())),
        ("feature_tree_initiated_count", optional(count())),
        ("feature_tree_completed_count", optional(count())),
        ("feature_tree_failed_count", optional(count())),
        ("feature_tree_canceled_count", optional(count())),
        ("feature_tree_unavailable_count", optional(count())),
        ("feature_feedback_initiated_count", optional(count())),
        ("feature_feedback_completed_count", optional(count())),
        ("feature_feedback_failed_count", optional(count())),
        ("feature_feedback_canceled_count", optional(count())),
        ("feature_feedback_unavailable_count", optional(count())),
        // Runtime behaviours (schema v4, additive), counts only: fallback
        // model switches and repetition-guard trips (summed over runs),
        // length auto-continues,
        // `/harness` enable and disable flips, `refine.preview` calls and
        // `refine.run(plan_id=)` runs, and `present_artifact` previews.
        ("fallback_model_switch_count", optional(count())),
        ("repetition_guard_trip_count", optional(count())),
        ("length_continuation_count", optional(count())),
        ("harness_enable_count", optional(count())),
        ("harness_disable_count", optional(count())),
        ("refine_preview_count", optional(count())),
        ("refine_plan_run_count", optional(count())),
        ("artifact_present_count", optional(count())),
        ("empty_turn_retry_count", optional(count())),
        // Dropped-tool-call retries (upstream #2530), counts only.
        ("tool_intent_recovery_count", optional(count())),
        // `rlm.messaging_stats()` reads (upstream #2352), counts only.
        ("messaging_stats_read_count", optional(count())),
        // `rlm.watch.path` registrations (upstream #2351), counts only.
        ("path_watch_register_count", optional(count())),
        // `/cwd` changes (upstream #2528), counts only.
        ("cwd_change_count", optional(count())),
        // Package harness entries mounted read-only (upstream #2298), counts only.
        ("package_harness_entry_count", optional(count())),
        // Refinements a conversation rewind rolled back or kept, counts only.
        ("rewind_refinement_rollback_count", optional(count())),
        ("rewind_refinement_kept_count", optional(count())),
    ],
};

/// `agent command used` (v1): builtin command names only, never arguments.
/// The TUI client sends it with the base properties and the command name
/// alone (TS `captureAgentCommandUsed`), so it carries no session id.
pub(super) const AGENT_COMMAND_USED: EventRule = EventRule {
    name: "agent command used",
    since: 1,
    properties: &[("command_name", required(free_string(64)))],
};

/// Adoption of the automatic compaction percentage setting; no session content.
pub(super) const AUTOCOMPACT_THRESHOLD_CHANGED: EventRule = EventRule {
    name: "autocompact threshold changed",
    since: 2,
    properties: &[(
        "threshold_percent",
        required(PropKind::Number {
            max: 100,
            integer: false,
            nullable: false,
        }),
    )],
};
