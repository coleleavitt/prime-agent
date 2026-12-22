use pa_types::sync::MutexExt;

use super::compact_session::CompactOutcome;
use super::{
    AgentMessage,
    AgentSession,
    FileEntry,
    SessionAgentMessage,
    TrailingAssistantFilter,
    compaction,
    compaction_trace,
    ipython_state,
    provider_adapter,
    rebuilt_loop_messages,
    session_message_to_loop,
    standard_message,
};

impl AgentSession {
    pub(crate) fn refinement_signal(&self) -> pa_agent::abort::AbortSignal {
        self.refinement_cancel.lock_or_recover().signal()
    }

    pub async fn latest_compaction_timestamp(&self) -> Option<u64> {
        let state = self.agent.state().await;
        state
            .messages
            .iter()
            .filter_map(|message| serde_json::to_value(message).ok())
            .filter_map(|value| serde_json::from_value::<SessionAgentMessage>(value).ok())
            .filter_map(|message| match message {
                SessionAgentMessage::CompactionSummary(summary) => Some(summary.timestamp),
                _ => None,
            })
            .max()
    }

    /// Whether an automatic threshold compaction is due at a turn boundary:
    /// the live loop context over the model's context window against the
    /// effective threshold; usage before the latest compaction never re-triggers.
    pub async fn auto_compaction_due(&self, model: &pa_types::ai::Model) -> bool {
        let state = self.agent.state().await;
        // The live loop context is the agent's message list (the same
        // JSON round-trip `compact` uses).
        let messages: Vec<SessionAgentMessage> = state
            .messages
            .iter()
            .filter_map(|message| serde_json::to_value(message).ok())
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect();
        compaction::threshold_compaction_due(
            &messages,
            model.context_window,
            // The live thinking level decides whether the request folds a
            // thinking budget on top of the base output budget.
            compaction::request_output_budget(
                model,
                provider_adapter::model_thinking_level(state.thinking_level),
            ),
            &self.compaction_settings(),
        )
    }

    /// Remove the trailing assistant message from the loop context, so a
    /// re-issued request does not re-send the failed turn's error message;
    /// [`TrailingAssistantFilter::ErrorOnly`] drops only an error assistant.
    pub async fn drop_trailing_assistant(&self, filter: TrailingAssistantFilter) {
        let state = self.agent.state().await;
        let mut messages = state.messages;
        let matches_filter = |message: &pa_agent::types::AgentMessage| {
            let Some(pa_agent::types::Message::Assistant(assistant)) = standard_message(message)
            else {
                return false;
            };
            match filter {
                TrailingAssistantFilter::Any => true,
                TrailingAssistantFilter::ErrorOnly => {
                    assistant.stop_reason == pa_agent::types::StopReason::Error
                }
            }
        };
        if messages.last().is_some_and(matches_filter) {
            messages.pop();
            self.agent.set_messages(messages).await;
        }
    }

    /// Drop the failed continuation pair from the live loop context: the
    /// trailing no-progress assistant row and the `goal_context` continuation
    /// row that drove it. A USER turn's corpse stays; only the live loop drops
    /// (like [`Self::drop_trailing_assistant`]).
    pub async fn drop_failed_goal_continuation(&self) {
        // The whole drop runs under ONE state lock (the atomic mutate): a
        // concurrent append cannot drop rows between the snapshot and replace.
        self.agent
            .mutate_messages(|messages| {
                // The failed assistant row: the LAST assistant, not the last row —
                // a trailing `provider_retry_outcome` disclosure must not hide
                // the pair from the cleanup.
                let Some(corpse_index) = messages
                    .iter()
                    .rposition(|message| standard_message(message).is_some())
                else {
                    return;
                };
                let Some(pa_agent::types::Message::Assistant(corpse)) =
                    messages.get(corpse_index).and_then(standard_message)
                else {
                    return;
                };
                let no_progress = corpse.stop_reason == pa_agent::types::StopReason::Error
                    || super::goal_driver::turn_produced_no_output(corpse);
                if !no_progress {
                    return;
                }
                // The driving continuation row sits under the corpse: scan backward
                // over Custom rows only — the first goal_context continuation row wins.
                let goal_context_row_at = messages[..corpse_index]
                    .iter()
                    .enumerate()
                    .rev()
                    .take_while(|(_, message)| {
                        matches!(message, pa_agent::types::AgentMessage::Custom(_))
                    })
                    .find(|(_, message)| {
                        let pa_agent::types::AgentMessage::Custom(custom) = message else {
                            return false;
                        };
                        custom
                            .payload
                            .get("customType")
                            .and_then(serde_json::Value::as_str)
                            == Some("goal_context")
                            && custom
                                .payload
                                .get("details")
                                .and_then(|details| details.get("kind"))
                                .and_then(serde_json::Value::as_str)
                                == Some("continuation")
                    })
                    .map(|(index, _)| index);
                let Some(context_index) = goal_context_row_at else {
                    return;
                };
                // Remove the later index first so the earlier one keeps its
                // position.
                messages.remove(corpse_index);
                messages.remove(context_index);
            })
            .await;
    }

    /// The last assistant message in the live loop context, in the session
    /// wire shape: trailing non-assistant rows are skipped.
    pub async fn last_assistant_message(&self) -> Option<SessionAgentMessage> {
        let state = self.agent.state().await;
        state.messages.iter().rev().find_map(|message| {
            let value = serde_json::to_value(message).ok()?;
            let message: SessionAgentMessage = serde_json::from_value(value).ok()?;
            matches!(message, SessionAgentMessage::Assistant(_)).then_some(message)
        })
    }

    /// Execute `/compact`: summarize the pre-cut prefix, persist the entry,
    /// and rebuild the loop context summary-first; a skip leaves the session
    /// untouched, an aborted run never commits. The installed features see
    /// it as a manual compaction (see [`Self::compact_with_trigger`]).
    ///
    /// # Errors
    ///
    /// Returns the abort error, or the summarizer/persist failure; a skip is a normal `Ok` outcome.
    pub async fn compact(
        &self,
        custom_instructions: Option<&str>,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        abort: Option<&pa_agent::abort::AbortSignal>,
    ) -> anyhow::Result<CompactOutcome> {
        self.compact_with_trigger(
            crate::features::CompactionTrigger::Manual,
            custom_instructions,
            model,
            api_key,
            abort,
        )
        .await
    }

    /// [`Self::compact`], started by `trigger`: the installed features add
    /// to the summary instructions before it runs
    /// ([`crate::features::SessionFeature::before_compaction`]) and see the
    /// committed summary after
    /// ([`crate::features::SessionFeature::after_compaction`]).
    ///
    /// # Errors
    ///
    /// Returns the abort error, or the summarizer/persist failure; a skip is a normal `Ok` outcome.
    pub async fn compact_with_trigger(
        &self,
        trigger: crate::features::CompactionTrigger,
        custom_instructions: Option<&str>,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        abort: Option<&pa_agent::abort::AbortSignal>,
    ) -> anyhow::Result<CompactOutcome> {
        let Some((context, _)) = self.feature_context.as_ref() else {
            return self
                .compact_now(custom_instructions, model, api_key, abort)
                .await;
        };
        let features = crate::features::installed();
        let observation = crate::features::CompactionObservation {
            trigger,
            custom_instructions: custom_instructions.map(str::to_string),
        };
        let instructions =
            crate::features::compaction_instructions(features, context, &observation).await;
        let outcome = self
            .compact_now(instructions.as_deref(), model, api_key, abort)
            .await?;
        if let CompactOutcome::Ran(run) = &outcome {
            crate::features::observe_compaction(
                features,
                context,
                &observation,
                &run.result.summary,
            );
        }
        Ok(outcome)
    }

    #[tracing::instrument(
        level = "info",
        name = "session.compact",
        skip_all,
        err(Display),
        fields(
            llm.provider = model.provider.as_str(),
            llm.model = model.id.as_str(),
            compact.skipped = tracing::field::Empty,
        )
    )]
    async fn compact_now(
        &self,
        custom_instructions: Option<&str>,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        abort: Option<&pa_agent::abort::AbortSignal>,
    ) -> anyhow::Result<CompactOutcome> {
        compaction_trace::trace(
            "compact.enter",
            &serde_json::json!({
                "customInstructions": custom_instructions.is_some(),
            }),
        );
        let started_at = std::time::Instant::now();
        let summary_delta = self.compaction_summary_sink.lock_or_recover().clone();
        let options = crate::session_engine::compact_session::CompactOptions {
            model: model.clone(),
            api_key,
            custom_instructions,
            settings: self.compaction_settings(),
            abort,
            // Captured per attempt inside `compaction_attempts`: a
            // conflict retry summarizes a new branch, and inputs captured
            // here would rank the abandoned branch's terms.
            harness_digest: None,
            auxiliary: self.auxiliary_model.as_ref(),
            summary_delta,
            semantic_edges: self.semantic_edges(),
            // Resolved per attempt in `compaction_attempts`.
            cache_prefix: None,
        };
        // The flight spans the attempts, the rebuilt-context replace, and
        // the kernel-state notice: every path here REPLACES the live loop
        // context, and the other replacers — `commit_refinement`'s
        // outcome push and `record_compaction_outcome`'s failure row —
        // take the same flight. A row pushed onto the context must not
        // interleave with the replace: it would duplicate in the rebuilt
        // view or vanish under it while staying durable either way.
        let _flight = self.compaction_flight.lock().await;
        let mut outcome = self.compaction_attempts(&options, started_at).await?;
        let skipped = matches!(outcome, CompactOutcome::Skipped(_));
        tracing::Span::current().record("compact.skipped", skipped);
        if skipped {
            compaction_trace::trace("compact.skipped", &serde_json::Value::Null);
            return Ok(outcome);
        }
        let rebuilt = {
            let session = self.session.lock().await;
            crate::session_engine::compact_session::rebuilt_context_after_compaction(&session)
        };
        let loop_messages: Vec<AgentMessage> = rebuilt_loop_messages(rebuilt);
        let rebuilt_message_count = loop_messages.len();
        self.agent.set_messages(loop_messages).await;
        // The summary replaced what the model read: its file reads (and the
        // session context row) are no longer in context.
        self.forget_file_reads();
        compaction_trace::trace(
            "compact.rebuilt_context",
            &serde_json::json!({ "messages": rebuilt_message_count }),
        );
        // A kernel that survived the compaction gets its persistence notice —
        // a durable `ipython_state` row that also keeps a back-to-back second
        // `/compact` preparing (update mode) instead of skipping.
        let kernel_state = match self.kernel_state.as_ref() {
            Some(probe) => {
                ipython_state::sync_after_compaction(probe.as_ref(), &self.session, &self.agent)
                    .await?
            }
            None => None,
        };
        let notice_landed = kernel_state.is_some();
        if let CompactOutcome::Ran(run) = &mut outcome {
            run.ipython_state = kernel_state;
        }
        compaction_trace::trace(
            "compact.returned",
            &serde_json::json!({
                "notice": notice_landed,
            }),
        );
        Ok(outcome)
    }

    /// The PREPARE -> SUMMARIZE -> COMMIT loop: prepare under the session
    /// lock, summarize with no lock held (mid-window appends chain onto
    /// the leaf and ride the retained tail), then commit under the lock —
    /// a structural conflict retries from PREPARE, an aborted run stops.
    async fn compaction_attempts(
        &self,
        options: &crate::session_engine::compact_session::CompactOptions<'_>,
        started_at: std::time::Instant,
    ) -> anyhow::Result<CompactOutcome> {
        /// The conflict-retry bound: a branch that keeps changing under
        /// the compaction fails instead of re-summarizing forever.
        const MAX_COMPACTION_ATTEMPTS: usize = 3;
        for _ in 0..MAX_COMPACTION_ATTEMPTS {
            let mut attempt = {
                let session = self.session.lock().await;
                match crate::session_engine::compact_session::prepare_attempt(&session, options) {
                    Ok(attempt) => attempt,
                    Err(skip) => return Ok(CompactOutcome::Skipped(skip.user_message())),
                }
            };
            // The digest ranks the branch THIS attempt summarizes: a
            // conflict retry prepares a new tree, and inputs captured
            // once before the loop would rank the abandoned branch's
            // terms. The capture takes the session lock itself, so it
            // runs off the prepare hold.
            if !self.harness_refinements_enabled() {
                attempt.history = super::refinement_gate::without_refinements(attempt.history);
                attempt.turn_prefix_messages =
                    super::refinement_gate::without_refinements(attempt.turn_prefix_messages);
            }
            let digest_inputs = self.harness_digest_inputs().await;
            compaction_trace::trace("compact.digest_captured", &serde_json::Value::Null);
            // The live conversation THIS attempt summarizes (a conflict retry
            // continues the newer one).
            let cache_prefix = self.cache_prefix_request(options).await;
            let attempt_options = crate::session_engine::compact_session::CompactOptions {
                model: options.model.clone(),
                api_key: options.api_key.clone(),
                custom_instructions: options.custom_instructions,
                settings: options.settings,
                abort: options.abort,
                harness_digest: digest_inputs,
                auxiliary: options.auxiliary,
                summary_delta: options.summary_delta.clone(),
                semantic_edges: options.semantic_edges.clone(),
                cache_prefix,
            };
            let summaries = UncommittedSummaries {
                store: std::sync::Arc::clone(&self.usage_store),
                session_id: self.session_id().await,
                bill: crate::session_engine::compact_session::SummaryBill::default(),
            };
            let summarized = crate::session_engine::compact_session::summarize_attempt(
                &attempt,
                &attempt_options,
                &summaries.bill,
            )
            .await;
            let mut prepared = match summarized {
                Ok(prepared) => prepared,
                Err(error) => {
                    // A failed or aborted attempt's resolved calls land before the error returns.
                    self.record_model_usage(summaries.bill.take()).await;
                    return Err(error);
                }
            };
            // A toggle during the summarizer request must not re-inject the captured digest.
            if !self.harness_refinements_enabled() {
                prepared.entry.harness_digest = None;
                prepared.entry.harness_state_fingerprint = None;
            }
            let committed = {
                let mut session = self.session.lock().await;
                crate::session_engine::compact_session::commit_attempt(
                    &mut session,
                    &mut attempt,
                    &prepared,
                    options.abort,
                )
            };
            let committed = match committed {
                Ok(committed) => committed,
                Err(error) => {
                    self.record_model_usage(summaries.bill.take()).await;
                    return Err(error);
                }
            };
            if committed {
                // The committed row carries the attempt's calls.
                summaries.bill.take();
                return Ok(CompactOutcome::Ran(Box::new(
                    crate::session_engine::compact_session::CompactRun {
                        result: prepared.result,
                        entry: prepared.entry,
                        duration_ms: started_at.elapsed().as_millis() as u64,
                        ipython_state: None,
                    },
                )));
            }
            // A structural conflict retries from PREPARE: the discarded calls
            // land first, so the retry builds on their row.
            self.record_model_usage(summaries.bill.take()).await;
            pa_agent::abort::throw_if_aborted_signal(options.abort)?;
        }
        Err(anyhow::anyhow!(
            "compaction retried {MAX_COMPACTION_ATTEMPTS} times while the branch kept changing; try again"
        ))
    }

    /// The cache-prefix summary request over the live loop context, when
    /// it applies: `compaction.cachePrefix` is on, the engine wired the
    /// seam, no `auxiliaryModel` routes summaries elsewhere, no image route
    /// is armed, and the live context plus the summary fits the window
    /// (an overflow compaction never resends what overflowed).
    async fn cache_prefix_request(
        &self,
        options: &crate::session_engine::compact_session::CompactOptions<'_>,
    ) -> Option<std::sync::Arc<super::compaction_cache_prefix::CachePrefixRequest>> {
        if !options.settings.cache_prefix || self.agent.model_override().is_some() {
            return None;
        }
        let seam = self.compaction_cache_prefix.lock_or_recover().clone()?;
        if let Some(context) = options.auxiliary {
            let context = context.clone();
            let routed_elsewhere = tokio::task::spawn_blocking(move || {
                crate::settings::SettingsManager::create(&context.cwd, &context.agent_dir)
                    .get_auxiliary_model()
                    .is_some_and(|selector| !selector.trim().is_empty())
            })
            .await
            .unwrap_or(true);
            if routed_elsewhere {
                return None;
            }
        }
        let state = self.agent.state().await;
        let messages: Vec<SessionAgentMessage> = state
            .messages
            .iter()
            .filter_map(|message| serde_json::to_value(message).ok())
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect();
        let window = options.model.context_window;
        let needed = compaction::estimate_context_tokens(&messages)
            .tokens
            .saturating_add(
                crate::session_engine::compact_session::summary_completion_budget(
                    options.settings.reserve_tokens,
                ),
            )
            .saturating_add(
                (super::compaction_cache_prefix::summary_turn_text(options.custom_instructions)
                    .len() as u64)
                    .div_ceil(4),
            );
        if window > 0 && needed > window {
            compaction_trace::trace(
                "compact.cache_prefix_skipped",
                &serde_json::json!({ "needed": needed, "window": window }),
            );
            return None;
        }
        super::compaction_cache_prefix::CachePrefixRequest::from_live(&seam, &state)
            .await
            .ok()
            .map(std::sync::Arc::new)
    }

    /// Record an unsuccessful compaction outcome: append the durable
    /// `compaction_outcome` row and push it onto the live loop context. The
    /// row is a user-facing disclosure, never model context (`convert_to_llm` drops it).
    ///
    /// # Errors
    ///
    /// Returns an error when the row cannot be appended or surfaced;
    /// it is retained in memory either way.
    pub async fn record_compaction_outcome(
        &self,
        reason: crate::session_engine::messages::CompactionOutcomeReason,
        outcome: crate::session_engine::messages::CompactionOutcomeKind,
        content: &str,
    ) -> anyhow::Result<pa_types::session::CustomMessage> {
        // The same flight as the other live-context replacers: the push
        // below read-modify-writes the live context, and a replace
        // interleaving it would roll the pushed row — or the replace —
        // back.
        let _flight = self.compaction_flight.lock().await;
        let row = crate::session_engine::messages::create_compaction_outcome_message(
            content, reason, outcome,
        );
        {
            let mut session = self.session.lock().await;
            let (_, write_error) = session.append_custom_message_retained(
                &row.custom_type,
                row.content.clone(),
                row.display,
                row.details.clone(),
            );
            if let Some(error) = write_error {
                eprintln!("pa-core: compaction outcome row not persisted: {error}");
            }
        }
        if let Some(loop_message) =
            session_message_to_loop(&SessionAgentMessage::Custom(row.clone()))
        {
            let state = self.agent.state().await;
            let mut messages = state.messages;
            messages.push(loop_message);
            self.agent.set_messages(messages).await;
        }
        Ok(row)
    }

    /// Rebuild the live loop context from a durable branch: the session adopts
    /// the branch entries, and the agent's message list rebuilds from the state.
    ///
    /// # Errors
    ///
    /// Returns an error when the post-navigation history cannot be read.
    pub async fn rebuild_branch_context(
        &self,
        branch_entries: Vec<FileEntry>,
    ) -> anyhow::Result<()> {
        let rebuilt = {
            let mut session = self.session.lock().await;
            session.adopt_entries(branch_entries);
            crate::session_engine::compact_session::rebuilt_context_after_compaction(&session)
        };
        self.agent
            .set_messages(rebuilt_loop_messages(rebuilt))
            .await;
        self.forget_file_reads();
        // The moved branch carries its own `/context-limit` state.
        self.restore_context_limit_from_branch().await;
        // The first-turn digest rides the first prompt's turn, so a branch
        // rebuilt to before it has none, and a harness rolled back with the
        // move leaves the branch's digest stale: the next admitted turn
        // carries a digest unless the rebuilt context's newest one matches
        // the harness state then.
        self.digest_pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some((context, _)) = &self.feature_context {
            let messages = self.agent.state().await.messages;
            crate::features::observe_branch_change(
                crate::features::installed(),
                context,
                &messages,
            );
        }
        Ok(())
    }
}

/// One compaction attempt's summarizer spend until it commits. A commit takes
/// the bill (the compaction row carries those calls); a conflict, failure, or
/// abort records it as a `compaction_discarded` `model_usage` row before
/// `compaction_attempts` moves on. What is left when this drops belongs to a
/// compaction future the caller dropped mid-flight, recorded from here, in
/// the session the attempt started in.
struct UncommittedSummaries {
    store: std::sync::Arc<dyn super::rlm_usage::RlmChildUsageStore>,
    session_id: String,
    bill: crate::session_engine::compact_session::SummaryBill,
}

impl Drop for UncommittedSummaries {
    fn drop(&mut self) {
        let Some(usage) = self.bill.take() else {
            return;
        };
        // A drop cannot await the append, and a dropped compaction future
        // leaves no caller to await it.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let store = std::sync::Arc::clone(&self.store);
        let session_id = std::mem::take(&mut self.session_id);
        runtime.spawn(async move {
            if let Err(error) = store.append_model_usage(session_id, usage).await {
                eprintln!("pa-core: model usage row not persisted: {error}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pa_types::ai::{UserContent, UserMessage};
    use pa_types::session::{AgentMessage, FileEntry};

    use crate::refinement::HarnessScope;
    use crate::refinement::executor::{RefineOptions, RefinementPlan, apply_refinement_plan};
    use crate::refinement::planner::{RefinementEdit, RefinementProposal};
    use crate::session::manager::SessionManager;
    use crate::session_engine::AgentSession;
    use crate::session_engine::harness_digest::HarnessDigestContext;
    use crate::session_engine::headless::HARNESS_DIGEST_CUSTOM_TYPE;

    fn digest_rows(messages: &[pa_agent::types::AgentMessage]) -> usize {
        messages
            .iter()
            .filter(|message| {
                matches!(message, pa_agent::types::AgentMessage::Custom(custom)
                    if custom.payload["customType"] == HARNESS_DIGEST_CUSTOM_TYPE)
            })
            .count()
    }

    /// A rebuild to before the first prompt (where the first-turn digest
    /// rides), or onto any branch without a current digest, re-arms the
    /// delivery: the next turn carries the digest, once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_rebuild_re_arms_the_harness_digest() {
        let root = tempfile::tempdir().expect("tempdir");
        let global_dir = root.path().join("agent").join("harness");
        crate::refinement::update_harness_state(&global_dir, HarnessScope::Global, |state| {
            apply_refinement_plan(
                state,
                RefinementPlan {
                    proposal: RefinementProposal {
                        summary: "lesson".to_string(),
                        rationale: "test".to_string(),
                        expected_outcome: "test".to_string(),
                        edits: vec![RefinementEdit {
                            action: Some(crate::refinement::RefinementAction::Create),
                            kind: Some(crate::refinement::RefinementKind::Memory),
                            id: Some("lesson".to_string()),
                            title: Some("lesson".to_string()),
                            content: Some("Run the gates before reporting.".to_string()),
                            ..RefinementEdit::default()
                        }],
                    },
                    id: "refine_20261201080000000".to_string(),
                    rollback_of: None,
                    rollback_scope: Some(HarnessScope::Global),
                },
                &RefineOptions {
                    global: true,
                    instructions: None,
                    rollback_id: None,
                    package_state: None,
                    corrections: Vec::new(),
                    agent_dir: None,
                },
                None,
                false,
            )
        })
        .expect("global memory");
        let agent = Arc::new(pa_agent::agent::Agent::new(
            pa_agent::agent::AgentOptions::default(),
        ));
        let session = AgentSession::from_session_arc(
            agent,
            Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
                root.path(),
            ))),
            Vec::new(),
            Some(HarnessDigestContext {
                global_dir,
                ..HarnessDigestContext::default()
            }),
        )
        .await
        .expect("session");

        session
            .rebuild_branch_context(Vec::new())
            .await
            .expect("rewind to the first prompt");
        assert!(
            session
                .digest_pending
                .load(std::sync::atomic::Ordering::SeqCst)
        );
        assert!(
            session
                .pending_digest_prompt_row()
                .await
                .expect("digest")
                .is_some()
        );

        let mut history = SessionManager::in_memory(root.path());
        history
            .append_message(AgentMessage::User(UserMessage {
                content: UserContent::Text("first".to_string()),
                timestamp: 1,
                rest: serde_json::Map::default(),
            }))
            .expect("user row");
        let branch: Vec<FileEntry> = history
            .retained_entries()
            .iter()
            .filter(|entry| !matches!(entry, FileEntry::Header { .. }))
            .cloned()
            .collect();
        session
            .rebuild_branch_context(branch)
            .await
            .expect("rebuild");
        let row = session
            .pending_digest_prompt_row()
            .await
            .expect("digest")
            .expect("a branch without the digest gets one with its next turn");
        assert_eq!(digest_rows(&[row]), 1);
        assert!(
            session
                .pending_digest_prompt_row()
                .await
                .expect("digest")
                .is_none(),
            "delivered once"
        );
    }
}
