//! Folded user steers across a per-session stop and a worker crash
//! (`docs/tla-lifecycle.md`, `SteerFold_stop` and `SteerFold_crash`).
use pa_core::session_engine::steering_fold::SteeringFold as _;

use super::*;

fn journaled_worker(dir: &std::path::Path, session: &str) -> std::sync::Arc<Worker> {
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: session.to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "engine": "faux", "responses": ["ack", "ack"] })),
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    *worker.recovery.lock().unwrap() =
        Some(WorkerRecoveryJournal::open(&worker.config.recovery_journal_path).unwrap());
    worker
}

fn user_steer(message: &str) -> QueuedItem {
    QueuedItem {
        priority: QueuePriority::Human,
        preview: None,
        message: message.to_string(),
        custom_message: None,
        agent_message: None,
        queue_key: None,
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible: true,
        policy: TurnPolicy::Queued,
        forced_batch: false,
        traceparent: None,
    }
}

fn lane_texts(worker: &Worker) -> Vec<String> {
    worker
        .core
        .lock()
        .unwrap()
        .steering
        .iter()
        .map(|item| item.message.clone())
        .collect()
}

/// Gap 2: a user steer the fold handed to the running turn, unread when an abort ended
/// it (parked in the agent's memory), goes back to the steering lane on a graceful
/// per-session stop (`shutdown {}`, not daemon-wide): journaled, and shown in the
/// attached clients' queue, as the daemon-wide shutdown already did.
#[tokio::test]
async fn a_per_session_stop_hands_a_parked_steer_back_to_the_queue() {
    let dir = crate::test_support::TestDir::new("pa-worker-stop-steer-");
    let worker = journaled_worker(&dir, "stop-steer-session");
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "stop-steer" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let first = worker
        .dispatch(
            "prompt_and_wait",
            &json!({ "activeSessionId": "stop-steer-session", "message": "hi" }),
        )
        .await;
    assert!(first.success, "the first turn failed: {first:?}");
    let agent = worker
        .agent_engine
        .as_ref()
        .expect("the faux script runs the agent engine")
        .built_handles()
        .expect("the created session's agent")
        .turn_agent
        .clone();
    agent.steer(pa_agent::types::AgentMessage::Standard(
        pa_agent::types::Message::User(pa_agent::types::UserMessage {
            content: pa_agent::types::UserContent::Text("also check the tests".to_string()),
            timestamp: 0,
        }),
    ));
    let mut subscription = worker.events.subscribe();

    let shutdown = worker.handle_shutdown(&json!({})).await;
    assert!(shutdown.success, "shutdown failed: {shutdown:?}");

    assert_eq!(lane_texts(&worker), ["also check the tests"]);
    let (steering, _, _) = WorkerRecoveryJournal::read_queue_snapshot(
        &worker.config.recovery_journal_path,
        "stop-steer-session",
    )
    .unwrap()
    .expect("the stop journaled the lane");
    assert_eq!(
        steering
            .iter()
            .map(|record| record.message.as_str())
            .collect::<Vec<_>>(),
        ["also check the tests"]
    );
    assert!(!agent.has_queued_messages(), "the agent kept the steer");
    let events = session_events_since(&mut subscription);
    assert!(
        events.iter().any(|event| {
            event["type"] == "session_action_update"
                && event["actions"]
                    .to_string()
                    .contains("also check the tests")
        }),
        "the attached client never saw the steer queued again: {events:?}"
    );
}

/// Gap 3: the fold took two user steers into a running turn; a model call read the
/// first (its expanded row is in the transcript), the second was still unread when the
/// worker died. The relaunched worker re-queues the unread one exactly once and does not
/// repeat the read one.
#[tokio::test]
async fn a_folded_steer_survives_a_worker_crash_exactly_once() {
    let dir = crate::test_support::TestDir::new("pa-worker-crash-steer-");
    let create = json!({
        "cwd": dir.to_string_lossy(),
        "sessionPath": dir.join("sessions").join("crash.jsonl").to_string_lossy(),
    });
    let first = journaled_worker(&dir, "crash-steer-session");
    let created = first.dispatch("create", &create).await;
    assert!(created.success, "create failed: {created:?}");
    let turn = first
        .dispatch(
            "prompt_and_wait",
            &json!({ "activeSessionId": "crash-steer-session", "message": "hi" }),
        )
        .await;
    assert!(turn.success, "the first turn failed: {turn:?}");

    // The fold at a boundary of a running turn, as the session engine drives it.
    let fold = super::super::steer_fold::WorkerSteeringFold {
        core: Arc::clone(&first.core),
        events: Arc::clone(&first.events),
        recovery: Arc::clone(&first.recovery),
        input_pauses: crate::session_input_pause::InputPauseTable::new(),
        next_ticket: std::sync::atomic::AtomicU64::new(1),
    };
    {
        let mut core = first.core.lock().unwrap();
        core.busy = true;
        core.steering.push_back(user_steer("/tpl"));
        core.steering.push_back(user_steer("unread steer"));
    }
    let taken = fold.take();
    assert_eq!(taken.len(), 2);
    for mut steer in taken {
        steer.admitted = Some(if steer.text == "/tpl" {
            "the template body".to_string()
        } else {
            steer.text.clone()
        });
        fold.settled(steer, Ok(()));
    }
    // The next model call read the first steer: its row persisted.
    first
        .core
        .lock()
        .unwrap()
        .store
        .as_mut()
        .unwrap()
        .persist_entry(
            "message",
            json!({ "message": {
                "role": "user",
                "content": [{ "type": "text", "text": "the template body" }],
                "timestamp": 1,
            }}),
        )
        .unwrap();
    // The crash: the process dies with its journal handle, its lease and the agent's
    // memory; nothing graceful runs.
    *first.recovery.lock().unwrap() = None;
    first.release_session_lease();
    drop(fold);
    drop(first);

    let relaunched = journaled_worker(&dir, "crash-steer-session");
    // Hold the pump, so the restored lane stays observable instead of starting a turn.
    let _pause = relaunched
        .input_pauses
        .acquire("crash-steer-session", "test", "observe");
    let created = relaunched.dispatch("create", &create).await;
    assert!(created.success, "the relaunch's create failed: {created:?}");
    assert_eq!(lane_texts(&relaunched), ["unread steer"]);
}
