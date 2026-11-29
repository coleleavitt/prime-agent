//! The sandbox record parser: the strict `GET /api/v1/sandbox/{id}`
//! response contract. Port of `parsePrimeSandbox` in
//! `prime-sandbox-client.ts` (TS branch `feat/direct-cloud-sandbox`):
//! `camelCase` aliases with `snake_case` egress lists kept verbatim (the
//! platform's `SandboxResponse` shape, verified in the TS client against
//! the SDK and backend). A malformed body is a typed `invalid_response`
//! error, never a silent default.

use serde::Deserialize;

use crate::error::SandboxError;
use crate::types::{Sandbox, SandboxStatus};

/// The raw wire form of a sandbox record: `camelCase` aliases with the
/// `snake_case` egress lists kept verbatim (the platform's
/// `SandboxResponse` shape, verified in the TS client against the SDK and
/// backend).
#[derive(Debug, Deserialize)]
struct RawSandbox {
    id: String,
    name: String,
    #[serde(rename = "dockerImage")]
    docker_image: String,
    status: String,
    #[serde(rename = "cpuCores")]
    cpu_cores: f64,
    #[serde(rename = "memoryGB")]
    memory_gb: f64,
    #[serde(rename = "diskSizeGB")]
    disk_size_gb: f64,
    #[serde(rename = "gpuCount")]
    gpu_count: i64,
    #[serde(rename = "gpuType")]
    gpu_type: Option<String>,
    vm: bool,
    #[serde(rename = "network_allowlist")]
    network_allowlist: Option<Vec<String>>,
    #[serde(rename = "network_denylist")]
    network_denylist: Option<Vec<String>>,
    #[serde(rename = "timeoutMinutes")]
    timeout_minutes: i64,
    #[serde(rename = "idleTimeoutMinutes")]
    idle_timeout_minutes: Option<i64>,
    #[serde(rename = "terminationReason")]
    termination_reason: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(rename = "createdAt")]
    created_at: String,
    #[serde(rename = "updatedAt")]
    updated_at: String,
    #[serde(rename = "startedAt")]
    started_at: Option<String>,
    #[serde(rename = "terminatedAt")]
    terminated_at: Option<String>,
    #[serde(rename = "exitCode")]
    exit_code: Option<i64>,
    #[serde(rename = "errorType")]
    error_type: Option<String>,
    #[serde(rename = "errorMessage")]
    error_message: Option<String>,
    #[serde(rename = "userId")]
    user_id: Option<String>,
    #[serde(rename = "teamId")]
    team_id: Option<String>,
    region: Option<String>,
}

fn require_non_empty(value: &str, field: &str) -> Result<(), SandboxError> {
    if value.is_empty() {
        return Err(SandboxError::invalid_response(format!(
            "Sandbox response field {field} must be a non-empty string"
        )));
    }
    Ok(())
}

/// Strictly validate a sandbox record (the `GET /sandbox/{id}` and create
/// response body): a JSON object with typed fields, a known status, and
/// non-empty required strings. A malformed body is a typed
/// `invalid_response` error, never a silent default (TS
/// `parsePrimeSandbox`).
pub(crate) fn parse_sandbox(value: serde_json::Value) -> Result<Sandbox, SandboxError> {
    let raw: RawSandbox = serde_json::from_value(value)
        .map_err(|_| SandboxError::invalid_response("Sandbox response record is malformed"))?;
    let status = SandboxStatus::from_wire(&raw.status)
        .ok_or_else(|| SandboxError::invalid_response("Sandbox response has unknown status"))?;
    for (field, value) in [
        ("id", raw.id.as_str()),
        ("name", raw.name.as_str()),
        ("dockerImage", raw.docker_image.as_str()),
        ("createdAt", raw.created_at.as_str()),
        ("updatedAt", raw.updated_at.as_str()),
    ] {
        require_non_empty(value, field)?;
    }
    let gpu_count = u32::try_from(raw.gpu_count).map_err(|_| {
        SandboxError::invalid_response(
            "Sandbox response field gpuCount must be a non-negative integer",
        )
    })?;
    Ok(Sandbox {
        id: raw.id,
        name: raw.name,
        docker_image: raw.docker_image,
        status,
        cpu_cores: raw.cpu_cores,
        memory_gb: raw.memory_gb,
        disk_size_gb: raw.disk_size_gb,
        gpu_count,
        gpu_type: raw.gpu_type,
        vm: raw.vm,
        network_allowlist: raw.network_allowlist,
        network_denylist: raw.network_denylist,
        timeout_minutes: raw.timeout_minutes,
        idle_timeout_minutes: raw.idle_timeout_minutes,
        termination_reason: raw.termination_reason,
        labels: raw.labels,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
        started_at: raw.started_at,
        terminated_at: raw.terminated_at,
        exit_code: raw.exit_code,
        error_type: raw.error_type,
        error_message: raw.error_message,
        user_id: raw.user_id,
        team_id: raw.team_id,
        region: raw.region,
    })
}
