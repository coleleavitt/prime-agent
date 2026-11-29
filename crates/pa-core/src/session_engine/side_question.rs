//! Side questions: a side thread cloned from the main conversation that answers without
//! interrupting the main work. Each run clones the live main conversation into a fresh loop
//! (KV-cacheable prefix preserved); earlier side turns replay after the clone, tools are
//! blocked (`before_tool_call`), a turn cap is the backstop; results never enter history.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use pa_agent::abort::{AbortSignal, race_with_abort};
use pa_agent::agent::{Agent, AgentInitialState, AgentOptions};
use pa_agent::agent_loop::{BeforeToolCallFn, ShouldStopAfterTurnFn};
use pa_agent::types::{
    AssistantContent,
    AssistantMessage,
    Message,
    StopReason,
    TextContent,
    UserContent,
    UserMessage,
    UserPart,
};

use super::model_usage::ModelUsage;
use super::provider_retry::{
    ProviderRetryDelay,
    ProviderRetryPolicy,
    is_agent_lifecycle_failure,
    is_permanent_provider_failure_kind,
    provider_retry_delay,
    provider_stream_failure_kind,
    provider_stream_failure_retry_after_ms,
    provider_stream_failure_status,
};

/// Sink receiving partial side-question answers while the run streams.
/// Returning `false` requests the run to abort.
pub type SideQuestionSink = Arc<dyn Fn(&str) -> bool + Send + Sync>;

const SIDE_QUESTION_INSTRUCTION: &str = "The user asked this via `/btw` — a temporary side thread cloned from the main conversation to answer a question without interrupting the main work. Tools (including `python_repl`) are deactivated in this side thread and return an error if called; answer using only the conversation context above. The user may send follow-up side questions. Nothing here is added to the main session, so don't start or plan main-session work from this thread.";

const SIDE_QUESTION_TOOL_BLOCKED: &str =
    "Tools are deactivated in this side thread. Answer from the conversation context.";

/// Backstop for a model that keeps calling deactivated tools instead of answering.
const SIDE_QUESTION_MAX_TURNS: u32 = 3;

/// Prompt sent to the side loop: the question wrapped in a side-question tag,
/// with the side-thread instruction prepended on the first turn.
#[must_use]
pub fn side_question_prompt(question: &str, is_first_turn: bool) -> String {
    let body = if is_first_turn {
        format!("{SIDE_QUESTION_INSTRUCTION}\n\n{question}")
    } else {
        question.to_string()
    };
    format!("<side_question>\n{body}\n</side_question>")
}

/// One completed side-question exchange, replayed into a follow-up run.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SideQuestionTurn {
    pub question: String,
    pub answer: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideQuestionStatus {
    Complete,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SideQuestionResult {
    pub status: SideQuestionStatus,
    pub answer: String,
    pub error_message: Option<String>,
    /// The run's model calls summed (every turn and retry, whatever the outcome).
    pub usage: Option<ModelUsage>,
}

impl SideQuestionResult {
    fn cancelled(answer: String) -> Self {
        SideQuestionResult {
            status: SideQuestionStatus::Cancelled,
            answer,
            error_message: None,
            usage: None,
        }
    }

    fn failed(answer: String, error_message: String) -> Self {
        SideQuestionResult {
            status: SideQuestionStatus::Error,
            answer,
            error_message: Some(error_message),
            usage: None,
        }
    }
}

/// Text of an assistant message (text blocks joined).
fn assistant_text(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect()
}

/// Run one side question against a clone of the parent conversation.
///
/// The side calls run on `stream_fn` (TS `unwrapSemanticEdgeStreamFn`: the
/// parent's pre-semantic fn, so a side call carries no request id and its
/// ledger stays untouched). The run streams partial answers to `sink`
/// (returning `false` aborts the run), honors `signal` for external
/// aborts, and retries provider failures per `retry_policy`. It never
/// mutates the parent agent or its history.
///
/// # Panics
///
/// Panics if the usage tally mutex is poisoned.
pub async fn run_side_question(
    parent: &Arc<Agent>,
    stream_fn: pa_agent::stream::StreamFn,
    question: &str,
    previous_turns: &[SideQuestionTurn],
    retry_policy: &ProviderRetryPolicy,
    signal: &AbortSignal,
    sink: &SideQuestionSink,
) -> SideQuestionResult {
    let parent_state = parent.state().await;
    if parent_state.model == pa_agent::types::Model::unknown() {
        return SideQuestionResult::failed(
            String::new(),
            "Select a model before asking a side question".to_string(),
        );
    }

    // Each turn re-clones the live main conversation, so follow-ups always see
    // the newest main-thread context; earlier side turns replay after it.
    let mut messages = parent_state.messages.clone();
    for (index, turn) in previous_turns.iter().enumerate() {
        messages.push(pa_agent::types::AgentMessage::Standard(Message::User(
            UserMessage {
                content: UserContent::Parts(vec![UserPart::Text(TextContent {
                    text: side_question_prompt(&turn.question, index == 0),
                    text_signature: None,
                })]),
                timestamp: pa_agent::now_ms(),
            },
        )));
        messages.push(pa_agent::types::AgentMessage::Standard(Message::Assistant(
            AssistantMessage {
                content: vec![AssistantContent::Text(TextContent {
                    text: turn.answer.clone(),
                    text_signature: None,
                })],
                api: parent_state.model.api.clone(),
                provider: parent_state.model.provider.clone(),
                model: parent_state.model.id.clone(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_agent::types::Usage::zero(),
                stop_reason: StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: pa_agent::now_ms(),
                discarded_usage: None,
            },
        )));
    }
    // A turn-capped run can end on tool results, so its outcome lives in the
    // assistant turns it appended rather than in its last message.
    let cloned_message_count = messages.len();

    let turn_count = Arc::new(AtomicU32::new(0));
    let should_stop_after_turn: ShouldStopAfterTurnFn = {
        let turn_count = Arc::clone(&turn_count);
        Arc::new(move |context| {
            let turn_count = Arc::clone(&turn_count);
            Box::pin(async move {
                let count = turn_count.fetch_add(1, Ordering::SeqCst) + 1;
                let no_tool_call = !context
                    .message
                    .content
                    .iter()
                    .any(|block| matches!(block, AssistantContent::ToolCall(_)));
                Ok(count >= SIDE_QUESTION_MAX_TURNS || no_tool_call)
            })
        })
    };
    let before_tool_call: BeforeToolCallFn = Arc::new(|_context, _signal| {
        Box::pin(async move {
            Ok(Some(pa_agent::types::BeforeToolCallResult {
                block: true,
                reason: Some(SIDE_QUESTION_TOOL_BLOCKED.to_string()),
                args: None,
            }))
        })
    });
    let side_agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            system_prompt: Some(parent_state.system_prompt.clone()),
            model: Some(parent_state.model.clone()),
            thinking_level: Some(parent_state.thinking_level),
            tools: Some(parent_state.tools.clone()),
            messages: Some(messages),
        },
        stream_fn: Some(stream_fn),
        before_tool_call: Some(before_tool_call),
        should_stop_after_turn: Some(should_stop_after_turn),
        // TS `side-question.ts`: the side call keeps the parent's identity so it reads the main
        // conversation's prompt cache, and rides SSE so it never takes the session's Codex
        // socket or its continuation.
        session_id: parent.session_id().map(str::to_string),
        transport: Some(pa_agent::types::Transport::Sse),
        ..Default::default()
    }));

    // Streaming events carry one partial turn at a time, so they only fill in
    // text as it arrives; the answer of the whole run is derived at the end.
    let (update_tx, update_rx) = std::sync::mpsc::channel::<String>();
    let update_tx = Arc::new(update_tx);
    let billed = Arc::new(std::sync::Mutex::new(pa_types::ai::Usage::default()));
    let billed_sink = Arc::clone(&billed);
    let subscription = side_agent
        .subscribe(move |event, _signal| {
            let update_tx = Arc::clone(&update_tx);
            let billed = Arc::clone(&billed_sink);
            Box::pin(async move {
                if let pa_agent::types::AgentEvent::MessageEnd {
                    message: pa_agent::types::AgentMessage::Standard(Message::Assistant(assistant)),
                } = &event
                {
                    // The session-file usage shape: both types serialize the TS `Usage`.
                    if let Ok(usage) = serde_json::to_value(&assistant.usage)
                        .and_then(serde_json::from_value::<pa_types::ai::Usage>)
                    {
                        let mut billed = billed.lock().expect("side question usage lock");
                        super::rlm_usage::add_assistant_usage(&mut billed, &usage);
                    }
                }
                let message = match &event {
                    pa_agent::types::AgentEvent::MessageUpdate { message, .. } => Some(&**message),
                    pa_agent::types::AgentEvent::MessageEnd { message } => Some(message),
                    _ => None,
                };
                if let Some(pa_agent::types::AgentMessage::Standard(Message::Assistant(
                    assistant,
                ))) = message
                {
                    let text = assistant_text(assistant);
                    if !text.is_empty() {
                        let _ = update_tx.send(text);
                    }
                }
                Ok(())
            })
        })
        .await;

    let mut result = run_attempts(
        &side_agent,
        question,
        previous_turns,
        cloned_message_count,
        retry_policy,
        signal,
        sink,
        &update_rx,
    )
    .await;
    let () = subscription.unsubscribe().await;
    let billed = *billed.lock().expect("side question usage lock");
    result.usage = ModelUsage::new(
        "side_question",
        &parent_state.model.provider,
        &parent_state.model.id,
        billed,
    );
    result
}

/// The retrying completion cycle: prompt (first attempt), then drop the failed
/// assistant turn and continue, with the shared provider retry policy (standalone side
/// runs bypass the session auto-retry loop, so retry here).
#[expect(
    clippy::too_many_arguments,
    reason = "the side run's agent, sink, abort and policy inputs are independent; a struct would only shuttle them to this one call"
)]
async fn run_attempts(
    side_agent: &Arc<Agent>,
    question: &str,
    previous_turns: &[SideQuestionTurn],
    cloned_message_count: usize,
    retry_policy: &ProviderRetryPolicy,
    signal: &AbortSignal,
    sink: &SideQuestionSink,
    update_rx: &std::sync::mpsc::Receiver<String>,
) -> SideQuestionResult {
    let mut answer = String::new();
    if signal.is_aborted() {
        return SideQuestionResult::cancelled(answer);
    }
    let max_retries = if retry_policy.enabled {
        retry_policy.max_retries
    } else {
        0
    };
    let mut retries_performed = 0u32;
    let mut prompted = false;
    let final_message: anyhow::Result<Option<AssistantMessage>> = loop {
        let prompt = side_question_prompt(question, previous_turns.is_empty());
        let outcome = run_attempt(
            side_agent,
            prompt,
            prompted,
            cloned_message_count,
            signal,
            sink,
            update_rx,
            &mut answer,
        )
        .await;
        prompted = true;
        let message = match outcome {
            AttemptOutcome::Aborted => break Ok(None),
            AttemptOutcome::Finished(turn) => match *turn {
                None => {
                    let error = side_agent.state().await.error_message.unwrap_or_else(|| {
                        "Side question produced no assistant message".to_string()
                    });
                    break Err(anyhow::anyhow!(error));
                }
                Some(message) => message,
            },
        };
        if message.stop_reason != StopReason::Error {
            break Ok(Some(message));
        }
        if retries_performed >= max_retries || is_agent_lifecycle_failure(&message) {
            break Ok(Some(message));
        }
        let kind = provider_stream_failure_kind(&message);
        let status = provider_stream_failure_status(&message);
        if is_permanent_provider_failure_kind(kind.as_deref(), retries_performed, status) {
            break Ok(Some(message));
        }
        let delay = provider_retry_delay(
            retries_performed + 1,
            provider_stream_failure_retry_after_ms(&message),
            retry_policy,
        );
        let ProviderRetryDelay::Wait { delay_ms } = delay else {
            break Ok(Some(message));
        };
        // A cancel that raced the failure is an abort, not a provider failure.
        if race_with_abort(
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)),
            signal,
        )
        .await
        .is_err()
        {
            break Ok(None);
        }
        retries_performed += 1;
    };

    let message = match final_message {
        Ok(Some(message)) => message,
        Ok(None) => return SideQuestionResult::cancelled(answer),
        Err(error) => return SideQuestionResult::failed(answer, error.to_string()),
    };
    if message.stop_reason == StopReason::Error {
        let error = message
            .error_message
            .clone()
            .unwrap_or_else(|| "Side question produced no assistant message".to_string());
        return SideQuestionResult::failed(answer, error);
    }
    // A run that ends on a tool turn was answered in an earlier turn; a
    // textless final turn without tool calls is a genuinely empty answer.
    let final_answer = if message
        .content
        .iter()
        .any(|block| matches!(block, AssistantContent::ToolCall(_)))
    {
        assistant_turns_after(side_agent, cloned_message_count)
            .await
            .iter()
            .rev()
            .map(assistant_text)
            .find(|text| !text.is_empty())
            .unwrap_or_default()
    } else {
        assistant_text(&message)
    };
    SideQuestionResult {
        status: SideQuestionStatus::Complete,
        answer: final_answer,
        error_message: None,
        usage: None,
    }
}

enum AttemptOutcome {
    Finished(Box<Option<AssistantMessage>>),
    Aborted,
}

/// One attempt: prompt (or recover by dropping the failed assistant turn and
/// continuing), stream partial answers into `sink` while the run settles,
/// and stop early on an external abort or a cancelled sink.
#[expect(
    clippy::too_many_arguments,
    reason = "the side run's agent, sink, abort and policy inputs are independent; a struct would only shuttle them to this one call"
)]
async fn run_attempt(
    side_agent: &Arc<Agent>,
    prompt: String,
    prompted: bool,
    cloned_message_count: usize,
    signal: &AbortSignal,
    sink: &SideQuestionSink,
    update_rx: &std::sync::mpsc::Receiver<String>,
    answer: &mut String,
) -> AttemptOutcome {
    let attempt: tokio::task::JoinHandle<anyhow::Result<Option<AssistantMessage>>> = {
        let side_agent = Arc::clone(side_agent);
        tokio::spawn(async move {
            let admitted: anyhow::Result<()> = if prompted {
                // Session-loop recovery: drop the failed assistant turn and re-run.
                let state = side_agent.state().await;
                let mut messages = state.messages;
                messages.pop();
                side_agent.set_messages(messages).await;
                side_agent.continue_run().await
            } else {
                side_agent
                    .prompt(pa_agent::agent::AgentPromptInput::text(prompt))
                    .await
            };
            admitted?;
            side_agent.wait_for_idle().await;
            Ok(assistant_turns_after(&side_agent, cloned_message_count)
                .await
                .pop())
        })
    };
    let mut aborted = false;
    loop {
        while let Ok(text) = update_rx.try_recv() {
            if !text.is_empty() && text != *answer {
                answer.clone_from(&text);
                if !sink(answer) {
                    aborted = true;
                    side_agent.abort();
                }
            }
        }
        if signal.is_aborted() && !aborted {
            aborted = true;
            side_agent.abort();
        }
        if attempt.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let result = attempt.await;
    if aborted {
        return AttemptOutcome::Aborted;
    }
    match result {
        Ok(Ok(message)) => AttemptOutcome::Finished(Box::new(message)),
        // The attempt task only errors when the prompt was rejected; the
        // outcome then lives in the agent's error state.
        Ok(Err(_)) | Err(_) => AttemptOutcome::Finished(Box::new(None)),
    }
}

/// The assistant messages the side run appended after the cloned prefix.
async fn assistant_turns_after(
    side_agent: &Arc<Agent>,
    cloned_message_count: usize,
) -> Vec<AssistantMessage> {
    let state = side_agent.state().await;
    state
        .messages
        .get(cloned_message_count..)
        .into_iter()
        .flatten()
        .filter_map(|message| match message {
            pa_agent::types::AgentMessage::Standard(Message::Assistant(assistant)) => {
                Some(assistant.clone())
            }
            _ => None,
        })
        .collect()
}
