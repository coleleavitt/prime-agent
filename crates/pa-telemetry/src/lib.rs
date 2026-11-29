//! # pa-telemetry
//!
//! Modular telemetry over a primitive-only property schema: non-blocking
//! [`TelemetryClient::track`], batched [`TelemetrySink`] delivery, and the
//! pseudonymous installation identity.

#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "casts narrow values that are validated or structurally bounded (millisecond durations, clamped property bounds, non-negative JSON numbers); guarded conversions would add panic paths the bounds guarantee away"
)]

mod catalog;
mod client;
mod env;
mod event;
mod events;
mod install_id;
mod platform;
mod properties;
mod rename;
mod sink;
mod sinks;
mod time;

static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Set the product version stamped on every event and on outgoing requests
/// (`prime-agent/<version>`). The binary passes its runtime version: a
/// release restamps the packaged manifest, not the compiled-in crate
/// version. The first call wins.
pub fn set_version(version: &str) {
    let _ = VERSION.set(version.to_string());
}

/// The product version: the one given to [`set_version`], else the
/// compiled-in crate version.
#[must_use]
pub fn version() -> &'static str {
    VERSION
        .get()
        .map_or(env!("CARGO_PKG_VERSION"), String::as_str)
}

pub use catalog::{
    AUTH_CATEGORIES,
    BUILD_CHANNELS,
    ERROR_CATEGORIES,
    ERROR_SUBTYPES,
    EventRule,
    FEATURE_NAMES,
    FEATURE_OUTCOMES,
    INPUT_STAGES,
    INSTALLATION_ACTIONS,
    INSTALLATION_OUTCOMES,
    INSTALLATION_REASONS,
    INSTALLATION_SOURCES,
    INSTALLATION_STAGES,
    MODEL_CATEGORIES,
    ONBOARDING_ENTRY_REASONS,
    ONBOARDING_OUTCOMES,
    ONBOARDING_STAGES,
    PROVIDER_CATEGORIES,
    PropKind,
    PropertyRule,
    READY_KINDS,
    RUN_TRIGGERS,
    STARTUP_KINDS,
    STARTUP_OUTCOMES,
    STARTUP_STAGES,
    STOP_REASONS,
    TERMINAL_OUTCOMES,
    TOOL_CATEGORIES,
    WORKLOAD_ORIGINS,
    catalog,
    feature_outcome_key,
    input_stage_key,
    lookup,
    sanitize,
};
pub use client::{TelemetryClient, TelemetryClientConfig};
pub use env::parse_bool_override;
pub use event::TelemetryEvent;
pub use events::{
    AgentInstallationStage,
    AgentStartupStage,
    OnboardingStage,
    RunTrigger,
    ToolCategory,
    UpdateHomebrewRefusal,
};
pub use install_id::{existing_install_id, install_id};
pub use platform::{SCHEMA_VERSION, base_properties};
pub use properties::Properties;
pub use rename::rename_onto;
pub use sink::{SinkOutcome, TelemetrySink};
pub use sinks::{ANALYTICS_ENDPOINT, AnalyticsSink, FileSink, NoopSink};
