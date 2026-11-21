//! The owner lock and the stale-worktree sweep over hermetic fixture
//! repositories (`git_env::run_fixture_git`).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::*;
use crate::git_env::run_fixture_git;
use crate::worktree::{
    CreateRequest,
    LockState,
    Owner,
    RemoveOutcome,
    WorktreeError,
    create,
    remove,
};

/// A pid above Linux's `pid_max` ceiling (2^22): never a live process.
const DEAD_PID: u32 = 4_294_967;

fn fixture_repo(temp: &tempfile::TempDir) -> PathBuf {
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_fixture_git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    run_fixture_git(&repo, &["add", "README.md"]);
    run_fixture_git(&repo, &["commit", "-q", "-m", "seed"]);
    std::fs::canonicalize(repo).unwrap()
}

fn make(repo: &Path, name: &str) -> crate::worktree::Worktree {
    create(&CreateRequest {
        name: Some(name.to_string()),
        from: repo.to_path_buf(),
        base: crate::worktree::BaseRef::Head,
        hooks: None,
    })
    .unwrap()
}

/// Replace the worktree's lock with one whose owner process is gone.
fn orphan(repo: &Path, path: &Path) {
    let path_text = path.to_string_lossy().to_string();
    run_fixture_git(repo, &["worktree", "unlock", &path_text]);
    let dead = Owner {
        session_id: Some("s1".into()),
        pid: DEAD_PID,
        start_id: None,
    };
    run_fixture_git(
        repo,
        &["worktree", "lock", "--reason", &dead.reason(), &path_text],
    );
}

/// Options that treat every worktree as old enough.
fn old_enough() -> SweepOptions {
    SweepOptions {
        max_age: Duration::from_secs(60),
        ..SweepOptions::default()
    }
}

fn later() -> SystemTime {
    SystemTime::now() + Duration::from_secs(3600)
}

#[test]
fn the_owner_reason_round_trips_and_other_text_is_foreign() {
    let owner = Owner {
        session_id: Some("abc123".into()),
        pid: 42,
        start_id: Some("ps:Sat Nov 21 10:00:00 2026".into()),
    };
    assert_eq!(Owner::parse(&owner.reason()), Some(owner));
    let anonymous = Owner {
        session_id: None,
        pid: 7,
        start_id: None,
    };
    assert_eq!(Owner::parse(&anonymous.reason()), Some(anonymous));
    assert_eq!(Owner::parse("claude agent agent-a1234567 (pid 9)"), None);
    assert_eq!(Owner::parse(""), None);
}

#[test]
fn only_generated_child_names_are_agent_names() {
    assert!(is_agent_name("agent-0a1b2c3d"));
    for name in [
        "agent-0A1B2C3D",
        "agent-0a1b2c3",
        "agent-0a1b2c3d9",
        "quiet-river-3fa1",
        "feature+login",
    ] {
        assert!(!is_agent_name(name), "{name}");
    }
}

#[test]
fn a_new_worktree_is_locked_for_this_process() {
    let temp = tempfile::tempdir().unwrap();
    let repo = fixture_repo(&temp);
    let worktree = make(&repo, "feature");

    let LockState::Ours(owner) = owner::lock_state(&repo, &worktree.path).unwrap() else {
        panic!("the new worktree is not locked by prime-agent");
    };
    assert_eq!(owner.pid, std::process::id());
    assert!(owner.is_alive());

    // Removing it releases the lock; git would refuse a locked worktree.
    assert_eq!(
        remove(&worktree, false, None).unwrap(),
        RemoveOutcome::Removed {
            branch_deleted: true
        }
    );
    assert!(!worktree.path.exists());
}

#[test]
fn another_tools_lock_keeps_the_worktree_unless_discarding() {
    let temp = tempfile::tempdir().unwrap();
    let repo = fixture_repo(&temp);
    let worktree = make(&repo, "held");
    let path_text = worktree.path.to_string_lossy().to_string();
    run_fixture_git(&repo, &["worktree", "unlock", &path_text]);
    run_fixture_git(
        &repo,
        &["worktree", "lock", "--reason", "kept by hand", &path_text],
    );

    let refused = remove(&worktree, false, None).unwrap_err();
    assert!(
        matches!(&refused, WorktreeError::Locked { reason, .. } if reason == "kept by hand"),
        "{refused:?}"
    );
    assert!(worktree.path.is_dir());

    assert!(matches!(
        remove(&worktree, true, None).unwrap(),
        RemoveOutcome::Removed { .. }
    ));
    assert!(!worktree.path.exists());
}

#[test]
fn the_sweep_removes_only_an_idle_clean_agent_worktree_whose_owner_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    let repo = fixture_repo(&temp);
    let stale = make(&repo, "agent-0000aaaa");
    orphan(&repo, &stale.path);
    let named = make(&repo, "my-feature");
    orphan(&repo, &named.path);

    let report = sweep(&repo, &old_enough(), later());

    assert_eq!(
        report,
        vec![SweepEntry {
            path: repo.join(".prime/worktrees/agent-0000aaaa"),
            verdict: SweepVerdict::Removed {
                branch_deleted: true
            },
        }]
    );
    assert!(!stale.path.exists());
    // A worktree a person named is never looked at.
    assert!(named.path.is_dir());
}

#[test]
fn the_sweep_keeps_recent_live_owned_and_unsaved_agent_worktrees() {
    let temp = tempfile::tempdir().unwrap();
    let repo = fixture_repo(&temp);
    // Locked by this (live) process.
    let owned = make(&repo, "agent-0000bbbb");
    // Orphaned, but with an uncommitted file.
    let unsaved = make(&repo, "agent-0000cccc");
    orphan(&repo, &unsaved.path);
    std::fs::write(unsaved.path.join("notes.txt"), "work\n").unwrap();
    // Orphaned and clean, but the caller's own worktree.
    let current = make(&repo, "agent-0000dddd");
    orphan(&repo, &current.path);

    let options = SweepOptions {
        current: Some(current.path.join("README.md")),
        ..old_enough()
    };
    let report = sweep(&repo, &options, later());
    let verdicts: Vec<_> = report.iter().map(|entry| entry.verdict.clone()).collect();
    assert_eq!(verdicts.len(), 3);
    assert!(
        matches!(&verdicts[0], SweepVerdict::Kept(KeepReason::OwnerAlive(alive)) if alive.pid == std::process::id())
    );
    assert_eq!(
        verdicts[1],
        SweepVerdict::Kept(KeepReason::HasWork(crate::worktree::WorktreeChanges {
            changed_files: 1,
            commits_ahead: 0,
        }))
    );
    assert_eq!(verdicts[2], SweepVerdict::Kept(KeepReason::Current));

    // Within the cutoff, every one is kept as recent.
    let fresh = sweep(&repo, &SweepOptions::default(), SystemTime::now());
    assert!(
        fresh
            .iter()
            .all(|entry| entry.verdict == SweepVerdict::Kept(KeepReason::Recent))
    );
    assert!(owned.path.is_dir() && unsaved.path.is_dir() && current.path.is_dir());
}

#[test]
fn a_dry_run_reports_without_removing() {
    let temp = tempfile::tempdir().unwrap();
    let repo = fixture_repo(&temp);
    let stale = make(&repo, "agent-0000eeee");
    orphan(&repo, &stale.path);

    let options = SweepOptions {
        dry_run: true,
        ..old_enough()
    };
    let report = sweep(&repo, &options, later());
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].verdict, SweepVerdict::WouldRemove);
    assert!(stale.path.is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn the_sweep_keeps_an_agent_worktree_a_process_works_in() {
    let temp = tempfile::tempdir().unwrap();
    let repo = fixture_repo(&temp);
    let busy = make(&repo, "agent-0000ffff");
    orphan(&repo, &busy.path);
    let mut worker = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&busy.path)
        .spawn()
        .unwrap();
    // The child's cwd is set before exec; wait until /proc shows it.
    let pid = worker.id();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while owner::processes_inside(&busy.path).is_some_and(|pids| !pids.contains(&pid)) {
        assert!(
            std::time::Instant::now() < deadline,
            "the child never showed in /proc"
        );
        std::thread::yield_now();
    }

    let report = sweep(&repo, &old_enough(), later());
    let _ = worker.kill();
    let _ = worker.wait();

    assert!(
        matches!(&report[0].verdict, SweepVerdict::Kept(KeepReason::InUse(pids)) if pids.contains(&pid)),
        "{report:?}"
    );
    assert!(busy.path.is_dir());
}
