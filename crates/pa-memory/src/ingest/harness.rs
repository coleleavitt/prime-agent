//! Harness memory entries: `harness/harness_state.json` (global) and
//! `session-artifacts/<id>/harness/harness_state.json` (session), in the
//! TS-compatible format RAVO writes. Each memory entry is one record.

use std::path::Path;

use pa_core::refinement::{HarnessScope, HarnessState, RefinementKind, parse_harness_document};

use crate::project::{project_of, session_cwd};
use crate::record::{MemoryRecord, Owner, Source};

/// The state a harness document's text holds, read leniently as the store
/// reads it (text that is not a JSON object reads as empty).
fn state_of(body: &str, scope: HarnessScope) -> HarnessState {
    let value = serde_json::from_str::<serde_json::Value>(body).unwrap_or(serde_json::Value::Null);
    parse_harness_document(&value, scope)
}

/// The records of a global harness state document (`body` is its text).
pub(crate) fn global_records(body: &str, origin: &str) -> Vec<MemoryRecord> {
    let state = state_of(body, HarnessScope::Global);
    harness_records(&state, origin, None, (None, None))
}

/// The records of a session's harness state document (`body` is its text);
/// the session's project is resolved from its transcript header under
/// `agent_dir`.
pub(crate) fn session_records(
    agent_dir: &Path,
    body: &str,
    session_id: &str,
    origin: &str,
) -> Vec<MemoryRecord> {
    let state = state_of(body, HarnessScope::Local);
    if state.entries[&RefinementKind::Memory].is_empty() {
        return Vec::new();
    }
    let (project, slug) = session_project(agent_dir, session_id);
    harness_records(&state, origin, Some(session_id), (project, slug))
}

/// A session's project identity and auto-memory slug; `(None, None)` when its
/// transcript header names no working directory.
pub(crate) fn session_project(
    agent_dir: &Path,
    session_id: &str,
) -> (Option<String>, Option<String>) {
    match session_cwd(agent_dir, session_id) {
        Some(cwd) => {
            let project = project_of(&cwd);
            (
                project.identity,
                Some(project.slug).filter(|slug| !slug.is_empty()),
            )
        }
        None => (None, None),
    }
}

fn harness_records(
    state: &HarnessState,
    origin: &str,
    session_id: Option<&str>,
    (project, slug): (Option<String>, Option<String>),
) -> Vec<MemoryRecord> {
    let key_of = |id: &str| match session_id {
        Some(session) => format!("session:{session}:{id}"),
        None => format!("global:{id}"),
    };
    state.entries[&RefinementKind::Memory]
        .values()
        .map(|entry| MemoryRecord {
            key: key_of(&entry.id),
            source: if session_id.is_some() {
                Source::Session
            } else {
                Source::Global
            },
            owner: Owner::Mirror,
            origin: origin.to_string(),
            memory_id: Some(entry.id.clone()),
            session_id: session_id.map(str::to_string),
            project: project.clone(),
            slug: slug.clone(),
            title: entry.title.clone(),
            content: entry.content.clone(),
            path: entry.path.clone(),
            category: entry
                .metadata
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            updated_at: entry.updated_at.clone(),
            declared_superseded_by: entry
                .metadata
                .get("supersededBy")
                .and_then(serde_json::Value::as_str)
                .map(|by| {
                    if by.contains(':') {
                        by.to_string()
                    } else {
                        key_of(by)
                    }
                }),
        })
        .collect()
}
