//! The update roster assembly: the durable snapshot of sessions, workers,
//! subagents, and heartbeats written at `Snapshotted`, fsynced before the
//! `Prepared` ack.
//!
//! The roster is a *projection*: the durable truth stays where it lives.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use pa_core::cron::store::read_scheduled_jobs_artifact;
use pa_types::daemon::{
    UPDATE_ROSTER_FORMAT_VERSION,
    UpdateHeartbeatDeliveryMode,
    UpdateHeartbeatStatus,
    UpdateId,
    UpdateRoster,
    UpdateRosterBinary,
    UpdateRosterHeartbeat,
    UpdateRosterInFlight,
    UpdateRosterQueue,
    UpdateRosterSession,
    UpdateRosterSessionKind,
    UpdateRosterSubagent,
    UpdateRosterSubagentStatus,
    UpdateRosterWorker,
    UpdateSupervisorIdentity,
};
use serde_json::{Map, Value, json};

use crate::lease::canonical_session_path;
use crate::rlm_ledger::{RlmSpawnLedger, read_rlm_subagent_display};
use crate::util::iso_from_unix_ms;

/// One resident worker's collected data for the roster: its durable
/// descriptor plus the live `update_snapshot` reply.
#[derive(Debug, Clone)]
pub(crate) struct WorkerSnapshot {
    pub(crate) worker_id: String,
    pub(crate) descriptor: pa_types::daemon::DaemonWorkerDescriptor,
    pub(crate) snapshot: Value,
}

/// The supervisor identity recorded into the roster and the prepared
/// marker (pid + start id + generation, the TS `getProcessStartId` contract).
pub(crate) fn supervisor_identity(generation: String) -> UpdateSupervisorIdentity {
    let pid = std::process::id();
    UpdateSupervisorIdentity {
        pid: u64::from(pid),
        process_start_id: crate::protocol::process_start_id(pid),
        generation,
    }
}

fn value_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn file_stem(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// One roster session row, assembled from the worker's snapshot and the descriptor.
fn session_row(
    snapshot: &WorkerSnapshot,
    child_parents: &HashSet<PathBuf>,
) -> Result<UpdateRosterSession> {
    let data = &snapshot.snapshot;
    let descriptor = &snapshot.descriptor;
    let session_id = value_str(data, "sessionId")
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .or_else(|| {
            descriptor
                .session_file
                .as_deref()
                .map(file_stem)
                .filter(|stem| !stem.is_empty())
        })
        .with_context(|| format!("worker {} snapshot has no session id", snapshot.worker_id))?;
    let runtime = data.get("runtimeMetadata").cloned().unwrap_or(Value::Null);
    let queue = data.get("queue").cloned().unwrap_or(Value::Null);
    let busy = data.get("busy").and_then(Value::as_bool).unwrap_or(false);
    let compacting = data
        .get("compacting")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let lanes_pending = ["steering", "followUps"].into_iter().any(|lane| {
        queue
            .get(lane)
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    });
    let kind = match value_str(&runtime, "kind") {
        Some("subagent") => UpdateRosterSessionKind::Subagent,
        _ => UpdateRosterSessionKind::TopLevel,
    };
    let session_file = value_str(data, "sessionFile")
        .map(str::to_string)
        .or_else(|| descriptor.session_file.clone())
        .unwrap_or_default();
    let has_running_children =
        child_parents.contains(&canonical_session_path(Path::new(&session_file)));
    Ok(UpdateRosterSession {
        session_id,
        active_session_id: descriptor.root_active_session_id.clone(),
        session_file,
        name: descriptor
            .create_command
            .rest
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string),
        kind,
        parent_session_id: value_str(&runtime, "parentSessionId").map(str::to_string),
        rlm_depth: runtime.get("rlmDepth").and_then(Value::as_u64).unwrap_or(0) as u32,
        cwd: value_str(data, "cwd").unwrap_or_default().to_string(),
        runtime_config: json!({
            "create": serde_json::to_value(&descriptor.create_command)?,
        }),
        // The Rust engine has no separate next-turn custom-message lane:
        // pending prompts ride the steering/follow-up lanes, so
        // `next_turn` is empty and `actions` carries the lane snapshot.
        queue: UpdateRosterQueue {
            next_turn: Vec::new(),
            actions: queue,
        },
        in_flight: UpdateRosterInFlight {
            streaming: busy,
            compacting,
            // Tool work, retries, and streaming all live inside a busy
            // turn on this build; `streaming` is the continuation signal.
            bash_running: false,
            rlm_children: has_running_children,
            retrying: false,
            prompt_in_flight: false,
        },
        should_resume: busy || compacting || lanes_pending,
        rest: Map::default(),
    })
}

/// One roster worker row: the durable session ids it hosts plus the exact
/// env the supervisor respawns it with.
fn worker_row(
    agent_dir: &Path,
    supervisor_socket: &str,
    snapshot: &WorkerSnapshot,
    session_ids: &[String],
) -> UpdateRosterWorker {
    UpdateRosterWorker {
        worker_id: snapshot.worker_id.clone(),
        worker_instance_id: snapshot.descriptor.worker_instance_id.clone(),
        sessions: session_ids.to_vec(),
        launch_env: crate::descriptor::worker_launch_env(
            agent_dir,
            supervisor_socket,
            // The respawn instance id is per-spawn (uuid at relaunch time);
            // the roster row pins the current one as the snapshot.
            snapshot
                .descriptor
                .worker_instance_id
                .as_deref()
                .unwrap_or_default(),
            &snapshot.descriptor,
        ),
        rest: Map::default(),
    }
}

/// Subagent rows (spec §8): the ledger's live edges are the topology; the
/// per-child display file carries the durable status. A child whose display
/// is absent reports `running` when its session is resident, `completed`
/// otherwise (the TS passive-hydration split).
fn subagent_rows(
    agent_dir: &Path,
    ledger: &RlmSpawnLedger,
    resident_files: &HashSet<PathBuf>,
) -> Result<Vec<UpdateRosterSubagent>> {
    let edges = ledger
        .live_edges()
        .with_context(|| "read the RLM spawn ledger for the update roster")?;
    let mut rows = Vec::new();
    for edge in edges {
        let parent_stem = file_stem(&edge.parent);
        let child_dir = agent_dir
            .join("session-artifacts")
            .join(&parent_stem)
            .join(&edge.child_id);
        let display = read_rlm_subagent_display(&child_dir);
        let status = match display.as_ref().map(|entry| entry.status.as_str()) {
            Some("completed") => UpdateRosterSubagentStatus::Completed,
            Some("running") => UpdateRosterSubagentStatus::Running,
            _ => {
                if resident_files.contains(&canonical_session_path(Path::new(&edge.child))) {
                    UpdateRosterSubagentStatus::Running
                } else {
                    UpdateRosterSubagentStatus::Completed
                }
            }
        };
        let session_file = display
            .as_ref()
            .map(|entry| entry.session_file.clone())
            .filter(|file| !file.is_empty())
            .unwrap_or_else(|| edge.child.clone());
        rows.push(UpdateRosterSubagent {
            child_id: edge.child_id.clone(),
            session_id: file_stem(&session_file),
            parent_session_id: parent_stem,
            name: edge.name.clone(),
            status,
            depth: edge.depth,
            session_file,
            display_file: child_dir
                .join("rlm-subagent.json")
                .to_string_lossy()
                .to_string(),
            rest: Map::default(),
        });
    }
    Ok(rows)
}

/// Heartbeat rows (spec §8): a read-only projection of every
/// `scheduled-jobs.json`; only `active` and `paused` jobs project.
fn heartbeat_rows(agent_dir: &Path) -> Vec<UpdateRosterHeartbeat> {
    let mut rows = Vec::new();
    for job in scan_scheduled_jobs(agent_dir) {
        let status = match job.status {
            pa_core::cron::JobStatus::Active => UpdateHeartbeatStatus::Active,
            pa_core::cron::JobStatus::Paused => UpdateHeartbeatStatus::Paused,
            pa_core::cron::JobStatus::Completed | pa_core::cron::JobStatus::Cancelled => continue,
        };
        let schedule = schedule_text(&job);
        rows.push(UpdateRosterHeartbeat {
            job_id: job.id,
            session_id: job.session_id,
            label: job.label,
            schedule,
            delivery_mode: match job.delivery_mode {
                Some(pa_core::cron::DeliveryMode::FollowUp) => {
                    UpdateHeartbeatDeliveryMode::FollowUp
                }
                Some(pa_core::cron::DeliveryMode::Steer) | None => {
                    UpdateHeartbeatDeliveryMode::Steer
                }
            },
            status,
            next_run_at: job.next_run_at,
            rest: Map::default(),
        });
    }
    rows
}

/// Every scheduled job in the agent's session artifacts (spec §8: `scheduled-jobs.json` is the only
/// write path). Shared by the roster projection and the boot re-arm pass.
pub(crate) fn scan_scheduled_jobs(agent_dir: &Path) -> Vec<pa_core::cron::AgentCronJob> {
    let artifacts_root = agent_dir.join("session-artifacts");
    let Ok(entries) = std::fs::read_dir(&artifacts_root) else {
        return Vec::new();
    };
    let mut jobs = Vec::new();
    for partition in entries.flatten() {
        for path in scheduled_job_files(&partition.path()) {
            jobs.extend(read_scheduled_jobs_artifact(&path));
        }
    }
    jobs
}

/// The `scheduled-jobs.json` files one level under an artifacts partition
/// root entry (per-session and per-child partitions).
fn scheduled_job_files(partition: &Path) -> Vec<PathBuf> {
    let mut paths = vec![partition.join("scheduled-jobs.json")];
    if let Ok(children) = std::fs::read_dir(partition) {
        for child in children.flatten() {
            paths.push(child.path().join("scheduled-jobs.json"));
        }
    }
    paths.into_iter().filter(|path| path.is_file()).collect()
}

/// The schedule's display text (a UX projection; the durable schedule
/// object stays in `scheduled-jobs.json`).
fn schedule_text(job: &pa_core::cron::AgentCronJob) -> String {
    match job.schedule.kind {
        pa_core::cron::ScheduleKind::Cron | pa_core::cron::ScheduleKind::Once => {
            if job.schedule.expression.is_empty() {
                "once".to_string()
            } else {
                job.schedule.expression.clone()
            }
        }
        pa_core::cron::ScheduleKind::Interval => {
            let millis = job.schedule.interval_ms.unwrap_or(0);
            if millis >= 60_000 && millis.is_multiple_of(60_000) {
                format!("every {}m", millis / 60_000)
            } else if millis >= 1000 && millis.is_multiple_of(1000) {
                format!("every {}s", millis / 1000)
            } else {
                format!("every {millis}ms")
            }
        }
    }
}

/// The static inputs of one roster assembly: everything the supervisor
/// knows before the worker snapshots arrive.
pub(crate) struct UpdateRosterInputs<'a> {
    pub(crate) update_id: &'a UpdateId,
    pub(crate) socket_path: &'a str,
    pub(crate) agent_dir: &'a Path,
    pub(crate) supervisor: UpdateSupervisorIdentity,
    pub(crate) from_version: &'a str,
    pub(crate) to_version: &'a str,
    pub(crate) created_at_ms: u64,
    pub(crate) ledger: &'a RlmSpawnLedger,
}

/// Assemble the full update roster (spec §8) from the collected worker
/// snapshots, the RLM ledger, and the scheduled-jobs scan.
pub(crate) fn build_update_roster(
    inputs: UpdateRosterInputs<'_>,
    workers: &[WorkerSnapshot],
) -> Result<UpdateRoster> {
    let UpdateRosterInputs {
        update_id,
        socket_path,
        agent_dir,
        supervisor,
        from_version,
        to_version,
        created_at_ms,
        ledger,
    } = inputs;
    // Live edges group by parent session file: one row's `rlm_children`.
    let child_parents: HashSet<PathBuf> = ledger
        .live_edges()?
        .into_iter()
        .map(|edge| canonical_session_path(Path::new(&edge.parent)))
        .collect();
    let resident_files: HashSet<PathBuf> = workers
        .iter()
        .filter_map(|worker| {
            worker
                .descriptor
                .session_file
                .as_deref()
                .map(|file| canonical_session_path(Path::new(file)))
        })
        .collect();
    let mut sessions = Vec::new();
    let mut rows = Vec::new();
    for snapshot in workers {
        let row = session_row(snapshot, &child_parents)?;
        rows.push(worker_row(
            agent_dir,
            socket_path,
            snapshot,
            std::slice::from_ref(&row.session_id),
        ));
        sessions.push(row);
    }
    Ok(UpdateRoster {
        format_version: UPDATE_ROSTER_FORMAT_VERSION,
        update_id: update_id.clone(),
        socket_path: socket_path.to_string(),
        created_at: iso_from_unix_ms(created_at_ms),
        supervisor,
        binary: UpdateRosterBinary {
            from_version: from_version.to_string(),
            to_version: to_version.to_string(),
        },
        sessions,
        workers: rows,
        subagents: subagent_rows(agent_dir, ledger, &resident_files)?,
        heartbeats: heartbeat_rows(agent_dir),
        rest: Map::default(),
    })
}
