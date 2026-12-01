//! The fix flow end to end with a scripted fixer (no model): a seeded
//! issue, a fixture prime-agent checkout, a fixer that commits a failing
//! test and then the fix, the verifier's red-then-green run and gates, and
//! the accept that fast-forwards the base. The verifier's cargo runs build
//! the fixture in this target directory's tmp.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use pa_learning::issues::{
    FixOptions,
    FixerHost,
    FixerOutcome,
    FixerRun,
    GitAncestry,
    IssueStatus,
    accept_issue,
    consolidate,
    find_issue,
    fix_issue,
    issue_id,
};
use pa_ledger::{BuildId, EpisodeStore, SeenKey, SessionRecord};

const KEY: &str = "kernel:raised:KeyError@rlm/bash.py";

const BUGGY: &str = "pub fn add(a: u32, b: u32) -> u32 {\n    a.wrapping_sub(b)\n}\n";
const TEST: &str = "\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn add_adds() {\n        assert_eq!(super::add(2, 3), 5);\n    }\n}\n";
const FIXED: &str = "pub fn add(a: u32, b: u32) -> u32 {\n    a + b\n}\n";

fn git(dir: &Path, args: &[&str]) -> String {
    // The fixture repository's own identity: these commits never reach a
    // real repository.
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, text).expect("write");
}

/// A workspace that passes for a prime-agent checkout: `crates/pa-core` and
/// the crate the fixer fixes.
fn fixture(root: &Path) -> PathBuf {
    let repo = root.join("prime-agent");
    write(
        &repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/pa-core\", \"crates/demo\"]\nresolver = \"3\"\n",
    );
    for (name, source) in [("pa-core", "pub fn core() {}\n"), ("demo", BUGGY)] {
        write(
            &repo.join("crates").join(name).join("Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        );
        write(&repo.join("crates").join(name).join("src/lib.rs"), source);
    }
    write(&repo.join(".gitignore"), "target/\n");
    git(&repo, &["init", "--quiet", "-b", "main"]);
    let status = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(&repo)
        .status()
        .expect("cargo runs");
    assert!(status.success());
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "fixture"]);
    repo
}

fn seed_issue(agent_dir: &Path) -> String {
    let store = EpisodeStore::new("/home/u/project", agent_dir);
    for session in ["s1", "s2"] {
        store.record_session(&SessionRecord {
            session: session.to_string(),
            build: BuildId {
                version: "0.10.3".to_string(),
                commit: Some("0123abcd".to_string()),
            },
            started_at: "2026-12-01T00:00:00.000Z".to_string(),
            updated_at: "2026-12-01T00:10:00.000Z".to_string(),
            kinds: vec!["kernel:cell".to_string()],
            keys: BTreeMap::from([(
                KEY.to_string(),
                SeenKey {
                    runs: 1,
                    kind: "kernel:cell".to_string(),
                    excerpt: "KeyError: 'exitCode'".to_string(),
                },
            )]),
        });
    }
    let report = consolidate(
        agent_dir,
        "2026-12-01T01:00:00.000Z",
        &GitAncestry::default(),
    )
    .expect("pass");
    let id = issue_id(KEY);
    assert_eq!(report.opened, [id.as_str()]);
    id
}

/// The scripted fixer: a worktree from `git worktree add`, and commits
/// chosen by the test.
struct Scripted {
    commits: Vec<(&'static str, &'static str)>,
    prompt: Mutex<Option<String>>,
}

impl FixerHost for Scripted {
    fn create_worktree(
        &self,
        repo: &Path,
        branch: &str,
        base: &str,
        path: &Path,
    ) -> Result<(), String> {
        git(
            repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                branch,
                &path.to_string_lossy(),
                base,
            ],
        );
        Ok(())
    }

    fn run_fixer(&self, run: &FixerRun) -> Result<FixerOutcome, String> {
        *self.prompt.lock().expect("lock") = Some(run.prompt.clone());
        for (message, source) in &self.commits {
            write(&run.worktree.join("crates/demo/src/lib.rs"), source);
            git(&run.worktree, &["add", "crates/demo/src/lib.rs"]);
            git(&run.worktree, &["commit", "--quiet", "-m", message]);
        }
        Ok(FixerOutcome {
            exit: 0,
            text: "cause, test, fix, gates".to_string(),
            output_file: None,
        })
    }
}

struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn root(name: &str) -> Root {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("fix-flow-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");
    Root(root)
}

fn options(root: &Path) -> FixOptions {
    FixOptions {
        worktree: Some(root.join("prime-agent.fix")),
        // One target directory for every fixture build in this test run.
        target_dir: Some(PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fix-flow-target")),
        ..FixOptions::default()
    }
}

fn now() -> String {
    "2026-12-01T02:00:00.000Z".to_string()
}

#[test]
fn a_test_first_fix_is_verified_then_accepted_as_a_fast_forward() {
    let root = root("accept");
    let agent_dir = root.0.join("agent");
    let repo = fixture(&root.0);
    let id = seed_issue(&agent_dir);
    let fixer = Scripted {
        commits: vec![
            (
                "test: reproduce the key",
                Box::leak(format!("{BUGGY}{TEST}").into_boxed_str()),
            ),
            (
                "fix: add adds",
                Box::leak(format!("{FIXED}{TEST}").into_boxed_str()),
            ),
        ],
        prompt: Mutex::new(None),
    };
    let issue =
        fix_issue(&agent_dir, &repo, &id, &options(&root.0), &fixer, &now).expect("fix runs");
    assert_eq!(issue.status, IssueStatus::Review);
    let attempt = issue.latest_attempt().expect("attempt");
    assert_eq!(attempt.branch, format!("fix-{id}"));
    assert_eq!(attempt.base, "main");
    let verification = attempt.verification.as_ref().expect("verified");
    assert_eq!(verification.commits.len(), 2, "{verification:#?}");
    assert_eq!(verification.packages, ["demo"]);
    assert!(
        verification.problems.is_empty(),
        "{:?}",
        verification.problems
    );
    let test = &verification.red_green[0];
    assert_eq!(test.test, "add_adds");
    assert!(test.red_failed && test.red_kind == "assertion", "{test:#?}");
    assert!(test.green_passed, "{test:#?}");
    let gates: Vec<(&str, bool)> = verification
        .gates
        .iter()
        .map(|gate| (gate.name.as_str(), gate.passed))
        .collect();
    assert_eq!(
        gates,
        [("fmt", true), ("clippy", true), ("test", true)],
        "{verification:#?}"
    );
    assert!(verification.passed());
    let prompt = fixer.prompt.lock().expect("lock").clone().expect("prompt");
    assert!(prompt.contains(KEY) && prompt.contains("KeyError: 'exitCode'"));
    // The teammate the session runs as was written for it.
    assert!(agent_dir.join("agents/prime-agent-fixer.md").is_file());

    let accepted = accept_issue(&agent_dir, &id, &now()).expect("accept");
    assert_eq!(git(&repo, &["rev-parse", "main"]), accepted.commit);
    assert_eq!(accepted.checkout.as_deref(), Some(repo.as_path()));
    assert!(accepted.install.starts_with("cargo install --path "));
    let issue = find_issue(&agent_dir, &id).expect("issue");
    assert_eq!(issue.status, IssueStatus::Merged);
    assert_eq!(issue.merged.expect("merged").commit, accepted.commit);
}

#[test]
fn a_fix_without_a_red_test_or_that_drops_an_assertion_is_not_accepted() {
    let root = root("refuse");
    let agent_dir = root.0.join("agent");
    let repo = fixture(&root.0);
    // The base already has the test; the "fix" deletes its assertion in one
    // commit.
    write(
        &repo.join("crates/demo/src/lib.rs"),
        &format!("{BUGGY}{TEST}"),
    );
    git(&repo, &["commit", "--quiet", "-am", "a test"]);
    let id = seed_issue(&agent_dir);
    let weakened = "pub fn add(a: u32, b: u32) -> u32 {\n    a.wrapping_sub(b)\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn add_adds() {}\n}\n";
    let fixer = Scripted {
        commits: vec![("fix: make the test pass", weakened)],
        prompt: Mutex::new(None),
    };
    let issue =
        fix_issue(&agent_dir, &repo, &id, &options(&root.0), &fixer, &now).expect("fix runs");
    assert_eq!(issue.status, IssueStatus::Review);
    let verification = issue
        .latest_attempt()
        .and_then(|attempt| attempt.verification.clone())
        .expect("verified");
    assert!(!verification.passed());
    let problems = verification.problems.join("\n");
    assert!(problems.contains("removes an assertion"), "{problems}");
    assert!(problems.contains("one commit"), "{problems}");
    let refused = accept_issue(&agent_dir, &id, &now()).expect_err("refused");
    assert!(refused.contains("did not pass its checks"), "{refused}");
    assert_ne!(
        git(&repo, &["rev-parse", "main"]),
        git(&repo, &["rev-parse", &format!("fix-{id}")])
    );
}

#[test]
fn a_base_checked_out_nowhere_moves_by_its_ref() {
    let root = root("ref");
    let agent_dir = root.0.join("agent");
    let repo = fixture(&root.0);
    git(&repo, &["branch", "release", "main"]);
    let id = seed_issue(&agent_dir);
    let fixer = Scripted {
        commits: vec![
            (
                "test: reproduce the key",
                Box::leak(format!("{BUGGY}{TEST}").into_boxed_str()),
            ),
            (
                "fix: add adds",
                Box::leak(format!("{FIXED}{TEST}").into_boxed_str()),
            ),
        ],
        prompt: Mutex::new(None),
    };
    let options = FixOptions {
        base: Some("release".to_string()),
        ..options(&root.0)
    };
    fix_issue(&agent_dir, &repo, &id, &options, &fixer, &now).expect("fix runs");
    let accepted = accept_issue(&agent_dir, &id, &now()).expect("accept");
    assert_eq!(git(&repo, &["rev-parse", "release"]), accepted.commit);
    assert_ne!(git(&repo, &["rev-parse", "main"]), accepted.commit);
    assert_eq!(accepted.checkout, None);
    assert!(
        accepted.install.contains("checked out nowhere"),
        "{}",
        accepted.install
    );
}

#[test]
fn accept_refuses_when_the_base_moved() {
    let root = root("moved");
    let agent_dir = root.0.join("agent");
    let repo = fixture(&root.0);
    let id = seed_issue(&agent_dir);
    let fixer = Scripted {
        commits: vec![
            (
                "test: reproduce the key",
                Box::leak(format!("{BUGGY}{TEST}").into_boxed_str()),
            ),
            (
                "fix: add adds",
                Box::leak(format!("{FIXED}{TEST}").into_boxed_str()),
            ),
        ],
        prompt: Mutex::new(None),
    };
    fix_issue(&agent_dir, &repo, &id, &options(&root.0), &fixer, &now).expect("fix runs");
    write(&repo.join("README.md"), "moved on\n");
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "--quiet", "-m", "base moved"]);
    let refused = accept_issue(&agent_dir, &id, &now()).expect_err("refused");
    assert!(refused.contains("not a fast-forward"), "{refused}");
    assert_eq!(
        find_issue(&agent_dir, &id).expect("issue").status,
        IssueStatus::Review
    );
}
