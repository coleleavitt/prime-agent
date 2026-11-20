//! Lifecycle events: onboarding, startup, installation, daemon incidents, and the update phases.

use super::{
    ACQUISITION_METHODS,
    AUTH_CATEGORIES,
    EventRule,
    INSTALLATION_ACTIONS,
    INSTALLATION_OUTCOMES,
    INSTALLATION_REASONS,
    INSTALLATION_SOURCES,
    INSTALLATION_STAGES,
    ONBOARDING_ENTRY_REASONS,
    ONBOARDING_OUTCOMES,
    ONBOARDING_STAGES,
    PROVIDER_CATEGORIES,
    PropKind,
    READY_KINDS,
    RUN_OUTCOMES,
    STARTUP_KINDS,
    STARTUP_OUTCOMES,
    STARTUP_STAGES,
    TIMING_SCOPES,
    VALIDATION_SCOPES,
    count,
    duration,
    enum_rule,
    free_string,
    optional,
    required,
    uuid,
    version,
};

/// The onboarding journey's real stages only.
pub(super) const ONBOARDING_STAGE: EventRule = EventRule {
    name: "onboarding stage",
    since: 2,
    properties: &[
        ("onboarding_id", required(uuid())),
        ("stage", required(enum_rule(ONBOARDING_STAGES, "unknown"))),
        (
            "outcome",
            required(enum_rule(ONBOARDING_OUTCOMES, "unknown")),
        ),
        ("duration_ms", optional(duration())),
        (
            "auth_category",
            optional(enum_rule(AUTH_CATEGORIES, "none")),
        ),
        (
            "acquisition_method",
            optional(enum_rule(ACQUISITION_METHODS, "unknown")),
        ),
        (
            "validation_scope",
            optional(enum_rule(VALIDATION_SCOPES, "unchecked")),
        ),
        (
            "entry_reason",
            optional(enum_rule(ONBOARDING_ENTRY_REASONS, "unknown")),
        ),
        (
            "timing_scope",
            optional(enum_rule(TIMING_SCOPES, "system_work")),
        ),
    ],
};

/// The onboarding flow's terminal outcome.
pub(super) const ONBOARDING_COMPLETED: EventRule = EventRule {
    name: "onboarding completed",
    since: 1,
    properties: &[
        ("duration_ms", required(duration())),
        ("outcome", required(enum_rule(RUN_OUTCOMES, "error"))),
        (
            "auth_category",
            required(enum_rule(AUTH_CATEGORIES, "none")),
        ),
        (
            "provider_category",
            optional(enum_rule(PROVIDER_CATEGORIES, "unknown")),
        ),
        ("onboarding_id", optional(uuid())),
    ],
};

/// `agent startup stage` (v2): startup-phase timing per stage.
pub(super) const AGENT_STARTUP_STAGE: EventRule = EventRule {
    name: "agent startup stage",
    since: 2,
    properties: &[
        ("stage", required(enum_rule(STARTUP_STAGES, "unknown"))),
        ("outcome", required(enum_rule(STARTUP_OUTCOMES, "failed"))),
        ("duration_ms", required(duration())),
        (
            "startup_kind",
            optional(enum_rule(STARTUP_KINDS, "unknown")),
        ),
        (
            "timing_scope",
            optional(enum_rule(TIMING_SCOPES, "system_work")),
        ),
    ],
};

/// `agent installation stage` (v2): installer/updater stage outcomes.
pub(super) const AGENT_INSTALLATION_STAGE: EventRule = EventRule {
    name: "agent installation stage",
    since: 2,
    properties: &[
        ("installation_attempt_id", required(uuid())),
        (
            "installation_action",
            required(enum_rule(INSTALLATION_ACTIONS, "update")),
        ),
        (
            "installation_source",
            required(enum_rule(INSTALLATION_SOURCES, "cli")),
        ),
        ("stage", required(enum_rule(INSTALLATION_STAGES, "unknown"))),
        (
            "outcome",
            required(enum_rule(INSTALLATION_OUTCOMES, "unknown")),
        ),
        (
            "reason",
            optional(enum_rule(INSTALLATION_REASONS, "unknown")),
        ),
        ("from_version", optional(version())),
        ("target_version", optional(version())),
        ("observed_version", optional(version())),
        ("duration_ms", optional(duration())),
        (
            "exit_code",
            optional(PropKind::Number {
                max: 255,
                integer: true,
                nullable: true,
            }),
        ),
        ("error_id", optional(uuid())),
        (
            "ready_kind",
            optional(enum_rule(READY_KINDS, "interactive")),
        ),
        ("session_restore_total", optional(count())),
        ("session_restore_failed", optional(count())),
    ],
};

/// `startup` (v1): process entry to ready interactive session environment.
pub(super) const STARTUP: EventRule = EventRule {
    name: "startup",
    since: 1,
    properties: &[
        ("duration_ms", required(duration())),
        ("phase_timings", required(PropKind::PrimitiveMap)),
        ("execution_mode", required(free_string(32))),
    ],
};

/// Supervision lifecycle, counts only.
pub(super) const DAEMON_EVENT: EventRule = EventRule {
    name: "daemon event",
    since: 1,
    properties: &[
        ("kind", required(free_string(64))),
        (
            "exit_reason",
            optional(enum_rule(&["normal", "crash"], "crash")),
        ),
        ("count", optional(count())),
        ("source", optional(free_string(32))),
        ("boot", optional(enum_rule(&["plain", "update"], "plain"))),
        ("adopted_live", optional(count())),
        ("revived", optional(count())),
        ("skipped_idle", optional(count())),
        ("stopped", optional(count())),
        ("failed", optional(count())),
        // The `summary` kind: the frequent supervision events, counted
        // over a window of at most an hour.
        ("window_ms", optional(duration())),
        ("worker_exited_normal_count", optional(count())),
        ("worker_exited_crash_count", optional(count())),
        ("worker_restarted_count", optional(count())),
        ("worker_overloaded_count", optional(count())),
        ("attach_count", optional(count())),
        ("reattach_count", optional(count())),
        ("detach_count", optional(count())),
        ("registration_refused_count", optional(count())),
        ("session_rebound_count", optional(count())),
        ("root_identity_persist_failed_count", optional(count())),
        ("saved_sessions_list_count", optional(count())),
        ("saved_sessions_usage_rows_max", optional(count())),
    ],
};

/// `update completed` plus the per-phase events (one per status
/// transition, the same names the `phase` property carries).
pub(super) const UPDATE_EVENTS: &[EventRule] = &[
    EventRule {
        name: "update completed",
        since: 1,
        properties: &[
            (
                "outcome",
                required(enum_rule(
                    &["complete", "skipped", "aborted", "failed"],
                    "failed",
                )),
            ),
            ("sessions_total", required(count())),
            ("sessions_restored", required(count())),
            ("sessions_failed", required(count())),
        ],
    },
    EventRule {
        name: "update_download_started",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
            ("sessions_total", optional(count())),
            ("sessions_restored", optional(count())),
            ("sessions_failed", optional(count())),
        ],
    },
    EventRule {
        name: "update_staged",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
        ],
    },
    EventRule {
        name: "update_prepare_started",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
        ],
    },
    EventRule {
        name: "update_prepared",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
        ],
    },
    EventRule {
        name: "update_stopping",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
        ],
    },
    EventRule {
        name: "update_restarting",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
        ],
    },
    EventRule {
        name: "update_restoring",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
        ],
    },
    EventRule {
        name: "update_complete",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
            ("sessions_total", optional(count())),
            ("sessions_restored", optional(count())),
            ("sessions_failed", optional(count())),
        ],
    },
    EventRule {
        name: "update_rollback",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
            ("sessions_total", optional(count())),
            ("sessions_restored", optional(count())),
            ("sessions_failed", optional(count())),
        ],
    },
    // The installer funnel refuses a Homebrew-owned executable before
    // downloading or running the installer. `kind` is the package layout,
    // never an executable path; invalid values normalize to `formula`.
    EventRule {
        name: "update_homebrew_refusal",
        since: 2,
        properties: &[("kind", required(enum_rule(&["formula", "cask"], "formula")))],
    },
    EventRule {
        name: "update_aborted",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
        ],
    },
    EventRule {
        name: "update_failed",
        since: 1,
        properties: &[
            ("phase", required(free_string(64))),
            ("duration_ms", required(duration())),
        ],
    },
];
