//! `/rewind` (Claude Code's checkpoints, Esc Esc): the worker-side handlers
//! for `get_rewind_checkpoints` and `rewind` (capability `rewind`).
//!
//! A checkpoint is a user prompt on the active branch. Its conversation side
//! is the `navigate_tree` move onto the prompt (the leaf lands on its parent,
//! the prompt's text returns to the editor; "Summarize from here" summarizes
//! the abandoned branch). Its code side is the session's file checkpoints
//! ([`pa_core::file_history`]) at the time the prompt's entry was written:
//! every file the kernel's edit helpers or a diffed `bash()` command wrote
//! since goes back to its state then. A bash-changed file whose prior
//! content the command's snapshot did not keep is listed as `unrestorable`
//! with the reason. Files changed by hand or by plain Python are not
//! tracked, and one changed outside the agent since its last recorded write
//! is left alone unless the client forces it.

use pa_core::file_history::{FileHistory, PlannedAction, RestorePlan, RestoreReport};
use pa_core::refinement::RefinementResult;
use pa_core::session_engine::refine::{
    HarnessRewind,
    REFINEMENT_AUDIT_CUSTOM_TYPE,
    RewoundTurns,
    roll_back_rewound_refinements,
};
use pa_types::session::FileEntry;
use pa_types::sync::MutexExt;
use serde_json::{Value, json};

use crate::protocol::{DaemonResponse, response_failure, response_success};
use crate::session_store::SessionFile;
use crate::session_tree::{self, BranchUserPrompt};
use crate::worker::Worker;

const GET_CHECKPOINTS: &str = "get_rewind_checkpoints";
const REWIND: &str = "rewind";

/// The session's file history, when the session persists and anything was
/// ever recorded for it.
fn session_history(store: &SessionFile) -> Option<FileHistory> {
    if store.path.as_os_str().is_empty() {
        return None;
    }
    let dir = pa_core::session_engine::harness_digest::session_artifact_dir_for_log(&store.path)?;
    let history = FileHistory::for_artifact_dir(&dir);
    history.exists().then_some(history)
}

/// The picker's rows: each prompt with its code summary (`code` only when
/// the session has file checkpoints).
pub(crate) fn checkpoints_json(
    prompts: &[BranchUserPrompt],
    plans: Option<&[RestorePlan]>,
) -> Vec<Value> {
    prompts
        .iter()
        .enumerate()
        .map(|(index, prompt)| {
            let mut row = json!({
                "entryId": prompt.entry_id,
                "text": prompt.text,
                "timestamp": prompt.timestamp_ms,
            });
            if let Some(plan) = plans.and_then(|plans| plans.get(index)) {
                row["code"] = plan_json(plan);
            }
            row
        })
        .collect()
}

/// One restore plan on the wire: the files a code restore would change
/// (restorable ones in `filesChanged`), its line stats, the files changed
/// outside the agent since (left alone unless forced), and the ones it
/// cannot restore.
pub(crate) fn plan_json(plan: &RestorePlan) -> Value {
    let mut files_changed = Vec::new();
    let mut externally_modified = Vec::new();
    let mut unrestorable = Vec::new();
    let (mut insertions, mut deletions) = (0, 0);
    for file in &plan.files {
        match &file.action {
            PlannedAction::Restore | PlannedAction::Delete => {
                if file.externally_modified {
                    externally_modified.push(json!(file.path));
                } else {
                    files_changed.push(json!(file.path));
                    insertions += file.insertions;
                    deletions += file.deletions;
                }
            }
            PlannedAction::Unrestorable { reason } => {
                unrestorable.push(json!({ "path": file.path, "reason": reason }));
            }
        }
    }
    json!({
        "filesChanged": files_changed,
        "insertions": insertions,
        "deletions": deletions,
        "externallyModified": externally_modified,
        "unrestorable": unrestorable,
    })
}

/// A code restore's outcome on the wire.
pub(crate) fn report_json(report: &RestoreReport) -> Value {
    json!({
        "restored": report.restored,
        "deleted": report.deleted,
        "skipped": report
            .skipped
            .iter()
            .map(|skipped| json!({ "path": skipped.path, "reason": skipped.reason }))
            .collect::<Vec<_>>(),
    })
}

/// What one `rewind` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RewindRequest {
    entry_id: String,
    restore_code: bool,
    restore_conversation: bool,
    summarize: bool,
    custom_instructions: Option<String>,
    force: bool,
}

impl RewindRequest {
    fn parse(payload: &Value) -> Result<Self, String> {
        let flag = |key: &str| payload.get(key).and_then(Value::as_bool) == Some(true);
        let entry_id = payload
            .get("entryId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or("rewind needs an entryId")?
            .to_string();
        let request = Self {
            entry_id,
            restore_code: flag("restoreCode"),
            restore_conversation: flag("restoreConversation"),
            summarize: flag("summarize"),
            custom_instructions: payload
                .get("customInstructions")
                .and_then(Value::as_str)
                .map(str::to_string),
            force: flag("force"),
        };
        if !(request.restore_code || request.restore_conversation || request.summarize) {
            return Err("rewind needs restoreCode, restoreConversation or summarize".to_string());
        }
        Ok(request)
    }
}

impl Worker {
    /// `get_rewind_checkpoints`: the active branch's user prompts, oldest
    /// first, each with what a code restore to before it would change.
    pub(crate) async fn handle_get_rewind_checkpoints(&self) -> DaemonResponse {
        let (prompts, history) = {
            let core = self.core.lock_or_recover();
            let Some(store) = core.store.as_ref() else {
                return response_failure(
                    None,
                    GET_CHECKPOINTS,
                    "Session is still initializing",
                    None,
                );
            };
            (
                session_tree::branch_user_prompts(store),
                session_history(store),
            )
        };
        let code_restore = history.is_some();
        let points: Vec<u64> = prompts.iter().map(|prompt| prompt.timestamp_ms).collect();
        let plans = match history {
            Some(history) => {
                match tokio::task::spawn_blocking(move || history.plans(&points)).await {
                    Ok(Ok(plans)) => Some(plans),
                    Ok(Err(error)) => {
                        return response_failure(
                            None,
                            GET_CHECKPOINTS,
                            &format!("file checkpoints unreadable: {error}"),
                            None,
                        );
                    }
                    Err(join) => {
                        return response_failure(None, GET_CHECKPOINTS, &join.to_string(), None);
                    }
                }
            }
            None => None,
        };
        response_success(
            None,
            GET_CHECKPOINTS,
            Some(json!({
                "codeRestore": code_restore,
                "checkpoints": checkpoints_json(&prompts, plans.as_deref()),
            })),
        )
    }

    /// `rewind`: settle the running turn, restore the code (first, like
    /// Claude Code), then move the conversation. A failed code restore still
    /// moves the conversation when asked to; the response carries both.
    pub(crate) async fn handle_rewind(&self, payload: &Value) -> DaemonResponse {
        let request = match RewindRequest::parse(payload) {
            Ok(request) => request,
            Err(error) => return response_failure(None, REWIND, &error, None),
        };
        let (prompt, history, old_leaf) = {
            let core = self.core.lock_or_recover();
            let Some(store) = core.store.as_ref() else {
                return response_failure(None, REWIND, "Session is still initializing", None);
            };
            let prompt = session_tree::branch_user_prompts(store)
                .into_iter()
                .find(|prompt| prompt.entry_id == request.entry_id);
            (
                prompt,
                session_history(store),
                store.leaf_id().map(str::to_string),
            )
        };
        let Some(prompt) = prompt else {
            return response_failure(
                None,
                REWIND,
                &format!(
                    "Entry {} is not a user prompt on the active branch",
                    request.entry_id
                ),
                None,
            );
        };
        // A restore must not race the agent's own writes: queued work stays
        // parked from here through the code restore and the conversation
        // move (the move takes its own pause too), and the running turn
        // stops first, like a tree move. A conversation move cancels the
        // abandoned branch's refinements before anything waits, so none
        // commits while the code goes back.
        let _queued_work = self.hold_queued_work_pause("rewind");
        if request.restore_conversation || request.summarize {
            self.engine.cancel_branch_work().await;
        }
        self.tree_navigation.wait_turn_end().await;

        let mut data = json!({});
        if request.restore_code {
            let restored = match history {
                Some(history) => {
                    let force = request.force;
                    let at_ms = prompt.timestamp_ms;
                    tokio::task::spawn_blocking(move || {
                        history.restore(at_ms, force, pa_core::file_history::now_ms())
                    })
                    .await
                    .map_err(|join| join.to_string())
                    .and_then(|result| result.map_err(|error| error.to_string()))
                }
                None => Err("No file checkpoints for this session".to_string()),
            };
            match restored {
                Ok(report) => data["code"] = report_json(&report),
                Err(error) if !(request.restore_conversation || request.summarize) => {
                    return response_failure(
                        None,
                        REWIND,
                        &format!("Failed to restore the code: {error}"),
                        None,
                    );
                }
                Err(error) => data["codeError"] = json!(error),
            }
        }
        if request.restore_conversation || request.summarize {
            let mut navigation = json!({
                "targetId": request.entry_id,
                "summarize": request.summarize,
            });
            if let Some(instructions) = &request.custom_instructions {
                navigation["customInstructions"] = json!(instructions);
            }
            let epoch = self.core.lock_or_recover().navigation_epoch;
            let moved = self.handle_navigate_tree(&navigation).await;
            if !moved.success {
                // The wire carries either `data` or `error`, never both, so a
                // failure cannot ship the code report: say in the error that the
                // files already went back.
                let error = moved.error.unwrap_or_default();
                let code_restored = data.get("code").is_some();
                return response_failure(
                    None,
                    REWIND,
                    &conversation_failure_message(&error, code_restored),
                    None,
                );
            }
            data["conversation"] = moved.data.unwrap_or_else(|| json!({}));
            if self.core.lock_or_recover().navigation_epoch != epoch
                && let Some(harness) = self
                    .roll_back_rewound_turns(&prompt, old_leaf.as_deref())
                    .await
            {
                data["harness"] = harness;
            }
        }
        response_success(None, REWIND, Some(data))
    }

    /// After the conversation moved off the rewound turns (`old_leaf` back
    /// to `prompt`): roll back the session-local harness refinements they
    /// made and report the ones kept (global ones, learned skills and
    /// teammates), record each rollback's audit row on the new branch, and
    /// let the engine disclose the kernel state those turns left (the
    /// rebuild re-armed the digest, so the next turn's reflects the
    /// rollback). The wire `harness` object, `None` when the turns made no
    /// refinement.
    async fn roll_back_rewound_turns(
        &self,
        prompt: &BranchUserPrompt,
        old_leaf: Option<&str>,
    ) -> Option<Value> {
        let (abandoned, session_history, local_harness_dir) = {
            let core = self.core.lock_or_recover();
            let store = core.store.as_ref()?;
            // The old leaf's ancestors up to the rewound prompt; a walk that
            // never reaches it (a window that lost the path) abandons nothing
            // known, and the prompt's time alone selects the refinements.
            let mut path = Vec::new();
            let mut cursor = old_leaf;
            let mut reached = false;
            while let Some(entry) = cursor.and_then(|id| store.entry(id)) {
                path.push(entry);
                if entry.id == prompt.entry_id || path.len() > store.entries().len() {
                    reached = entry.id == prompt.entry_id;
                    break;
                }
                cursor = entry.parent_id.as_deref();
            }
            let abandoned: Vec<FileEntry> = if reached {
                path.iter()
                    .rev()
                    .filter_map(|entry| session_tree::entry_as_file_entry(entry))
                    .collect()
            } else {
                Vec::new()
            };
            let session_history: Vec<RefinementResult> = store
                .entries()
                .iter()
                .filter(|entry| {
                    entry.type_ == "custom"
                        && entry.fields.get("customType").and_then(Value::as_str)
                            == Some(REFINEMENT_AUDIT_CUSTOM_TYPE)
                })
                .filter_map(|entry| serde_json::from_value(entry.fields.get("data")?.clone()).ok())
                .collect();
            let local_harness_dir = (!store.path.as_os_str().is_empty())
                .then(|| {
                    pa_core::session_engine::harness_digest::local_harness_dir_for_log(&store.path)
                })
                .flatten();
            (abandoned, session_history, local_harness_dir)
        };
        let agent_dir = self.engine.config.agent_dir.clone();
        let since_ms = prompt.timestamp_ms;
        let (abandoned, rolled) = tokio::task::spawn_blocking(move || {
            let rolled = roll_back_rewound_refinements(&RewoundTurns {
                abandoned: &abandoned,
                session_history: &session_history,
                since_ms,
                local_harness_dir: local_harness_dir.as_deref(),
                agent_dir: &agent_dir,
            });
            (abandoned, rolled)
        })
        .await
        .ok()?;
        let (harness, failure) = match rolled {
            Ok(harness) => (harness, None),
            Err(error) => {
                let error = format!("{error:#}");
                tracing::warn!(
                    target: "pa_daemon::rewind",
                    %error,
                    "the rewound turns' refinements were not rolled back"
                );
                (HarnessRewind::default(), Some(error))
            }
        };
        let kernel_row = self.engine.after_rewind(&abandoned, &harness).await;
        {
            let mut core = self.core.lock_or_recover();
            if let Some(store) = core.store.as_mut() {
                if let Some(entry) = &kernel_row
                    && let Err(error) = store.persist_engine_entry(entry)
                {
                    tracing::warn!(target: "pa_daemon::rewind", %error, "rewind kernel-state row not persisted");
                }
                for rollback in &harness.rollbacks {
                    let row = json!({
                        "customType": REFINEMENT_AUDIT_CUSTOM_TYPE,
                        "data": rollback,
                    });
                    if let Err(error) = store.persist_entry("custom", row) {
                        tracing::warn!(target: "pa_daemon::rewind", %error, "rewind rollback audit row not persisted");
                    }
                }
            }
        }
        if let Some(error) = failure {
            return Some(json!({ "error": error }));
        }
        (!harness.rolled_back.is_empty() || !harness.kept.is_empty()).then(|| {
            json!({
                "rolledBack": harness.rolled_back,
                "kept": harness.kept,
            })
        })
    }
}

/// The failure text when the conversation move fails. After a successful code
/// restore the files are already back, and the client must learn that from the
/// error: a failed response carries no `data`.
fn conversation_failure_message(error: &str, code_restored: bool) -> String {
    if code_restored {
        format!(
            "Failed to restore the conversation: {error}; the code was already restored, the conversation was not moved"
        )
    } else {
        format!("Failed to restore the conversation: {error}")
    }
}

#[cfg(test)]
mod tests {
    use pa_core::refinement::executor::{RefineOptions, RefinementPlan, apply_refinement_plan};
    use pa_core::refinement::planner::{RefinementEdit, RefinementProposal};
    use pa_core::refinement::{HarnessScope, RefinementAction, RefinementKind, RefinementResult};
    use pa_core::session_engine::refine::REFINEMENT_AUDIT_CUSTOM_TYPE;
    use serde_json::json;
    use tokio::sync::oneshot;

    use crate::session_store::SessionFile;
    use crate::worker::{
        QUEUED_PROMPT_RETURNED,
        QueuePriority,
        QueuedItem,
        TurnPolicy,
        TurnSettle,
        Worker,
        WorkerConfig,
    };

    fn queued(message: &str, custom_message: Option<serde_json::Value>) -> QueuedItem {
        QueuedItem {
            message: message.to_string(),
            priority: QueuePriority::Human,
            preview: None,
            custom_message,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: TurnPolicy::Queued,
            forced_batch: false,
            traceparent: None,
        }
    }

    /// Text the user queued while the rewound turn ran goes back to the
    /// client with the rewind instead of joining the first prompt on the new
    /// branch; a host notice stays queued.
    fn worker(dir: &std::path::Path) -> Worker {
        Worker::new(
            WorkerConfig {
                socket_path: dir.join("worker.sock"),
                supervisor_socket_path: std::path::PathBuf::new(),
                token: "token".to_string(),
                worker_instance_id: String::new(),
                active_session_id: "s1".to_string(),
                agent_dir: dir.join("agent"),
                recovery_journal_path: dir.join("recovery.json"),
                telemetry_disabled: Some(true),
            },
            None,
        )
        .expect("worker")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rewind_returns_the_queued_user_text_to_the_client() {
        let dir = std::env::temp_dir().join(format!("pa-rewind-queued-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let worker = worker(&dir);
        let mut store = SessionFile::create(&dir.to_string_lossy(), None, 0);
        store.set_path(dir.join("session.jsonl"));
        for text in ["first", "second"] {
            store
                .persist_entry(
                    "message",
                    json!({ "message": { "role": "user", "content": text, "timestamp": 1 } }),
                )
                .expect("prompt row");
        }
        let second = store.leaf_id().expect("leaf").to_string();
        store
            .persist_entry(
                "message",
                json!({ "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "working on it" }],
                    "timestamp": 2,
                } }),
            )
            .expect("reply row");
        let (done, waiter) = oneshot::channel();
        {
            let mut core = worker.core.lock().unwrap();
            core.store = Some(store);
            core.created = true;
            let mut typed = queued("typed while it ran", None);
            typed.done = Some(done);
            core.steering.push_back(typed);
            core.follow_up.push_back(queued(
                "notice",
                Some(json!({
                    "role": "custom",
                    "customType": pa_core::session_engine::messages::ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
                    "content": "[bash-done]",
                    "display": true,
                })),
            ));
        }

        // The queue stays parked past the rewind's own pause, so the runner
        // cannot deliver the notice before the queue is read below.
        let _parked = worker.hold_queued_work_pause("test");
        let response = worker
            .handle_rewind(&json!({ "entryId": second, "restoreConversation": true }))
            .await;

        assert!(response.success, "{:?}", response.error);
        let data = response.data.expect("data");
        let conversation = &data["conversation"];
        assert_eq!(conversation["editorText"], "second", "{data}");
        assert_eq!(conversation["restoredQueuedText"], "typed while it ran");
        assert_eq!(
            waiter.await.expect("settled"),
            TurnSettle::Withdrawn(QUEUED_PROMPT_RETURNED.to_string())
        );
        {
            let core = worker.core.lock().unwrap();
            assert!(core.steering.is_empty());
            assert_eq!(core.follow_up.len(), 1, "the host notice stays queued");
            assert_eq!(core.navigation_epoch, 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Commit a one-memory refinement `id` to the store at `dir`.
    fn commit_memory(dir: &std::path::Path, id: &str, scope: HarnessScope) -> RefinementResult {
        let (result, _) = pa_core::refinement::update_harness_state(dir, scope, |state| {
            apply_refinement_plan(
                state,
                RefinementPlan {
                    proposal: RefinementProposal {
                        summary: format!("remember {id}"),
                        rationale: "test".to_string(),
                        expected_outcome: "test".to_string(),
                        edits: vec![RefinementEdit {
                            action: Some(RefinementAction::Create),
                            kind: Some(RefinementKind::Memory),
                            id: Some(format!("memory-{id}")),
                            title: Some(id.to_string()),
                            content: Some(format!("written by {id}")),
                            ..RefinementEdit::default()
                        }],
                    },
                    id: id.to_string(),
                    rollback_of: None,
                    rollback_scope: Some(scope),
                },
                &RefineOptions {
                    global: scope == HarnessScope::Global,
                    instructions: None,
                    rollback_id: None,
                    package_state: None,
                    corrections: Vec::new(),
                    agent_dir: None,
                },
                None,
                false,
            )
        })
        .expect("commit");
        result
    }

    fn memory_count(dir: &std::path::Path, scope: HarnessScope) -> usize {
        pa_core::refinement::load_harness_state(dir, scope).entries[&RefinementKind::Memory].len()
    }

    /// A conversation rewind rolls back the session-local refinement the
    /// rewound turn made (found by its time: its rows landed nowhere) and
    /// reports the global one named on the abandoned path as kept; the
    /// rollback's audit row and the rewound cell's kernel-state notice land
    /// on the new branch.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rewind_rolls_back_the_rewound_turns_local_refinements() {
        let dir = std::env::temp_dir().join(format!("pa-rewind-harness-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let worker = worker(&dir);
        let session_path = dir.join("sessions").join("s1.jsonl");
        std::fs::create_dir_all(session_path.parent().expect("sessions")).expect("sessions dir");
        let local =
            pa_core::session_engine::harness_digest::local_harness_dir_for_log(&session_path)
                .expect("local store");
        let global = pa_core::refinement::get_global_harness_state_dir(&dir.join("agent"));
        let mut store = SessionFile::create(&dir.to_string_lossy(), None, 0);
        store.set_path(session_path);
        store
            .persist_entry(
                "message",
                json!({ "message": { "role": "user", "content": "first", "timestamp": 1 } }),
            )
            .expect("prompt row");
        commit_memory(&local, "refine_20200101000000000", HarnessScope::Local);
        store
            .persist_entry(
                "message",
                json!({ "message": { "role": "user", "content": "second", "timestamp": 1 } }),
            )
            .expect("prompt row");
        let second = store.leaf_id().expect("leaf").to_string();
        store
            .persist_entry(
                "message",
                json!({ "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "toolCall",
                        "id": "call-1",
                        "name": "python_repl",
                        "arguments": { "code": "frame = load()\n" },
                    }],
                    "api": "anthropic-messages",
                    "provider": "anthropic",
                    "model": "m",
                    "usage": {
                        "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 },
                    },
                    "stopReason": "toolUse",
                    "timestamp": 2,
                } }),
            )
            .expect("cell row");
        std::thread::sleep(std::time::Duration::from_millis(5));
        let local_id = pa_core::refinement::executor::generate_refinement_id();
        let rewound = commit_memory(&local, &local_id, HarnessScope::Local);
        pa_core::refinement::append_local_refinement(&global, &rewound).expect("local mirror");
        let shared = commit_memory(&global, "refine_20200101000000001", HarnessScope::Global);
        pa_core::refinement::append_global_refinement(&global, &shared).expect("global history");
        store
            .persist_entry(
                "custom_message",
                json!({
                    "customType": "refinement_outcome",
                    "content": "Refinement complete",
                    "display": true,
                    "details": { "refinementId": shared.id },
                }),
            )
            .expect("outcome row");
        {
            let mut core = worker.core.lock().unwrap();
            core.store = Some(store);
            core.created = true;
        }

        let response = worker
            .handle_rewind(&json!({ "entryId": second, "restoreConversation": true }))
            .await;

        assert!(response.success, "{:?}", response.error);
        let data = response.data.expect("data");
        let harness = &data["harness"];
        assert_eq!(harness["rolledBack"][0]["id"], json!(local_id), "{data}");
        assert_eq!(
            harness["rolledBack"].as_array().map(Vec::len),
            Some(1),
            "{data}"
        );
        assert_eq!(harness["kept"][0]["id"], json!(shared.id), "{data}");
        assert_eq!(harness["kept"][0]["scope"], json!("global"), "{data}");
        assert_eq!(
            memory_count(&local, HarnessScope::Local),
            1,
            "the earlier memory stays"
        );
        assert_eq!(memory_count(&global, HarnessScope::Global), 1);
        {
            let core = worker.core.lock().unwrap();
            let store = core.store.as_ref().expect("store");
            let leaf = store
                .entry(store.leaf_id().expect("leaf"))
                .expect("leaf entry");
            assert_eq!(
                leaf.fields["customType"],
                json!(REFINEMENT_AUDIT_CUSTOM_TYPE)
            );
            assert_eq!(leaf.fields["data"]["rollbackOf"], json!(local_id));
            // The rewound cell's kernel state is disclosed on the new branch
            // (the unbuilt session's kernel revives its snapshot).
            let notice = store
                .entry(leaf.parent_id.as_deref().expect("parent"))
                .expect("notice");
            assert_eq!(
                notice.fields["customType"],
                json!(pa_core::session_engine::rewound_kernel::REWOUND_KERNEL_STATE_CUSTOM_TYPE)
            );
            assert_eq!(notice.fields["display"], json!(false));
            let text = notice.fields["content"].as_str().expect("text");
            assert!(
                text.contains("Names bound by those cells: frame."),
                "{text}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
