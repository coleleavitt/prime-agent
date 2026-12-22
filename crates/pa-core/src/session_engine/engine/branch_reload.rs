//! What follows a branch move at the engine level: the modes the moved-to
//! branch records (plan, brief, ultracode), and a rewind's disclosure of
//! the kernel state its rewound cells left behind.

use pa_types::session::{AgentMessage, FileEntry};

use super::SessionEngine;
use crate::session_engine::rewound_kernel;

impl SessionEngine {
    /// Adopt the modes the session's rebuilt branch records: each mode's
    /// newest change row on that branch decides, and a branch that never
    /// changed one returns it to its default (plan mode off, brief mode and
    /// ultracode from their settings). A mode toggled in rewound turns does
    /// not outlive them. Call after the session adopted the branch.
    ///
    /// # Errors
    ///
    /// Returns the kernel's failure to apply the plan-mode guard.
    pub async fn reload_branch_modes(&self) -> anyhow::Result<()> {
        let (plan, brief, ultracode) = {
            let persistence = self.session.shared_persistence();
            let session = persistence.lock().await;
            (
                session.plan_mode(),
                session.brief_mode(),
                session.ultracode_mode(),
            )
        };
        let plan = plan.unwrap_or(false);
        if self.plan_mode_enabled() != plan {
            self.restore_plan_mode(plan).await?;
            // A pending "plan mode is off" notice belongs to the abandoned
            // branch; the per-turn rows tell the model the mode it is in.
            self.session.withdraw_next_turn_rows(
                crate::session_engine::plan_mode::PLAN_MODE_EXITED_CUSTOM_TYPE,
            );
            self.sync_plan_permission_mode(plan);
        }
        self.modes
            .reload_brief(brief, &self.feature_context.session_id);
        self.session.ultracode.reload(ultracode);
        Ok(())
    }

    /// After a rewind that dropped kernel cells (`abandoned` is the
    /// abandoned path): append a hidden row telling the model the kernel
    /// still holds what those cells bound (the names still defined, when the
    /// running kernel lists them in time) and the background work they
    /// started. Returns the appended entry, for a host whose engine session
    /// does not persist it; `None` when no cell was rewound.
    pub async fn disclose_rewound_kernel_state(
        &self,
        abandoned: &[FileEntry],
    ) -> Option<FileEntry> {
        let rewound = rewound_kernel::rewound_cells(abandoned);
        if rewound.cells == 0 {
            return None;
        }
        let live = match &self.session.kernel_state {
            Some(probe) if probe.has_running_kernel() => {
                crate::session_engine::ipython_state::list_names_within_timeout(probe.as_ref())
                    .await
            }
            _ => None,
        };
        let row = rewound_kernel::notice_message(rewound_kernel::notice_content(
            &rewound,
            live.as_deref(),
        ));
        let entry = {
            let persistence = self.session.shared_persistence();
            let mut session = persistence.lock().await;
            let (id, write_error) = session.append_custom_message_retained(
                &row.custom_type,
                row.content.clone(),
                row.display,
                row.details.clone(),
            );
            if let Some(error) = write_error {
                tracing::warn!(target: "pa_core::rewind", %error, "kernel-state notice not persisted");
            }
            crate::session_engine::refine::appended_entries_by_ids(
                session.retained_entries(),
                &[id],
            )
            .pop()
        };
        if let Some(message) =
            crate::session_engine::session_message_to_loop(&AgentMessage::Custom(row))
        {
            self.session.agent().append_messages(vec![message]).await;
        }
        entry
    }
}

#[cfg(test)]
mod tests {
    use pa_types::ai::{UserContent, UserMessage};
    use pa_types::session::{AgentMessage, CustomMessage, FileEntry};

    use crate::session::manager::SessionManager;
    use crate::session_engine::engine::{SessionEngineConfig, create_session};

    fn append_user(session: &mut SessionManager, text: &str) {
        session
            .append_message(AgentMessage::User(UserMessage {
                content: UserContent::Text(text.to_string()),
                timestamp: 1,
                rest: serde_json::Map::default(),
            }))
            .expect("user row");
    }

    fn append_row(session: &mut SessionManager, row: CustomMessage) {
        session
            .append_custom_message(&row.custom_type, row.content, row.display, row.details)
            .expect("change row");
    }

    /// The branch's entries as a host hands them over (no header).
    fn branch(session: &SessionManager) -> Vec<FileEntry> {
        session
            .retained_entries()
            .iter()
            .filter(|entry| !matches!(entry, FileEntry::Header { .. }))
            .cloned()
            .collect()
    }

    /// Plan mode, brief mode and ultracode switched on in a turn the user
    /// rewinds are off once the session adopts the branch before that turn.
    #[tokio::test(flavor = "multi_thread")]
    async fn modes_toggled_in_a_rewound_turn_are_off_after_the_rewind() {
        let root = tempfile::tempdir().expect("tempdir");
        let agent_dir = root.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let mut history = SessionManager::in_memory(root.path());
        append_user(&mut history, "first");
        let before = branch(&history);
        append_user(&mut history, "second");
        append_row(
            &mut history,
            crate::session_engine::plan_mode::plan_mode_change_row(true),
        );
        append_row(
            &mut history,
            crate::session_engine::brief_mode::brief_mode_change_row(true),
        );
        append_row(
            &mut history,
            crate::session_engine::ultracode::ultracode_change_row(true),
        );
        let rewound = branch(&history);

        let engine = create_session(SessionEngineConfig {
            cwd: root.path().to_path_buf(),
            agent_dir: agent_dir.clone(),
            model: pa_ai::models_generated::get_models("anthropic")
                .first()
                .and_then(|model| serde_json::to_value(model).ok())
                .and_then(|model| serde_json::from_value(model).ok()),
            stream_fn: Some(std::sync::Arc::new(|_, _, _| {
                Box::pin(async { Err(anyhow::anyhow!("no model call in this test")) })
            })),
            session_manager: Some(SessionManager::in_memory(root.path())),
            prewarm_ipython_kernel: Some(false),
            ..SessionEngineConfig::default()
        })
        .await
        .expect("engine");
        engine
            .session
            .rebuild_branch_context(rewound)
            .await
            .expect("rebuild");
        engine.reload_branch_modes().await.expect("reload");
        assert!(engine.plan_mode_enabled());
        assert!(engine.modes.brief.is_on());
        assert!(engine.session.ultracode().await.is_on());

        engine
            .session
            .rebuild_branch_context(before)
            .await
            .expect("rewind");
        engine.reload_branch_modes().await.expect("reload");
        assert!(!engine.plan_mode_enabled());
        assert!(!engine.modes.brief.is_on());
        assert!(!engine.session.ultracode().await.is_on());
    }
}
