//! Passive (non-resident) RLM children for the roster surfaces: the
//! ledger walk that keeps historical children visible in `list --all`
//! after their parent (or the daemon) passivates. Topology always comes
//! from the ledger edge; the session file is display-grade.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::lease::canonical_session_path;
use crate::rlm_ledger::{
    LegacyRlmSubagentEntry,
    RlmLedgerEdge,
    RlmSpawnLedger,
    read_legacy_registry,
    read_rlm_subagent_display,
};
use crate::session_store::{SessionInfo, read_session_info};

/// Hydration metadata fields beyond the edge (prompt, model, node ids):
/// display-grade, never topology.
#[derive(Debug, Clone, Default)]
pub struct RlmChildMetadata {
    pub spawn_code: Option<String>,
    pub rlm_parent_node_id: Option<String>,
    pub parent_session_id: Option<String>,
}

/// One walk root: a saved or resident session file. Resident roots carry their active session id (a
/// passive child of a resident parent reports it as `parentActiveSessionId`).
#[derive(Debug, Clone)]
pub struct RosterWalkRoot {
    pub session_file: PathBuf,
    pub active_session_id: Option<String>,
}

/// One walked passive child: the authoritative ledger edge plus the
/// display-grade session info and hydration metadata.
#[derive(Debug, Clone)]
pub struct PassiveRlmChild {
    pub edge: RlmLedgerEdge,
    pub info: SessionInfo,
    pub metadata: RlmChildMetadata,
    /// Set when the child's direct parent is a resident root (a chain of length one).
    pub parent_active_session_id: Option<String>,
}

/// Walk every non-resident child reachable from the roots. A ledger read
/// error propagates (the caller decides between failing the command and
/// degrading); unreadable child files are skipped row-less, never fatal.
pub fn walk_passive_rlm_children(
    ledger: &RlmSpawnLedger,
    roots: &[RosterWalkRoot],
) -> anyhow::Result<Vec<PassiveRlmChild>> {
    let edges = ledger.live_edges()?;
    let mut children_by_parent: HashMap<PathBuf, Vec<&RlmLedgerEdge>> = HashMap::new();
    for edge in &edges {
        children_by_parent
            .entry(canonical_session_path(std::path::Path::new(&edge.parent)))
            .or_default()
            .push(edge);
    }
    let resident_paths: HashMap<PathBuf, String> = roots
        .iter()
        .filter_map(|root| {
            root.active_session_id
                .as_ref()
                .map(|id| (canonical_session_path(&root.session_file), id.clone()))
        })
        .collect();
    let mut visited: HashSet<PathBuf> = roots
        .iter()
        .map(|root| canonical_session_path(&root.session_file))
        .collect();
    // Roots in order (saved first, then residents); children are visited
    // in ledger order within each parent.
    let mut queue: Vec<PathBuf> = roots
        .iter()
        .map(|root| canonical_session_path(&root.session_file))
        .collect();
    let mut registry_cache: HashMap<PathBuf, Vec<LegacyRlmSubagentEntry>> = HashMap::new();
    let mut walked = Vec::new();
    while let Some(parent) = queue.pop() {
        let Some(edges) = children_by_parent.get(&parent) else {
            continue;
        };
        for edge in edges.iter().copied() {
            let child = canonical_session_path(std::path::Path::new(&edge.child));
            if !visited.insert(child.clone()) {
                continue;
            }
            // A resident child contributes no passive row: its row comes
            // from the live registry, and it walks as its own root.
            if resident_paths.contains_key(&child) {
                queue.push(child);
                continue;
            }
            let Some(info) = read_session_info(&child) else {
                continue;
            };
            let metadata = rlm_child_metadata(edge, &mut registry_cache);
            let parent_active_session_id = resident_paths
                .get(&canonical_session_path(std::path::Path::new(&edge.parent)))
                .cloned();
            walked.push(PassiveRlmChild {
                edge: edge.clone(),
                info,
                metadata,
                parent_active_session_id,
            });
            // Passive children are walk roots for their own children.
            queue.push(child);
        }
    }
    Ok(walked)
}

/// Lifecycle for an off-daemon session (TS `inactiveLifecycleForSession`): explicit archived/crash
/// markers stay archived, everything else is live once a message exists, draft otherwise.
fn inactive_lifecycle(info: &SessionInfo) -> &'static str {
    match info.state.as_deref() {
        Some("archived" | "crash") => "archived",
        _ if info.message_count > 0 => "live",
        _ => "draft",
    }
}

/// Hydration metadata for one live ledger edge: the child's display file first, then the parent's
/// legacy registry for pre-ledger children (one registry read per parent, cached).
pub(crate) fn rlm_child_metadata(
    edge: &RlmLedgerEdge,
    registry_cache: &mut HashMap<PathBuf, Vec<LegacyRlmSubagentEntry>>,
) -> RlmChildMetadata {
    if let Some(child_dir) = Path::new(&edge.child).parent()
        && let Some(display) = read_rlm_subagent_display(child_dir)
        && display.child_id == edge.child_id
    {
        return RlmChildMetadata {
            spawn_code: display.spawn_code,
            rlm_parent_node_id: display.rlm_parent_node_id,
            parent_session_id: None,
        };
    }
    let parent = Path::new(&edge.parent).to_path_buf();
    let registry = registry_cache
        .entry(parent)
        .or_insert_with(|| read_legacy_registry(Path::new(&edge.parent)));
    match registry
        .iter()
        .find(|entry| entry.child_id == edge.child_id)
    {
        Some(entry) => RlmChildMetadata {
            spawn_code: entry.spawn_code.clone(),
            rlm_parent_node_id: entry.rlm_parent_node_id.clone(),
            parent_session_id: (!entry.parent_session_id.is_empty())
                .then(|| entry.parent_session_id.clone()),
        },
        None => RlmChildMetadata::default(),
    }
}

/// One passive child as a daemon list summary row (the inactive-session
/// summary with the subagent identity fields merged in).
pub fn passive_child_summary(child: &PassiveRlmChild) -> Value {
    let PassiveRlmChild {
        edge,
        info,
        metadata,
        parent_active_session_id,
    } = child;
    let mut row = json!({
        "id": info.id,
        "lifecycle": inactive_lifecycle(info),
        "activity": "idle",
        "isSessionActive": false,
        "activeSessionId": info.id,
        "sessionId": info.id,
        "sessionFile": info.path.to_string_lossy(),
        "sessionName": info.name,
        "cwd": info.cwd,
        "isStreaming": false,
        "isCompacting": false,
        "attachedClients": 0,
        "messageCount": info.message_count,
        "sessionActions": { "queuedCount": 0, "steering": [], "followUps": [] },
        "created": info.created,
        "modified": info.modified,
        "lastActivityAt": info.modified,
        "firstMessage": info.first_message,
        "runtimeKind": "subagent",
        "parentSessionPath": edge.parent,
        "rlmDepth": edge.depth,
        "rlmChildId": edge.child_id,
        "rlmParentNodeId": metadata
            .rlm_parent_node_id
            .clone()
            .unwrap_or_else(|| edge.child_id.clone()),
    });
    let object = row.as_object_mut().expect("summary object");
    if let Some(parent_id) = parent_active_session_id {
        object.insert("parentActiveSessionId".to_string(), json!(parent_id));
    }
    if let Some(parent_session_id) = &metadata.parent_session_id {
        object.insert("parentSessionId".to_string(), json!(parent_session_id));
    }
    if let Some(spawn_code) = &metadata.spawn_code {
        object.insert("spawnCode".to_string(), json!(spawn_code));
    }
    // The persisted thinking level rides the passive-child row: the
    // agents-view Model column keeps rendering "model:level" for
    // passivated subagents.
    if let Some(level) = &info.thinking_level {
        object.insert("thinkingLevel".to_string(), json!(level));
    }
    // The saved session's own-usage summary rides the row too, so
    // passivated children never read as zero.
    if let Some(usage) = &info.usage {
        object.insert("usage".to_string(), json!(usage));
    }
    row
}

/// The passive child as a saved-session catalog row: the ordinary session
/// info with the ledger edge as the topology authority.
pub fn passive_child_info(child: &PassiveRlmChild) -> SessionInfo {
    let mut info = child.info.clone();
    info.parent_session_path = Some(child.edge.parent.clone());
    info.rlm_depth = child.edge.depth;
    info
}
