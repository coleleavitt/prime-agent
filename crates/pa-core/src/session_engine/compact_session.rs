//! `/compact` execution: resolve the cut over session entries, run the
//! summarizer, persist the compaction entry, and rebuild the agent context.

use pa_types::ai::{TextContent, UserContent, UserContentBlock};
use pa_types::session::{AgentMessage, FileEntry};

use super::compaction::{CutPointResult, estimate_context_tokens, find_cut_point};
use super::compaction_exec::{
    CompactionDetails,
    CompactionResult,
    NO_PRIOR_HISTORY,
    SummaryDeltaSink,
    SummarySlice,
    add_assistant_usage,
    build_summarization_request,
    build_turn_prefix_request,
    compaction_entry_for,
    complete_summary_call,
    details_for,
    file_ops_block,
    split_summary,
    summed_usage,
};
use super::{compaction_exec, compaction_utils};
use crate::session::manager::SessionManager;

// The bindings above re-anchor the child's `super::compaction_exec::` and
// `super::compaction_utils::` paths.
mod summarization;
pub(crate) use summarization::summarizer_request_tokens;
use summarization::{
    estimate_summary_request_tokens,
    history_summary_completion_budget,
    turn_prefix_summary_completion_budget,
};

mod chunked;
mod recent_state_anchor;

// The re-exports keep every `compact_session::` path stable.
mod prepare;
pub use prepare::{CompactSkip, CompactionPreparation, prepare_compaction};

pub struct CompactOptions<'a> {
    pub model: pa_types::ai::Model,
    /// Resolved API key (None falls back to provider env resolution).
    pub api_key: Option<String>,
    /// `/compact <instructions>` guidance.
    pub custom_instructions: Option<&'a str>,
    pub settings: super::compaction::CompactionSettings,
    /// Checked before the summarizer request and again before the commit — a
    /// late abort never lands a committed compaction; `None` without a trigger.
    pub abort: Option<&'a pa_agent::abort::AbortSignal>,
    /// The snapshot rides the durable row as `harnessDigest`; the disk read
    /// happens at the commit, so mid-run state is a fresh read.
    pub harness_digest: Option<super::harness_digest::HarnessDigestInputs>,
    /// When present, the summarizer calls resolve their model through the `auxiliaryModel`
    /// setting with a context-window fit check, falling back to the session model.
    pub auxiliary: Option<&'a super::auxiliary_model::AuxiliaryModelContext>,
    /// The history summarizer call streams its text deltas through it live,
    /// and the run flushes the parts the live stream cannot carry in order.
    pub summary_delta: Option<SummaryDeltaSink>,
    /// The session's semantic-edge recorder (TS `semanticCompaction` in
    /// `_performCompaction`): each summary wire call carries its own
    /// request id, and the compaction's terminal event lands before the
    /// compaction entry persists. `None` records nothing.
    pub semantic_edges: Option<std::sync::Arc<super::semantic_edges::SemanticEdgeRecorder>>,
    /// The live conversation the summary continues on the session model
    /// (cache-prefix compaction); `None` runs the serialized request.
    pub cache_prefix: Option<std::sync::Arc<super::compaction_cache_prefix::CachePrefixRequest>>,
}

/// The completion budget of a history summary (the cache-prefix request's
/// too) under `reserve_tokens`.
pub(crate) fn summary_completion_budget(reserve_tokens: u64) -> u64 {
    history_summary_completion_budget(reserve_tokens)
}

/// Whether a custom row is ambient context the summarizer never reads.
fn is_ambient_context_row(custom_type: &str) -> bool {
    matches!(
        custom_type,
        "harness_digest"
            | super::context_rows::SESSION_CONTEXT_CUSTOM_TYPE
            | super::context_rows::SESSION_CONTEXT_UPDATE_CUSTOM_TYPE
            | super::reminders::SYSTEM_REMINDER_CUSTOM_TYPE
    )
}

/// The model-visible message produced by a session entry (summarizer input).
fn message_from_entry(entry: &FileEntry) -> Option<AgentMessage> {
    match entry {
        FileEntry::Message { message, .. } => match message {
            AgentMessage::ToolResult(_) => None,
            _ => Some(message.clone()),
        },
        FileEntry::CustomMessage { payload, .. } => {
            // Ambient context is not conversation: the harness digest, and
            // the session context and reminder rows (the context rows
            // announce the full context again once a compaction drops it).
            // Upstream also drops the kernel namespace snapshot notice; a
            // rewind's kernel notice goes with it (the compaction's own
            // notice restates the namespace).
            if is_ambient_context_row(&payload.custom_type)
                || payload.custom_type == super::ipython_state::IPYTHON_STATE_CUSTOM_TYPE
                || payload.custom_type == super::rewound_kernel::REWOUND_KERNEL_STATE_CUSTOM_TYPE
            {
                return None;
            }
            Some(AgentMessage::Custom(pa_types::session::CustomMessage {
                custom_type: payload.custom_type.clone(),
                content: payload.content.clone(),
                display: payload.display,
                details: payload.details.clone(),
                timestamp: crate::session::timestamp_to_millis(entry.timestamp()),
                rest: serde_json::Map::default(),
            }))
        }
        FileEntry::BranchSummary { payload, .. } => Some(AgentMessage::BranchSummary(
            pa_types::session::BranchSummaryMessage {
                summary: payload.summary.clone(),
                from_id: payload.from_id.clone(),
                timestamp: crate::session::timestamp_to_millis(entry.timestamp()),
            },
        )),
        // Prior compactions are kept context, not summarizer input; the new
        // compaction covers their retained span.
        _ => None,
    }
}

/// The pre-compaction context estimate recorded as `tokensBefore`: the last
/// non-error/aborted assistant usage plus a chars/4 estimate of the messages
/// that trail it — error and aborted usage is not a real measurement.
fn context_tokens(entries: &[FileEntry], leaf_id: Option<&str>) -> u64 {
    let context = crate::session::build_session_context(entries, leaf_id);
    estimate_context_tokens(&context.messages).tokens
}

/// One completed compaction run: the result plus the entry to persist.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactRun {
    pub result: CompactionResult,
    pub entry: pa_types::session::CompactionEntry,
    /// The whole compaction's wall duration (the run's
    /// `compaction_duration_ms`).
    pub duration_ms: u64,
    /// The post-compaction `ipython_state` notice, when a kernel was running:
    /// the row is already durable and in the live context; surfaces broadcast it.
    pub ipython_state: Option<pa_types::session::CustomMessage>,
}

/// What `/compact` did. `Skipped` carries the skip message; the caller
/// treats a skip as a silent no-op.
#[derive(Debug, Clone, PartialEq)]
pub enum CompactOutcome {
    Ran(Box<CompactRun>),
    Skipped(&'static str),
}

pub(crate) struct CompactionAttempt {
    session_id: String,
    /// The session leaf at prepare: the commit is valid while the active
    /// branch still grows through it with no compaction between.
    prefix_leaf: Option<String>,
    cut: CutPointResult,
    previous_summary: Option<String>,
    recent_state_anchor: Option<String>,
    pub(crate) history: Vec<AgentMessage>,
    pub(crate) turn_prefix_messages: Vec<AgentMessage>,
    tokens_before: u64,
    details: CompactionDetails,
    first_kept_entry: String,
    semantic_compaction: Option<super::semantic_edges::SemanticCompaction>,
}

pub(crate) struct PreparedCompaction {
    pub(crate) result: CompactionResult,
    pub(crate) entry: pa_types::session::CompactionEntry,
}

/// The summarizer calls one attempt made so far, summed on the model that
/// served them: the spend whether or not the attempt commits.
#[derive(Default)]
pub(crate) struct SummaryBill(std::sync::Mutex<Option<super::model_usage::ModelUsage>>);

impl SummaryBill {
    fn add(&self, model: &pa_types::ai::Model, usage: Option<&pa_types::ai::Usage>) {
        let Some(usage) = usage else {
            return;
        };
        let mut spent = self.0.lock().expect("summary bill lock");
        if let Some(spent) = spent.as_mut() {
            add_assistant_usage(&mut spent.usage, usage);
        } else {
            *spent = super::model_usage::ModelUsage::new(
                "compaction_discarded",
                &model.provider,
                &model.id,
                *usage,
            );
        }
    }

    pub(crate) fn take(&self) -> Option<super::model_usage::ModelUsage> {
        self.0.lock().expect("summary bill lock").take()
    }
}

/// PREPARE under the caller's session lock: resolve the cut, begin the
/// ledger guard, and record the leaf the commit's structural check walks
/// back to.
pub(crate) fn prepare_attempt(
    session: &SessionManager,
    options: &CompactOptions<'_>,
) -> Result<CompactionAttempt, CompactSkip> {
    let entries = session.retained_entries().to_vec();
    let prefix_leaf = session.get_leaf_id().map(str::to_string);
    let preparation = prepare_compaction(&entries, options.settings.keep_recent_tokens)?;
    // TS `beginCompaction` after the preparation resolved: a skipped
    // compaction makes no events (the begin comes after the skip throw).
    let semantic_compaction = options
        .semantic_edges
        .as_ref()
        .map(|recorder| recorder.begin_compaction(options.abort));
    let cut = preparation.cut;
    let previous_summary = preparation.previous_summary;
    let recent_state_anchor = preparation.recent_state_anchor;
    let first_kept_entry = entries
        .get(cut.first_kept_entry_index)
        .and_then(|entry| entry.id())
        .unwrap_or_default()
        .to_string();

    // The summarizer sees the conversation since the prior compaction's
    // retained boundary, plus the prefix of a split turn.
    let history_end = if cut.is_split_turn {
        cut.turn_start_index.unwrap_or(cut.first_kept_entry_index)
    } else {
        cut.first_kept_entry_index
    };
    let history: Vec<AgentMessage> = entries[preparation.boundary_start..history_end]
        .iter()
        .filter_map(message_from_entry)
        .collect();
    let turn_prefix_messages: Vec<AgentMessage> = entries[history_end..cut.first_kept_entry_index]
        .iter()
        .filter_map(message_from_entry)
        .collect();
    super::compaction_trace::trace(
        "compact.cut_prepared",
        &serde_json::json!({
            "entries": entries.len(),
            "firstKeptEntryIndex": cut.first_kept_entry_index,
            "isSplitTurn": cut.is_split_turn,
            "historyMessages": history.len(),
            "turnPrefixMessages": turn_prefix_messages.len(),
        }),
    );
    let tokens_before = context_tokens(&entries, session.get_leaf_id());
    super::compaction_trace::trace(
        "compact.tokens_before_computed",
        &serde_json::json!({ "tokensBefore": tokens_before }),
    );
    let prev_compaction_index = entries[..cut.first_kept_entry_index]
        .iter()
        .rposition(|entry| matches!(entry, FileEntry::Compaction { .. }));
    // A split turn's prefix file operations still belong in the summary
    // details.
    let mut file_op_messages = history.clone();
    file_op_messages.extend(turn_prefix_messages.iter().cloned());
    let details: CompactionDetails =
        details_for(&file_op_messages, &entries, prev_compaction_index);
    Ok(CompactionAttempt {
        session_id: session.get_session_id().to_string(),
        prefix_leaf,
        cut,
        previous_summary,
        recent_state_anchor,
        history,
        turn_prefix_messages,
        tokens_before,
        details,
        first_kept_entry,
        semantic_compaction,
    })
}

/// One summary wire call with the length-capped retry — the shared
/// `complete_summary_call` wrapper for both the history and the turn-prefix
/// calls. Each attempt carries its own request id under the compaction's
/// ledger guard (`semantic_edges::summary_slice_call`; TS `summaryCall`: the
/// id's headers merge over the routed model's). A reply the output cap cut
/// off retries ONCE with the shorter-summary instruction appended as one
/// more text block on the request — no loop, no counter. A twice-capped
/// retry still commits (the alternative is the amnesiac transcript), with
/// the truncation marker line in front. The retry never streams live: the
/// live block is transient, and the committed row replaces it.
///
/// # Errors
///
/// Returns an error when either wire call fails; `complete_summary_call`
/// labels the unusable replies.
#[expect(
    clippy::too_many_arguments,
    reason = "the call mirrors complete_summary_call's shape"
)]
async fn summary_call_with_retry(
    bill: &SummaryBill,
    compaction: Option<&super::semantic_edges::SemanticCompaction>,
    summary_headers: Option<std::collections::BTreeMap<String, String>>,
    model: &pa_types::ai::Model,
    session_id: &str,
    api_key: Option<String>,
    max_tokens: u64,
    mut request: Vec<AgentMessage>,
    on_delta: Option<SummaryDeltaSink>,
    failure: &'static str,
) -> anyhow::Result<SummarySlice> {
    let first =
        super::semantic_edges::summary_slice_call(compaction, summary_headers.clone(), |headers| {
            complete_summary_call(
                model,
                session_id,
                api_key.clone(),
                headers,
                max_tokens,
                request.clone(),
                on_delta.clone(),
                failure,
            )
        })
        .await?;
    bill.add(model, first.usage.as_ref());
    if !first.truncated {
        return Ok(first);
    }
    super::compaction_trace::trace("compact.summarizer_retry", &serde_json::Value::Null);
    // The retry request: the same single-user-message request with the
    // shorter-summary instruction as one more text block.
    if let Some(AgentMessage::User(user)) = request.first_mut()
        && let UserContent::Blocks(blocks) = &mut user.content
    {
        blocks.push(UserContentBlock::Text(TextContent {
            text: super::compaction::SHORTER_SUMMARY_INSTRUCTION.to_string(),
            text_signature: None,
            rest: serde_json::Map::default(),
        }));
    }
    let retry = super::semantic_edges::summary_slice_call(compaction, summary_headers, |headers| {
        complete_summary_call(
            model, session_id, api_key, headers, max_tokens, request, None, failure,
        )
    })
    .await?;
    bill.add(model, retry.usage.as_ref());
    // Both attempts are wire calls, so both bill: the slice's usage is their sum.
    let mut usage = first.usage.unwrap_or_default();
    if let Some(retry_usage) = &retry.usage {
        add_assistant_usage(&mut usage, retry_usage);
    }
    let summary = if retry.truncated {
        format!(
            "{}\n\n{}",
            super::compaction::SUMMARY_TRUNCATED_MARKER,
            retry.summary
        )
    } else {
        retry.summary
    };
    Ok(SummarySlice {
        summary,
        usage: Some(usage),
        truncated: retry.truncated,
    })
}

/// How many times a summary the provider refused as too long is retried,
/// each time in chunks half the size: the chars/4 estimate undercounts
/// some histories past the window share it keeps (the 2026-12-03 overflow
/// compaction estimated 658k tokens and was refused at 1.13M against a 1M
/// window).
const OVERFLOW_RETRIES: u32 = 3;

/// One summary slice: `summarize(halvings)` with no halving first, then,
/// each time the provider refuses the request as too long, in chunks halved
/// once more, up to [`OVERFLOW_RETRIES`]. `summarize` answers `None` when
/// it cannot chunk that finer; the last refusal then stands.
async fn retry_overflow<F, Fut>(
    model: &pa_types::ai::Model,
    mut summarize: F,
) -> anyhow::Result<SummarySlice>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<SummarySlice>>>,
{
    let mut halvings = 0;
    let mut refused = None;
    loop {
        let refusal = match summarize(halvings).await {
            Ok(Some(slice)) => return Ok(slice),
            // It cannot chunk finer: the last refusal stands.
            Ok(None) => {
                return Err(
                    refused.unwrap_or_else(|| anyhow::anyhow!("the summarizer sent no request"))
                );
            }
            Err(error) => error,
        };
        if halvings == OVERFLOW_RETRIES
            || !pa_ai::utils::overflow::error_message_has_overflow(&format!("{refusal:#}"))
        {
            return Err(refusal);
        }
        halvings += 1;
        tracing::warn!(
            model = %model.id,
            halvings,
            "the summarizer refused the request as too long ({refusal:#}); retrying in smaller chunks"
        );
        refused = Some(refusal);
    }
}

/// The history summary for a history too large for `model`'s window in one
/// request: one call per chunk (see [`chunked`]), each reading its chunk
/// and the summary so far; only the last carries the recent-state anchor
/// and streams to the live sink. `halvings` (after a refusal) chunks even a
/// history the estimate fits, in chunks halved that many times. `None` when
/// one request fits, or when the window is too small to chunk into (the
/// single request then runs and fails as before).
#[expect(
    clippy::too_many_arguments,
    reason = "the routed model, its key and headers, and the retry's halvings ride every call"
)]
async fn summarize_history_in_chunks(
    attempt: &CompactionAttempt,
    options: &CompactOptions<'_>,
    bill: &SummaryBill,
    model: &pa_types::ai::Model,
    api_key: Option<String>,
    summary_headers: Option<std::collections::BTreeMap<String, String>>,
    max_tokens: u64,
    halvings: u32,
) -> anyhow::Result<Option<SummarySlice>> {
    let reserve = options.settings.reserve_tokens;
    let single = estimate_summary_request_tokens(
        &attempt.history,
        &[],
        false,
        attempt.previous_summary.as_deref(),
        attempt.recent_state_anchor.as_deref(),
        options.custom_instructions,
        reserve,
    );
    if halvings == 0 && chunked::fits(model.context_window, single) {
        return Ok(None);
    }
    let chars = |text: Option<&str>| text.map_or(0, |text| text.chars().count() as u64);
    let fixed = (chars(Some(compaction_utils::SUMMARIZATION_SYSTEM_PROMPT))
        + chars(attempt.recent_state_anchor.as_deref())
        + chars(options.custom_instructions))
    .div_ceil(4);
    let Some(budget) = chunked::chunk_budget(model.context_window, fixed, max_tokens, halvings)
    else {
        return Ok(None);
    };
    let chunks = chunked::history_chunks(&attempt.history, budget);
    super::compaction_trace::trace(
        "compact.summarizer_chunked",
        &serde_json::json!({
            "estimate": single,
            "window": model.context_window,
            "chunks": chunks.len(),
            "budget": budget,
            "halvings": halvings,
        }),
    );
    tracing::info!(
        model = %model.id,
        window = model.context_window,
        estimate = single,
        chunks = chunks.len(),
        halvings,
        "compaction history exceeds the summarizer's window; summarizing in chunks"
    );
    let mut summary = attempt.previous_summary.clone();
    let mut usage: Option<pa_types::ai::Usage> = None;
    let mut truncated = false;
    let last = chunks.len().saturating_sub(1);
    for (index, chunk) in chunks.iter().enumerate() {
        let final_chunk = index == last;
        let request = build_summarization_request(
            chunk,
            options.custom_instructions,
            summary.as_deref(),
            attempt
                .recent_state_anchor
                .as_deref()
                .filter(|_| final_chunk),
            reserve,
        );
        let slice = summary_call_with_retry(
            bill,
            attempt.semantic_compaction.as_ref(),
            summary_headers.clone(),
            model,
            &attempt.session_id,
            api_key.clone(),
            max_tokens,
            request,
            options.summary_delta.clone().filter(|_| final_chunk),
            "Summarization failed",
        )
        .await?;
        add_slice(&mut usage, &mut truncated, &slice);
        summary = Some(slice.summary);
    }
    Ok(Some(SummarySlice {
        summary: summary.unwrap_or_default(),
        usage,
        truncated,
    }))
}

/// One chunk's slice into a chunked summary's running usage and truncation.
fn add_slice(usage: &mut Option<pa_types::ai::Usage>, truncated: &mut bool, slice: &SummarySlice) {
    if let Some(slice_usage) = &slice.usage {
        match usage.as_mut() {
            Some(total) => add_assistant_usage(total, slice_usage),
            None => *usage = Some(*slice_usage),
        }
    }
    *truncated |= slice.truncated;
}

/// A split turn's prefix summary: one request when it fits `model`'s window
/// and none was refused yet (`halvings` 0), else in chunks (see
/// [`chunked`]): the earlier chunks fold into a running summary, and the
/// last goes out under the turn-prefix instruction with that summary in
/// front. A turn of an autonomous run can outgrow the window by itself.
/// `None` when a refused prefix cannot be chunked finer.
#[expect(
    clippy::too_many_arguments,
    reason = "the routed model, its key and headers, and the retry's halvings ride every call"
)]
async fn summarize_turn_prefix(
    attempt: &CompactionAttempt,
    options: &CompactOptions<'_>,
    bill: &SummaryBill,
    model: &pa_types::ai::Model,
    api_key: Option<String>,
    summary_headers: Option<std::collections::BTreeMap<String, String>>,
    max_tokens: u64,
    halvings: u32,
) -> anyhow::Result<Option<SummarySlice>> {
    const FAILURE: &str = "Turn prefix summarization failed";
    let prefix = &attempt.turn_prefix_messages;
    let system = (compaction_utils::SUMMARIZATION_SYSTEM_PROMPT
        .chars()
        .count() as u64)
        .div_ceil(4);
    let single = build_turn_prefix_request(prefix, None);
    let fits = halvings == 0
        && chunked::fits(
            model.context_window,
            system + summarizer_request_tokens(&single) + max_tokens,
        );
    let budget = if fits {
        None
    } else {
        chunked::chunk_budget(model.context_window, system, max_tokens, halvings)
    };
    let Some(budget) = budget else {
        if halvings > 0 {
            return Ok(None);
        }
        return summary_call_with_retry(
            bill,
            attempt.semantic_compaction.as_ref(),
            summary_headers,
            model,
            &attempt.session_id,
            api_key,
            max_tokens,
            single,
            None,
            FAILURE,
        )
        .await
        .map(Some);
    };
    let chunks = chunked::history_chunks(prefix, budget);
    super::compaction_trace::trace(
        "compact.turn_prefix_chunked",
        &serde_json::json!({
            "window": model.context_window,
            "chunks": chunks.len(),
            "budget": budget,
            "halvings": halvings,
        }),
    );
    tracing::info!(
        model = %model.id,
        window = model.context_window,
        chunks = chunks.len(),
        halvings,
        "the split turn's prefix exceeds the summarizer's window; summarizing in chunks"
    );
    let Some((last, earlier)) = chunks.split_last() else {
        return Ok(None);
    };
    let mut summary: Option<String> = None;
    let mut usage = None;
    let mut truncated = false;
    for chunk in earlier {
        let request = build_summarization_request(
            chunk,
            None,
            summary.as_deref(),
            None,
            options.settings.reserve_tokens,
        );
        let slice = summary_call_with_retry(
            bill,
            attempt.semantic_compaction.as_ref(),
            summary_headers.clone(),
            model,
            &attempt.session_id,
            api_key.clone(),
            max_tokens,
            request,
            None,
            FAILURE,
        )
        .await?;
        add_slice(&mut usage, &mut truncated, &slice);
        summary = Some(slice.summary);
    }
    let slice = summary_call_with_retry(
        bill,
        attempt.semantic_compaction.as_ref(),
        summary_headers,
        model,
        &attempt.session_id,
        api_key,
        max_tokens,
        build_turn_prefix_request(last, summary.as_deref()),
        None,
        FAILURE,
    )
    .await?;
    add_slice(&mut usage, &mut truncated, &slice);
    Ok(Some(SummarySlice {
        summary: slice.summary,
        usage,
        truncated,
    }))
}

/// SUMMARIZE: run the summarizer calls with no session lock held. Each
/// resolved call adds to `bill`, whatever the attempt's outcome.
pub(crate) async fn summarize_attempt(
    attempt: &CompactionAttempt,
    options: &CompactOptions<'_>,
    bill: &SummaryBill,
) -> anyhow::Result<PreparedCompaction> {
    // A run aborted before the summarizer request never starts one.
    pa_agent::abort::throw_if_aborted_signal(options.abort)?;

    // Cache-prefix compaction: one summary call continuing the live
    // conversation (its prefix is a cache read), which also covers a split
    // turn's prefix; any non-abort failure falls back to the serialized
    // request below.
    if let Some(cache_prefix) = options.cache_prefix.as_deref() {
        let max_tokens = history_summary_completion_budget(options.settings.reserve_tokens);
        let outcome = super::semantic_edges::summary_slice_call(
            attempt.semantic_compaction.as_ref(),
            None,
            |headers| {
                super::compaction_cache_prefix::summarize(
                    cache_prefix,
                    options.custom_instructions,
                    max_tokens,
                    headers,
                    options.abort,
                    options.summary_delta.as_ref(),
                )
            },
        )
        .await;
        match outcome {
            Ok(slice) => {
                super::compaction_trace::trace(
                    "compact.cache_prefix_summary",
                    &serde_json::json!({ "summaryBytes": slice.summary.len() }),
                );
                return finish_attempt(attempt, options, slice, None);
            }
            Err(error) if pa_agent::abort::is_abort_error(&error) => return Err(error),
            Err(error) => {
                let reason = error
                    .downcast_ref::<super::compaction_cache_prefix::CachePrefixFallback>()
                    .map_or("error", |fallback| fallback.0);
                super::compaction_trace::trace(
                    "compact.cache_prefix_fallback",
                    &serde_json::json!({ "reason": reason }),
                );
                tracing::debug!(
                    reason,
                    "cache-prefix compaction fell back to the serialized summary"
                );
            }
        }
    }

    // A split-turn cut runs TWO summarizer calls concurrently — the history
    // summary and the turn-prefix summary; a non-split cut makes the single
    // history call. A split with no summarizable history stands in "No prior history.".
    // The summary calls run with their own prompt prefix, so on the session model they
    // can never hit the cached prefix — route them to the auxiliary model when its window fits.
    let (model, api_key, summary_headers, routed_aux) = match options.auxiliary {
        Some(context) => {
            let required = estimate_summary_request_tokens(
                &attempt.history,
                &attempt.turn_prefix_messages,
                attempt.cut.is_split_turn,
                attempt.previous_summary.as_deref(),
                attempt.recent_state_anchor.as_deref(),
                options.custom_instructions,
                options.settings.reserve_tokens,
            );
            let join = {
                let context = context.clone();
                let session_model = options.model.clone();
                let session_api_key = options.api_key.clone();
                tokio::task::spawn_blocking(move || {
                    super::auxiliary_model::resolve_auxiliary_model(
                        &context,
                        "compaction summary",
                        &session_model,
                        session_api_key.as_deref(),
                        Some(required),
                    )
                })
            };
            // A JoinError (the closure panicked) degrades to the session
            // fallback, which keeps the merged headers.
            let routed = join.await.unwrap_or_else(|_| {
                super::auxiliary_model::session_fallback_with_headers(
                    context,
                    &options.model,
                    options.api_key.clone(),
                )
            });
            let differs = routed.model.provider != options.model.provider
                || routed.model.id != options.model.id;
            (routed.model, routed.api_key, routed.headers, differs)
        }
        None => (options.model.clone(), options.api_key.clone(), None, false),
    };
    let first = summarize_on_model(attempt, options, bill, &model, api_key, summary_headers).await;
    // A routed summarizer the provider does not serve (a stale catalog row: 404,
    // model not found) must not fail the compaction: retry once on the session
    // model, which the conversation itself runs on.
    match first {
        Err(error) if routed_aux && is_model_unavailable(&error) => {
            tracing::warn!(
                routed = %format!("{}/{}", model.provider, model.id),
                session = %format!("{}/{}", options.model.provider, options.model.id),
                "auxiliary summarizer model unavailable ({error:#}); retrying compaction on the session model"
            );
            super::compaction_trace::trace(
                "compact.summarizer_model_fallback",
                &serde_json::Value::Null,
            );
            let (fallback_key, fallback_headers) = match options.auxiliary {
                Some(context) => {
                    let fallback = super::auxiliary_model::session_fallback_with_headers(
                        context,
                        &options.model,
                        options.api_key.clone(),
                    );
                    (fallback.api_key, fallback.headers)
                }
                None => (options.api_key.clone(), None),
            };
            summarize_on_model(
                attempt,
                options,
                bill,
                &options.model,
                fallback_key,
                fallback_headers,
            )
            .await
        }
        other => other,
    }
}

/// Whether a summarizer failure says the model is not served (HTTP 404 or a
/// "not found" body), as opposed to a transient or content failure.
pub(crate) fn is_model_unavailable(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_lowercase();
    text.contains("model_not_found")
        || (text.contains("model") && (text.contains("404") || text.contains("not found")))
}

/// The summarizer calls on one resolved model.
async fn summarize_on_model(
    attempt: &CompactionAttempt,
    options: &CompactOptions<'_>,
    bill: &SummaryBill,
    model: &pa_types::ai::Model,
    api_key: Option<String>,
    summary_headers: Option<std::collections::BTreeMap<String, String>>,
) -> anyhow::Result<PreparedCompaction> {
    let history_max_tokens = history_summary_completion_budget(options.settings.reserve_tokens);
    let turn_prefix_max_tokens =
        turn_prefix_summary_completion_budget(options.settings.reserve_tokens);
    super::compaction_trace::trace(
        "compact.summarizer_request",
        &serde_json::json!({
            "historyMaxTokens": history_max_tokens,
            "turnPrefixMaxTokens": turn_prefix_max_tokens,
        }),
    );
    let history_call = async {
        // The stand-in applies only inside the split arm; a cut without
        // a turn prefix makes the history call below.
        if attempt.cut.is_split_turn
            && !attempt.turn_prefix_messages.is_empty()
            && attempt.history.is_empty()
        {
            // The literal stand-in rides the live sink too, exactly
            // like the committed summary.
            if let Some(sink) = options.summary_delta.as_ref() {
                sink(NO_PRIOR_HISTORY);
            }
            super::compaction_trace::trace(
                "compact.summarizer_no_history",
                &serde_json::Value::Null,
            );
            return Ok(SummarySlice {
                summary: NO_PRIOR_HISTORY.to_string(),
                usage: None,
                truncated: false,
            });
        }
        retry_overflow(model, |halvings| {
            let api_key = api_key.clone();
            let summary_headers = summary_headers.clone();
            async move {
                if let Some(slice) = summarize_history_in_chunks(
                    attempt,
                    options,
                    bill,
                    model,
                    api_key.clone(),
                    summary_headers.clone(),
                    history_max_tokens,
                    halvings,
                )
                .await?
                {
                    return Ok(Some(slice));
                }
                if halvings > 0 {
                    return Ok(None);
                }
                let request = build_summarization_request(
                    &attempt.history,
                    options.custom_instructions,
                    attempt.previous_summary.as_deref(),
                    attempt.recent_state_anchor.as_deref(),
                    options.settings.reserve_tokens,
                );
                summary_call_with_retry(
                    bill,
                    attempt.semantic_compaction.as_ref(),
                    summary_headers,
                    model,
                    &attempt.session_id,
                    api_key,
                    history_max_tokens,
                    request,
                    options.summary_delta.clone(),
                    "Summarization failed",
                )
                .await
                .map(Some)
            }
        })
        .await
    };
    let turn_prefix_call = async {
        if !attempt.cut.is_split_turn || attempt.turn_prefix_messages.is_empty() {
            return Ok::<Option<SummarySlice>, anyhow::Error>(None);
        }
        // The turn-prefix call never streams live: the split join runs it
        // concurrently with the history call, and its chunks interleaved
        // into the live sink would land out of the final order (the
        // committed summary is history, split marker, prefix). The
        // completed prefix flushes through the sink after the join, so
        // the live block converges to the exact committed summary.
        retry_overflow(model, |halvings| {
            summarize_turn_prefix(
                attempt,
                options,
                bill,
                model,
                api_key.clone(),
                summary_headers.clone(),
                turn_prefix_max_tokens,
                halvings,
            )
        })
        .await
        .map(Some)
    };
    let (history_slice, turn_prefix_slice) = tokio::join!(history_call, turn_prefix_call);
    finish_attempt(attempt, options, history_slice?, turn_prefix_slice?)
}

/// The resolved summary slices into the prepared compaction: the abort
/// check, the live block's remainder, the joined summary with its
/// file-operations block, and the digest snapshot.
fn finish_attempt(
    attempt: &CompactionAttempt,
    options: &CompactOptions<'_>,
    history_slice: SummarySlice,
    turn_prefix_slice: Option<SummarySlice>,
) -> anyhow::Result<PreparedCompaction> {
    super::compaction_trace::trace(
        "compact.summarizer_resolved",
        &serde_json::json!({
            "summaryBytes": history_slice.summary.len()
                + turn_prefix_slice
                    .as_ref()
                    .map_or(0, |slice| slice.summary.len()),
        }),
    );

    // The summarizer resolved while the run was aborted: the compaction
    // is cancelled before it commits.
    if options
        .abort
        .is_some_and(pa_agent::abort::AbortSignal::is_aborted)
    {
        return Err(pa_agent::abort::aborted_error());
    }

    // The live block converges to the exact committed summary: the split marker
    // with the completed turn-prefix summary and the file-operations suffix flush here.
    if let Some(sink) = options.summary_delta.as_ref() {
        let mut remainder = match &turn_prefix_slice {
            Some(prefix) => split_summary("", &prefix.summary),
            None => String::new(),
        };
        remainder.push_str(&file_ops_block(
            &attempt.details.read_files,
            &attempt.details.modified_files,
        ));
        if !remainder.is_empty() {
            sink(&remainder);
        }
    }
    // The split join carries the turn-prefix summary behind the history
    // summary; the file-operation block rides the summary on both paths.
    let mut summary = match &turn_prefix_slice {
        Some(prefix) => split_summary(&history_slice.summary, &prefix.summary),
        None => history_slice.summary.clone(),
    };
    summary.push_str(&file_ops_block(
        &attempt.details.read_files,
        &attempt.details.modified_files,
    ));
    let mut slices = vec![history_slice];
    if let Some(prefix) = turn_prefix_slice {
        slices.push(prefix);
    }
    let result = CompactionResult {
        summary,
        first_kept_entry_id: attempt.first_kept_entry.clone(),
        tokens_before: attempt.tokens_before,
        usage: summed_usage(&slices),
    };
    // The digest snapshot and its fingerprint attach at the commit and never flow
    // through the summarizer; the read happens after the summarizer resolved.
    let (harness_digest, harness_state_fingerprint) = options
        .harness_digest
        .as_ref()
        .map(|inputs| {
            let render =
                super::harness_digest::HarnessDigestInputs::render_with_fingerprint(inputs);
            (Some(render.digest), Some(render.state_fingerprint))
        })
        .unwrap_or_default();
    super::compaction_trace::trace(
        "compact.digest_rendered",
        &serde_json::json!({ "digest": harness_digest.is_some() }),
    );
    let entry = compaction_entry_for(
        &result,
        &attempt.details,
        options.custom_instructions,
        harness_digest,
        harness_state_fingerprint,
    );
    Ok(PreparedCompaction { result, entry })
}

/// COMMIT under the session lock: an aborted run never commits; the
/// prepared prefix still decides the commit's validity; the ledger settles
/// and the compaction row persists behind the mid-window tail.
/// `Ok(false)` is a structural conflict — the caller re-prepares.
///
/// # Errors
///
/// The abort marker, or the durable append's I/O error (main's
/// `append_entry` then pops only the compaction row; every acked row is
/// already durable).
pub(crate) fn commit_attempt(
    session: &mut SessionManager,
    attempt: &mut CompactionAttempt,
    prepared: &PreparedCompaction,
    abort: Option<&pa_agent::abort::AbortSignal>,
) -> anyhow::Result<bool> {
    pa_agent::abort::throw_if_aborted_signal(abort)?;
    if !session.compaction_prefix_intact(attempt.prefix_leaf.as_deref()) {
        return Ok(false);
    }
    // Ledger before effect (TS: `compactionRecorded` and the terminal
    // event land before `appendCompaction`): a failed persist still
    // leaves a completed compaction on the ledger, exactly like TS.
    if let Some(compaction) = attempt.semantic_compaction.as_mut() {
        compaction.commit();
    }
    // TS `appendCompaction` persists the full record: `details`,
    // `fromHook`, `customInstructions`, `usage`, and the `harnessDigest`
    // snapshot ride on the durable row alongside the summary, boundary,
    // and token count. The row's parent is the CURRENT leaf, so the
    // mid-window tail sits between `first_kept_entry` and the compaction
    // row and rides the retained tail.
    session.append_compaction(prepared.entry.clone())?;
    super::compaction_trace::trace(
        "compact.entry_appended",
        &serde_json::json!({
            "firstKeptEntryId": attempt.first_kept_entry,
            "persisted": session.is_persisted(),
        }),
    );
    Ok(true)
}

/// Rebuild the live agent context after compaction. Keep session-only roles
/// (especially the compaction boundary) until the provider conversion seam.
#[must_use]
pub fn rebuilt_context_after_compaction(session: &SessionManager) -> Vec<AgentMessage> {
    session.active_context().messages
}
