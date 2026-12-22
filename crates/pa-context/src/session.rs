//! One session's context manager: its state (persisted under the session
//! artifacts), the last request's raw messages and report (for `ctx.*` and
//! the nudge), and the background historian.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use pa_agent::types::{AgentMessage, Message};
use pa_core::features::{FeatureStatus, SessionFeatureContext, publish_feature_status};
use pa_core::session_engine::side_model::{SideBill, SideModel, SideRequest};

use crate::historian;
use crate::state::{self, ContextState};
use crate::transform::{self, Held, Inputs, Job, Placement, Report};

/// The provider's prompt cache is assumed cold after this long idle when
/// the provider did not say how long it keeps this conversation's prefix
/// (`pa_ai::conversation_cache`: an hour for a subscriber's main
/// conversation).
const CACHE_IDLE_MS: u64 = 5 * 60 * 1_000;
/// The historian's backoff after one failure...
const RETRY_MS: u64 = 10 * 60 * 1_000;
/// ...and after three in a row.
const LONG_RETRY_MS: u64 = 60 * 60 * 1_000;
/// `0`/`off`/`false` runs no historian.
pub(crate) const HISTORIAN_ENV: &str = "PRIME_AGENT_CONTEXT_HISTORIAN";

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

pub(crate) fn switched_off(var: &str) -> bool {
    std::env::var(var).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

/// The last request: what was sent from, and what it saw.
#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    pub(crate) raw: Arc<Vec<AgentMessage>>,
    pub(crate) report: Report,
}

/// One session.
pub(crate) struct ContextSession {
    pub(crate) session_id: String,
    store: Option<state::Store>,
    pub(crate) window: usize,
    /// The session model's `provider/id`, logged beside the window.
    pub(crate) model_id: String,
    /// The model the window was last measured for (logged when it changes).
    measured_model: Mutex<String>,
    /// Where the model registry lives (`agent dir`, `cwd`), to look up the
    /// window of a model the session switched to; `None` keeps the session's.
    registry_dirs: Option<(PathBuf, PathBuf)>,
    /// Windows already looked up, by `provider/id` (0: unknown).
    windows: Mutex<std::collections::HashMap<String, usize>>,
    /// Limits providers reported when they refused a request as too long,
    /// by `provider/id`: they cap the catalog's window for that model.
    detected: Mutex<std::collections::HashMap<String, usize>>,
    /// The last request's model (`provider/id`, catalog window), for a pass
    /// that is not a request (`ctx.*` recomputes).
    last_target: Mutex<Option<(String, usize)>>,
    /// The input a provider refused as too long, until the next request
    /// takes it as its usage floor (which puts it in the emergency band).
    overflow_floor: AtomicU64,
    pub(crate) state: Mutex<ContextState>,
    pub(crate) last: Mutex<Option<Snapshot>>,
    last_request_ms: AtomicU64,
    historian_running: AtomicBool,
    published_queued: AtomicU64,
    /// The historian's model and its selector; `None` runs no historian.
    model: Option<(SideModel, String)>,
}

impl ContextSession {
    /// The session of `context`, its state loaded from the session
    /// artifacts (in memory only without them).
    pub(crate) fn new(context: &SessionFeatureContext) -> Self {
        let store = context.session_artifact_dir.as_deref().map(|artifacts| {
            state::Store::new(
                state::open_db(&context.agent_dir),
                &context.session_id,
                artifacts,
            )
        });
        // A subagent has no historian (magic-context's session modes): its
        // tags, drops, emergency drop and nudges are all it gets.
        let model = (context.rlm_depth == 0 && !switched_off(HISTORIAN_ENV) && !context.daemonless)
            .then(|| {
                let selector =
                    pa_core::settings::SettingsManager::create(&context.cwd, &context.agent_dir)
                        .get_auxiliary_model()
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            format!("{}/{}", context.model.provider, context.model.id)
                        });
                (
                    SideModel::Selector {
                        selector: selector.clone(),
                        agent_dir: context.agent_dir.clone(),
                        cwd: context.cwd.clone(),
                    },
                    selector,
                )
            });
        let state = store.as_ref().map(state::Store::load).unwrap_or_default();
        let session = Self {
            session_id: context.session_id.clone(),
            store,
            window: usize::try_from(context.model.context_window).unwrap_or(usize::MAX),
            model_id: format!("{}/{}", context.model.provider, context.model.id),
            measured_model: Mutex::new(String::new()),
            registry_dirs: Some((context.agent_dir.clone(), context.cwd.clone())),
            windows: Mutex::new(std::collections::HashMap::new()),
            detected: Mutex::new(std::collections::HashMap::new()),
            last_target: Mutex::new(None),
            overflow_floor: AtomicU64::new(0),
            state: Mutex::new(state),
            last: Mutex::new(None),
            last_request_ms: AtomicU64::new(0),
            historian_running: AtomicBool::new(false),
            published_queued: AtomicU64::new(0),
            model,
        };
        tracing::info!(
            target: "pa_context",
            session = %session.session_id,
            model = %session.model_id,
            window = session.window,
            "context manager attached"
        );
        session
    }

    /// Persist `state` (best effort: a failed write keeps the in-memory
    /// state, which the next change retries).
    pub(crate) fn save(&self, state: &ContextState) {
        if let Some(store) = &self.store
            && let Err(error) = store.save(state)
        {
            tracing::warn!(target: "pa_context", %error, "context state not saved");
        }
    }

    /// Change the state under its lock and persist it.
    pub(crate) fn update<R>(&self, change: impl FnOnce(&mut ContextState) -> R) -> R {
        let snapshot = self.snapshot();
        let (result, queued) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let result = change(&mut state);
            self.save(&state);
            let queued = Self::queued_tokens(&state, snapshot.as_ref().map(|s| &s.report));
            (result, queued)
        };
        self.publish_queued(queued);
        result
    }

    /// Tokens the queued drops will free, measured by the last request's
    /// report; a tag queued since then is priced from its output entry.
    pub(crate) fn queued_tokens(state: &ContextState, report: Option<&Report>) -> usize {
        let Some(report) = report else {
            return 0;
        };
        state
            .queued
            .iter()
            .map(|tag| {
                report
                    .queued
                    .iter()
                    .find(|(queued, _)| queued == tag)
                    .map(|(_, tokens)| *tokens)
                    .or_else(|| {
                        report
                            .outputs
                            .iter()
                            .find(|output| output.tag == *tag)
                            .map(|output| output.tokens)
                    })
                    .unwrap_or(0)
            })
            .sum()
    }

    fn publish_queued(&self, queued: usize) {
        if self.published_queued.swap(queued as u64, Ordering::Relaxed) == queued as u64 {
            return;
        }
        publish_feature_status(
            &self.session_id,
            FeatureStatus {
                feature: "context".into(),
                line: None,
                status: serde_json::json!({ "queuedTokens": queued }),
            },
        );
    }

    /// The window to measure `messages` against, and its model.
    ///
    /// The model the request goes to (`target`: `provider/id` and its
    /// catalog window) decides: a model switch changes the window before any
    /// reply from the new model exists. Going by the newest reply's model,
    /// the 2026-11-21 session switched from a 1M to a 200k model and its
    /// next request measured 269k tokens against 1M and went out unreduced,
    /// to be refused. Without a target (a pass that is not a request) the
    /// last request's target decides; before any request, the newest
    /// reply's model (the 2026-11-20 200k->1M switch), else the session's.
    /// A limit a provider reported for the model caps its window.
    fn current_window(
        &self,
        messages: &[AgentMessage],
        target: Option<(&str, &str, usize)>,
    ) -> (usize, String) {
        let (window, id) = self.catalog_window(messages, target);
        let detected = self
            .detected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .copied();
        match detected {
            Some(limit) if window == 0 || limit < window => (limit, id),
            _ => (window, id),
        }
    }

    fn catalog_window(
        &self,
        messages: &[AgentMessage],
        target: Option<(&str, &str, usize)>,
    ) -> (usize, String) {
        if let Some((provider, model, catalog)) = target {
            let id = format!("{provider}/{model}");
            let window = if id == self.model_id {
                self.window
            } else {
                match self.window_of(provider, model, &id) {
                    0 => catalog,
                    window => window,
                }
            };
            if window > 0 {
                *self
                    .last_target
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some((id.clone(), window));
                return (window, id);
            }
        }
        if let Some((id, window)) = self
            .last_target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return (window, id);
        }
        let latest = messages.iter().rev().find_map(|message| match message {
            AgentMessage::Standard(Message::Assistant(reply)) => Some(reply),
            _ => None,
        });
        if let Some(reply) = latest {
            let id = format!("{}/{}", reply.provider, reply.model);
            if id != self.model_id {
                let window = self.window_of(&reply.provider, &reply.model, &id);
                if window > 0 {
                    return (window, id);
                }
            }
        }
        (self.window, self.model_id.clone())
    }

    /// A finished reply: when a provider refused the request as too long,
    /// remember the limit it reported for that model and the input it
    /// refused, so the next request measures against the real limit and
    /// starts at least that full (magic-context's overflow recovery: the
    /// emergency drop and the historian run on the next pass instead of the
    /// same request being refused again).
    pub(crate) fn observe_reply(&self, reply: &pa_agent::types::AssistantMessage) {
        if reply.stop_reason != pa_agent::types::StopReason::Error {
            return;
        }
        let Some(overflow) = reply
            .error_message
            .as_deref()
            .and_then(crate::overflow::detect)
        else {
            return;
        };
        let id = format!("{}/{}", reply.provider, reply.model);
        if let Some(limit) = overflow.limit {
            self.detected
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id.clone(), limit);
        }
        if let Some(input) = overflow.input {
            self.overflow_floor
                .store(u64::try_from(input).unwrap_or(u64::MAX), Ordering::SeqCst);
        }
        tracing::warn!(
            target: "pa_context",
            session = %self.session_id,
            model = %id,
            limit = overflow.limit,
            input = overflow.input,
            "provider refused the request as too long; the next request runs the emergency drop against the reported limit"
        );
    }

    /// A model's window from the session's model registry (models.json and
    /// the provider catalog, what `prime-agent model list` shows), looked up
    /// once per model; 0 when it is unknown.
    fn window_of(&self, provider: &str, model: &str, id: &str) -> usize {
        if let Some(window) = self
            .windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
        {
            return *window;
        }
        let window = self
            .registry_dirs
            .as_ref()
            .and_then(|(agent_dir, cwd)| {
                pa_core::models::ModelRegistry::for_session(agent_dir, cwd.clone())
                    .get_all()
                    .iter()
                    .find(|candidate| candidate.provider == provider && candidate.id == model)
                    .map(|candidate| candidate.context_window)
            })
            .or_else(|| {
                pa_ai::models_generated::get_model(provider, model)
                    .map(|model| model.context_window)
            })
            .and_then(|window| usize::try_from(window).ok())
            .unwrap_or(0);
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_string(), window);
        window
    }

    /// One pass over `messages`: a request to `target` (`provider`, `id`,
    /// catalog window), or a recompute (`None`).
    #[expect(
        clippy::too_many_lines,
        reason = "one pass: the window and cache state, the transform under the state lock, and the log line each outcome owes"
    )]
    pub(crate) fn transform(
        self: &Arc<Self>,
        messages: Vec<AgentMessage>,
        target: Option<(&str, &str, usize)>,
    ) -> Vec<AgentMessage> {
        let now = now_ms();
        // Only a request touches the provider's cache: a `ctx.*` recompute must
        // not make an idle (cold) cache look warm to the request that follows.
        let previous = if target.is_some() {
            self.last_request_ms.swap(now, Ordering::SeqCst)
        } else {
            self.last_request_ms.load(Ordering::SeqCst)
        };
        let lifetime =
            pa_ai::conversation_cache::lifetime_ms(&self.session_id).unwrap_or(CACHE_IDLE_MS);
        let cold = previous == 0 || now.saturating_sub(previous) >= lifetime;
        let (window, model_id) = self.current_window(&messages, target);
        // Only a request consumes the floor a refused request left.
        let min_usage = if target.is_some() {
            usize::try_from(self.overflow_floor.swap(0, Ordering::SeqCst)).unwrap_or(usize::MAX)
        } else {
            0
        };
        {
            let mut measured = self
                .measured_model
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if *measured != model_id {
                if !measured.is_empty() {
                    tracing::info!(
                        target: "pa_context",
                        session = %self.session_id,
                        model = %model_id,
                        window,
                        "context window follows a model change"
                    );
                }
                measured.clone_from(&model_id);
            }
        }
        let raw = Arc::new(messages);
        let (out, report, queued) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let before = state.clone();
            let (out, report) = transform::run(
                &raw,
                &mut state,
                &Inputs {
                    window,
                    cold,
                    min_usage,
                },
            );
            if *state != before {
                self.save(&state);
            }
            let queued = Self::queued_tokens(&state, Some(&report));
            (out, report, queued)
        };
        // A rewrite on a warm cache costs the provider's cache after the first
        // changed message: each one is logged with what it dropped and how
        // full the window was.
        match report.held {
            Some(Held::Flush) => tracing::debug!(
                target: "pa_context",
                session = %self.session_id,
                usage = report.usage,
                "ctx.flush held until the cache is cold or the context passes the execute share"
            ),
            Some(Held::Pressure) => tracing::debug!(
                target: "pa_context",
                session = %self.session_id,
                usage = report.usage,
                "pressure rewrite held: it would free too little to pay for the warm cache"
            ),
            None => {}
        }
        if report.permitted && !cold && report.changed {
            tracing::info!(
                target: "pa_context",
                session = %self.session_id,
                model = %model_id,
                window,
                usage = report.usage,
                full_pct = (report.share() * 100.0).round(),
                emergency_dropped = report.emergency_dropped.len(),
                pressure_dropped = report.pressure_dropped.len(),
                superseded = report.superseded.len(),
                freed_tokens = report.freed_tokens,
                "context rewrite on a warm cache"
            );
        } else if !report.emergency_dropped.is_empty() {
            tracing::info!(
                target: "pa_context",
                session = %self.session_id,
                model = %model_id,
                window,
                usage = report.usage,
                dropped = report.emergency_dropped.len(),
                freed_tokens = report.freed_tokens,
                "emergency drop"
            );
        }
        match report.placement {
            Placement::Exact => {}
            Placement::Repaired { anchors, dropped } => tracing::info!(
                target: "pa_context",
                session = %self.session_id,
                anchors,
                dropped,
                "folded history repaired: anchors re-found through their tool outputs, compartments whose messages are gone dropped"
            ),
            Placement::Unplaced => tracing::warn!(
                target: "pa_context",
                session = %self.session_id,
                usage = report.usage,
                "the folded history names no span of this conversation; the request carries it raw"
            ),
        }
        if !report.superseded.is_empty() {
            tracing::info!(
                target: "pa_context",
                session = %self.session_id,
                tags = ?report.superseded,
                "superseded tool outputs dropped"
            );
        }
        if let Some(job) = report.job.clone() {
            self.start_historian(job, now);
        }
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(Snapshot { raw, report });
        self.publish_queued(queued);
        out
    }

    /// The last request's snapshot.
    pub(crate) fn snapshot(&self) -> Option<Snapshot> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether a historian run is in flight.
    pub(crate) fn historian_running(&self) -> bool {
        self.historian_running.load(Ordering::SeqCst)
    }

    /// Whether this session runs a historian (a subagent does not).
    pub(crate) fn has_historian(&self) -> bool {
        self.model.is_some()
    }

    fn start_historian(self: &Arc<Self>, job: Job, now: u64) {
        let Some((model, selector)) = self.model.clone() else {
            return;
        };
        if now
            < self
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .historian
                .retry_after_ms
        {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self
            .historian_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let session = Arc::clone(self);
        runtime.spawn(async move {
            // The fold runs as its own task, so a panic in it (the
            // 2026-12-01 range clamp) is a failed run with its backoff, not
            // a historian that stays marked running for the worker's life.
            let fold = {
                let session = Arc::clone(&session);
                let job = job.clone();
                tokio::spawn(async move { session.fold(&model, &job).await })
            };
            let outcome = fold
                .await
                .unwrap_or_else(|failure| Err(anyhow::anyhow!("the historian failed: {failure}")));
            session.publish(&job, outcome, &selector);
            session.historian_running.store(false, Ordering::SeqCst);
        });
    }

    async fn fold(&self, model: &SideModel, job: &Job) -> anyhow::Result<Vec<state::Compartment>> {
        let reply = model
            .complete(
                SideRequest::single(historian::HISTORIAN_SYSTEM_PROMPT, historian::prompt(job)),
                SideBill {
                    session_id: &self.session_id,
                    source: "context",
                },
            )
            .await?;
        historian::parse(&reply, job)
    }

    /// Record a run's outcome: its compartments when the history it
    /// continues is still the published one, else nothing (a compaction or
    /// another run moved it); a failure backs off.
    pub(crate) fn publish(
        &self,
        job: &Job,
        outcome: anyhow::Result<Vec<state::Compartment>>,
        selector: &str,
    ) {
        self.update(|state| match outcome {
            Ok(compartments) => {
                let current = state.compartments.iter().rev().find_map(|c| c.end_key.clone());
                if current != job.after {
                    tracing::debug!(target: "pa_context", "historian result is stale; dropped");
                    return;
                }
                tracing::info!(
                    target: "pa_context",
                    compartments = compartments.len(),
                    tokens = job.tokens,
                    model = selector,
                    "historian folded a range"
                );
                let published = now_ms();
                state
                    .compartments
                    .extend(compartments.into_iter().map(|mut compartment| {
                        compartment.created_ms = published;
                        compartment
                    }));
                state.historian.failures = 0;
                state.historian.retry_after_ms = 0;
                state.historian.runs += 1;
                state.historian.last_error = None;
            }
            Err(error) => {
                let message = format!("{error:#}");
                tracing::warn!(target: "pa_context", error = %message, model = selector, "historian failed");
                state.historian.failures += 1;
                state.historian.retry_after_ms = now_ms()
                    + if state.historian.failures >= 3 {
                        LONG_RETRY_MS
                    } else {
                        RETRY_MS
                    };
                state.historian.last_error = Some(message.chars().take(300).collect());
            }
        });
    }
}
