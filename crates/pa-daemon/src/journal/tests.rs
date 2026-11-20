#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use super::*;

/// The macOS temp root resolves through /var (a symlink); the strict
/// no-symlink placement contract requires the ORIGINAL path to be
/// symlink-free, so the fixtures canonicalize their legitimate temp
/// roots at the call site (the product keeps no exception).
fn temp_path_root() -> crate::test_support::TestDir {
    crate::test_support::TestDir::new_canonical("pa-daemon-journal-")
}

fn temp_path(name: &str) -> crate::test_support::InTestDir<std::path::PathBuf> {
    let dir = temp_path_root();
    #[cfg(unix)]
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    crate::test_support::InTestDir::new(dir.join(name), dir)
}

#[test]
fn worker_journal_keeps_latest_per_session() {
    let path = temp_path("worker.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("s1", "sess1", Some("/a.jsonl"), true, "prompt")
        .unwrap();
    journal.record("s2", "sess2", None, false, "ready").unwrap();
    journal
        .record("s1", "sess1", Some("/a.jsonl"), false, "idle")
        .unwrap();
    let latest = WorkerRecoveryJournal::read_latest(&path).unwrap();
    assert_eq!(latest.len(), 2);
    let s1 = latest.iter().find(|r| r.active_session_id == "s1").unwrap();
    assert!(!s1.busy);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_interrupted_evidence_tracks_latest_busy() {
    let path = temp_path("interrupted.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("s1", "sess1", None, false, "shutdown")
        .unwrap();
    journal.record("s2", "sess2", None, false, "ready").unwrap();
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    journal
        .record("s2", "sess2", Some("/b.jsonl"), true, "create")
        .unwrap();
    assert!(WorkerRecoveryJournal::read_interrupted(&path));
    journal
        .record("s2", "sess2", None, false, "shutdown")
        .unwrap();
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_batched_checkpoint_matches_sequential_form() {
    let sequential_path = temp_path("sequential.recovery.jsonl");
    let batched_path = temp_path("batched.recovery.jsonl");
    let mut sequential = WorkerRecoveryJournal::open(&sequential_path).unwrap();
    let mut batched = WorkerRecoveryJournal::open(&batched_path).unwrap();
    let item = WorkerQueueItemRecord {
        message: "steer me".to_string(),
        priority: Some(crate::worker::QueuePriority::Human),
        preview: Some("preview".to_string()),
        custom_message: None,
        queue_key: None,
        queue_visible: true,
        policy: queue_policy_default(),
        agent_message: None,
        forced_batch: false,
        images: Vec::new(),
    };
    sequential
        .record_queue_snapshot(
            "s1",
            std::slice::from_ref(&item),
            &[],
            /*suspended*/ false,
        )
        .unwrap();
    sequential
        .record("s1", "sess1", Some("/a.jsonl"), true, "prompt_accepted")
        .unwrap();
    sequential
        .record_queue_snapshot("s1", &[], &[], /*suspended*/ false)
        .unwrap();
    sequential
        .record("s1", "sess1", Some("/a.jsonl"), false, "turn_end")
        .unwrap();
    sequential
        .record_queue_snapshot("s1", &[], &[], /*suspended*/ false)
        .unwrap();
    sequential
        .record("s1", "sess1", Some("/a.jsonl"), false, "turn_end")
        .unwrap();
    batched
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            true,
            "prompt_accepted",
            std::slice::from_ref(&item),
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();
    batched
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            false,
            "turn_end",
            &[],
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();
    batched
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            false,
            "turn_end",
            &[],
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();

    let strip_stamps = |path: &std::path::Path| -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let mut value: Value = serde_json::from_str(line).unwrap();
                if let Some(object) = value.as_object_mut() {
                    object.remove("recordedAt");
                    object.remove("recorded_at");
                }
                value
            })
            .collect()
    };
    assert_eq!(
        strip_stamps(&sequential_path),
        strip_stamps(&batched_path),
        "the batched checkpoint writes the same journal lines as the sequential form"
    );
    let latest_a = sequential.get_latest();
    let latest_b = batched.get_latest();
    assert_eq!(latest_a.len(), latest_b.len());
    assert_eq!(latest_a[0].busy, latest_b[0].busy);
    assert_eq!(latest_a[0].operation, latest_b[0].operation);
    let restored = WorkerRecoveryJournal::read_queue_snapshot(&batched_path, "s1").unwrap();
    assert_eq!(restored, Some((Vec::new(), Vec::new(), false)));
    let _ = fs::remove_dir_all(sequential_path.parent().unwrap());
    let _ = fs::remove_dir_all(batched_path.parent().unwrap());
}

#[test]
fn worker_journal_batched_checkpoint_is_all_or_nothing() {
    let path = temp_path("allornothing.recovery.jsonl");
    fs::write(&path, "").unwrap();
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal.record("s1", "sess1", None, false, "ready").unwrap();
    // Replace the journal with a directory: every append open now fails.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let result = journal.record_queue_checkpoint(
        "s1",
        "sess1",
        None,
        true,
        "prompt_accepted",
        &[],
        &[],
        /*suspended*/ false,
        None,
    );
    assert!(result.is_err());
    assert!(journal.latest.get("s1").is_some_and(|record| !record.busy));
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// TS parity oracle: TS compacts at every changed-idle record, and so
/// does the port.
#[test]
fn worker_journal_settle_compacts_single_session() {
    let path = temp_path("settle-compacts.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("s1", "sess1", Some("/a.jsonl"), true, "prompt_accepted")
        .unwrap();
    journal
        .record("s1", "sess1", Some("/a.jsonl"), false, "turn_end")
        .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap().lines().count(),
        1,
        "the first settle compacted to the latest record"
    );
    journal
        .record("s1", "sess1", Some("/a.jsonl"), true, "prompt_accepted")
        .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap().lines().count(),
        2,
        "the second admission grows the compacted file"
    );
    journal
        .record("s1", "sess1", Some("/a.jsonl"), false, "turn_end")
        .unwrap();
    let content = fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "the settle compacts to the latest record");
    let record: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(record["busy"], false);
    assert_eq!(record["operation"], "turn_end");
    drop(journal);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    let latest = reopened.get_latest();
    assert_eq!(latest.len(), 1);
    assert!(!latest[0].busy);
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_batched_settle_compacts_and_restores() {
    let path = temp_path("batched-settle.recovery.jsonl");
    let item = WorkerQueueItemRecord {
        message: "steer me".to_string(),
        priority: Some(crate::worker::QueuePriority::Human),
        preview: Some("preview".to_string()),
        custom_message: None,
        queue_key: None,
        queue_visible: true,
        policy: queue_policy_default(),
        agent_message: None,
        forced_batch: false,
        images: Vec::new(),
    };
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            true,
            "prompt_accepted",
            std::slice::from_ref(&item),
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            false,
            "turn_end",
            &[],
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();
    let after_first_settle = fs::read_to_string(&path).unwrap().lines().count();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            true,
            "prompt_accepted",
            std::slice::from_ref(&item),
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();
    let after_second_admission = fs::read_to_string(&path).unwrap().lines().count();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            false,
            "turn_end",
            &[],
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();
    let content = fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 2, "the settle compacts to verdict + snapshot");
    assert_eq!(after_first_settle, 2, "the first settle compacted");
    assert_eq!(
        after_second_admission, 4,
        "the second admission grew the file"
    );
    let verdict: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(verdict["busy"], false);
    assert_eq!(verdict["operation"], "turn_end");
    let snapshot: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(snapshot["type"], "queue_snapshot");
    // the compact keeps the LATEST snapshot per session: the
    // settle's (empty) lanes, not the admission's parked row.
    assert_eq!(snapshot["steering"].as_array().map(Vec::len), Some(0));
    drop(journal);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    let restored = reopened.latest_queue_snapshot("s1").unwrap();
    assert_eq!(restored.0, Vec::new());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// An unchanged verdict appends the snapshot alone and never compacts
/// (TS `record` early-returns before its compaction check).
#[test]
fn worker_journal_unchanged_verdict_does_not_compact() {
    let path = temp_path("unchanged-nocompact.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            None,
            true,
            "prompt_accepted",
            &[],
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            None,
            false,
            "turn_end",
            &[],
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();
    let lines_after_settle = fs::read_to_string(&path).unwrap().lines().count();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            None,
            false,
            "turn_end",
            &[],
            &[],
            /*suspended*/ false,
            None,
        )
        .unwrap();
    let lines_after_unchanged = fs::read_to_string(&path).unwrap().lines().count();
    assert_eq!(lines_after_unchanged, lines_after_settle + 1);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_missing_or_unreadable_file_is_not_interrupted() {
    let path = temp_path("missing.recovery.jsonl");
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    std::fs::write(&path, "not json").unwrap();
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    let _ = fs::remove_dir_all(path.parent().unwrap());
}
// -----------------------------------------------------------------------
// Checkpoint transactions (the cloud-keyed delivery's commit unit)
// -----------------------------------------------------------------------

/// One full keyed checkpoint: the transaction line carries the
/// snapshot, the busy verdict, and the cloud admission together, and
/// the reopen replays all three (the lane restore and the inbox key
/// land together or not at all).
/// Unix-only: the keyed (cloud) admission path fails closed off
/// unix, so its success verifiers run where the path exists.
#[cfg(unix)]
#[test]
fn checkpoint_transaction_replays_snapshot_and_admission_together() {
    let path = temp_path("transaction.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    let receipt = serde_json::json!({
        "id": "agentmsg_tx1",
        "deliveryStatus": "delivered",
        "deliveryMode": "steer",
    });
    journal
        .record_queue_checkpoint(
            "sess-a",
            "sess-a-file",
            None,
            true,
            "steer_queued",
            &[WorkerQueueItemRecord {
                message: "cloud note".to_string(),
                priority: None,
                preview: None,
                custom_message: None,
                queue_key: None,
                queue_visible: true,
                policy: "injected".to_string(),
                agent_message: None,
                forced_batch: false,
                images: Vec::new(),
            }],
            &[],
            /*suspended*/ false,
            Some(("msgreq_tx1", &receipt)),
        )
        .unwrap();
    drop(journal);
    let reloaded = WorkerRecoveryJournal::open(&path).unwrap();
    assert_eq!(
        reloaded.cloud_inbox_receipt("msgreq_tx1"),
        Some(&receipt),
        "the admission replays"
    );
    let (steering, _, _) = crate::worker::restore_queue_snapshot(&reloaded, "sess-a");
    assert_eq!(
        steering.len(),
        1,
        "the queue row replays with the admission"
    );
    assert_eq!(steering[0].message, "cloud note");
    assert!(
        reloaded
            .latest
            .get("sess-a")
            .is_some_and(|record| record.busy),
        "the busy verdict replays"
    );
    // One transaction line on disk, sealed with its digest.
    let content = fs::read_to_string(&path).unwrap();
    let transaction_lines = content
        .lines()
        .filter(|line| line.contains("queue_checkpoint_transaction"))
        .count();
    assert_eq!(transaction_lines, 1, "one transaction line: {content}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// A crash-torn transaction append (the last line truncated mid-JSON)
/// drops the WHOLE transaction — the queue row never replays without
/// its request-id admission — and the repair truncates the fragment
/// so the next append cannot glue onto it.
/// Unix-only: the keyed (cloud) admission path fails closed off
/// unix, so its success verifiers run where the path exists.
#[cfg(unix)]
#[test]
fn torn_transaction_tail_drops_all_of_it_and_repairs_the_file() {
    let path = temp_path("torn-transaction.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    let receipt = serde_json::json!({ "id": "agentmsg_tx2", "deliveryStatus": "delivered" });
    journal
        .record_queue_checkpoint(
            "sess-b",
            "sess-b-file",
            None,
            true,
            "steer_queued",
            &[],
            &[],
            /*suspended*/ false,
            Some(("msgreq_tx2", &receipt)),
        )
        .unwrap();
    // The crash: the final append lands only partially.
    let content = fs::read_to_string(&path).unwrap();
    let torn: String = content.lines().last().unwrap().chars().take(40).collect();
    fs::write(&path, &torn).unwrap();
    // The reload: the torn transaction replays as nothing (no
    // snapshot, no key) and the file is repaired (the fragment gone).
    drop(journal);
    let reloaded = WorkerRecoveryJournal::open(&path).unwrap();
    assert!(
        reloaded.cloud_inbox_receipt("msgreq_tx2").is_none(),
        "a torn transaction never leaves its admission"
    );
    assert!(
        reloaded.latest_queue_snapshot("sess-b").is_none(),
        "a torn transaction never leaves its queue row"
    );
    let repaired = fs::read_to_string(&path).unwrap();
    assert!(
        !repaired.contains(&torn[..20]),
        "the torn fragment was truncated: {repaired}"
    );
    // The next append writes onto the clean boundary and replays.
    drop(reloaded);
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record_queue_checkpoint(
            "sess-b",
            "sess-b-file",
            None,
            true,
            "steer_queued",
            &[],
            &[],
            /*suspended*/ false,
            Some(("msgreq_tx3", &receipt)),
        )
        .unwrap();
    drop(journal);
    let reloaded = WorkerRecoveryJournal::open(&path).unwrap();
    assert_eq!(
        reloaded.cloud_inbox_receipt("msgreq_tx3"),
        Some(&receipt),
        "the post-repair append replays cleanly"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// Unix-only: the keyed (cloud) admission path fails closed off
/// unix, so its success verifiers run where the path exists.
#[cfg(unix)]
#[test]
fn failed_replay_sync_refuses_readable_admission_then_compaction_keeps_it() {
    let path = temp_path("replay-sync.jsonl");
    let receipt = serde_json::json!({ "id": "agentmsg_sync", "deliveryStatus": "delivered" });
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal.fail_next_cloud_sync();
    assert!(
        journal
            .record_queue_checkpoint(
                "sess-a",
                "sess-a-file",
                None,
                true,
                "steer_queued",
                &[],
                &[],
                /*suspended*/ false,
                Some(("msgreq_sync", &receipt)),
            )
            .is_err()
    );
    assert!(journal.is_quarantined());
    assert!(fs::read_to_string(&path).unwrap().contains("msgreq_sync"));
    assert!(
        journal
            .record("sess-a", "sess-a-file", None, false, "turn_end")
            .is_err()
    );
    // The restart: the quarantined writer is gone before the reopen.
    drop(journal);
    let before = fs::read(&path).unwrap();
    // Even a readable complete line is not admissible if the restart
    // cannot successfully sync the journal before replaying it.
    assert!(
        WorkerRecoveryJournal::open_with_sync(&path, |_| {
            Err(std::io::Error::other("injected reopen fsync failure"))
        })
        .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    let mut reopened = WorkerRecoveryJournal::open(&path).unwrap();
    assert_eq!(reopened.cloud_inbox_receipt("msgreq_sync"), Some(&receipt));
    // Settling all sessions compacts via synced replacement + parent
    // directory sync. The inbox key survives the atomic replacement.
    reopened
        .record("sess-a", "sess-a-file", None, false, "turn_end")
        .unwrap();
    drop(reopened);
    let settled = WorkerRecoveryJournal::open(&path).unwrap();
    assert_eq!(settled.cloud_inbox_receipt("msgreq_sync"), Some(&receipt));
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 3);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// Unix-only: the keyed (cloud) admission path fails closed off
/// unix, so its success verifiers run where the path exists.
#[cfg(unix)]
#[test]
fn undelimited_transaction_repairs_before_append_and_unknown_version_fails_closed() {
    let path = temp_path("delimiter-version.jsonl");
    let receipt = serde_json::json!({ "id": "agentmsg_v", "deliveryStatus": "delivered" });
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record_queue_checkpoint(
            "sess-a",
            "sess-a-file",
            None,
            true,
            "steer_queued",
            &[],
            &[],
            /*suspended*/ false,
            Some(("msgreq_v", &receipt)),
        )
        .unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes.pop(); // valid complete transaction without newline
    fs::write(&path, bytes).unwrap();
    drop(journal);
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    assert_eq!(journal.cloud_inbox_receipt("msgreq_v"), Some(&receipt));
    journal
        .record("sess-a", "sess-a-file", None, false, "turn_end")
        .unwrap();
    drop(journal);
    assert_eq!(
        WorkerRecoveryJournal::open(&path)
            .unwrap()
            .cloud_inbox_receipt("msgreq_v"),
        Some(&receipt)
    );
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    // Compaction has replaced the original transaction. Append another
    // keyed checkpoint to test a future-format transaction.
    journal
        .record_queue_checkpoint(
            "sess-a",
            "sess-a-file",
            None,
            true,
            "steer_queued",
            &[],
            &[],
            /*suspended*/ false,
            Some(("msgreq_v2", &receipt)),
        )
        .unwrap();
    drop(journal);
    let content = fs::read_to_string(&path).unwrap();
    let last = content.lines().last().unwrap();
    let mut value: Value = serde_json::from_str(last).unwrap();
    value["version"] = serde_json::json!(CHECKPOINT_TRANSACTION_VERSION + 1);
    let replaced = content.replacen(last, &serde_json::to_string(&value).unwrap(), 1);
    fs::write(&path, &replaced).unwrap();
    assert!(WorkerRecoveryJournal::open(&path).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), replaced);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[cfg(unix)]
#[test]
fn cloud_journal_rejects_a_symlink_parent_and_tightens_a_loose_own_one() {
    let path = temp_path("safe.jsonl");
    let linked = path.with_file_name("linked.jsonl");
    fs::write(&path, "").unwrap();
    std::os::unix::fs::symlink(&path, &linked).unwrap();
    assert!(WorkerRecoveryJournal::open(&linked).is_err());
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    // A loose own parent is tightened and the keyed commit lands; a
    // parent owned by anyone else still fails closed — it cannot be
    // tightened, and privacy is never assumed from it.
    let parent = path.parent().unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
    journal
        .record_queue_checkpoint(
            "sess-a",
            "sess-a-file",
            None,
            true,
            "steer_queued",
            &[],
            &[],
            /*suspended*/ false,
            Some(("msgreq_private", &serde_json::json!({"id":"receipt"}))),
        )
        .unwrap();
    assert!(!journal.is_quarantined());
    assert_eq!(
        pa_core::platform::perms::file_mode(parent),
        Some(0o700),
        "the loose own parent is tightened"
    );
    let _ = fs::remove_dir_all(parent);
}

/// The regression (the #3164 review): a NORMAL journal parent — the
/// mode `create_dir_all` produces under the usual umask — must not
/// quarantine the keyed commit. The first keyed checkpoint against a
/// plain-created parent tightens it to the private mode and lands;
/// the restart replays the admission from it.
#[cfg(unix)]
#[test]
fn keyed_commit_tightens_a_normal_parent_instead_of_quarantining() {
    let dir = temp_path_root();
    fs::create_dir_all(&dir).unwrap();
    // The umask-independent normal shape: what create_dir_all makes
    // on the usual 022 umask.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.join("recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record_queue_checkpoint(
            "sess-n",
            "sess-n-file",
            None,
            true,
            "steer_queued",
            &[],
            &[],
            /*suspended*/ false,
            Some((
                "msgreq_normal",
                &serde_json::json!({"id": "receipt-normal"}),
            )),
        )
        .unwrap_or_else(|error| panic!("keyed commit against a normal parent: {error:#}"));
    assert!(!journal.is_quarantined());
    assert_eq!(
        pa_core::platform::perms::file_mode(&dir),
        Some(0o700),
        "the parent is tightened to the private mode"
    );
    drop(journal);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    assert_eq!(
        reopened.cloud_inbox_receipt("msgreq_normal"),
        Some(&serde_json::json!({"id": "receipt-normal"}))
    );
    let _ = fs::remove_dir_all(&dir);
}

/// The journal FILE is private from its first write (the review's 0644
/// window): the unkeyed create lands 0600, and a missing parent chain
/// is created private at open.
#[cfg(unix)]
#[test]
fn unkeyed_first_write_creates_the_journal_privately() {
    let dir = temp_path_root();
    fs::create_dir_all(&dir).unwrap();
    // The umask-independent normal shape: what create_dir_all makes
    // on the usual 022 umask.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.join("recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("sess-p", "sess-p-file", None, true, "prompt_accepted")
        .unwrap();
    assert_eq!(
        pa_core::platform::perms::file_mode(&path),
        Some(0o600),
        "the journal inode is private from its first write"
    );
    // A missing parent chain is created private.
    let nested_path = dir.join("nested").join("recovery.jsonl");
    let mut nested = WorkerRecoveryJournal::open(&nested_path).unwrap();
    nested
        .record("sess-q", "sess-q-file", None, true, "prompt_accepted")
        .unwrap();
    assert_eq!(
        pa_core::platform::perms::file_mode(&dir.join("nested")),
        Some(0o700),
        "the created parent chain is private"
    );
    assert_eq!(
        pa_core::platform::perms::file_mode(&nested_path),
        Some(0o600)
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A journal written by an older version (the umask-default 0644
/// inode) moves to a fresh private inode at open: the bytes are
/// preserved verbatim, the mode becomes 0600, the inode changes, and
/// appends after the swap keep landing in the private inode.
#[cfg(unix)]
#[test]
fn legacy_loose_journal_moves_to_a_fresh_private_inode() {
    let dir = temp_path_root();
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("sess-l", "sess-l-file", None, true, "prompt_accepted")
        .unwrap();
    // The old version's shape: the same journal at the umask-default
    // 0644, with another user's descriptor conceptually already open.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let before = fs::symlink_metadata(&path).unwrap();
    let bytes = fs::read(&path).unwrap();

    drop(journal);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();

    let after = fs::symlink_metadata(&path).unwrap();
    assert_ne!(
        (after.dev(), after.ino()),
        (before.dev(), before.ino()),
        "the journal moves to a fresh private inode"
    );
    assert_eq!(pa_core::platform::perms::file_mode(&path), Some(0o600));
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "history is preserved byte-for-byte"
    );
    // The private inode keeps serving: an append after the swap
    // survives a reopen.
    let mut journal = reopened;
    journal
        .record("sess-m", "sess-m-file", None, true, "prompt_accepted")
        .unwrap();
    assert!(
        WorkerRecoveryJournal::read_interrupted(&path),
        "the post-swap append lands and replays"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A symlink parent is rejected BEFORE any chmod: the target of a
/// same-user symlink keeps its mode, and the keyed commit fails
/// closed instead (the review's redirect scenario).
#[cfg(unix)]
#[test]
fn keyed_commit_on_a_symlinked_parent_rejects_without_touching_the_target() {
    let root = temp_path_root();
    let target = root.join("target");
    fs::create_dir_all(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    let link = root.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut journal = WorkerRecoveryJournal::open(&link.join("recovery.jsonl")).unwrap();
    journal
        .record_queue_checkpoint(
            "sess-s",
            "sess-s-file",
            None,
            true,
            "steer_queued",
            &[],
            &[],
            /*suspended*/ false,
            Some(("msgreq_link", &serde_json::json!({"id":"receipt"}))),
        )
        .expect_err("the O_NOFOLLOW open refuses the symlinked parent");
    assert!(journal.is_quarantined());
    assert_eq!(
        pa_core::platform::perms::file_mode(&target),
        Some(0o755),
        "the symlink target is never tightened"
    );
    let _ = fs::remove_dir_all(&root);
}

/// The keyed worker journal inherits the strict establishment: a
/// keyed commit under a symlinked placement is refused with the
/// shared target's mode UNTOUCHED (the deployment note — symlinked
/// HOME/override placements now fail closed for the keyed path
/// too).
#[cfg(unix)]
#[test]
fn keyed_establish_refuses_a_symlinked_placement_without_mutation() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp_path_root();
    let victim = root.join("victim");
    fs::create_dir_all(&victim).unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o755)).unwrap();
    let link = root.join("retargetable");
    std::os::unix::fs::symlink(&victim, &link).unwrap();
    let mut journal = WorkerRecoveryJournal::open(&link.join("recovery.jsonl")).unwrap();
    journal
        .record_queue_checkpoint(
            "sess-v",
            "sess-v-file",
            None,
            true,
            "steer_queued",
            &[],
            &[],
            /*suspended*/ false,
            Some(("msgreq_victim", &serde_json::json!({"id":"receipt"}))),
        )
        .expect_err("the keyed establishment refuses the symlinked placement");
    assert!(journal.is_quarantined());
    assert_eq!(
        pa_core::platform::perms::file_mode(&victim),
        Some(0o755),
        "the shared target's mode is never tightened through the rejected placement"
    );
}

/// The first-use durability belt (the reviewer's follow-up): the
/// created ancestor's NAME is synced in its VERIFIED containing
/// directory immediately after mkdirat, and a sync failure fails the
/// establishment closed — no acknowledged append can ever rest on a
/// non-durable ancestor.
#[cfg(unix)]
#[test]
fn a_failed_ancestor_sync_fails_the_establishment_closed() {
    // The injector is test-LOCAL: only this call can consume it, so
    // no concurrently running test is affected.
    let fail_first_mkdir_sync = std::sync::atomic::AtomicBool::new(true);
    let root = temp_path_root();
    let error = establish_private_journal_parent_injecting(
        &root.join("fresh/nested/recovery.jsonl"),
        &fail_first_mkdir_sync,
    )
    .expect_err("the ancestor sync failure fails closed");
    assert!(
        error.to_string().contains("injected ancestor sync"),
        "the injected sync failure refuses the establishment: {error:#}"
    );
}

/// A malformed path (a `..`-bearing input) is refused by the syntax
/// prevalidation BEFORE any directory is opened or created — zero
/// mutations on malformed paths.
#[cfg(unix)]
#[test]
fn a_malformed_placement_is_refused_before_any_mutation() {
    let root = temp_path_root();
    let malformed = root.join("created-then-up/../escape/recovery.jsonl");
    let error = establish_private_journal_parent(&malformed)
        .expect_err("a ..-bearing placement is refused");
    assert!(
        error.to_string().contains("normalized absolute path"),
        "the syntax prevalidation refuses first: {error:#}"
    );
    assert!(
        !root.join("created-then-up").exists(),
        "no component is created for a malformed path"
    );
}

/// Platforms without the owner/mode probes fail closed: keyed journal
/// privacy is never assumed from inherited ACLs.
#[cfg(not(unix))]
#[test]
fn keyed_journal_privacy_fails_closed_off_unix() {
    let dir = temp_path_root();
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("recovery.jsonl");
    assert!(validate_private_journal_parent(&path).is_err());
    assert!(crate::cloud_family::CloudInboxLog::open(&path).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Mid-file corruption (an unparsable line followed by a valid one)
/// fails closed: the open refuses, the revival evidence reads as
/// nothing, and the file is left byte-for-byte alone — history is
/// never silently dropped.
#[test]
fn mid_file_corruption_fails_closed_and_preserves_the_file() {
    let path = temp_path("mid-file.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("sess-c", "sess-c-file", None, true, "prompt_accepted")
        .unwrap();
    drop(journal);
    let valid = fs::read_to_string(&path).unwrap();
    // The corruption: a bad line, then a valid append after it.
    fs::write(&path, format!("{{this is not json\n{valid}")).unwrap();
    let content_before = fs::read_to_string(&path).unwrap();
    assert!(
        WorkerRecoveryJournal::open(&path).is_err(),
        "mid-file corruption fails closed"
    );
    assert!(
        !WorkerRecoveryJournal::read_interrupted(&path),
        "corrupted evidence proves nothing (uncertainty must not revive)"
    );
    assert!(
        WorkerRecoveryJournal::read_latest(&path).is_err(),
        "the read seam fails closed too"
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        content_before,
        "the corrupted file is never rewritten"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// A corrupted-but-parseable transaction line (the digest does not
/// match its records) replays as nothing — half a transaction is
/// never a transaction.
/// Unix-only: the keyed (cloud) admission path fails closed off
/// unix, so its success verifiers run where the path exists.
#[cfg(unix)]
#[test]
fn a_digest_mismatched_transaction_replays_as_nothing() {
    let path = temp_path("bad-digest.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    let receipt = serde_json::json!({ "id": "agentmsg_tx4", "deliveryStatus": "delivered" });
    journal
        .record_queue_checkpoint(
            "sess-d",
            "sess-d-file",
            None,
            true,
            "steer_queued",
            &[],
            &[],
            /*suspended*/ false,
            Some(("msgreq_tx4", &receipt)),
        )
        .unwrap();
    // Corrupt the digest in place (a complete line, a wrong seal).
    let content = fs::read_to_string(&path).unwrap();
    let corrupted = content.replace("\"digest\":\"", "\"digest\":\"deadbeef");
    assert_ne!(corrupted, content, "the digest must be corruptible");
    fs::write(&path, corrupted).unwrap();
    // The scan drops the whole transaction and repairs the tail.
    drop(journal);
    let reloaded = WorkerRecoveryJournal::open(&path).unwrap();
    assert!(
        reloaded.cloud_inbox_receipt("msgreq_tx4").is_none(),
        "a mismatched seal never replays its admission"
    );
    assert!(
        reloaded.latest_queue_snapshot("sess-d").is_none(),
        "a mismatched seal never replays its queue row"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// Upstream #3387: a rival writer (a second open, or the supervisor's
/// settle) is fenced while another worker still appends, and the
/// active append survives intact.
#[test]
fn competing_worker_writers_cannot_replace_an_active_append() {
    for contender in ["open", "settle"] {
        let path = temp_path("active-append.recovery.jsonl");
        let mut owner = WorkerRecoveryJournal::open(&path).unwrap();
        owner
            .record("s1", "sess1", None, true, "prompt_accepted")
            .unwrap();
        let first = owner.get_latest().pop().unwrap();
        let record = WorkerRecoveryRecord {
            active_session_id: "s2".to_string(),
            session_id: "sess2".to_string(),
            session_file: None,
            busy: true,
            operation: "prompt_accepted".to_string(),
            recorded_at: "2026-10-11T00:00:01Z".to_string(),
        };
        let mut bytes = serde_json::to_vec(&record).unwrap();
        bytes.push(b'\n');
        let split = bytes.len() / 2;
        let mut active_append = OpenOptions::new().append(true).open(&*path).unwrap();
        active_append.write_all(&bytes[..split]).unwrap();
        let expected = fs::read(&path).unwrap();
        let result = match contender {
            "open" => WorkerRecoveryJournal::open(&path).map(drop),
            "settle" => WorkerRecoveryJournal::settle_busy_records(&path, "worker_gave_up"),
            _ => unreachable!("known contender"),
        };
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert!(
            result.is_err(),
            "a rival writer must not acquire the active journal"
        );
        active_append.write_all(&bytes[split..]).unwrap();
        active_append.sync_all().unwrap();
        drop(active_append);
        drop(owner);
        let reopened = WorkerRecoveryJournal::open(&path).unwrap();
        let mut latest = reopened.get_latest();
        latest.sort_by(|left, right| left.active_session_id.cmp(&right.active_session_id));
        assert_eq!(latest, vec![first, record]);
    }
}

/// Upstream #3387: dropping the journal releases write ownership even
/// while an inherited duplicate of the lock descriptor survives, and
/// closing that duplicate never releases the successor's ownership.
#[cfg(unix)]
#[test]
#[expect(
    clippy::used_underscore_binding,
    reason = "duplicates the private lifetime guard to model an inherited descriptor"
)]
fn dropping_a_journal_releases_ownership_while_a_duplicate_handle_survives() {
    let path = temp_path("duplicate-owner.recovery.jsonl");
    let mut owner = WorkerRecoveryJournal::open(&path).unwrap();
    owner
        .record("s1", "sess1", None, true, "prompt_accepted")
        .unwrap();
    let expected = owner.get_latest();
    let inherited = owner._write_owner.file.try_clone().unwrap();
    assert!(WorkerRecoveryJournal::open(&path).is_err());

    drop(owner);
    let successor = WorkerRecoveryJournal::open(&path)
        .expect("logical owner drop releases its lock even while a duplicate handle survives");
    assert_eq!(successor.get_latest(), expected);
    assert!(WorkerRecoveryJournal::open(&path).is_err());

    drop(inherited);
    assert!(
        WorkerRecoveryJournal::open(&path).is_err(),
        "closing the old handle must not release the successor's ownership",
    );
    drop(successor);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    assert_eq!(reopened.get_latest(), expected);
}

/// A parked queue revives parked, with its forced-batch and image rows
/// (the graceful-shutdown continuation's restore).
#[test]
fn a_suspended_snapshot_restores_parked_with_forced_and_image_rows() {
    let path = temp_path("suspended-snapshot.recovery.jsonl");
    let item = WorkerQueueItemRecord {
        message: "look at this".to_string(),
        priority: None,
        preview: None,
        custom_message: None,
        queue_key: None,
        queue_visible: true,
        policy: queue_policy_default(),
        agent_message: None,
        forced_batch: true,
        images: vec![pa_agent::types::ImageContent {
            data: "aGk=".to_string(),
            mime_type: "image/png".to_string(),
        }],
    };
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record_queue_snapshot(
            "s1",
            std::slice::from_ref(&item),
            &[],
            /*suspended*/ true,
        )
        .unwrap();
    drop(journal);
    assert_eq!(
        WorkerRecoveryJournal::read_queue_snapshot(&path, "s1").unwrap(),
        Some((vec![item.clone()], Vec::new(), true))
    );
    assert_eq!(
        WorkerRecoveryJournal::open(&path)
            .unwrap()
            .latest_queue_snapshot("s1"),
        Some((vec![item], Vec::new(), true))
    );
}

/// The new flags are omitted while unset: a checkpoint transaction
/// written before they existed re-serializes to the same canonical
/// JSON, so its digest still verifies and it replays.
#[test]
fn unset_queue_flags_keep_older_transaction_digests_valid() {
    let item = WorkerQueueItemRecord {
        message: "m".to_string(),
        priority: None,
        preview: None,
        custom_message: None,
        queue_key: None,
        queue_visible: true,
        policy: queue_policy_default(),
        agent_message: None,
        forced_batch: false,
        images: Vec::new(),
    };
    let snapshot = WorkerQueueSnapshotRecord {
        version: QUEUE_SNAPSHOT_VERSION,
        r#type: QUEUE_SNAPSHOT_RECORD_TYPE.to_string(),
        active_session_id: "s1".to_string(),
        steering: vec![item],
        follow_up: Vec::new(),
        suspended: false,
        folded: Vec::new(),
        recorded_at: "2026-01-01T00:00:00.000Z".to_string(),
    };
    assert_eq!(
        serde_json::to_value(&snapshot).unwrap(),
        serde_json::json!({
            "version": QUEUE_SNAPSHOT_VERSION,
            "type": QUEUE_SNAPSHOT_RECORD_TYPE,
            "active_session_id": "s1",
            "steering": [{ "message": "m", "queue_visible": true, "policy": "queued" }],
            "follow_up": [],
            "recorded_at": "2026-01-01T00:00:00.000Z",
        })
    );
}
