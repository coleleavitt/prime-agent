//! The issue list's bookkeeping: classification, the consolidation pass,
//! deduplication, the outer loop, and review records.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pa_ledger::{BuildId, Episode, EpisodeStore, FixHunk, SeenKey, SessionRecord};

use super::*;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pa-issues-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build(commit: &str) -> BuildId {
    BuildId {
        version: "0.10.3".to_string(),
        commit: Some(commit.to_string()),
    }
}

fn record(session: &str, commit: &str, kinds: &[&str], keys: &[(&str, &str)]) -> SessionRecord {
    SessionRecord {
        session: session.to_string(),
        build: build(commit),
        started_at: format!("2026-12-01T00:00:0{}.000Z", session.len() % 10),
        updated_at: format!("2026-12-01T01:00:{}.000Z", 10 + session.len()),
        kinds: kinds.iter().map(ToString::to_string).collect(),
        keys: keys
            .iter()
            .map(|(key, kind)| {
                (
                    (*key).to_string(),
                    SeenKey {
                        runs: 2,
                        kind: (*kind).to_string(),
                        excerpt: format!("{key} excerpt"),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>(),
    }
}

const STALE: &str = "kernel:edit-stale:after-formatter";

fn seed(agent_dir: &Path, project: &str, records: &[SessionRecord]) {
    let store = EpisodeStore::new(project, agent_dir);
    for record in records {
        store.record_session(record);
    }
}

struct Table(Vec<(&'static str, bool)>);

impl Ancestry for Table {
    fn includes(&self, _repo: &Path, _commit: &str, build: &str) -> Option<bool> {
        self.0
            .iter()
            .find(|(held, _)| *held == build)
            .map(|(_, includes)| *includes)
    }
}

#[test]
fn the_classifier_is_explicit() {
    assert_eq!(
        classify(STALE).map(|(class, _)| class),
        Some(IssueClass::Harness)
    );
    // A guard doing its job is not a defect.
    for guard in [
        "kernel:refused:sleep",
        "kernel:refused:self-match",
        "kernel:rule:pa-bash-sudo",
        "kernel:edit-stale",
    ] {
        assert_eq!(classify(guard), None, "{guard}");
    }
    assert_eq!(
        classify("kernel:api:agent_observe.observe").map(|(_, why)| why),
        Some("harness API misuse")
    );
    assert_eq!(
        classify("kernel:raised:KeyError@rlm/bash.py").map(|(class, _)| class),
        Some(IssueClass::Code)
    );
    assert_eq!(
        classify("panic:pa-core:session_engine/mod.rs").map(|(class, _)| class),
        Some(IssueClass::Code)
    );
    for lesson in [
        "rustc:E0433:unlinked-crate:chrono@pa-cli",
        "clippy:doc_markdown",
        "rustfmt:diff",
        "cargo-test:pa-core:x",
        "git:push-rejected:fetch-first",
        "shell:command-not-found:systemctl",
        "cli:unlace:unknown-flag:--raw-image",
        "panic:oxc_ast:generated/get_id.rs",
    ] {
        assert_eq!(classify(lesson), None, "{lesson}");
    }
}

#[test]
fn a_qualifying_key_opens_one_issue_and_later_evidence_attaches_to_it() {
    let dir = Dir::new("open");
    let edit_kinds = ["kernel:cell", "kernel:edit"];
    seed(
        &dir.0,
        "/home/u/repo",
        &[record("s1", "aaa", &edit_kinds, &[(STALE, "kernel:edit")])],
    );
    let report = consolidate(&dir.0, "t1", &Table(Vec::new())).expect("pass");
    // One session is not a recurrence.
    assert!(report.opened.is_empty());
    seed(
        &dir.0,
        "/home/u/other",
        &[
            record("s2", "aaa", &edit_kinds, &[(STALE, "kernel:edit")]),
            // A lesson key in three sessions is never an issue.
            record(
                "s3",
                "aaa",
                &["cargo-clippy"],
                &[("clippy:doc_markdown", "cargo-clippy")],
            ),
            record(
                "s4",
                "aaa",
                &["cargo-clippy"],
                &[("clippy:doc_markdown", "cargo-clippy")],
            ),
            record(
                "s5",
                "aaa",
                &["cargo-clippy"],
                &[("clippy:doc_markdown", "cargo-clippy")],
            ),
        ],
    );
    let store = EpisodeStore::new("/home/u/other", &dir.0);
    store.record_episode(&Episode {
        key: STALE.to_string(),
        kind: "kernel:edit".to_string(),
        excerpt: "ValueError: File has been modified since read".to_string(),
        fix: vec![FixHunk {
            path: pa_ledger::CELL_FIX_PATH.to_string(),
            diff: "src = open(p).read()".to_string(),
        }],
        failed_runs: 3,
        session: "s2".to_string(),
        project: "/home/u/other".to_string(),
        build: build("aaa"),
        at: "2026-12-01T02:00:00.000Z".to_string(),
        command: None,
    });
    let report = consolidate(&dir.0, "t2", &Table(Vec::new())).expect("pass");
    let id = issue_id(STALE);
    assert_eq!(report.opened, [id.as_str()]);
    let issue = find_issue(&dir.0, &id).expect("opened");
    assert_eq!(issue.status, IssueStatus::Open);
    assert_eq!(issue.class, IssueClass::Harness);
    assert_eq!(issue.kind, "kernel:edit");
    assert_eq!(issue.sessions, ["s1", "s2"]);
    let fixed = issue
        .evidence
        .iter()
        .find(|evidence| evidence.session == "s2")
        .expect("s2 evidence");
    assert_eq!(fixed.fix[0].diff, "src = open(p).read()");
    assert_eq!(list_issues(&dir.0).len(), 1);

    // Nothing new: nothing written.
    let again = consolidate(&dir.0, "t3", &Table(Vec::new())).expect("pass");
    assert_eq!(again, ConsolidationReport::default());

    // A third session attaches to the same issue.
    seed(
        &dir.0,
        "/home/u/repo",
        &[record("s6", "aaa", &edit_kinds, &[(STALE, "kernel:edit")])],
    );
    let report = consolidate(&dir.0, "t4", &Table(Vec::new())).expect("pass");
    assert!(report.opened.is_empty());
    assert_eq!(report.updated, [id.as_str()]);
    let issue = find_issue(&dir.0, &id).expect("issue");
    assert_eq!(issue.sessions, ["s1", "s2", "s6"]);
    assert_eq!(list_issues(&dir.0).len(), 1);
    assert!(
        issue
            .log
            .iter()
            .any(|entry| entry.text.contains("1 new session"))
    );
}

fn merged_issue(dir: &Path) -> String {
    let edit_kinds = ["kernel:cell", "kernel:edit"];
    seed(
        dir,
        "/p",
        &[
            record("old1", "old", &edit_kinds, &[(STALE, "kernel:edit")]),
            record("old2", "old", &edit_kinds, &[(STALE, "kernel:edit")]),
        ],
    );
    consolidate(dir, "t1", &Table(Vec::new())).expect("pass");
    let id = issue_id(STALE);
    let mut issue = find_issue(dir, &id).expect("issue");
    issue.status = IssueStatus::Merged;
    issue.merged = Some(Merge {
        commit: "fix".to_string(),
        base: "main".to_string(),
        repo: PathBuf::from("/repo"),
        at: "t1".to_string(),
    });
    save_issue(dir, &issue).expect("save");
    id
}

#[test]
fn clean_sessions_on_builds_with_the_fix_close_the_issue() {
    let dir = Dir::new("close");
    let id = merged_issue(&dir.0);
    let table = Table(vec![("old", false), ("new", true)]);
    let edit_kinds = ["kernel:cell", "kernel:edit"];
    // A session that never edited says nothing about the key.
    seed(
        &dir.0,
        "/p",
        &[record("idle", "new", &["kernel:cell"], &[])],
    );
    seed(
        &dir.0,
        "/p",
        &[
            record("new1", "new", &edit_kinds, &[]),
            record("new2", "new", &edit_kinds, &[]),
        ],
    );
    let report = consolidate(&dir.0, "t2", &table).expect("pass");
    assert!(report.closed.is_empty());
    let issue = find_issue(&dir.0, &id).expect("issue");
    let outcome = issue.outcome.expect("outcome");
    assert_eq!(outcome.clean_sessions, ["new1", "new2"]);
    assert_eq!((outcome.before_sessions, outcome.before_hits), (2, 2));
    seed(&dir.0, "/p", &[record("new3", "new", &edit_kinds, &[])]);
    let report = consolidate(&dir.0, "t3", &table).expect("pass");
    assert_eq!(report.closed, [id.as_str()]);
    assert_eq!(
        find_issue(&dir.0, &id).expect("issue").status,
        IssueStatus::Closed
    );
}

#[test]
fn the_key_on_a_build_with_the_fix_reopens_the_issue() {
    let dir = Dir::new("reopen");
    let id = merged_issue(&dir.0);
    let table = Table(vec![("old", false), ("new", true)]);
    seed(
        &dir.0,
        "/p",
        &[record(
            "back",
            "new",
            &["kernel:cell", "kernel:edit"],
            &[(STALE, "kernel:edit")],
        )],
    );
    let report = consolidate(&dir.0, "t2", &table).expect("pass");
    assert_eq!(report.reopened, [id.as_str()]);
    let issue = find_issue(&dir.0, &id).expect("issue");
    assert_eq!(issue.status, IssueStatus::Open);
    assert_eq!(
        issue.outcome.expect("outcome").recurrences[0].session,
        "back"
    );
    assert!(issue.sessions.contains(&"back".to_string()));
    assert!(issue.log.last().expect("log").text.starts_with("reopened"));
}

#[test]
fn a_fixers_own_worktree_is_not_evidence() {
    let dir = Dir::new("fixer");
    let id = merged_issue(&dir.0);
    let mut issue = find_issue(&dir.0, &id).expect("issue");
    issue.status = IssueStatus::Open;
    issue.merged = None;
    issue.attempts.push(FixAttempt {
        branch: format!("fix-{id}"),
        base: "main".to_string(),
        repo: PathBuf::from("/repo"),
        worktree: PathBuf::from("/repo.fix"),
        target_dir: PathBuf::from("/t"),
        started_at: "t".to_string(),
        finished_at: None,
        exit: None,
        summary: String::new(),
        output_file: None,
        verification: None,
    });
    save_issue(&dir.0, &issue).expect("save");
    seed(
        &dir.0,
        "/repo.fix",
        &[record(
            "fixer",
            "x",
            &["kernel:edit"],
            &[(STALE, "kernel:edit")],
        )],
    );
    let report = consolidate(&dir.0, "t2", &Table(Vec::new())).expect("pass");
    assert!(report.updated.is_empty());
}

#[test]
fn a_rejection_is_a_rule_and_two_failures_escalate() {
    let dir = Dir::new("reject");
    let id = merged_issue(&dir.0);
    let mut issue = find_issue(&dir.0, &id).expect("issue");
    issue.merged = None;
    for attempt in 1..=2 {
        issue.status = IssueStatus::Review;
        issue.attempts.push(FixAttempt {
            branch: format!("fix-{id}-{attempt}"),
            base: "main".to_string(),
            repo: PathBuf::from("/repo"),
            worktree: PathBuf::from("/w"),
            target_dir: PathBuf::from("/t"),
            started_at: "t".to_string(),
            finished_at: Some("t".to_string()),
            exit: Some(0),
            summary: String::new(),
            output_file: None,
            verification: None,
        });
        save_issue(&dir.0, &issue).expect("save");
        let status = reject_issue(
            &dir.0,
            &id,
            "Do not copy the text into a file; fetch it",
            "t5",
        )
        .expect("reject");
        issue = find_issue(&dir.0, &id).expect("issue");
        let expected = if attempt == 1 {
            IssueStatus::Open
        } else {
            IssueStatus::Escalated
        };
        assert_eq!(status, expected);
    }
    assert!(reject_issue(&dir.0, &id, "  ", "t6").is_err());
    let rules = rejection_rules(&dir.0);
    assert_eq!(rules.len(), 2);
    assert_eq!(
        rules[0],
        (
            STALE.to_string(),
            "Do not copy the text into a file; fetch it".to_string()
        )
    );
    let prompt = fixer_prompt(&issue, &rules, "fix-x-3", "main", Path::new("/t"));
    assert!(prompt.contains("## Rules from earlier reviews"));
    assert!(prompt.contains("Do not copy the text into a file; fetch it"));
    assert!(prompt.contains(STALE));
    assert_eq!(
        command::awaiting_user(&dir.0)
            .into_iter()
            .map(|(held, _)| held)
            .collect::<Vec<_>>(),
        [id]
    );
}

#[test]
fn an_id_is_validated_before_it_names_a_file() {
    let dir = Dir::new("ids");
    assert!(find_issue(&dir.0, "../../etc/passwd").is_err());
    assert_eq!(issue_id(STALE).len(), 8);
    assert_eq!(issue_id(STALE), issue_id(STALE));
}
