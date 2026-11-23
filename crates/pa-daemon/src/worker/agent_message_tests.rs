//! Agent-message command tests.
use super::*;

pub(super) fn test_worker() -> crate::test_support::InTestDir<Arc<Worker>> {
    // The macOS temp root resolves through /var (a symlink); the strict
    // no-symlink placement contract requires the ORIGINAL path to be
    // symlink-free, so the fixture canonicalizes its legitimate temp
    // root at the call site.
    let dir = crate::test_support::TestDir::new_canonical("pa-worker-am-");
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "target-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": ["ack"] })),
    };
    crate::test_support::InTestDir::new(Arc::new(Worker::new(config, None)), dir)
}

pub(super) async fn created_worker() -> crate::test_support::InTestDir<Arc<Worker>> {
    let worker = test_worker();
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "target" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    worker
}

pub(super) fn queue_texts(core: &Mutex<SessionCore>, lane: Lane) -> Vec<String> {
    let core = core.lock().unwrap();
    match lane {
        Lane::Steering => &core.steering,
        Lane::FollowUp => &core.follow_up,
    }
    .iter()
    .map(|item| item.message.clone())
    .collect()
}

/// Resume after Stop, the child's half: a child its parent's sweeping Stop
/// ended (the `stoppedByUser` abort) refuses every other agent's message,
/// and takes its parent's (whose own check admitted the resume) with the
/// resumed note ahead of it.
#[tokio::test]
async fn a_stopped_child_takes_messages_only_from_its_parent() {
    let worker = created_worker().await;
    worker.core.lock().unwrap().parent_active_session_id = Some("parent-live".to_string());
    let aborted = worker
        .dispatch("abort", &json!({ "stoppedByUser": true }))
        .await;
    assert!(aborted.success, "abort failed: {aborted:?}");
    let deliver = |from: &str| {
        json!({
            "targetActiveSessionId": "target-session",
            "message": "carry on",
            "sender": { "activeSessionId": from, "sessionName": from, "runtimeKind": "subagent" },
        })
    };
    let refused = worker
        .dispatch("worker_deliver_message", &deliver("sibling-live"))
        .await;
    assert_eq!(
        refused.error,
        Some(pa_core::session_engine::rlm_stop::ResumeRefusal::NotMain.text("target-session"))
    );
    assert!(queue_texts(&worker.core, Lane::Steering).is_empty());
    let resumed = worker
        .dispatch("worker_deliver_message", &deliver("parent-live"))
        .await;
    assert!(
        resumed.success,
        "the parent's message was refused: {resumed:?}"
    );
    let sent_at = resumed.data.expect("receipt")["deliveredAt"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        queue_texts(&worker.core, Lane::Steering),
        vec![pa_core::session_engine::rlm_stop::resumed_prompt(&format!(
            "[agent-message from parent-live]\nSent: {sent_at}\n\ncarry on"
        ))]
    );
    // Resumed: the sibling may write again.
    let after = worker
        .dispatch("worker_deliver_message", &deliver("sibling-live"))
        .await;
    assert!(after.success, "{after:?}");
}

/// A child its parent interrupted is held, idle or not: its own notices
/// queue without starting a turn and its summary says so (the parent does not
/// count it as running); a sibling's message does not release it, the
/// parent's does.
#[tokio::test]
async fn an_interrupted_child_is_held_until_its_parent_writes() {
    let worker = created_worker().await;
    worker.core.lock().unwrap().parent_active_session_id = Some("parent-live".to_string());
    let interrupted = worker
        .dispatch(
            "abort",
            &json!({ crate::rlm_children::INTERRUPT_RUN_MARKER: true }),
        )
        .await;
    assert!(interrupted.success, "{interrupted:?}");
    let state = worker.dispatch("get_state", &json!({})).await;
    assert_eq!(state.data.expect("state")["heldByParent"], json!(true));
    let deliver = |from: &str| {
        json!({
            "targetActiveSessionId": "target-session",
            "message": "carry on",
            "sender": { "activeSessionId": from, "sessionName": from, "runtimeKind": "subagent" },
        })
    };
    let sibling = worker
        .dispatch("worker_deliver_message", &deliver("sibling-live"))
        .await;
    assert!(sibling.success, "{sibling:?}");
    assert!(worker.core.lock().unwrap().stop.held_by_parent);
    let parent = worker
        .dispatch("worker_deliver_message", &deliver("parent-live"))
        .await;
    assert!(parent.success, "{parent:?}");
    assert!(!worker.core.lock().unwrap().stop.held_by_parent);
}

/// Receipt shape: id, source, target, sender echo, delivered status + timestamp,
/// and the rendered prompt on the steering lane.
#[tokio::test]
async fn deliver_message_answers_the_ts_receipt_shape() {
    let worker = created_worker().await;
    let response = worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": "ping from the first session",
                "sender": {
                    "activeSessionId": "source-session",
                    "sessionId": "source-file",
                    "sessionName": "source-agent",
                    "runtimeKind": "top-level",
                    "clientId": "cli-1",
                },
            }),
        )
        .await;
    assert!(response.success, "deliver failed: {response:?}");
    assert_eq!(response.command, "worker_deliver_message");
    let data = response.data.expect("receipt data");
    assert!(
        data["id"]
            .as_str()
            .unwrap_or_default()
            .starts_with("agentmsg_"),
        "receipt id: {data}"
    );
    assert_eq!(data["source"], "agent_message");
    assert_eq!(data["message"], "ping from the first session");
    assert_eq!(data["deliveryStatus"], "delivered");
    assert_eq!(data["deliveryMode"], "steer");
    assert!(
        data["deliveredAt"].as_str().is_some(),
        "deliveredAt: {data}"
    );
    assert!(
        data.get("queuedAt").is_none(),
        "queuedAt on delivery: {data}"
    );
    assert_eq!(data["target"]["activeSessionId"], "target-session");
    assert_eq!(data["target"]["sessionName"], "target");
    assert!(
        !data["target"]["sessionId"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );
    assert_eq!(data["from"]["sessionName"], "source-agent");
    // Upstream #1189: the prompt carries the acceptance time the receipt
    // reports, so the receiver can spot mail that waited.
    assert_eq!(
        queue_texts(&worker.core, Lane::Steering),
        vec![format!(
            "[agent-message from source-agent]\nSent: {}\n\nping from the first session",
            data["deliveredAt"].as_str().unwrap()
        )],
        "steering lane"
    );
    assert!(queue_texts(&worker.core, Lane::FollowUp).is_empty());
}

/// The row's content is the rendered prompt; the details carry the identity the
/// collapsed card reads, and the marker still targets `agent_messages_clear`/`pause`.
#[tokio::test]
async fn deliver_message_carries_the_agent_message_custom_row() {
    let worker = created_worker().await;
    let response = worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": "the research is done",
                "sender": {
                    "activeSessionId": "source-session",
                    "sessionId": "source-file",
                    "sessionName": "research-lane",
                    "runtimeKind": "subagent",
                    // The child label derives from this parent edge,
                    // never from the runtime kind alone.
                    "parentActiveSessionId": "target-session",
                },
            }),
        )
        .await;
    assert!(response.success, "deliver failed: {response:?}");
    let data = response.data.expect("receipt data");
    let prompt = format!(
        "[agent-message from child:research-lane]\nSent: {}\n\nthe research is done",
        data["deliveredAt"]
            .as_str()
            .or(data["queuedAt"].as_str())
            .unwrap()
    );
    let (custom, message, agent_message, preview) = {
        let core = worker.core.lock().unwrap();
        let item = core.steering.front().expect("the delivery queued");
        (
            item.custom_message
                .clone()
                .expect("the agent_message row rides the delivery"),
            item.message.clone(),
            item.agent_message.clone(),
            item.preview.clone(),
        )
    };
    // The queue strip serves the TS labeled preview.
    assert_eq!(
        preview.as_deref(),
        Some("Agent message received: the research is done")
    );
    assert_eq!(custom["role"], "custom");
    assert_eq!(custom["customType"], "agent_message");
    assert_eq!(custom["content"], prompt);
    assert_eq!(custom["display"], true);
    assert_eq!(custom["details"]["id"], data["id"]);
    assert_eq!(custom["details"]["message"], "the research is done");
    assert_eq!(
        custom["details"]["from"]["activeSessionId"],
        "source-session"
    );
    assert_eq!(custom["details"]["fromRelationship"], "child");
    assert_eq!(
        custom["details"]["target"]["activeSessionId"],
        "target-session"
    );
    // The turn still runs on the rendered prompt, and the marker the
    // clear/pause arms read is untouched.
    assert_eq!(message, prompt);
    assert_eq!(agent_message.as_deref(), Some("the research is done"));
}

/// An explicit `follow_up` delivery queues behind current work instead of steering.
#[tokio::test]
async fn deliver_message_follow_up_lane_and_subagent_sender() {
    let worker = created_worker().await;
    let response = worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": "queue me",
                "sender": {
                    "activeSessionId": "source-session",
                    "sessionName": "source-agent",
                    "runtimeKind": "subagent",
                    // The child label derives from this parent edge,
                    // never from the runtime kind alone.
                    "parentActiveSessionId": "target-session",
                },
                "deliveryMode": "follow_up",
            }),
        )
        .await;
    assert!(response.success, "deliver failed: {response:?}");
    let data = response.data.expect("receipt data");
    assert_eq!(data["deliveryMode"], "follow_up");
    assert_eq!(
        queue_texts(&worker.core, Lane::FollowUp)
            .iter()
            .map(|text| crate::worker::without_sent_stamp(text))
            .collect::<Vec<_>>(),
        vec!["[agent-message from child:source-agent]\n\nqueue me"],
        "follow-up lane"
    );
    assert!(queue_texts(&worker.core, Lane::Steering).is_empty());
}

/// Upstream #1646: after an abort suspends queued input, a child's reply to
/// its idle parent is admitted (and resumes the session) instead of being
/// rejected with the suspension error, so the parent learns the child finished.
#[tokio::test]
async fn deliver_message_to_an_idle_session_after_abort_resumes_it() {
    let worker = created_worker().await;
    let aborted = worker.dispatch("abort", &json!({})).await;
    assert!(aborted.success, "abort failed: {aborted:?}");
    assert!(worker.core.lock().unwrap().queued_input_suspended);
    let response = worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": "child finished",
                "sender": {
                    "activeSessionId": "child-session",
                    "sessionName": "child",
                    "runtimeKind": "subagent",
                    "parentActiveSessionId": "target-session",
                },
            }),
        )
        .await;
    let status = response
        .data
        .as_ref()
        .and_then(|data| data["deliveryStatus"].as_str().map(str::to_string));
    assert_eq!(
        (
            response.success,
            response.error.clone(),
            status,
            worker.core.lock().unwrap().queued_input_suspended,
        ),
        (true, None, Some("delivered".to_string()), false),
        "{response:?}"
    );
}

/// A busy session reports `queued` with `queuedAt` (`queueIfBusy`).
#[tokio::test]
async fn deliver_message_while_busy_queues() {
    let worker = created_worker().await;
    worker.core.lock().unwrap().busy = true;
    let response = worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": "while busy",
                "sender": { "activeSessionId": "source-session" },
            }),
        )
        .await;
    assert!(response.success, "deliver failed: {response:?}");
    let data = response.data.expect("receipt data");
    assert_eq!(data["deliveryStatus"], "queued");
    assert!(data["queuedAt"].as_str().is_some(), "queuedAt: {data}");
    assert!(
        data.get("deliveredAt").is_none(),
        "deliveredAt while queued: {data}"
    );
}

/// Agent-message deliveries admit as background work: later user input jumps
/// them, FIFO behind earlier user input, on both lanes.
#[tokio::test]
async fn user_input_jumps_parked_agent_message_deliveries() {
    for (command, delivery_mode, lane) in [
        ("steer", "steer", "steering"),
        ("follow_up", "follow_up", "followUp"),
    ] {
        let worker = created_worker().await;
        worker.core.lock().unwrap().busy = true;
        for (text, user) in [
            ("first agent", false),
            ("second agent", false),
            ("first user", true),
            ("second user", true),
        ] {
            let response = if user {
                worker.dispatch(command, &json!({ "message": text })).await
            } else {
                worker
                    .dispatch(
                        "worker_deliver_message",
                        &json!({
                            "targetActiveSessionId": "target-session",
                            "message": text,
                            "sender": { "activeSessionId": "source-session" },
                            "deliveryMode": delivery_mode,
                        }),
                    )
                    .await
            };
            assert!(response.success, "{text}: {response:?}");
            if !user {
                assert_eq!(response.data.expect("receipt")["deliveryStatus"], "queued");
            }
        }
        let queue = worker.dispatch("get_queue", &json!({})).await;
        assert_eq!(
            queue.data.expect("queue data")[lane],
            json!([
                "first user",
                "second user",
                "Agent message received: first agent",
                "Agent message received: second agent"
            ]),
            "{lane}"
        );
    }
}

/// A full queue refuses the parent's delivery without consuming the child's Stop.
#[tokio::test]
async fn a_full_queue_does_not_release_a_stopped_child() {
    let worker = created_worker().await;
    {
        let mut core = worker.core.lock().unwrap();
        core.parent_active_session_id = Some("parent-live".to_string());
        core.stop.stopped_by_user = true;
        core.stop.held_by_parent = true;
        core.queued_input_suspended = true;
        for _ in 0..DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION {
            core.follow_up.push_back(QueuedItem {
                priority: QueuePriority::Human,
                preview: None,
                message: "occupied".to_string(),
                custom_message: None,
                agent_message: None,
                queue_key: None,
                admission_id: None,
                images: Vec::new(),
                done: None,
                queue_visible: true,
                policy: TurnPolicy::Injected,
                forced_batch: false,
                traceparent: None,
            });
        }
    }
    let response = worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": "over the limit",
                "sender": { "activeSessionId": "parent-live" },
            }),
        )
        .await;
    assert!(!response.success, "deliver should fail: {response:?}");
    assert_eq!(
        response.error.as_deref(),
        Some("Target session has too many pending messages: 20 unfinished, limit is 20")
    );
    let core = worker.core.lock().unwrap();
    assert_eq!(
        (
            core.stop.stopped_by_user,
            core.stop.held_by_parent,
            core.queued_input_suspended
        ),
        (true, true, true)
    );
}

/// TS `createAttachResult` key order: the slim response carries the messages
/// exactly once; the non-slim duplicate is byte-identical to the copy.
#[tokio::test]
async fn attach_response_wire_bytes_keep_the_ts_key_order() {
    let worker = created_worker().await;
    {
        let mut core = worker.core.lock().unwrap();
        let store = core.store.as_mut().expect("the created store");
        store.append_entry(
            "message",
            json!({ "message": { "role": "user", "content": "wire bytes" } }),
        );
        store.append_entry(
            "message",
            json!({ "message": { "role": "assistant", "content": "byte order" } }),
        );
    }
    for (capabilities, slim) in [(vec!["slim_attach"], true), (Vec::<&str>::new(), false)] {
        let response = worker
            .dispatch(
                "attach",
                &json!({
                    "clientId": "wire-client",
                    "capabilities": capabilities,
                }),
            )
            .await;
        assert!(response.success, "attach failed: {response:?}");
        let data = response.data.expect("attach carries data");
        let keys = data
            .as_object()
            .expect("attach data is an object")
            .keys()
            .cloned()
            .collect::<Vec<String>>();
        let expected = if slim {
            vec![
                "protocol".to_string(),
                "activeSessionId".to_string(),
                "snapshot".to_string(),
                "replay".to_string(),
                "lastEventSequence".to_string(),
                "lastEventCursor".to_string(),
                "client".to_string(),
            ]
        } else {
            vec![
                "protocol".to_string(),
                "activeSessionId".to_string(),
                "state".to_string(),
                "messages".to_string(),
                "snapshot".to_string(),
                "replay".to_string(),
                "lastEventSequence".to_string(),
                "lastEventCursor".to_string(),
                "client".to_string(),
            ]
        };
        assert_eq!(
            keys, expected,
            "the attach top-level keys keep the TS createAttachResult order"
        );
        let snapshot = data.get("snapshot").expect("the attach snapshot");
        let snapshot_keys = snapshot
            .as_object()
            .expect("the snapshot is an object")
            .keys()
            .cloned()
            .collect::<Vec<String>>();
        assert_eq!(
            snapshot_keys,
            vec![
                "activeSessionId".to_string(),
                "summary".to_string(),
                "state".to_string(),
                "messages".to_string(),
                "lastEventSequence".to_string(),
                "lastEventCursor".to_string(),
                "children".to_string(),
            ],
            "the snapshot keys keep the TS order"
        );
        let messages = snapshot.get("messages").expect("the snapshot messages");
        let content: Vec<String> = messages
            .as_array()
            .expect("messages are an array")
            .iter()
            .map(|row| {
                row.get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(
            content,
            vec!["wire bytes".to_string(), "byte order".to_string()],
            "the snapshot carries the store's transcript rows in order"
        );
        if slim {
            assert!(
                data.get("messages").is_none() && data.get("state").is_none(),
                "the slim attach duplicates no message tree at the top level"
            );
        } else {
            let top_messages = data.get("messages").expect("the top-level messages");
            assert_eq!(
                serde_json::to_string(top_messages).unwrap(),
                serde_json::to_string(messages).unwrap(),
                "the duplicated message trees serialize to identical bytes"
            );
            assert_eq!(
                data.get("state"),
                snapshot.get("summary"),
                "the top-level state is the summary the snapshot carries"
            );
        }
    }
}

/// `clear_queue` bounces each dropped agent-message row to its sender over
/// the supervisor `send_message` route; the cleared user prompt sends
/// nothing (unix: the link endpoint is an `AF_UNIX` socket).
#[cfg(unix)]
#[tokio::test]
async fn clear_queue_bounces_dropped_agent_messages_to_their_senders() {
    assert_clear_queue_bounces(/*restore_queue*/ false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn clear_queue_bounces_recovered_agent_messages_to_their_senders() {
    assert_clear_queue_bounces(/*restore_queue*/ true).await;
}

#[cfg(unix)]
async fn assert_clear_queue_bounces(restore_queue: bool) {
    let dir =
        std::path::Path::new("/tmp").join(format!("pa-worker-am-bounce-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("supervisor.sock");
    let (sends, _server) = crate::worker::tests::fake_supervisor(&socket);
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: socket,
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "target-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": ["ack"] })),
    };
    let worker = Arc::new(Worker::new(config, None));
    // Production opens the recovery sink in serve(); direct-dispatch fixtures
    // must install it before admission so checkpoints persist synchronously.
    *worker.recovery.lock().unwrap() =
        Some(WorkerRecoveryJournal::open(&worker.config.recovery_journal_path).unwrap());
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "target" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    // Busy parks both rows in their lanes.
    worker.core.lock().unwrap().busy = true;
    let delivered = worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": "please review the plan",
                "sender": {
                    "activeSessionId": "source-session",
                    "sessionName": "source-agent",
                },
            }),
        )
        .await;
    assert!(delivered.success, "deliver failed: {delivered:?}");
    let queued = worker
        .dispatch("follow_up", &json!({ "message": "plain queued prompt" }))
        .await;
    assert!(queued.success, "follow_up failed: {queued:?}");
    if restore_queue {
        // Reopen the persisted journal as a respawn would: the marker must
        // survive alongside the custom row for clear/pause/status handling.
        // A respawn acquires ownership after the old worker releases it.
        // Dropping the sink releases the journal lock; the durable admissions
        // above have already completed their synchronous checkpoint writes.
        drop(worker.recovery.lock().unwrap().take());
        let journal = WorkerRecoveryJournal::open(&worker.config.recovery_journal_path).unwrap();
        let (steering, follow_up, _) = restore_queue_snapshot(&journal, "target-session");
        assert_eq!(steering.len(), 1, "agent row checkpoint must be durable");
        assert_eq!(follow_up.len(), 1, "prompt checkpoint must be durable");
        // The replacement worker owns the reopened sink for clear's checkpoint.
        *worker.recovery.lock().unwrap() = Some(journal);
        let mut core = worker.core.lock().unwrap();
        core.steering = steering;
        core.follow_up = follow_up;
        assert_eq!(
            core.steering[0].agent_message.as_deref(),
            Some("please review the plan")
        );
    }
    let cleared = worker.dispatch("clear_queue", &json!({})).await;
    assert!(cleared.success, "clear_queue failed: {cleared:?}");
    let data = cleared.data.expect("the clear data");
    let steering: Vec<String> = data["steering"]
        .as_array()
        .expect("the steering texts")
        .iter()
        .map(|text| crate::worker::without_sent_stamp(text.as_str().unwrap_or_default()))
        .collect();
    assert_eq!(
        steering,
        ["[agent-message from source-agent]\n\nplease review the plan"],
        "the response shape is unchanged: {data}"
    );
    assert_eq!(
        data["followUp"],
        json!(["plain queued prompt"]),
        "the response shape is unchanged: {data}"
    );
    // Exactly one bounce leaves for the agent row's sender; the cleared
    // user prompt sends nothing.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let sends = loop {
        let recorded: Vec<Value> = sends
            .lock()
            .unwrap()
            .iter()
            .filter(|command| command["type"] == "send_message")
            .cloned()
            .collect();
        if !recorded.is_empty() {
            break recorded;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the bounce never reached the supervisor link"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    assert_eq!(
        sends.len(),
        1,
        "one bounce per agent row, none for the prompt: {sends:?}"
    );
    let command = &sends[0];
    assert_eq!(command["type"], "send_message");
    assert_eq!(command["targetActiveSessionId"], "source-session");
    assert_eq!(command["fromActiveSessionId"], "target-session");
    assert_eq!(command["agentOrigin"], true);
    assert_eq!(
        command["message"],
        "Your agent message was cleared from target's queue before delivery: please review the plan",
        "the bounce names the receiver and quotes the dropped body: {command}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
