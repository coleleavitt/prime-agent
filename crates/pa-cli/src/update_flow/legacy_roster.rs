//! Translate the released TypeScript restart checkpoint into the Rust restore roster.
//! The create command deliberately mirrors the TS restore call: configuration,
//! client environment, and runtime metadata belong to the resumed session.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use pa_types::daemon::{
    UPDATE_ROSTER_FORMAT_VERSION,
    UpdateId,
    UpdateRoster,
    UpdateRosterBinary,
    UpdateRosterInFlight,
    UpdateRosterQueue,
    UpdateRosterSession,
    UpdateRosterSessionKind,
    UpdateSupervisorIdentity,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyManifest {
    format_version: u64,
    created_at: String,
    sessions: Vec<LegacySession>,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyQueue {
    next_turn: Vec<pa_types::session::CustomMessage>,
    actions: Value,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "the released TS wire format has independent activity flags"
)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacySession {
    active_session_id: String,
    session_id: String,
    session_file: String,
    cwd: String,
    config: Map<String, Value>,
    runtime_metadata: Option<Map<String, Value>>,
    client_env: Option<BTreeMap<String, String>>,
    queue: LegacyQueue,
    should_resume: bool,
    #[serde(default)]
    was_streaming: bool,
    #[serde(default)]
    was_compacting: bool,
    #[serde(default)]
    was_bash_running: bool,
    #[serde(default)]
    had_running_rlm_children: bool,
    #[serde(default)]
    was_retrying: bool,
    #[serde(default)]
    had_accepted_prompt_in_flight: bool,
}

#[expect(
    clippy::too_many_lines,
    reason = "keep the wire-to-roster field mapping together so omissions are reviewable"
)]
pub(super) fn convert(
    manifest: &Value,
    hello: &Value,
    update_id: &UpdateId,
    socket_path: &Path,
    origin: Option<&str>,
) -> Result<UpdateRoster> {
    let manifest: LegacyManifest =
        serde_json::from_value(manifest.clone()).context("parse TypeScript update checkpoint")?;
    ensure!(
        manifest.format_version == 1,
        "unsupported TypeScript update checkpoint version"
    );
    let active_ids: BTreeMap<_, _> = manifest
        .sessions
        .iter()
        .map(|session| {
            (
                session.active_session_id.clone(),
                session.session_id.clone(),
            )
        })
        .collect();
    let files: BTreeMap<_, _> = manifest
        .sessions
        .iter()
        .map(|session| (session.session_file.clone(), session.session_id.clone()))
        .collect();
    let mut session_ids = BTreeSet::new();
    let mut sessions = Vec::with_capacity(manifest.sessions.len());
    for session in manifest.sessions {
        ensure!(
            !session.session_id.is_empty()
                && !session.active_session_id.is_empty()
                && !session.session_file.is_empty(),
            "TypeScript checkpoint contains an empty session identity"
        );
        ensure!(
            session_ids.insert(session.session_id.clone()),
            "TypeScript checkpoint contains duplicate session ids"
        );
        let runtime = session.runtime_metadata.as_ref();
        let kind = match runtime
            .and_then(|metadata| metadata.get("kind"))
            .and_then(Value::as_str)
        {
            Some("subagent") => UpdateRosterSessionKind::Subagent,
            Some("top-level") | None => UpdateRosterSessionKind::TopLevel,
            Some(kind) => anyhow::bail!("unsupported TypeScript session kind: {kind}"),
        };
        let parent_session_id = runtime.and_then(|metadata| {
            metadata
                .get("parentSessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    metadata
                        .get("parentActiveSessionId")
                        .and_then(Value::as_str)
                        .and_then(|id| active_ids.get(id))
                        .cloned()
                })
                .or_else(|| {
                    metadata
                        .get("parentSessionFile")
                        .and_then(Value::as_str)
                        .and_then(|file| files.get(file))
                        .cloned()
                })
        });
        let mut create = json!({"sessionPath": session.session_file, "cwd": session.cwd, "config": session.config});
        if let Some(metadata) = session.runtime_metadata {
            create["runtimeMetadata"] = Value::Object(metadata);
        }
        if let Some(env) = session.client_env {
            create["env"] = serde_json::to_value(env)?;
        }
        sessions.push(UpdateRosterSession {
            session_id: session.session_id,
            active_session_id: session.active_session_id,
            session_file: session.session_file,
            name: None,
            kind,
            parent_session_id,
            rlm_depth: 0,
            cwd: session.cwd,
            runtime_config: json!({"create": create}),
            queue: UpdateRosterQueue {
                next_turn: session.queue.next_turn,
                actions: session.queue.actions,
            },
            in_flight: UpdateRosterInFlight {
                streaming: session.was_streaming,
                compacting: session.was_compacting,
                bash_running: session.was_bash_running,
                rlm_children: session.had_running_rlm_children,
                retrying: session.was_retrying,
                prompt_in_flight: session.had_accepted_prompt_in_flight,
            },
            should_resume: session.should_resume,
            rest: Map::new(),
        });
    }
    ensure!(
        active_ids.len() == sessions.len(),
        "TypeScript checkpoint contains duplicate active session ids"
    );
    let parents: BTreeMap<_, _> = sessions
        .iter()
        .map(|session| {
            (
                session.session_id.clone(),
                session.parent_session_id.clone(),
            )
        })
        .collect();
    for session in &mut sessions {
        let mut visited = BTreeSet::from([session.session_id.clone()]);
        let mut parent = session.parent_session_id.as_ref();
        while let Some(id) = parent {
            ensure!(
                visited.insert(id.clone()),
                "TypeScript checkpoint contains cyclic session parents"
            );
            session.rlm_depth += 1;
            parent = parents.get(id).and_then(Option::as_ref);
        }
    }
    let mut rest = manifest.rest;
    rest.insert("legacy_ts_restart".into(), Value::Bool(true));
    if let Some(origin) = origin {
        rest.insert("restart_origin_active_session_id".into(), json!(origin));
    }
    Ok(UpdateRoster {
        format_version: UPDATE_ROSTER_FORMAT_VERSION,
        update_id: update_id.clone(),
        socket_path: socket_path.to_string_lossy().into_owned(),
        created_at: manifest.created_at,
        supervisor: UpdateSupervisorIdentity {
            pid: hello
                .get("supervisorPid")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            process_start_id: hello
                .get("supervisorProcessStartId")
                .and_then(Value::as_str)
                .map(str::to_string),
            generation: hello
                .get("supervisorGeneration")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        },
        binary: UpdateRosterBinary {
            from_version: hello
                .get("appVersion")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            to_version: crate::config::version().to_string(),
        },
        sessions,
        workers: Vec::new(),
        subagents: Vec::new(),
        heartbeats: Vec::new(),
        rest,
    })
}
