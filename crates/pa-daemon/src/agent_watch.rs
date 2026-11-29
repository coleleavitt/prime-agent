//! Quiet agent watches (swarm PR E, TS `core/agent-watch.ts`): the
//! subscription registry behind `watch.agent` and the range-only notice
//! formatters shared by both watches.
//!
//! `watch.agent` subscribes a session to one direct child's activity.
//! Notices carry message-index ranges and status transitions only — never
//! content — so an orchestrator sees that a child progressed without a
//! second wakeup per message. Quiet by default: nothing emits until a
//! subscription is registered, and even then notices are ranges only. On
//! the digest lane the events land in the inbox and wake the session once
//! per batch (the receiving worker owns that routing; this module owns the
//! registry the poller drives).

/// TS `AGENT_WATCH_MAX_ACTIVE`: active subscriptions per session.
pub const AGENT_WATCH_MAX_ACTIVE: usize = 64;
/// TS `AGENT_WATCH_MAX_TOTAL`: lifetime registrations per session.
pub const AGENT_WATCH_MAX_TOTAL: usize = 1_024;
/// TS `AGENT_WATCH_POLL_INTERVAL_MS`: the one shared poll cadence.
pub const AGENT_WATCH_POLL_INTERVAL_MS: std::time::Duration = std::time::Duration::from_secs(5);

/// TS `AGENT_WATCH_NOTICE_CUSTOM_TYPE`: the custom row of a push-lane
/// watch notice (display: false).
pub const AGENT_WATCH_NOTICE_CUSTOM_TYPE: &str = "agent_watch_notice";

/// One registered watch: a direct child plus its baselines.
#[derive(Debug, Clone)]
pub struct AgentWatchSubscription {
    pub id: String,
    /// The child's live active session id — the supervisor-routable key the
    /// poller queries (`get_state` routes by `activeSessionId`, never by
    /// the RLM child id).
    pub active_session_id: String,
    pub child_name: String,
    pub last_seen_messages: u64,
    pub last_status: String,
    /// The registration sequence: every (re-)registration assigns a fresh
    /// one, so a poll pass can discard snapshots captured before the
    /// subscription it snapshotted was replaced (a re-registration
    /// re-baselined it with a fresher count; a stale lower count must not
    /// masquerade as compaction and move the baseline backwards).
    pub registration_seq: u64,
}

impl AgentWatchSubscription {
    /// The `rlm.watch.agent_list` row (TS `listAgentWatches`).
    #[must_use]
    pub fn list_row(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "childName": self.child_name,
            "messages": self.last_seen_messages,
            "status": self.last_status,
        })
    }
}

/// One child's activity snapshot (the poller's input).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentWatchSnapshot {
    pub message_count: u64,
    pub status: String,
}

/// Emitted per change batch: ranges only, no content (TS `AgentWatchEvent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentWatchEvent {
    pub subscription_id: String,
    pub child_name: String,
    /// Inclusive start index of new messages (0-based transcript index).
    pub from_index: u64,
    /// Exclusive end index of new messages.
    pub to_index: u64,
    /// Status transition, when the child's status changed; else `None`.
    pub status_change: Option<(String, String)>,
}

/// The per-poll inputs (TS `AgentWatchState`): the snapshot provider and
/// the event sink.
pub struct AgentWatchState<'a> {
    pub message_count: &'a dyn Fn(&str) -> Option<AgentWatchSnapshot>,
    pub on_event: &'a mut dyn FnMut(AgentWatchEvent),
}

/// The subscription registry: per-child baselines, the active/total limits,
/// and the poll that emits one event per child with changes (TS
/// `AgentWatchRegistry`).
#[derive(Debug, Default)]
pub struct AgentWatchRegistry {
    subscriptions: std::collections::HashMap<String, AgentWatchSubscription>,
    /// The registration sequence (the TS `Map` keeps insertion order; a
    /// bare `HashMap` does not), so `list` and `poll` visit the
    /// subscriptions in the order they registered.
    order: Vec<String>,
    total_registered: usize,
    /// The next `registration_seq` (every register assigns a fresh one, so
    /// a re-registration of the same id is distinguishable from its
    /// previous incarnation).
    next_registration_seq: u64,
}

impl AgentWatchRegistry {
    /// Whether one more registration fits the lifetime limit (re-baselining
    /// callers check this BEFORE cancelling the active subscription, so a
    /// rejected replacement cannot silently drop it).
    #[must_use]
    pub fn can_register(&self) -> bool {
        self.total_registered < AGENT_WATCH_MAX_TOTAL
    }

    /// Register a direct child (the watch `id` embeds the RLM child id —
    /// `watch-agent-{child_id}` — at the engine's registration path; the
    /// subscription itself keys on the routable active session id).
    ///
    /// # Errors
    ///
    /// Returns an error when `id` is already registered or the active or
    /// total limit is reached.
    pub fn register(
        &mut self,
        id: &str,
        active_session_id: &str,
        child_name: &str,
        initial: AgentWatchSnapshot,
    ) -> anyhow::Result<AgentWatchSubscription> {
        if self.subscriptions.contains_key(id) {
            anyhow::bail!("Agent watch {id} already exists");
        }
        if self.subscriptions.len() >= AGENT_WATCH_MAX_ACTIVE {
            anyhow::bail!("Agent watch limit reached ({AGENT_WATCH_MAX_ACTIVE} active)");
        }
        if self.total_registered >= AGENT_WATCH_MAX_TOTAL {
            anyhow::bail!("Agent watch total limit reached ({AGENT_WATCH_MAX_TOTAL})");
        }
        let registration_seq = self.next_registration_seq;
        self.next_registration_seq += 1;
        let subscription = AgentWatchSubscription {
            id: id.to_string(),
            active_session_id: active_session_id.to_string(),
            child_name: child_name.to_string(),
            last_seen_messages: initial.message_count,
            last_status: initial.status,
            registration_seq,
        };
        self.subscriptions
            .insert(id.to_string(), subscription.clone());
        self.order.push(id.to_string());
        self.total_registered += 1;
        Ok(subscription)
    }

    /// Cancel one subscription (re-registration re-baselines by cancelling
    /// first, exactly like TS `registerAgentWatch`: the replacement
    /// re-registers at the END of the sequence, the TS `Map` delete+set).
    pub fn cancel(&mut self, id: &str) -> bool {
        if self.subscriptions.remove(id).is_some() {
            self.order.retain(|registered| registered != id);
            true
        } else {
            false
        }
    }

    /// The active subscriptions in registration order.
    #[must_use]
    pub fn list(&self) -> Vec<AgentWatchSubscription> {
        self.order
            .iter()
            .filter_map(|id| self.subscriptions.get(id))
            .cloned()
            .collect()
    }

    /// One subscription's registration sequence, when it is still the
    /// incarnation the poll pass snapshotted: `cancel` + `register`
    /// assigns a fresh one, so a poll pass can tell a replaced
    /// subscription from the one it captured its snapshots against.
    #[must_use]
    pub fn registration_seq(&self, id: &str) -> Option<u64> {
        self.subscriptions
            .get(id)
            .map(|subscription| subscription.registration_seq)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.subscriptions.is_empty()
    }

    /// Poll every subscription; emits one event per child with changes.
    /// A vanished child (no snapshot) is skipped: the baseline holds.
    pub fn poll(&mut self, state: &mut AgentWatchState<'_>) {
        for id in &self.order {
            let Some(subscription) = self.subscriptions.get_mut(id) else {
                continue;
            };
            // The snapshot provider is keyed by the child's ACTIVE SESSION
            // ID — the supervisor-routable form the poller queries
            // (`get_state` routes by `activeSessionId`).
            let Some(snapshot) = (state.message_count)(&subscription.active_session_id) else {
                continue;
            };
            let status_change = (snapshot.status != subscription.last_status).then(|| {
                let change = (
                    std::mem::take(&mut subscription.last_status),
                    snapshot.status.clone(),
                );
                subscription.last_status.clone_from(&snapshot.status);
                change
            });
            // A count BELOW the baseline (the child compacted: the store's
            // message count restarted from the kept window) re-baselines
            // silently — a shrink is a discontinuity, not negative growth,
            // and the watch must keep emitting ranges from the new count.
            if snapshot.message_count < subscription.last_seen_messages {
                subscription.last_seen_messages = snapshot.message_count;
            }
            let from_index = subscription.last_seen_messages;
            if snapshot.message_count > from_index || status_change.is_some() {
                subscription.last_seen_messages = snapshot.message_count;
                (state.on_event)(AgentWatchEvent {
                    subscription_id: subscription.id.clone(),
                    child_name: subscription.child_name.clone(),
                    from_index,
                    to_index: snapshot.message_count,
                    status_change,
                });
            }
        }
    }
}

/// The quiet notice text for one agent-watch event: ranges only (TS
/// `formatAgentWatchNotice`).
#[must_use]
pub fn format_agent_watch_notice(event: &AgentWatchEvent) -> String {
    let mut parts = vec![format!(
        "[watch-agent child:{}] messages {}..{}",
        event.child_name, event.from_index, event.to_index
    )];
    if event.to_index > event.from_index {
        parts.push(format!("(+{})", event.to_index - event.from_index));
    }
    if let Some((from, to)) = &event.status_change {
        parts.push(format!("status: {from} -> {to}"));
    }
    parts.join(" ")
}

/// The quiet notice text for one job-watch progress event: byte ranges
/// only (TS `formatJobWatchNotice`; the command label caps at 60 chars).
#[must_use]
pub fn format_job_watch_notice(pid: u64, from_bytes: u64, to_bytes: u64, command: &str) -> String {
    let command_label = if command.chars().count() > 60 {
        let clipped: String = command.chars().take(60).collect();
        format!("{clipped}...")
    } else {
        command.to_string()
    };
    format!(
        "[watch-job pid:{pid}] output +{} bytes ({from_bytes}..{to_bytes}) command: {command_label}",
        to_bytes.saturating_sub(from_bytes)
    )
}
