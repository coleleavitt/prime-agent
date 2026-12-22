//! The worker-facing surface of [`AgentSessionEngine`]: the
//! worker-facing engine contract - model and goal config surfaces, the
//! turn state machine, and the export/telemetry reads.

use pa_types::sync::{MutexExt, RwLockExt};

use super::image_delegation::ImageDelegationRun;
use super::{
    AgentSessionEngine,
    Arc,
    BranchSummaryOutcome,
    BranchSummaryRequest,
    BranchSummaryRun,
    CompactionOutcome,
    CompactionRequest,
    CompactionRun,
    DEFAULT_RLM_MAX_DEPTH,
    EngineEvent,
    EngineModelSelection,
    ParentIdentity,
    PromptContextBoundary,
    PromptRequest,
    ProviderTarget,
    SideQuestionOutcome,
    SideQuestionRequest,
    StartupScope,
    TurnPrompt,
    Value,
    artifact_reference,
    json,
    map_thinking_level,
    now_millis,
};

impl AgentSessionEngine {
    /// Withdraw the queued minted goal-context turns so a state change leaves nothing stale to run.
    pub fn purge_queued_goal_contexts(&self) {
        let purge = self.goal_queue_purge.lock_or_recover().clone();
        if let Some(purge) = purge {
            purge();
        }
    }

    /// The whole-worker idle passivation gate: the settled gates plus an empty RLM
    /// child registry (rationale on the trait method). The kernel release does NOT
    /// carry the registry rule: releasing a kernel keeps the worker (and its registry)
    /// resident.
    pub fn can_passivate_worker(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            if !self.settled_passivation_gates_pass().await {
                return false;
            }
            match self.children.clone() {
                Some(children) => children.child_identities().await.is_empty(),
                None => true,
            }
        })
    }

    /// Any row in the built agent's steering or follow-up queue: at idle these are the
    /// rows an abort parked (rationale on the trait method).
    pub fn holds_parked_input(&self) -> bool {
        self.built_handles()
            .is_some_and(|handles| handles.turn_agent.has_queued_messages())
    }

    /// Release the session's kernel at a parent-owned child's idle settle: a
    /// snapshot-flushing stop; a session with no kernel or failed
    /// settled gates no-ops.
    pub fn release_settled_child_kernel(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if !self.settled_passivation_gates_pass().await {
                return;
            }
            // The release itself: best-effort; a retired runtime releases
            // nothing. The probe lock drops before the await (`Send`).
            let release = self
                .live_handles()
                .map(|live| Arc::clone(&live.kernel_release));
            if let Some(release) = release {
                release().await;
            }
        })
    }

    /// The session's current goal state as the wire `GoalState` value.
    /// Engines without thread goals report the empty state.
    pub fn goal_state_value(&self) -> Value {
        if let Some(goal) = self.current_goal_state() {
            return serde_json::to_value(&goal).unwrap_or(Value::Null);
        }
        // The driver is mid-mutation or the session is unbuilt: fall back to the published state,
        // then empty.
        self.built_handles()
            .and_then(|handles| handles.published_goal.lock_or_recover().clone())
            .as_ref()
            .and_then(|goal| serde_json::to_value(goal).ok())
            .or_else(|| serde_json::to_value(pa_core::goals::empty_goal_state()).ok())
            .unwrap_or(Value::Null)
    }

    /// Mint the owed post-compaction goal continuation; `None` when the
    /// engine mints nothing. The worker owns the queue and admits the turn.
    pub fn mint_post_compaction_goal_continuation(
        &self,
    ) -> Option<crate::engine::GoalContinuation> {
        // The mirrored locks are async, so the mint runs on the engine runtime.
        let live = self.live_handles()?;
        let handles = &live.goal;
        // The progress check's input, read before the driver lock. The
        // failed pair's DROP happens INSIDE the quiescence gate (an early
        // drop would remint).
        let last_turn = self.last_loop_assistant_message();
        let continuation = self.runtime.block_on(async {
            let mut driver = handles.driver.lock().await;
            // The quiescence arm: unsettled work defers the mint (owed, not consumed).
            if self.has_unsettled_rlm_work().await || self.has_live_background_bash_handles() {
                driver.mark_continuation_owed();
                return None;
            }
            // Now the failed pair can leave the loop (`last_turn` still
            // carries the corpse's verdict).
            if last_turn
                .as_ref()
                .is_some_and(|turn: &pa_agent::types::AssistantMessage| {
                    turn.stop_reason == pa_agent::types::StopReason::Error
                        || pa_core::session_engine::goal_driver::turn_produced_no_output(turn)
                })
            {
                drop(driver);
                self.drop_failed_goal_continuation_pair().await;
                driver = handles.driver.lock().await;
            }
            let mut session = handles.session.lock().await;
            // The OWED delivery, not a fresh mint: arming then taking keeps
            // one continuation per owed boundary (an inactive goal or a
            // failed persist ends the boundary without minting).
            driver.mark_continuation_owed();
            let message = match driver.take_owed_continuation(&mut session, last_turn.as_ref()) {
                Ok(message) => message,
                Err(error) => {
                    eprintln!("pa-daemon: goal continuation mint persist failed: {error:#}");
                    None
                }
            };
            if message.is_none() {
                // A refused mint still changed the state: publish it and arm the backoff wake.
                let state = driver.state_with_creation_elapsed();
                let wake_at = driver.backoff_wake_at();
                drop(driver);
                live.publish_goal(&state);
                if let Some(wake_at) = wake_at {
                    self.schedule_goal_backoff_wake(wake_at).await;
                }
                return None;
            }
            let message = message?;
            // This mint's own guard handle: the admission sink releases
            // exactly it, never the mirror.
            let pending_handle = Some(driver.pending_continuation_handle());
            let goal_update = live.publish_goal(&driver.state_with_creation_elapsed());
            drop(driver);
            self.cancel_goal_backoff_wake();
            Some((
                crate::engine::PromptRequest {
                    origin: None,
                    batch: Vec::new(),
                    message: message.content.text(),
                    images: Vec::new(),
                    source: "user".to_string(),
                    agent_message_id: None,
                    custom_message: Some(crate::session_commands::custom_message_value(&message)),
                },
                goal_update,
                pending_handle,
            ))
        })?;
        let (request, goal_update, pending_handle) = continuation;
        Some(crate::engine::GoalContinuation {
            request,
            goal_update,
            pending_handle,
        })
    }

    /// The session's autonomous-run status snapshot (the accounting lock
    /// is async-held, hence the boxed future).
    pub fn autonomous_status(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Option<pa_core::autonomous::AgentAutonomousStatus>>
                + Send
                + '_,
        >,
    > {
        // The turn loop's accounting holds the state lock across awaits, so
        // the snapshot takes the async lock.
        let autonomous = std::sync::Arc::clone(&self.autonomous);
        Box::pin(async move {
            let state = autonomous.lock().await;
            Some(pa_core::autonomous::autonomous_status(&state))
        })
    }

    /// Finalize telemetry on the live session: `agent session ended` + one flush; best-effort.
    pub fn end_telemetry(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let session = self.session.lock().await;
            let Some(engine) = session.as_deref() else {
                return;
            };
            let Some(telemetry) = &engine.telemetry else {
                return;
            };
            let _ = telemetry.end().await;
        })
    }

    /// The replacement teardown (see
    /// [`Self::retire_session_runtime`]): the moved-to session rebuilds cold.
    pub fn teardown_for_replacement(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.retire_session_runtime().await;
        })
    }

    /// The daemon `kill` path: report `session archived`, then finalize
    /// (`SessionTelemetry::end` is idempotent).
    pub fn archive_session_telemetry(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let session = self.session.lock().await;
            let Some(engine) = session.as_deref() else {
                return;
            };
            let Some(telemetry) = &engine.telemetry else {
                return;
            };
            telemetry.note_archived();
            let _ = telemetry.end().await;
        })
    }

    /// The session's shared MCP manager, when the engine owns one: the
    /// `replace_acp_mcp_servers` command writes through it.
    pub fn acp_mcp_manager(&self) -> std::sync::Arc<std::sync::Mutex<pa_core::mcp::McpManager>> {
        std::sync::Arc::clone(&self.mcp)
    }

    /// Ask the user again about the workspace's `.mcp.json` servers that
    /// wait for approval (the `/mcp` view opened); the questions go through
    /// the session's confirmation surface in the background. Engines
    /// without a built session do nothing.
    pub fn ask_project_mcp_approvals(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if let Some(engine) = self.session.lock().await.as_deref() {
                engine.ask_project_mcp_approvals();
            }
        })
    }

    /// Context window (tokens) of the model serving the session, when known.
    /// Drives the `contextUsage` estimate in `get_session_stats`.
    pub fn model_context_window(&self) -> Option<u64> {
        // The serving model, as the threshold compaction reads it (TS
        // `getSessionStats` reads the session's live model): a fresh
        // resolution re-reads models.json, and an edit there would show a
        // window the running session does not compact against.
        self.session_model().ok().map(|model| model.context_window)
    }

    /// The session's OS sandbox (`sandbox` setting or the create's
    /// `--sandbox`): the `!` lane spawns under it and the connection state
    /// reports it. Engines without a kernel have none.
    pub fn sandbox(&self) -> Option<pa_core::os_sandbox::SessionSandbox> {
        self.session_sandbox()
    }

    /// The `(provider, model id)` pair the session will run on; fresh
    /// daemon sessions record it in their creation prefix (`model_change`).
    pub fn creation_model(&self) -> Option<(String, String)> {
        let model = self.resolve_model().ok()?;
        Some((model.provider.clone(), model.id))
    }

    /// Tell the engine which session file the worker owns (the
    /// conversation-log path and the session-local harness dir).
    pub fn set_session_file(&self, path: std::path::PathBuf) {
        *self
            .session_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path);
    }

    /// Capture the worker-owned durable leaf before the current prompt rows
    /// persist. Lazy engines restore model context only through this boundary;
    /// admission supplies the current rows once. This must not build a session.
    pub(crate) fn set_prompt_context_boundary(&self, leaf_id: Option<String>) {
        let boundary = match leaf_id {
            Some(leaf) => PromptContextBoundary::Leaf(leaf),
            None => PromptContextBoundary::Empty,
        };
        if std::env::var_os("PA_COMPACTION_TRACE").is_some() {
            pa_core::session_engine::compaction_trace::trace(
                "daemon.prompt_boundary",
                &json!({
                    "kind": match &boundary {
                        PromptContextBoundary::Empty => "empty",
                        PromptContextBoundary::Leaf(_) => "leaf",
                    },
                }),
            );
        }
        *self
            .prompt_context_boundary
            .lock()
            .expect("prompt context boundary lock") = Some(boundary);
    }

    /// Restore through the bounded readiness wait. An explicit create flag
    /// wins; a failed restore is never silent
    /// ([`Self::model_fallback_message`]).
    pub fn restore_session_model(
        &self,
        session_path: &std::path::Path,
        saved: Option<crate::engine::SavedSessionContext>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let path = session_path.to_path_buf();
        Box::pin(async move {
            self.restore_session_model_at(&path, saved).await;
        })
    }

    /// The non-silent record of a revived session's model falling back.
    pub fn model_fallback_message(&self) -> Option<String> {
        let decision = self
            .restored_model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let current = self
            .session_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_default();
        if decision.session_file != current {
            return None;
        }
        decision.fallback_message
    }

    /// The `compact` command path: the compact-trigger auto-refine round
    /// runs after the compaction answered (the same gated body as the
    /// boundaries).
    pub(crate) fn consume_compact_auto_refine(
        &self,
    ) -> anyhow::Result<Option<pa_core::session_engine::refine::CommittedRefinement>> {
        self.consume_compact_auto_refine_round()
    }

    /// The worker's live session summary, rendered into the sender identity block.
    pub fn set_session_summary(&self, summary: Value) {
        let session_name = summary
            .get("sessionName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        *self
            .own_summary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(summary);
        if let Some(children) = &self.children {
            children.set_parent_session_name(session_name);
        }
    }

    /// The session's newest accepted progress note; `None` before the
    /// first build and after a run boundary cleared it.
    pub fn progress_note(&self) -> Option<String> {
        self.built_handles()
            .and_then(|handles| handles.progress_notes.latest_note())
            .map(|(note, _)| note)
    }

    /// Clears the stored note at the run boundary; the throttle clock stays.
    pub fn clear_progress_note(&self) {
        if let Some(handles) = self.built_handles() {
            handles.progress_notes.clear();
        }
    }

    /// Set the session's resolved service-tier preference before the next request.
    pub fn configure_service_tier(&self, tier: Option<pa_types::ai::ServiceTier>) {
        *self.service_tier.write_or_recover() = tier;
        if let Some(target) = self.provider_target.write_or_recover().as_mut() {
            target.service_tier = tier;
        }
    }

    /// Merge an explicit selection over the engine's live selection:
    /// explicit wire flags replace, absent fields keep. A live merge that
    /// must NOT fold into the reset target ([`Self::configure_create_model`]).
    pub fn configure_model(&self, selection: EngineModelSelection) {
        // Merge like the TS runtime config: explicit wire flags replace; absent fields keep.
        {
            let mut current = self.selection.write_or_recover();
            if selection.provider.is_some() {
                current.provider = selection.provider;
            }
            if selection.model.is_some() {
                current.model = selection.model;
            }
            if selection.api_key.is_some() {
                current.api_key = selection.api_key;
            }
            if selection.thinking.is_some() {
                current.thinking = selection.thinking;
            }
        }
        // The merge may have changed the selection: drop the cached level;
        // later summary/state calls stay side-effect-free.
        *self.effective_thinking.write_or_recover() = None;
        let _ = self.effective_thinking();
    }

    /// Adopt the explicit model selection carried by the create command:
    /// the flags are authoritative and survive every session replacement.
    pub fn configure_create_model(&self, selection: EngineModelSelection) {
        // The create's explicit flags fold into the runtime config (TS
        // `mergeAgentSessionRuntimeConfig`) and must survive the restore reset.
        {
            let mut initial = self.initial_selection.write_or_recover();
            if selection.provider.is_some() {
                initial.provider.clone_from(&selection.provider);
            }
            if selection.model.is_some() {
                initial.model.clone_from(&selection.model);
            }
            if selection.api_key.is_some() {
                initial.api_key.clone_from(&selection.api_key);
            }
            if selection.thinking.is_some() {
                initial.thinking = selection.thinking;
            }
        }
        self.configure_model(selection);
    }

    /// Apply a live model switch (the daemon `set_model` command, TS
    /// `session.setModel`): the selection merges over the current one and
    /// a built session's agent and provider stream follow the new model on
    /// the next turn. Returns `false` when the switch is refused (the model is outside the
    /// allowlist or does not resolve), so the caller refuses instead of half-applying.
    pub fn switch_model(&self, selection: EngineModelSelection) -> bool {
        if let (Some(provider), Some(model)) =
            (selection.provider.as_deref(), selection.model.as_deref())
        {
            let selector = format!("{provider}/{model}");
            let allowlist = crate::model_allowlist::load(&self.cwd(), &self.config.agent_dir);
            if crate::model_allowlist::assert_allowed(&allowlist, &selector).is_err() {
                return false;
            }
        }
        self.configure_model(selection);
        let Ok(model) = self.resolve_model() else {
            return false;
        };
        self.rebuild_request_auth_registry();
        {
            // The switch's slot install serializes with the other slot
            // writers' fence (the failover callbacks take the same lock),
            // so a mid-switch turn never sees a half-swapped target.
            let _reload_serialized = self
                .reload_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut target = self.provider_target.write_or_recover();
            // The daemon's stream re-resolves request auth per provider
            // call; the slot's auth half is write-only here.
            *target = Some(ProviderTarget {
                service_tier: *self.service_tier.read_or_recover(),
                api_key: None,
                model: model.clone(),
                headers: None,
            });
        }
        // Clone the Arc out and drop the session guard before the async
        // call — any in-flight task holding `self.session.lock().await`
        // (side_ux, run_turn_once, the GLM stream that the provider-target
        // write above just orphaned) must be free to finish and release,
        // or the blocking_lock here waits forever and the switch handler
        // hangs past the TUI's 10 s budget. This matches the clone-and-
        // release pattern in `auto_compaction::run_auto_compaction`,
        // `turn::model::run_model_turn`, and peers.
        let core = self.session.blocking_lock().clone();
        if let Some(core) = core {
            let provider = model.provider.clone();
            let model_id = model.id.clone();
            // ONE agent-lock acquisition updates model and level together
            // (a mid-switch turn never sees a mismatch). No durable
            // `thinking_level_change` row — `/thinking` owns it.
            let level = map_thinking_level(self.effective_thinking());
            let _ = self.runtime.block_on(
                core.session
                    .set_model_and_thinking_level(&model, &provider, &model_id, level),
            );
            // The context rows follow the switch, as the RPC `set_model` path
            // does: the token countdown's window and the environment row's
            // model name report the model the session now runs, not the one
            // it was built on (otherwise a session built on a small-window
            // default keeps that window and model name after switching).
            core.update_model_facts(&model);
        }
        if let Some(children) = &self.children {
            children.set_model(format!("{}/{}", model.provider, model.id));
        }
        true
    }

    /// The resolved model's supported thinking levels as wire names;
    /// `None` records `["off"]` for the caller.
    pub fn supported_thinking_levels(&self) -> Option<Vec<String>> {
        let model = self.resolve_model().ok()?;
        Some(
            pa_ai::models::get_supported_thinking_levels(&model)
                .into_iter()
                .map(|level| level.wire_name().to_string())
                .collect(),
        )
    }

    /// Apply a live thinking-level switch (`set_thinking_level`): the
    /// level merges over the selection, clamped to the supported levels.
    pub fn switch_thinking_level(&self, level: pa_types::ai::ModelThinkingLevel) -> bool {
        self.configure_model(EngineModelSelection {
            thinking: Some(level),
            ..Default::default()
        });
        // The effective level is the request clamped to the model's support;
        // the agent follows next turn.
        let effective = self.effective_thinking();
        let session = self.session.blocking_lock();
        if let Some(core) = session.as_deref() {
            let _ = self.runtime.block_on(
                core.session
                    .set_thinking_level(map_thinking_level(effective)),
            );
        }
        true
    }

    /// The effective thinking level as a wire name (`"off"`, `"minimal"`, ...):
    /// the create-config flag (else the settings default, else `"medium"`),
    /// clamped to the model's supported levels; `None` records `"off"`.
    pub fn effective_thinking_level(&self) -> Option<String> {
        Some(self.effective_thinking().wire_name().to_string())
    }

    /// The built session's assembled prompt (the export embeds it); best-effort.
    pub fn export_system_prompt(&self) -> Option<String> {
        let session = self.session.try_lock().ok()?;
        session.as_deref().map(|core| core.system_prompt.clone())
    }

    /// The built session's live tool registry mapped to the export's tools
    /// section (TS `state.tools`).
    pub fn export_tools(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<Value>>> + Send + '_>> {
        Box::pin(async move {
            let model = self.resolve_model().ok()?;
            self.ensure_core_session_async(&model).await.ok()?;
            // Clone the built engine out from under the lock (the pattern the
            // other engine reads use). A non-blocking `try_lock` dropped the
            // whole tools section whenever the session lock was transiently
            // held by a background task, which flaked the export under load.
            let core = self.session.lock().await.clone()?;
            let state = core.session.agent().state().await;
            Some(pa_core::export_html::tools_section(&state.tools))
        })
    }

    /// The export's custom-tool pre-render, against the same registry as [`Self::export_tools`].
    pub fn export_rendered_tools(
        &self,
        entries: &[Value],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Value>> + Send + '_>> {
        let entries = entries.to_vec();
        Box::pin(async move {
            let model = self.resolve_model().ok()?;
            self.ensure_core_session_async(&model).await.ok()?;
            // Same lock discipline as `export_tools`: a transiently-held
            // session lock must not silently drop the pre-render.
            let core = self.session.lock().await.clone()?;
            let state = core.session.agent().state().await;
            let renderer = crate::session_export::ExportToolRenderer {
                tools: &state.tools,
            };
            pa_core::export_html::pre_render_custom_tools(&entries, &renderer)
        })
    }

    /// The create command's `--models` scope, plus whether the session
    /// continues an existing file: fresh sessions start on the first
    /// scoped model or the saved default; continuing sessions keep their own.
    pub fn configure_startup_scope(
        &self,
        scoped_models: Vec<pa_core::models::ScopedModel>,
        patterns: Vec<String>,
        is_continuing: bool,
    ) {
        *self.startup_scope.lock_or_recover() = Some(StartupScope {
            scoped_models,
            patterns,
            is_continuing,
        });
        // The scope changed the startup decisions: drop the stale level; the
        // next read re-resolves against the scope.
        *self.effective_thinking.write_or_recover() = None;
    }

    /// The cheap model-selection key used to validate metadata resolved outside
    /// the worker core lock. Implementations that switch models return the
    /// provider and model id from the same selection the resolver reads.
    pub fn model_identity(&self) -> (Option<String>, Option<String>) {
        let selection = self.current_selection();
        (selection.provider, selection.model)
    }

    /// The engine's resolved model as connection-state wire data
    /// (`{ id, provider, reasoning }`), for the splash and tray labels.
    pub fn model_metadata(&self) -> Option<Value> {
        let model = self.resolve_model().ok()?;
        Some(json!({
            "id": model.id,
            "name": model.name,
            "api": model.api,
            "provider": model.provider,
            "reasoning": model.reasoning,
        }))
    }

    /// The RLM children this session spawned that are still running (each
    /// child counts its own descendants the same way).
    pub fn running_subagents(&self) -> usize {
        self.children
            .as_ref()
            .map_or(0, |children| children.running_children())
    }

    /// True while a `bash()` job this session started in the background is
    /// still running: its completion notice will wake the session (Claude
    /// Code's async subagent "parks for its end and is woken by it").
    pub fn has_running_background_jobs(&self) -> bool {
        self.has_live_background_bash_handles()
    }

    /// `compact` over the hosted pa-core session: the session summarizes
    /// its own branch, persists the entry on its in-memory store, and
    /// rebuilds the loop context; the worker persists the durable entry.
    /// The abort races the run: the summarizer call is cancelled by
    /// dropping the future (the entry write happens inside it).
    pub fn abort_auto_compaction(&self) {
        // Aborts the controller in flight; only its own controller clears the slot.
        let controller = self.auto_compaction_abort.lock_or_recover().clone();
        if let Some(controller) = controller {
            controller.abort();
        }
    }

    /// Toggle automatic compaction on the built session; an unbuilt session
    /// reads the persisted setting at its build. Blocking: call off the runtime.
    pub fn set_auto_compaction_enabled(&self, enabled: bool) {
        if let Some(core) = self.session.blocking_lock().as_deref() {
            core.session.set_auto_compaction_enabled(enabled);
        }
    }

    /// Run one compaction (`compact` command): summarize the pre-cut
    /// history. The engine owns the model call; `signal` aborts the run.
    pub fn run_compaction(
        &self,
        request: CompactionRequest,
        signal: &pa_agent::abort::AbortSignal,
    ) -> CompactionOutcome {
        let model = match self.session_model() {
            Ok(model) => model,
            Err(error) => {
                return CompactionOutcome::Failed {
                    error: error.to_string(),
                };
            }
        };
        if let Err(error) = self.session_agent(&model) {
            return CompactionOutcome::Failed {
                error: error.to_string(),
            };
        }
        let custom_instructions = request.custom_instructions;
        // The live target's key: the config key is the startup snapshot and
        // goes stale with provider switches.
        let (model, api_key) = self.resolve_request_target(model);
        let run = async {
            // The lock covers the clone only; the summarizer call below must not ride it.
            let session = self.session.lock().await.clone();
            let Some(engine) = session else {
                anyhow::bail!("session not built");
            };
            engine
                .session
                .compact(
                    custom_instructions.as_deref(),
                    &model,
                    api_key,
                    // The run's own signal: a raced summarizer still lands
                    // the pre-commit check (TS `_performCompaction`).
                    Some(signal),
                )
                .await
        };
        let result = self
            .runtime
            .block_on(pa_agent::abort::race_with_abort(run, signal));
        let compaction = match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => {
                // Abort-marked errors and a lost race both surface as the
                // TS "Compaction cancelled" outcome.
                if pa_agent::abort::is_abort_error(&error) {
                    return CompactionOutcome::Aborted;
                }
                return CompactionOutcome::Failed {
                    error: format!("{error:#}"),
                };
            }
            Err(_) => return CompactionOutcome::Aborted,
        };
        match compaction {
            pa_core::session_engine::compact_session::CompactOutcome::Skipped(message) => {
                CompactionOutcome::Skipped {
                    message: message.to_string(),
                }
            }
            pa_core::session_engine::compact_session::CompactOutcome::Ran(run) => {
                {
                    let guard = self.session.blocking_lock();
                    if let Some(telemetry) = guard
                        .as_deref()
                        .and_then(|engine| engine.telemetry.as_ref())
                    {
                        telemetry.note_compaction(Some(run.duration_ms));
                    }
                }
                // The compact-trigger auto-refine review runs after every successful compaction.
                self.mark_compact_auto_refine_pending();
                CompactionOutcome::Compacted {
                    run: Box::new(CompactionRun {
                        // The wire result is the TS `CompactionResult` shape;
                        // usage and the digest snapshot live on the entry.
                        result: crate::compaction::compaction_result_value(&run.result, &run.entry),
                        usage: run
                            .result
                            .usage
                            .and_then(|usage| serde_json::to_value(usage).ok()),
                        entry: serde_json::to_value(&run.entry).unwrap_or(Value::Null),
                        ipython_state: run
                            .ipython_state
                            .as_ref()
                            .map(crate::session_commands::custom_message_value),
                    }),
                }
            }
        }
    }

    /// Run one branch summary (`navigate_tree` with `summarize`): summarize
    /// the abandoned branch's entries; the engine owns the model call.
    pub fn run_branch_summary(
        &self,
        request: BranchSummaryRequest,
        signal: &pa_agent::abort::AbortSignal,
    ) -> BranchSummaryOutcome {
        let model = match self.session_model() {
            Ok(model) => model,
            Err(error) => {
                return BranchSummaryOutcome::Failed {
                    error: error.to_string(),
                };
            }
        };
        let (model, api_key) = self.resolve_request_target(model);
        let settings =
            pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir);
        let reserve_tokens = settings
            .settings()
            .branch_summary
            .as_ref()
            .and_then(|branch_summary| branch_summary.reserve_tokens)
            .unwrap_or(
                pa_core::session_engine::branch_summarization::DEFAULT_BRANCH_RESERVE_TOKENS,
            );
        let entries = request.entries;
        let custom_instructions = request.custom_instructions;
        let replace_instructions = request.replace_instructions;
        let session_id = request.session_id;
        // TS #2411: the branch summary resolves its model through the
        // `auxiliaryModel` setting, keeping its one-off prompt off the
        // prompt-cache prefix.
        let auxiliary = pa_core::session_engine::auxiliary_model::AuxiliaryModelContext {
            cwd: self.cwd(),
            agent_dir: self.config.agent_dir.clone(),
        };
        let run = async {
            pa_core::session_engine::branch_summarization::generate_branch_summary(
                &entries,
                pa_core::session_engine::branch_summarization::GenerateBranchSummaryOptions {
                    model: &model,
                    api_key,
                    custom_instructions: custom_instructions.as_deref(),
                    replace_instructions,
                    reserve_tokens,
                    auxiliary: Some(&auxiliary),
                    session_id: Some(&session_id),
                },
            )
            .await
        };
        match self
            .runtime
            .block_on(pa_agent::abort::race_with_abort(run, signal))
        {
            Ok(result) => {
                if result.aborted {
                    return BranchSummaryOutcome::Aborted;
                }
                if let Some(error) = result.error {
                    return BranchSummaryOutcome::Failed { error };
                }
                let summary = result
                    .summary
                    .unwrap_or_else(|| "No summary generated".to_string());
                BranchSummaryOutcome::Complete {
                    run: BranchSummaryRun {
                        summary,
                        usage: result
                            .usage
                            .and_then(|usage| serde_json::to_value(usage).ok()),
                        details: Some(json!({
                            "readFiles": result.read_files,
                            "modifiedFiles": result.modified_files,
                        })),
                        model: result.model,
                    },
                }
            }
            Err(_) => BranchSummaryOutcome::Aborted,
        }
    }

    /// Cancel the work a branch move abandons, before the move waits for the
    /// running turn: the armed compact-trigger review and every refinement's
    /// planning and commit wait (`discard_compact_auto_refine`), so none
    /// commits while the move restores code or summarizes. A commit past its
    /// point of no return still finishes; the worker's navigation epoch keeps
    /// its rows off the new branch. No-op before the session builds.
    pub async fn cancel_branch_work(&self) {
        let engine = self.session.lock().await.clone();
        if let Some(engine) = engine {
            engine.session.discard_compact_auto_refine();
        }
    }

    /// Rebuild the engine's live context from a durable branch: the worker
    /// moves its store first, then hands the new branch's entries over;
    /// the modes and `goal_reload`'s goal state reload from the moved
    /// branch, so a summary rebuild continues the same timeline.
    ///
    /// # Errors
    ///
    /// Errors when the live-context rebuild fails.
    pub fn rebuild_session_context(
        &self,
        branch_entries: Vec<pa_types::session::FileEntry>,
        goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
    ) -> anyhow::Result<()> {
        // The caller parks this call on a blocking thread, so `blocking_lock` is legal here.
        let built = self.session.blocking_lock().is_some();
        if !built {
            // The session builds lazily; park the branch so the build consumes it.
            *self
                .pending_branch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(branch_entries);
            return Ok(());
        }
        self.runtime.block_on(async move {
            let guard = self.session.lock().await;
            let Some(engine) = guard.as_deref() else {
                return Ok(());
            };
            // The moved branch invalidates an armed review.
            engine.session.discard_compact_auto_refine();
            engine
                .session
                .rebuild_branch_context(branch_entries)
                .await?;
            engine.reload_branch_modes().await?;
            // The rebuilt context reads the moved branch's own latest goal
            // entry; the announcement publishes while the driver lock is held.
            let mut driver = engine.goal_driver.lock().await;
            let session = engine.session.shared_persistence();
            let manager = session.lock().await;
            driver.reload_from_branch(&manager, goal_reload);
            let announcement = self
                .built_handles()
                .and_then(|handles| handles.publish_goal(&driver.state_with_creation_elapsed()));
            *self.reloaded_goal_update.lock_or_recover() = announcement;
            Ok(())
        })
    }

    /// The `goal_update` payload for a goal state change published outside
    /// a turn: `Some` when the state changed since the last announcement.
    pub fn goal_update_after_rebuild(&self) -> Option<Value> {
        // The on-change announcement: already published through the dedupe; taken exactly once.
        self.reloaded_goal_update.lock_or_recover().take()
    }

    /// Rebind the session cwd: the rebuilt session's kernel-resident tools
    /// run in the moved-to cwd; the default driver follows, an injected
    /// driver stays.
    pub fn set_cwd(&self, cwd: std::path::PathBuf) {
        {
            let mut slot = self.cwd.write_or_recover();
            if *slot == cwd {
                return;
            }
            (*slot).clone_from(&cwd);
        }
        // Subagents spawned from now on start in the moved-to directory.
        if let Some(children) = &self.children {
            children.set_identity_cwd(&cwd.display().to_string());
        }
        if self
            .autonomous_driver_default
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            *self.autonomous_driver.write_or_recover() =
                std::sync::Arc::new(pa_core::autonomous::ShellAutonomousDriver::new(cwd))
                    as std::sync::Arc<dyn pa_core::autonomous::AutonomousDriver>;
        }
    }

    /// `/cwd` (upstream #2528): retarget the session kernel's working
    /// directory (a running kernel changes directory now; the next start
    /// uses it). Engines without a kernel accept it.
    pub fn retarget_kernel_cwd(
        &self,
        cwd: std::path::PathBuf,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let built = self.session.lock().await.clone();
            match built {
                Some(built) => built.set_kernel_cwd(&cwd).await,
                // No session yet: its kernel starts in the engine cwd.
                None => Ok(()),
            }
        })
    }

    /// One `/cwd` change, for adoption telemetry (counts only).
    pub fn note_cwd_changed(&self) {
        if let Some(telemetry) = self.session_telemetry.lock_or_recover().clone() {
            telemetry
                .note_adoption(pa_core::session_engine::telemetry::SessionAdoption::CwdChanged);
        }
    }

    /// Adopt the RLM identity from the session's create command. Fails
    /// when a carried value is invalid, so the create fails, not a later turn.
    ///
    /// # Errors
    ///
    /// Errors when a carried thinking level is not a known level name.
    pub fn configure_rlm_identity(
        &self,
        identity: &crate::engine::RlmSessionIdentity,
    ) -> anyhow::Result<()> {
        // This session's own depth gates the kernel `refine.*` host requests (depth-0 only).
        self.rlm_depth
            .store(identity.rlm_depth, std::sync::atomic::Ordering::Relaxed);
        self.factory_child
            .store(identity.factory_child, std::sync::atomic::Ordering::Relaxed);
        if let Some(thinking) = &identity.thinking {
            pa_ai::models::thinking_level_from_str(thinking)
                .ok_or_else(|| anyhow::anyhow!("unknown thinking level \"{thinking}\""))?;
        }
        // The depth bound's precedence: chat override > inherited > global
        // setting > env > default (the shared resolver).
        let (max_depth, source) = pa_core::session_engine::rlm_host::resolve_rlm_max_depth(
            identity.session_file.as_deref(),
            identity.rlm_max_depth,
            &self.cwd(),
            &self.config.agent_dir,
        );
        *self.rlm_max_depth_source.lock_or_recover() = source;
        // The semantic-edge identity (TS `semanticEdgeLedgerPath` +
        // provenance): a spawned child's ledger lives in its rlm session
        // dir (the session file's parent), a top-level session's in its
        // artifact dir; the durable session id is the ledger identity
        // (the in-memory engine manager's id is per-build). A session
        // without a durable id records nothing.
        let semantic_identity = identity.session_id.clone().map(|session_id| {
            let rlm_session_dir = match &identity.semantic_spawn {
                Some(_) => identity
                    .session_file
                    .as_deref()
                    .map(std::path::Path::new)
                    .and_then(std::path::Path::parent),
                None => None,
            };
            let artifact_dir = identity
                .session_file
                .as_deref()
                .map(std::path::Path::new)
                .and_then(pa_core::session_engine::harness_digest::session_artifact_dir_for_log);
            pa_core::session_engine::semantic_edges::SemanticEdgeIdentity {
                session_id,
                ledger_path: pa_core::session_engine::semantic_edges::semantic_edge_ledger_path(
                    rlm_session_dir,
                    artifact_dir.as_deref(),
                ),
                parent_session_id: identity
                    .semantic_spawn
                    .as_ref()
                    .and_then(|spawn| spawn.parent_session_id.clone()),
                spawned_by_request_id: identity
                    .semantic_spawn
                    .as_ref()
                    .and_then(|spawn| spawn.spawned_by_request_id.clone()),
            }
        });
        *self.semantic_identity.lock_or_recover() = semantic_identity;
        if let Some(children) = &self.children {
            let parent = ParentIdentity {
                rlm_depth: identity.rlm_depth,
                rlm_max_depth: max_depth.min(u64::from(u32::MAX)) as u32,
                model: None,
                cwd: identity.cwd.clone(),
                session_id: identity.session_id.clone(),
                session_file: identity.session_file.clone(),
                thinking: identity.thinking.clone(),
                sandbox: self.create_resources.read_or_recover().sandbox.clone(),
                resource_exclusions: self.create_resources.read_or_recover().resource_exclusions,
            };
            children.set_identity(parent);
        }
        Ok(())
    }

    /// An agent message from one of this session's children arrived: the
    /// registry records it so the child's no-reply notice is withheld.
    pub fn mark_child_reply(&self, child_active_session_id: &str) {
        if let Some(children) = &self.children {
            let children = Arc::clone(children);
            let child = child_active_session_id.to_string();
            self.runtime.spawn(async move {
                children.mark_replied(&child).await;
            });
        }
    }

    /// Clear the finished turn's prompt context and replay state.
    pub(crate) fn on_turn_done(&self) {
        *self
            .prompt_context_boundary
            .lock()
            .expect("prompt context boundary lock") = None;
        self.runtime.block_on(async {
            let core = self.session.lock().await.clone();
            if let Some(core) = core {
                core.session
                    .shared_persistence()
                    .lock()
                    .await
                    .replay_admitted_user_rows(Vec::new())
                    .expect("clearing admitted rows cannot fail");
            }
        });
    }

    /// Run one side question: a second LLM turn over a clone of the
    /// conversation, excluded from the session history. `signal` aborts;
    /// `sink` receives partial answers.
    pub fn run_side_question(
        &self,
        request: SideQuestionRequest,
        signal: &pa_agent::abort::AbortSignal,
        sink: &pa_core::session_engine::side_question::SideQuestionSink,
    ) -> SideQuestionOutcome {
        let model = match self.session_model() {
            Ok(model) => model,
            Err(error) => {
                return SideQuestionOutcome::Failed {
                    answer: String::new(),
                    error: error.to_string(),
                };
            }
        };
        let agent = match self.session_agent(&model) {
            Ok(agent) => agent,
            Err(error) => {
                return SideQuestionOutcome::Failed {
                    answer: String::new(),
                    error: error.to_string(),
                };
            }
        };
        let question = request.question.clone();
        let previous_turns = request.previous_turns;
        let retry_policy = pa_core::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY;
        // TS `unwrapSemanticEdgeStreamFn`: the side call runs on the
        // session's pre-semantic stream fn, so it carries no request id
        // and the ledger records nothing. The engine build always wires
        // it; no fallback to the agent's own fn, which would leak the
        // id-carrying wrapper into the side call.
        // The run bills the engine it started on: a replace during the run must
        // not move the bill to the replacement.
        let built = self.session.blocking_lock().clone();
        let side_stream_fn = built
            .as_deref()
            .and_then(|engine| engine.session.side_question_stream_fn());
        let (Some(built), Some(side_stream_fn)) = (built, side_stream_fn) else {
            return SideQuestionOutcome::Failed {
                answer: String::new(),
                error: "Select a model before asking a side question".to_string(),
            };
        };
        let result =
            self.runtime
                .block_on(pa_core::session_engine::side_question::run_side_question(
                    &agent,
                    side_stream_fn,
                    &question,
                    &previous_turns,
                    &retry_policy,
                    signal,
                    sink,
                ));
        // The answer never enters the history, but the run's model calls bill the session.
        self.runtime
            .block_on(built.session.record_model_usage(result.usage.clone()));
        match result.status {
            pa_core::session_engine::side_question::SideQuestionStatus::Complete => {
                SideQuestionOutcome::Complete {
                    answer: result.answer,
                }
            }
            pa_core::session_engine::side_question::SideQuestionStatus::Cancelled => {
                SideQuestionOutcome::Aborted {
                    answer: result.answer,
                }
            }
            pa_core::session_engine::side_question::SideQuestionStatus::Error => {
                SideQuestionOutcome::Failed {
                    answer: result.answer,
                    error: result
                        .error_message
                        .unwrap_or_else(|| "Side question failed".to_string()),
                }
            }
        }
    }

    /// Run one side-model UX call (a generated session title, a `/rename`
    /// name, the away summary, a prompt suggestion): blocking, never
    /// touching the session history. Engines without a model answer
    /// [`SideUxOutcome::Unsupported`].
    pub fn run_side_ux(
        &self,
        request: crate::engine::SideUxRequest,
    ) -> crate::engine::SideUxOutcome {
        self.side_ux(request)
    }

    /// The session's RLM children as wire snapshots (the `get_rlm_children`
    /// response and the context-tree children).
    pub fn rlm_child_snapshots(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send + '_>> {
        let children = self.children.clone();
        Box::pin(async move {
            let Some(children) = children else {
                return Vec::new();
            };
            children.child_snapshots().await
        })
    }

    /// The connection-surface command catalog: prompt templates, then
    /// skills. Engines without a resource surface report none.
    pub fn connection_commands(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send + '_>> {
        Box::pin(async move {
            // This port builds the core session lazily; a read before any turn builds it now.
            if let Ok(model) = self.resolve_model()
                && let Err(error) = self.ensure_core_session_async(&model).await
            {
                eprintln!("get_commands session build failed: {error:#}");
                return Vec::new();
            }
            let guard = self.session.lock().await;
            let Some(engine) = guard.as_deref() else {
                return Vec::new();
            };
            // Order: prompt templates, then skills.
            let mut commands = Vec::new();
            for template in &engine.prompt_templates {
                let mut entry = json!({
                    "name": template.name,
                    "source": "prompt",
                    "sourceInfo": template.source_info,
                });
                if let Some(hint) = &template.argument_hint {
                    entry["argumentHint"] = json!(hint);
                }
                if !template.description.is_empty() {
                    entry["description"] = json!(template.description);
                }
                commands.push(entry);
            }
            for skill in &engine.skills {
                for name in pa_core::skills::skill_command_names(skill) {
                    let mut entry = json!({
                        "name": name,
                        "source": "skill",
                        "sourceInfo": skill.source_info,
                    });
                    if let Some(hint) = pa_core::skills::skill_argument_hint(skill) {
                        entry["argumentHint"] = json!(hint);
                    }
                    if !skill.description.is_empty() {
                        entry["description"] = json!(skill.description);
                    }
                    commands.push(entry);
                }
            }
            commands
        })
    }

    /// The connection resource snapshot: context files, skills, prompts,
    /// and their diagnostics.
    pub fn resource_snapshot(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send + '_>> {
        Box::pin(async move {
            let session_id = {
                let guard = self.session.lock().await;
                match guard.as_deref() {
                    Some(engine) => engine.session.session_id().await,
                    None => {
                        return crate::engine::empty_resource_snapshot();
                    }
                }
            };
            let guard = self.session.lock().await;
            let Some(engine) = guard.as_deref() else {
                return crate::engine::empty_resource_snapshot();
            };
            let cwd = self.cwd().display().to_string();
            let mut skills = Vec::new();
            for skill in &engine.skills {
                let mut entry = json!({
                    "name": skill.name,
                    "filePath": skill.file_path.display().to_string(),
                    "sourceInfo": skill.source_info,
                });
                if !skill.description.is_empty() {
                    entry["description"] = json!(skill.description);
                }
                if let Some(artifact) = artifact_reference(
                    &session_id,
                    &cwd,
                    "skill",
                    &skill.file_path.display().to_string(),
                ) {
                    entry["artifact"] = artifact;
                }
                skills.push(entry);
            }
            let mut prompts = Vec::new();
            for template in &engine.prompt_templates {
                let mut entry = json!({
                    "name": template.name,
                    "filePath": template.file_path,
                    "sourceInfo": template.source_info,
                });
                if !template.description.is_empty() {
                    entry["description"] = json!(template.description);
                }
                if let Some(hint) = &template.argument_hint {
                    entry["argumentHint"] = json!(hint);
                }
                if let Some(artifact) =
                    artifact_reference(&session_id, &cwd, "prompt", &template.file_path)
                {
                    entry["artifact"] = artifact;
                }
                prompts.push(entry);
            }
            let mut context_files = Vec::new();
            for file in &engine.agents_files {
                let mut entry = json!({ "path": file.path.display().to_string() });
                if let Some(artifact) = artifact_reference(
                    &session_id,
                    &cwd,
                    "context_file",
                    &file.path.display().to_string(),
                ) {
                    entry["artifact"] = artifact;
                }
                context_files.push(entry);
            }
            json!({
                "contextFiles": context_files,
                "skills": skills,
                "prompts": prompts,
                "themes": [],
                "diagnostics": {
                    "skills": engine.skill_diagnostics,
                    "prompts": [],
                    "themes": [],
                },
            })
        })
    }

    /// The session's system prompt. Engines without a prompt report the
    /// empty string.
    pub(crate) fn system_prompt(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + '_>>
    {
        Box::pin(async move {
            // The core session builds lazily; a prompt read before any turn
            // builds it on the async path (the caller's runtime).
            let model = self.resolve_model()?;
            self.ensure_core_session_async(&model).await?;
            let guard = self.session.lock().await;
            let engine = guard.as_deref().expect("session built above");
            Ok(engine.system_prompt.clone())
        })
    }

    /// The session context the first turn carries as a hidden row (the
    /// volatile context the system prompt no longer holds). Engines without
    /// one report the empty string.
    pub(crate) fn session_context(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + '_>>
    {
        Box::pin(async move {
            let model = self.resolve_model()?;
            self.ensure_core_session_async(&model).await?;
            let guard = self.session.lock().await;
            let engine = guard.as_deref().expect("session built above");
            Ok(engine.session_context_text().await)
        })
    }

    /// One tool definition by name, when the engine exposes one.
    pub fn tool_definition(
        &self,
        name: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Value>> + Send + '_>> {
        let name = name.to_string();
        Box::pin(async move {
            let guard = self.session.lock().await;
            let engine = guard.as_deref()?;
            let state = engine.session.agent().state().await;
            let tool = state.tools.iter().find(|tool| tool.name() == name)?;
            Some(json!({
                "name": tool.name(),
                "label": tool.label(),
                "description": tool.description(),
                "parameters": tool.parameters(),
            }))
        })
    }

    /// Run one refinement (the daemon `refine` command): plan, apply, and
    /// persist the harness state. The commit's rows are the caller's to
    /// write to the session file.
    ///
    /// # Errors
    ///
    /// Errors when the engine does not support refinement, or model
    /// resolution, the session build, or the round fails.
    pub(crate) fn run_refinement(
        &self,
        options: pa_core::session_engine::refine::RefineOptions,
    ) -> anyhow::Result<pa_core::session_engine::refine::CommittedRefinement> {
        let model = self.resolve_model()?;
        self.ensure_core_session(&model)?;
        let (model, api_key) = self.resolve_request_target(model);
        let global_harness_dir = self.config.global_harness_dir();
        // The lock covers the clone only; the model call below must not ride it.
        let core = self
            .session
            .blocking_lock()
            .clone()
            .expect("session built by ensure_core_session");
        self.runtime.block_on(async {
            let pending = core.session.start_refinement(
                options,
                pa_core::session_engine::refine::RefinementSource::User,
                model,
                api_key,
                global_harness_dir,
            );
            drop(core);
            pending
                .await
                .map_err(|error| anyhow::anyhow!("refinement task failed: {error}"))?
        })
    }

    /// The session's RLM max-depth status `{ maxDepth, source }`, with the
    /// TS source vocabulary (`default` | `env` | `global` | `inherited` | `chat`).
    pub fn rlm_max_depth_status(&self) -> Value {
        let source = *self.rlm_max_depth_source.lock_or_recover();
        let max_depth = match &self.children {
            Some(children) => children.rlm_max_depth(),
            None => DEFAULT_RLM_MAX_DEPTH,
        };
        json!({ "maxDepth": max_depth, "source": source })
    }

    /// The name of this session's fork child running as
    /// `active_session_id` (the `ask_parent_confirmation` command's
    /// check); `None` when it is not one.
    pub fn fork_child_name<'a>(
        &'a self,
        active_session_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move {
            match &self.children {
                Some(children) => children.fork_child_name(active_session_id).await,
                None => None,
            }
        })
    }

    /// Cancel one live RLM child run by id (the `cancel_rlm_child`
    /// command): `true` when a live run was cancelled.
    pub fn cancel_rlm_child<'a>(
        &'a self,
        child_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            match &self.children {
                Some(children) => children.cancel_child_run(child_id).await,
                None => false,
            }
        })
    }

    /// End every running RLM child for a sweeping Stop (`sweepChildren` on
    /// an abort command): the engine reads the `resumeAfterStop` switch and
    /// answers the stop notices for the parent's next turn. Engines without
    /// children sweep nothing.
    pub fn sweep_rlm_children_for_stop(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = pa_core::session_engine::rlm_stop::StopSweep>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let Some(children) = &self.children else {
                return pa_core::session_engine::rlm_stop::StopSweep::default();
            };
            // Through the host contract: a host without a sweeping Stop
            // refuses, and its children keep running.
            let sweep = match pa_core::session_engine::rlm_host::RlmSubagentHost::stop_children(
                children.as_ref(),
                self.resume_after_stop_enabled(),
            )
            .await
            {
                Ok(sweep) => sweep,
                Err(error) => {
                    eprintln!("pa-daemon: the Stop left the RLM children running: {error:#}");
                    return pa_core::session_engine::rlm_stop::StopSweep::default();
                }
            };
            if sweep.swept > 0
                && let Some((client, session_id)) = self.delegation_telemetry()
            {
                pa_core::session_engine::telemetry::track_subagent_stop_sweep(
                    &client,
                    &session_id,
                    sweep.swept,
                    sweep.resumable,
                );
            }
            sweep
        })
    }

    /// Delete one inactive RLM child by id (TS `deleteInactiveRlmSubagent`).
    /// Outcomes are TS-verbatim (`"deleted"` | `"not_found"` | `"running"`).
    pub fn delete_rlm_subagent<'a>(
        &'a self,
        child_id: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<&'static str>> + Send + 'a>,
    > {
        Box::pin(async move {
            match &self.children {
                Some(children) => children.delete_inactive_subagent(child_id).await,
                None => Ok("not_found"),
            }
        })
    }

    /// Returns `{ maxDepth, source, globalSaved }` plus `globalError` when
    /// the requested global settings write failed.
    ///
    /// # Errors
    ///
    /// Never errors: the global write failure rides `globalError` instead.
    pub fn set_rlm_max_depth(&self, max_depth: u64, global: bool) -> anyhow::Result<Value> {
        if let Some(children) = &self.children {
            children.set_rlm_max_depth(max_depth.min(u64::from(u32::MAX)) as u32);
        }
        *self.rlm_max_depth_source.lock_or_recover() = "chat";
        // The durable `rlm_max_depth_state` entry: a resumed session
        // re-seeds from it; an unbuilt session parks it (the
        // `pending_branch` pattern).
        self.persist_max_depth_state(max_depth);
        // The global settings write: errors join the `globalError` field,
        // they do not fail the command.
        let mut result = json!({
            "maxDepth": max_depth,
            "source": "chat",
            "globalSaved": false,
        });
        if global {
            if let Some(error) = self.write_global_rlm_max_depth(max_depth) {
                result["globalError"] = json!(error);
            } else {
                result["globalSaved"] = json!(true);
            }
        }
        Ok(result)
    }

    /// Run one prompt. `prompt_index` counts accepted prompts. `aborted` is
    /// the worker's cancel probe (checked between retry waits, where no
    /// events flow to observe it); `emit` returning `false` cancels.
    pub fn run_prompt(
        &self,
        _prompt_index: usize,
        mut request: PromptRequest,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        let mut emit = self.goal_tracking_emit(emit);
        // The accepted-turn row carries the skill-expanded text (the
        // transcript renders the skill card).
        if Self::may_be_skill_submission(&request.message) {
            request.message = self.expand_skill_submission(&request.message);
        }
        // The batched rows expand in place BEFORE the accepted rows emit:
        // the core's batch admission re-expands each row itself, so the raw
        // command must never reach it.
        for row in &mut request.batch {
            if Self::may_be_skill_submission(&row.text) {
                row.text = self.expand_skill_submission(&row.text);
            }
        }
        // Session commands never admit a model turn or record a user row
        // (the durable echo row replaces it). Execute before admission so
        // the idle-wait loop stays reachable only for real turns.
        if let Some(command) =
            crate::session_commands::parse_prompt_session_command(&request.message)
        {
            let Some(execution) = crate::session_commands::run_session_command(
                self,
                &command,
                &request.images,
                &mut emit,
            ) else {
                return;
            };
            if let Some(error) = &execution.error {
                emit(EngineEvent::Done(Err(error.clone())));
                return;
            }
            // A goal start/resume schedules its continuation context as the
            // turn (an injected custom row): the durable pair precedes the
            // turn it drives — one representation (unchanged `/goal` stays
            // silent).
            if let Some(message) = execution.continuation_message {
                if !emit(EngineEvent::CustomMessage(
                    crate::session_commands::custom_message_value(&message),
                )) {
                    return;
                }
                self.run_turns(TurnPrompt::Injected(message), aborted, &mut emit);
            } else {
                emit(EngineEvent::Done(Ok(())));
            }
            return;
        }
        // The injected custom row parses to its session shape first: an
        // unparseable row fails the turn, not double-represents it.
        let injected = match &request.custom_message {
            Some(custom) => {
                // A missing `timestamp` fills from the type's own serde
                // default at this parse, so the accepted row below can BE
                // the parsed row: the frames and the model context carry
                // one normalized representation.
                match serde_json::from_value::<pa_types::session::AgentMessage>(custom.clone()) {
                    Ok(pa_types::session::AgentMessage::Custom(parsed)) => Some(parsed),
                    Ok(_) => {
                        emit(EngineEvent::Done(Err(
                            "injected custom message must carry role \"custom\"".to_string(),
                        )));
                        return;
                    }
                    Err(error) => {
                        // The row failed to parse: log the requesting turn's
                        // identity (source, agent message id, session file)
                        // plus a summary of the row — never the raw payload,
                        // which can carry base64 image blocks and private
                        // prompt text. The row never reached the transcript,
                        // so this line is the only evidence the sender
                        // leaves; the summary identifies it.
                        let session_file = self
                            .session_file
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_deref()
                            .map_or_else(|| "unset".to_string(), |path| path.display().to_string());
                        eprintln!(
                            "{}",
                            injected_custom_parse_failed_log_line(
                                &request.source,
                                request.agent_message_id.as_deref(),
                                &session_file,
                                custom,
                                &error,
                            )
                        );
                        emit(EngineEvent::Done(Err(format!(
                            "injected custom message parse failed: {error}"
                        ))));
                        return;
                    }
                }
            }
            None => None,
        };
        // The accepted turn row: an injected custom row replaces the user
        // message; the plain turn records the accepted row, images after.
        // The injected row the client sees IS the parsed row (one
        // normalized representation): the frames carry exactly what the
        // model context holds, a default-filled clock included.
        let accepted = if let Some(parsed) = &injected {
            EngineEvent::CustomMessage(crate::session_commands::custom_message_value(parsed))
        } else {
            let mut content = vec![json!({ "type": "text", "text": request.message })];
            for image in &request.images {
                let mut block = match serde_json::to_value(image) {
                    Ok(Value::Object(block)) => Value::Object(block),
                    _ => continue,
                };
                if let Some(object) = block.as_object_mut() {
                    object.insert("type".to_string(), json!("image"));
                }
                content.push(block);
            }
            EngineEvent::UserMessage(json!({
                "role": "user",
                "content": content,
                "timestamp": now_millis(),
            }))
        };
        if !emit(accepted) {
            return;
        }
        // The batched co-delivery rows: one accepted user row per batched
        // message, in delivery order, already expanded above.
        for row in &request.batch {
            let text = row.text.clone();
            let mut content = vec![json!({ "type": "text", "text": text })];
            for image in &row.images {
                let mut block = match serde_json::to_value(image) {
                    Ok(Value::Object(block)) => Value::Object(block),
                    _ => continue,
                };
                if let Some(object) = block.as_object_mut() {
                    object.insert("type".to_string(), json!("image"));
                }
                content.push(block);
            }
            if !emit(EngineEvent::UserMessage(json!({
                "role": "user",
                "content": content,
                "timestamp": now_millis(),
            }))) {
                return;
            }
        }
        let turn_prompt = match injected {
            Some(custom) => TurnPrompt::Injected(custom),
            None => TurnPrompt::User {
                text: request.message.clone(),
                images: request.images.clone(),
                batch: request.batch,
                origin: request.origin,
            },
        };
        // A batch with image blocks routes to `settings.imageModel` when the
        // session model cannot serve them, or the turn fails with the
        // actionable refusal naming the setting.
        let carries_images = match &turn_prompt {
            TurnPrompt::User { images, batch, .. } => {
                !images.is_empty() || batch.iter().any(|row| !row.images.is_empty())
            }
            TurnPrompt::Injected(message) => Self::custom_message_carries_images(message),
        };
        // The image-model routing decision, resolved once here: the same
        // resolver/refusal seam `arm_image_turn_route` serves. A
        // supervisor-backed worker (the daemon's product surface) DELEGATES
        // the images to one child on the resolved image model and serves
        // the parent's turn text-only with the child's description row;
        // the per-turn model swap stays for standalone workers, and a
        // missing/unusable `imageModel` fails the turn with the same
        // actionable refusal either way.
        let delegation = match (
            self.resolve_image_turn_route(carries_images),
            self.children.is_some(),
        ) {
            (Ok(Some(resolved)), true) => {
                // The same allowlist gate `arm_image_turn_route` asserts for
                // the swap: an excluded image model must not reach a
                // delegation child either.
                if let Err(refusal) = self.assert_image_model_allowed(&resolved) {
                    emit(EngineEvent::Done(Err(refusal)));
                    return;
                }
                self.run_image_delegation(&resolved, &turn_prompt, aborted, &mut emit)
            }
            (Err(refusal), _) => {
                emit(EngineEvent::Done(Err(format!("{refusal:#}"))));
                return;
            }
            _ => ImageDelegationRun::NotDelegated,
        };
        match delegation {
            ImageDelegationRun::Delegated(delegated_prompt) => {
                self.run_turns(*delegated_prompt, aborted, &mut emit);
                return;
            }
            ImageDelegationRun::Ended => return,
            ImageDelegationRun::NotDelegated => {}
        }
        if let Err(refusal) = self.arm_image_turn_route(carries_images) {
            emit(EngineEvent::Done(Err(refusal)));
            return;
        }
        self.run_turns(turn_prompt, aborted, &mut emit);
        self.clear_image_route();
    }

    /// Abort the in-flight turn eagerly: the live run's provider fetch
    /// cancels immediately, not at the next streamed event. Returns whether
    /// a run was active. Engines without a real agent loop no-op (`false`).
    pub fn abort_in_flight_turn(&self) -> bool {
        // The active run aborts and the in-flight fetch cancels; none in flight: nothing.
        let agent = self
            .built_handles()
            .map(|handles| Arc::clone(&handles.turn_agent));
        agent.is_some_and(|agent| agent.abort())
    }

    /// `set_steering_mode` / `set_follow_up_mode`: the queue delivery modes
    /// switch live — the slot feeds any later build, and the agent drains
    /// by the new mode from the next boundary.
    pub fn set_queue_modes(&self, steering: Option<&str>, follow_up: Option<&str>) {
        {
            let mut modes = self.queue_modes.lock_or_recover();
            if let Some(mode) = steering {
                modes.0 = Some(mode.to_string());
            }
            if let Some(mode) = follow_up {
                modes.1 = Some(mode.to_string());
            }
        }
        let agent = self
            .built_handles()
            .map(|handles| Arc::clone(&handles.turn_agent));
        if let Some(agent) = agent {
            if let Some(mode) = steering.and_then(Self::queue_mode) {
                agent.set_steering_mode(mode);
            }
            if let Some(mode) = follow_up.and_then(Self::queue_mode) {
                agent.set_follow_up_mode(mode);
            }
        }
    }
}

/// The daemon-log line for an injected custom row that failed to parse:
/// the requesting turn's identity (source, agent message id, session file)
/// plus a summary of the row — its `customType`, its top-level keys, and
/// its byte length. Never the raw payload: it can carry base64 image
/// blocks and private prompt text, and the summary is enough to identify
/// the sender. Unit-tested in isolation; the parse site prints it with
/// `eprintln!` (the daemon log captures stderr).
pub(crate) fn injected_custom_parse_failed_log_line(
    source: &str,
    agent_message_id: Option<&str>,
    session_file: &str,
    raw_payload: &Value,
    error: &serde_json::Error,
) -> String {
    let custom_type = raw_payload
        .get("customType")
        .and_then(Value::as_str)
        .unwrap_or("<none>");
    let mut keys: Vec<&str> = Vec::new();
    if let Some(object) = raw_payload.as_object() {
        keys.extend(object.keys().map(String::as_str));
    }
    let bytes = serde_json::to_vec(raw_payload).map_or(0, |payload| payload.len());
    format!(
        "pa-daemon: injected custom message parse failed: {error}; source={source:?} \
         agent_message_id={agent_message_id:?} session_file={session_file:?} \
         customType={custom_type:?} keys={keys:?} bytes={bytes}"
    )
}
