use std::sync::Arc;

use tokio::sync::Mutex;

use super::*;
use crate::kernel::shared::HostRequestPayload;
use crate::session::manager::SessionManager;

/// A host recording every call, answering with fixed handles.
/// One recorded collect call: its targets and timeout.
type CollectCall = (Vec<String>, u64);
/// One recorded rename: the normalized name and the optional child id.
type RecordedRename = (String, Option<String>);

struct RecordingHost {
    spawn_requests: Arc<Mutex<Vec<RlmSpawnRequest>>>,
    create_requests: Arc<Mutex<Vec<RlmCreateSessionRequest>>>,
    targets: Arc<Mutex<Vec<String>>>,
    collects: Arc<Mutex<Vec<CollectCall>>>,
    renames: Arc<Mutex<Vec<RecordedRename>>>,
}

impl RecordingHost {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            spawn_requests: Arc::new(Mutex::new(Vec::new())),
            create_requests: Arc::new(Mutex::new(Vec::new())),
            targets: Arc::new(Mutex::new(Vec::new())),
            collects: Arc::new(Mutex::new(Vec::new())),
            renames: Arc::new(Mutex::new(Vec::new())),
        })
    }
}

impl RlmSubagentHost for RecordingHost {
    fn spawn(&self, request: RlmSpawnRequest) -> RlmHostFuture<RlmSpawnHandle> {
        let requests = Arc::clone(&self.spawn_requests);
        Box::pin(async move {
            requests.lock().await.push(request);
            Ok(RlmSpawnHandle {
                rlm_child_id: "sub-1".into(),
                name: "worker".into(),
                session_dir: "/tmp/sub-1".into(),
                model: "p/m".into(),
            })
        })
    }
    fn create_session(
        &self,
        request: RlmCreateSessionRequest,
    ) -> RlmHostFuture<RlmCreateSessionHandle> {
        let requests = Arc::clone(&self.create_requests);
        Box::pin(async move {
            requests.lock().await.push(request);
            Ok(RlmCreateSessionHandle {
                active_session_id: "live-2".into(),
                session_id: "s-2".into(),
                name: "root-2".into(),
                session_file: "/tmp/s-2.jsonl".into(),
                model: "p/m".into(),
            })
        })
    }
    fn list_subagents(&self) -> RlmHostFuture<Vec<RlmSubagentEntry>> {
        Box::pin(async {
            Ok(vec![RlmSubagentEntry {
                rlm_child_id: "sub-1".into(),
                active_session_id: Some("live-2".into()),
                session_id: Some("s-2".into()),
                session_name: "worker".into(),
                session_dir: "/tmp/sub-1".into(),
                status: "running",
                activity: Some(RlmSubagentActivity {
                    kind: "executing",
                    tool_name: Some("bash".into()),
                }),
                tool_use_count: Some(3),
                duration_ms: Some(1_500),
                answer_preview: None,
                replied_since_task: Some(false),
                progress_note: Some("halfway".into()),
                label: Some("child agent".into()),
                last_activity_at: Some(1_000),
                activity_stale_ms: None,
            }])
        })
    }
    fn interrupt_subagent(&self, target: String) -> RlmHostFuture<RlmInterruptSubagentResult> {
        let targets = Arc::clone(&self.targets);
        Box::pin(async move {
            targets.lock().await.push(target.clone());
            if target != "sub-1" {
                return Ok(RlmInterruptSubagentResult::not_found());
            }
            Ok(RlmInterruptSubagentResult::resolved(
                RlmSubagentEntry {
                    rlm_child_id: "sub-1".into(),
                    active_session_id: Some("live-2".into()),
                    session_id: Some("s-2".into()),
                    session_name: "worker".into(),
                    session_dir: "/tmp/sub-1".into(),
                    status: "running",
                    activity: None,
                    tool_use_count: None,
                    duration_ms: None,
                    answer_preview: None,
                    replied_since_task: None,
                    progress_note: None,
                    label: None,
                    last_activity_at: None,
                    activity_stale_ms: None,
                },
                /*aborted*/ true,
            ))
        })
    }
    fn delete_subagent(&self, target: String) -> RlmHostFuture<RlmDeleteSubagentResult> {
        let targets = Arc::clone(&self.targets);
        Box::pin(async move {
            targets.lock().await.push(target);
            Ok(RlmDeleteSubagentResult {
                subagent: RlmSubagentEntry {
                    rlm_child_id: "sub-1".into(),
                    active_session_id: None,
                    session_id: None,
                    session_name: "worker".into(),
                    session_dir: "/tmp/sub-1".into(),
                    status: "completed",
                    activity: None,
                    tool_use_count: None,
                    duration_ms: None,
                    answer_preview: None,
                    replied_since_task: None,
                    progress_note: None,
                    label: None,
                    last_activity_at: None,
                    activity_stale_ms: None,
                },
                outcome: Some("deleted"),
            })
        })
    }
    fn collect(&self, targets: Vec<String>, timeout_ms: u64) -> RlmHostFuture<Vec<RlmChildResult>> {
        let collects = Arc::clone(&self.collects);
        Box::pin(async move {
            collects.lock().await.push((targets, timeout_ms));
            Ok(vec![RlmChildResult {
                rlm_child_id: "sub-1".into(),
                session_name: Some("worker".into()),
                session_dir: Some("/tmp/sub-1".into()),
                status: "done",
                settled: true,
                answer_preview: Some("all done".into()),
                answer_text: Some("all done".into()),
                error: None,
                duration_ms: Some(2_000),
                tool_use_count: Some(3),
                subagent_tokens: None,
                replied_since_task: Some(true),
            }])
        })
    }
    fn rename(&self, name: String, session_id: Option<String>) -> RlmHostFuture<String> {
        let renames = Arc::clone(&self.renames);
        Box::pin(async move {
            renames.lock().await.push((name.clone(), session_id));
            Ok(name)
        })
    }
}

fn persisted_session(dir: &std::path::Path) -> SessionManager {
    let session_dir = dir.join("session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let mut session = SessionManager::in_memory(dir);
    session.materialize_session_file(Some(session_dir));
    session
}

/// Write a models.json with one auth-configured custom provider.
fn registry_with_custom_model(dir: &std::path::Path) -> Arc<ModelRegistry> {
    // Hermetic environment credential source: this sandbox exports
    // PRIME_API_KEY globally, which would unlock the built-in providers
    // and evict the custom catalog from the default empty-query limit.
    struct NoEnvCredentials;
    impl crate::auth::manager::EnvCredentialSource for NoEnvCredentials {
        fn key_names(&self, _provider: &str) -> Option<Vec<String>> {
            None
        }
        fn api_key(&self, _provider: &str) -> Option<String> {
            None
        }
        fn prime_team_id(&self) -> Option<String> {
            None
        }
        fn prime_context(&self) -> Option<String> {
            None
        }
        fn ambient_identity_material(&self, _provider: &str) -> String {
            String::new()
        }
    }
    std::fs::write(
            dir.join("models.json"),
            r#"{
                "providers": {
                    "test-provider": {
                        "baseUrl": "http://localhost:9",
                        "apiKey": "test-key",
                        "api": "openai-completions",
                        "models": [
                            { "id": "glm-5.3", "name": "GLM 5.3", "contextWindow": 1000, "maxTokens": 100 },
                            { "id": "glm-5.3-turbo", "name": "GLM Turbo", "contextWindow": 1000, "maxTokens": 100 }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
    let auth = crate::auth::AuthStorage::in_memory_with_env(
        &crate::auth::types::AuthStorageData::default(),
        std::sync::Arc::new(crate::auth::NoOAuth),
        std::sync::Arc::new(NoEnvCredentials),
    );
    Arc::new(ModelRegistry::create(auth, dir.join("models.json")))
}

fn wired(
    dir: &std::path::Path,
    host: Option<Arc<dyn RlmSubagentHost>>,
) -> crate::session_engine::runtime_wiring::SessionKernelWiring {
    let session = persisted_session(dir);
    let registry = registry_with_custom_model(dir);
    crate::session_engine::runtime_wiring::wire_session_runtime(
        session,
        dir,
        crate::session_engine::runtime_wiring::RlmWiring {
            model_registry: Some(Arc::clone(&registry)),
            subagent_host: host,
            usage_store: None,
            progress_note_emit: None,
            factory_notices: None,
        },
        None,
        None,
    )
}

fn payload(data: Value) -> HostRequestPayload {
    HostRequestPayload { data }
}

async fn call(
    wiring: &crate::session_engine::runtime_wiring::SessionKernelWiring,
    request_type: &str,
    data: Value,
) -> anyhow::Result<Value> {
    let handler = wiring
        .handlers
        .get(request_type)
        .unwrap_or_else(|| panic!("{request_type} handler registered"))
        .clone();
    handler(payload(data)).await
}

#[tokio::test]
async fn find_models_round_trip_through_the_registry() {
    let dir = tempfile::TempDir::new().unwrap();
    let wiring = wired(dir.path(), None);
    // The bundled catalog also answers, so query by the custom selector.
    let response = call(
        &wiring,
        "rlm.find_models",
        json!({ "type": "rlm.find_models", "query": "test-provider/glm-5.3" }),
    )
    .await
    .unwrap();
    let models = response["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(
        models[0],
        json!({
            "provider": "test-provider",
            "id": "glm-5.3",
            "name": "GLM 5.3",
            "selector": "test-provider/glm-5.3",
        })
    );
    assert_eq!(models[1]["selector"], "test-provider/glm-5.3-turbo");
    let response = call(
        &wiring,
        "rlm.find_models",
        json!({ "type": "rlm.find_models", "query": "glm-5.3", "limit": 2 }),
    )
    .await
    .unwrap();
    let models = response["models"].as_array().unwrap();
    assert_eq!(
        models[0]["selector"], "test-provider/glm-5.3",
        "exact selector match ranks first: {models:?}"
    );
    // Default limit 8, empty query lists every searchable model.
    let response = call(
        &wiring,
        "rlm.find_models",
        json!({ "type": "rlm.find_models", "query": "" }),
    )
    .await
    .unwrap();
    let listed = response["models"].as_array().unwrap();
    assert!(listed.len() >= 2);
    let selectors: Vec<&str> = listed
        .iter()
        .map(|model| model["selector"].as_str().unwrap())
        .collect();
    assert!(selectors.contains(&"test-provider/glm-5.3"));
    assert!(selectors.contains(&"test-provider/glm-5.3-turbo"));
    // Validation: query type, limit range.
    let error = call(&wiring, "rlm.find_models", json!({ "limit": 3 }))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "rlm.find_models query must be a string");
    let error = call(
        &wiring,
        "rlm.find_models",
        json!({ "query": "glm", "limit": 0 }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.find_models limit must be an integer from 1 to 20"
    );
    let error = call(
        &wiring,
        "rlm.find_models",
        json!({ "query": "glm", "limit": "eight" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.find_models limit must be an integer from 1 to 20"
    );
}

#[tokio::test]
async fn progress_note_throttles_and_stores() {
    let dir = tempfile::TempDir::new().unwrap();
    let wiring = wired(dir.path(), None);
    let accepted = call(
        &wiring,
        "rlm.progress.note",
        json!({ "type": "rlm.progress.note", "message": "  making progress  " }),
    )
    .await
    .unwrap();
    assert_eq!(accepted, json!({ "accepted": true }));
    let (latest, _) = wiring.rlm.notes.latest_note().unwrap();
    assert_eq!(latest, "making progress");
    wiring.rlm.notes.clear();
    assert!(wiring.rlm.notes.latest_note().is_none());
    let still_throttled = call(
        &wiring,
        "rlm.progress.note",
        json!({ "type": "rlm.progress.note", "message": "too soon" }),
    )
    .await
    .unwrap();
    assert_eq!(still_throttled["accepted"], false);
    let throttled = call(
        &wiring,
        "rlm.progress.note",
        json!({ "type": "rlm.progress.note", "message": "again" }),
    )
    .await
    .unwrap();
    assert_eq!(throttled["accepted"], false);
    let retry = throttled["retry_after_ms"].as_u64().unwrap();
    assert!(retry > 0 && retry <= RLM_PROGRESS_NOTE_MIN_INTERVAL_MS);
    // Validation: empty and oversized messages.
    let error = call(&wiring, "rlm.progress.note", json!({ "message": "  " }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.progress.note message must be a non-empty string"
    );
    let astral = "\u{1F600}".repeat(513);
    let error = call(&wiring, "rlm.progress.note", json!({ "message": astral }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.progress.note message must be at most 512 characters"
    );
}

/// A child spawned while plan mode is on starts in plan mode (it must
/// not be an edit escape hatch); the request reads the live switch.
#[tokio::test]
async fn a_spawn_carries_the_parents_plan_mode() {
    let dir = tempfile::TempDir::new().unwrap();
    let host = RecordingHost::new();
    let spawn_requests = Arc::clone(&host.spawn_requests);
    let wiring = wired(dir.path(), Some(host));
    let mode = super::super::plan_mode::PlanModeSwitch::new(true);
    let _ = wiring.rlm.plan_mode.set(mode.clone());
    let spawn = || {
        call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "look around", "kwargs": {} }),
        )
    };
    spawn().await.unwrap();
    mode.set(false);
    spawn().await.unwrap();
    let inherited: Vec<bool> = spawn_requests
        .lock()
        .await
        .iter()
        .map(|request| request.plan_mode)
        .collect();
    assert_eq!(inherited, vec![true, false]);
}

/// Claude Code's concurrency cap: at the cap (here 1, from the setting,
/// with the recording host's one running child) a spawn is refused with
/// "do not retry"; an orchestrator's spawn with its own child id is not.
#[tokio::test]
async fn a_spawn_at_the_concurrency_cap_is_refused_without_retry() {
    let dir = tempfile::TempDir::new().unwrap();
    // The wiring's spawn context reads its settings from the test dir.
    std::fs::write(
        dir.path().join("settings.json"),
        r#"{"rlmMaxConcurrentSubagents": 1}"#,
    )
    .unwrap();
    let host = RecordingHost::new();
    let spawn_requests = Arc::clone(&host.spawn_requests);
    let wiring = wired(dir.path(), Some(host));
    let refused = call(
        &wiring,
        "rlm.run",
        json!({ "prompt": "one more", "kwargs": { "name": "extra" } }),
    )
    .await
    .unwrap_err();
    assert!(
        refused.to_string().starts_with(
            "Concurrent subagent limit reached: this session can run 1 subagents at once. Do not \
             retry;"
        ),
        "{refused:#}"
    );
    call(
        &wiring,
        "rlm.run",
        json!({ "prompt": "journaled", "kwargs": { "name": "wf", "child_id": "sub-0123abcd" } }),
    )
    .await
    .unwrap();
    assert_eq!(spawn_requests.lock().await.len(), 1);
}

/// Claude Code's shared-checkout note: a second unisolated write-capable
/// child in the directory of a running one gets the note in its task, and
/// the parent gets it in the spawn reply.
#[tokio::test]
async fn a_second_writer_in_one_checkout_carries_the_shared_checkout_note() {
    let dir = tempfile::TempDir::new().unwrap();
    let host = RecordingHost::new();
    let spawn_requests = Arc::clone(&host.spawn_requests);
    let wiring = wired(dir.path(), Some(host));
    let spawn = |prompt: &'static str| {
        call(
            &wiring,
            "rlm.run",
            json!({ "prompt": prompt, "kwargs": { "name": "writer" } }),
        )
    };
    let first = spawn("first").await.unwrap();
    let second = spawn("second").await.unwrap();
    assert_eq!(first.get("warning"), None);
    assert_eq!(
        second["warning"],
        json!(super::super::rlm_spawn_guard::SHARED_CHECKOUT_WARNING)
    );
    let prompts: Vec<String> = spawn_requests
        .lock()
        .await
        .iter()
        .map(|request| request.prompt.clone())
        .collect();
    assert_eq!(
        prompts,
        [
            "first".to_string(),
            super::super::rlm_spawn_guard::with_shared_checkout_note("second"),
        ]
    );
}

/// The accepted note announces with its message and wall-clock
/// timestamp; a throttled note announces nothing.
#[tokio::test]
async fn accepted_note_announces_throttled_note_stays_silent() {
    let dir = tempfile::TempDir::new().unwrap();
    let session = persisted_session(dir.path());
    let announced: Arc<std::sync::Mutex<Vec<(String, u64)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&announced);
    let wiring = crate::session_engine::runtime_wiring::wire_session_runtime(
        session,
        dir.path(),
        crate::session_engine::runtime_wiring::RlmWiring {
            model_registry: None,
            subagent_host: None,
            usage_store: None,
            progress_note_emit: Some(Arc::new(move |message, timestamp| {
                sink.lock().unwrap().push((message.to_string(), timestamp));
            })),
            factory_notices: None,
        },
        None,
        None,
    );
    call(
        &wiring,
        "rlm.progress.note",
        json!({ "type": "rlm.progress.note", "message": "halfway" }),
    )
    .await
    .unwrap();
    let seen = announced.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the accepted note announced: {seen:?}");
    assert_eq!(seen[0].0, "halfway");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(
        seen[0].1.abs_diff(now_ms) < 5_000,
        "the announcement carries the note's wall-clock timestamp"
    );
    call(
        &wiring,
        "rlm.progress.note",
        json!({ "type": "rlm.progress.note", "message": "again" }),
    )
    .await
    .unwrap();
    assert_eq!(announced.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn spawn_round_trip_through_the_registry() {
    let dir = tempfile::TempDir::new().unwrap();
    let host = RecordingHost::new();
    let spawn_requests = Arc::clone(&host.spawn_requests);
    let wiring = wired(dir.path(), Some(host));
    let response = call(
        &wiring,
        "rlm.run",
        json!({
            "type": "rlm.run",
            "prompt": "ship the lane",
            "kwargs": {
                "name": "worker", "model": "p/m", "thinking": "High",
                "factory": { "runId": "r1", "specId": "sw", "stateId": "build" },
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        response,
        json!({
            "rlm_child_id": "sub-1",
            "name": "worker",
            "session_dir": "/tmp/sub-1",
            "model": "p/m",
        })
    );
    let requests = spawn_requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].prompt, "ship the lane");
    assert_eq!(requests[0].name.as_deref(), Some("worker"));
    assert_eq!(requests[0].model.as_deref(), Some("p/m"));
    assert_eq!(requests[0].thinking.as_deref(), Some("high"));
    // Local regression: an omitted `target` lands as a local placement.
    assert_eq!(requests[0].target, RlmSpawnTarget::Local);
    assert_eq!(
        requests[0].factory,
        Some(RlmFactoryTag {
            run_id: "r1".to_string(),
            spec_id: "sw".to_string(),
            state_id: "build".to_string(),
        })
    );
    drop(requests);

    // Validation: prompt type, unsupported kwargs, name rules.
    let error = call(&wiring, "rlm.run", json!({ "kwargs": {} }))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "rlm.spawn prompt must be a string");
    let error = call(
        &wiring,
        "rlm.run",
        json!({ "prompt": "p", "kwargs": { "name": "w", "depth": 1, "budget": 2 } }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Unsupported rlm.spawn kwargs: budget, depth"
    );
    let error = call(
        &wiring,
        "rlm.run",
        json!({ "prompt": "p", "kwargs": { "name": "  " } }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "rlm.spawn name must not be empty");
    let error = call(
        &wiring,
        "rlm.run",
        json!({ "prompt": "p", "kwargs": { "name": "all" } }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Broadcast agent messaging is not supported"
    );
    let error = call(
        &wiring,
        "rlm.run",
        json!({ "prompt": "p", "kwargs": { "thinking": "sideways" } }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.spawn thinking must be one of: off, minimal, low, medium, high, xhigh, max"
    );
    let error = call(
        &wiring,
        "rlm.run",
        json!({ "prompt": "p", "kwargs": { "name": 5 } }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "rlm.spawn name must be a string");
}

#[tokio::test]
async fn spawn_target_placement_contract() {
    let dir = tempfile::TempDir::new().unwrap();
    let host = RecordingHost::new();
    let spawn_requests = Arc::clone(&host.spawn_requests);
    let wiring = wired(dir.path(), Some(host));

    // Valid: explicit "local" admits through the host like an omitted
    // target (case and whitespace normalize like thinking levels).
    let admitted = call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w1", "target": " LOCAL " } }),
        )
        .await
        .unwrap();
    assert_eq!(admitted["rlm_child_id"], "sub-1");
    assert_eq!(spawn_requests.lock().await[0].target, RlmSpawnTarget::Local);

    // Cloud placement: refused before the host, with the explicit
    // unsupported-backend error — never a silent local spawn.
    let error = call(
        &wiring,
        "rlm.run",
        json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w2", "target": "cloud" } }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.spawn target \"cloud\" is unsupported: no cloud child backend exists yet, \
             and the child is never run locally instead. \
             Omit target (or use \"local\") to spawn a local child."
    );
    // The refused spawn never reached the host: only the local one.
    assert_eq!(spawn_requests.lock().await.len(), 1);

    // Invalid: unknown placement values and non-string targets.
    let error = call(
        &wiring,
        "rlm.run",
        json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w3", "target": "edge" } }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.spawn target must be one of: local, cloud"
    );
    let error = call(
        &wiring,
        "rlm.run",
        json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w4", "target": 5 } }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "rlm.spawn target must be a string");
    assert_eq!(spawn_requests.lock().await.len(), 1);
}

#[tokio::test]
async fn create_session_round_trip_through_the_registry() {
    let dir = tempfile::TempDir::new().unwrap();
    let host = RecordingHost::new();
    let create_requests = Arc::clone(&host.create_requests);
    let wiring = wired(dir.path(), Some(host));
    let response = call(
        &wiring,
        "rlm.create_session",
        json!({
            "type": "rlm.create_session",
            "prompt": "start a root session",
            "kwargs": { "name": "root-2", "cwd": "/tmp" }
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        response,
        json!({
            "active_session_id": "live-2",
            "session_id": "s-2",
            "name": "root-2",
            "session_file": "/tmp/s-2.jsonl",
            "model": "p/m",
        })
    );
    let requests = create_requests.lock().await;
    assert_eq!(requests[0].cwd.as_deref(), Some("/tmp"));
    drop(requests);

    // Validation: empty prompt, unsupported kwargs, empty cwd.
    let error = call(
        &wiring,
        "rlm.create_session",
        json!({ "prompt": "   ", "kwargs": {} }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.create_session prompt must not be empty"
    );
    let error = call(
        &wiring,
        "rlm.create_session",
        json!({ "prompt": "p", "kwargs": { "env": {} } }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Unsupported rlm.create_session kwargs: env"
    );
    let error = call(
        &wiring,
        "rlm.create_session",
        json!({ "prompt": "p", "kwargs": { "cwd": "  " } }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.create_session cwd must be a non-empty string"
    );
    // Without a host the TS error is exact.
    let dir2 = tempfile::TempDir::new().unwrap();
    let no_host = wired(dir2.path(), None);
    let error = call(
        &no_host,
        "rlm.create_session",
        json!({ "prompt": "p", "kwargs": {} }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.create_session requires a daemon-backed depth-0 session"
    );
}

#[tokio::test]
async fn roster_collect_and_delete_round_trip() {
    let dir = tempfile::TempDir::new().unwrap();
    let host = RecordingHost::new();
    let targets = Arc::clone(&host.targets);
    let collects = Arc::clone(&host.collects);
    let wiring = wired(dir.path(), Some(host));
    let listed = call(&wiring, "rlm.list_subagents", json!({}))
        .await
        .unwrap();
    assert_eq!(
        listed["subagents"][0],
        json!({
            "rlm_child_id": "sub-1",
            "active_session_id": "live-2",
            "session_id": "s-2",
            "session_name": "worker",
            "session_dir": "/tmp/sub-1",
            "status": "running",
            "activity": { "kind": "executing", "tool_name": "bash" },
            "tool_use_count": 3,
            "duration_ms": 1500,
            "replied_since_task": false,
            "progress_note": "halfway",
            "label": "child agent",
            "last_activity_at": 1000,
        })
    );
    let deleted = call(
        &wiring,
        "rlm.delete_subagent",
        json!({ "target": "  sub-1  " }),
    )
    .await
    .unwrap();
    assert_eq!(deleted["subagent"]["status"], "completed");
    assert_eq!(deleted["outcome"], "deleted");
    assert_eq!(*targets.lock().await, vec!["sub-1".to_string()]);

    let collected = call(
        &wiring,
        "rlm.collect",
        json!({ "targets": ["sub-1"], "timeout_ms": 250 }),
    )
    .await
    .unwrap();
    assert_eq!(collected["results"][0]["status"], "done");
    assert_eq!(collected["results"][0]["settled"], true);
    assert_eq!(collected["results"][0]["answer_preview"], "all done");
    assert_eq!(
        *collects.lock().await,
        vec![(vec!["sub-1".to_string()], 250u64)]
    );
    // Defaults: absent targets mean every child, absent timeout is 0.
    call(&wiring, "rlm.collect", json!({})).await.unwrap();
    assert_eq!(
        collects
            .lock()
            .await
            .last()
            .map(|(targets, timeout)| (targets.clone(), *timeout)),
        Some((vec![], 0))
    );
    // Validation: target shapes and timeout bound.
    let error = call(&wiring, "rlm.collect", json!({ "targets": "sub-1" }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.collect targets must be an array of child ids or names"
    );
    let error = call(&wiring, "rlm.collect", json!({ "targets": ["sub-1", " "] }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.collect targets must be non-empty strings"
    );
    let error = call(&wiring, "rlm.collect", json!({ "timeout_ms": -1 }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.collect timeout_ms must be a non-negative integer up to 2147483647"
    );
    let error = call(&wiring, "rlm.delete_subagent", json!({ "target": "" }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.delete_subagent target must be a non-empty string"
    );
}

#[tokio::test]
async fn interrupt_subagent_round_trip_and_validation() {
    let dir = tempfile::TempDir::new().unwrap();
    let host = RecordingHost::new();
    let targets = Arc::clone(&host.targets);
    let wiring = wired(dir.path(), Some(host as Arc<dyn RlmSubagentHost>));
    let interrupted = call(
        &wiring,
        "rlm.interrupt_subagent",
        json!({ "target": "  sub-1  " }),
    )
    .await
    .unwrap();
    assert_eq!(
        interrupted,
        json!({
            "subagent": {
                "rlm_child_id": "sub-1",
                "active_session_id": "live-2",
                "session_id": "s-2",
                "session_name": "worker",
                "session_dir": "/tmp/sub-1",
                "status": "running",
            },
            "outcome": "interrupted",
        })
    );
    let missing = call(
        &wiring,
        "rlm.interrupt_subagent",
        json!({ "target": "ghost" }),
    )
    .await
    .unwrap();
    assert_eq!(missing, json!({ "subagent": null, "outcome": "not_found" }));
    assert_eq!(
        *targets.lock().await,
        vec!["sub-1".to_string(), "ghost".to_string()]
    );
    let error = call(&wiring, "rlm.interrupt_subagent", json!({ "target": " " }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.interrupt_subagent target must be a non-empty string"
    );
}

#[test]
fn interrupt_outcome_follows_the_row_status_and_the_abort() {
    let row = |status: &'static str| RlmSubagentEntry {
        rlm_child_id: "sub-1".into(),
        active_session_id: None,
        session_id: None,
        session_name: "worker".into(),
        session_dir: "/tmp/sub-1".into(),
        status,
        activity: None,
        tool_use_count: None,
        duration_ms: None,
        answer_preview: None,
        replied_since_task: None,
        progress_note: None,
        label: None,
        last_activity_at: None,
        activity_stale_ms: None,
    };
    let outcomes: Vec<RlmInterruptOutcome> = [
        ("running", true),
        ("running", false),
        ("completed", true),
        ("completed", false),
        ("error", true),
        ("error", false),
    ]
    .into_iter()
    .map(|(status, aborted)| RlmInterruptSubagentResult::resolved(row(status), aborted).outcome)
    .collect();
    assert_eq!(
        outcomes,
        vec![
            RlmInterruptOutcome::Interrupted,
            RlmInterruptOutcome::Idle,
            RlmInterruptOutcome::Interrupted,
            RlmInterruptOutcome::Idle,
            RlmInterruptOutcome::Terminal,
            RlmInterruptOutcome::Terminal,
        ]
    );
}

#[tokio::test]
async fn rename_round_trip_and_validation() {
    let dir = tempfile::TempDir::new().unwrap();
    let host = RecordingHost::new();
    let renames = Arc::clone(&host.renames);
    let wiring = wired(dir.path(), Some(host));

    // A child rename forwards the normalized name and the trimmed
    // session id (the Python side already resolved handles to child
    // ids).
    let reply = call(
        &wiring,
        "rlm.rename",
        json!({ "name": "  bench-runner ", "session_id": "  sub-1  " }),
    )
    .await
    .unwrap();
    assert_eq!(reply, json!({ "name": "bench-runner" }));
    assert_eq!(
        *renames.lock().await,
        vec![("bench-runner".to_string(), Some("sub-1".to_string()))]
    );

    // A self rename carries no session id.
    call(&wiring, "rlm.rename", json!({ "name": "solo" }))
        .await
        .unwrap();
    assert_eq!(
        renames.lock().await.last(),
        Some(&("solo".to_string(), None))
    );

    // Validation: the shared spawn normalizer (the length rule) plus
    // the rename-local broadcast guard, then the session id shape.
    let error = call(&wiring, "rlm.rename", json!({})).await.unwrap_err();
    assert_eq!(error.to_string(), "rlm.rename name must be a string");
    let error = call(&wiring, "rlm.rename", json!({ "name": "x".repeat(65) }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.rename name must be at most 64 characters"
    );
    let error = call(&wiring, "rlm.rename", json!({ "name": "all" }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Broadcast agent messaging is not supported"
    );
    let error = call(
        &wiring,
        "rlm.rename",
        json!({ "name": "x", "session_id": "   " }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.rename session_id must be a non-empty string"
    );
    let error = call(
        &wiring,
        "rlm.rename",
        json!({ "name": "x", "session_id": 7 }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.rename session_id must be a non-empty string"
    );
}

#[tokio::test]
async fn no_host_rename_appends_locally_and_rejects_child_targets() {
    let dir = tempfile::TempDir::new().unwrap();
    let wiring = wired(dir.path(), None);
    // A self rename appends the session's `session_info` name row
    // (TS `setSessionName`).
    let renamed = call(&wiring, "rlm.rename", json!({ "name": "solo-lane" }))
        .await
        .unwrap();
    assert_eq!(renamed, json!({ "name": "solo-lane" }));
    assert_eq!(
        wiring.session.lock().await.get_session_name(),
        Some("solo-lane".to_string())
    );
    // A child target requires the daemon-backed host.
    let error = call(
        &wiring,
        "rlm.rename",
        json!({ "name": "x", "session_id": "sub-1" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.rename with session_id requires a daemon-backed session"
    );
}

#[tokio::test]
async fn no_host_session_reports_empty_roster_and_selector_misses() {
    let dir = tempfile::TempDir::new().unwrap();
    let wiring = wired(dir.path(), None);
    let listed = call(&wiring, "rlm.list_subagents", json!({}))
        .await
        .unwrap();
    assert_eq!(listed, json!({ "subagents": [] }));
    let collected = call(&wiring, "rlm.collect", json!({})).await.unwrap();
    assert_eq!(collected, json!({ "results": [] }));
    let error = call(&wiring, "rlm.collect", json!({ "targets": ["ghost"] }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "No direct RLM child matches \"ghost\" in the current parent session"
    );
    let error = call(&wiring, "rlm.delete_subagent", json!({ "target": "ghost" }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "No direct RLM subagent matches \"ghost\" in the current parent session"
    );
    let interrupted = call(
        &wiring,
        "rlm.interrupt_subagent",
        json!({ "target": "ghost" }),
    )
    .await
    .unwrap();
    assert_eq!(
        interrupted,
        json!({ "subagent": null, "outcome": "not_found" })
    );
    let error = call(&wiring, "rlm.run", json!({ "prompt": "p", "kwargs": {} }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rlm.spawn requires a daemon-backed session: this session has no RLM child runtime"
    );
}
