use super::*;

fn evaluation(
    pending: u64,
    ingestion_share: Option<f64>,
    ingestion_turn_share: Option<f64>,
    current_mode: DigestLaneMode,
) -> DigestEvaluation {
    DigestEvaluation {
        pending,
        ingestion_share,
        ingestion_turn_share,
        current_mode,
    }
}

#[test]
fn switches_to_digest_on_the_first_crossed_trigger_from_any_trigger() {
    let mut controller = DigestLaneController::default();
    let decision = controller.evaluate(evaluation(6, None, None, DigestLaneMode::Push));
    assert!(decision.changed);
    assert_eq!(decision.mode, DigestLaneMode::Digest);
    assert_eq!(decision.reason, DigestDecisionReason::PendingPressure);

    let mut controller = DigestLaneController::default();
    let decision = controller.evaluate(evaluation(0, Some(0.25), None, DigestLaneMode::Push));
    assert!(decision.changed);
    assert_eq!(decision.reason, DigestDecisionReason::IngestionContextShare);

    let mut controller = DigestLaneController::default();
    let decision = controller.evaluate(evaluation(0, None, Some(0.4), DigestLaneMode::Push));
    assert!(decision.changed);
    assert_eq!(decision.reason, DigestDecisionReason::IngestionTurnShare);
}

#[test]
fn holds_digest_until_every_trigger_relaxes_below_half_its_value() {
    let mut controller = DigestLaneController::default();
    controller.evaluate(evaluation(6, None, None, DigestLaneMode::Push));
    // One quiet observation is not recovery: the EMA relaxes below 2.5
    // only after several.
    let decision = controller.evaluate(evaluation(1, None, None, DigestLaneMode::Digest));
    assert!(!decision.changed);
    assert_eq!(decision.mode, DigestLaneMode::Digest);
    // Relaxed shares but the EMA still above half: hold.
    let decision =
        controller.evaluate(evaluation(0, Some(0.05), Some(0.1), DigestLaneMode::Digest));
    assert!(!decision.changed);
    assert_eq!(decision.reason, DigestDecisionReason::Hold);
    // Fully quiet at last: recover.
    let decision =
        controller.evaluate(evaluation(0, Some(0.05), Some(0.1), DigestLaneMode::Digest));
    assert!(decision.changed);
    assert_eq!(decision.mode, DigestLaneMode::Push);
    assert_eq!(decision.reason, DigestDecisionReason::Recovered);
}

#[test]
fn never_flaps_on_a_single_borderline_observation() {
    let mut controller = DigestLaneController::default();
    controller.evaluate(evaluation(6, None, None, DigestLaneMode::Push));
    // Borderline values (above half, below the trigger) hold digest.
    let decision =
        controller.evaluate(evaluation(2, Some(0.12), Some(0.2), DigestLaneMode::Digest));
    assert!(!decision.changed);
    let decision =
        controller.evaluate(evaluation(2, Some(0.12), Some(0.2), DigestLaneMode::Digest));
    assert!(!decision.changed);
    assert_eq!(decision.mode, DigestLaneMode::Digest);
}

#[test]
fn unknown_shares_are_unmeasured_never_crossed() {
    let mut controller = DigestLaneController::default();
    let decision = controller.evaluate(evaluation(3, None, None, DigestLaneMode::Push));
    assert!(!decision.changed);
    assert_eq!(decision.mode, DigestLaneMode::Push);
    assert_eq!(decision.reason, DigestDecisionReason::Hold);
}

#[test]
fn smooths_pending_pressure_with_an_ema_before_the_trigger() {
    let mut controller = DigestLaneController::new(DigestControllerOptions {
        ema_alpha: 0.5,
        ..DigestControllerOptions::default()
    });
    let decision = controller.evaluate(evaluation(4, None, None, DigestLaneMode::Push));
    assert!(!decision.changed);
    assert!((decision.pending_ema - 4.0).abs() < f64::EPSILON);
    let decision = controller.evaluate(evaluation(8, None, None, DigestLaneMode::Push));
    assert!(decision.changed);
    assert!((decision.pending_ema - 6.0).abs() < f64::EPSILON);
}

#[test]
fn digest_notice_content_matches_the_ts_wording() {
    let one = digest_notice_content(1, &["sender".to_string()]);
    assert!(one.contains("You have 1 unread inbox item in your inbox (from: sender)."));
    assert!(one.contains("await rlm.inbox.list()"));
    let many = digest_notice_content(
        7,
        &[
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
            "d".to_string(),
            "e".to_string(),
            "f".to_string(),
        ],
    );
    assert!(many.contains("7 unread inbox items"));
    // TS caps the sender list at five: "e, ..." trails the shown set.
    assert!(many.contains("e, ..."));
    assert!(!many.contains("e, f"));
}

#[test]
fn preview_caps_at_120_chars() {
    assert_eq!(preview("short"), "short");
    let long = "x".repeat(200);
    let clipped = preview(&long);
    assert_eq!(clipped.chars().count(), 123);
    assert!(clipped.ends_with("..."));
}

#[test]
fn sender_is_parent_of_reads_the_durable_parent_edge() {
    let mut core = super::super::SessionCore::test_core(None, "/tmp".to_string());
    assert!(!sender_is_parent_of(
        &json!({ "activeSessionId": "someone" }),
        &core
    ));
    core.parent_active_session_id = Some("parent-active".to_string());
    assert!(sender_is_parent_of(
        &json!({ "activeSessionId": "parent-active" }),
        &core
    ));
    core.parent_session_id = Some("parent-session".to_string());
    assert!(sender_is_parent_of(
        &json!({ "sessionId": "parent-session", "activeSessionId": "other" }),
        &core
    ));
}

/// The durable-replay contract (TS `agent-message-inbox`): entries and
/// read markers persist as `custom` session entries, so unread entries
/// survive restarts and a fresh inbox over the same store replays them.
#[test]
fn inbox_entries_and_read_markers_replay_from_the_durable_store() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("session.jsonl");
    let mut store = crate::session_store::SessionFile::create("/tmp", None, 0);
    store.set_path(path.clone());
    store.rewrite().unwrap();
    let digest = AgentMessageDigest::new(
        std::sync::Arc::new(std::sync::Mutex::new(super::super::SessionCore::test_core(
            Some(store),
            "/tmp".to_string(),
        ))),
        std::sync::Arc::new(std::sync::Mutex::new(None)),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    assert!(
        digest
            .configure_pin("digest")
            .unwrap()
            .get("digest")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
    let digested = digest
        .route_inbound_message(
            "agentmsg_1",
            "REPORT 481",
            &json!({
                "activeSessionId": "child-active",
                "sessionName": "child-1",
            }),
            Some("child"),
        )
        .expect("digested")
        .expect("digest receipt");
    assert!(digested.get("digestAt").is_some());
    let snapshot = digest.inbox_snapshot();
    assert_eq!(snapshot["unread"], json!(1));
    assert_eq!(snapshot["total"], json!(1));
    assert_eq!(snapshot["entries"][0]["content"], json!("REPORT 481"));
    assert_eq!(snapshot["entries"][0]["kind"], json!("agent_message"));

    // A fresh manager over a reloaded store keeps the entry and the
    // read state (the read markers are durable too).
    let read = digest.read_inbox(None).unwrap();
    assert_eq!(read["unread"], json!(0));
    assert!(read["entries"][0]["read"].as_bool().unwrap());
    assert_eq!(read["entries"][0]["content"], json!("REPORT 481"));

    let reloaded_store = crate::session_store::SessionFile::open(&path).unwrap();
    let digest = AgentMessageDigest::new(
        std::sync::Arc::new(std::sync::Mutex::new(super::super::SessionCore::test_core(
            Some(reloaded_store),
            "/tmp".to_string(),
        ))),
        std::sync::Arc::new(std::sync::Mutex::new(None)),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    let snapshot = digest.inbox_snapshot();
    assert_eq!(snapshot["total"], json!(1));
    assert_eq!(snapshot["unread"], json!(0));
    assert_eq!(snapshot["entries"][0]["read"], json!(true));
}

/// The arrivals ring counts ACCEPTED arrivals only (TS
/// `MessagingStats`' arrivals definition): the digest lane records
/// at its durable append, the push lane records at the delivery
/// path's enqueue (the caller's queue cap is that lane's admission),
/// and a rejected delivery records nothing — retries against a full
/// inbox or queue must not pin the controller's pending-pressure EMA
/// above the recovery half-threshold while every send fails.
#[test]
fn route_records_arrivals_only_for_accepted_deliveries() {
    let ring = |digest: &AgentMessageDigest| digest.messaging_snapshot().arrivals.last5m;
    let sender = json!({ "activeSessionId": "sender", "sessionName": "sender" });
    let digest_over = |store: Option<crate::session_store::SessionFile>| {
        AgentMessageDigest::new(
            std::sync::Arc::new(std::sync::Mutex::new(super::super::SessionCore::test_core(
                store,
                "/tmp".to_string(),
            ))),
            std::sync::Arc::new(std::sync::Mutex::new(None)),
            std::sync::Arc::new(tokio::sync::Notify::new()),
        )
    };

    // Accepted digest-lane delivery: exactly one arrival.
    let dir = tempfile::TempDir::new().unwrap();
    let mut store = crate::session_store::SessionFile::create("/tmp", None, 0);
    store.set_path(dir.path().join("session.jsonl"));
    store.rewrite().unwrap();
    let digest = digest_over(Some(store));
    digest.configure_pin("digest").unwrap();
    digest
        .route_inbound_message("agentmsg_ok", "accepted", &sender, Some("sibling"))
        .expect("digest receipt");
    assert_eq!(
        ring(&digest),
        1,
        "the accepted delivery recorded no arrival"
    );

    // Rejected digest-lane delivery (the durable append fails): none.
    let mut broken = crate::session_store::SessionFile::create("/tmp", None, 0);
    broken.set_path(dir.path().to_path_buf()); // a directory: every append fails
    let digest = digest_over(Some(broken));
    digest.configure_pin("digest").unwrap();
    digest
        .route_inbound_message("agentmsg_reject", "rejected", &sender, Some("sibling"))
        .expect_err("the broken store answered success");
    assert_eq!(
        ring(&digest),
        0,
        "the rejected delivery counted as an arrival"
    );

    // Push-lane route: the arrival belongs to the delivery path's
    // enqueue (the caller's queue cap is the push admission), so the
    // route itself records nothing.
    let digest = digest_over(None);
    digest.configure_pin("push").unwrap();
    let routed = digest
        .route_inbound_message("agentmsg_push", "pushed", &sender, Some("sibling"))
        .expect("route failed");
    assert!(routed.is_none(), "a push-pinned route digested");
    assert_eq!(ring(&digest), 0, "the push route pre-recorded an arrival");
}

/// A test digest over a real store (the burst tests need the durable
/// append to run in full).
fn digest_over_store() -> (Arc<AgentMessageDigest>, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().unwrap();
    let mut store = crate::session_store::SessionFile::create("/tmp", None, 0);
    store.set_path(dir.path().join("session.jsonl"));
    store.rewrite().unwrap();
    let digest = AgentMessageDigest::new(
        std::sync::Arc::new(std::sync::Mutex::new(SessionCore::test_core(
            Some(store),
            "/tmp".to_string(),
        ))),
        std::sync::Arc::new(std::sync::Mutex::new(None)),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    digest.configure_pin("digest").unwrap();
    (std::sync::Arc::new(digest), dir)
}

fn sibling_sender() -> Value {
    json!({ "activeSessionId": "sender", "sessionName": "sender" })
}

/// The admission cap and the durable append are ONE lock section: with
/// the cap check in a separate section, every concurrently in-flight
/// delivery observes the below-cap count and appends, growing the
/// durable inbox past its advertised bound. The test parks a burst of
/// deliveries at the append's inbox lock (the check would already
/// have run in the two-section form), then releases them at once —
/// exactly ONE lands; the rest answer the capacity error.
#[test]
fn concurrent_deliveries_cannot_append_past_the_inbox_cap() {
    let (digest, _dir) = digest_over_store();
    // Fill the inbox to one below the cap.
    for index in 0..INBOX_MAX_UNREAD - 1 {
        digest
            .route_inbound_message(
                &format!("agentmsg_fill_{index}"),
                "fill",
                &sibling_sender(),
                Some("sibling"),
            )
            .expect("route failed")
            .expect("the capped prefill digested");
    }
    // Park the burst at the append section.
    let parked_inbox = digest.inbox.lock().unwrap();
    let mut deliveries = Vec::new();
    for index in 0..8 {
        let digest = std::sync::Arc::clone(&digest);
        deliveries.push(std::thread::spawn(move || {
            digest.route_inbound_message(
                &format!("agentmsg_burst_{index}"),
                "burst",
                &sibling_sender(),
                Some("sibling"),
            )
        }));
    }
    // The burst settles at the inbox acquisition (their evaluates ran:
    // the lane is digest-pinned).
    std::thread::sleep(std::time::Duration::from_millis(200));
    drop(parked_inbox);
    let mut digested = 0;
    for delivery in deliveries {
        match delivery.join().unwrap() {
            Ok(Some(_receipt)) => digested += 1,
            Ok(None) => panic!("a digest-lane route fell to push"),
            Err(error) => assert!(
                error.to_string().contains("too many pending messages"),
                "unexpected refusal: {error}"
            ),
        }
    }
    assert_eq!(digested, 1, "more than one burst delivery landed");
    let snapshot = digest.inbox_snapshot();
    assert_eq!(
        snapshot["unread"],
        json!(INBOX_MAX_UNREAD),
        "the burst grew the inbox past the cap: {snapshot}"
    );
}

/// The watch-event admission cap rides the same ONE lock section as
/// its durable append: with the check in a separate section, a burst
/// of watch events (which arrive concurrently with the digest
/// deliveries through the shared poll sink) would all observe the
/// below-cap count and all append. The parked-burst shape again
/// allows exactly ONE entry.
#[test]
fn concurrent_watch_events_cannot_append_past_the_inbox_cap() {
    let (digest, _dir) = digest_over_store();
    for index in 0..INBOX_MAX_UNREAD - 1 {
        digest.emit_watch_notice("agent", &format!("[watch-agent child:c{index}]"));
    }
    let parked_inbox = digest.inbox.lock().unwrap();
    let mut watchers = Vec::new();
    for index in 0..8 {
        let digest = std::sync::Arc::clone(&digest);
        watchers.push(std::thread::spawn(move || {
            digest.emit_watch_notice("agent", &format!("[watch-agent child:w{index}]"));
        }));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    drop(parked_inbox);
    for watcher in watchers {
        watcher.join().unwrap();
    }
    let snapshot = digest.inbox_snapshot();
    assert_eq!(
        snapshot["unread"],
        json!(INBOX_MAX_UNREAD),
        "the watch burst grew the inbox past the cap: {snapshot}"
    );
}

/// A delivery that decided digest BEFORE a session replacement must
/// not append into the replacement's store: the evaluate ran in an
/// earlier lock section, the replacement's store swap + pin reset can
/// complete while the delivery is parked between its sections, and
/// the append's own lane re-validation must answer push — the stale
/// decision falls to the push path and the replacement's durable
/// inbox stays empty (replacements start push-pinned).
#[test]
fn a_delivery_parked_across_a_replacement_never_digests_into_it() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut old_store = crate::session_store::SessionFile::create("/tmp", None, 0);
    old_store.set_path(dir.path().join("old-session.jsonl"));
    old_store.rewrite().unwrap();
    let core = std::sync::Arc::new(std::sync::Mutex::new(SessionCore::test_core(
        Some(old_store),
        "/tmp".to_string(),
    )));
    let digest = std::sync::Arc::new(AgentMessageDigest::new(
        std::sync::Arc::clone(&core),
        std::sync::Arc::new(std::sync::Mutex::new(None)),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    ));
    digest.configure_pin("digest").unwrap();
    // Park the delivery between its evaluate (which decides digest)
    // and its append: hold the inbox lock across the replacement.
    let parked_inbox = digest.inbox.lock().unwrap();
    let delivery = {
        let digest = std::sync::Arc::clone(&digest);
        std::thread::spawn(move || {
            digest.route_inbound_message(
                "agentmsg_parked",
                "REPORT 481",
                &sibling_sender(),
                Some("sibling"),
            )
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(200));
    // The replacement: the digest's one [counters -> core] hold (the
    // same section `SessionNavigation::replace_session` runs).
    let mut fresh = crate::session_store::SessionFile::create("/tmp", None, 0);
    fresh.set_path(dir.path().join("fresh-session.jsonl"));
    fresh.rewrite().unwrap();
    drop(digest.reset_for_replacement(|core| core.store.replace(fresh)));
    // Release the parked delivery: the stale digest decision must be
    // refused at the append.
    drop(parked_inbox);
    let routed = delivery.join().unwrap().expect("route failed");
    assert!(routed.is_none(), "the stale decision digested: {routed:?}");
    let snapshot = digest.inbox_snapshot();
    assert_eq!(
        snapshot["total"],
        json!(0),
        "the replacement's inbox: {snapshot}"
    );
}

/// A replacement reset leaves the controller's counters fresh: the
/// retired session's arrivals and turn accounting must not leak into
/// the replacement's lane evaluation (an auto-armed replacement would
/// read stale pressure and mis-decide).
#[test]
fn a_replacement_reset_clears_the_counters_and_turn_accounting() {
    let (digest, _dir) = digest_over_store();
    digest.record_arrival(crate::util::now_ms());
    digest.note_model_step(10, true);
    digest.note_send_attempt(true);
    digest.reset_for_replacement(|_| ());
    let stats = digest.messaging_snapshot();
    assert_eq!(
        (
            stats.arrivals,
            stats.model_steps,
            stats.ingestion_steps,
            stats.sends
        ),
        Default::default(),
        "the retired session's counters survived the reset"
    );
}

/// A failed durable append must not leave the in-memory inbox
/// trusting its pre-append load: the store append can fail AFTER the
/// row reached the file (the lease append's post-write flush), and a
/// stale loaded key would hide that row until a restart — the
/// sender's retry would then surface BOTH rows as duplicates with
/// the original invisible in between. The failed append invalidates
/// the loaded key, so the next inbox read reloads the store's truth.
#[test]
fn a_failed_durable_append_reloads_the_inbox_from_the_store() {
    let dir = tempfile::TempDir::new().unwrap();
    let store_path = dir.path().join("session.jsonl");
    // A directory at the store's path: every append fails, and the
    // store's identity (path + session id) stays fixed.
    std::fs::create_dir(&store_path).unwrap();
    let mut broken = crate::session_store::SessionFile::create("/tmp", None, 0);
    let session_id = broken.session_id().to_string();
    broken.set_path(store_path.clone());
    let digest = AgentMessageDigest::new(
        std::sync::Arc::new(std::sync::Mutex::new(SessionCore::test_core(
            Some(broken),
            "/tmp".to_string(),
        ))),
        std::sync::Arc::new(std::sync::Mutex::new(None)),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    digest.configure_pin("digest").unwrap();
    digest
        .route_inbound_message(
            "agentmsg_failed",
            "must not silently digest",
            &sibling_sender(),
            Some("sibling"),
        )
        .expect_err("the directory-path store answered success");
    // The durable truth appears at the same path and under the same
    // session id (the post-write failure's row): a real session file
    // with one unread inbox entry.
    std::fs::remove_dir(&store_path).unwrap();
    let inbox_row = json!({
        "type": "custom",
        "id": "crash-row",
        "timestamp": "2026-01-01T00:00:03.000Z",
        "customType": AGENT_MESSAGE_INBOX_ENTRY_CUSTOM_TYPE,
        "data": {
            "messageId": "agentmsg_failed",
            "content": "must not silently digest",
            "from": { "activeSessionId": "sender", "sessionName": "sender" },
            "fromRelationship": "sibling",
            "target": { "activeSessionId": "target", "sessionId": "target" },
            "receivedAt": "2026-01-01T00:00:03.000Z",
            "kind": "agent_message",
        },
    });
    let header = json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": "2026-01-01T00:00:00.000Z",
        "cwd": "/tmp",
    });
    std::fs::write(&store_path, format!("{header}\n{inbox_row}\n")).unwrap();
    let reopened = crate::session_store::SessionFile::open(&store_path).unwrap();
    {
        let mut core = digest
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        core.store = Some(reopened);
    }
    // The next snapshot must show the durable row: a stale loaded key
    // would answer the pre-append empty records.
    let snapshot = digest.inbox_snapshot();
    assert_eq!(
        snapshot["total"],
        json!(1),
        "the failed append left the inbox stale: {snapshot}"
    );
    assert_eq!(snapshot["unread"], json!(1));
    assert_eq!(
        snapshot["entries"][0]["content"],
        json!("must not silently digest")
    );
}

/// The post-write failure class: the lease append's fsync errors after
/// the bytes reached the file, so the row is durable while the append
/// reports failure. The digest reconciles against the file and
/// ACCEPTS the delivery (the sender never retries a duplicate), while
/// a pre-write failure keeps refusing — no durable row, nothing
/// counted (the TS `appendCustomEntryWithRollback` contract). Unix
/// only: the append failure is forced with a read-only session file.
#[cfg(unix)]
#[test]
fn a_post_write_failure_is_reconciled_against_the_durable_file() {
    let dir = tempfile::TempDir::new().unwrap();
    let store_path = dir.path().join("session.jsonl");
    let mut store = crate::session_store::SessionFile::create("/tmp", None, 0);
    let session_id = store.session_id().to_string();
    store.set_path(store_path.clone());
    store.rewrite().unwrap();
    // The row the append would write reached the file (the post-write
    // class): seeded exactly as the lease append leaves it.
    let header = json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": "2026-01-01T00:00:00.000Z",
        "cwd": "/tmp",
    });
    let row = json!({
        "type": "custom",
        "id": "row-postwrite",
        "timestamp": "2026-01-01T00:00:03.000Z",
        "customType": AGENT_MESSAGE_INBOX_ENTRY_CUSTOM_TYPE,
        "data": {
            "messageId": "agentmsg_postwrite",
            "content": "REPORT 481",
            "from": { "activeSessionId": "sender", "sessionName": "sender" },
            "fromRelationship": "sibling",
            "target": { "activeSessionId": "target", "sessionId": "target" },
            "receivedAt": "2026-01-01T00:00:03.000Z",
            "kind": "agent_message",
        },
    });
    std::fs::write(&store_path, format!("{header}\n{row}\n")).unwrap();
    // Every append now fails (the file is read-only) — but the durable
    // row is present, so the delivery must reconcile and accept.
    let mut permissions = std::fs::metadata(&store_path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o444);
    std::fs::set_permissions(&store_path, permissions).unwrap();
    let digest = AgentMessageDigest::new(
        std::sync::Arc::new(std::sync::Mutex::new(SessionCore::test_core(
            Some(store),
            "/tmp".to_string(),
        ))),
        std::sync::Arc::new(std::sync::Mutex::new(None)),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    digest.configure_pin("digest").unwrap();
    let receipt = digest
        .route_inbound_message(
            "agentmsg_postwrite",
            "REPORT 481",
            &sibling_sender(),
            Some("sibling"),
        )
        .expect("route failed");
    assert!(
        receipt.is_some(),
        "the durable row was not accepted: {receipt:?}"
    );
    let snapshot = digest.inbox_snapshot();
    assert_eq!(snapshot["total"], json!(1), "{snapshot}");
    assert_eq!(
        snapshot["entries"][0]["id"],
        json!("row-postwrite"),
        "the reconciled row keeps its durable id: {snapshot}"
    );
    assert_eq!(snapshot["unread"], json!(1));
    // The accepted row must ALSO live in the store's index (the
    // index-after-append step never ran): a later cache invalidation
    // reloads from the index — without the adoption that reload drops
    // the row the receipt just accepted.
    digest.inbox.lock().unwrap().loaded_key = None; // force the reload
    let snapshot = digest.inbox_snapshot();
    assert_eq!(
        snapshot["total"],
        json!(1),
        "the reloaded inbox dropped the accepted row: {snapshot}"
    );
    assert_eq!(
        snapshot["entries"][0]["id"],
        json!("row-postwrite"),
        "{snapshot}"
    );
    // And a rewrite (which serializes the index) must keep the row in
    // the file: without the adoption the rewrite erases it after the
    // sender already received the digest receipt.
    let mut permissions = std::fs::metadata(&store_path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o644);
    std::fs::set_permissions(&store_path, permissions).unwrap();
    {
        let mut core = digest
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        core.store.as_mut().expect("the store").rewrite().unwrap();
    }
    let content = std::fs::read_to_string(&store_path).unwrap();
    assert!(
        content.contains("row-postwrite"),
        "the rewrite erased the accepted durable row"
    );
}
