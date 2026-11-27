use super::*;

#[test]
fn a_rewind_request_needs_an_entry_and_something_to_restore() {
    assert!(RewindRequest::parse(&json!({ "restoreCode": true })).is_err());
    assert!(RewindRequest::parse(&json!({ "entryId": "e1" })).is_err());
    assert_eq!(
        RewindRequest::parse(&json!({
            "entryId": "e1",
            "restoreCode": true,
            "summarize": true,
            "customInstructions": "keep the API notes",
            "force": true,
        })),
        Ok(RewindRequest {
            entry_id: "e1".to_string(),
            restore_code: true,
            restore_conversation: false,
            summarize: true,
            custom_instructions: Some("keep the API notes".to_string()),
            force: true,
        })
    );
}

#[cfg(unix)]
#[test]
fn the_picker_rows_carry_each_prompts_code_summary() {
    let dir = tempfile::tempdir().unwrap();
    let history = FileHistory::for_artifact_dir(&dir.path().join("artifacts"));
    let edited = dir.path().join("edited.txt");
    let created = dir.path().join("created.txt");
    let touched = dir.path().join("touched.txt");
    std::fs::write(&edited, "a\n").unwrap();
    std::fs::write(&touched, "t\n").unwrap();
    let agent_write = |path: &std::path::Path, content: &str, at: u64| {
        history.before_write(path, at).unwrap();
        std::fs::write(path, content).unwrap();
        history.after_write(path, at).unwrap();
    };
    agent_write(&edited, "a\nb\n", 110);
    agent_write(&created, "new\n", 120);
    agent_write(&touched, "t2\n", 130);
    // A hand edit after the agent's: left alone by a restore.
    std::fs::write(&touched, "hand\n").unwrap();

    let prompts = vec![
        BranchUserPrompt {
            entry_id: "p1".to_string(),
            text: "first".to_string(),
            timestamp_ms: 100,
        },
        BranchUserPrompt {
            entry_id: "p2".to_string(),
            text: "second".to_string(),
            timestamp_ms: 200,
        },
    ];
    let plans = history.plans(&[100, 200]).unwrap();
    let rows = checkpoints_json(&prompts, Some(&plans));
    let path = |path: &std::path::Path| json!(path.to_string_lossy());
    assert_eq!(
        rows[0],
        json!({
            "entryId": "p1",
            "text": "first",
            "timestamp": 100,
            "code": {
                "filesChanged": [path(&edited), path(&created)],
                "insertions": 0,
                "deletions": 2,
                "externallyModified": [path(&touched)],
                "unrestorable": [],
            },
        })
    );
    assert_eq!(
        rows[1]["code"],
        json!({
            "filesChanged": [],
            "insertions": 0,
            "deletions": 0,
            "externallyModified": [],
            "unrestorable": [],
        })
    );
    // Without checkpoints the rows carry no code summary at all.
    assert!(checkpoints_json(&prompts, None)[0].get("code").is_none());
}

/// A file a `bash()` command changed whose prior content was not kept
/// reaches the picker as not restorable, with the reason.
#[cfg(unix)]
#[test]
fn the_picker_lists_a_bash_change_it_cannot_restore() {
    use pa_core::file_history::Prior;

    let dir = tempfile::tempdir().unwrap();
    let history = FileHistory::for_artifact_dir(&dir.path().join("artifacts"));
    let changed = dir.path().join("changed.txt");
    let big = dir.path().join("big.bin");
    std::fs::write(&changed, "after\n").unwrap();
    std::fs::write(&big, "after\n").unwrap();
    history
        .record_writes(
            [
                (changed.as_path(), Prior::Content(b"before\n")),
                (
                    big.as_path(),
                    Prior::Unknown("it was too large for the command's snapshot"),
                ),
            ],
            150,
        )
        .unwrap();
    let plans = history.plans(&[100]).unwrap();
    let path = |path: &std::path::Path| json!(path.to_string_lossy());
    assert_eq!(
        plan_json(&plans[0]),
        json!({
            "filesChanged": [path(&changed)],
            "insertions": 1,
            "deletions": 1,
            "externallyModified": [],
            "unrestorable": [{
                "path": path(&big),
                "reason": "it was too large for the command's snapshot",
            }],
        })
    );
}

#[test]
fn a_restore_report_lists_what_happened_to_each_file() {
    let report = RestoreReport {
        restored: vec!["/w/a".to_string()],
        deleted: vec!["/w/b".to_string()],
        skipped: vec![pa_core::file_history::SkippedFile {
            path: "/w/c".to_string(),
            reason: pa_core::file_history::EXTERNALLY_MODIFIED_REASON.to_string(),
        }],
    };
    assert_eq!(
        report_json(&report),
        json!({
            "restored": ["/w/a"],
            "deleted": ["/w/b"],
            "skipped": [{
                "path": "/w/c",
                "reason": pa_core::file_history::EXTERNALLY_MODIFIED_REASON,
            }],
        })
    );
}

#[test]
fn a_failed_conversation_move_after_a_code_restore_says_the_code_is_back() {
    let after_code = conversation_failure_message("no such entry", true);
    assert!(after_code.contains("no such entry"));
    assert!(after_code.contains("the code was already restored"));
    assert_eq!(
        conversation_failure_message("no such entry", false),
        "Failed to restore the conversation: no such entry"
    );
}

/// 2026-01-01T00:00:00.000Z, the seeded first prompt's entry time.
const FIRST_PROMPT_MS: u64 = 1_767_225_600_000;

/// A saved session (first prompt `m1`, a reply `a1`, a second prompt `m2`
/// as the leaf) behind a created worker, plus a file the agent edited after
/// the first prompt (its checkpoint recorded when `with_history`).
#[cfg(unix)]
async fn rewind_worker(
    dir: &std::path::Path,
    script: Value,
    with_history: bool,
) -> (std::sync::Arc<Worker>, std::path::PathBuf) {
    let session_path = dir.join("sessions").join("rewind.jsonl");
    std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    let row = |id: &str, parent: Value, message: Value| {
        json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "timestamp": "2026-01-01T00:00:00.000Z",
            "message": message,
        })
        .to_string()
    };
    let lines = [
        json!({
            "type": "session",
            "version": 3,
            "id": "rewind-session",
            "timestamp": "2026-01-01T00:00:00.000Z",
            "cwd": "/tmp",
        })
        .to_string(),
        row(
            "m1",
            Value::Null,
            json!({ "role": "user", "content": "first prompt", "timestamp": 10u64 }),
        ),
        row(
            "a1",
            json!("m1"),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "reply" }], "timestamp": 11u64 }),
        ),
        row(
            "m2",
            json!("a1"),
            json!({ "role": "user", "content": "second prompt", "timestamp": 12u64 }),
        ),
    ];
    std::fs::write(&session_path, lines.join("\n") + "\n").unwrap();

    let edited = dir.join("edited.txt");
    std::fs::write(&edited, "before\n").unwrap();
    if with_history {
        let history = FileHistory::for_artifact_dir(&dir.join("session-artifacts").join("rewind"));
        let at = FIRST_PROMPT_MS + 500;
        history.before_write(&edited, at).unwrap();
        std::fs::write(&edited, "after\n").unwrap();
        history.after_write(&edited, at).unwrap();
    }

    let config = crate::worker::WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "rewind-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(script),
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({
                "cwd": dir.to_string_lossy(),
                "sessionDir": dir.join("sessions").to_string_lossy(),
                "sessionPath": session_path.to_string_lossy(),
                "name": "rewind",
            }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    (worker, edited)
}

fn leaf_of(worker: &Worker) -> Option<String> {
    let core = worker.core.lock_or_recover();
    core.store
        .as_ref()
        .and_then(|store| store.leaf_id().map(str::to_string))
}

/// The code is back but the conversation move fails: the error (a failed
/// response carries no data) must say the files were restored.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_conversation_move_after_the_code_restore_reports_the_restored_code() {
    let dir = tempfile::tempdir().unwrap();
    let script = json!({
        "responses": ["ack"],
        "branchSummary": { "responses": [{ "error": "summary model unavailable" }] },
    });
    let (worker, edited) = rewind_worker(dir.path(), script, true).await;
    let leaf_before = leaf_of(&worker);
    assert!(leaf_before.is_some());

    let response = worker
        .handle_rewind(&json!({
            "entryId": "m1",
            "restoreCode": true,
            "restoreConversation": true,
            "summarize": true,
        }))
        .await;

    assert!(!response.success, "{response:?}");
    assert_eq!(response.data, None);
    assert_eq!(
        response.error.as_deref(),
        Some(
            "Failed to restore the conversation: summary model unavailable; the code was already restored, the conversation was not moved"
        )
    );
    assert_eq!(std::fs::read_to_string(&edited).unwrap(), "before\n");
    assert_eq!(leaf_of(&worker), leaf_before);
}

/// A code restore that cannot run (no checkpoints) does not stop the
/// conversation move the client also asked for; the response carries both.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_code_restore_still_moves_the_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let (worker, edited) = rewind_worker(dir.path(), json!({ "responses": ["ack"] }), false).await;

    let response = worker
        .handle_rewind(&json!({
            "entryId": "m1",
            "restoreCode": true,
            "restoreConversation": true,
        }))
        .await;

    assert!(response.success, "{response:?}");
    assert_eq!(
        response.data,
        Some(json!({
            "codeError": "No file checkpoints for this session",
            "conversation": { "cancelled": false, "editorText": "first prompt" },
        }))
    );
    assert_eq!(leaf_of(&worker), None);
    assert_eq!(std::fs::read_to_string(&edited).unwrap(), "before\n");
}

/// A code-only rewind restores the files and leaves the conversation alone.
#[cfg(unix)]
#[tokio::test]
async fn a_code_only_rewind_restores_files_and_leaves_the_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let (worker, edited) = rewind_worker(dir.path(), json!({ "responses": ["ack"] }), true).await;

    let leaf_before = leaf_of(&worker);
    assert_ne!(leaf_before.as_deref(), Some("m1"));

    let response = worker
        .handle_rewind(&json!({ "entryId": "m1", "restoreCode": true }))
        .await;

    assert!(response.success, "{response:?}");
    assert_eq!(
        response.data,
        Some(json!({
            "code": {
                "restored": [edited.to_string_lossy()],
                "deleted": [],
                "skipped": [],
            },
        }))
    );
    assert_eq!(std::fs::read_to_string(&edited).unwrap(), "before\n");
    assert_eq!(leaf_of(&worker), leaf_before);
}
