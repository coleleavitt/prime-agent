//! The hidden context rows a turn sends reach the worker's durable file in
//! request order, so a resumed worker rebuilds the conversation the model
//! saw (2026-11-22: a subagent's requests carried 163 messages where its
//! file rebuilt 109; the session context, reminders and feature context
//! were never journaled).
use super::*;
use crate::engine::SessionEngine as _;

/// What the model reads of each message, in order: a user turn, an
/// assistant turn, a tool result, or one of the hidden context rows by type
/// (timestamps and usage left out: the durable rows keep their own clocks).
/// Other custom rows (the worker's own bookkeeping rows) are not this
/// change's concern and are left out of both sides.
fn model_view(messages: &[pa_agent::types::AgentMessage]) -> Vec<(String, Value)> {
    messages
        .iter()
        .filter(|message| match message {
            pa_agent::types::AgentMessage::Custom(row) => row.payload["customType"]
                .as_str()
                .is_some_and(pa_core::session_engine::context_rows::is_journaled_hidden_row_type),
            pa_agent::types::AgentMessage::Standard(_) => true,
        })
        .map(|message| match message {
            pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::User(user)) => (
                "user".to_string(),
                serde_json::to_value(user).unwrap()["content"].clone(),
            ),
            pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::Assistant(
                assistant,
            )) => (
                "assistant".to_string(),
                serde_json::to_value(assistant).unwrap()["content"].clone(),
            ),
            pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::ToolResult(
                result,
            )) => (
                "toolResult".to_string(),
                serde_json::to_value(result).unwrap()["content"].clone(),
            ),
            pa_agent::types::AgentMessage::Custom(row) => (
                row.payload["customType"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                row.payload["content"].clone(),
            ),
        })
        .collect()
}

fn engine_over(
    dir: &std::path::Path,
    path: &std::path::Path,
) -> std::sync::Arc<AgentSessionEngine> {
    let engine = AgentSessionEngine::new(AgentEngineConfig {
        cwd: dir.to_path_buf(),
        agent_dir: dir.join("agent"),
        provider: None,
        model: None,
        api_key: None,
        thinking: None,
        session_dir: None,
        session_file: Some(path.to_path_buf()),
        faux_script: Some(r#"{"responses":[{"text":"first"},{"text":"second"}]}"#.to_string()),
        supervisor_link: None,
        telemetry_disabled: Some(true),
        cron_store: None,
        queued_steering_probe: None,
        steering_fold: None,
    })
    .unwrap();
    let engine = std::sync::Arc::new(engine);
    engine.register_arc();
    engine
}

fn live_messages(engine: &AgentSessionEngine) -> Vec<pa_agent::types::AgentMessage> {
    let core = engine.session.blocking_lock().clone().expect("core built");
    engine
        .runtime
        .block_on(async { core.session.agent().state().await.messages })
}

/// Two turns on a built session, journaled the way the worker journals
/// the engine's events; a fresh engine over the same file then rebuilds
/// exactly the live conversation, hidden rows included and in order, and
/// finds the journaled session context.
#[test]
fn a_resumed_worker_rebuilds_the_hidden_rows_the_requests_carried() {
    let _faux = FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("AGENTS.md"), "PROJECT RULES").unwrap();
    let path = dir.path().join("session.jsonl");
    let mut store =
        crate::session_store::SessionFile::create(dir.path().to_str().unwrap(), None, 0);
    store.set_path(path.clone());
    store
        .rewrite()
        .expect("initialize the worker-owned transcript");

    let engine = engine_over(dir.path(), &path);
    // Built before the first prompt (as a read seam builds it), so every
    // turn stages its rows ahead of its accepted row.
    let model = engine.resolve_model().expect("faux model");
    engine.ensure_core_session(&model).expect("session builds");
    for (index, text) in ["one", "two"].into_iter().enumerate() {
        engine.set_prompt_context_boundary(store.leaf_id().map(str::to_string));
        let mut order: Vec<String> = Vec::new();
        let mut done = None;
        engine.run_prompt(
            index,
            PromptRequest {
                origin: None,
                batch: Vec::new(),
                images: Vec::new(),
                message: text.to_string(),
                source: "user".to_string(),
                agent_message_id: None,
                custom_message: None,
            },
            &|| false,
            &mut |event| {
                match &event {
                    EngineEvent::UserMessage(message)
                    | EngineEvent::AssistantMessage(message)
                    | EngineEvent::ToolResultMessage(message) => {
                        order.push(message["role"].as_str().unwrap_or_default().to_string());
                        store
                            .persist_entry("message", json!({ "message": message }))
                            .unwrap();
                    }
                    EngineEvent::CustomMessage(message) => {
                        order.push(
                            message["customType"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string(),
                        );
                        assert_eq!(message["display"], false, "a hidden row: {message}");
                        store
                            .persist_entry(
                                "custom_message",
                                json!({
                                    "customType": message["customType"],
                                    "content": message["content"],
                                    "display": message["display"],
                                    "details": message["details"],
                                }),
                            )
                            .unwrap();
                    }
                    EngineEvent::Done(result) => done = Some(result.clone()),
                    _ => {}
                }
                true
            },
        );
        engine.on_turn_done();
        assert_eq!(done, Some(Ok(())));
        if index == 0 {
            assert_eq!(
                order.first().map(String::as_str),
                Some(pa_core::session_engine::context_rows::SESSION_CONTEXT_CUSTOM_TYPE),
                "the session context is journaled ahead of the accepted row: {order:?}"
            );
        }
    }
    let live = live_messages(&engine);

    let resumed = engine_over(dir.path(), &path);
    let model = resumed.resolve_model().expect("faux model");
    resumed
        .ensure_core_session(&model)
        .expect("the resumed session builds");
    let rebuilt = live_messages(&resumed);

    assert_eq!(model_view(&rebuilt), model_view(&live));
    let announced = pa_core::session_engine::context_rows::announced(&rebuilt);
    assert!(
        announced.full,
        "the resumed session finds the journaled session context"
    );
}
