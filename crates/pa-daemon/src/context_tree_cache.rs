//! The `get_context_tree` children cache: the background refresh behind
//! `/context`'s children rows. The children walk is multi-second disk data
//! on a grown store, so it runs as a single-flight background refresh; a
//! snapshot from another session never serves. A cold cache serves the
//! live rows alone.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use crate::agent_engine::AgentSessionEngine;
use crate::state_getters::empty_usage;

/// The refresh poke window: a read older than this re-arms the background
/// walk (one walk in flight at a time). Bounds only the cached bodies.
pub(crate) const REFRESH_TTL: Duration = Duration::from_secs(1);

/// One completed background walk.
#[derive(Debug, Clone)]
pub(crate) struct CachedWalk {
    pub(crate) computed_at: Instant,
    /// The durable session id the walk resolved against: a replaced
    /// session (fork/switch) invalidates the snapshot on read.
    session_id: String,
    /// Live-child nodes keyed by the registry's child id (the walk's
    /// file-derived body; serve re-overlays the fresh identity).
    live_nodes: HashMap<String, Value>,
    /// Persisted child dirs' nodes, in the walk's mtime order.
    persisted: Vec<Value>,
    /// Exact roster identities whose files were tombstoned during this walk.
    excluded_snapshots: HashSet<String>,
}

/// The per-worker context-tree cache: the data swap under a std mutex
/// (never held across an await) plus the single-flight refresh guard.
#[derive(Debug, Default)]
pub(crate) struct ContextTreeCache {
    state: Mutex<Option<CachedWalk>>,
    refresh: tokio::sync::Mutex<()>,
    /// Child ids invalidated since the last walk stored: an in-flight walk
    /// that started BEFORE a deletion must not republish the child.
    invalidated: Mutex<HashSet<String>>,
    /// A poke that arrived while another walk held the guard and targets a
    /// session the in-flight walk does NOT serve: the completing walk
    /// re-arms it. The last poke wins.
    pending: Mutex<Option<(String, Option<PathBuf>)>>,
    /// The session the CURRENT in-flight walk serves (the published
    /// snapshot is NOT a proxy for it: after a fork the in-flight walk
    /// serves the new session while the published one is still the old).
    in_flight: Mutex<Option<String>>,
}

impl ContextTreeCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Assemble the `get_context_tree` children from the cache and the fresh
    /// live roster snapshot: every live child appears with its fresh identity
    /// and status over the cached body (or the usage-empty fallback), then
    /// the settled and persisted children minus any whose id went live.
    pub(crate) fn serve_children(
        &self,
        current_session_id: Option<&str>,
        snapshots: &[Value],
    ) -> Vec<Value> {
        let cached = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .filter(|walk| {
                // A snapshot from a previous session (fork/switch) is not
                // this session's tree: serve the live rows alone.
                Some(walk.session_id.as_str()) == current_session_id
            });
        let invalidated = {
            let invalidated = self
                .invalidated
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            invalidated.clone()
        };
        let deleted = |node: &Value| {
            node.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| invalidated.contains(id))
        };
        // A live row's cached body: the live-node entry first, then the
        // persisted row with the same id — a child that went live AFTER the
        // walk's roster snapshot often already carries real usage in `persisted`.
        let mut persisted_by_id: HashMap<String, Value> = HashMap::new();
        if let Some(walk) = cached.as_ref() {
            for node in &walk.persisted {
                if let Some(id) = node.get("id").and_then(Value::as_str) {
                    persisted_by_id.insert(id.to_string(), node.clone());
                }
            }
        }
        let mut children = Vec::with_capacity(
            snapshots.len() + cached.as_ref().map_or(0, |walk| walk.persisted.len()),
        );
        let mut live_ids: HashSet<String> = HashSet::with_capacity(snapshots.len());
        for snapshot in snapshots {
            let id = snapshot
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            live_ids.insert(id.to_string());
            if invalidated.contains(id)
                || cached
                    .as_ref()
                    .is_some_and(|walk| walk.excluded_snapshots.contains(&snapshot_key(snapshot)))
            {
                // A deletion that outran the roster removal: the row must not come back.
                continue;
            }
            let mut node = cached
                .as_ref()
                .and_then(|walk| walk.live_nodes.get(id))
                .cloned()
                .or_else(|| persisted_by_id.get(id).cloned())
                .unwrap_or_else(|| {
                    json!({
                        "ownUsage": empty_usage(),
                        "totalUsage": empty_usage(),
                        "children": [],
                    })
                });
            node["id"] = snapshot.get("id").cloned().unwrap_or(Value::Null);
            node["label"] = snapshot.get("label").cloned().unwrap_or(Value::Null);
            node["status"] = snapshot.get("status").cloned().unwrap_or(Value::Null);
            children.push(node);
        }
        if let Some(walk) = cached {
            // Settled since the refresh: keep the last cached body until the next refresh files it.
            children.extend(walk.live_nodes.into_values().filter(|node| {
                node.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !live_ids.contains(id))
                    && !deleted(node)
            }));
            children.extend(walk.persisted.into_iter().filter(|node| {
                node.get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !live_ids.contains(id))
                    && !deleted(node)
            }));
        }
        children
    }

    /// Drop one child's cached rows (the `delete_subagent` boundary): a
    /// deleted subagent leaves the tree immediately, not at the next refresh.
    pub(crate) fn invalidate_child(&self, child_id: &str) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(walk) = state.as_mut() {
                walk.live_nodes.remove(child_id);
                walk.persisted
                    .retain(|node| node.get("id").and_then(Value::as_str) != Some(child_id));
            }
        }
        self.invalidated
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(child_id.to_string());
    }

    /// Re-arm the background walk when the cached snapshot is missing, older
    /// than [`REFRESH_TTL`], or was taken for a DIFFERENT session. Single
    /// flight: while one walk is in progress, pokes return without spawning.
    pub(crate) fn poke_refresh(
        self: &Arc<Self>,
        engine: Arc<AgentSessionEngine>,
        agent_dir: PathBuf,
        current_session_id: Option<String>,
        session_file: Option<PathBuf>,
    ) {
        {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.as_ref().is_some_and(|walk| {
                Some(walk.session_id.as_str()) == current_session_id.as_deref()
                    && walk.computed_at.elapsed() < REFRESH_TTL
            }) {
                return;
            }
        }
        let cache = Arc::clone(self);
        tokio::spawn(async move {
            // No session yet (the create path warms before the store lands): nothing to walk.
            let Some(first) = current_session_id else {
                return;
            };
            let mut request = (first, session_file);
            loop {
                let Ok(_guard) = cache.refresh.try_lock() else {
                    // A walk is in flight: record this poke unless the in-flight walk already
                    // serves this session — the completing walk re-arms a DIFFERENT session's
                    // tree itself. `in_flight` is the guard holder's own record.
                    let in_flight = {
                        let in_flight = cache
                            .in_flight
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        in_flight.clone()
                    };
                    if in_flight.as_deref() != Some(request.0.as_str()) {
                        *cache
                            .pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(request);
                    }
                    return;
                };
                let (session_id, session_file) = request;
                *cache
                    .in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session_id.clone());
                // Another task may have completed a fresh walk between this poke's TTL check
                // and its guard acquisition: recheck so redundant walks cannot serialize.
                let already_fresh = {
                    let state = cache
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.as_ref().is_some_and(|walk| {
                        walk.session_id == session_id && walk.computed_at.elapsed() < REFRESH_TTL
                    })
                };
                if already_fresh {
                    request = match cache
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        Some((pending_id, pending_file)) if pending_id != session_id => {
                            (pending_id, pending_file)
                        }
                        _ => {
                            *cache
                                .in_flight
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                            return;
                        }
                    };
                    continue;
                }
                let snapshots = engine.rlm_child_snapshots().await;
                let registry_dir = agent_dir.clone();
                let walk_session_id = session_id.clone();
                let walk_session_file = session_file.clone();
                // The walk writes under the agent dir (the registry's `auth.json`).
                let walk = tokio::task::spawn_blocking(move || {
                    walk_children(
                        &registry_dir,
                        &walk_session_id,
                        &snapshots,
                        walk_session_file.as_deref(),
                    )
                })
                .await;
                match walk {
                    Ok(Ok(mut walk)) => {
                        let mut invalidated = cache
                            .invalidated
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // Deletions that landed while this walk ran must not be
                        // republished by the stale snapshot. The set drains here.
                        for child_id in invalidated.iter() {
                            walk.live_nodes.remove(child_id);
                            walk.persisted.retain(|node| {
                                node.get("id").and_then(Value::as_str) != Some(child_id)
                            });
                        }
                        invalidated.clear();
                        let mut state = cache
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        walk.computed_at = Instant::now();
                        *state = Some(walk);
                    }
                    Ok(Err(error)) => {
                        eprintln!("context tree walk failed: {error:#}");
                    }
                    Err(error) => {
                        eprintln!("context tree walk join failed: {error:#}");
                    }
                }
                // Drain a pending session (a replaced session that poked
                // while this walk ran): serve it in this same task.
                request = match cache
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                {
                    Some((pending_id, pending_file)) if pending_id != session_id => {
                        (pending_id, pending_file)
                    }
                    _ => {
                        *cache
                            .in_flight
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        return;
                    }
                };
            }
        });
    }
}

/// One full artifact-tree walk: the model registry, the ledger facts, every
/// live child's file-derived node, every persisted child dir under the
/// session's artifact tree, and the session's deleted rows. Blocking pool only.
fn walk_children(
    agent_dir: &Path,
    session_id: &str,
    snapshots: &[Value],
    session_file: Option<&Path>,
) -> Result<CachedWalk> {
    let registry = crate::state_getters::worker_model_registry(agent_dir);
    let artifacts_root = crate::context_tree_children::session_artifacts_dir(agent_dir);
    // User-deleted subagents' transcripts stay hidden at every depth and bill
    // through their deleted rows: the ledger keys both by the deleted child's
    // parent session file, so this session's deletions resolve here and each
    // recursion level its own.
    let sessions_dir = agent_dir.join("sessions");
    let ledger = crate::context_tree_children::ContextLedger::read(
        &crate::rlm_ledger::RlmSpawnLedger::new(agent_dir, &sessions_dir, |_| {}),
    );
    let mut skip_ids: HashSet<String> = snapshots
        .iter()
        .filter_map(|child| child.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    if let Some(session_file) = session_file {
        skip_ids.extend(ledger.tombstoned_ids(session_file));
    }
    // Live children: the node carries the child's real usage and its
    // recursive grandchildren; the registry supplies the fresher identity.
    let mut live_nodes = HashMap::with_capacity(snapshots.len());
    let mut excluded_snapshots = HashSet::new();
    for child in snapshots {
        let loaded = child
            .get("sessionDir")
            .and_then(Value::as_str)
            .and_then(|dir| {
                crate::context_tree_children::load_context_tree_child_with_path(
                    &artifacts_root,
                    Path::new(dir),
                    &registry,
                    &ledger,
                )
            });
        if loaded
            .as_ref()
            .is_some_and(|(path, _)| ledger.is_tombstoned_file(path))
        {
            excluded_snapshots.insert(snapshot_key(child));
            continue;
        }
        let mut node = loaded.map_or_else(
            || {
                json!({
                    "ownUsage": empty_usage(),
                    "totalUsage": empty_usage(),
                    "children": [],
                })
            },
            |(_, node)| node,
        );
        node["id"] = child.get("id").cloned().unwrap_or(Value::Null);
        node["label"] = child.get("label").cloned().unwrap_or(Value::Null);
        node["status"] = child.get("status").cloned().unwrap_or(Value::Null);
        let id = node
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        live_nodes.insert(id, node);
    }
    let mut persisted = crate::context_tree_children::load_context_tree_children(
        &artifacts_root,
        session_id,
        &registry,
        &skip_ids,
        &ledger,
    );
    if let Some(session_file) = session_file {
        persisted.extend(ledger.deleted_nodes(session_file));
    }
    Ok(CachedWalk {
        computed_at: Instant::now(),
        session_id: session_id.to_string(),
        live_nodes,
        persisted,
        excluded_snapshots,
    })
}

/// Identity only: status and elapsed duration can change on a stale roster row.
fn snapshot_key(snapshot: &Value) -> String {
    json!([
        snapshot.get("id"),
        snapshot.get("activeSessionId"),
        snapshot.get("sessionDir")
    ])
    .to_string()
}
