use super::*;

#[test]
fn pending_message_queue_all_mode_flattens() {
    let mut queue = PendingMessageQueue::new(QueueMode::All);
    queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("a")), false);
    queue.enqueue(
        AgentMessageBatch::Batch(vec![AgentMessage::user("b"), AgentMessage::user("c")]),
        false,
    );
    let drained = queue.drain();
    assert_eq!(drained.len(), 3);
    assert!(!queue.has_items());
}

#[test]
fn pending_message_queue_one_at_a_time_keeps_batches() {
    let mut queue = PendingMessageQueue::new(QueueMode::OneAtATime);
    queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("a")), false);
    queue.enqueue(
        AgentMessageBatch::Batch(vec![AgentMessage::user("b"), AgentMessage::user("c")]),
        false,
    );
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    assert!(queue.has_items());
    assert_eq!(queue.drain().len(), 2);
}

#[test]
fn remove_where_drops_matching_batches() {
    let mut queue = PendingMessageQueue::new(QueueMode::OneAtATime);
    queue.enqueue(
        AgentMessageBatch::Single(AgentMessage::user("drop-me")),
        false,
    );
    queue.enqueue(
        AgentMessageBatch::Single(AgentMessage::user("keep-me")),
        false,
    );
    let removed = queue.remove_where(&|m| matches!(m, AgentMessage::Standard(crate::types::Message::User(u)) if matches!(&u.content, crate::types::UserContent::Text(t) if t.contains("drop"))));
    assert_eq!(removed.len(), 1);
    assert!(queue.has_items());
}

#[tokio::test]
async fn awaited_listeners_can_read_and_restore_state_before_the_next_listener() {
    let agent = Agent::new(AgentOptions::default());
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let callback_agent = agent.clone();
    let callback_entered = entered.clone();
    let first = agent
        .subscribe(move |_event, _signal| {
            let agent = callback_agent.clone();
            let entered = callback_entered.clone();
            Box::pin(async move {
                entered.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut model = agent.state().await.model;
                model.id = "restored-primary".to_string();
                agent.set_model(model).await;
                Ok(())
            })
        })
        .await;
    let callback_agent = agent.clone();
    let second = agent
        .subscribe(move |_event, _signal| {
            let agent = callback_agent.clone();
            Box::pin(async move {
                assert_eq!(agent.state().await.model.id, "restored-primary");
                Ok(())
            })
        })
        .await;
    let inner = agent.inner.clone();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        agent
            .inner
            .run_with_lifecycle(move |_signal, _override| async move {
                inner.process_events(AgentEvent::AgentStart).await
            }),
    )
    .await;
    assert!(entered.load(std::sync::atomic::Ordering::SeqCst));
    result
        .expect("awaited listener deadlocked on agent state")
        .unwrap();
    first.unsubscribe().await;
    second.unsubscribe().await;
}

#[tokio::test]
async fn model_override_serves_the_run_and_keeps_the_session_model() {
    use std::sync::Mutex as StdMutex;

    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
            max_tokens_explicit: false,
        }
    }

    let stream_requested = std::sync::Arc::new(StdMutex::new(Vec::<(
        String,
        crate::types::ThinkingLevel,
    )>::new()));
    let stream_fn: crate::stream::StreamFn = {
        let stream_requested = std::sync::Arc::clone(&stream_requested);
        std::sync::Arc::new(
            move |requested: Model,
                  _context: crate::stream::LlmContext,
                  options: crate::stream::StreamRequestOptions| {
                stream_requested
                    .lock()
                    .unwrap()
                    .push((requested.id.clone(), options.reasoning));
                let message = crate::types::AssistantMessage {
                    content: vec![crate::types::AssistantContent::Text(
                        crate::types::TextContent {
                            text: "ok".to_string(),
                            text_signature: None,
                        },
                    )],
                    api: requested.api,
                    provider: requested.provider,
                    model: requested.id,
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: Usage::zero(),
                    stop_reason: crate::types::StopReason::Stop,
                    error_message: None,
                    stop_reason_raw: None,
                    timestamp: 0,
                    discarded_usage: None,
                };
                Box::pin(async move {
                    let (handle, consumer) = crate::stream::event_stream();
                    handle.push(crate::stream::AssistantMessageEvent::Done {
                        reason: crate::types::StopReason::Stop,
                        message: message.clone(),
                    });
                    handle.end(Some(message));
                    Ok(Box::new(consumer) as Box<dyn crate::stream::ModelStream>)
                })
            },
        )
    };

    let agent = Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("session-model")),
            thinking_level: Some(crate::types::ThinkingLevel::Off),
            system_prompt: Some("s".to_string()),
            ..Default::default()
        },
        stream_fn: Some(stream_fn),
        ..Default::default()
    });

    agent.set_model_override(Some(AgentModelOverride {
        model: model("image-model"),
        thinking_level: crate::types::ThinkingLevel::High,
    }));
    agent
        .prompt(AgentPromptInput::text("hi"))
        .await
        .expect("run");
    agent.wait_for_idle().await;

    let calls = stream_requested.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![("image-model".to_string(), crate::types::ThinkingLevel::High)]
    );
    let state = agent.state().await;
    assert_eq!(state.model.id, "session-model");

    agent.set_model_override(None);
    agent
        .prompt(AgentPromptInput::text("again"))
        .await
        .expect("run");
    agent.wait_for_idle().await;
    let calls = stream_requested.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].0, "session-model");
    assert_eq!(calls[1].1, crate::types::ThinkingLevel::Off);
}

#[tokio::test]
async fn failed_run_tags_the_override_model() {
    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
            max_tokens_explicit: false,
        }
    }

    let stream_fn: crate::stream::StreamFn = std::sync::Arc::new(
        |_requested: Model,
         _context: crate::stream::LlmContext,
         _options: crate::stream::StreamRequestOptions| {
            Box::pin(async { Err(anyhow::anyhow!("provider exploded")) })
        },
    );
    let agent = Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("session-model")),
            thinking_level: Some(crate::types::ThinkingLevel::Off),
            system_prompt: Some("s".to_string()),
            ..Default::default()
        },
        stream_fn: Some(stream_fn),
        ..Default::default()
    });
    agent.set_model_override(Some(AgentModelOverride {
        model: model("image-model"),
        thinking_level: crate::types::ThinkingLevel::Off,
    }));
    let result = agent.prompt(AgentPromptInput::text("hi")).await;
    assert!(result.is_err(), "the failing provider errors the run");
    let state = agent.state().await;
    let failure = state
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            crate::types::AgentMessage::Standard(crate::types::Message::Assistant(a)) => {
                Some(a.clone())
            }
            _ => None,
        })
        .expect("the failure assistant row");
    assert_eq!(failure.model, "image-model");
    assert_eq!(failure.stop_reason, crate::types::StopReason::Error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_switch_updates_the_model_and_level_atomically() {
    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
            max_tokens_explicit: false,
        }
    }

    // The initial pair matches the writer's first target pair, so a
    // reader that samples before the writer's first update observes
    // a consistent state, not the boot default.
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("model-a")),
            thinking_level: Some(crate::types::ThinkingLevel::High),
            ..Default::default()
        },
        ..Default::default()
    }));
    let writer = Arc::clone(&agent);
    let switcher = tokio::spawn(async move {
        for _ in 0..2_000 {
            writer
                .set_model_and_thinking_level(model("model-a"), crate::types::ThinkingLevel::High)
                .await;
            writer
                .set_model_and_thinking_level(model("model-b"), crate::types::ThinkingLevel::Off)
                .await;
        }
    });
    let reader = Arc::clone(&agent);
    let observed = tokio::spawn(async move {
        let mut mixed = 0u64;
        let mut samples = 0u64;
        while samples < 20_000 {
            let state = reader.state().await;
            let mixed_state = (state.model.id == "model-a"
                && state.thinking_level != crate::types::ThinkingLevel::High)
                || (state.model.id == "model-b"
                    && state.thinking_level != crate::types::ThinkingLevel::Off);
            mixed += u64::from(mixed_state);
            samples += 1;
        }
        mixed
    });
    switcher.await.unwrap();
    let mixed = observed.await.unwrap();
    assert_eq!(
        mixed, 0,
        "every snapshot carries a consistent (model, level) pair"
    );
}

// The legacy queued-drain path (continue()'s `runQueuedMessages`): the
// drain and the run-slot claim are ONE critical section, so a drain
// against an active run refuses with the typed `Busy` error and never
// drops the queued batch (the design-cited drain-then-lose race).
#[tokio::test]
async fn run_queued_messages_busy_refusal_never_drains_the_queue() {
    use crate::scripted::ScriptedProvider;

    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
            max_tokens_explicit: false,
        }
    }

    let provider = Arc::new(ScriptedProvider::new(model("session-model")));
    provider.push_stalled_turn("partial");
    provider.push_text_turn("ok");
    let agent = Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("session-model")),
            thinking_level: Some(crate::types::ThinkingLevel::Off),
            system_prompt: Some("s".to_string()),
            ..Default::default()
        },
        stream_fn: Some(provider.stream_fn()),
        ..Default::default()
    });

    // Synchronize on the run's first assistant message: the initial
    // steering poll has passed, so a batch steered from here waits for
    // a boundary poll that the stalled turn never reaches.
    let (assistant_started_tx, assistant_started_rx) = {
        let (tx, rx) = tokio::sync::watch::channel(false);
        (Arc::new(tx), rx)
    };
    let subscription = agent
        .subscribe(move |event, _| {
            let assistant_started_tx = Arc::clone(&assistant_started_tx);
            Box::pin(async move {
                if let crate::types::AgentEvent::MessageStart { message } = &event
                    && message.role() == "assistant"
                {
                    assistant_started_tx.send_replace(true);
                }
                Ok(())
            })
        })
        .await;

    let prompt_agent = agent.clone();
    let prompt_task = tokio::spawn(async move {
        prompt_agent
            .prompt(AgentPromptInput::text("go"))
            .await
            .expect("run");
    });
    let mut assistant_started = assistant_started_rx;
    while !*assistant_started.borrow_and_update() {
        assistant_started
            .changed()
            .await
            .expect("the stalled turn starts");
    }

    agent.steer(AgentMessage::user("queued"));
    let error = agent
        .inner
        .run_queued_messages()
        .await
        .expect_err("busy refusal");
    let continue_error = error
        .downcast_ref::<AgentContinueError>()
        .expect("typed continue error");
    assert_eq!(continue_error.code, AgentContinueErrorCode::Busy);
    assert!(
        agent.has_queued_messages(),
        "the busy refusal did not drain the queue"
    );

    agent.abort();
    prompt_task.await.expect("prompt task alive");
    agent.wait_for_idle().await;

    // After the aborted run settles, the preserved batch still
    // delivers through the ordinary continue path.
    agent.continue_run().await.expect("queued continuation");
    let state = agent.state().await;
    let queued_delivered = state.messages.iter().any(|message| {
        matches!(
            message,
            crate::types::AgentMessage::Standard(crate::types::Message::User(user))
                if matches!(&user.content, crate::types::UserContent::Text(text) if text == "queued")
        )
    });
    assert!(
        queued_delivered,
        "the preserved batch reached the continuation turn"
    );
    assert_eq!(
        state
            .messages
            .last()
            .map(|message| message.role().to_string()),
        Some("assistant".to_string())
    );
    assert!(!agent.has_queued_messages());
    subscription.unsubscribe().await;
}

#[test]
fn a_parked_drain_takes_only_host_batches() {
    let mut queue = PendingMessageQueue::new(QueueMode::OneAtATime);
    queue.enqueue(
        AgentMessageBatch::Single(AgentMessage::user("user steer")),
        false,
    );
    queue.enqueue(
        AgentMessageBatch::Single(AgentMessage::user("host notice")),
        true,
    );
    assert!(queue.has_user_items() && queue.has_host_items());
    let drained = queue.drain_where(true);
    assert_eq!(drained.len(), 1);
    assert!(!queue.has_host_items(), "the host batch left");
    assert!(queue.has_user_items(), "the parked user batch stays");
    assert!(
        queue.drain_where(true).is_empty(),
        "nothing host-owned is left"
    );
    assert_eq!(
        queue.drain().len(),
        1,
        "an unparked drain takes the user batch"
    );
}
