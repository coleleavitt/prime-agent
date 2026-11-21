//! The sweeping Stop over the fake supervisor: what it does to a running
//! child, what it leaves on the child's display file, and the notice it
//! hands the parent.
use pa_core::session_engine::rlm_stop::StopMarker;

use super::*;

/// Seed the display file the supervisor writes at spawn, so the sweep's
/// marker has a file to land in.
fn seed_display(handle: &RlmSpawnHandle) {
    std::fs::write(
        Path::new(&handle.session_dir).join("rlm-subagent.json"),
        json!({
            "type": "rlm_subagent",
            "childId": handle.rlm_child_id,
            "sessionDir": handle.session_dir,
            "status": "running",
        })
        .to_string(),
    )
    .unwrap();
}

/// The notice's details without the live readings (the run's wall time,
/// the tool count a watcher poll may or may not have seen yet).
fn notice_details(notice: &pa_types::session::CustomMessage) -> Value {
    let mut details = notice.details.clone().expect("the notice carries details");
    let object = details.as_object_mut().expect("details are an object");
    object.remove("durationMs");
    object.remove("toolUses");
    details
}

async fn sweep_one_running_child(leave_resumable: bool) {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    // The child's idle wait outlasts the test: the run stays live.
    let (sessions, mut kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 600_000, FakeKill::Success, FakeChild::Healthy)
            .await;
    let handle = spawn_child(&sessions).await;
    std::fs::create_dir_all(&handle.session_dir).unwrap();
    seed_display(&handle);

    let sweep = sessions.sweep_for_stop(leave_resumable).await;

    assert_eq!((sweep.swept, sweep.resumable), (1, leave_resumable));
    let [notice] = sweep.notices.as_slice() else {
        panic!("one notice per swept child: {:?}", sweep.notices);
    };
    assert_eq!(notice.custom_type, "rlm_child_terminal_notice");
    assert_eq!(
        notice_details(notice),
        json!({
            "kind": "stopped",
            "childId": handle.rlm_child_id,
            "sessionName": "f20-worker",
            "resumable": leave_resumable,
            "taskType": "local_agent",
            "status": "stopped",
            "summary": "Agent \"f20-worker\" was stopped by the user",
        })
    );
    // The child's worker got the abort.
    let abort = tokio::time::timeout(std::time::Duration::from_secs(10), kill_rx.recv())
        .await
        .expect("the sweep aborts the child")
        .expect("the kill channel stays open");
    assert_eq!(abort["type"], "abort");
    assert_eq!(abort["activeSessionId"], "child-live");
    // With the switch on the child refuses other agents until resumed.
    assert_eq!(
        abort.get("stoppedByUser"),
        leave_resumable.then_some(&Value::Bool(true))
    );
    // The roster reads the run as ended by the Stop.
    let snapshots = sessions.child_snapshots().await;
    assert_eq!(snapshots[0]["status"], "cancelled");
    assert_eq!(snapshots[0]["error"], "Stopped by user");
    // The marker is durable: a restarted parent relists it.
    assert_eq!(
        crate::rlm_ledger::read_rlm_subagent_display(Path::new(&handle.session_dir))
            .expect("the display file stays readable")
            .stop,
        StopMarker {
            stopped_by_user: true,
            swept_by_stop: leave_resumable,
            user_stop_count: 1,
        }
    );
    // The stop notice is the parent's, handed back: no `steer` reached the
    // parent (that would lift its abort and start a turn).
    assert!(follow_up_rx.try_recv().is_err());
    // Nothing is left running for a second Stop.
    assert_eq!(sessions.sweep_for_stop(leave_resumable).await.swept, 0);
}

#[tokio::test]
async fn a_sweeping_stop_leaves_a_running_child_resumable_with_the_switch_on() {
    sweep_one_running_child(/*leave_resumable*/ true).await;
}

#[tokio::test]
async fn a_sweeping_stop_with_the_switch_off_ends_the_child_for_good() {
    sweep_one_running_child(/*leave_resumable*/ false).await;
}

/// An explicit cancel of a swept child makes the stop final (Claude Code's
/// `closed` set): the cancel is answered, and the marker loses its sweep.
#[tokio::test]
async fn cancelling_a_swept_child_makes_the_stop_final() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 600_000, FakeKill::Success, FakeChild::Healthy)
            .await;
    let handle = spawn_child(&sessions).await;
    std::fs::create_dir_all(&handle.session_dir).unwrap();
    seed_display(&handle);
    assert_eq!(
        sessions
            .sweep_for_stop(/*leave_resumable*/ true)
            .await
            .swept,
        1
    );

    assert!(sessions.cancel_child_run(&handle.rlm_child_id).await);

    assert_eq!(
        crate::rlm_ledger::read_rlm_subagent_display(Path::new(&handle.session_dir))
            .expect("the display file stays readable")
            .stop,
        StopMarker {
            stopped_by_user: true,
            swept_by_stop: false,
            user_stop_count: 1,
        }
    );
}
