use super::slash_commands::parse_session_command;
use super::{
    AgentSession,
    PromptOptions,
    PromptOutcome,
    SessionAgentMessage,
    SessionSlashCommand,
    StreamingBehavior,
    session_message_to_loop,
    user_prompt_message,
};

/// The custom type of the hidden row carrying installed features' prompt
/// context.
pub const FEATURE_CONTEXT_CUSTOM_TYPE: &str = "feature_context";

impl AgentSession {
    /// Submit a prompt. Session commands (compact/refine/goal/autonomous)
    /// are recognized before admission and never reach the model.
    ///
    /// # Errors
    ///
    /// The underlying prompt admission error (see [`AgentSession::prompt_with_images`]).
    pub async fn prompt(
        &self,
        text: &str,
        options: PromptOptions,
    ) -> anyhow::Result<PromptOutcome> {
        self.prompt_with_images(text, Vec::new(), options).await
    }

    /// The injected turn's prompt messages (TS `_promptInjectedMessage`'s
    /// prepared rows): the injected custom row, then any next-turn rows
    /// parked on the session, then the hidden rows (the session context and
    /// reminders, the pending first-turn digest row, plan mode's row). The
    /// dispatch-time routing decision fires for every dispatched turn (TS
    /// `_startPreparedTurnActions` runs it per prepared turn action): an
    /// injected row never carries images, so it clears a route left
    /// behind by the previous dispatched turn.
    pub(super) async fn injected_prompt_messages(
        &self,
        message: &pa_types::session::CustomMessage,
    ) -> anyhow::Result<Vec<pa_agent::types::AgentMessage>> {
        self.note_turn_origin(crate::features::TurnOrigin::of_custom_row(
            &message.custom_type,
        ));
        let custom_row = session_message_to_loop(&SessionAgentMessage::Custom(message.clone()))
            .ok_or_else(|| anyhow::anyhow!("injected custom message conversion failed"))?;
        // The dispatch-time routing fires for every dispatched turn; injected
        // rows do not re-run the route decision (a goal objective start's
        // images ride the row's content and the row runs on the session's
        // model), so a route left by the previous turn clears here.
        self.apply_image_model_routing(&[], &[]).await?;
        // The injected row first, then the next-turn and hidden rows: the
        // order the daemon worker's durable file holds them
        // (`context_rows::JOURNALED_TURN_ROW_TYPES`).
        let mut prompt_messages = vec![custom_row];
        prompt_messages.extend(self.take_next_turn_rows("injected_prompt").await);
        prompt_messages.extend(self.context_turn_rows().await);
        if let Some(digest_row) = self.pending_digest_prompt_row().await? {
            prompt_messages.push(digest_row);
        }
        prompt_messages.extend(self.plan_mode_context_row());
        Ok(prompt_messages)
    }

    /// The idle-session admission probe the injected paths share: a busy
    /// session refuses with the plain-prompt error (TS `_isBusyForSessionInput`).
    async fn refuse_if_busy(&self) -> anyhow::Result<()> {
        if self.agent.state().await.is_streaming {
            anyhow::bail!(
                "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
            );
        }
        Ok(())
    }

    /// Admit an injected custom message as the turn's prompt and wait for
    /// the whole run (TS `_promptInjectedMessage` -> `agent.prompt`):
    /// the loop context and the transcript hold ONE representation of the
    /// turn — the custom row itself, appended by the loop's `message_end`
    /// — while the provider request carries its user-role view (the
    /// loop-boundary `convert_to_llm` conversion, TS `convertToLlm`). The
    /// injected content is never template-expanded or command-parsed (TS
    /// injected turns skip `_normalizeSubmission`).
    ///
    /// # Errors
    ///
    /// Error when the session is busy, the digest capture fails, or the
    /// agent rejects the prompt.
    pub async fn prompt_injected_message(
        &self,
        message: &pa_types::session::CustomMessage,
    ) -> anyhow::Result<PromptOutcome> {
        let admission = self.terminal_admission.lock().await;
        self.refuse_if_busy().await?;
        let prompt_messages = self.injected_prompt_messages(message).await?;
        let agent_admission = self.agent.admission().await;
        let turn = self
            .agent
            .admit_prompt_or_busy(pa_agent::agent::AgentPromptInput::Messages(prompt_messages))?;
        drop(agent_admission);
        drop(admission);
        turn.settle().await?;
        Ok(PromptOutcome::Prompt)
    }

    /// The admission-only variant (TS `acceptAgentMessagePrompt` with
    /// `returnAfterAccepted: true`): admit the injected custom row as its
    /// own turn and return once the run registers — the turn settles on
    /// its own and its events follow through the subscriptions. Agent
    /// messages and RLM terminal notices deliver through this path so a
    /// sender never waits out the receiver's model turn.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is already busy, when the pending
    /// digest row cannot be captured, or when the run refuses to start
    /// after admission; a failure after the run registers rides the
    /// events, not this result.
    pub async fn prompt_injected_message_until_accepted(
        &self,
        message: &pa_types::session::CustomMessage,
    ) -> anyhow::Result<PromptOutcome> {
        let _admission = self.terminal_admission.lock().await;
        self.refuse_if_busy().await?;
        let prompt_messages = self.injected_prompt_messages(message).await?;
        let _agent_admission = self.agent.admission().await;
        self.agent
            .admit_prompt_or_busy(pa_agent::agent::AgentPromptInput::Messages(prompt_messages))?;
        Ok(PromptOutcome::Prompt)
    }

    /// Admit an ordinary injected custom row as an idle turn or steering
    /// while busy. Unlike terminal notices, its `MessageEnd` remains the
    /// ordinary persistence writer. The shared session admission lock
    /// orders it against durable notice admission and user input.
    pub(crate) async fn admit_injected_or_steer(
        &self,
        message: &pa_types::session::CustomMessage,
    ) -> anyhow::Result<pa_agent::admission::AdmitStatus> {
        let _admission = self.terminal_admission.lock().await;
        let messages = self.injected_prompt_messages(message).await?;
        Ok(self.agent.admit_or_enqueue(messages))
    }

    /// Classify a prompt as a session command without admitting it (the same
    /// expansion-plus-grammar parse `prompt` applies). Pre-turn compaction
    /// arms stay off the session-command path (TS never reaches `_prepareForCommit`).
    pub fn classify_session_command(&self, text: &str) -> Option<SessionSlashCommand> {
        let normalized = crate::skills::expand_prompt_template(text, &self.prompt_templates);
        parse_session_command(&self.slash_commands, &normalized)
    }

    /// Prompt with images attached (the ACP prompt-capability path). Busy
    /// sessions queue the text and images together as one follow-up batch,
    /// so an admitted prompt never loses its images to a queue race.
    ///
    /// # Errors
    ///
    /// Error when the prompt fails validation, the session is busy, or the
    /// agent rejects the turn.
    pub async fn prompt_with_images(
        &self,
        text: &str,
        images: Vec<pa_agent::types::ImageContent>,
        options: PromptOptions,
    ) -> anyhow::Result<PromptOutcome> {
        let expand = options.expand_prompt_templates.unwrap_or(true);
        // TS `_finishSubmissionNormalization` order: skill commands expand first, prompt templates
        // second; both are gated by the same policy flag.
        let (skill_expanded, used_skill) = if expand {
            self.expand_user_skill_command(text).await
        } else {
            (text.to_string(), false)
        };
        let normalized = if expand {
            crate::skills::expand_prompt_template(&skill_expanded, &self.prompt_templates)
        } else {
            skill_expanded.clone()
        };

        if let Some(command) = parse_session_command(&self.slash_commands, &normalized) {
            return Ok(PromptOutcome::SessionCommand(command));
        }
        // A Claude Code command's shell blocks run only now, once the text is
        // known to be a prompt (classification above never runs them).
        if expand
            && crate::skills::is_claude_command(&skill_expanded, &self.prompt_templates)
            && let Some(telemetry) = &self.skill_telemetry
        {
            telemetry.note_custom_command_used();
        }
        let normalized = if expand {
            let cwd = self.session.lock().await.get_cwd().to_path_buf();
            crate::skills::expand_prompt_template_with_shell(
                &skill_expanded,
                &self.prompt_templates,
                &cwd,
            )
            .await
        } else {
            normalized
        };

        let admission = self.terminal_admission.lock().await;
        let state = self.agent.state().await;
        let busy = state.is_streaming;
        // The `skill_use_count` session counter counts at the admission
        // seam: an admitted user turn whose text IS a skill block counts
        // once. A pre-expanded block (the daemon emits the accepted row
        // before admission) counts here too — the block parse carries the
        // skill identity.
        let skill_used = used_skill
            || pa_types::skill_blocks::parse_skill_block(&normalized).is_some_and(|block| {
                self.command_skills()
                    .iter()
                    .any(|skill| skill.name == block.name)
            });
        if skill_used && let Some(telemetry) = &self.skill_telemetry {
            telemetry.note_skill_used();
        }
        if busy && options.streaming_behavior.is_none() {
            anyhow::bail!(
                "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
            );
        }
        // User messages persist through the loop's `message_end` event
        // (matching TS `_processAgentEvent`); appending here too would
        // double-persist.

        // Installed features review the prompt before it is queued or run:
        // a refusal never reaches the model, and their context follows it.
        let feature_row = self.feature_prompt_row(&normalized).await?;
        let ultracode_rows = self.ultracode_rows(text).await;
        // A prompt queued behind a running turn joins it (or the next run)
        // unattended, whoever typed it.
        self.note_turn_origin(if busy {
            crate::features::TurnOrigin::Queued
        } else {
            options
                .origin
                .unwrap_or(crate::features::TurnOrigin::Program)
        });
        if busy {
            // The prompt first, its hidden rows after it, as an idle turn
            // carries them (`context_rows::JOURNALED_TURN_ROW_TYPES`).
            let mut rows = vec![user_prompt_message(&normalized, &images)];
            rows.extend(ultracode_rows);
            rows.extend(feature_row);
            let message: pa_agent::agent::AgentMessageBatch = if rows.len() == 1 {
                rows.remove(0).into()
            } else {
                rows.into()
            };
            match options.streaming_behavior {
                Some(StreamingBehavior::Steer) => self.agent.steer(message),
                Some(StreamingBehavior::FollowUp) => self.agent.follow_up(message),
                None => unreachable!("busy without a streaming behavior errors above"),
            }
        } else {
            // The dispatch-time image-model routing decision: an
            // image-attaching batch routes to the host's configured image
            // model or fails with the actionable refusal, never silently
            // downgrading the images to placeholders.
            self.apply_image_model_routing(&images, &options.batch)
                .await?;
            // The turn's prompt messages: its user rows first (the primary,
            // then each batched action's row), then the rows queued for the
            // next turn, then the hidden rows the harness adds: the session
            // context (full on the first turn, a delta after) and the due
            // reminders, the deferred first-turn harness digest, plan mode,
            // ultracode, and the features' context about the prompt
            // (Claude Code's attachments after the user turn). See
            // `context_rows::JOURNALED_TURN_ROW_TYPES`.
            let mut prompt_messages = vec![user_prompt_message(&normalized, &images)];
            // Each batched action contributes its user row after the
            // primary, through the same admission normalization (TS
            // normalizes each submission at queue time; this engine
            // normalizes every row at the shared admission).
            for row in &options.batch {
                let row_text = if expand {
                    let (skill_expanded, _) = self.expand_user_skill_command(&row.text).await;
                    let cwd = self.session.lock().await.get_cwd().to_path_buf();
                    crate::skills::expand_prompt_template_with_shell(
                        &skill_expanded,
                        &self.prompt_templates,
                        &cwd,
                    )
                    .await
                } else {
                    row.text.clone()
                };
                prompt_messages.push(user_prompt_message(&row_text, &row.images));
            }
            prompt_messages.extend(self.take_next_turn_rows("prompt_with_images").await);
            prompt_messages.extend(self.context_turn_rows().await);
            if let Some(digest_row) = self.pending_digest_prompt_row().await? {
                prompt_messages.push(digest_row);
            }
            prompt_messages.extend(self.plan_mode_context_row());
            prompt_messages.extend(ultracode_rows);
            prompt_messages.extend(feature_row);
            // A refinement committing at the idle boundary holds the agent's
            // admission: the prompt waits it out instead of reading busy.
            let agent_admission = self.agent.admission().await;
            let claimed =
                self.agent
                    .admit_prompt_or_busy(pa_agent::agent::AgentPromptInput::Messages(
                        prompt_messages.clone(),
                    ));
            drop(agent_admission);
            let turn = match claimed {
                Ok(turn) => Some(turn),
                Err(error)
                    if error
                        .downcast_ref::<pa_agent::admission::AgentBusyRefusal>()
                        .is_some() =>
                {
                    // An unrelated direct agent admission took the run
                    // slot before this session action. The losing item is
                    // still owned by this caller; queue or refuse according
                    // to the original streaming behavior, without dropping
                    // the pending first-turn rows.
                    if let Some(behavior) = options.streaming_behavior {
                        let batch = pa_agent::agent::AgentMessageBatch::Batch(prompt_messages);
                        match behavior {
                            StreamingBehavior::Steer => self.agent.steer(batch),
                            StreamingBehavior::FollowUp => self.agent.follow_up(batch),
                        }
                        None
                    } else {
                        anyhow::bail!(
                            "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
                        );
                    }
                }
                Err(error) => {
                    if !self.agent.state().await.is_streaming
                        && let Some(router) = self.image_model_router.as_ref()
                    {
                        (router.swap_target)(None);
                        self.agent.set_model_override(None);
                    }
                    return Err(error);
                }
            };
            drop(admission);
            if let Some(turn) = turn
                && !options.return_after_accepted
            {
                turn.settle().await?;
            }
        }
        Ok(PromptOutcome::Prompt)
    }

    /// Install the session context and reminder rows (the engine wiring).
    pub fn set_context_rows(
        &mut self,
        rows: std::sync::Arc<super::context_rows::SessionContextRows>,
    ) {
        self.context_rows = Some(rows);
    }

    /// The installed context rows, if any.
    #[must_use]
    pub fn context_rows(&self) -> Option<&std::sync::Arc<super::context_rows::SessionContextRows>> {
        self.context_rows.as_ref()
    }

    /// The context and reminder rows an admitted turn carries after its
    /// input rows.
    async fn context_turn_rows(&self) -> Vec<pa_agent::types::AgentMessage> {
        let Some(rows) = self.context_rows.as_ref() else {
            return Vec::new();
        };
        let messages = self.agent.state().await.messages;
        rows.turn_start_messages(messages).await
    }

    /// Forget the files the model read (its context no longer holds them).
    pub(super) fn forget_file_reads(&self) {
        if let Some(rows) = self.context_rows.as_ref() {
            rows.reminders().files().clear();
        }
    }

    /// Install the session's plan-mode switch (the engine wiring).
    pub fn set_plan_mode_switch(&mut self, mode: super::plan_mode::PlanModeSwitch) {
        self.plan_mode = Some(mode);
    }

    /// Install the session's ultracode state (the engine wiring shares it
    /// with the steering fold).
    pub fn set_ultracode_state(&mut self, state: std::sync::Arc<super::ultracode::UltracodeState>) {
        self.ultracode = state;
    }

    /// The session's ultracode state, restored from the branch's newest
    /// `ultracode_change` row on first use.
    pub async fn ultracode(&self) -> &std::sync::Arc<super::ultracode::UltracodeState> {
        if self.ultracode.needs_restore() {
            let recorded = self.session.lock().await.ultracode_mode();
            self.ultracode.restore(recorded);
        }
        &self.ultracode
    }

    /// The ultracode reminder rows one admitted user turn carries (the
    /// keyword is detected on the text as typed, before expansion).
    async fn ultracode_rows(&self, typed: &str) -> Vec<pa_agent::types::AgentMessage> {
        self.ultracode()
            .await
            .turn_rows(typed)
            .into_iter()
            .filter_map(|row| session_message_to_loop(&SessionAgentMessage::Custom(row)))
            .collect()
    }

    /// Route admitted prompts through the installed features (the engine
    /// wiring; only when a feature is installed).
    pub fn set_feature_context(
        &mut self,
        context: std::sync::Arc<crate::features::SessionFeatureContext>,
        notes: crate::features::FeatureNotes,
    ) {
        self.feature_context = Some((context, notes));
    }

    /// Record what put the session's run in motion for the installed
    /// features (nothing without them).
    fn note_turn_origin(&self, origin: crate::features::TurnOrigin) {
        if let Some((context, _)) = self.feature_context.as_ref() {
            crate::features::set_session_turn_origin(&context.session_id, origin);
        }
    }

    /// The installed features' answer for a prompt this session is admitting:
    /// `Ok` with the hidden context row the turn carries after the prompt
    /// (`None` without one), `Err` when a feature refuses the prompt.
    async fn feature_prompt_row(
        &self,
        prompt: &str,
    ) -> anyhow::Result<Option<pa_agent::types::AgentMessage>> {
        let Some((context, notes)) = self.feature_context.as_ref() else {
            return Ok(None);
        };
        match crate::features::review_prompt(crate::features::installed(), context, notes, prompt)
            .await
        {
            crate::features::PromptDecision::Block(reason) => {
                anyhow::bail!("The prompt was refused: {reason}")
            }
            crate::features::PromptDecision::Continue { context: None } => Ok(None),
            crate::features::PromptDecision::Continue {
                context: Some(text),
            } => Ok(session_message_to_loop(&SessionAgentMessage::Custom(
                super::plan_mode::hidden_row(FEATURE_CONTEXT_CUSTOM_TYPE, &text),
            ))),
        }
    }

    /// The plan-mode context row an admitted turn carries while plan mode is
    /// on (a conversation row, never a system-prompt change).
    fn plan_mode_context_row(&self) -> Option<pa_agent::types::AgentMessage> {
        self.plan_mode
            .as_ref()
            .filter(|mode| mode.is_enabled())
            .and_then(|_| {
                session_message_to_loop(&SessionAgentMessage::Custom(
                    super::plan_mode::plan_mode_context_row(),
                ))
            })
    }

    /// Drop queued rows of one custom type (a re-enabled plan mode
    /// withdraws its pending "plan mode off" notice).
    pub fn withdraw_next_turn_rows(&self, custom_type: &str) {
        let mut rows = self
            .pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = rows.len();
        rows.retain(|row| row.custom_type != custom_type);
        let removed = before - rows.len();
        drop(rows);
        if removed > 0 {
            let session_id = self
                .session
                .try_lock()
                .map(|session| session.get_session_id().to_string())
                .unwrap_or_default();
            tracing::info!(
                session_id,
                custom_type,
                removed,
                "kernel.restore_notice.withdrawn"
            );
        }
    }

    /// Queue one custom row for the next admitted turn: the row rides the
    /// turn's prompt messages right after its input rows (the prompt's user
    /// rows, or the injected row).
    pub fn queue_next_turn_row(&self, message: pa_types::session::CustomMessage) {
        self.pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(message);
    }

    /// Adopt a shared next-turn mailbox (the engine's restore-notice seam):
    /// rows a kernel boot parked before the session existed merge in, and
    /// later pushes land in the same queue: the kernel provisioner outlives
    /// the construction order, so the mailbox must cross the build boundary.
    pub fn adopt_next_turn_rows(
        &mut self,
        shared: std::sync::Arc<std::sync::Mutex<Vec<pa_types::session::CustomMessage>>>,
    ) {
        let own_rows: Vec<_> = {
            let mut own = self
                .pending_next_turn_rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            own.drain(..).collect()
        };
        {
            let mut next = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The shared mailbox is authoritative: rows parked pre-build
            // (a restore that finished during construction) come first,
            // then anything this session queued before adoption.
            next.extend(own_rows);
        }
        self.pending_next_turn_rows = shared;
    }

    /// Drain the queued next-turn rows: the admitting turn owns them; an
    /// empty take leaves nothing for later turns.
    ///
    /// `caller` names the admission path for the `kernel.restore_notice.drained`
    /// log line (`prompt`, `prompt_with_images`, `injected_prompt`).
    pub async fn take_next_turn_rows(
        &self,
        caller: &'static str,
    ) -> Vec<pa_agent::types::AgentMessage> {
        let mut rows: Vec<pa_types::session::CustomMessage> = self
            .pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        // Only the newest restore outcome is still true: a row queued outside `park_notice`
        // (a plan-mode restart, a mailbox merged on adoption) must not ride along a second copy.
        let restore_rows = rows
            .iter()
            .filter(|row| {
                row.custom_type == super::state_restore_notice::IPYTHON_STATE_RESTORED_CUSTOM_TYPE
            })
            .count();
        if restore_rows > 1 {
            let mut skip = restore_rows - 1;
            rows.retain(|row| {
                let older_restore = skip > 0
                    && row.custom_type
                        == super::state_restore_notice::IPYTHON_STATE_RESTORED_CUSTOM_TYPE;
                if older_restore {
                    skip -= 1;
                }
                !older_restore
            });
        }
        if !rows.is_empty() {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as u64);
            // Neither caller holds the session lock here.
            let session_id = self.session_id().await;
            for row in &rows {
                tracing::info!(
                    session_id,
                    caller,
                    custom_type = %row.custom_type,
                    age_ms = now_ms.saturating_sub(row.timestamp),
                    rows = rows.len(),
                    "kernel.restore_notice.drained"
                );
            }
        }
        rows.into_iter()
            .filter_map(|row| session_message_to_loop(&SessionAgentMessage::Custom(row)))
            .collect()
    }
}
