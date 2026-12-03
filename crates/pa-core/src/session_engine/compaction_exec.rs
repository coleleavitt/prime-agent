//! The compaction executor: assemble and run the summarization request
//! (via pa-ai's completion facade).

use std::fmt::Write as _;

use pa_types::ai::{AssistantMessage, TextContent, UserContent, UserContentBlock, UserMessage};
use pa_types::session::{AgentMessage, CompactionEntry, FileEntry};

use super::compaction::{CutPointResult, build_summarization_prompt};
use super::compaction_utils::{
    FileOperations,
    compute_file_lists,
    extract_file_ops_from_message,
    format_file_operations,
};
use super::messages::convert_to_llm;

/// Details stored on the compaction entry for file tracking.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionDetails {
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
}

/// The result of running a compaction.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionResult {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    pub usage: Option<pa_types::ai::Usage>,
}

/// How the summarizer is invoked over pa-ai completion.
pub type SummarizerFn = Box<
    dyn FnOnce(
            pa_types::ai::Model,
            Vec<AgentMessage>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<AssistantMessage>> + Send>,
        > + Send,
>;

/// Assemble the summarization messages for the conversation slice.
/// `recent_state_anchor` is the newest retained assistant text: it rides after
/// the previous summary, so the update summary cannot lag behind the kept tail.
#[must_use]
pub fn build_summarization_request(
    messages: &[AgentMessage],
    custom_instructions: Option<&str>,
    previous_summary: Option<&str>,
    recent_state_anchor: Option<&str>,
    #[expect(
        unused_variables,
        reason = "the request builder keeps the reserve in its signature for the shared callers; the prompt does not depend on it"
    )]
    reserve_tokens: u64,
) -> Vec<AgentMessage> {
    let llm_messages = convert_to_llm(messages);
    let conversation_text = super::compaction_utils::serialize_conversation(&llm_messages);
    let mut prompt_text = format!("<conversation>\n{conversation_text}\n</conversation>\n\n");
    if let Some(previous_summary) = previous_summary {
        let _ = write!(
            prompt_text,
            "<previous-summary>\n{previous_summary}\n</previous-summary>\n\n"
        );
    }
    if let Some(recent_state_anchor) = recent_state_anchor {
        let _ = write!(
            prompt_text,
            "<recent-state-anchor>\nNewest assistant message that stays retained below the summary. The conversation to summarize is older than this anchor; the retained messages below are authoritative, so treat this anchor, not the conversation above, as the current state.\n\n{recent_state_anchor}\n</recent-state-anchor>\n\n"
        );
    }
    prompt_text.push_str(&build_summarization_prompt(
        custom_instructions,
        previous_summary,
    ));
    vec![AgentMessage::User(UserMessage {
        content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent {
            text: prompt_text,
            text_signature: None,
            rest: serde_json::Map::default(),
        })]),
        timestamp: 0,
        rest: serde_json::Map::default(),
    })]
}

/// One resolved summarizer wire call: the summary text, what it billed, and
/// whether the reply stopped at the output cap (`Length` — the caller
/// retries a truncated summary once with a shorter-summary instruction).
/// The no-history split arm has no wire call (`usage: None`).
#[derive(Debug, Clone, PartialEq)]
pub struct SummarySlice {
    pub summary: String,
    pub usage: Option<pa_types::ai::Usage>,
    pub truncated: bool,
}

/// The literal history stand-in for a split turn whose kept cut leaves
/// no history to summarize (no wire call).
pub const NO_PRIOR_HISTORY: &str = "No prior history.";

/// The merged summary of a split turn: history summary, split marker,
/// then turn-prefix summary.
#[must_use]
pub fn split_summary(history: &str, turn_prefix: &str) -> String {
    format!("{history}\n\n---\n\n**Turn Context (split turn):**\n\n{turn_prefix}")
}

/// The serialized prefix conversation under the turn-prefix instruction —
/// no custom instructions, no previous summary, no kernel note. A prefix
/// summarized in chunks carries its earlier chunks' summary
/// (`earlier_summary`) in front of the last chunk.
#[must_use]
pub fn build_turn_prefix_request(
    messages: &[AgentMessage],
    earlier_summary: Option<&str>,
) -> Vec<AgentMessage> {
    let llm_messages = convert_to_llm(messages);
    let conversation_text = super::compaction_utils::serialize_conversation(&llm_messages);
    let earlier = earlier_summary.map_or_else(String::new, |summary| {
        format!(
            "<earlier-in-turn>\nA summary of this prefix's earlier part (it was too large for one request); the conversation below continues it.\n\n{summary}\n</earlier-in-turn>\n\n"
        )
    });
    let prompt_text = format!(
        "{earlier}<conversation>\n{conversation_text}\n</conversation>\n\n{}",
        super::compaction::TURN_PREFIX_SUMMARIZATION_PROMPT
    );
    vec![AgentMessage::User(UserMessage {
        content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent {
            text: prompt_text,
            text_signature: None,
            rest: serde_json::Map::default(),
        })]),
        timestamp: 0,
        rest: serde_json::Map::default(),
    })]
}

/// The live summary-delta sink: called with every text delta the summarizer
/// streams, in arrival order. Fire-and-forget (emissions never gate the run);
/// the final summary comes from the terminal assistant message.
pub type SummaryDeltaSink = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// Run one summarizer wire call through `pa_ai::complete_simple`: `headers`
/// are the routed model's merged request headers; `on_delta` is the live sink
/// ([`SummaryDeltaSink`]); `failure` labels the unusable-reply bails. Only a
/// reply with non-empty text is a usable summary — anything less would be
/// committed as the compaction row and replace the transcript. A reply
/// stopped at the output cap resolves with `truncated: true`; the caller
/// decides the retry.
///
/// # Errors
///
/// Returns an error when the summarizer wire call fails, when its reply
/// stops with an error, a tool call, or an abort, or when its joined text
/// is empty (all labeled with `failure`).
#[expect(
    clippy::too_many_arguments,
    reason = "each summary carries its owning conversation and request metadata"
)]
pub async fn complete_summary_call(
    model: &pa_types::ai::Model,
    session_id: &str,
    api_key: Option<String>,
    headers: Option<std::collections::BTreeMap<String, String>>,
    max_tokens: u64,
    request_messages: Vec<AgentMessage>,
    on_delta: Option<SummaryDeltaSink>,
    failure: &'static str,
) -> anyhow::Result<SummarySlice> {
    let messages = request_messages
        .into_iter()
        .filter_map(|message| match message {
            AgentMessage::User(user) => Some(pa_types::ai::Message::User(user)),
            AgentMessage::Assistant(assistant) => Some(pa_types::ai::Message::Assistant(assistant)),
            _ => None,
        })
        .collect();
    let context = pa_types::ai::Context {
        system_prompt: Some(super::compaction_utils::SUMMARIZATION_SYSTEM_PROMPT.to_string()),
        messages,
        tools: None,
    };
    // Dropping the summary future must also retire its detached provider task.
    // The daemon races this future against cancellation at the compaction boundary.
    let cancel = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let mut stream_options =
        pa_ai::types::SimpleStreamOptions::from_base(pa_ai::types::StreamOptions {
            signal: Some(cancel),
            max_tokens: Some(max_tokens),
            session_id: Some(session_id.to_string()),
            // One-off prompts ride SSE: they keep the conversation id (cache key, opencode routing)
            // but never take or replace the session's Codex WebSocket and its continuation.
            transport: Some(pa_ai::types::Transport::Sse),
            api_key,
            headers: headers.map(|headers| headers.into_iter().collect()),
            ..Default::default()
        });
    stream_options.reasoning = pa_types::ai::minimum_reasoning(model);
    let assistant = match on_delta {
        None => pa_ai::complete_simple(model, &context, Some(stream_options)).await?,
        Some(on_delta) => {
            // The live path rides the same provider stream: every text delta
            // forwards to the sink, and the terminal event's message is the
            // summary; thinking deltas stay off the sink.
            let mut stream = pa_ai::stream_simple(model, &context, Some(stream_options))?;
            while let Some(event) = stream.next_event().await {
                if let pa_types::ai::AssistantMessageEvent::TextDelta { delta, .. } = &event {
                    on_delta(delta);
                }
            }
            stream.result().await
        }
    };
    let stop_reason = assistant.stop_reason;
    let truncated = match stop_reason {
        pa_types::ai::StopReason::Stop => false,
        pa_types::ai::StopReason::Length => true,
        pa_types::ai::StopReason::Error => anyhow::bail!(
            "{failure}: {}",
            assistant
                .error_message
                .as_deref()
                .unwrap_or("Unknown error")
        ),
        // A tool-call or aborted reply is not a usable summary: committing it
        // as the compaction row would irreversibly replace the transcript
        // with a fragment.
        pa_types::ai::StopReason::ToolUse | pa_types::ai::StopReason::Aborted => {
            anyhow::bail!("{failure}: the summary stopped with reason {stop_reason:?}");
        }
    };
    let summary = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if summary.trim().is_empty() {
        anyhow::bail!("{failure}: the summary was empty");
    }
    Ok(SummarySlice {
        summary,
        usage: Some(assistant.usage),
        truncated,
    })
}

/// Sum one wire call's billed usage into a total. Token fields saturate
/// at `u64::MAX`: JS numbers saturate to `Infinity`, and one overflowing
/// record must never panic a whole-file reader.
pub fn add_assistant_usage(total: &mut pa_types::ai::Usage, usage: &pa_types::ai::Usage) {
    total.input = total.input.saturating_add(usage.input);
    total.output = total.output.saturating_add(usage.output);
    total.cache_read = total.cache_read.saturating_add(usage.cache_read);
    total.cache_write = total.cache_write.saturating_add(usage.cache_write);
    total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
    let add_cost = |left: pa_types::JsNumber, right: pa_types::JsNumber| {
        pa_types::JsNumber::from(left.as_f64() + right.as_f64())
    };
    total.cost.input = add_cost(total.cost.input, usage.cost.input);
    total.cost.output = add_cost(total.cost.output, usage.cost.output);
    total.cost.cache_read = add_cost(total.cost.cache_read, usage.cost.cache_read);
    total.cost.cache_write = add_cost(total.cost.cache_write, usage.cost.cache_write);
    total.cost.total = add_cost(total.cost.total, usage.cost.total);
}

/// Remove one usage block from a total, clamping every field at zero
/// (absorbs attribution drift).
pub fn subtract_assistant_usage(total: &mut pa_types::ai::Usage, usage: &pa_types::ai::Usage) {
    total.input = total.input.saturating_sub(usage.input);
    total.output = total.output.saturating_sub(usage.output);
    total.cache_read = total.cache_read.saturating_sub(usage.cache_read);
    total.cache_write = total.cache_write.saturating_sub(usage.cache_write);
    total.total_tokens = total.total_tokens.saturating_sub(usage.total_tokens);
    let sub_cost = |left: pa_types::JsNumber, right: pa_types::JsNumber| {
        pa_types::JsNumber::from((left.as_f64() - right.as_f64()).max(0.0))
    };
    total.cost.input = sub_cost(total.cost.input, usage.cost.input);
    total.cost.output = sub_cost(total.cost.output, usage.cost.output);
    total.cost.cache_read = sub_cost(total.cost.cache_read, usage.cost.cache_read);
    total.cost.cache_write = sub_cost(total.cost.cache_write, usage.cost.cache_write);
    total.cost.total = sub_cost(total.cost.total, usage.cost.total);
}

/// The compaction's billed usage summed over its wire calls; a run with
/// no wire calls records no usage.
pub fn summed_usage(slices: &[SummarySlice]) -> Option<pa_types::ai::Usage> {
    let mut total: Option<pa_types::ai::Usage> = None;
    for slice in slices {
        if let Some(usage) = &slice.usage {
            let total = total.get_or_insert_with(pa_types::ai::Usage::default);
            add_assistant_usage(total, usage);
        }
    }
    total
}

/// File operations preserved across prior compactions plus current messages.
fn extract_file_operations(
    messages: &[AgentMessage],
    entries: &[FileEntry],
    prev_compaction_index: Option<usize>,
) -> FileOperations {
    let mut ops = FileOperations::default();
    if let Some(index) = prev_compaction_index
        && let Some(FileEntry::Compaction { payload, .. }) = entries.get(index)
        && payload.from_hook != Some(true)
        && let Some(details) = payload.details.clone()
        && let Ok(details) = serde_json::from_value::<CompactionDetails>(details)
    {
        ops.read.extend(details.read_files);
        ops.edited.extend(details.modified_files);
    }
    for message in messages {
        extract_file_ops_from_message(message, &mut ops);
    }
    ops
}

/// Inputs to a compaction run.
pub struct CompactRequest<'a> {
    pub messages: &'a [AgentMessage],
    pub cut: &'a CutPointResult,
    pub first_kept_entry_id: &'a str,
    pub tokens_before: u64,
    /// `/compact <instructions>` guidance.
    pub custom_instructions: Option<&'a str>,
    /// Previous summary for update-mode summarization.
    pub previous_summary: Option<&'a str>,
    /// Newest retained assistant text anchoring the summary to the
    /// kept-tail state.
    pub recent_state_anchor: Option<&'a str>,
    pub reserve_tokens: u64,
    pub model: pa_types::ai::Model,
}

/// Run compaction over a conversation slice: summarize the dropped prefix,
/// keeping from `first_kept_entry_id`. `summarize` performs the model call.
///
/// # Errors
///
/// Returns the `summarize` call's error when the summarization fails.
pub async fn compact_with(
    request: CompactRequest<'_>,
    summarize: SummarizerFn,
) -> anyhow::Result<CompactionResult> {
    let CompactRequest {
        messages,
        cut,
        first_kept_entry_id,
        tokens_before,
        custom_instructions,
        previous_summary,
        recent_state_anchor,
        reserve_tokens,
        model,
    } = request;
    let summarized = &messages[..cut.first_kept_entry_index.min(messages.len())];
    let request_messages = build_summarization_request(
        summarized,
        custom_instructions,
        previous_summary,
        recent_state_anchor,
        reserve_tokens,
    );
    let assistant = summarize(model, request_messages).await?;
    let usage = (assistant.usage.total_tokens > 0).then_some(assistant.usage);
    let summary = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(CompactionResult {
        summary,
        first_kept_entry_id: first_kept_entry_id.to_string(),
        tokens_before,
        usage,
    })
}

/// The compaction entry to persist for a result. Every Rust compaction
/// records `fromHook: false` — the TS durable value, never a missing key.
pub fn compaction_entry_for(
    result: &CompactionResult,
    details: &CompactionDetails,
    custom_instructions: Option<&str>,
    harness_digest: Option<String>,
    harness_state_fingerprint: Option<String>,
) -> CompactionEntry {
    CompactionEntry {
        summary: result.summary.clone(),
        first_kept_entry_id: result.first_kept_entry_id.clone(),
        tokens_before: result.tokens_before,
        details: Some(serde_json::to_value(details).unwrap_or_default()),
        from_hook: Some(false),
        custom_instructions: custom_instructions.map(str::to_string),
        usage: result.usage,
        harness_digest,
        harness_state_fingerprint,
    }
}

/// Full-file-list details for a compact run (prev compaction ops + messages).
#[must_use]
pub fn details_for(
    messages: &[AgentMessage],
    entries: &[FileEntry],
    prev_compaction_index: Option<usize>,
) -> CompactionDetails {
    let ops = extract_file_operations(messages, entries, prev_compaction_index);
    let (read_files, modified_files) = compute_file_lists(&ops);
    CompactionDetails {
        read_files,
        modified_files,
    }
}

/// The XML file-ops block appended to a summary presentation.
#[must_use]
pub fn file_ops_block(read_files: &[String], modified_files: &[String]) -> String {
    format_file_operations(read_files, modified_files)
}
