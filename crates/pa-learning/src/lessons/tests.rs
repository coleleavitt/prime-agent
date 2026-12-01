//! The lessons pass end to end on temp directories: routing, evidence,
//! project facts for both harnesses, the companion skill, proposals and the
//! draft rule. No model is called.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pa_core::definitions::proposals;
use pa_core::memory::MemoryPath;
use pa_core::resources::auto_memory::{project_root, sanitize};
use pa_ledger::{
    BuildId,
    COMMAND_FIX_PATH,
    Episode,
    EpisodeStore,
    FixHunk,
    SeenKey,
    SessionRecord,
};
use pa_memory::{MemoryDb, TreeScope};

use super::collect::collect;
use super::proposal::insert_under_heading;
use super::text::{Audience, Entry, lesson_text, parse_blocks, parse_inline};
use super::{companion, *};

const NOW: &str = "2026-12-01T12:00:00.000Z";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pa-lessons-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("agent")).expect("agent dir");
        std::fs::create_dir_all(dir.join("claude").join("projects")).expect("claude dir");
        Self(dir)
    }

    fn agent(&self) -> PathBuf {
        self.0.join("agent")
    }

    fn claude(&self) -> PathBuf {
        self.0.join("claude")
    }

    /// A project directory that is its own repository.
    fn project(&self, name: &str) -> String {
        let root = self.0.join("work").join(name);
        std::fs::create_dir_all(root.join(".git")).expect("project");
        root.to_string_lossy().into_owned()
    }

    fn env(&self, memory: ProjectMemory) -> LessonEnv {
        LessonEnv {
            agent_dir: self.agent(),
            skill_roots: vec![self.agent().join("skills"), self.claude().join("skills")],
            memory,
            claude_memory_root: Some(self.claude()),
        }
    }

    /// The user's `rust` skill: `SKILL.md` and one reference file.
    fn rust_skill(&self, skill: &str, reference: &str) {
        let dir = self.claude().join("skills").join("rust");
        std::fs::create_dir_all(dir.join("references")).expect("skill dir");
        std::fs::write(dir.join("SKILL.md"), skill).expect("skill");
        std::fs::write(dir.join("references").join("lints.md"), reference).expect("reference");
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn slug_of(project: &str) -> String {
    sanitize(&project_root(Path::new(project)))
}

fn excerpt_of(key: &str) -> String {
    if let Some(lint) = key.strip_prefix("clippy:") {
        format!("error: lint {lint} fired here\n  --> src/lib.rs:1:1")
    } else if key.starts_with("rustc:E0433") {
        "error[E0433]: failed to resolve: use of unresolved module or unlinked crate `chrono`\n  --> crates/pa-cli/src/lib.rs:3:5".to_string()
    } else if key.starts_with("rustc:") {
        let code = key.split(':').nth(1).unwrap_or_default();
        format!("error[{code}]: mismatched types\n  --> src/lib.rs:2:2")
    } else {
        "error: unexpected argument '--raw-image' found".to_string()
    }
}

/// A fixed episode of `key` in `session`, its fix one edit of `path`.
fn fixed(key: &str, session: &str, project: &str, at: &str, path: &str, diff: &str) -> Episode {
    Episode {
        key: key.to_string(),
        kind: "cargo-clippy".to_string(),
        excerpt: excerpt_of(key),
        fix: vec![FixHunk {
            path: path.to_string(),
            diff: diff.to_string(),
        }],
        failed_runs: 2,
        session: session.to_string(),
        project: project.to_string(),
        build: BuildId::default(),
        at: at.to_string(),
        command: None,
    }
}

fn lint_fix(key: &str, session: &str, project: &str, at: &str) -> Episode {
    fixed(
        key,
        session,
        project,
        at,
        "src/lib.rs",
        "-4 let a = old();\n+4 let a = new();",
    )
}

fn seed(agent: &Path, episodes: &[Episode]) {
    for episode in episodes {
        EpisodeStore::new(&episode.project, agent).record_episode(episode);
    }
}

fn run(dir: &Dir, memory: ProjectMemory, now: &str) -> LessonReport {
    consolidate_lessons(&dir.env(memory), now).expect("pass")
}

fn companion_text(dir: &Dir) -> String {
    std::fs::read_to_string(companion::skill_path(&dir.agent())).unwrap_or_default()
}

fn companion_entries(dir: &Dir) -> Vec<Entry> {
    companion_text(dir)
        .lines()
        .filter_map(parse_inline)
        .collect()
}

fn claude_facts(dir: &Dir, project: &str) -> String {
    let file = dir
        .claude()
        .join("projects")
        .join(slug_of(project))
        .join("memory")
        .join(FACTS_FILE);
    std::fs::read_to_string(file).unwrap_or_default()
}

const SKILL: &str = "# Rust\n\n## Anti-slop quick pass\n\nFull catalogue in references.\n\n- No `.clone()` you cannot justify.\n- No `&String` parameters.\n\n## Gate\n\n- fmt first\n";

#[test]
fn the_routing_table() {
    let spread = |sessions, best_project_sessions| Spread {
        sessions,
        best_project_sessions,
    };
    let cases = [
        // A crate or path fact needs 2 sessions in one project.
        (
            "rustc:E0433:unlinked-crate:chrono@pa-cli",
            spread(2, 2),
            Destination::ProjectMemory,
        ),
        (
            "rustc:E0599:no-method:foo:AstBuilder@js",
            spread(3, 2),
            Destination::ProjectMemory,
        ),
        (
            "rustc:E0432:unresolved-import:crate::llm@x",
            spread(2, 1),
            Destination::Nothing,
        ),
        (
            "git:unknown-revision:origin/main",
            spread(2, 2),
            Destination::ProjectMemory,
        ),
        (
            "git:unknown-pathspec:src/gone.rs",
            spread(1, 1),
            Destination::Nothing,
        ),
        // A language habit needs 2 sessions anywhere.
        (
            "clippy:doc_markdown",
            spread(2, 1),
            Destination::CompanionSkill,
        ),
        ("clippy:doc_markdown", spread(1, 1), Destination::Nothing),
        (
            "rustc:E0308@pa-core",
            spread(2, 1),
            Destination::CompanionSkill,
        ),
        // A CLI misused: the project's memory, else a rule.
        (
            "cli:unlace:unknown-flag:--raw-image",
            spread(2, 2),
            Destination::ProjectMemory,
        ),
        (
            "cli:unlace:unknown-flag:--raw-image",
            spread(2, 1),
            Destination::DraftRule,
        ),
        (
            "cli:unlace:unknown-flag:--raw-image",
            spread(1, 1),
            Destination::Nothing,
        ),
        // Everything else is nothing.
        ("rustfmt:diff", spread(9, 9), Destination::Nothing),
        (
            "cargo-test:pa-core:a::b",
            spread(9, 9),
            Destination::Nothing,
        ),
        (
            "shell:command-not-found:systemctl",
            spread(9, 9),
            Destination::Nothing,
        ),
        (
            "git:push-rejected:non-fast-forward",
            spread(9, 9),
            Destination::Nothing,
        ),
        (
            "git:merge-conflict:src/a.rs",
            spread(9, 9),
            Destination::Nothing,
        ),
        ("panic:pa-core:lib.rs", spread(9, 9), Destination::Nothing),
        (
            "kernel:edit-stale:after-formatter",
            spread(9, 9),
            Destination::Nothing,
        ),
        (
            "kernel:refused:self-match",
            spread(9, 9),
            Destination::Nothing,
        ),
    ];
    for (key, spread, want) in cases {
        assert_eq!(destination(key, spread), want, "{key} {spread:?}");
    }
}

#[test]
fn a_habit_is_one_lesson_across_crates() {
    assert_eq!(
        super::route::lesson_key("rustc:E0277:unsatisfied:Send@pa-core"),
        "rustc:E0277:unsatisfied:Send"
    );
    assert_eq!(
        super::route::lesson_key("rustc:E0599:no-method:x@pa-core"),
        "rustc:E0599:no-method:x@pa-core"
    );
}

#[test]
fn no_fixed_episode_no_lesson() {
    let dir = Dir::new("unfixed");
    let project = dir.project("app");
    // Three sessions met the key a hundred times; none ran clean after it.
    let store = EpisodeStore::new(&project, &dir.agent());
    for session in ["s1", "s2", "s3"] {
        store.record_session(&SessionRecord {
            session: session.to_string(),
            build: BuildId::default(),
            started_at: NOW.to_string(),
            updated_at: NOW.to_string(),
            kinds: vec!["cargo-clippy".to_string()],
            keys: BTreeMap::from([(
                "clippy:doc_markdown".to_string(),
                SeenKey {
                    runs: 100,
                    kind: "cargo-clippy".to_string(),
                    excerpt: excerpt_of("clippy:doc_markdown"),
                },
            )]),
        });
    }
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report, LessonReport::default());
    assert!(!companion::skill_path(&dir.agent()).exists());
}

#[test]
fn sessions_are_counted_not_occurrences() {
    let dir = Dir::new("sessions");
    let project = dir.project("app");
    // One session fixed the lint five times.
    let episodes: Vec<Episode> = (0..5)
        .map(|n| {
            lint_fix(
                "clippy:doc_markdown",
                "s1",
                &project,
                &format!("2026-11-30T0{n}:00:00.000Z"),
            )
        })
        .collect();
    seed(&dir.agent(), &episodes);
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert!(report.skill.is_empty());
    // A second session makes it a lesson, counted as two.
    seed(
        &dir.agent(),
        &[lint_fix(
            "clippy:doc_markdown",
            "s2",
            &project,
            "2026-12-01T01:00:00.000Z",
        )],
    );
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report.skill, ["clippy:doc_markdown"]);
    let entries = companion_entries(&dir);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].sessions, 2);
    assert_eq!(entries[0].last_seen, "2026-12-01");
}

#[test]
fn a_transient_failure_is_no_lesson() {
    let dir = Dir::new("transient");
    let project = dir.project("app");
    let mut episodes = Vec::new();
    for session in ["s1", "s2"] {
        // The same command, run again, passed.
        let mut rerun = fixed(
            "clippy:doc_markdown",
            session,
            &project,
            "2026-12-01T01:00:00.000Z",
            COMMAND_FIX_PATH,
            "cargo  clippy -p x",
        );
        rerun.command = Some("cargo clippy -p x".to_string());
        episodes.push(rerun);
        // The network failed.
        let mut network = lint_fix(
            "clippy:needless_collect",
            session,
            &project,
            "2026-12-01T01:00:00.000Z",
        );
        network.excerpt = "error: failed to download: connection reset by peer".to_string();
        episodes.push(network);
    }
    seed(&dir.agent(), &episodes);
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report, LessonReport::default());
}

#[test]
fn a_project_fact_is_written_for_both_harnesses_and_replaced_in_place() {
    let dir = Dir::new("facts");
    let project = dir.project("cli");
    let key = "rustc:E0433:unlinked-crate:chrono@pa-cli";
    let cargo = format!("{project}/crates/pa-cli/Cargo.toml");
    seed(
        &dir.agent(),
        &[
            fixed(
                key,
                "s1",
                &project,
                "2026-11-29T01:00:00.000Z",
                &cargo,
                "+14 chrono = \"0.4\"",
            ),
            fixed(
                key,
                "s2",
                &project,
                "2026-11-30T01:00:00.000Z",
                &cargo,
                "+14 chrono = \"0.4\"",
            ),
        ],
    );
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report.facts, [format!("{}: {key}", slug_of(&project))]);

    // Claude Code reads its own directory; prime-agent's own tier has the same text.
    let facts = claude_facts(&dir, &project);
    let own = std::fs::read_to_string(
        dir.agent()
            .join("projects")
            .join(slug_of(&project))
            .join("memory")
            .join(FACTS_FILE),
    )
    .expect("prime-agent's tier");
    assert_eq!(facts, own);
    let entries = parse_blocks(&facts);
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].text,
        "`pa-cli`: E0433 failed to resolve: use of unresolved module or unlinked crate `chrono` -> add `chrono = \"0.4\"` to crates/pa-cli/Cargo.toml"
    );
    assert_eq!(
        (entries[0].sessions, entries[0].last_seen.as_str()),
        (2, "2026-11-30")
    );
    assert!(facts.contains("  - provenance: `rustc:E0433:unlinked-crate:chrono@pa-cli`, 2 sessions, last seen 2026-11-30"));
    let index = std::fs::read_to_string(
        dir.claude()
            .join("projects")
            .join(slug_of(&project))
            .join("memory")
            .join("MEMORY.md"),
    )
    .expect("index");
    assert!(index.contains("(project_error_lessons.md)"));

    // Nothing changed: nothing is written.
    assert_eq!(
        run(&dir, ProjectMemory::Files, NOW),
        LessonReport::default()
    );

    // The fact changes: the old line is replaced, not kept beside the new one.
    seed(
        &dir.agent(),
        &[fixed(
            key,
            "s3",
            &project,
            "2026-12-01T01:00:00.000Z",
            "crates/pa-cli/src/lib.rs",
            "-9 let now = chrono::Utc::now();\n+9 let now = pa_core::session::manager::format_iso_now();",
        )],
    );
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report.facts.len(), 1);
    let facts = claude_facts(&dir, &project);
    let entries = parse_blocks(&facts);
    assert_eq!(entries.len(), 1);
    assert!(entries[0].text.ends_with(
        "to `let now = pa_core::session::manager::format_iso_now();` in crates/pa-cli/src/lib.rs"
    ));
    assert!(!facts.contains("chrono = \"0.4\""));
    assert_eq!(
        (entries[0].sessions, entries[0].last_seen.as_str()),
        (3, "2026-12-01")
    );
    assert_eq!(facts.matches("provenance").count(), 1);
}

#[test]
fn a_project_fact_needs_two_sessions_in_one_project() {
    let dir = Dir::new("one-project");
    let (one, two) = (dir.project("one"), dir.project("two"));
    let key = "rustc:E0599:no-method:foo:Builder@x";
    seed(
        &dir.agent(),
        &[
            fixed(
                key,
                "s1",
                &one,
                "2026-12-01T01:00:00.000Z",
                "src/a.rs",
                "-1 a.foo();\n+1 a.bar();",
            ),
            fixed(
                key,
                "s2",
                &two,
                "2026-12-01T01:00:00.000Z",
                "src/a.rs",
                "-1 a.foo();\n+1 a.bar();",
            ),
        ],
    );
    assert_eq!(
        run(&dir, ProjectMemory::Files, NOW),
        LessonReport::default()
    );
    assert!(claude_facts(&dir, &one).is_empty());
}

#[test]
fn a_worktree_shares_its_repository_memory() {
    let dir = Dir::new("worktree");
    let main = dir.project("main");
    // A linked worktree: `.git` is a file naming `<main>/.git/worktrees/<name>`.
    let tree = dir.0.join("work").join("main-wt");
    std::fs::create_dir_all(&tree).expect("worktree");
    std::fs::create_dir_all(Path::new(&main).join(".git").join("worktrees").join("wt"))
        .expect("admin dir");
    std::fs::write(
        tree.join(".git"),
        format!("gitdir: {main}/.git/worktrees/wt\n"),
    )
    .expect("git file");
    let tree = tree.to_string_lossy().into_owned();
    let key = "git:unknown-revision:origin/main";
    let mut one = fixed(
        key,
        "s1",
        &main,
        "2026-12-01T01:00:00.000Z",
        COMMAND_FIX_PATH,
        "git rev-parse coleleavitt",
    );
    let mut two = fixed(
        key,
        "s2",
        &tree,
        "2026-12-01T02:00:00.000Z",
        COMMAND_FIX_PATH,
        "git rev-parse coleleavitt",
    );
    one.command = Some("git rev-parse origin/main".to_string());
    two.command = Some("git rev-parse origin/main".to_string());
    seed(&dir.agent(), &[one, two]);
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report.facts.len(), 1);
    let entries = parse_blocks(&claude_facts(&dir, &main));
    assert_eq!(entries[0].sessions, 2);
    assert_eq!(
        entries[0].text,
        "git: unknown revision `origin/main` -> run `git rev-parse coleleavitt`"
    );
}

#[test]
fn the_database_is_written_through_the_memory_crate() {
    let dir = Dir::new("database");
    let project = dir.project("cli");
    let slug = slug_of(&project);
    // The project already has a memory directory with an index of its own.
    let memory = dir.agent().join("projects").join(&slug).join("memory");
    std::fs::create_dir_all(&memory).expect("memory dir");
    std::fs::write(memory.join("MEMORY.md"), "- [mine](mine.md) - kept\n").expect("index");
    std::fs::write(memory.join("mine.md"), "mine\n").expect("file");
    let key = "git:unknown-revision:origin/main";
    let episodes: Vec<Episode> = ["s1", "s2"]
        .iter()
        .map(|session| {
            let mut episode = fixed(
                key,
                session,
                &project,
                "2026-12-01T01:00:00.000Z",
                COMMAND_FIX_PATH,
                "git rev-parse main",
            );
            episode.command = Some("git rev-parse origin/main".to_string());
            episode
        })
        .collect();
    seed(&dir.agent(), &episodes);
    let report = run(&dir, ProjectMemory::Database, NOW);
    assert_eq!(report.facts.len(), 1);

    let db = MemoryDb::open(&dir.agent()).expect("database");
    let scope = TreeScope::Project(slug.clone());
    let facts = db
        .tree_read(&scope, &MemoryPath::parse(FACTS_FILE).expect("path"))
        .expect("facts row");
    assert!(facts.contains("git: unknown revision `origin/main`"));
    let index = db
        .tree_read(&scope, &MemoryPath::parse("MEMORY.md").expect("path"))
        .expect("index row");
    assert!(
        index.contains("[mine](mine.md)"),
        "the imported index survives: {index}"
    );
    assert!(index.contains("(project_error_lessons.md)"));
    // The file in the project's memory directory is not the store: no raw write.
    assert!(!memory.join(FACTS_FILE).exists());
    // Claude Code gets the same facts as a file.
    assert_eq!(claude_facts(&dir, &project), facts);
}

#[test]
fn the_companion_skill_holds_25_lines() {
    let dir = Dir::new("cap");
    let project = dir.project("app");
    let mut episodes = Vec::new();
    for lint in 0..30 {
        let key = format!("clippy:lint_{lint:02}");
        for session in 0..(2 + lint % 5) {
            episodes.push(lint_fix(
                &key,
                &format!("s{lint}-{session}"),
                &project,
                "2026-11-30T01:00:00.000Z",
            ));
        }
    }
    seed(&dir.agent(), &episodes);
    let report = run(&dir, ProjectMemory::Files, NOW);
    let entries = companion_entries(&dir);
    assert_eq!(entries.len(), companion::MAX_LINES);
    // The six lints with 2 sessions rank last; the five that sort last by key go.
    assert_eq!(report.dropped.len(), 5);
    assert!(entries.iter().any(|entry| entry.key == "clippy:lint_00"));
    assert!(!entries.iter().any(|entry| entry.key == "clippy:lint_25"));
    assert!(entries[0].sessions >= entries[24].sessions);

    // Nothing changed: the file is not rewritten.
    let before = companion_text(&dir);
    assert!(run(&dir, ProjectMemory::Files, NOW).skill.is_empty());
    assert_eq!(companion_text(&dir), before);

    // A new key that was fixed more recently pushes the lowest line out;
    // the file never grows past the cap.
    seed(
        &dir.agent(),
        &[
            lint_fix(
                "clippy:lint_new",
                "n1",
                &project,
                "2026-12-01T01:00:00.000Z",
            ),
            lint_fix(
                "clippy:lint_new",
                "n2",
                &project,
                "2026-12-01T02:00:00.000Z",
            ),
        ],
    );
    run(&dir, ProjectMemory::Files, NOW);
    let entries = companion_entries(&dir);
    assert_eq!(entries.len(), companion::MAX_LINES);
    assert!(entries.iter().any(|entry| entry.key == "clippy:lint_new"));
    assert!(!entries.iter().any(|entry| entry.key == "clippy:lint_00"));
    let text = companion_text(&dir);
    assert!(text.contains("created_by: agent"));
    assert!(text.contains("Use together with the `rust` skill"));
}

#[test]
fn one_habit_in_two_crates_is_one_line() {
    let dir = Dir::new("merge");
    let project = dir.project("app");
    seed(
        &dir.agent(),
        &[
            lint_fix(
                "rustc:E0277:unsatisfied:Send@pa-core",
                "s1",
                &project,
                "2026-12-01T01:00:00.000Z",
            ),
            lint_fix(
                "rustc:E0277:unsatisfied:Send@pa-cli",
                "s2",
                &project,
                "2026-12-01T02:00:00.000Z",
            ),
        ],
    );
    run(&dir, ProjectMemory::Files, NOW);
    let entries = companion_entries(&dir);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].key, "rustc:E0277:unsatisfied:Send");
    assert_eq!(entries[0].sessions, 2);
}

#[test]
fn a_lesson_the_users_skill_covers_is_skipped() {
    let dir = Dir::new("covered");
    let project = dir.project("app");
    dir.rust_skill(
        "# Rust\n\nSee E0308 in the error index.\n",
        "## Lints\n\n- `clippy::doc_markdown`: backticks around identifiers.\n",
    );
    let mut episodes = Vec::new();
    for key in [
        "clippy:doc_markdown",
        "clippy:doc_markdown_extra",
        "rustc:E0308@app",
        "clippy:format_push_string",
    ] {
        for session in ["s1", "s2"] {
            episodes.push(lint_fix(key, session, &project, "2026-12-01T01:00:00.000Z"));
        }
    }
    seed(&dir.agent(), &episodes);
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report.covered, ["clippy:doc_markdown", "rustc:E0308"]);
    let keys: Vec<String> = companion_entries(&dir)
        .into_iter()
        .map(|entry| entry.key)
        .collect();
    // `doc_markdown_extra` is not the covered word `doc_markdown`.
    assert_eq!(
        keys,
        ["clippy:doc_markdown_extra", "clippy:format_push_string"]
    );

    // Once the skill says it, the companion's line goes.
    dir.rust_skill(
        "# Rust\n\nSee E0308 in the error index.\n",
        "- `clippy::doc_markdown`, `format_push_string`: x\n",
    );
    run(&dir, ProjectMemory::Files, NOW);
    let keys: Vec<String> = companion_entries(&dir)
        .into_iter()
        .map(|entry| entry.key)
        .collect();
    assert_eq!(keys, ["clippy:doc_markdown_extra"]);
}

#[test]
fn a_skill_of_the_same_name_that_is_not_ours_is_left_alone() {
    let dir = Dir::new("not-ours");
    let project = dir.project("app");
    let path = companion::skill_path(&dir.agent());
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(
        &path,
        "---\nname: rust-lessons\ndescription: mine\n---\n\nmy notes\n",
    )
    .expect("skill");
    seed(
        &dir.agent(),
        &[
            lint_fix("clippy:a_lint", "s1", &project, "2026-12-01T01:00:00.000Z"),
            lint_fix("clippy:a_lint", "s2", &project, "2026-12-01T02:00:00.000Z"),
        ],
    );
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report.errors.len(), 1);
    assert!(
        std::fs::read_to_string(&path)
            .expect("skill")
            .contains("my notes")
    );
}

#[test]
fn a_secret_in_a_fix_never_reaches_a_destination() {
    let dir = Dir::new("secret");
    let project = dir.project("app");
    let leak = format!("+4 let key = \"AKIA{}\";", "ABCDEFGHIJKLMNOP");
    seed(
        &dir.agent(),
        &[
            fixed(
                "clippy:a_lint",
                "s1",
                &project,
                "2026-12-01T01:00:00.000Z",
                "src/lib.rs",
                &leak,
            ),
            fixed(
                "clippy:a_lint",
                "s2",
                &project,
                "2026-12-01T02:00:00.000Z",
                "src/lib.rs",
                &leak,
            ),
        ],
    );
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report, LessonReport::default());
    assert!(!companion::skill_path(&dir.agent()).exists());
}

fn pending(dir: &Dir) -> Vec<proposals::Proposal> {
    proposals::list(&dir.agent())
}

#[test]
fn a_proposal_goes_under_a_heading_once_per_thirty_days() {
    let dir = Dir::new("proposal");
    let project = dir.project("app");
    dir.rust_skill(SKILL, "nothing relevant\n");
    let many = |key: &str, n: usize, at: &str| -> Vec<Episode> {
        (0..n)
            .map(|index| lint_fix(key, &format!("{key}-{index}"), &project, at))
            .collect()
    };
    // Three sessions fixed one lint, two another.
    seed(
        &dir.agent(),
        &many("clippy:format_push_string", 3, "2026-12-01T01:00:00.000Z"),
    );
    seed(
        &dir.agent(),
        &many("clippy:needless_collect", 2, "2026-12-01T01:00:00.000Z"),
    );
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report.proposed.len(), 1);
    let waiting = pending(&dir);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].name, "rust");
    assert_eq!(waiting[0].base_text.as_deref(), Some(SKILL));
    let lines: Vec<&str> = waiting[0].text.lines().collect();
    let original: Vec<&str> = SKILL.lines().collect();
    // One line added, at the end of the section, before the next heading.
    assert_eq!(lines.len(), original.len() + 1);
    let added = lines
        .iter()
        .position(|line| line.contains("format_push_string"))
        .expect("added");
    assert_eq!(lines[added - 1], "- No `&String` parameters.");
    assert_eq!(lines[added + 1], "");
    assert_eq!(lines[added + 2], "## Gate");
    assert!(
        !waiting[0].text.contains("needless_collect"),
        "2 sessions are too few"
    );
    assert!(
        waiting[0]
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("Anti-slop quick pass"))
    );
    // The user's own file is not touched.
    assert_eq!(
        std::fs::read_to_string(dir.claude().join("skills/rust/SKILL.md")).expect("skill"),
        SKILL
    );

    // The same pass again, and a new key 10 days later: nothing to propose yet.
    assert!(run(&dir, ProjectMemory::Files, NOW).proposed.is_empty());
    seed(
        &dir.agent(),
        &many("clippy:manual_flatten", 3, "2026-12-10T01:00:00.000Z"),
    );
    assert!(
        run(&dir, ProjectMemory::Files, "2026-12-11T12:00:00.000Z")
            .proposed
            .is_empty()
    );
    assert_eq!(pending(&dir).len(), 1);

    // After 30 days the new key is proposed; the old one is not asked again.
    let report = run(&dir, ProjectMemory::Files, "2026-12-31T12:00:00.000Z");
    assert_eq!(report.proposed.len(), 1);
    let newest = pending(&dir)
        .into_iter()
        .find(|proposal| proposal.id == report.proposed[0])
        .expect("second proposal");
    assert!(newest.text.contains("manual_flatten"));
    assert!(!newest.text.contains("format_push_string"));
}

#[test]
fn a_skill_without_the_section_gets_no_proposal() {
    let dir = Dir::new("no-section");
    let project = dir.project("app");
    dir.rust_skill("# Rust\n\n## Gate\n\n- fmt first\n", "x\n");
    let episodes: Vec<Episode> = (0..3)
        .map(|n| {
            lint_fix(
                "clippy:format_push_string",
                &format!("s{n}"),
                &project,
                "2026-12-01T01:00:00.000Z",
            )
        })
        .collect();
    seed(&dir.agent(), &episodes);
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert!(report.proposed.is_empty());
    assert!(pending(&dir).is_empty());
    // The companion still has the line.
    assert_eq!(companion_entries(&dir).len(), 1);
}

#[test]
fn a_cli_misused_in_several_projects_is_a_draft_rule() {
    let dir = Dir::new("rule");
    let (one, two) = (dir.project("one"), dir.project("two"));
    let key = "cli:unlace:unknown-flag:--raw-image";
    let mut episodes = Vec::new();
    for (session, project) in [("s1", &one), ("s2", &two)] {
        let mut episode = fixed(
            key,
            session,
            project,
            "2026-12-01T01:00:00.000Z",
            COMMAND_FIX_PATH,
            "unlace disassemble --raw fw.bin",
        );
        episode.command = Some("unlace disassemble --raw-image fw.bin".to_string());
        episodes.push(episode);
    }
    seed(&dir.agent(), &episodes);
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert_eq!(report.rules, ["lesson-unlace-raw-image"]);
    assert!(report.facts.is_empty());
    let file = dir
        .agent()
        .join("rules")
        .join("lesson-unlace-raw-image.yaml");
    let yaml = std::fs::read_to_string(file).expect("rule");
    assert!(yaml.contains("unlace disassemble --raw-image fw.bin"));
    assert!(yaml.contains("lifecycle: {state: draft"));
    // Stored once.
    let again = run(&dir, ProjectMemory::Files, NOW);
    assert!(again.rules.is_empty() && again.errors.is_empty());
}

#[test]
fn a_cli_misused_twice_in_one_project_is_that_projects_fact() {
    let dir = Dir::new("cli-fact");
    let project = dir.project("unlace");
    let key = "cli:unlace:unknown-flag:--raw-image";
    let mut episodes = Vec::new();
    for session in ["s1", "s2"] {
        let mut episode = fixed(
            key,
            session,
            &project,
            "2026-12-01T01:00:00.000Z",
            COMMAND_FIX_PATH,
            "unlace disassemble --raw fw.bin",
        );
        episode.command = Some("unlace disassemble --raw-image fw.bin".to_string());
        episodes.push(episode);
    }
    seed(&dir.agent(), &episodes);
    let report = run(&dir, ProjectMemory::Files, NOW);
    assert!(report.rules.is_empty());
    assert_eq!(report.facts.len(), 1);
    let entries = parse_blocks(&claude_facts(&dir, &project));
    assert_eq!(
        entries[0].text,
        "`unlace` has no option `--raw-image` -> run `unlace disassemble --raw fw.bin`"
    );
}

#[test]
fn an_episode_without_a_concrete_change_is_no_line() {
    let project = "/repo";
    // The fix was a command, but the key is a lint: nothing to say.
    let rerun = fixed(
        "clippy:a_lint",
        "s1",
        project,
        NOW,
        COMMAND_FIX_PATH,
        "cargo clippy",
    );
    assert_eq!(lesson_text("clippy:a_lint", &rerun, Audience::Habit), None);
    // Only brackets changed.
    let brackets = fixed(
        "clippy:a_lint",
        "s1",
        project,
        NOW,
        "src/a.rs",
        "-1 }\n+1 };",
    );
    assert_eq!(
        lesson_text("clippy:a_lint", &brackets, Audience::Habit),
        None
    );
}

#[test]
fn a_line_names_what_went_wrong_and_what_fixed_it() {
    let mut episode = fixed(
        "clippy:doc_markdown",
        "s1",
        "/repo",
        NOW,
        "/repo/crates/pa-ledger/src/episode.rs",
        "-12 /// The PreparedRecord row.\n+12 /// The `PreparedRecord` row.",
    );
    episode.excerpt =
        "error: item in documentation is missing backticks\n  --> src/a.rs:1:1".to_string();
    let text = lesson_text("clippy:doc_markdown", &episode, Audience::Habit).expect("line");
    assert_eq!(
        text,
        "`clippy::doc_markdown` (item in documentation is missing backticks) -> change `/// The PreparedRecord row.` to `` /// The `PreparedRecord` row. ``"
    );
    let project = lesson_text("clippy:doc_markdown", &episode, Audience::Project).expect("line");
    assert!(
        project.ends_with("`` in crates/pa-ledger/src/episode.rs"),
        "{project}"
    );
}

#[test]
fn entries_survive_their_own_layouts() {
    let entry = Entry {
        key: "rustc:E0599:no-method:push_str:Vec@x".to_string(),
        text: "`x`: E0599 no method -> change `a (b)` to `c`".to_string(),
        sessions: 1,
        last_seen: "2026-12-01".to_string(),
    };
    assert_eq!(parse_inline(&entry.inline()), Some(entry.clone()));
    assert_eq!(parse_blocks(&entry.block()), vec![entry.clone()]);
    assert!(entry.inline().contains("1 session;"));
}

#[test]
fn a_section_edit_adds_lines_and_nothing_else() {
    let lines = vec!["- new".to_string()];
    let (text, heading) = insert_under_heading(SKILL, &lines).expect("section");
    assert_eq!(heading, "Anti-slop quick pass");
    assert_eq!(text.replace("- new\n", ""), SKILL);

    // The last section of the file, no trailing blank line.
    let last = "# S\n\n## Lints\n\n- a\n- b";
    let (text, _) = insert_under_heading(last, &lines).expect("section");
    assert_eq!(text, "# S\n\n## Lints\n\n- a\n- b\n- new");

    // A heading inside a code fence is not a heading; a section without a
    // list starts one after a blank line.
    let fenced = "```\n## Anti-slop quick pass\n```\n\n## Lint notes\n\ntext\n";
    let (text, heading) = insert_under_heading(fenced, &lines).expect("fallback");
    assert_eq!(heading, "Lint notes");
    assert_eq!(
        text,
        "```\n## Anti-slop quick pass\n```\n\n## Lint notes\n\ntext\n\n- new\n"
    );

    assert_eq!(insert_under_heading("# Gate\n\n- x\n", &lines), None);
}

#[test]
fn a_fixers_worktree_is_no_recurrence() {
    use crate::issues::{FixAttempt, Issue, IssueClass, IssueStatus, save_issue};
    let dir = Dir::new("fixer");
    let project = dir.project("fixer-wt");
    let issue = Issue {
        version: 1,
        id: "00000001".to_string(),
        key: "kernel:api:x".to_string(),
        kind: "kernel:cell".to_string(),
        class: IssueClass::Harness,
        class_reason: String::new(),
        status: IssueStatus::Fixing,
        opened_at: NOW.to_string(),
        updated_at: NOW.to_string(),
        sessions: Vec::new(),
        occurrences: 0,
        evidence: Vec::new(),
        attempts: vec![FixAttempt {
            branch: "fix".to_string(),
            base: "main".to_string(),
            repo: PathBuf::from("/repo"),
            worktree: PathBuf::from(&project),
            target_dir: PathBuf::from("/t"),
            started_at: NOW.to_string(),
            finished_at: None,
            exit: None,
            summary: String::new(),
            output_file: None,
            verification: None,
        }],
        reviews: Vec::new(),
        merged: None,
        outcome: None,
        log: Vec::new(),
    };
    save_issue(&dir.agent(), &issue).expect("issue");
    seed(
        &dir.agent(),
        &[
            lint_fix("clippy:a_lint", "s1", &project, NOW),
            lint_fix("clippy:a_lint", "s2", &project, NOW),
        ],
    );
    let files = pa_ledger::load_episode_files(&dir.agent());
    assert!(collect(&files, &crate::issues::fixer_worktrees(&[issue])).is_empty());
    assert_eq!(
        collect(&files, &std::collections::HashSet::default()).len(),
        1
    );
}
