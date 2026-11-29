//! The auto-compaction context-token cap (`compaction.maxContextTokens`,
//! upstream #2100) at the session layer: the `/context-limit` session
//! override, persisted as a model-invisible `context_limit_state` custom
//! entry and restored from the branch on resume and tree navigation; the
//! precedence session > project > global (the settings merge orders the
//! latter two); the once-per-session clamp notice; and the status text
//! `/context-limit` answers with. The cap itself is a native compaction
//! setting ([`compaction::resolve_context_cap`]).

use pa_types::session::{CustomMessage, FileEntry};
use pa_types::sync::MutexExt;

use super::AgentSession;
use super::compaction::{self, CompactionSettings};
use super::messages::{CONTEXT_CAP_CLAMP_NOTICE_CUSTOM_TYPE, create_context_cap_clamp_notice};

/// The durable session-override entry (`{ "maxContextTokens": n | null }`;
/// `null` records an explicit `/context-limit off`).
pub const CONTEXT_LIMIT_STATE_CUSTOM_TYPE: &str = "context_limit_state";

/// Where the cap in force comes from (TS `ContextLimitSource`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContextLimitSource {
    /// The session's own `/context-limit` override.
    Chat,
    Project,
    Global,
    #[default]
    None,
}

impl ContextLimitSource {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Project => "project",
            Self::Global => "global",
            Self::None => "none",
        }
    }

    /// The settings layer whose `compaction.maxContextTokens` caps the context: the
    /// project's over the global's.
    pub(crate) fn of_settings(settings: &crate::settings::SettingsManager) -> Self {
        let caps = |layer: &crate::settings::Settings| {
            layer
                .compaction
                .as_ref()
                .and_then(|compaction| compaction.max_context_tokens)
                .is_some()
        };
        if caps(settings.project_settings()) {
            Self::Project
        } else if caps(settings.global_settings()) {
            Self::Global
        } else {
            Self::None
        }
    }
}

/// The session's cap layer: the override, which settings layer supplied the
/// configured cap, and whether the clamp notice already showed.
#[derive(Debug, Default)]
pub(crate) struct ContextLimitState {
    session_override: Option<u64>,
    settings_source: ContextLimitSource,
    clamp_noticed: bool,
}

/// The override the latest valid `context_limit_state` entry on a branch
/// leaves in force: `None` without one, or after an explicit `off` (`null`).
fn persisted_override<'a>(branch: impl DoubleEndedIterator<Item = &'a FileEntry>) -> Option<u64> {
    branch
        .rev()
        .find_map(|entry| {
            let FileEntry::Custom { payload, .. } = entry else {
                return None;
            };
            if payload.custom_type != CONTEXT_LIMIT_STATE_CUSTOM_TYPE {
                return None;
            }
            match payload.data.as_ref()?.get("maxContextTokens")? {
                serde_json::Value::Null => Some(None),
                value => value.as_u64().filter(|tokens| *tokens > 0).map(Some),
            }
        })
        .flatten()
}

/// One `/context-limit` status snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextLimitStatus {
    /// The model's context window; 0 when unknown.
    pub context_window: u64,
    pub reserve_tokens: u64,
    /// The configured cap before the clamp.
    pub max_context_tokens: Option<u64>,
    pub source: ContextLimitSource,
    pub resolved: Option<compaction::ResolvedContextCap>,
    /// The context-token point auto-compaction fires at; `None` without a
    /// known window.
    pub compact_at: Option<u64>,
    pub enabled: bool,
}

impl ContextLimitStatus {
    /// The status lines `/context-limit` answers with (TS
    /// `showContextLimitStatus`).
    #[must_use]
    pub fn render(&self, header: Option<&str>) -> String {
        let mut lines: Vec<String> = header.map(str::to_string).into_iter().collect();
        lines.push(if self.context_window > 0 {
            format!("Model context window: {} tokens", self.context_window)
        } else {
            "Model context window: unknown tokens".to_string()
        });
        lines.push(format!("Reserve tokens: {}", self.reserve_tokens));
        match self.max_context_tokens {
            None => lines.push("Configured cap: none".to_string()),
            Some(tokens) => {
                lines.push(format!(
                    "Configured cap: {tokens} tokens ({})",
                    self.source.as_str()
                ));
                if let Some(resolved) = self.resolved.filter(|resolved| resolved.clamped) {
                    lines.push(format!(
                        "Cap raised to {} tokens (below keepRecentTokens + reserveTokens + {})",
                        resolved.cap,
                        compaction::CONTEXT_CAP_FLOOR_MARGIN
                    ));
                }
            }
        }
        lines.push(match self.compact_at {
            None => "Auto-compacts at: unknown (no context window)".to_string(),
            Some(tokens) if self.enabled => format!("Auto-compacts at: {tokens} tokens"),
            Some(tokens) => {
                format!("Auto-compacts at: {tokens} tokens (auto-compaction disabled)")
            }
        });
        lines.join("\n")
    }
}

impl AgentSession {
    /// Apply the session override over the settings-resolved compaction
    /// settings (the `compaction_settings()` read path).
    pub(super) fn apply_context_limit(&self, settings: CompactionSettings) -> CompactionSettings {
        match self.context_limit.lock_or_recover().session_override {
            Some(tokens) => CompactionSettings {
                max_context_tokens: Some(tokens),
                ..settings
            },
            None => settings,
        }
    }

    /// Record which settings layer supplied `compaction.maxContextTokens`
    /// (the engine build reads the layers; the merge already picked the
    /// value).
    pub fn set_context_limit_settings_source(&self, source: ContextLimitSource) {
        self.context_limit.lock_or_recover().settings_source = source;
    }

    /// The session's `/context-limit` override, if any.
    #[must_use]
    pub fn session_context_limit(&self) -> Option<u64> {
        self.context_limit.lock_or_recover().session_override
    }

    /// Restore the override and the clamp-notice flag from the current
    /// branch (resume and tree navigation): the latest valid
    /// `context_limit_state` wins, and a branch already carrying the clamp
    /// notice does not show it again.
    pub async fn restore_context_limit_from_branch(&self) {
        let (restored, noticed) = {
            let session = self.session.lock().await;
            let branch = session.get_branch(None);
            let noticed = branch.iter().any(|entry| {
                matches!(
                    entry,
                    FileEntry::CustomMessage { payload, .. }
                        if payload.custom_type == CONTEXT_CAP_CLAMP_NOTICE_CUSTOM_TYPE
                )
            });
            (persisted_override(branch.into_iter()), noticed)
        };
        let mut state = self.context_limit.lock_or_recover();
        state.session_override = restored;
        state.clamp_noticed |= noticed;
    }

    /// Set (`Some`) or clear (`None`) the session override, persisting it
    /// first as a model-invisible custom entry so a resumed session keeps
    /// it.
    ///
    /// # Errors
    ///
    /// The session append's I/O error; the live override is then unchanged.
    pub async fn set_session_context_limit(&self, tokens: Option<u64>) -> std::io::Result<()> {
        self.session.lock().await.append_custom_entry(
            CONTEXT_LIMIT_STATE_CUSTOM_TYPE,
            Some(serde_json::json!({ "maxContextTokens": tokens })),
        )?;
        self.context_limit.lock_or_recover().session_override = tokens;
        Ok(())
    }

    /// The status snapshot against `model` (its window and the request's
    /// output budget decide the compact-at point).
    #[must_use]
    pub fn context_limit_status(
        &self,
        model: &pa_types::ai::Model,
        max_output_tokens: u64,
    ) -> ContextLimitStatus {
        let settings = self.compaction_settings();
        let source = {
            let state = self.context_limit.lock_or_recover();
            if state.session_override.is_some() {
                ContextLimitSource::Chat
            } else if settings.max_context_tokens.is_some() {
                state.settings_source
            } else {
                ContextLimitSource::None
            }
        };
        ContextLimitStatus {
            context_window: model.context_window,
            reserve_tokens: settings.reserve_tokens,
            max_context_tokens: settings.max_context_tokens,
            source,
            resolved: compaction::resolve_context_cap(&settings),
            compact_at: (model.context_window > 0).then(|| {
                compaction::compaction_threshold(model.context_window, max_output_tokens, &settings)
            }),
            enabled: settings.enabled,
        }
    }

    /// The clamp notice, once per session: `Some` only while compaction is
    /// enabled, the cap in force was raised to the anti-thrash floor, and
    /// neither this process nor the branch has shown it. The row is
    /// display-only (`convert_to_llm` drops it); the caller persists and
    /// broadcasts it.
    pub fn take_context_cap_clamp_notice(&self) -> Option<CustomMessage> {
        let settings = self.compaction_settings();
        if !settings.enabled {
            return None;
        }
        let resolved = compaction::resolve_context_cap(&settings)?;
        let configured = settings.max_context_tokens?;
        if !resolved.clamped {
            return None;
        }
        let mut state = self.context_limit.lock_or_recover();
        if state.clamp_noticed {
            return None;
        }
        state.clamp_noticed = true;
        Some(create_context_cap_clamp_notice(
            configured,
            settings.keep_recent_tokens,
            settings.reserve_tokens,
            resolved.cap,
        ))
    }
}
