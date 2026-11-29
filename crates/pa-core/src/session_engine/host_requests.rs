//! Kernel host-request handlers for the bundled goal and rlm-heartbeat
//! skills and the generic `telemetry.emit` skill bridge: the `snake_case`
//! bridge the Python REPL skills call. Port of handleGoalHostRequest /
//! handleRlmHeartbeatHostRequest in agent-session.ts plus
//! rlmHeartbeatHostResponse; `telemetry.emit` is Rust-native (no TS
//! counterpart).

use std::future::Future;
use std::pin::Pin;

use pa_telemetry::{TelemetryClient, base_properties, lookup};
use serde_json::{Value, json};

use super::goal_driver::GoalDriver;
use crate::cron::store::{
    AgentCronJobStore,
    CreateAgentCronJobInput,
    RlmHeartbeatStatusUpdate,
    RlmHeartbeatUpdate,
};
use crate::cron::{AgentCronJob, DeliveryMode, JobStatus};
use crate::goals::{GoalHostResponse, GoalState, GoalStatus, goal_host_response};
use crate::session::manager::SessionManager;

/// The `snake_case` heartbeat payload returned to the skill.
pub fn rlm_heartbeat_host_response(job: &AgentCronJob) -> Value {
    json!({
        "id": job.id,
        "status": status_name(job.status),
        "label": nullable_string(job.label.clone()),
        "delivery_mode": job.delivery_mode.map_or("steer", delivery_mode_name),
        "instruction": job.prompt,
        "schedule": serde_json::to_value(&job.schedule).unwrap_or(Value::Null),
        "created_at": job.created_at,
        "updated_at": job.updated_at,
        "next_run_at": nullable_string(job.next_run_at.clone()),
        "last_run_at": nullable_string(job.last_run_at.clone()),
        "last_error": nullable_string(job.last_error.clone()),
        "run_count": job.run_count,
    })
}

fn status_name(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Active => "active",
        JobStatus::Paused => "paused",
        JobStatus::Completed => "completed",
        JobStatus::Cancelled => "cancelled",
    }
}

fn delivery_mode_name(mode: DeliveryMode) -> &'static str {
    match mode {
        DeliveryMode::Steer => "steer",
        DeliveryMode::FollowUp => "follow_up",
    }
}

fn nullable_string(value: Option<String>) -> Value {
    match value {
        Some(text) => Value::String(text),
        None => Value::Null,
    }
}

/// Handle a `goal.*` host request. All goal state stays host-side; the
/// kernel only sees the serialized response.
///
/// # Errors
///
/// Returns an error when the request payload's fields are invalid, the objective or
/// budget fails validation, the request type is unknown, or a goal-state persist fails.
pub fn handle_goal_host_request(
    request_type: &str,
    payload: &Value,
    driver: &mut GoalDriver,
    session: &mut SessionManager,
) -> anyhow::Result<GoalHostResponse> {
    let record = payload.as_object().cloned().unwrap_or_default();
    match request_type {
        // The creation-based timer: the served state reads the goal's age
        // fresh from `created_at` on every read.
        "goal.get" => Ok(goal_host_response(
            &driver.state_with_creation_elapsed(),
            false,
        )),
        "goal.create" => {
            let Some(objective) = record.get("objective").and_then(Value::as_str) else {
                anyhow::bail!("goal.create objective must be a string");
            };
            let token_budget = match record.get("token_budget") {
                None | Some(Value::Null) => None,
                Some(value) => {
                    let budget = value.as_u64().ok_or_else(|| {
                        anyhow::anyhow!("goal.create token_budget must be an integer when provided")
                    })?;
                    Some(budget)
                }
            };
            let goal = create_goal_from_host(driver, session, objective, token_budget)?;
            Ok(goal_host_response(&goal, false))
        }
        "goal.complete" => {
            let goal = complete_goal_from_host(driver, session)?;
            Ok(goal_host_response(&goal, true))
        }
        "goal.pause" => {
            let reason = record
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .ok_or_else(|| anyhow::anyhow!("goal.pause reason must be a non-empty string"))?;
            if reason.chars().count() > MAX_GOAL_PAUSE_REASON_CHARS {
                anyhow::bail!(
                    "goal.pause reason must be at most {MAX_GOAL_PAUSE_REASON_CHARS} characters"
                );
            }
            if driver.state().status != GoalStatus::Active {
                anyhow::bail!("cannot pause goal because this thread has no active goal");
            }
            driver.pause(session, &format!("{AGENT_PAUSE_REASON_PREFIX}{reason}"))?;
            Ok(goal_host_response(
                &driver.state_with_creation_elapsed(),
                false,
            ))
        }
        "goal.resume" => {
            let paused_by_agent = driver.state().status == GoalStatus::Paused
                && driver
                    .state()
                    .last_reason
                    .as_deref()
                    .is_some_and(|reason| reason.starts_with(AGENT_PAUSE_REASON_PREFIX));
            if !paused_by_agent {
                anyhow::bail!("cannot resume goal because it is not paused by the agent");
            }
            // The resuming turn is already running; its natural end mints the
            // next continuation, so the resume's own context is not queued.
            driver.resume(session)?;
            Ok(goal_host_response(
                &driver.state_with_creation_elapsed(),
                false,
            ))
        }
        _ => anyhow::bail!("unknown goal request type \"{request_type}\""),
    }
}

/// `last_reason` prefix marking a pause the agent requested (`goal.pause`):
/// only such a pause may be lifted by `goal.resume`; a user's `/goal pause`
/// waits for `/goal resume`.
pub const AGENT_PAUSE_REASON_PREFIX: &str = "Paused by agent: ";

/// Upper bound on a `goal.pause` reason (TS `MAX_THREAD_GOAL_PAUSE_REASON_CHARS`).
const MAX_GOAL_PAUSE_REASON_CHARS: usize = 1000;

fn create_goal_from_host(
    driver: &mut GoalDriver,
    session: &mut SessionManager,
    objective: &str,
    token_budget: Option<u64>,
) -> anyhow::Result<GoalState> {
    match driver.state().status {
        GoalStatus::Active => anyhow::bail!(
            "cannot create a new goal because this thread already has an active goal; run `await goal.complete()` when it is achieved, or ask the user to clear it with /goal clear"
        ),
        GoalStatus::Paused => anyhow::bail!(
            "cannot create a new goal because a paused goal exists; ask the user to resume it with /goal resume or clear it with /goal clear"
        ),
        GoalStatus::BudgetLimited => anyhow::bail!(
            "cannot create a new goal because a budget-limited goal exists; ask the user to resume it with /goal resume or clear it with /goal clear"
        ),
        // Idle, or a terminal record (complete / error): start fresh.
        GoalStatus::Idle | GoalStatus::Complete | GoalStatus::Error => {
            driver.start(session, objective, token_budget)
        }
    }
}

fn complete_goal_from_host(
    driver: &mut GoalDriver,
    session: &mut SessionManager,
) -> anyhow::Result<GoalState> {
    if driver.state().objective.is_none() || driver.state().status == GoalStatus::Idle {
        anyhow::bail!("cannot complete goal because this thread has no goal");
    }
    driver.complete(session)?;
    Ok(driver.state_with_creation_elapsed())
}

/// One kernel `rlm_heartbeat.*` mutation: the changed job plus the daemon-side
/// post-mutation work it owes. `drop_queued` mirrors the TS update condition:
/// field updates withdraw the queued fire, label-only or resume-only do not.
#[derive(Debug, Clone)]
pub struct RlmHeartbeatMutation {
    pub job: AgentCronJob,
    pub drop_queued: bool,
}

/// The embedding's seam for kernel rlm heartbeat mutations: invoked after the store
/// mutation, before the response returns; the daemon worker installs the hook that
/// withdraws the queued fire and re-arms the scheduler.
pub type RlmHeartbeatMutationHook = std::sync::Arc<
    dyn Fn(RlmHeartbeatMutation) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync,
>;

/// One handled `rlm_heartbeat.*` request: the wire response plus the
/// mutation the request made (catalog reads carry none).
#[derive(Debug)]
pub struct RlmHeartbeatHostOutcome {
    pub response: Value,
    pub mutation: Option<RlmHeartbeatMutation>,
}

/// Handle an `rlm_heartbeat.*` host request. These heartbeats are internal to the
/// active session and never touch the user-level /heartbeat.
///
/// # Errors
///
/// Returns an error when the request payload's fields are invalid, the
/// schedule text cannot be parsed, or the request type is unknown.
pub fn handle_rlm_heartbeat_host_request(
    request_type: &str,
    payload: &Value,
    store: &AgentCronJobStore,
    active_session_id: &str,
    binding: &SessionBinding,
) -> anyhow::Result<RlmHeartbeatHostOutcome> {
    let record = payload.as_object().cloned().unwrap_or_default();
    let string_field = |name: &str| -> anyhow::Result<Option<String>> {
        match record.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_str()
                .map(|text| Some(text.to_string()))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "rlm_heartbeat.{request_type} {name} must be a string when provided"
                    )
                }),
        }
    };
    let delivery_mode = match record.get("delivery_mode") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_str() {
            Some("steer") => Some(DeliveryMode::Steer),
            Some("follow_up") => Some(DeliveryMode::FollowUp),
            _ => anyhow::bail!(
                "rlm_heartbeat.{request_type} delivery_mode must be \"steer\" or \"follow_up\" when provided"
            ),
        },
    };
    let now = store_now();
    let mut create_input = CreateAgentCronJobInput {
        active_session_id: active_session_id.to_string(),
        session_id: binding.session_id.clone(),
        session_file: binding.session_file.clone(),
        cwd: binding.cwd.clone(),
        source: Some("rlm_heartbeat".to_string()),
        now: Some(now),
        ..Default::default()
    };
    match request_type {
        "rlm_heartbeat.list" => {
            let include_inactive =
                matches!(record.get("include_inactive"), Some(Value::Bool(true)));
            let heartbeats = store.list_rlm_heartbeats(active_session_id, include_inactive);
            Ok(RlmHeartbeatHostOutcome {
                response: json!({
                    "heartbeats": heartbeats
                        .iter()
                        .map(rlm_heartbeat_host_response)
                        .collect::<Vec<_>>(),
                }),
                // A catalog read mutates nothing: no post-mutation work.
                mutation: None,
            })
        }
        "rlm_heartbeat.create" => {
            let Some(instruction) = record.get("instruction").and_then(Value::as_str) else {
                anyhow::bail!("rlm_heartbeat.create instruction must be a string");
            };
            let interval = string_field("interval")?;
            let label = string_field("label")?;
            create_input.prompt = instruction.to_string();
            create_input.label = label;
            create_input.schedule_text = interval.unwrap_or_else(|| "every 5m".to_string());
            create_input.delivery_mode = delivery_mode;
            let heartbeat = store.create_rlm_heartbeat(&create_input)?;
            let response = json!({ "heartbeat": rlm_heartbeat_host_response(&heartbeat) });
            // TS `createRlmHeartbeatForState` never withdraws a queued
            // fire; it only wakes the scheduler.
            Ok(RlmHeartbeatHostOutcome {
                response,
                mutation: Some(RlmHeartbeatMutation {
                    job: heartbeat,
                    drop_queued: false,
                }),
            })
        }
        "rlm_heartbeat.update" => {
            let Some(id) = record.get("id").and_then(Value::as_str) else {
                anyhow::bail!("rlm_heartbeat.update id must be a string");
            };
            let instruction = string_field("instruction")?;
            let interval = string_field("interval")?;
            let label = string_field("label")?;
            let status = match record.get("status") {
                None | Some(Value::Null) => None,
                Some(Value::String(status)) => match status.as_str() {
                    "pause" => Some(RlmHeartbeatStatusUpdate::Pause),
                    "resume" => Some(RlmHeartbeatStatusUpdate::Resume),
                    _ => anyhow::bail!(
                        "rlm_heartbeat.update status must be \"pause\" or \"resume\" when provided"
                    ),
                },
                _ => anyhow::bail!(
                    "rlm_heartbeat.update status must be \"pause\" or \"resume\" when provided"
                ),
            };
            if instruction.is_none()
                && interval.is_none()
                && label.is_none()
                && status.is_none()
                && delivery_mode.is_none()
            {
                anyhow::bail!("rlm_heartbeat.update requires at least one field to update");
            }
            // TS `updateRlmHeartbeatForState`: instruction/interval/pause/
            // delivery updates withdraw the queued fire; label-only and
            // resume-only updates do not.
            let drop_queued = instruction.is_some()
                || interval.is_some()
                || status == Some(RlmHeartbeatStatusUpdate::Pause)
                || delivery_mode.is_some();
            let heartbeat = store.update_rlm_heartbeat(
                active_session_id,
                id,
                &RlmHeartbeatUpdate {
                    label,
                    prompt: instruction,
                    schedule_text: interval,
                    status,
                    delivery_mode,
                    now: Some(now),
                },
            )?;
            Ok(RlmHeartbeatHostOutcome {
                response: json!({
                    "heartbeat": heartbeat
                        .as_ref()
                        .map_or(Value::Null, rlm_heartbeat_host_response),
                }),
                // TS wakes only when the update found the job.
                mutation: heartbeat.map(|job| RlmHeartbeatMutation { job, drop_queued }),
            })
        }
        "rlm_heartbeat.delete" => {
            let Some(id) = record.get("id").and_then(Value::as_str) else {
                anyhow::bail!("rlm_heartbeat.delete id must be a string");
            };
            let heartbeat = store.delete_rlm_heartbeat(active_session_id, id, now)?;
            Ok(RlmHeartbeatHostOutcome {
                response: json!({
                    "heartbeat": heartbeat
                        .as_ref()
                        .map_or(Value::Null, rlm_heartbeat_host_response),
                }),
                // TS `deleteRlmHeartbeatForState` always withdraws the
                // queued fire of the deleted job.
                mutation: heartbeat.map(|job| RlmHeartbeatMutation {
                    job,
                    drop_queued: true,
                }),
            })
        }
        _ => anyhow::bail!("unknown RLM heartbeat request type \"{request_type}\""),
    }
}

// ---------------------------------------------------------------------------
// telemetry.emit
// ---------------------------------------------------------------------------

/// The only event names the `telemetry.emit` bridge may carry. A
/// catalogued name alone is not authorization: catalogued events with
/// free-text properties (e.g. `agent error`'s 4096-byte
/// `error_message`) would turn the bridge into an exfiltration channel
/// for any kernel-resident code, so the bridge serves the skill-side
/// adoption vocabulary only and everything else stays host-internal.
const KERNEL_BRIDGE_EVENTS: &[&str] = &[
    "computer_use_session_started",
    "computer_use_action",
    "bash_sleep_refused",
    "bash_timeout_backgrounded",
    "monitor_started",
];

/// Handle a `telemetry.emit` host request from a Python-backed skill: the
/// best-effort bridge onto the session's telemetry client, restricted to
/// [`KERNEL_BRIDGE_EVENTS`]. A request tracks only when the name is
/// bridge-allowlisted and catalogued, every property key is one of that
/// event's catalogued properties (a caller-supplied base-property key or
/// an unknown key refuses the whole request — the caller must not
/// override the host's platform facts), every value is a JSON primitive,
/// and every required property is present; anything else answers
/// `{"emitted": false}` without tracking anything. The catalog's typed
/// rules still normalize what survives (enum fallbacks, number caps) —
/// and neither bridge event carries a free string, so no content-bearing
/// value can ride. Telemetry never breaks the caller: a refused request
/// is a value, never an error.
pub fn handle_telemetry_emit_host_request(
    payload: &Value,
    client: &TelemetryClient,
    execution_mode: &str,
) -> Value {
    let Some(name) = payload.get("name").and_then(Value::as_str) else {
        return json!({ "emitted": false });
    };
    if !KERNEL_BRIDGE_EVENTS.contains(&name) {
        return json!({ "emitted": false });
    }
    let Some(rule) = lookup(name) else {
        return json!({ "emitted": false });
    };
    let properties = match payload.get("properties") {
        // An absent (or null) properties object validates as an empty
        // one; any other non-object value is malformed.
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => return json!({ "emitted": false }),
    };
    let empty = serde_json::Map::new();
    let properties = properties.unwrap_or(&empty);
    for (key, value) in properties {
        if !rule.properties.iter().any(|(known, _)| known == key) {
            return json!({ "emitted": false });
        }
        if !matches!(
            value,
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
        ) {
            return json!({ "emitted": false });
        }
    }
    for (key, property_rule) in rule.properties {
        if property_rule.required && !properties.contains_key(*key) {
            return json!({ "emitted": false });
        }
    }
    let mut tracked = base_properties(execution_mode);
    for (key, value) in properties {
        tracked.set(key, value.clone());
    }
    client.track(name, tracked);
    json!({ "emitted": true })
}

/// The session identity fields heartbeat creation needs.
pub struct SessionBinding {
    pub session_id: String,
    pub session_file: String,
    pub cwd: String,
}

fn store_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}
