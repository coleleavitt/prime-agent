use std::sync::Arc;

use pa_core::kernel::rlm_runtime::RlmSpawnTarget;
use pa_types::platform::transport::bind_transport;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::*;
use crate::protocol::{response_failure, response_success};

/// The gated fake supervisor: every `create` reports through `create_seen_tx` and parks until the
/// shared verdict channel answers; everything else answers like the watcher tests' supervisor.
async fn spawn_gated_supervisor(
    socket: std::path::PathBuf,
    create_seen_tx: mpsc::UnboundedSender<Value>,
    verdict_rx: mpsc::UnboundedReceiver<bool>,
    rename_seen_tx: mpsc::UnboundedSender<Value>,
    rename_verdict_rx: Option<mpsc::UnboundedReceiver<()>>,
) {
    let verdict_rx = std::sync::Arc::new(tokio::sync::Mutex::new(verdict_rx));
    let rename_verdict_rx = rename_verdict_rx.map(|rx| Arc::new(tokio::sync::Mutex::new(rx)));
    let listener = bind_transport(&socket).await.unwrap();
    tokio::spawn(async move {
        loop {
            let Ok(stream) = listener.accept().await else {
                return;
            };
            let create_seen_tx = create_seen_tx.clone();
            let rename_seen_tx = rename_seen_tx.clone();
            let verdict_rx = std::sync::Arc::clone(&verdict_rx);
            let rename_verdict_rx = rename_verdict_rx.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = stream.split();
                let mut reader = BufReader::new(reader);
                writer
                    .write_all(
                        b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
                    )
                    .await
                    .unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap() == 0 {
                        return;
                    }
                    let value: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = value["id"].as_str().unwrap_or_default().to_string();
                    let command = value["command"].clone();
                    let command_type: &str = command["type"].as_str().unwrap_or_default();
                    let response = match command_type {
                        "create" => {
                            let _ = create_seen_tx.send(command.clone());
                            let verdict = verdict_rx.lock().await.recv().await;
                            match verdict {
                                Some(true) => {
                                    // The real supervisor echoes the
                                    // requested name; the record takes the
                                    // supervisor's answer over the request.
                                    let session_name = command["name"].as_str().unwrap_or_default();
                                    // A create over a session file (a fork's
                                    // seed) opens that file, as the real
                                    // supervisor's worker does.
                                    let (active, file) = match command["sessionPath"].as_str() {
                                        Some(path) => {
                                            (format!("{session_name}-live"), path.to_string())
                                        }
                                        None => (
                                            "child-live".to_string(),
                                            "/tmp/child.jsonl".to_string(),
                                        ),
                                    };
                                    response_success(
                                        Some(&id),
                                        command_type,
                                        Some(json!({
                                            "activeSessionId": active,
                                            "sessionId": "child-file",
                                            "sessionFile": file,
                                            "sessionName": session_name,
                                        })),
                                    )
                                }
                                _ => response_failure(
                                    Some(&id),
                                    command_type,
                                    "create refused by the gated supervisor",
                                    None,
                                ),
                            }
                        }
                        "prompt" | "wait_for_idle" => {
                            response_success(Some(&id), command_type, None)
                        }
                        "get_state" => response_success(
                            Some(&id),
                            command_type,
                            Some(json!({
                                "isStreaming": false,
                                "sessionActions": { "queuedCount": 0 },
                                "settlement": { "finalAnswer": "the child final answer" },
                            })),
                        ),
                        "kill" => response_success(Some(&id), command_type, None),
                        "rename" => {
                            let _ = rename_seen_tx.send(command.clone());
                            if let Some(gate) = &rename_verdict_rx {
                                let _ = gate.lock().await.recv().await;
                            }
                            response_success(Some(&id), command_type, None)
                        }
                        "steer" => response_success(
                            Some(&id),
                            command_type,
                            Some(json!({ "queued": true })),
                        ),
                        other => response_failure(Some(&id), other, "unexpected command", None),
                    };
                    let mut line = serde_json::to_string(&response).unwrap();
                    line.push('\n');
                    if writer.write_all(line.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
}

/// Children registry against the gated fake supervisor.
async fn sessions_with_gated_supervisor(
    create_seen_tx: mpsc::UnboundedSender<Value>,
    verdict_rx: mpsc::UnboundedReceiver<bool>,
    rename_seen_tx: mpsc::UnboundedSender<Value>,
    rename_verdict_rx: Option<mpsc::UnboundedReceiver<()>>,
) -> SupervisorChildSessions {
    let dir = crate::test_support::TestDir::new("pa-rlm-gate-");
    let socket = dir.join("supervisor.sock");
    let root = dir.to_path_buf();
    // The dir lives as long as the test's runtime (the fake supervisor's
    // lifetime): the parked task drops it when the runtime shuts down.
    tokio::spawn(async move {
        let _dir = dir;
        std::future::pending::<()>().await;
    });
    spawn_gated_supervisor(
        socket.clone(),
        create_seen_tx,
        verdict_rx,
        rename_seen_tx,
        rename_verdict_rx,
    )
    .await;
    let link = Arc::new(crate::supervisor_link::SupervisorLink::new(socket));
    let sessions = SupervisorChildSessions::new(
        link,
        root.clone(),
        "parent-live".to_string(),
        std::sync::Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            root.clone(),
            /*telemetry_disabled*/ true,
        )),
        String::new(),
    );
    sessions.set_identity(ParentIdentity {
        model: Some("mock/mock-1".to_string()),
        cwd: Some(root.to_string_lossy().to_string()),
        ..ParentIdentity::with_default_depth()
    });
    sessions
}

fn spawn_request(name: &str, prompt: &str) -> RlmSpawnRequest {
    RlmSpawnRequest {
        child_id: None,
        plan_mode: false,
        prompt: prompt.to_string(),
        name: Some(name.to_string()),
        model: None,
        thinking: None,
        target: RlmSpawnTarget::Local,
        spawned_by_request_id: None,
        cwd: None,
        agent: None,
        worktree: None,
        factory: None,
        fork: None,
    }
}

/// The reservation lifecycle: the name is held across the parked admission — a racing same-name
/// spawn fails closed — and freed at the settle, after which the live registry owns the name.
#[tokio::test]
async fn holds_a_spawn_name_reservation_until_admission_settles_then_frees_it() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    let unavailable = "Agent name \"slow-worker\" is unavailable: an agent of that name already exists at depth 1 under this parent";

    // The first spawn parks inside its create admission.
    let spawned = tokio::spawn(sessions.spawn(spawn_request("slow-worker", "a slow admission")));
    create_seen_rx
        .recv()
        .await
        .expect("the create must reach the gated supervisor");
    assert!(sessions.spawn_name_reserved("slow-worker"));

    // A racing same-name spawn fails closed - the reservation, not the
    // registry, rejects it before any create reaches the supervisor.
    let racing = sessions
        .spawn(spawn_request("slow-worker", "a racing spawn"))
        .await
        .expect_err("the racing same-name spawn must fail closed");
    assert_eq!(racing.to_string(), unavailable);

    // The parked admission completes: the name transfers from the
    // pending reservation to the live registry.
    verdict_tx.send(true).expect("admit the parked create");
    let handle = spawned.await.expect("spawn task").expect("spawn admission");
    assert_eq!(handle.name, "slow-worker");
    assert!(!sessions.spawn_name_reserved("slow-worker"));

    // The admitted child owns the name: a respawn fails on the live
    // registry check with the same TS error.
    let respawn = sessions
        .spawn(spawn_request("slow-worker", "respawn while retained"))
        .await
        .expect_err("the admitted child owns the name");
    assert_eq!(respawn.to_string(), unavailable);
}

/// A cancelled admission frees the reserved name: the boxed
/// `RlmHostFuture` is cancellable, so the reservation must release with it.
#[tokio::test]
async fn a_cancelled_spawn_admission_frees_the_reserved_name() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;

    // The spawn parks inside its create admission.
    let parked = tokio::spawn(sessions.spawn(spawn_request("abandoned", "a parked admission")));
    create_seen_rx
        .recv()
        .await
        .expect("the create must reach the gated supervisor");
    assert!(sessions.spawn_name_reserved("abandoned"));

    // The host future is cancelled mid-admission: the reservation
    // must release with the future.
    parked.abort();
    let _ = parked.await;
    assert!(!sessions.spawn_name_reserved("abandoned"));

    // The abandoned create's handler still holds the gated
    // supervisor's verdict gate on its dead connection; hand it a
    // failure to retire it, then queue the retry's admission.
    verdict_tx.send(false).expect("retire the abandoned create");
    verdict_tx.send(true).expect("admit the retry");
    let handle = sessions
        .spawn(spawn_request("abandoned", "retry after cancellation"))
        .await
        .expect("the freed name admits again");
    assert_eq!(handle.name, "abandoned");
    assert!(!sessions.spawn_name_reserved("abandoned"));
}

/// The failure path: a failed admission (the create errors after the
/// reservation was held) frees the name, so the same name spawns again.
#[tokio::test]
async fn a_failed_admission_frees_the_reserved_name() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;

    let spawned = tokio::spawn(sessions.spawn(spawn_request("doomed", "kernel startup failed")));
    create_seen_rx
        .recv()
        .await
        .expect("the create must reach the gated supervisor");
    assert!(sessions.spawn_name_reserved("doomed"));
    verdict_tx.send(false).expect("fail the admission");
    spawned
        .await
        .expect("spawn task")
        .expect_err("the failed admission surfaces");
    assert!(!sessions.spawn_name_reserved("doomed"));

    verdict_tx.send(true).expect("admit the retry");
    let handle = sessions
        .spawn(spawn_request("doomed", "retry after the failure"))
        .await
        .expect("the freed name spawns again");
    assert_eq!(handle.name, "doomed");
    assert!(!sessions.spawn_name_reserved("doomed"));
}

/// The rename target resolution (TS `renameAgentFamilySession`): a child
/// renames only by rlm child id, active id, or durable session id — a
/// name never selects — and a miss outside the caller's own session and
/// its direct children fails closed.
#[tokio::test]
async fn rename_resolves_child_targets_by_id_only() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    let spawned = tokio::spawn(sessions.spawn(spawn_request("worker-a", "a named child")));
    create_seen_rx
        .recv()
        .await
        .expect("the create must reach the gated supervisor");
    verdict_tx.send(true).expect("admit the create");
    let _handle = spawned.await.expect("spawn task").expect("spawn the child");

    // The child's NAME never selects a rename target.
    let error = sessions
        .rename("bench-runner".to_string(), Some("worker-a".to_string()))
        .await
        .expect_err("a child name never renames");
    assert_eq!(
        error.to_string(),
        "rlm.rename session_id \"worker-a\" must be the full session id or a child handle, not a session name or id suffix"
    );
    // A selector outside the caller and its children fails closed.
    let error = sessions
        .rename("bench-runner".to_string(), Some("ghost".to_string()))
        .await
        .expect_err("an unknown target never renames");
    assert_eq!(
        error.to_string(),
        "rlm.rename can only rename the current session or one of its direct children"
    );
}

/// A parent-directed child rename rides the supervisor's live rename
/// route (`renamedBy: parent`), and on success the parent-side record
/// takes the new name — the old name stops matching, the new one hits.
#[tokio::test]
async fn parent_rename_forwards_and_reseeds_the_record_name() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, mut rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    let spawned = tokio::spawn(sessions.spawn(spawn_request("worker-a", "a named child")));
    create_seen_rx
        .recv()
        .await
        .expect("the create must reach the gated supervisor");
    verdict_tx.send(true).expect("admit the create");
    let handle = spawned.await.expect("spawn task").expect("spawn the child");

    let renamed = sessions
        .rename(
            "bench-runner".to_string(),
            Some(handle.rlm_child_id.clone()),
        )
        .await
        .expect("rename the child by its handle id");
    assert_eq!(renamed, "bench-runner");
    let seen = rename_seen_rx
        .recv()
        .await
        .expect("the rename reached the supervisor");
    assert_eq!(seen["type"], "rename");
    assert_eq!(seen["activeSessionId"], "child-live");
    assert_eq!(seen["name"], "bench-runner");
    assert_eq!(
        seen["renamedBy"], "parent",
        "a child rename is parent-directed"
    );

    // The record took the new name: the old selector misses, the new one
    // hits (the collect-by-name and delete selectors read it).
    let error = sessions
        .collect(vec!["worker-a".to_string()], 0)
        .await
        .expect_err("the old name no longer selects");
    assert_eq!(
        error.to_string(),
        "No direct RLM child matches \"worker-a\" in the current parent session"
    );
    let rows = sessions
        .collect(vec!["bench-runner".to_string()], 0)
        .await
        .expect("the new name selects");
    assert_eq!(rows[0].rlm_child_id, handle.rlm_child_id);
}

/// A self rename (an absent session id, the caller's own active id, or
/// its durable session id) routes to the caller's own worker through the
/// supervisor with no `renamedBy` marker.
#[tokio::test]
async fn self_rename_targets_the_caller_without_the_parent_marker() {
    let (create_seen_tx, _create_seen_rx) = mpsc::unbounded_channel();
    let (_verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, mut rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    sessions.set_identity(ParentIdentity {
        model: Some("mock/mock-1".to_string()),
        cwd: Some(std::env::temp_dir().to_string_lossy().to_string()),
        session_id: Some("parent-file".to_string()),
        ..ParentIdentity::with_default_depth()
    });

    for selector in [None, Some("parent-live"), Some("parent-file")] {
        let renamed = sessions
            .rename("solo".to_string(), selector.map(str::to_string))
            .await
            .expect("the self rename routes");
        assert_eq!(renamed, "solo");
        let seen = rename_seen_rx
            .recv()
            .await
            .expect("the rename reached the supervisor");
        assert_eq!(seen["type"], "rename");
        assert_eq!(seen["activeSessionId"], "parent-live");
        assert_eq!(seen["name"], "solo");
        assert!(
            seen.get("renamedBy").is_none(),
            "a self rename carries no parent marker: {seen}"
        );
    }
}

/// A second rename must not overtake the first command and then let its
/// earlier parent-side record write replace the final worker name.
#[tokio::test]
async fn concurrent_parent_renames_keep_the_last_applied_name() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, mut rename_seen_rx) = mpsc::unbounded_channel();
    let (rename_verdict_tx, rename_verdict_rx) = mpsc::unbounded_channel();
    let sessions = sessions_with_gated_supervisor(
        create_seen_tx,
        verdict_rx,
        rename_seen_tx,
        Some(rename_verdict_rx),
    )
    .await;
    let spawned = tokio::spawn(sessions.spawn(spawn_request("worker-a", "a named child")));
    create_seen_rx
        .recv()
        .await
        .expect("create reached the supervisor");
    verdict_tx.send(true).expect("admit create");
    let handle = spawned.await.expect("spawn task").expect("spawn child");

    let first =
        tokio::spawn(sessions.rename("first".to_string(), Some(handle.rlm_child_id.clone())));
    let seen = rename_seen_rx
        .recv()
        .await
        .expect("first rename reached supervisor");
    assert_eq!(seen["name"], "first");
    let second =
        tokio::spawn(sessions.rename("second".to_string(), Some(handle.rlm_child_id.clone())));
    // The second parent rename must wait before forwarding; the fake
    // supervisor deliberately parks the first reply.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), rename_seen_rx.recv())
            .await
            .is_err()
    );
    rename_verdict_tx.send(()).expect("finish first rename");
    assert_eq!(
        first.await.expect("first task").expect("first rename"),
        "first"
    );
    let seen = rename_seen_rx
        .recv()
        .await
        .expect("second rename reached supervisor");
    assert_eq!(seen["name"], "second");
    rename_verdict_tx.send(()).expect("finish second rename");
    assert_eq!(
        second.await.expect("second task").expect("second rename"),
        "second"
    );
    let rows = sessions.list_subagents().await.expect("roster");
    assert_eq!(rows[0].session_name, "second");
}

/// A parent run under `--sandbox` creates every child under the same mode, so
/// `rlm.spawn` cannot step outside the run's sandbox; without one the child's
/// create carries none (its own settings decide, as before).
#[tokio::test]
async fn a_child_create_inherits_the_parents_sandbox_override() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    let mut seen = Vec::new();
    for (name, sandbox) in [("plain", None), ("confined", Some("read-only"))] {
        sessions.set_identity(ParentIdentity {
            model: Some("mock/mock-1".to_string()),
            cwd: Some(std::env::temp_dir().to_string_lossy().to_string()),
            sandbox: sandbox.map(str::to_string),
            ..ParentIdentity::with_default_depth()
        });
        let spawned = tokio::spawn(sessions.spawn(spawn_request(name, "work")));
        let create = create_seen_rx.recv().await.expect("the child create");
        seen.push(create["config"]["sandbox"].clone());
        verdict_tx.send(false).expect("refuse the create");
        let _ = spawned.await.expect("spawn task");
    }
    assert_eq!(seen, vec![Value::Null, json!("read-only")]);
}

/// A typed-agent, worktree-isolated spawn: the create carries the agent
/// definition (the worker appends its instructions and gates its tools)
/// and runs the child in its worktree; the delete removes the unchanged
/// worktree with the child.
#[tokio::test]
async fn an_agent_spawn_carries_its_definition_and_its_worktree_goes_with_the_delete() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    let repo = tempfile::tempdir().unwrap();
    pa_core::git_env::run_fixture_git(repo.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(repo.path().join("f.txt"), "x\n").unwrap();
    pa_core::git_env::run_fixture_git(repo.path(), &["add", "."]);
    pa_core::git_env::run_fixture_git(repo.path(), &["commit", "-q", "-m", "init"]);
    let worktree = pa_core::worktree::create(&pa_core::worktree::CreateRequest {
        name: Some("agent-t1".to_string()),
        from: repo.path().to_path_buf(),
        base: pa_core::worktree::BaseRef::Head,
        hooks: None,
    })
    .unwrap();
    let definition = pa_core::agents::parse_agent_definition(
        "---\nname: reviewer\ndescription: Reviews\ntools: Read\n---\nReview it.",
        std::path::Path::new("reviewer.md"),
        pa_core::agents::AgentSource::Project,
    )
    .unwrap();
    let request = RlmSpawnRequest {
        cwd: Some(worktree.path.to_string_lossy().to_string()),
        agent: Some(definition.clone()),
        worktree: Some(worktree.clone()),
        ..spawn_request("rev", "review the diff")
    };

    let spawned = tokio::spawn(sessions.spawn(request));
    let create = create_seen_rx.recv().await.expect("the create");
    verdict_tx.send(true).expect("admit the create");
    spawned.await.expect("spawn task").expect("spawn admission");
    assert_eq!(
        (
            create["config"]["cwd"].clone(),
            create["config"]["agentDefinition"].clone(),
            create["runtimeMetadata"]["agentType"].clone(),
        ),
        (
            json!(worktree.path.to_string_lossy()),
            serde_json::to_value(&definition).unwrap(),
            json!("reviewer"),
        )
    );

    sessions
        .delete_subagent("rev".to_string())
        .await
        .expect("delete the child");
    assert!(
        !worktree.path.exists(),
        "the unchanged worktree is removed with the child"
    );
}

/// A parent run under `--no-context-files` (and the other resource
/// exclusions) creates every child with the same exclusions: before, a
/// child loaded the AGENTS.md/CLAUDE.md files the parent was told to skip.
#[tokio::test]
async fn a_child_create_inherits_the_parents_resource_exclusions() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    let mut seen = Vec::new();
    for (name, exclusions) in [
        (
            "plain",
            pa_types::daemon::SessionResourceExclusions::default(),
        ),
        (
            "bare",
            pa_types::daemon::SessionResourceExclusions {
                no_skills: false,
                no_prompt_templates: true,
                no_context_files: true,
            },
        ),
    ] {
        sessions.set_identity(ParentIdentity {
            model: Some("mock/mock-1".to_string()),
            cwd: Some(std::env::temp_dir().to_string_lossy().to_string()),
            resource_exclusions: exclusions,
            ..ParentIdentity::with_default_depth()
        });
        let spawned = tokio::spawn(sessions.spawn(spawn_request(name, "work")));
        let create = create_seen_rx.recv().await.expect("the child create");
        let config = &create["config"];
        seen.push((
            config["noSkills"].clone(),
            config["noPromptTemplates"].clone(),
            config["noContextFiles"].clone(),
        ));
        verdict_tx.send(false).expect("refuse the create");
        let _ = spawned.await.expect("spawn task");
    }
    assert_eq!(
        seen,
        vec![
            (Value::Null, Value::Null, Value::Null),
            (Value::Null, json!(true), json!(true)),
        ]
    );
}

/// A pre-picked child id is idempotent: a spawn that repeats a known id
/// adopts the child (the same handle, no second create), and an unknown id
/// whose child dir exists may have been admitted before a restart, so it is
/// refused without a create.
#[tokio::test]
async fn a_pre_picked_child_id_adopts_a_known_child_and_refuses_an_unknown_admission() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    let root = sessions.inner.agent_dir.clone();
    sessions.set_identity(ParentIdentity {
        model: Some("mock/mock-1".to_string()),
        cwd: Some(root.to_string_lossy().to_string()),
        session_id: Some("parent-file".to_string()),
        ..ParentIdentity::with_default_depth()
    });
    let picked = |child_id: &str, name: &str| RlmSpawnRequest {
        child_id: Some(child_id.to_string()),
        ..spawn_request(name, "the task")
    };
    verdict_tx.send(true).unwrap();
    let first = sessions
        .spawn(picked("sub-0123abcd", "adopted"))
        .await
        .expect("the first spawn admits");
    create_seen_rx.recv().await.expect("one create");
    let again = sessions
        .spawn(picked("sub-0123abcd", "adopted"))
        .await
        .expect("the repeated id adopts");
    assert_eq!(
        (again.rlm_child_id, again.name, again.session_dir),
        (first.rlm_child_id, first.name, first.session_dir)
    );

    std::fs::create_dir_all(
        pa_core::session_engine::rlm_host::rlm_child_session_dir_path(
            &root,
            Some("parent-file"),
            "sub-89abcdef",
        ),
    )
    .unwrap();
    let refused = sessions
        .spawn(picked("sub-89abcdef", "lost"))
        .await
        .expect_err("an unknown admission is refused");
    assert_eq!(
        refused.to_string(),
        pa_core::session_engine::rlm_host::rlm_admission_unknown("sub-89abcdef")
    );
    assert!(
        create_seen_rx.try_recv().is_err(),
        "neither the adoption nor the refusal creates a child"
    );
}

/// F4 (`docs/tla-lifecycle.md`, `ChildAdoption_concurrent_answer`): two in-flight
/// `rlm.spawn` calls with one caller-picked child id (a resumed workflow re-driving an
/// id its original is still spawning, a retried host request). The second must answer
/// the first's handle, idempotently, never a second create (which the real supervisor's
/// name reservation would refuse as "Agent name ... is unavailable"), and its failure
/// must not remove the first child's temp dir (this parent has no session id).
///
/// The test runs on the current-thread runtime: each `yield_now` lets the second spawn
/// run to its first pending point, past the host's registry and dir checks, before the
/// first admission registers.
#[tokio::test]
async fn a_concurrent_same_id_spawn_answers_the_first_spawns_handle() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    let request = |prompt: &str| RlmSpawnRequest {
        child_id: Some("wf-agent-1".to_string()),
        name: None,
        ..spawn_request("unused", prompt)
    };

    // The first spawn parks inside its create admission.
    let first = tokio::spawn(sessions.spawn(request("the task")));
    let create = create_seen_rx
        .recv()
        .await
        .expect("the first create reaches the supervisor");
    // The second spawn starts while the first is in flight.
    let second = tokio::spawn(sessions.spawn(request("the task")));
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    // Admit the first create; a second create (the race) is refused, as the real
    // supervisor's name reservation refuses it.
    verdict_tx.send(true).expect("admit the first create");
    verdict_tx.send(false).expect("refuse a second create");
    let first = first.await.expect("first task").expect("first admission");
    let second = second
        .await
        .expect("second task")
        .expect("the second caller gets the first spawn's handle");
    assert_eq!(
        (
            &second.rlm_child_id,
            &second.name,
            &second.session_dir,
            &second.model
        ),
        (
            &first.rlm_child_id,
            &first.name,
            &first.session_dir,
            &first.model
        )
    );
    assert_eq!(create["type"], "create");
    assert!(
        create_seen_rx.try_recv().is_err(),
        "only one create reached the supervisor"
    );
    assert!(
        std::path::Path::new(&first.session_dir).exists(),
        "the first child's temp dir survives"
    );
}

/// A fork spawn creates its child over a copy of the parent's conversation:
/// the create names a seeded session file that carries the parent's rows
/// and the inherited system prompt, and the child is typed `fork`.
#[tokio::test]
async fn a_fork_child_is_created_over_a_copy_of_the_parents_conversation() {
    let (create_seen_tx, mut create_seen_rx) = mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = mpsc::unbounded_channel();
    let (rename_seen_tx, _rename_seen_rx) = mpsc::unbounded_channel();
    let sessions =
        sessions_with_gated_supervisor(create_seen_tx, verdict_rx, rename_seen_tx, None).await;
    let parent_dir = crate::test_support::TestDir::new("pa-rlm-fork-parent-");
    let mut parent = pa_core::session::manager::SessionManager::persisted(
        parent_dir.as_ref(),
        parent_dir.as_ref(),
    );
    parent.new_session(&pa_core::session::manager::NewSessionOptions::default());
    for message in [
        json!({ "role": "user", "content": "the parent's question", "timestamp": 1 }),
        json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "the parent's answer" }],
            "api": "anthropic-messages", "provider": "mock", "model": "mock-1",
            "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                       "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } },
            "stopReason": "stop", "timestamp": 2
        }),
    ] {
        parent
            .append_message(serde_json::from_value(message).unwrap())
            .unwrap();
    }
    parent.flush_now().unwrap();
    let seed = pa_core::session_engine::rlm_fork::RlmForkSeed {
        parent_session_file: parent.get_session_file().unwrap().to_path_buf(),
        system_prompt: "the parent's system prompt".to_string(),
        cache_retention: None,
        permission_mode: None,
    };
    let mut request = spawn_request("forked", "check the lane");
    request.fork = Some(seed.clone());

    let mut spawned = tokio::spawn(sessions.spawn(request));
    // A host that refuses the fork ends the spawn before any create.
    let create = tokio::select! {
        create = create_seen_rx.recv() => create.expect("the fork's create"),
        result = &mut spawned => panic!("the fork spawn ended before its create: {result:?}"),
    };
    let path = std::path::PathBuf::from(create["sessionPath"].as_str().expect("a session path"));
    let copied = std::fs::read_to_string(&path).unwrap();
    assert!(
        copied.contains("the parent's question")
            && copied.contains("the parent's answer")
            && copied.contains(r#""name":"forked""#),
        "{copied}"
    );
    assert_eq!(
        (
            pa_core::session_engine::rlm_fork::fork_inheritance_in_session_file(&path),
            create["runtimeMetadata"]["agentType"].clone(),
        ),
        (Some(seed.inheritance()), json!("fork"))
    );
    verdict_tx.send(true).unwrap();
    spawned.await.unwrap().unwrap();

    // The parent names its fork child for a bubbled question
    // (`ask_parent_confirmation`); a plain child or a stranger is none.
    let plain = tokio::spawn(sessions.spawn(spawn_request("plain", "list the lanes")));
    create_seen_rx
        .recv()
        .await
        .expect("the plain child's create");
    verdict_tx.send(true).unwrap();
    plain.await.unwrap().unwrap();
    assert_eq!(
        (
            sessions.fork_child_name("forked-live").await,
            sessions.fork_child_name("child-live").await,
            sessions.fork_child_name("stranger-live").await,
        ),
        (Some("forked".to_string()), None, None)
    );
}
