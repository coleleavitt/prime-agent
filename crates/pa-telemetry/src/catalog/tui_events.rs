//! Interactive client events: the image fallback, rendered bash cells, and the `tui exit` adoption counters.

use super::{
    EventRule,
    IMAGE_FALLBACK_ACTIONS,
    boolean,
    count,
    duration,
    enum_rule,
    optional,
    required,
};

/// `tui image fallback` (v2): the interactive client's image-routing
/// fallback dialog — an image-bearing prompt met a text-only model with
/// no configured imageModel. The panel's mounting and its landed
/// three-way choice, never the prompt text or image bytes.
pub(super) const TUI_IMAGE_FALLBACK: EventRule = EventRule {
    name: "tui image fallback",
    since: 2,
    properties: &[(
        "action",
        required(enum_rule(IMAGE_FALLBACK_ACTIONS, "cancel")),
    )],
};

/// A settled ipython cell that rendered as bash (v2): its executed
/// `bash()` line share and command count, never command text. One of the
/// standalone TUI events (with `agent command used`), tracked per render
/// by the upstream #3307 addition and kept intact.
pub(super) const TUI_IPYTHON_BASH_RENDERED: EventRule = EventRule {
    name: "tui ipython bash rendered",
    since: 2,
    properties: &[
        ("bash_lines", required(count())),
        ("cell_lines", required(count())),
        ("count", required(count())),
    ],
};

/// `tui exit` (v1, enriched): one per interactive session run (each agents
/// view handoff ends one), carrying that run's adoption counters (the TUI
/// interactions, the client-side feature outcomes, the input-stage counts
/// and maxima) instead of one event per interaction.
pub(super) const TUI_EXIT: EventRule = EventRule {
    name: "tui exit",
    since: 1,
    properties: &[
        (
            "exit_reason",
            required(enum_rule(
                &["ctrl_c_twice", "ctrl_d", "session_request", "daemon_closed"],
                "daemon_closed",
            )),
        ),
        ("turn_active", required(boolean())),
        ("tui_scroll_count", optional(count())),
        ("tui_live_tool_timer_count", optional(count())),
        ("tui_selection_count", optional(count())),
        ("tui_click_count", optional(count())),
        ("tui_menu_open_count", optional(count())),
        ("tui_activity_open_count", optional(count())),
        ("tui_subagents_open_count", optional(count())),
        ("tui_scoped_agent_count", optional(count())),
        ("tui_image_paste_count", optional(count())),
        ("tui_input_queued_count", optional(count())),
        ("tui_queue_edit_count", optional(count())),
        ("tui_prompt_stash_count", optional(count())),
        ("tui_bash_shortcut_count", optional(count())),
        ("tui_bash_bang_count", optional(count())),
        ("tui_external_editor_count", optional(count())),
        ("tui_scoped_models_count", optional(count())),
        ("tui_suspend_count", optional(count())),
        ("tui_agents_action_count", optional(count())),
        ("tui_enhanced_keys_kitty", optional(boolean())),
        ("tui_enhanced_keys_modify_other_keys", optional(boolean())),
        ("tui_hyperlinks_enabled", optional(boolean())),
        // Mermaid adoption (added in schema v4, additive): the run's `markdown.mermaid`
        // mode at exit and its settled diagrams, each counted once (never per repaint),
        // by outcome; `tui_mermaid_rotated` counts the axis flips, a subset of
        // `tui_mermaid_rendered`. Counts only, never diagram text.
        (
            "tui_mermaid_mode",
            optional(enum_rule(&["off", "final", "streaming"], "streaming")),
        ),
        ("tui_mermaid_rendered", optional(count())),
        ("tui_mermaid_kept_source", optional(count())),
        ("tui_mermaid_rotated", optional(count())),
        // Client adoption (schema v4, additive): `/switch <n|id>` session
        // switches, `/fork --replace` and `/clone --replace` launches, and
        // the plan-mode toggles the key and `--plan` submit (both ride
        // `/plan`, whose `plan mode toggled` reports them as `command`).
        ("tui_session_switch_count", optional(count())),
        ("tui_fork_replace_count", optional(count())),
        ("tui_clone_replace_count", optional(count())),
        ("tui_plan_key_count", optional(count())),
        ("tui_plan_flag_count", optional(count())),
        // Claude Code editor settings (schema v5, additive): the run's
        // `editorMode` is `vim`, and a `statusLine` command is configured.
        // Flags only, never the command.
        ("tui_vim_mode", optional(boolean())),
        ("tui_status_line", optional(boolean())),
        // Inline-image adoption (added in schema v4, additive): the terminal's image
        // protocol and the presented-artifact previews the run placed as real images,
        // each counted once (never per repaint). Counts only, never image content.
        (
            "tui_inline_images",
            optional(enum_rule(&["kitty", "iterm2", "off"], "off")),
        ),
        ("tui_inline_image_count", optional(count())),
        ("feature_model_initiated_count", optional(count())),
        ("feature_model_completed_count", optional(count())),
        ("feature_model_failed_count", optional(count())),
        ("feature_model_canceled_count", optional(count())),
        ("feature_model_unavailable_count", optional(count())),
        ("feature_login_initiated_count", optional(count())),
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
        ("input_received_count", optional(count())),
        ("input_queued_count", optional(count())),
        ("input_preparation_count", optional(count())),
        ("input_dispatch_count", optional(count())),
        ("input_admitted_count", optional(count())),
        ("input_terminal_count", optional(count())),
        ("input_submitted_count", optional(count())),
        ("input_rejected_count", optional(count())),
        ("input_first_visible_status_count", optional(count())),
        ("input_cancellation_to_idle_count", optional(count())),
        ("input_received_max_ms", optional(duration())),
        ("input_queued_max_ms", optional(duration())),
        ("input_preparation_max_ms", optional(duration())),
        ("input_dispatch_max_ms", optional(duration())),
        ("input_admitted_max_ms", optional(duration())),
        ("input_terminal_max_ms", optional(duration())),
        ("input_submitted_max_ms", optional(duration())),
        ("input_rejected_max_ms", optional(duration())),
        ("input_first_visible_status_max_ms", optional(duration())),
        ("input_cancellation_to_idle_max_ms", optional(duration())),
    ],
};
