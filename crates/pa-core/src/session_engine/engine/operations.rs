//! The assembled session's operations: feature and auth sinks, plan mode,
//! kernel control, prompting, and the factory and bash activity lanes.

use pa_types::sync::MutexExt;

use super::SessionEngine;
use crate::session_engine::{PromptOptions, PromptOutcome};

impl SessionEngine {
    /// Route the installed features' status for this session to `sink` (the
    /// embedding's event surface) for as long as the engine lives. The
    /// surface also renders the questions features put to the user (see
    /// [`crate::features::confirm()`]), so the session may ask from now on.
    pub fn set_feature_status_sink(&self, sink: crate::features::FeatureStatusSink) {
        crate::features::register_feature_status_sink(&self.feature_context.session_id, &sink);
        let mut slot = self
            .feature_status_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *self
                .confirmation_surface
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
                crate::features::register_confirmation_surface(&self.feature_context.session_id),
            );
        }
        *slot = Some(sink);
    }

    /// Claude Code 2.1.310's autocompact offer: ask the user, on the session's
    /// confirmation surface ([`Self::set_feature_status_sink`]), before a
    /// *threshold* compaction runs. Returns whether to compact: `false` only
    /// when the user explicitly declines; no surface, a timeout, or an answer
    /// made for the user all return `true`, so an unwatched, headless or
    /// reviewer-gated session still stays healthy. The caller gates this on
    /// `experimental.autocompactOffer` and on not having been declined already
    /// this round; overflow (ceiling) compaction never asks. The setting is
    /// resolved on demand (only when a compaction is already due, so rare), the
    /// same way idle compaction reads its window.
    pub async fn offer_autocompaction(&self) -> bool {
        crate::session_engine::autocompact_offer::offer_autocompaction(
            &self.feature_context.session_id,
            &self.feature_context.cwd,
            &self.feature_context.agent_dir,
        )
        .await
    }

    /// Ask the user, through the confirmation surface
    /// ([`Self::set_feature_status_sink`]), about the workspace's
    /// `.mcp.json` servers that wait for approval (Claude Code's "New MCP
    /// server found in this project"), in the background. A child session
    /// never asks: its parent's user answers for the workspace.
    pub fn ask_project_mcp_approvals(&self) {
        if self.feature_context.rlm_depth > 0 || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        tokio::spawn(crate::mcp::ask_pending_project_servers(
            self.feature_context.session_id.clone(),
            std::sync::Arc::clone(&self.mcp_manager),
        ));
    }

    /// Deliver the installed features' notices for this session
    /// ([`crate::features::deliver_feature_notice`]) to `sink` for as long
    /// as the engine lives, replacing the engine's own delivery: an
    /// embedding that owns the session's queue (the daemon worker) admits
    /// them through its lanes, so the turn a notice wakes runs where its
    /// clients see it.
    pub fn set_feature_notice_sink(&self, sink: crate::features::FeatureNoticeSink) {
        crate::features::register_feature_notice_sink(&self.feature_context.session_id, &sink);
        *self
            .feature_notice_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    /// Route the process's non-fatal auth notices ([`crate::auth::AuthNotice`])
    /// to `sink` for this session, for as long as the engine lives: each
    /// standing condition once, now or when it is raised.
    pub fn set_auth_notice_sink(&self, sink: crate::auth::AuthNoticeSink) {
        crate::auth::register_auth_notice_sink(&self.feature_context.session_id, &sink);
        *self
            .auth_notice_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    /// Whether plan mode is on.
    #[must_use]
    pub fn plan_mode_enabled(&self) -> bool {
        self.plan_mode.is_enabled()
    }

    /// Why this machine cannot enforce plan mode with the OS sandbox (the
    /// in-kernel guard enforces it instead); `None` where it can.
    #[must_use]
    pub fn plan_mode_fallback(&self) -> Option<&str> {
        self.plan_mode_fallback.as_deref()
    }

    /// The session's plan-mode plan file (Claude Code's `plansDirectory`):
    /// `rlm.exit_plan_mode` writes it and `/plan view` reads it.
    #[must_use]
    pub fn plan_file(&self) -> &crate::session_engine::plan_file::PlanFile {
        &self.plan_file
    }

    /// Switch plan mode: the kernel's confinement follows before the change
    /// counts (a live kernel restarts into the new OS sandbox policy, keeping
    /// its namespace; one that is busy or cannot apply it rolls the switch
    /// back, so the session never claims a protection that is not active), and the
    /// model hears about it on its next turn (the per-turn row while on, a
    /// one-shot notice once off). Returns whether the mode changed; the
    /// caller records the durable change row.
    ///
    /// # Errors
    ///
    /// Returns the kernel's failure to apply the guard (a busy kernel included).
    pub async fn set_plan_mode(
        &self,
        enabled: bool,
    ) -> Result<Option<crate::kernel::plan_guard::PlanModeApplied>, String> {
        if self.plan_mode.replace(enabled) == enabled {
            return Ok(None);
        }
        let applied = match self.provisioner.sync_plan_mode().await {
            Ok(applied) => applied,
            Err(error) => {
                self.plan_mode.set(!enabled);
                // Best effort: put the kernel back in step with the restored switch.
                let _ = self.provisioner.sync_plan_mode().await;
                return Err(format!(
                    "could not {} plan mode in the Python kernel: {error:#}",
                    if enabled { "enable" } else { "disable" }
                ));
            }
        };
        if applied == crate::kernel::plan_guard::PlanModeApplied::RestartedWithoutSnapshot {
            // The notice a failed state revive gives the model: its kernel
            // starts fresh.
            self.session.queue_next_turn_row(
                crate::session_engine::state_restore_notice::notice_message(
                    &crate::kernel::state_snapshot::RestoreResult::default(),
                ),
            );
        }
        if enabled {
            // Re-enabled before the "off" notice was delivered: the model
            // must not hear plan mode is off on a turn where it is on.
            self.session.withdraw_next_turn_rows(
                crate::session_engine::plan_mode::PLAN_MODE_EXITED_CUSTOM_TYPE,
            );
        } else {
            self.session
                .queue_next_turn_row(crate::session_engine::plan_mode::plan_mode_exited_row());
        }
        self.sync_plan_permission_mode(enabled);
        Ok(Some(applied))
    }

    /// Features read plan mode as `permission_mode`; leaving plan mode does
    /// not overwrite a mode the permissions feature set since.
    pub(super) fn sync_plan_permission_mode(&self, enabled: bool) {
        let session_id = &self.feature_context.session_id;
        if enabled {
            crate::features::set_session_permission_mode(session_id, "plan");
        } else if crate::features::session_permission_mode(session_id) == "plan" {
            crate::features::set_session_permission_mode(session_id, "default");
        }
    }

    /// Adopt the plan mode a host restored from its own durable store (the
    /// daemon worker's session file): no change row, no notice.
    ///
    /// # Errors
    ///
    /// Returns the kernel's failure to apply the guard.
    pub async fn restore_plan_mode(&self, enabled: bool) -> anyhow::Result<()> {
        if self.plan_mode.replace(enabled) == enabled {
            return Ok(());
        }
        self.provisioner.sync_plan_mode().await.map(|_| ())
    }

    /// Report one plan-mode change to adoption telemetry (no-op without a
    /// telemetry-enabled depth-0 session).
    pub(crate) fn track_plan_mode(&self, enabled: bool, source: &'static str) {
        if let Some(telemetry) = &self.feature_context.telemetry {
            let mut properties = pa_telemetry::Properties::new();
            properties.set("enabled", enabled.into());
            properties.set("source", source.into());
            telemetry.track(
                crate::session_engine::plan_mode::PLAN_MODE_TOGGLED_EVENT,
                &properties,
            );
        }
    }

    /// After a model switch, the `model.info` handler and the usage
    /// estimate's context window follow the model the session now runs.
    pub fn update_model_facts(&self, model: &pa_types::ai::Model) {
        crate::session_engine::turn_boundary::TurnBoundaryRequests::rebind_model_facts(
            &self.turn_boundary,
            crate::session_engine::turn_boundary::ModelInfo {
                id: model.id.clone(),
                provider: model.provider.clone(),
                input: model.input.clone(),
            },
            (model.context_window > 0).then_some(model.context_window),
        );
        if let Some(rows) = self.session.context_rows() {
            rows.set_model(crate::session_engine::context_source::ModelFacts::of(model));
        }
    }

    /// A weak reference for lock-free kernel liveness probes without
    /// joining the strong ownership graph.
    pub fn kernel_provisioner_weak(
        &self,
    ) -> std::sync::Weak<crate::kernel::provisioner::IpythonKernelProvisioner> {
        std::sync::Arc::downgrade(&self.provisioner)
    }

    /// Whether the session's kernel has live background `bash()` work
    /// (TS `isSessionActive`'s `hasBackgroundWork`; the same read the
    /// daemon's liveness probe uses).
    #[must_use]
    pub fn has_background_bash(&self) -> bool {
        self.kernel_provisioner_weak()
            .upgrade()
            .and_then(|provisioner| provisioner.manager())
            .is_some_and(|manager| manager.has_background_work())
    }

    /// Expand a skill command (`/skill:<name>`, or `/<name>` for a Claude
    /// Code skill) into its `<skill>` block for the accepted-turn row (TS
    /// `_expandSkillCommand`; the row the daemon emits before admission
    /// must match the text the model turn receives). Non-skill inputs pass
    /// through unchanged; the admitted turn's own expansion is idempotent
    /// over the block. The `skill_use_count` counter counts at the
    /// admission, not here.
    pub async fn expand_skill_submission(&self, text: &str) -> String {
        self.session.expand_user_skill_command(text).await.0
    }

    /// Record one late (fire-and-forget) `agent_message.send` receipt (TS
    /// `_recordLateIpythonSentAgentMessage`): the receipt persists as a
    /// custom entry and the newest matching `python_repl` tool result
    /// carries it in its `sentAgentMessages` details.
    ///
    /// # Errors
    ///
    /// Returns the persistence failure so the embedding cannot report successful quiescence.
    pub async fn record_late_sent_agent_message(
        &self,
        tool_call_id: &str,
        message: crate::kernel::shared::KernelSentAgentMessage,
    ) -> anyhow::Result<()> {
        crate::session_engine::late_sent_messages::record(
            self.session.session_handle(),
            self.session.agent(),
            tool_call_id,
            &message,
        )
        .await
    }

    /// Withdraw the queued goal-context turns: a minted continuation waiting
    /// in the embedding's queue never runs behind a paused/cleared/replaced goal.
    pub fn purge_queued_goal_contexts(&self) {
        if let Some(purge) = &self.queued_goal_context_purge {
            purge();
        }
    }

    /// Prompt the session (delegates to `AgentSession::prompt`).
    ///
    /// # Errors
    ///
    /// Returns the underlying turn admission error: an invalid prompt, an
    /// already-busy session under its admission rule, or the turn's own failure.
    pub async fn prompt(
        &self,
        text: &str,
        options: PromptOptions,
    ) -> anyhow::Result<PromptOutcome> {
        self.session.prompt(text, options).await
    }

    /// Tear the kernel down now with a final namespace snapshot, for a host that
    /// ends the session but keeps the engine alive; dropping the engine tears the kernel down too.
    /// The session's cached Codex WebSocket closes with it (TS `cleanupSessionResources` on
    /// dispose), so a worker that replaces its session does not hold the old socket until the
    /// idle expiry.
    /// In-flight refinement planning and idle-boundary waits are cancelled.
    pub async fn dispose_kernel(&self) {
        self.session_end.fire("other");
        self.session.refinement_cancel.lock_or_recover().abort();
        if let Some(session_id) = self.session.agent().session_id() {
            pa_ai::codex_debug::close_websocket_sessions(Some(session_id));
        }
        self.provisioner.dispose(None).await;
        self.mcp_sessions.close_all().await;
    }

    /// The session context a fresh conversation's first turn carries as its
    /// hidden `session_context` row (instruction files, skills inventory,
    /// MCP servers, environment, date), read now.
    pub async fn session_context_text(&self) -> String {
        let Some(rows) = self.session.context_rows().cloned() else {
            return String::new();
        };
        tokio::task::spawn_blocking(move || rows.full_context_text())
            .await
            .unwrap_or_default()
    }

    /// Retarget the session kernel's working directory (`/cwd`, upstream
    /// #2528): a running kernel changes directory now, the next start uses
    /// `cwd`.
    ///
    /// # Errors
    ///
    /// Returns an error when the running kernel refuses the change.
    pub async fn set_kernel_cwd(&self, cwd: &std::path::Path) -> anyhow::Result<()> {
        self.provisioner.set_cwd(cwd).await?;
        self.mcp_sessions.set_cwd(cwd);
        if let Some(rows) = self.session.context_rows() {
            rows.set_cwd(cwd);
        }
        crate::features::observe_cwd_changed(
            crate::features::installed(),
            &self.feature_context,
            cwd,
        );
        Ok(())
    }

    /// Follow a working-directory move the kernel made itself
    /// (`rlm.enter_worktree`): later kernel starts and MCP stdio servers use
    /// `cwd`; the running kernel already changed directory.
    pub fn follow_kernel_cwd(&self, cwd: &std::path::Path) {
        self.provisioner.set_start_cwd(cwd);
        self.mcp_sessions.set_cwd(cwd);
        crate::features::observe_cwd_changed(
            crate::features::installed(),
            &self.feature_context,
            cwd,
        );
    }

    /// Release the kernel with a final namespace snapshot, revivable: the next
    /// kernel use boots a fresh kernel and revives the flushed snapshot.
    pub async fn stop_kernel_snapshot(&self) {
        self.provisioner
            .stop_kernel(Some(crate::kernel::shared::KernelShutdownOptions {
                snapshot: true,
                drain_host_requests: true,
            }))
            .await;
    }

    /// One factory activity over this session's executor: the `/factory`
    /// view's lane (graph/status/watch/run/stop/resume). A `run` prefights
    /// the spec's declared models first (allowlist pin, request auth) so a
    /// doomed run fails before any child spawns; the executor answers
    /// host-side, so the lane keeps working while the kernel restarts.
    ///
    /// # Errors
    ///
    /// Returns an error when the arguments are invalid, the preflight
    /// fails, the factory is disabled, or the executor refuses.
    pub async fn factory_activity(
        &self,
        action: &str,
        run_id: Option<&str>,
        spec_id: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> anyhow::Result<serde_json::Value> {
        let request = crate::session_engine::factory_host::FactoryActivityRequest::parse(
            action, run_id, spec_id, timeout_ms,
        )?;
        if request.action == "run" {
            let spec_id = request
                .spec_id
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("factory activity run requires specId"))?;
            // The preflight reads the harness states, the model catalog,
            // and the auth caches from disk — blocking work off the
            // executor (the daemon's established settings-read posture:
            // `spawn_blocking`, never the async lane), so a stalled
            // filesystem can never stall the worker's other activity.
            let host = self.factory_host.clone();
            let spec_id = spec_id.to_string();
            let preflight = tokio::task::spawn_blocking(move || host.preflight_run(&spec_id))
                .await
                .map_err(|join| anyhow::anyhow!("factory run preflight join failed: {join}"))?;
            preflight?;
        }
        let mut frame = serde_json::Map::new();
        frame.insert("action".into(), serde_json::Value::from(request.action));
        if let Some(run_id) = request.run_id {
            frame.insert("runId".into(), serde_json::Value::from(run_id));
        }
        if let Some(spec_id) = request.spec_id {
            frame.insert("specId".into(), serde_json::Value::from(spec_id));
        }
        if let Some(timeout_ms) = request.timeout_ms {
            frame.insert("timeoutMs".into(), serde_json::Value::from(timeout_ms));
        }
        let reply = crate::factory::lane::activity(
            &self.factory,
            &self.factory_host,
            &serde_json::Value::Object(frame),
        )
        .await;
        crate::factory::lane::capped_reply(reply).map_err(anyhow::Error::msg)
    }

    /// Move this session's running cell to the background (the send-now path);
    /// see [`crate::kernel::DetachOutcome`] and
    /// [`crate::kernel::ReplKernelManager::detach_running_cell`].
    ///
    /// # Errors
    ///
    /// Returns an error when the request cannot be written to the kernel.
    pub async fn detach_running_cell(
        &self,
        wait: std::time::Duration,
    ) -> anyhow::Result<crate::kernel::DetachOutcome> {
        match self.provisioner.manager() {
            Some(manager) => manager.detach_running_cell(wait).await,
            None => Ok(crate::kernel::DetachOutcome::NoCell),
        }
    }

    /// Out-of-band kernel bash activity, scoped to this session's live kernel.
    ///
    /// # Errors
    ///
    /// Returns an error when the session has no running kernel, or the
    /// kernel's bash-activity validation or request fails.
    pub async fn bash_activity(
        &self,
        action: &str,
        activity_id: Option<&str>,
        lines: usize,
    ) -> anyhow::Result<serde_json::Value> {
        let manager = self
            .provisioner
            .manager()
            .ok_or_else(|| anyhow::anyhow!("Kernel is not running"))?;
        manager.bash_activity(action, activity_id, lines).await
    }
}
