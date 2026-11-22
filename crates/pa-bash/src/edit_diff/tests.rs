use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use super::private_dir::{Failure, Repository};
use super::{Repositories, SnapshotError};
use crate::test_support::{git, run_git};

/// A committed fixture repository (hermetic git: no user or system config,
/// fixed identity, `TZ=UTC`) with its own home and snapshot root.
pub(super) struct Fixture {
    pub(super) temp: tempfile::TempDir,
    pub(super) home: PathBuf,
    pub(super) repo: PathBuf,
    pub(super) base: PathBuf,
}

impl Fixture {
    pub(super) fn new(files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let repo = temp.path().join("repo");
        let base = temp.path().join("snapshots");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&repo).expect("repo");
        run_git(&repo, &home, &["init", "-q", "-b", "main"]);
        run_git(&repo, &home, &["config", "core.excludesFile", "/dev/null"]);
        for (path, text) in files {
            let path = repo.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            std::fs::write(path, text).expect("write");
        }
        run_git(&repo, &home, &["add", "-A"]);
        run_git(
            &repo,
            &home,
            &["commit", "-q", "--allow-empty", "-m", "seed"],
        );
        Self {
            temp,
            home,
            repo,
            base,
        }
    }

    pub(super) fn repository(&self) -> Repository {
        Repository::discover(&self.repo).expect("a repository")
    }

    /// The tree git itself writes for the work tree as it is (every file
    /// staged into a scratch index).
    fn work_tree_tree(&self) -> String {
        let index = self.temp.path().join("scratch-index");
        let _ = std::fs::remove_file(&index);
        let status = git(&self.repo, &self.home)
            .env("GIT_INDEX_FILE", &index)
            .args(["add", "-A"])
            .status()
            .expect("git add");
        assert!(status.success());
        let out = git(&self.repo, &self.home)
            .env("GIT_INDEX_FILE", &index)
            .arg("write-tree")
            .output()
            .expect("write-tree");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}

fn private_dirs(base: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(base)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default()
}

#[test]
fn a_snapshot_is_the_tree_of_the_work_tree_as_it_is() {
    let fixture = Fixture::new(&[("a.txt", "one\n"), ("src/b.rs", "fn b() {}\n")]);
    let repos = Repositories::default();
    let repository = fixture.repository();
    let first = repos
        .snapshot(&fixture.base, &repository)
        .expect("snapshot");
    assert_eq!(first.tree, fixture.work_tree_tree());
    std::fs::write(fixture.repo.join("a.txt"), "two\n").expect("edit");
    std::fs::write(fixture.repo.join("new.txt"), "new\n").expect("create");
    std::fs::remove_file(fixture.repo.join("src/b.rs")).expect("delete");
    let second = repos
        .snapshot(&fixture.base, &repository)
        .expect("snapshot");
    assert_ne!(second.tree, first.tree);
    assert_eq!(second.tree, fixture.work_tree_tree());
}

#[test]
fn a_repository_filter_never_runs_during_a_snapshot() {
    let fixture = Fixture::new(&[
        (".gitattributes", "* filter=evil diff=evil\n"),
        ("data.txt", "plain\n"),
    ]);
    // Configured only now, so the fixture's own commit ran no filter: every
    // program the repository names writes a marker if it ever runs.
    let marker = fixture.temp.path().join("ran");
    let touch = format!("touch {}; cat", marker.display());
    for (key, value) in [
        ("filter.evil.clean", touch.as_str()),
        ("filter.evil.smudge", touch.as_str()),
        ("filter.evil.process", touch.as_str()),
        ("filter.evil.required", "true"),
        ("diff.evil.textconv", touch.as_str()),
        ("core.fsmonitor", touch.as_str()),
        ("core.hooksPath", "hooks"),
    ] {
        run_git(&fixture.repo, &fixture.home, &["config", key, value]);
    }
    std::fs::create_dir_all(fixture.repo.join("hooks")).expect("hooks");
    for hook in [
        "post-index-change",
        "reference-transaction",
        "post-checkout",
    ] {
        let path = fixture.repo.join("hooks").join(hook);
        std::fs::write(&path, format!("#!/bin/sh\n{touch}\n")).expect("hook");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let repos = Repositories::default();
    let repository = fixture.repository();
    repos.snapshot(&fixture.base, &repository).expect("before");
    std::fs::write(fixture.repo.join("data.txt"), "changed\n").expect("edit");
    std::fs::write(fixture.repo.join("other.txt"), "new\n").expect("create");
    let after = repos.snapshot(&fixture.base, &repository).expect("after");
    assert!(!marker.exists(), "a repository-configured program ran");
    // The snapshot holds the bytes on disk, unfiltered.
    let dir = private_dirs(&fixture.base).pop().expect("private dir");
    let out = git(&fixture.repo, &fixture.home)
        .env("GIT_DIR", &dir)
        .args(["cat-file", "-p", &format!("{}:data.txt", after.tree)])
        .output()
        .expect("cat-file");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "changed\n");
    assert!(!marker.exists(), "a repository-configured program ran");
}

#[test]
fn a_tampered_private_directory_gives_up_the_snapshot() {
    let fixture = Fixture::new(&[("a.txt", "one\n")]);
    let repos = Repositories::default();
    let repository = fixture.repository();
    let planted = fixture.temp.path().join("planted-objects");
    let tamper = || {
        let dir = private_dirs(&fixture.base).pop().expect("private dir");
        std::fs::write(
            dir.join("objects/info/alternates"),
            format!("{}\n", planted.display()),
        )
        .expect("tamper");
    };
    repos.snapshot(&fixture.base, &repository).expect("first");
    tamper();
    assert!(matches!(
        repos.snapshot(&fixture.base, &repository),
        Err(SnapshotError::Failed(Failure::Tampered(_)))
    ));
    // The failed directory was removed; a fresh one serves the next one.
    assert!(private_dirs(&fixture.base).is_empty());
    repos
        .snapshot(&fixture.base, &repository)
        .expect("recreated");
    tamper();
    assert!(matches!(
        repos.snapshot(&fixture.base, &repository),
        Err(SnapshotError::Failed(Failure::Tampered(_)))
    ));
    assert_eq!(
        repos.snapshot(&fixture.base, &repository),
        Err(SnapshotError::GivenUp)
    );
    assert!(!planted.exists());
}

mod commands {
    use serde_json::{Value, json};

    use super::Fixture;
    use crate::edit_diff::{ChangeStatus, EditDiff, FileChange, PriorContent, PriorFile};
    use crate::runner::JobTable;
    use crate::service::handle;

    fn run(table: &JobTable, fixture: &Fixture, command: &str, wait_ms: u64) -> Value {
        handle(table, &request(fixture, command, wait_ms))
    }

    fn request(fixture: &Fixture, command: &str, wait_ms: u64) -> Value {
        json!({
                "type": "bash.run",
                "command": command,
                "script": command,
                "cwd": fixture.repo,
                "env": {
                    "PATH": "/usr/bin:/bin",
                    "HOME": fixture.home,
                    "GIT_CONFIG_GLOBAL": "/dev/null",
                    "GIT_CONFIG_NOSYSTEM": "1",
                    "TZ": "UTC",
                },
                "kernelPid": std::process::id(),
                "allow": [],
                "waitMs": wait_ms,
                "editDiff": true,
                "editDiffDir": fixture.base,
        })
    }

    /// Run `command` to its reap; the reply that said `done`.
    fn run_to_end(table: &JobTable, fixture: &Fixture, command: &str) -> Value {
        let reply = run(table, fixture, command, 10_000);
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["done"], true, "{reply}");
        reply
    }

    fn diff_of(table: &JobTable, reply: &Value) -> EditDiff {
        let id = reply["job"]["id"].as_str().expect("job id");
        table.take_edit_diff(id).expect("a diff")
    }

    #[test]
    fn a_command_that_edits_a_tracked_file_reports_its_before_and_after() {
        let fixture = Fixture::new(&[("notes.txt", "one\ntwo\n"), ("other.txt", "same\n")]);
        let table = JobTable::new();
        let reply = run_to_end(&table, &fixture, "printf 'one\\nTWO\\n' > notes.txt");
        let path = fixture.repo.join("notes.txt");
        assert_eq!(reply["editDiff"]["changedFiles"], json!([path]), "{reply}");
        assert_eq!(
            diff_of(&table, &reply),
            EditDiff {
                repo_root: fixture.repo.clone(),
                files: vec![FileChange {
                    path: path.clone(),
                    status: ChangeStatus::Modified,
                    before: "one\ntwo\n".into(),
                    after: "one\nTWO\n".into(),
                }],
                more_files: 0,
                changed_files: vec![path],
                unavailable: false,
                shared: false,
                priors: Vec::new(),
            }
        );
        // Taken once.
        let id = reply["job"]["id"].as_str().expect("job id");
        assert_eq!(table.take_edit_diff(id), None);
    }

    #[test]
    fn a_created_and_a_deleted_file_are_reported_with_their_status() {
        let fixture = Fixture::new(&[("old.txt", "gone\n")]);
        let table = JobTable::new();
        let reply = run_to_end(
            &table,
            &fixture,
            "rm old.txt && printf 'fresh\\n' > new.txt",
        );
        let diff = diff_of(&table, &reply);
        let mut files = diff.files.clone();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            files,
            vec![
                FileChange {
                    path: fixture.repo.join("new.txt"),
                    status: ChangeStatus::Created,
                    before: String::new(),
                    after: "fresh\n".into(),
                },
                FileChange {
                    path: fixture.repo.join("old.txt"),
                    status: ChangeStatus::Deleted,
                    before: "gone\n".into(),
                    after: String::new(),
                },
            ]
        );
        assert_eq!(diff.more_files, 0);
    }

    #[test]
    fn an_ignored_file_written_by_a_command_is_not_reported() {
        let fixture = Fixture::new(&[(".gitignore", "target/\n*.log\n")]);
        let table = JobTable::new();
        let reply = run_to_end(
            &table,
            &fixture,
            "mkdir -p target && echo built > target/out && echo log > run.log",
        );
        assert_eq!(reply["editDiff"]["changedFiles"], json!([]), "{reply}");
        let diff = diff_of(&table, &reply);
        assert!(
            diff.files.is_empty() && diff.changed_files.is_empty(),
            "{diff:?}"
        );
    }

    #[test]
    fn a_git_checkout_command_is_skipped() {
        let fixture = Fixture::new(&[("a.txt", "a\n")]);
        let table = JobTable::new();
        let reply = run_to_end(&table, &fixture, "git checkout -q -b topic");
        assert_eq!(
            reply["editDiff"],
            json!({"skipped": true, "skipReason": "git_operation"})
        );
        let id = reply["job"]["id"].as_str().expect("job id");
        assert_eq!(table.take_edit_diff(id), None);
        // Not every git command: a read-only one is diffed (and changes nothing).
        let reply = run_to_end(&table, &fixture, "git status --short");
        assert!(reply["editDiff"].get("skipped").is_none(), "{reply}");
    }

    #[test]
    fn a_command_answered_through_follow_still_gets_its_diff() {
        let fixture = Fixture::new(&[("a.txt", "a\n")]);
        let table = JobTable::new();
        // No follow window: the run answers before the command ends.
        let reply = run(&table, &fixture, "sleep 0.3; echo b > a.txt", 0);
        assert_eq!(reply["done"], false, "{reply}");
        assert!(reply.get("editDiff").is_none(), "{reply}");
        let id = reply["job"]["id"].clone();
        let mut cursor = reply["cursor"].clone();
        let summary = loop {
            let reply = handle(
                &table,
                &json!({"type": "bash.follow", "id": id, "cursor": cursor, "waitMs": 10_000}),
            );
            cursor = reply["cursor"].clone();
            if reply["done"] == true {
                break reply["editDiff"].clone();
            }
        };
        assert_eq!(summary["changedFiles"], json!([fixture.repo.join("a.txt")]));
        let diff = table
            .take_edit_diff(id.as_str().expect("id"))
            .expect("a diff");
        assert_eq!(diff.files[0].after, "b\n");
    }

    #[test]
    fn a_tampered_private_directory_makes_the_next_diff_unavailable() {
        let fixture = Fixture::new(&[("a.txt", "a\n")]);
        let table = JobTable::new();
        run_to_end(&table, &fixture, "true");
        let dir = super::private_dirs(&fixture.base)
            .pop()
            .expect("private dir");
        let planted = fixture.temp.path().join("planted");
        std::fs::write(
            dir.join("objects/info/alternates"),
            format!("{}\n", planted.display()),
        )
        .expect("tamper");
        let reply = run_to_end(&table, &fixture, "echo b > a.txt");
        assert_eq!(reply["editDiff"]["unavailable"], true, "{reply}");
        assert_eq!(
            diff_of(&table, &reply),
            EditDiff::unavailable(fixture.repo.clone(), false)
        );
        assert!(!planted.exists());
    }

    #[test]
    fn a_command_without_the_request_field_gets_no_diff() {
        let fixture = Fixture::new(&[("a.txt", "a\n")]);
        let table = JobTable::new();
        let reply = handle(
            &table,
            &json!({
                "type": "bash.run",
                "command": "echo b > a.txt",
                "cwd": fixture.repo,
                "env": {"PATH": "/usr/bin:/bin"},
                "allow": [],
                "waitMs": 10_000,
                "editDiffDir": fixture.base,
            }),
        );
        assert_eq!(reply["done"], true, "{reply}");
        assert!(reply.get("editDiff").is_none(), "{reply}");
        assert!(!fixture.base.exists());
    }

    /// With `editDiffPriors` every changed path carries its content before
    /// the command, past the display's caps: binary and end-of-line-only
    /// changes too, a created file as absent.
    #[test]
    fn priors_carry_every_changed_files_content_before_the_command() {
        let fixture = Fixture::new(&[
            ("a.txt", "a\n"),
            ("crlf.txt", "x\n"),
            ("gone.txt", "gone\n"),
        ]);
        std::fs::write(fixture.repo.join("blob.bin"), b"\0\x01").expect("binary");
        let table = JobTable::new();
        let mut request = request(
            &fixture,
            "printf 'b\\n' > a.txt && printf 'x\\r\\n' > crlf.txt && rm gone.txt \
             && printf '\\002' > blob.bin && printf 'new\\n' > new.txt",
            10_000,
        );
        request["editDiffPriors"] = json!(true);
        let reply = handle(&table, &request);
        assert_eq!(reply["done"], true, "{reply}");
        let mut priors = diff_of(&table, &reply).priors;
        priors.sort_by(|a, b| a.path.cmp(&b.path));
        let prior = |name: &str, before: PriorContent| PriorFile {
            path: fixture.repo.join(name),
            before,
        };
        assert_eq!(
            priors,
            vec![
                prior("a.txt", PriorContent::Bytes(b"a\n".to_vec())),
                prior("blob.bin", PriorContent::Bytes(b"\0\x01".to_vec())),
                prior("crlf.txt", PriorContent::Bytes(b"x\n".to_vec())),
                prior("gone.txt", PriorContent::Bytes(b"gone\n".to_vec())),
                prior("new.txt", PriorContent::Absent),
            ]
        );
        // Without the field, no priors are read.
        let reply = run_to_end(&table, &fixture, "printf 'c\\n' > a.txt");
        assert_eq!(diff_of(&table, &reply).priors, Vec::new());
    }

    /// A file the command made too large to hash keeps the prior content
    /// the snapshot before holds: its bytes when it was small, absent when
    /// the command created it.
    #[test]
    fn an_oversized_file_keeps_its_prior_from_the_snapshot_before() {
        let fixture = Fixture::new(&[("grows.txt", "small\n")]);
        let table = JobTable::new();
        let mut request = request(
            &fixture,
            "head -c 22000000 /dev/zero > grows.txt && head -c 22000000 /dev/zero > big.bin",
            10_000,
        );
        request["editDiffPriors"] = json!(true);
        let reply = handle(&table, &request);
        assert_eq!(reply["done"], true, "{reply}");
        let mut priors = diff_of(&table, &reply).priors;
        priors.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            priors,
            vec![
                PriorFile {
                    path: fixture.repo.join("big.bin"),
                    before: PriorContent::Absent,
                },
                PriorFile {
                    path: fixture.repo.join("grows.txt"),
                    before: PriorContent::Bytes(b"small\n".to_vec()),
                },
            ]
        );
    }

    /// Six changed files of nearly 1 MB each: their before and after
    /// blobs together pass one git answer's output cap, so they are read
    /// in batches and the diff still shows the first five.
    #[test]
    fn changed_files_whose_blobs_pass_one_git_answer_are_still_shown() {
        // Distinct contents: git stores identical files as one blob.
        let names = ["f1.txt", "f2.txt", "f3.txt", "f4.txt", "f5.txt", "f6.txt"];
        let contents: Vec<String> = names
            .iter()
            .map(|name| format!("{name}{}\n", "x".repeat(93)).repeat(10_000))
            .collect();
        let files: Vec<(&str, &str)> = names
            .iter()
            .zip(&contents)
            .map(|(name, text)| (*name, text.as_str()))
            .collect();
        let fixture = Fixture::new(&files);
        let table = JobTable::new();
        let reply = run_to_end(
            &table,
            &fixture,
            "for f in f1 f2 f3 f4 f5 f6; do printf 'y\\n' >> $f.txt; done",
        );
        assert!(reply["editDiff"].get("unavailable").is_none(), "{reply}");
        let diff = diff_of(&table, &reply);
        assert!(!diff.unavailable, "{diff:?}");
        assert_eq!(diff.files.len(), 5);
        assert_eq!(diff.more_files, 1);
        assert!(diff.files.iter().all(|file| file.after.ends_with("y\n")));
    }
}
