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
