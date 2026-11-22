//! The hidden rows a turn sends (the session context, reminders, the
//! features' context, the deferred harness digest, plan mode's and
//! ultracode's rows) reach the worker's durable file in request order, so a
//! resumed worker rebuilds the conversation the model saw (2026-11-22: a
//! subagent's requests carried 163 messages where its file rebuilt 109).
//! A turn's input rows lead its request and the worker journals them when it
//! accepts the turn; the hidden rows follow them and are journaled as the
//! loop settles them, on a built or a lazily built session, after a prompt
//! or an injected row alike.
use super::*;
use crate::engine::SessionEngine as _;

/// The injected row the injected-turn test delivers: a child's terminal
/// notice, which the worker journals itself when it accepts the turn.
const NOTICE_CUSTOM_TYPE: &str =
    pa_core::session_engine::rlm_notices::RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE;

/// What the model reads of each message, in order: a user turn, an
/// assistant turn, a tool result, a hidden row or the injected notice by
/// type (timestamps and usage left out: the durable rows keep their own
/// clocks). Other custom rows (the worker's own bookkeeping rows) are not
/// this change's concern and are left out of both sides.
fn model_view(messages: &[pa_agent::types::AgentMessage]) -> Vec<(String, Value)> {
    messages
        .iter()
        .filter(|message| match message {
            pa_agent::types::AgentMessage::Custom(row) => {
                row.payload["customType"].as_str().is_some_and(|kind| {
                    kind == NOTICE_CUSTOM_TYPE
                        || pa_core::session_engine::context_rows::is_journaled_hidden_row_type(kind)
                })
            }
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

/// The worker-owned transcript at `dir/session.jsonl`, initialized.
fn worker_store(dir: &std::path::Path) -> crate::session_store::SessionFile {
    let mut store = crate::session_store::SessionFile::create(dir.to_str().unwrap(), None, 0);
    store.set_path(dir.join("session.jsonl"));
    store
        .rewrite()
        .expect("initialize the worker-owned transcript");
    store
}

fn prompt_request(text: &str, custom_message: Option<Value>) -> PromptRequest {
    PromptRequest {
        origin: None,
        batch: Vec::new(),
        images: Vec::new(),
        message: text.to_string(),
        source: "user".to_string(),
        agent_message_id: None,
        custom_message,
    }
}

/// Run one turn the way the worker does (the prompt-context boundary at the
/// file's leaf, every settled row journaled as the engine emits it) and
/// return the journaled rows' kinds in file order.
fn journaled_turn(
    engine: &AgentSessionEngine,
    store: &mut crate::session_store::SessionFile,
    index: usize,
    request: PromptRequest,
) -> Vec<String> {
    engine.set_prompt_context_boundary(store.leaf_id().map(str::to_string));
    let mut order: Vec<String> = Vec::new();
    let mut done = None;
    engine.run_prompt(index, request, &|| false, &mut |event| {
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
    });
    engine.on_turn_done();
    assert_eq!(done, Some(Ok(())), "the turn settles: {order:?}");
    order
}

fn live_messages(engine: &AgentSessionEngine) -> Vec<pa_agent::types::AgentMessage> {
    let core = engine.session.blocking_lock().clone().expect("core built");
    engine
        .runtime
        .block_on(async { core.session.agent().state().await.messages })
}

/// The conversation a fresh worker's engine rebuilds from the file.
fn resumed_messages(dir: &std::path::Path) -> Vec<pa_agent::types::AgentMessage> {
    let resumed = engine_over(dir, &dir.join("session.jsonl"));
    let model = resumed.resolve_model().expect("faux model");
    resumed
        .ensure_core_session(&model)
        .expect("the resumed session builds");
    live_messages(&resumed)
}

/// A worker's first turn on a session it has not built yet: the accepted
/// row renders before the lazy build, and the turn's hidden rows (the
/// session context, the deferred harness digest) follow it in the request
/// and in the file alike, so a fresh engine over the file rebuilds the
/// conversation the request carried and finds the journaled session context.
#[test]
fn a_lazily_built_first_turn_journals_its_hidden_rows_in_request_order() {
    let _faux = FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::TempDir::new().unwrap();
    let mut store = worker_store(dir.path());
    let engine = engine_over(dir.path(), &dir.path().join("session.jsonl"));

    let order = journaled_turn(&engine, &mut store, 0, prompt_request("one", None));
    assert_eq!(
        order,
        [
            "user",
            pa_core::session_engine::context_rows::SESSION_CONTEXT_CUSTOM_TYPE,
            pa_core::session_engine::headless::HARNESS_DIGEST_CUSTOM_TYPE,
            "assistant",
        ]
    );
    let live = live_messages(&engine);

    let rebuilt = resumed_messages(dir.path());
    assert_eq!(model_view(&rebuilt), model_view(&live));
    assert!(
        pa_core::session_engine::context_rows::announced(&rebuilt).full,
        "the resumed session finds the journaled session context"
    );
}

/// Two turns on a built session, a prompt that opts into ultracode by its
/// keyword and an injected notice: each turn's input row leads and its
/// hidden rows follow, and a fresh engine over the file rebuilds exactly the
/// live conversation.
#[test]
fn a_resumed_worker_rebuilds_the_rows_a_prompt_and_an_injected_turn_carried() {
    let _faux = FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::TempDir::new().unwrap();
    let mut store = worker_store(dir.path());
    let engine = engine_over(dir.path(), &dir.path().join("session.jsonl"));
    // Built before the first prompt, as a read seam builds it.
    let model = engine.resolve_model().expect("faux model");
    engine.ensure_core_session(&model).expect("session builds");

    let prompt = journaled_turn(
        &engine,
        &mut store,
        0,
        prompt_request("ultracode: audit the parser", None),
    );
    assert_eq!(
        prompt.first().map(String::as_str),
        Some("user"),
        "{prompt:?}"
    );
    assert!(
        prompt
            .iter()
            .any(|kind| kind == pa_core::session_engine::ultracode::ULTRACODE_KEYWORD_CUSTOM_TYPE),
        "the keyword's reminder is journaled: {prompt:?}"
    );
    let notice_text = "[child-exited: no-reply child:lane]";
    let notice = json!({
        "role": "custom",
        "customType": NOTICE_CUSTOM_TYPE,
        "content": notice_text,
        "display": true,
        "details": { "kind": "completed_without_reply", "childId": "sub-1", "sessionName": "lane" },
    });
    let injected = journaled_turn(
        &engine,
        &mut store,
        1,
        prompt_request(notice_text, Some(notice)),
    );
    assert_eq!(
        injected.first().map(String::as_str),
        Some(NOTICE_CUSTOM_TYPE),
        "{injected:?}"
    );
    let live = live_messages(&engine);

    assert_eq!(model_view(&resumed_messages(dir.path())), model_view(&live));
}
