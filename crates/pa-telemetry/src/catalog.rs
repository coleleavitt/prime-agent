//! The versioned event catalog: every product event's name and typed property
//! rules, the successor of the deleted `docs/telemetry-events.md`.
//!
//! The catalog is the low-frequency set: per-run facts ride the one
//! `agent run completed` per run (TS parity), per-session facts ride
//! `agent session ended`, the interactive client's adoption counters ride
//! its one `tui exit`; the remaining events are lifecycle moments
//! (startup, onboarding, installation, update, daemon incidents). Schema
//! version 2 is the #2117 vocabulary (the v2 enrichment on the legacy
//! events and the onboarding/startup/installation stages). Schema version
//! 3 adds the kernel telemetry bridge's skill-event vocabulary
//! (`computer_use_session_started`, `computer_use_action`); schema version 4
//! adds the separately built features' adoption events (`anthropic_shared_auth`, `dream_run`,
//! `failure_resolution_hint`, `learning_report`, `observability command used`, `ravo_gate_decision`, `ravo_run`, `toolforge
//! publish`, `workflow_run_agent`, `workspace_trust_decision`,
//! `cli command used`, `acp session load`); schema version 5 adds the
//! Claude Code parity features' adoption events (`permissions_session`,
//! `observer_session`, `advisor_ask`) and their additive counters
//! (`custom_command_use_count` and the session context row counts on
//! `agent session ended`, `tui_vim_mode` and
//! `tui_status_line` on `tui exit`); schema version 6 adds the round-two
//! parity features' events (`lsp_session`); schema version 7 adds the
//! wait-handling events (`bash_sleep_refused`, `bash_timeout_backgrounded`,
//! `monitor_started`); schema version 8 retires `workflow_durable_request`
//! (v4-7) with the dormant Workflow V2 host, and the removed RLM
//! delegation token budget's `rlm_token_budget` (`agent started`) and
//! `rlm_token_budget_refusal_count` (`agent session ended`) properties;
//! schema version 9 adds `bash_edit_diff`, 10 the resume-after-Stop events
//! (`subagent_stop_sweep`, `subagent_resume_after_stop`), 11 the ship and
//! watch events (`ship_started`, `ship_look`, `ship_ended`,
//! `ship_merge_refused`): new or retired event vocabulary bumps the version,
//! additive property changes do not.
//!
//! [`sanitize`] is the platform adjust layer: before a batch reaches any
//! sink, every catalogued event's properties are normalized against its
//! rule - unknown keys are dropped, out-of-vocabulary enums fall back to
//! the documented fallback, numbers are clamped to their caps, strings
//! are capped. Together with the primitive-only [`Properties`] boundary
//! this pins the privacy contract: no prompt, tool, or provider text can
//! ride a property, and no firing site can invent a property name.

use serde_json::Value;

use crate::properties::Properties;

mod feature_events;
mod lifecycle_events;
mod session_events;
mod tui_events;

use self::feature_events::{
    ACP_SESSION_LOAD,
    ADVISOR_ASK,
    ANTHROPIC_SHARED_AUTH,
    BASH_EDIT_DIFF,
    BASH_SLEEP_REFUSED,
    BASH_TIMEOUT_BACKGROUNDED,
    CLI_COMMAND_USED,
    COMPUTER_USE_ACTION,
    COMPUTER_USE_SESSION_STARTED,
    CONTEXT_LIMIT_COMMAND,
    DREAM_RUN,
    DREAM_SESSION_RUN,
    FAILURE_RESOLUTION_HINT,
    HARNESS_REFINEMENTS_CHANGED,
    IMAGE_DELEGATION,
    LEARNING_REPORT,
    LSP_SESSION,
    MODEL_REFUSED,
    MONITOR_STARTED,
    OBSERVABILITY_COMMAND_USED,
    OBSERVER_SESSION,
    PERMISSIONS_SESSION,
    PLAN_MODE_TOGGLED,
    RAVO_GATE_DECISION,
    RAVO_RUN,
    SESSION_ARCHIVED,
    SUBAGENT_RESUME_AFTER_STOP,
    SUBAGENT_STOP_SWEEP,
    SHIP_ENDED,
    SHIP_LOOK,
    SHIP_MERGE_REFUSED,
    SHIP_STARTED,
    TOOLFORGE_PUBLISH,
    VISION_READ,
    WEB_FETCH,
    WEB_SEARCH,
    WEB_SEARCH_PROVIDER_CHANGED,
    WORKFLOW_RUN_AGENT,
    WORKSPACE_TRUST_DECISION,
};
use self::lifecycle_events::{
    AGENT_INSTALLATION_STAGE,
    AGENT_STARTUP_STAGE,
    DAEMON_EVENT,
    ONBOARDING_COMPLETED,
    ONBOARDING_STAGE,
    STARTUP,
    UPDATE_EVENTS,
};
use self::session_events::{
    AGENT_COMMAND_USED,
    AGENT_RUN_COMPLETED,
    AGENT_SESSION_ENDED,
    AGENT_STARTED,
    AUTOCOMPACT_THRESHOLD_CHANGED,
};
use self::tui_events::{TUI_EXIT, TUI_IMAGE_FALLBACK, TUI_IPYTHON_BASH_RENDERED};

/// The current schema version stamped on every event. Bumped to 2 when
/// the #2117 tracking vocabulary landed and to 3 when the kernel
/// telemetry bridge's skill-event vocabulary (`computer_use_*`) landed, and
/// to 4 when the feature crates' adoption events (`dream_run`,
/// `toolforge publish`, `workflow_run_agent`) landed, and to 5 when the Claude
/// Code parity features' events (`permissions_session`, `observer_session`,
/// `advisor_ask`) landed, to 6 when `lsp_session` landed, and to 7 when
/// the wait-handling events (`bash_sleep_refused`,
/// `bash_timeout_backgrounded`, `monitor_started`) landed, and to 8 when
/// `workflow_durable_request` was retired, to 9 when `bash_edit_diff`
/// landed, to 10 when the resume-after-Stop events
/// (`subagent_stop_sweep`, `subagent_resume_after_stop`) landed, and to 11
/// when the ship and watch events (`ship_started`, `ship_look`, `ship_ended`,
/// `ship_merge_refused`) landed — new or retired event
/// vocabulary bumps the version (the #2117 precedent); additive property
/// changes alone do not.
pub const SCHEMA_VERSION: u64 = 11;

// ---------------------------------------------------------------------------
// Rule kinds

/// One property's validation rule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PropKind {
    /// Fixed vocabulary; an out-of-vocabulary value falls back to the
    /// fallback, a null stays null when `nullable`.
    Enum {
        values: &'static [&'static str],
        fallback: &'static str,
        nullable: bool,
    },
    /// Numeric primitive, clamped to `max` (integers stay integers).
    Number {
        max: u64,
        integer: bool,
        nullable: bool,
    },
    /// Float cost in USD, clamped to `max`.
    Cost { max: f64, nullable: bool },
    /// Boolean primitive (null only when `nullable`).
    Boolean { nullable: bool },
    /// A random uuid string (shape-checked).
    Uuid,
    /// A version string (capped at 64 bytes).
    Version,
    /// A free string capped at `max` bytes.
    BoundedString { max: usize },
    /// The documented nested primitive-map exception (`phase_timings`).
    PrimitiveMap,
}

impl PropKind {
    /// Normalize one value against this kind. `None` drops the property.
    fn normalize(&self, value: Value) -> Option<Value> {
        match self {
            PropKind::Enum {
                values,
                fallback,
                nullable,
            } => match value {
                Value::String(text) => (values.contains(&text.as_str()))
                    .then_some(Value::String(text))
                    .or_else(|| Some(Value::String((*fallback).to_string()))),
                Value::Null if *nullable => Some(Value::Null),
                _ => Some(Value::String((*fallback).to_string())),
            },
            PropKind::Number {
                max,
                integer,
                nullable,
            } => match value {
                Value::Null if *nullable => Some(Value::Null),
                Value::Number(number) => {
                    if let Some(n) = number.as_u64() {
                        Some(Value::from(n.min(*max)))
                    } else if let Some(n) = number.as_i64() {
                        if *integer || n < 0 {
                            // Negative or fractional where an integer is
                            // required: not a valid sample.
                            None
                        } else {
                            Some(Value::from((n as u64).min(*max)))
                        }
                    } else if !*integer {
                        number.as_f64().map(|n| {
                            Value::from(if n.is_finite() && n >= 0.0 {
                                n.min(*max as f64)
                            } else {
                                0.0
                            })
                        })
                    } else {
                        None
                    }
                }
                _ if *nullable => None,
                _ => None,
            },
            PropKind::Cost { max, nullable } => match value {
                Value::Null if *nullable => Some(Value::Null),
                Value::Number(number) => number.as_f64().map(|n| {
                    Value::from(if n.is_finite() && n >= 0.0 {
                        n.min(*max)
                    } else {
                        0.0
                    })
                }),
                _ => None,
            },
            PropKind::Boolean { nullable } => match value {
                Value::Bool(_) => Some(value),
                Value::Null if *nullable => Some(value),
                _ => None,
            },
            PropKind::Uuid => match value {
                Value::String(text) => is_uuid(&text).then_some(Value::String(text)),
                _ => None,
            },
            PropKind::Version => match value {
                Value::String(text) => Some(Value::String(cap_string(&text, 64))),
                _ => None,
            },
            PropKind::BoundedString { max } => match value {
                Value::String(text) => Some(Value::String(cap_string(&text, *max))),
                _ => None,
            },
            PropKind::PrimitiveMap => match value {
                Value::Object(map) => (map.values().all(|value| {
                    matches!(
                        value,
                        Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
                    )
                }))
                .then_some(Value::Object(map)),
                _ => None,
            },
        }
    }
}

/// One event property's rule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PropertyRule {
    /// The value rule.
    pub kind: PropKind,
    /// True when the event is malformed without this property; sanitize
    /// never invents required values.
    pub required: bool,
}

/// One catalogued event: its stable name and every property it may carry.
#[derive(Debug)]
pub struct EventRule {
    /// Stable event name, e.g. `agent started`.
    pub name: &'static str,
    /// Every property the event may carry (base properties are separate).
    pub properties: &'static [(&'static str, PropertyRule)],
    /// The schema version the event entered the catalog at.
    pub since: u64,
}

// Shared vocabularies

pub const ERROR_CATEGORIES: &[&str] = &[
    "authentication",
    "rate_limit",
    "timeout",
    "context_limit",
    "network",
    "provider_unavailable",
    "other",
];

pub const ERROR_SUBTYPES: &[&str] = &[
    "credential_missing",
    "credential_invalid",
    "credential_expired",
    "authentication_rejected",
    "permission_denied",
    "model_access_denied",
    "insufficient_balance",
    "quota_exceeded",
    "rate_limited",
    "network_error",
    "timeout",
    "provider_unavailable",
    "refusal",
    "malformed_response",
    "stream_drop",
    "context_limit",
    "configuration_error",
    "filesystem_error",
    "session_unavailable",
    "cancelled",
    "unknown",
];

/// The #2117 tool categories.
pub const TOOL_CATEGORIES: &[&str] = &[
    "read", "write", "edit", "bash", "grep", "find", "ls", "ipython", "mcp", "custom", "unknown",
];

pub const TERMINAL_OUTCOMES: &[&str] = &[
    "success",
    "error",
    "cancelled",
    "shutdown_interrupted",
    "unknown",
];

/// The #2117 run triggers.
pub const RUN_TRIGGERS: &[&str] = &["prompt", "continuation", "unknown"];

pub const RUN_OUTCOMES: &[&str] = &["success", "error", "aborted"];

pub const STOP_REASONS: &[&str] = &["stop", "length", "toolUse", "error", "aborted", "unknown"];

pub const PROVIDER_CATEGORIES: &[&str] = &[
    "anthropic",
    "openai",
    "google",
    "prime",
    "openrouter",
    "bedrock",
    "vertex",
    "mistral",
    "groq",
    "xai",
    "custom",
    "unknown",
];

pub const MODEL_CATEGORIES: &[&str] = &[
    "claude", "gpt", "o1", "o3", "o4", "gemini", "glm", "kimi", "qwen", "deepseek", "llama",
    "mistral", "custom", "unknown",
];

pub const AUTH_CATEGORIES: &[&str] = &[
    "oauth",
    "api_key",
    "mcp_static_token",
    "runtime_api_key",
    "environment",
    "prime_cli",
    "models_json",
    "fallback",
    "stale",
    "stored",
    "none",
    "unknown",
];

pub const FEATURE_NAMES: &[&str] = &[
    "model", "login", "logout", "effort", "goal", "new", "resume", "fork", "clone", "tree",
    "feedback",
];

pub const FEATURE_OUTCOMES: &[&str] = &[
    "initiated",
    "completed",
    "failed",
    "canceled",
    "unavailable",
];

/// The #2117 onboarding stages.
pub const ONBOARDING_STAGES: &[&str] = &[
    "entry",
    "provider_selection",
    "credential_discovery",
    "credential_validation",
    "model_access",
    "ready",
    "exit",
];

pub const ONBOARDING_OUTCOMES: &[&str] = &[
    "initiated",
    "completed",
    "failed",
    "canceled",
    "skipped",
    "configured",
    "unavailable",
    "provider_switched",
];

pub const ONBOARDING_ENTRY_REASONS: &[&str] = &[
    "first_setup",
    "existing_configuration",
    "previously_shown",
    "reentered",
];

pub const ACQUISITION_METHODS: &[&str] = &[
    "existing_configuration",
    "prime_browser",
    "prime_key_entry",
    "oauth",
    "api_key_entry",
    "external_credentials",
    "unknown",
];

pub const VALIDATION_SCOPES: &[&str] = &[
    "configuration",
    "identity_scope",
    "selected_context",
    "inference",
    "unchecked",
];

pub const TIMING_SCOPES: &[&str] = &["system_work", "elapsed_including_user_wait"];

pub const INSTALLATION_STAGES: &[&str] = &[
    "started",
    "requirements",
    "release_lookup",
    "download",
    "verification",
    "package_install",
    "daemon_restart",
    "session_restore",
    "relaunch",
    "ready",
    "completed",
];

pub const INSTALLATION_OUTCOMES: &[&str] = &[
    "started",
    "success",
    "failed",
    "cancelled",
    "skipped",
    "unavailable",
];

pub const INSTALLATION_REASONS: &[&str] = &[
    "up_to_date",
    "unsupported_install",
    "declined",
    "requirements_unavailable",
    "release_lookup_failed",
    "download_failed",
    "verification_failed",
    "install_failed",
    "daemon_restart_failed",
    "session_restore_failed",
    "relaunch_failed",
    "version_mismatch",
    "interrupted",
    "unknown",
];

pub const INSTALLATION_ACTIONS: &[&str] = &["install", "update"];

pub const INSTALLATION_SOURCES: &[&str] = &["shell_installer", "cli", "interactive"];

pub const READY_KINDS: &[&str] = &["interactive", "headless"];

pub const INPUT_STAGES: &[&str] = &[
    "received",
    "queued",
    "preparation",
    "dispatch",
    "admitted",
    "terminal",
    "submitted",
    "rejected",
    "first_visible_status",
    "cancellation_to_idle",
];

/// The #2117 startup stages.
pub const STARTUP_STAGES: &[&str] = &[
    "ui_ready",
    "session_attach",
    "configuration_load",
    "credential_validation",
    "session_ui_rebind",
];

pub const STARTUP_OUTCOMES: &[&str] = &["completed", "failed"];

pub const STARTUP_KINDS: &[&str] = &["cold", "warm_attach", "resumed", "unknown"];

pub const BUILD_CHANNELS: &[&str] = &["release", "prerelease", "development", "unknown"];

pub const WORKLOAD_ORIGINS: &[&str] = &["interactive", "automated", "internal", "test", "unknown"];

/// The image-delegation outcome vocabulary (`image delegation`).
pub const IMAGE_DELEGATION_OUTCOMES: &[&str] = &["answered", "failed"];

/// The image-fallback dialog's action vocabulary (`tui image fallback`):
/// the panel mounting, then the landed three-way choice (the panel's
/// escape arm counts as `cancel`).
pub const IMAGE_FALLBACK_ACTIONS: &[&str] = &["opened", "send_text_only", "ask_agent", "cancel"];

// Rule constructors

const fn enum_rule(values: &'static [&'static str], fallback: &'static str) -> PropKind {
    PropKind::Enum {
        values,
        fallback,
        nullable: false,
    }
}

const fn nullable_enum_rule(values: &'static [&'static str], fallback: &'static str) -> PropKind {
    PropKind::Enum {
        values,
        fallback,
        nullable: true,
    }
}

const fn required(kind: PropKind) -> PropertyRule {
    PropertyRule {
        kind,
        required: true,
    }
}

const fn optional(kind: PropKind) -> PropertyRule {
    PropertyRule {
        kind,
        required: false,
    }
}

const fn count() -> PropKind {
    PropKind::Number {
        max: 1_000_000,
        integer: true,
        nullable: false,
    }
}

/// The base properties merged under every event (the platform module stamps them): sanitize
/// validates them against these rules instead of dropping them as uncatalogued.
pub const BASE_PROPERTIES: &[(&str, PropertyRule)] = &[
    ("version", optional(PropKind::Version)),
    (
        "schema_version",
        required(PropKind::Number {
            max: 1_000_000,
            integer: true,
            nullable: false,
        }),
    ),
    (
        "schema_revision",
        optional(PropKind::Number {
            max: 10_000,
            integer: true,
            nullable: false,
        }),
    ),
    (
        "build_channel",
        optional(enum_rule(BUILD_CHANNELS, "unknown")),
    ),
    (
        "workload_origin",
        optional(enum_rule(WORKLOAD_ORIGINS, "unknown")),
    ),
    ("os_family", optional(free_string(32))),
    ("architecture", optional(free_string(32))),
    ("install_method", optional(free_string(32))),
    ("execution_mode", optional(free_string(32))),
    (
        "libc",
        optional(enum_rule(&["glibc", "musl", "none", "unknown"], "unknown")),
    ),
    ("libc_version", optional(free_string(32))),
    (
        "cpu_baseline",
        optional(enum_rule(
            &[
                "avx2",
                "no_avx2",
                "avx2_assumed",
                "not_applicable",
                "unknown",
            ],
            "unknown",
        )),
    ),
    ("os_release", optional(free_string(64))),
    ("os_product_version", optional(free_string(32))),
];

const fn tokens() -> PropKind {
    PropKind::Number {
        max: 1_000_000_000_000,
        integer: true,
        nullable: false,
    }
}

const fn duration() -> PropKind {
    PropKind::Number {
        max: 31_536_000_000,
        integer: true,
        nullable: true,
    }
}

const fn uuid() -> PropKind {
    PropKind::Uuid
}

const fn version() -> PropKind {
    PropKind::Version
}

const fn boolean() -> PropKind {
    PropKind::Boolean { nullable: false }
}

const fn cost() -> PropKind {
    PropKind::Cost {
        max: 1_000_000.0,
        nullable: true,
    }
}

const fn free_string(max: usize) -> PropKind {
    PropKind::BoundedString { max }
}

// ---------------------------------------------------------------------------
// The catalog (schema v4): the #2117 events, the v1 adoption events, the
// kernel `telemetry.emit` bridge's skill events, and the feature crates'
// adoption events. Every event the product emits has exactly one row
// here; the seams are the complete emission set (privacy contract).
// ---------------------------------------------------------------------------

/// Every catalogued event, flattened.
#[must_use]
pub fn catalog() -> Vec<&'static EventRule> {
    let mut all: Vec<&'static EventRule> = vec![
        &HARNESS_REFINEMENTS_CHANGED,
        &WEB_SEARCH_PROVIDER_CHANGED,
        &AGENT_STARTED,
        &AGENT_RUN_COMPLETED,
        &AGENT_SESSION_ENDED,
        &AGENT_COMMAND_USED,
        &AUTOCOMPACT_THRESHOLD_CHANGED,
        &ONBOARDING_STAGE,
        &ONBOARDING_COMPLETED,
        &AGENT_STARTUP_STAGE,
        &AGENT_INSTALLATION_STAGE,
        &STARTUP,
        &DAEMON_EVENT,
        &MODEL_REFUSED,
        &SESSION_ARCHIVED,
        &IMAGE_DELEGATION,
        &VISION_READ,
        &TUI_IMAGE_FALLBACK,
        &TUI_EXIT,
        &TUI_IPYTHON_BASH_RENDERED,
        &COMPUTER_USE_SESSION_STARTED,
        &COMPUTER_USE_ACTION,
        &DREAM_RUN,
        &DREAM_SESSION_RUN,
        &TOOLFORGE_PUBLISH,
        &WEB_SEARCH,
        &WEB_FETCH,
        &PERMISSIONS_SESSION,
        &OBSERVER_SESSION,
        &ADVISOR_ASK,
        &LSP_SESSION,
        &BASH_SLEEP_REFUSED,
        &BASH_TIMEOUT_BACKGROUNDED,
        &MONITOR_STARTED,
        &BASH_EDIT_DIFF,
        &SUBAGENT_STOP_SWEEP,
        &SUBAGENT_RESUME_AFTER_STOP,
        &SHIP_STARTED,
        &SHIP_LOOK,
        &SHIP_ENDED,
        &SHIP_MERGE_REFUSED,
        &PLAN_MODE_TOGGLED,
        &WORKFLOW_RUN_AGENT,
        &OBSERVABILITY_COMMAND_USED,
        &FAILURE_RESOLUTION_HINT,
        &RAVO_GATE_DECISION,
        &LEARNING_REPORT,
        &RAVO_RUN,
        &ANTHROPIC_SHARED_AUTH,
        &WORKSPACE_TRUST_DECISION,
        &CONTEXT_LIMIT_COMMAND,
        &CLI_COMMAND_USED,
        &ACP_SESSION_LOAD,
    ];
    all.extend(UPDATE_EVENTS.iter());
    all
}

/// The `feature_<name>_<outcome>_count` counter key for a feature outcome
/// in the fixed vocabulary (`None` outside it).
#[must_use]
pub fn feature_outcome_key(feature_name: &str, outcome: &str) -> Option<String> {
    (FEATURE_NAMES.contains(&feature_name) && FEATURE_OUTCOMES.contains(&outcome))
        .then(|| format!("feature_{feature_name}_{outcome}_count"))
}

/// The `input_<stage>_*` key prefix for an input stage in the fixed
/// vocabulary (`None` outside it).
#[must_use]
pub fn input_stage_key(stage: &str) -> Option<String> {
    INPUT_STAGES
        .contains(&stage)
        .then(|| format!("input_{stage}"))
}

/// Look up one event's rule.
#[must_use]
pub fn lookup(name: &str) -> Option<&'static EventRule> {
    catalog().into_iter().find(|rule| rule.name == name)
}

/// Normalize one event's properties against its catalog rule: unknown
/// keys are dropped, out-of-vocabulary enums fall back, numbers clamp to
/// their caps, strings cap at their byte budget. Events outside the
/// catalog pass through unchanged.
///
/// Returns the number of properties adjusted or dropped.
pub fn sanitize(name: &str, properties: &mut Properties) -> usize {
    let Some(rule) = lookup(name) else {
        // Not catalogued: the primitive-only boundary still applies.
        return 0;
    };
    let mut adjusted = 0usize;
    let mut normalized = Properties::new();
    for (key, value) in properties.iter() {
        if let Some((_, base_rule)) = BASE_PROPERTIES.iter().find(|(known, _)| known == key) {
            if let Some(value) = base_rule.kind.normalize(value.clone()) {
                normalized.insert_validated(key, value);
            } else {
                adjusted += 1;
            }
            continue;
        }
        let Some((_, property_rule)) = rule.properties.iter().find(|(known, _)| known == key)
        else {
            // Unknown property: the privacy contract keeps the catalog
            // the complete property set.
            tracing::debug!(event = name, key, "dropped uncatalogued telemetry property");
            adjusted += 1;
            continue;
        };
        if let Some(value) = property_rule.kind.normalize(value.clone()) {
            if &value != value_ref(properties, key) {
                adjusted += 1;
            }
            // Already validated against the rule; the primitive-map
            // exception inserts through the internal path (the public
            // `set` boundary stays primitive-only).
            normalized.insert_validated(key, value);
        } else {
            tracing::debug!(event = name, key, "dropped invalid telemetry property");
            adjusted += 1;
        }
    }
    for (key, property_rule) in rule.properties {
        if property_rule.required && normalized.get(key).is_none() {
            tracing::debug!(event = name, key, "missing required telemetry property");
        }
    }
    *properties = normalized;
    adjusted
}

/// Read back one property (sanitize bookkeeping).
fn value_ref<'a>(properties: &'a Properties, key: &str) -> &'a Value {
    properties.get(key).unwrap_or(&Value::Null)
}

/// True for a hex uuid in the canonical dashed shape.
pub(crate) fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    let dashes = [8, 13, 18, 23];
    dashes.iter().all(|&p| bytes[p] == b'-')
        && (0..36)
            .filter(|&i| !dashes.contains(&i))
            .all(|i| bytes[i].is_ascii_hexdigit())
}

/// Cap a string at `max` bytes on a char boundary.
fn cap_string(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

#[cfg(test)]
mod tests;
