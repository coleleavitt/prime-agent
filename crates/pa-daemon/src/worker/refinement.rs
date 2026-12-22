//! A refinement round's rows reach the session file and the clients through
//! one emitter, fenced to the session, worker generation and branch that
//! started the round. A daemon session's engine keeps its session in memory,
//! so the rows its commit appended are written here, once, with the ids and
//! timestamps the engine gave them.

use std::sync::{Arc, Mutex};

use pa_core::session_engine::refine::{CommittedRefinement, DeclinedRefinement};
use pa_types::sync::MutexExt;
use serde_json::json;

use super::summary::broadcast_custom_row_locked;
use super::{EventPump, SessionCore};
use crate::session_store::SessionFile;

/// Where a refinement round's rows may land: the session file, worker
/// generation and branch (navigation epoch) current when the round started.
#[derive(Debug, Clone)]
pub(crate) struct RefinementFence {
    session_id: String,
    generation: String,
    navigation_epoch: u64,
}

impl RefinementFence {
    /// The fence for a round starting now; `None` before the session file
    /// exists.
    pub(crate) fn capture(core: &SessionCore) -> Option<Self> {
        core.store.as_ref().map(|store| RefinementFence {
            session_id: store.session_id().to_string(),
            generation: core.generation.clone(),
            navigation_epoch: core.navigation_epoch,
        })
    }

    fn holds(&self, core: &SessionCore) -> bool {
        core.generation == self.generation
            && core.navigation_epoch == self.navigation_epoch
            && core.store.as_ref().map(SessionFile::session_id) == Some(self.session_id.as_str())
    }
}

/// How a refinement round ended.
pub(crate) enum RefinementReport {
    Committed(Box<CommittedRefinement>),
    /// A per-turn review declined: its decline row.
    Declined(Box<DeclinedRefinement>),
    Failed(anyhow::Error),
}

/// Write a round's rows to the session file (the audit row, the outcome,
/// and the notice or decline when present), broadcast the live-context
/// rows, then the `refine_complete` / `refine_failed` event, all under one
/// core lock so a navigation cannot move the store between them. A round
/// whose fence no longer holds (another session, or the branch moved) lands
/// nothing. Returns whether it landed.
pub(crate) fn emit_committed_refinement(
    core: &Mutex<SessionCore>,
    events: &EventPump,
    fence: &RefinementFence,
    report: RefinementReport,
) -> bool {
    let mut core = core.lock_or_recover();
    if !fence.holds(&core) {
        pa_core::session_engine::compaction_trace::trace(
            "autorefine.rows_dropped_session_moved",
            &serde_json::Value::Null,
        );
        return false;
    }
    let (entries, rows, event) = match report {
        RefinementReport::Committed(committed) => {
            let event = json!({
                "type": "refine_complete",
                "result": serde_json::to_value(&committed.result).unwrap_or_default(),
            });
            (committed.entries, committed.rows, Some(event))
        }
        RefinementReport::Declined(declined) => (declined.entries, declined.rows, None),
        RefinementReport::Failed(error) => (
            Vec::new(),
            Vec::new(),
            Some(json!({ "type": "refine_failed", "error": format!("{error:#}") })),
        ),
    };
    if let Some(store) = core.store.as_mut() {
        for entry in &entries {
            if let Err(error) = store.persist_engine_entry(entry) {
                eprintln!("pa-daemon: a refinement row was not persisted: {error:#}");
            }
        }
    }
    for row in rows {
        if let Ok(value) = serde_json::to_value(pa_types::session::AgentMessage::Custom(row)) {
            broadcast_custom_row_locked(&mut core, events, &value);
        }
    }
    if let Some(event) = event {
        core.emit_event(events, event);
    }
    true
}

/// The engine's background refinements (`/refine`, the model's
/// `refine.run`): each reports through [`emit_committed_refinement`],
/// fenced where it was handed over.
pub(super) fn completion_sink(
    core: Arc<Mutex<SessionCore>>,
    events: Arc<EventPump>,
) -> crate::agent_engine::RefinementCompletionSink {
    let runtime = tokio::runtime::Handle::current();
    Arc::new(move |pending| {
        let fence = RefinementFence::capture(&core.lock_or_recover());
        let core = Arc::clone(&core);
        let events = Arc::clone(&events);
        runtime.spawn(async move {
            let report = match pending.await {
                Ok(Ok(committed)) => RefinementReport::Committed(Box::new(committed)),
                Ok(Err(error)) => RefinementReport::Failed(error),
                Err(error) => {
                    RefinementReport::Failed(anyhow::anyhow!("refinement task failed: {error}"))
                }
            };
            if let Some(fence) = fence {
                emit_committed_refinement(&core, &events, &fence, report);
            }
        });
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use pa_core::session::manager::SessionManager;
    use pa_core::session_engine::refine::{
        CommittedRefinement,
        DeclinedRefinement,
        REFINEMENT_AUDIT_CUSTOM_TYPE,
        RefinementSource,
        create_refinement_decline_message,
        create_refinement_notice_message,
        create_refinement_outcome_message,
    };
    use pa_types::session::FileEntry;
    use serde_json::{Value, json};

    use super::{RefinementFence, RefinementReport, emit_committed_refinement};
    use crate::session_store::SessionFile;
    use crate::worker::{EventPump, SessionCore};

    /// A fresh scratch directory (the crate has no tempfile dependency).
    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pa-refine-rows-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// A worker core over a session file at `path`.
    fn core_at(path: &std::path::Path) -> Mutex<SessionCore> {
        let mut store = SessionFile::create("/work", None, 0);
        store.set_path(path.to_path_buf());
        let mut core = SessionCore::new("s1".to_string());
        core.store = Some(store);
        Mutex::new(core)
    }

    /// What the engine's in-memory session holds after a commit: the audit
    /// entry, the outcome and the notice, appended as `commit_refinement`
    /// appends them.
    fn engine_commit(root: &std::path::Path) -> CommittedRefinement {
        let result: pa_core::refinement::RefinementResult = serde_json::from_value(json!({
            "id": "refine_1",
            "summary": "remember the build flag",
            "rationale": "r",
            "expectedOutcome": "o",
            "appliedEdits": [],
            "harnessStatePath": "",
        }))
        .expect("result");
        let mut session = SessionManager::in_memory(root);
        let (audit, _) = session.append_custom_entry_retained(
            REFINEMENT_AUDIT_CUSTOM_TYPE,
            Some(serde_json::to_value(&result).expect("audit")),
        );
        let mut ids = vec![audit];
        let mut rows = Vec::new();
        for row in [
            create_refinement_outcome_message(&result),
            create_refinement_notice_message(&result, RefinementSource::User),
        ] {
            let (id, _) = session.append_custom_message_retained(
                &row.custom_type,
                row.content.clone(),
                row.display,
                row.details.clone(),
            );
            ids.push(id);
            rows.push(row);
        }
        let entries = session
            .retained_entries()
            .iter()
            .filter(|entry| {
                entry
                    .id()
                    .is_some_and(|id| ids.iter().any(|want| want == id))
            })
            .cloned()
            .collect();
        CommittedRefinement {
            result,
            rows,
            entries,
        }
    }

    /// The session file's entry lines.
    fn file_rows(path: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .expect("session file")
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str(line).expect("row"))
            .collect()
    }

    fn row_type(row: &Value) -> &str {
        row.get("customType").and_then(Value::as_str).unwrap_or("")
    }

    #[test]
    fn a_daemon_refinement_commit_writes_its_engine_rows_to_the_session_file_once() {
        let dir = scratch();
        let path = dir.join("session.jsonl");
        let core = core_at(&path);
        let pump = EventPump::new();
        let fence = RefinementFence::capture(&core.lock().unwrap()).expect("fence");
        let committed = engine_commit(&dir);
        let engine_entries: Vec<FileEntry> = committed.entries.clone();
        let again = CommittedRefinement {
            result: committed.result.clone(),
            rows: committed.rows.clone(),
            entries: committed.entries.clone(),
        };

        assert!(emit_committed_refinement(
            &core,
            &pump,
            &fence,
            RefinementReport::Committed(Box::new(committed))
        ));
        // The same rows reported again are already in the file.
        assert!(emit_committed_refinement(
            &core,
            &pump,
            &fence,
            RefinementReport::Committed(Box::new(again))
        ));

        let rows = file_rows(&path);
        let types: Vec<&str> = rows.iter().map(row_type).collect();
        assert_eq!(
            types,
            [
                REFINEMENT_AUDIT_CUSTOM_TYPE,
                "refinement_outcome",
                "refinement_notice"
            ]
        );
        assert_eq!(rows[0]["type"], "custom");
        assert_eq!(rows[1]["type"], "custom_message");
        for (row, engine) in rows.iter().zip(&engine_entries) {
            let engine = serde_json::to_value(engine).expect("entry");
            assert_eq!(row["id"], engine["id"], "the engine's id is kept");
            assert_eq!(
                row["timestamp"], engine["timestamp"],
                "the engine's timestamp is kept"
            );
        }
        // The rows chain onto the file's own leaf.
        assert_eq!(rows[1]["parentId"], rows[0]["id"]);
        assert_eq!(rows[2]["parentId"], rows[1]["id"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rows_of_a_round_whose_branch_moved_land_nothing() {
        let dir = scratch();
        let path = dir.join("session.jsonl");
        let core = core_at(&path);
        let pump = EventPump::new();
        let fence = RefinementFence::capture(&core.lock().unwrap()).expect("fence");
        let mut session = SessionManager::in_memory(&dir);
        let decline = create_refinement_decline_message("a rewound request", "per_turn");
        let (id, _) = session.append_custom_message_retained(
            &decline.custom_type,
            decline.content.clone(),
            decline.display,
            decline.details.clone(),
        );
        let entries: Vec<FileEntry> = session
            .retained_entries()
            .iter()
            .filter(|entry| entry.id() == Some(id.as_str()))
            .cloned()
            .collect();
        // A rewind moved the branch while the review ran.
        core.lock().unwrap().navigation_epoch += 1;

        assert!(!emit_committed_refinement(
            &core,
            &pump,
            &fence,
            RefinementReport::Declined(Box::new(DeclinedRefinement {
                rationale: "a rewound request".to_string(),
                rows: vec![decline],
                entries,
            }))
        ));
        assert!(!path.exists(), "nothing was written");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
