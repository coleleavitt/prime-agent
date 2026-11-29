//! RLM child-usage attribution: the producer that folds a recursive
//! child's billable usage into the parent assistant row that spawned it
//! (TS `attributeChildUsage`). Divergence: Rust children are separate
//! worker processes, so the daemon's children registry delivers batches.

use std::collections::HashMap;

use pa_types::ai::Usage;
use pa_types::session::ChildUsageOrigin;
use pa_types::sync::MutexExt;

use super::model_usage::{MODEL_USAGE_CUSTOM_TYPE, ModelUsage};
use crate::session::billed_row::BilledRowSink;
use crate::session::manager::SessionManager;

/// Claude Code's `subagent_tokens` for one child: the latest call's
/// context (input plus cache reads and writes) plus every call's output,
/// so the final context size plus all output, not a billed sum.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubagentTokens {
    latest_context: u64,
    output: u64,
}

impl SubagentTokens {
    /// Fold one completed assistant call's usage.
    pub fn add(&mut self, usage: &Usage) {
        self.latest_context = usage
            .input
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write);
        self.output = self.output.saturating_add(usage.output);
    }

    #[must_use]
    pub fn total(self) -> u64 {
        self.latest_context.saturating_add(self.output)
    }
}

pub fn add_assistant_usage(total: &mut Usage, usage: &Usage) {
    // Saturating: a wrapping usage sum would underbill.
    total.input = total.input.saturating_add(usage.input);
    total.output = total.output.saturating_add(usage.output);
    total.cache_read = total.cache_read.saturating_add(usage.cache_read);
    total.cache_write = total.cache_write.saturating_add(usage.cache_write);
    total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
    total.cost.input = add_cost(total.cost.input, usage.cost.input);
    total.cost.output = add_cost(total.cost.output, usage.cost.output);
    total.cost.cache_read = add_cost(total.cost.cache_read, usage.cost.cache_read);
    total.cost.cache_write = add_cost(total.cost.cache_write, usage.cost.cache_write);
    total.cost.total = add_cost(total.cost.total, usage.cost.total);
}

/// The paid spend one settled assistant turn charges to goal budgets and
/// child attribution (upstream #1896): a completed turn charges its own
/// usage plus every discarded empty-turn attempt; an error or aborted turn
/// charges only the discarded attempts, which were paid normal-stop
/// requests. `None` when the turn charges nothing.
#[must_use]
pub fn chargeable_turn_usage(message: &pa_types::ai::AssistantMessage) -> Option<Usage> {
    let failed_turn = matches!(
        message.stop_reason,
        pa_types::ai::StopReason::Error | pa_types::ai::StopReason::Aborted
    );
    let discarded = message.discarded_usage.as_deref().unwrap_or_default();
    if failed_turn && discarded.is_empty() {
        return None;
    }
    let mut total = if failed_turn {
        Usage::default()
    } else {
        message.usage
    };
    for usage in discarded {
        add_assistant_usage(&mut total, usage);
    }
    Some(total)
}

/// TS cost math runs on plain numbers; `JsNumber` keeps the wire parity.
fn add_cost(total: pa_types::JsNumber, usage: pa_types::JsNumber) -> pa_types::JsNumber {
    pa_types::JsNumber(total.as_f64() + usage.as_f64())
}

/// Child work affects session-level billable totals, not the parent's
/// model-facing context size, so the context tokens are restored after the fold.
pub fn attribute_child_usage(parent_usage: &mut Usage, child_usage: &Usage) {
    let parent_context_tokens = super::compaction::calculate_context_tokens(parent_usage);
    add_assistant_usage(parent_usage, child_usage);
    parent_usage.total_tokens = parent_context_tokens;
}

/// Compare the immutable attribution identity using the transcript's JSON number decoding.
/// The aggregate is deliberately excluded: later children can advance it.
///
/// # Errors
///
/// Returns a serialization error if the supplied usage cannot use the wire representation.
pub fn child_usage_identity_matches(
    payload: &pa_types::session::ChildUsageAttributionEntry,
    target_id: &str,
    child_usage: Usage,
    origin: Option<ChildUsageOrigin>,
) -> std::io::Result<bool> {
    let wire_usage: Usage = serde_json::from_str(&serde_json::to_string(&child_usage)?)?;
    Ok(payload.target_id == target_id
        && (payload.child_usage == child_usage || payload.child_usage == wire_usage)
        && payload.origin == origin)
}

pub type RlmChildUsageFuture<'a, T> =
    std::pin::Pin<std::boxed::Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// A confirmed store result, carrying the current authoritative aggregate.
#[derive(Debug, Clone, Copy)]
pub enum ChildUsageAppendResult {
    /// First confirmed durable result for this owned attribution intent.
    Created(Usage),
    /// This ID was already confirmed; later children may have advanced the aggregate.
    Existing(Usage),
}

/// The attribution producer's durable transcript boundary. Implementations
/// serialize mutation under the session owner, compute the aggregate from
/// their own authoritative state, and return [`ChildUsageAppendResult::Existing`]
/// for a row id already in the store (the identity must match), appending one
/// row that carries the caller's id otherwise. Callers must preserve row ID,
/// target, child usage and origin across retries.
///
/// The same boundary records the session's own model calls made outside the
/// agent loop ([`ModelUsage`] rows), so they land in the durable transcript
/// the usage folds read.
pub trait RlmChildUsageStore: Send + Sync {
    fn last_assistant(&self) -> RlmChildUsageFuture<'_, Option<(String, Usage)>>;

    fn append_attribution(
        &self,
        row_id: &str,
        target_id: &str,
        child_usage: Usage,
        origin: Option<ChildUsageOrigin>,
    ) -> RlmChildUsageFuture<'_, std::io::Result<ChildUsageAppendResult>>;

    /// Append one [`ModelUsage`] row to the transcript of `session_id`, the
    /// session the bill was made in. A store that has since moved to another
    /// session refuses the row instead of charging the replacement.
    fn append_model_usage(
        &self,
        session_id: String,
        usage: ModelUsage,
    ) -> RlmChildUsageFuture<'_, std::io::Result<()>>;

    /// Report every row this store appends from now on that bills a model
    /// call: the store is the one place each billed row lands exactly once.
    fn observe_billed_rows(&self, sink: BilledRowSink) -> RlmChildUsageFuture<'_, ()>;
}

pub(crate) struct SessionUsageStore(pub(crate) std::sync::Arc<tokio::sync::Mutex<SessionManager>>);

impl RlmChildUsageStore for SessionUsageStore {
    fn last_assistant(&self) -> RlmChildUsageFuture<'_, Option<(String, Usage)>> {
        let session = std::sync::Arc::clone(&self.0);
        Box::pin(async move {
            let session = session.lock().await;
            session
                .retained_entries()
                .iter()
                .rev()
                .find_map(last_assistant_row)
        })
    }

    fn append_attribution(
        &self,
        row_id: &str,
        target_id: &str,
        child_usage: Usage,
        origin: Option<ChildUsageOrigin>,
    ) -> RlmChildUsageFuture<'_, std::io::Result<ChildUsageAppendResult>> {
        let session = std::sync::Arc::clone(&self.0);
        let target_id = target_id.to_string();
        let row_id = row_id.to_string();
        Box::pin(async move {
            let mut session = session.lock().await;
            // The thin idempotency check: a row this id already wrote is
            // confirmed, whatever the caller's last attempt returned. The
            // retained scan is the same view `last_assistant` reads, so a
            // windowed manager answers instead of asserting full history.
            let existing = session
                .retained_entries()
                .iter()
                .rev()
                .find(|entry| entry.id() == Some(row_id.as_str()));
            if let Some(entry) = existing {
                let pa_types::session::FileEntry::ChildUsageAttributed { payload, .. } = entry
                else {
                    return Err(attribution_id_collision());
                };
                if !child_usage_identity_matches(payload, &target_id, child_usage, origin)? {
                    return Err(attribution_id_collision());
                }
                return Ok(ChildUsageAppendResult::Existing(target_assistant_usage(
                    &session, &target_id,
                )?));
            }
            let mut aggregate = target_assistant_usage(&session, &target_id)?;
            attribute_child_usage(&mut aggregate, &child_usage);
            session.append_child_usage_attribution(
                &row_id,
                &target_id,
                child_usage,
                aggregate,
                origin,
            )?;
            Ok(ChildUsageAppendResult::Created(aggregate))
        })
    }

    /// The wrapped manager stays on one session for the store's lifetime.
    fn append_model_usage(
        &self,
        _session_id: String,
        usage: ModelUsage,
    ) -> RlmChildUsageFuture<'_, std::io::Result<()>> {
        let session = std::sync::Arc::clone(&self.0);
        Box::pin(async move {
            let data = serde_json::to_value(&usage)?;
            session
                .lock()
                .await
                .append_custom_entry(MODEL_USAGE_CUSTOM_TYPE, Some(data))?;
            Ok(())
        })
    }

    fn observe_billed_rows(&self, sink: BilledRowSink) -> RlmChildUsageFuture<'_, ()> {
        Box::pin(async move { self.0.lock().await.on_billed_row(sink) })
    }
}

/// The duplicate retry of an id that landed under another identity is a
/// transcript bug, not a retry: refuse it instead of folding twice.
fn attribution_id_collision() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "attribution ID collision")
}

/// The target assistant row's current usage: the running aggregate, since
/// every attribution append folds its aggregate back into the row. The
/// retained scan answers on a windowed manager too, where the by-id
/// lookup's full-history assertion would panic.
fn target_assistant_usage(session: &SessionManager, target_id: &str) -> std::io::Result<Usage> {
    session
        .retained_entries()
        .iter()
        .rev()
        .find_map(|entry| match entry {
            pa_types::session::FileEntry::Message {
                message: pa_types::session::AgentMessage::Assistant(assistant),
                ..
            } if entry.id() == Some(target_id) => Some(assistant.usage),
            _ => None,
        })
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Assistant message entry {target_id} not found"),
            )
        })
}

/// Per-origin batches in first-seen order.
#[derive(Debug, Clone)]
pub struct RlmChildUsageReport {
    /// Frozen observation identity; clones and retries must preserve this ID.
    pub report_id: String,
    pub rlm_child_id: String,
    pub batches: Vec<(ChildUsageOrigin, Usage)>,
}

/// The producer the daemon's child observation feeds: spawn registration
/// plus the durable flush. One instance per session engine.
pub struct RlmChildUsageAttributions {
    store: std::sync::Arc<dyn RlmChildUsageStore>,
    /// Last confirmed aggregate per parent row; held to serialize report handoffs.
    /// The store owns the authoritative aggregate calculation, including retries.
    bases: tokio::sync::Mutex<HashMap<String, Usage>>,
    /// The parent assistant row each child attributes to, captured at spawn;
    /// dropped in [`Self::forget_child`].
    children: std::sync::Mutex<HashMap<String, String>>,
    /// The `rlm_child_*` session counters' handle (`None` in sessions
    /// without telemetry — subagents never double-report).
    telemetry: std::sync::Mutex<Option<std::sync::Arc<super::telemetry::SessionTelemetry>>>,
    /// The successor a rebuild handed observation to; a post-rebuild
    /// chain never silently drops a late batch.
    forward: std::sync::Mutex<Option<std::sync::Arc<RlmChildUsageAttributions>>>,
    /// Weak back-pointer to the replaced producer, consulted for a
    /// registration the adoption copy raced.
    fallback: std::sync::Mutex<Option<std::sync::Weak<RlmChildUsageAttributions>>>,
}

impl RlmChildUsageAttributions {
    pub fn new(store: std::sync::Arc<dyn RlmChildUsageStore>) -> Self {
        Self {
            store,
            bases: tokio::sync::Mutex::new(HashMap::new()),
            children: std::sync::Mutex::new(HashMap::new()),
            telemetry: std::sync::Mutex::new(None),
            forward: std::sync::Mutex::new(None),
            fallback: std::sync::Mutex::new(None),
        }
    }

    /// The session's durable usage store.
    #[must_use]
    pub fn store(&self) -> std::sync::Arc<dyn RlmChildUsageStore> {
        std::sync::Arc::clone(&self.store)
    }

    /// Bind the telemetry handle the `rlm_child_*` session counters count
    /// through (the engine wiring installs it
    /// once the session telemetry is assembled; depth-0 sessions only).
    pub fn set_telemetry(&self, telemetry: std::sync::Arc<super::telemetry::SessionTelemetry>) {
        *self.telemetry.lock_or_recover() = Some(telemetry);
    }

    /// The child attributes to the parent's last assistant row; that row's usage becomes the
    /// aggregate base. No assistant row leaves the child unregistered, its reports drop.
    pub async fn register_spawn(&self, rlm_child_id: &str) {
        // The guard drops at its statement end (held across the forwarded await it is not
        // Send); the recursion is boxed so a rebuild chain forwards across successors.
        let forward = self.forward.lock_or_recover().clone();
        if let Some(forward) = forward {
            Box::pin(async move { forward.register_spawn(rlm_child_id).await }).await;
            return;
        }
        let target = self.store.last_assistant().await;
        if let Some((target_id, usage)) = target {
            // Seed the base BEFORE the registration publishes: a report finding the entry
            // must not compute from the default (or_insert preserves a broken first aggregate).
            let mut bases = self.bases.lock().await;
            bases.entry(target_id.clone()).or_insert(usage);
            drop(bases);
            self.children
                .lock_or_recover()
                .insert(rlm_child_id.to_string(), target_id);
        }
    }

    /// Flush one observed report: batches fold into the target row's cumulative aggregate,
    /// one durable `child_usage_attributed` row per batch. Returns whether every batch
    /// persisted (nothing owed — an unregistered or forgotten child has no durable target,
    /// and retrying cannot help — counts as persisted); a failed append is logged and stops
    /// the flush, leaving the rest for the next observation's retry.
    pub async fn record_child_usage(&self, report: RlmChildUsageReport) -> bool {
        let forward = self.forward.lock_or_recover().clone();
        if let Some(forward) = forward {
            return Box::pin(async move { forward.record_child_usage(report).await }).await;
        }
        // The guard drops at its own statement: a scrutinee temp held
        // across the fallback await is not Send.
        let registered = self
            .children
            .lock_or_recover()
            .get(&report.rlm_child_id)
            .cloned();
        let target_id = match registered {
            Some(target_id) => target_id,
            None => match self.adopt_from_fallback(&report.rlm_child_id).await {
                Some(target_id) => target_id,
                None => {
                    // Never registered here (raced a rebuild, or the
                    // child outlived its engine): no durable target.
                    return true;
                }
            },
        };
        let mut bases = self.bases.lock().await;
        // The forward re-check runs WITH the bases lock held: a handoff that armed
        // mid-report blocks its bases copy on this lock, so the adoption carries it.
        let forward = self.forward.lock_or_recover().clone();
        if let Some(forward) = forward {
            // Release the bases BEFORE forwarding: the successor's fallback
            // consult re-locks THIS producer's bases (a tokio Mutex is not
            // reentrant); holding it across the await would deadlock the
            // handoff path and the adoption.
            drop(bases);
            return Box::pin(async move { forward.record_child_usage(report).await }).await;
        }
        for (batch_index, (origin, usage)) in report.batches.into_iter().enumerate() {
            let row_id = format!("{}-{batch_index}", report.report_id);
            match self
                .store
                .append_attribution(&row_id, &target_id, usage, Some(origin))
                .await
            {
                Ok(result) => {
                    let (aggregate, created) = match result {
                        ChildUsageAppendResult::Created(aggregate) => (aggregate, true),
                        ChildUsageAppendResult::Existing(aggregate) => (aggregate, false),
                    };
                    bases.insert(target_id.clone(), aggregate);
                    if let Some(telemetry) = self
                        .telemetry
                        .lock_or_recover()
                        .as_ref()
                        .filter(|_| created)
                    {
                        telemetry.note_child_usage_attributed(
                            usage.input,
                            usage.output,
                            usage.cache_read,
                            usage.cache_write,
                            usage.cost.total.as_f64(),
                        );
                    }
                }
                Err(error) => {
                    eprintln!("pa-core: RLM child usage attribution not persisted: {error}");
                    return false;
                }
            }
        }
        true
    }

    /// A rebuild keeps the session's live children: adopt the retired
    /// registrations and bases before observing, or a post-swap report drops
    /// or the chain restarts from the spawn-time base and double-counts.
    pub async fn adopt_registrations(self: &std::sync::Arc<Self>, retired: &std::sync::Arc<Self>) {
        // The handoff goes FIRST: in-flight work on the retired side holds its locks
        // across its flow, so the copies below serialize with it; late arrivals land
        // on the successor through the forward.
        *retired.forward.lock_or_recover() = Some(std::sync::Arc::clone(self));
        *self.fallback.lock_or_recover() = Some(std::sync::Arc::downgrade(retired));
        {
            let retired_children = retired.children.lock_or_recover();
            let mut children = self.children.lock_or_recover();
            for (rlm_child_id, target_id) in retired_children.iter() {
                children
                    .entry(rlm_child_id.clone())
                    .or_insert_with(|| target_id.clone());
            }
        }
        let retired_bases = retired.bases.lock().await;
        let mut bases = self.bases.lock().await;
        for (target_id, base) in retired_bases.iter() {
            bases.entry(target_id.clone()).or_insert_with(|| *base);
        }
    }

    /// The live ancestor chain, newest first; a cycle cannot form and a dropped producer
    /// ends the walk. The walk reaches a raced registration after the SECOND rebuild,
    /// where the one-hop back-pointer stops at the middle producer.
    fn fallback_chain(&self) -> Vec<std::sync::Arc<Self>> {
        let mut chain = Vec::new();
        let mut link = self.fallback.lock_or_recover().clone();
        while let Some(ref weak) = link {
            let Some(producer) = weak.upgrade() else {
                break;
            };
            link.clone_from(&producer.fallback.lock_or_recover());
            chain.push(producer);
        }
        chain
    }

    async fn adopt_from_fallback(&self, rlm_child_id: &str) -> Option<String> {
        let chain = self.fallback_chain();
        let mut target: Option<String> = None;
        for producer in &chain {
            let retired_children = producer.children.lock_or_recover();
            if let Some(found) = retired_children.get(rlm_child_id) {
                target = Some(found.clone());
                break;
            }
        }
        let target_id = target?;
        {
            let mut children = self.children.lock_or_recover();
            children
                .entry(rlm_child_id.to_string())
                .or_insert_with(|| target_id.clone());
        }
        // The newest ancestor carrying the base wins (a deeper hop
        // predates a nearer update).
        for producer in &chain {
            let retired_bases = producer.bases.lock().await;
            if let Some(base) = retired_bases.get(&target_id) {
                let mut bases = self.bases.lock().await;
                bases.entry(target_id.clone()).or_insert(*base);
                break;
            }
        }
        Some(target_id)
    }

    /// Drop one child's registration once its final observation lands; the
    /// aggregate base stays. The retired side's copy is pruned too, so a
    /// straggler cannot resurrect it through the fallback.
    pub fn forget_child(&self, rlm_child_id: &str) -> impl std::future::Future<Output = ()> {
        self.children.lock_or_recover().remove(rlm_child_id);
        let fallback = self.fallback.lock_or_recover().clone();
        if let Some(fallback) = fallback.and_then(|weak| weak.upgrade()) {
            // A separate lock section on purpose: the fallback consult
            // takes the maps the other way around.
            fallback.children.lock_or_recover().remove(rlm_child_id);
        }
        std::future::ready(())
    }
}

/// Any assistant row counts — no stop-reason filter (TS `_findLastAssistantMessage`).
fn last_assistant_row(entry: &pa_types::session::FileEntry) -> Option<(String, Usage)> {
    let pa_types::session::FileEntry::Message {
        message: pa_types::session::AgentMessage::Assistant(assistant),
        base,
    } = entry
    else {
        return None;
    };
    base.id.clone().map(|id| (id, assistant.usage))
}

/// The sink contract the daemon's children registry drives. Object-safe
/// (stored behind `Arc<dyn ...>`), so implementations box their futures.
pub trait RlmChildUsageSink: Send + Sync {
    fn record(
        &self,
        report: RlmChildUsageReport,
    ) -> std::pin::Pin<std::boxed::Box<dyn std::future::Future<Output = bool> + Send + '_>>;

    /// Drop the registration so sequential children do not accumulate.
    fn forget(
        &self,
        rlm_child_id: &str,
    ) -> std::pin::Pin<std::boxed::Box<dyn std::future::Future<Output = ()> + Send + '_>>;
}
