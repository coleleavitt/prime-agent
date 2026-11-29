//! The bundled computer-use skill's host side: the `computer_use.*` kernel
//! host requests, served by `pa-computer-use`.
//!
//! The kernel's `computer_use` package is a thin client of these requests;
//! every observation, input, capture, allowlist and permission decision
//! runs in the host. One [`ComputerUse`] per session holds the bound apps
//! (the Python module's per-kernel state). Its adoption events go through
//! the same validated path as the kernel's `telemetry.emit` bridge, so an
//! opted-out session (or one whose live switch reads off) records nothing.

use std::path::Path;
use std::sync::Arc;

use pa_computer_use::telemetry::{NoTelemetry, TelemetryEvent, TelemetrySink};
use pa_computer_use::{ComputerUse, HostConfig};
use pa_telemetry::TelemetryClient;
use serde_json::{Value, json};

use super::host_requests::handle_telemetry_emit_host_request;
use super::telemetry::{EXECUTION_MODE_UNKNOWN, RecordingSwitch, TelemetryWiring};
use crate::kernel::shared::{HostRequestHandlers, host_handler};

/// Forwards the crate's events through the kernel bridge's validation.
struct BridgeTelemetry {
    client: TelemetryClient,
    execution_mode: String,
    enabled: Option<RecordingSwitch>,
}

impl TelemetrySink for BridgeTelemetry {
    fn track(&self, event: TelemetryEvent) {
        if self
            .enabled
            .as_ref()
            .is_some_and(|switch| !(switch.enabled)())
        {
            return;
        }
        let payload = json!({"name": event.name(), "properties": event.properties()});
        let _ = handle_telemetry_emit_host_request(&payload, &self.client, &self.execution_mode);
    }
}

fn sink(telemetry: Option<&TelemetryWiring>) -> Arc<dyn TelemetrySink> {
    match telemetry {
        Some(wiring) => Arc::new(BridgeTelemetry {
            client: wiring.client.clone(),
            execution_mode: wiring
                .execution_mode
                .clone()
                .unwrap_or_else(|| EXECUTION_MODE_UNKNOWN.to_string()),
            enabled: wiring.telemetry_enabled.clone(),
        }),
        None => Arc::new(NoTelemetry),
    }
}

/// Register the `computer_use.*` requests for one session. The backend is
/// detected per request (a niri session can start after the kernel) and
/// built on first use; nothing touches the desktop until the skill calls.
pub(crate) fn register_host_handlers(
    handlers: &mut HostRequestHandlers,
    agent_dir: &Path,
    telemetry: Option<&TelemetryWiring>,
) {
    let host = Arc::new(ComputerUse::new(HostConfig {
        agent_dir: agent_dir.to_path_buf(),
        telemetry: sink(telemetry),
    }));
    // Spelled out (equal to `REQUEST_TYPES`, asserted below) so the prompt
    // guards see the registered types.
    for request_type in [
        "computer_use.get_state",
        "computer_use.list_apps",
        "computer_use.permissions_status",
        "computer_use.get_app",
        "computer_use.app",
    ] {
        let host = Arc::clone(&host);
        handlers.register(
            request_type,
            host_handler(move |payload| {
                let host = Arc::clone(&host);
                async move { Ok::<Value, anyhow::Error>(host.handle(request_type, payload.data).await) }
            }),
        );
    }
}
