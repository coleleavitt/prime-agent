//! Branch summarization for tree navigation.

use std::collections::HashSet;

use pa_types::session::{AgentMessage, CompactionSummaryMessage, FileEntry};

use super::compaction::estimate_tokens;
use super::compaction_utils::{
    FileOperations,
    compute_file_lists,
    extract_file_ops_from_message,
    format_file_operations,
    serialize_conversation,
};
use super::messages::{BRANCH_SUMMARY_PREFIX, BRANCH_SUMMARY_SUFFIX, convert_to_llm};

/// Details stored on a branch summary entry.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryDetails {
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
}

/// The result of generating a branch summary.
#[derive(Debug, Default, Clone)]
pub struct BranchSummaryResult {
    pub summary: Option<String>,
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
    pub aborted: bool,
    pub error: Option<String>,
    pub usage: Option<pa_types::ai::Usage>,
    /// The model that served the summary call: the caller persists it, so the
    /// cost fold bills the model that billed it, not the branch timeline.
    pub model: Option<(String, String)>,
}

/// Prepared summarization inputs.
#[derive(Debug, Default)]
pub struct BranchPreparation {
    pub messages: Vec<AgentMessage>,
    pub file_ops: FileOperations,
    pub total_tokens: u64,
}

/// Entry-path info between two tree positions.
#[derive(Debug, Default)]
pub struct CollectEntriesResult {
    pub entries: Vec<FileEntry>,
    pub common_ancestor_id: Option<String>,
}

fn parent_path(entries: &[FileEntry], leaf_id: &str) -> Vec<String> {
    let mut path = Vec::new();
    let mut current = Some(leaf_id.to_string());
    while let Some(id) = current {
        let Some(entry) = entries.iter().find(|entry| entry.id() == Some(id.as_str())) else {
            break;
        };
        path.push(id.clone());
        current = entry.parent_id().map(str::to_string);
    }
    path
}

/// Entries to summarize when navigating old-leaf -> target: the old path back
/// to (excluding) the common ancestor with the target path.
pub fn collect_entries_for_branch_summary(
    entries: &[FileEntry],
    old_leaf_id: Option<&str>,
    target_id: &str,
) -> CollectEntriesResult {
    let Some(old_leaf_id) = old_leaf_id else {
        return CollectEntriesResult::default();
    };
    let old_path: HashSet<String> = parent_path(entries, old_leaf_id).into_iter().collect();
    let target_path = parent_path(entries, target_id);
    let common_ancestor_id = target_path
        .iter()
        .rev()
        .find(|id| old_path.contains(*id))
        .cloned();
    let mut collected: Vec<FileEntry> = Vec::new();
    let mut current = Some(old_leaf_id.to_string());
    while let Some(id) = current {
        if Some(&id) == common_ancestor_id.as_ref() {
            break;
        }
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.id() == Some(id.as_str()))
            .cloned()
        else {
            break;
        };
        current = entry.parent_id().map(str::to_string);
        collected.push(entry);
    }
    collected.reverse();
    CollectEntriesResult {
        entries: collected,
        common_ancestor_id,
    }
}

/// The message an entry contributes to summarizer input (compaction entries
/// become their summary message; bookkeeping entries contribute nothing).
fn get_message_from_entry(entry: &FileEntry) -> Option<AgentMessage> {
    match entry {
        FileEntry::Message { message, .. } => match message {
            // Tool results stay attached to their assistant tool call.
            AgentMessage::ToolResult(_) => None,
            _ => Some(message.clone()),
        },
        FileEntry::CustomMessage { payload, .. } => {
            if payload.custom_type == "harness_digest"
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
                timestamp: super::super::session::timestamp_to_millis(entry.timestamp()),
                rest: serde_json::Map::default(),
            }))
        }
        FileEntry::BranchSummary { payload, .. } => Some(AgentMessage::BranchSummary(
            pa_types::session::BranchSummaryMessage {
                summary: payload.summary.clone(),
                from_id: payload.from_id.clone(),
                timestamp: super::super::session::timestamp_to_millis(entry.timestamp()),
            },
        )),
        FileEntry::Compaction { payload, .. } => {
            Some(AgentMessage::CompactionSummary(CompactionSummaryMessage {
                summary: payload.summary.clone(),
                tokens_before: payload.tokens_before,
                retained_message_count: None,
                custom_instructions: payload.custom_instructions.clone(),
                harness_digest: payload.harness_digest.clone(),
                harness_state_fingerprint: payload.harness_state_fingerprint.clone(),
                timestamp: super::super::session::timestamp_to_millis(entry.timestamp()),
            }))
        }
        _ => None,
    }
}

/// Prepare entries under a token budget: newest-to-oldest until the budget
/// is hit. File ops are collected from ALL entries (cumulative tracking).
#[must_use]
pub fn prepare_branch_entries(entries: &[FileEntry], token_budget: u64) -> BranchPreparation {
    prepare_branch_entries_with_refinements(entries, token_budget, /*enabled*/ true)
}

fn prepare_branch_entries_with_refinements(
    entries: &[FileEntry],
    token_budget: u64,
    enabled: bool,
) -> BranchPreparation {
    let mut file_ops = FileOperations::default();
    // Cumulative tracking from prior branch summaries (never hooked ones).
    for entry in entries {
        if let FileEntry::BranchSummary { payload, .. } = entry
            && payload.from_hook != Some(true)
            && let Some(details) = payload.details.clone()
            && let Ok(details) = serde_json::from_value::<BranchSummaryDetails>(details)
        {
            file_ops.read.extend(details.read_files);
            file_ops.edited.extend(details.modified_files);
        }
    }
    let mut messages: Vec<AgentMessage> = Vec::new();
    let mut total_tokens = 0u64;
    for entry in entries.iter().rev() {
        let Some(message) = get_message_from_entry(entry) else {
            continue;
        };
        // Disabled harness content must not consume budget or terminate selection.
        let message = if enabled {
            Some(message)
        } else {
            super::refinement_gate::without_refinements(vec![message])
                .into_iter()
                .next()
        };
        let Some(message) = message else {
            continue;
        };
        extract_file_ops_from_message(&message, &mut file_ops);
        let tokens = estimate_tokens(&message);
        if token_budget > 0 && total_tokens + tokens > token_budget {
            // Compaction/branch summaries squeeze in under 90% budget.
            let boundary = matches!(
                entry,
                FileEntry::Compaction { .. } | FileEntry::BranchSummary { .. }
            );
            if boundary && total_tokens < token_budget * 9 / 10 {
                messages.insert(0, message);
                total_tokens += tokens;
            }
            break;
        }
        messages.insert(0, message);
        total_tokens += tokens;
    }
    BranchPreparation {
        messages,
        file_ops,
        total_tokens,
    }
}

const BRANCH_SUMMARY_PREAMBLE: &str = "The user explored a different conversation branch before returning here.\nSummary of that exploration:\n\n";

const BRANCH_SUMMARY_PROMPT: &str = "Create a structured summary of this conversation branch for context when returning later.\n\nUse this EXACT format:\n\n## Goal\n[What was the user trying to accomplish in this branch?]\n\n## Constraints & Preferences\n- [Any constraints, preferences, or requirements mentioned]\n- [Or \"(none)\" if none were mentioned]\n\n## Progress\n### Done\n- [x] [Completed tasks/changes]\n\n### In Progress\n- [ ] [Work that was started but not finished]\n\n### Blocked\n- [Issues preventing progress, if any]\n\n## Outstanding Work\n- [Running subagents: name / task / status (recovery pointer: rlm.list_subagents())]\n- [Background bash handles: command / status (recovery: the [bash-done] notification; a lost handle cannot be re-awaited)]\n- [Active heartbeats and the goal: schedule / objective (recovery pointers: rlm_heartbeat.list() and goal.get())]\n- [Or \"(none)\" if nothing is in flight]\n\n## Key Decisions\n- **[Decision]**: [Brief rationale]\n\n## Next Steps\n1. [What should happen next to continue this work]\n\nKeep each section concise. Preserve exact file paths, function names, and error messages.";

/// Build the branch-summary request messages for the model.
#[must_use]
pub fn build_branch_summary_request(
    entries: &[FileEntry],
    token_budget: u64,
    custom_instructions: Option<&str>,
    replace_instructions: bool,
) -> (Vec<AgentMessage>, BranchPreparation) {
    build_branch_summary_request_with_refinements(
        entries,
        token_budget,
        custom_instructions,
        replace_instructions,
        /*enabled*/ true,
    )
}

fn build_branch_summary_request_with_refinements(
    entries: &[FileEntry],
    token_budget: u64,
    custom_instructions: Option<&str>,
    replace_instructions: bool,
    enabled: bool,
) -> (Vec<AgentMessage>, BranchPreparation) {
    let preparation = prepare_branch_entries_with_refinements(entries, token_budget, enabled);
    let messages = if preparation.messages.is_empty() {
        Vec::new()
    } else {
        let llm_messages = convert_to_llm(&preparation.messages);
        let conversation_text = serialize_conversation(&llm_messages);
        let instructions = match (replace_instructions, custom_instructions) {
            (true, Some(custom)) => custom.to_string(),
            (false, Some(custom)) => {
                format!("{BRANCH_SUMMARY_PROMPT}\n\nAdditional focus: {custom}")
            }
            _ => BRANCH_SUMMARY_PROMPT.to_string(),
        };
        let prompt_text =
            format!("<conversation>\n{conversation_text}\n</conversation>\n\n{instructions}");
        vec![AgentMessage::User(pa_types::ai::UserMessage {
            content: pa_types::ai::UserContent::Text(prompt_text),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })]
    };
    (messages, preparation)
}

/// Assemble the final summary text from a model response.
#[must_use]
pub fn finalize_branch_summary(
    response_text: &str,
    preparation: &BranchPreparation,
) -> BranchSummaryResult {
    let (read_files, modified_files) = compute_file_lists(&preparation.file_ops);
    let mut summary = format!("{BRANCH_SUMMARY_PREAMBLE}{response_text}");
    summary.push_str(&format_file_operations(&read_files, &modified_files));
    BranchSummaryResult {
        summary: Some(if summary.is_empty() {
            "No summary generated".to_string()
        } else {
            summary
        }),
        read_files,
        modified_files,
        aborted: false,
        error: None,
        usage: None,
        model: None,
    }
}

/// Options for one branch-summary generation run.
pub struct GenerateBranchSummaryOptions<'a> {
    pub model: &'a pa_types::ai::Model,
    pub api_key: Option<String>,
    pub custom_instructions: Option<&'a str>,
    /// Replace the default prompt instead of appending the custom focus.
    pub replace_instructions: bool,
    /// Tokens reserved for prompt + response (TS default 16384).
    pub reserve_tokens: u64,
    /// When present, the summary call resolves its model through the
    /// `auxiliaryModel` setting with a context-window fit check.
    pub auxiliary: Option<&'a super::auxiliary_model::AuxiliaryModelContext>,
    /// The owning conversation's id (TS `branch-summarization.ts` passes `sessionId`), so
    /// providers that route by conversation (opencode's `x-opencode-session`) accept the call.
    pub session_id: Option<&'a str>,
}

/// The default reserve budget.
pub const DEFAULT_BRANCH_RESERVE_TOKENS: u64 = 16_384;

/// The summarizer call cap.
const BRANCH_SUMMARY_MAX_TOKENS: u64 = 2048;

/// Estimate the context window the branch-summary request needs, using the
/// same entry-slicing budget and prompt builder as the wire call. The larger
/// of the request body and the reserve decides whether the auxiliary model
/// fits; a non-positive budget is treated as unlimited.
#[must_use]
pub fn estimate_branch_summary_request_tokens(
    entries: &[FileEntry],
    context_window: u64,
    reserve_tokens: u64,
    custom_instructions: Option<&str>,
    replace_instructions: bool,
) -> u64 {
    let window = if context_window > 0 {
        context_window
    } else {
        128_000
    };
    let token_budget = window.saturating_sub(reserve_tokens);
    let (request, _) = build_branch_summary_request(
        entries,
        token_budget,
        custom_instructions,
        replace_instructions,
    );
    if request.is_empty() {
        return reserve_tokens.saturating_add(1);
    }
    let system_prompt_tokens = (super::compaction_utils::SUMMARIZATION_SYSTEM_PROMPT
        .chars()
        .count() as u64)
        .div_ceil(4);
    let prompt_tokens = super::compact_session::summarizer_request_tokens(&request);
    (system_prompt_tokens + prompt_tokens + BRANCH_SUMMARY_MAX_TOKENS)
        .max(prompt_tokens.saturating_add(reserve_tokens))
}

/// Generate the abandoned-branch summary: prepare the entries under the
/// context budget, run the summarizer, and fold in the file-ops block.
pub async fn generate_branch_summary(
    entries: &[FileEntry],
    options: GenerateBranchSummaryOptions<'_>,
) -> BranchSummaryResult {
    let GenerateBranchSummaryOptions {
        model,
        api_key,
        custom_instructions,
        replace_instructions,
        reserve_tokens,
        auxiliary,
        session_id,
    } = options;
    // The branch summary runs with its own prompt prefix, so on the session model it
    // re-reads the whole branch — route it to the auxiliary model when its known window fits.
    // The fit check estimates the request the SESSION model would issue; the
    // routed model re-slices with its own window. The resolution reads
    // settings/models/auth, so it runs on the blocking pool.
    let (routed_model, api_key, summary_headers) = match auxiliary {
        Some(context) => {
            let required = estimate_branch_summary_request_tokens(
                entries,
                model.context_window,
                reserve_tokens,
                custom_instructions,
                replace_instructions,
            );
            let join = {
                let context = context.clone();
                let session_model = model.clone();
                let session_api_key = api_key.clone();
                tokio::task::spawn_blocking(move || {
                    super::auxiliary_model::resolve_auxiliary_model(
                        &context,
                        "branch summary",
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
                    model,
                    api_key.clone(),
                )
            });
            (routed.model, routed.api_key, routed.headers)
        }
        None => (model.clone(), api_key.clone(), None),
    };
    let model = &routed_model;
    let context_window = if model.context_window > 0 {
        model.context_window
    } else {
        128_000
    };
    let token_budget = context_window.saturating_sub(reserve_tokens);
    let enabled = match auxiliary {
        Some(context) => {
            let context = context.clone();
            tokio::task::spawn_blocking(move || {
                let settings =
                    crate::settings::SettingsManager::create(&context.cwd, &context.agent_dir);
                super::refinement_gate::enabled(Some(&settings))
            })
            .await
            .unwrap_or(false)
        }
        None => true,
    };
    let (request_messages, preparation) = build_branch_summary_request_with_refinements(
        entries,
        token_budget,
        custom_instructions,
        replace_instructions,
        enabled,
    );
    if request_messages.is_empty() {
        let (read_files, modified_files) = compute_file_lists(&preparation.file_ops);
        return BranchSummaryResult {
            summary: Some("No content to summarize".to_string()),
            read_files,
            modified_files,
            ..Default::default()
        };
    }
    let context = pa_types::ai::Context {
        system_prompt: Some(super::compaction_utils::SUMMARIZATION_SYSTEM_PROMPT.to_string()),
        messages: convert_to_llm(&request_messages)
            .into_iter()
            .filter_map(|message| match message {
                AgentMessage::User(user) => {
                    Some(pa_types::ai::Message::User(pa_types::ai::UserMessage {
                        content: user.content,
                        timestamp: user.timestamp,
                        rest: user.rest,
                    }))
                }
                _ => None,
            })
            .collect(),
        tools: None,
    };
    let mut stream_options =
        pa_ai::types::SimpleStreamOptions::from_base(pa_ai::types::StreamOptions {
            max_tokens: Some(BRANCH_SUMMARY_MAX_TOKENS),
            api_key,
            session_id: session_id.map(str::to_string),
            // One-off prompts ride SSE: they keep the conversation id (cache key, opencode routing)
            // but never take or replace the session's Codex WebSocket and its continuation.
            transport: Some(pa_ai::types::Transport::Sse),
            headers: summary_headers.map(|headers| headers.into_iter().collect()),
            ..Default::default()
        });
    stream_options.reasoning = pa_types::ai::minimum_reasoning(model);
    let response = match pa_ai::complete_simple(model, &context, Some(stream_options)).await {
        Ok(response) => response,
        Err(error) => {
            return BranchSummaryResult {
                error: Some(format!("{error:#}")),
                ..Default::default()
            };
        }
    };
    if response.stop_reason == pa_types::ai::StopReason::Aborted {
        return BranchSummaryResult {
            aborted: true,
            ..Default::default()
        };
    }
    if response.stop_reason == pa_types::ai::StopReason::Error {
        return BranchSummaryResult {
            error: Some(
                response
                    .error_message
                    .unwrap_or_else(|| "Summarization failed".to_string()),
            ),
            ..Default::default()
        };
    }
    let response_text = response
        .content
        .iter()
        .filter_map(|block| match block {
            pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut result = finalize_branch_summary(&response_text, &preparation);
    result.usage = (response.usage.total_tokens > 0).then_some(response.usage);
    result.model = Some((model.provider.clone(), model.id.clone()));
    result
}

/// The presentation message users see for a branch summary.
#[must_use]
pub fn branch_summary_presentation(summary: &str) -> String {
    format!("{BRANCH_SUMMARY_PREFIX}{summary}{BRANCH_SUMMARY_SUFFIX}")
}
