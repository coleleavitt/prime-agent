//! `prime-agent rules`: exit codes, output, baselines and overrides over a
//! temp tree.

use std::path::Path;

use crate::cli::run;

const DBG_RULE: &str = "id: no-dbg\nscope: code\nlanguage: rust\naction: refuse\nmessage: remove dbg!\nmatch:\n  query: '((macro_invocation macro: (identifier) @m) @call (#eq? @m \"dbg\"))'\n  at: call\nbad: ['fn f() { dbg!(1); }']\ngood: ['fn f() { println!(); }']\n";

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

/// Run the command in `root`; `(exit code, stdout, stderr)`.
fn rules(root: &Path, args: &[&str]) -> (i32, String, String) {
    let agent_dir = root.join("agent");
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run(&args, root, &agent_dir, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).expect("utf-8"),
        String::from_utf8(err).expect("utf-8"),
    )
}

fn tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    write(dir.path(), ".prime/rules/debug.yaml", DBG_RULE);
    write(dir.path(), "src/lib.rs", "fn ok() {}\n");
    dir
}

#[test]
fn a_clean_tree_passes_and_a_new_refusing_finding_fails() {
    let dir = tree();
    let (code, out, _) = rules(dir.path(), &["check"]);
    assert_eq!((code, out.as_str()), (0, ""));
    write(dir.path(), "src/lib.rs", "fn ok() {\n    dbg!(1);\n}\n");
    let (code, out, err) = rules(dir.path(), &["check"]);
    assert_eq!(
        (code, out.as_str()),
        (1, "src/lib.rs:2:5 no-dbg remove dbg!\n")
    );
    assert!(err.contains("1 findings (1 refusing)"), "{err}");
}

#[test]
fn test_files_are_skipped_unless_the_rule_asks_for_them() {
    let dir = tree();
    write(dir.path(), "tests/it.rs", "fn t() { dbg!(1); }\n");
    write(dir.path(), "target/debug/x.rs", "fn t() { dbg!(1); }\n");
    write(dir.path(), "ignored/x.rs", "fn t() { dbg!(1); }\n");
    write(dir.path(), ".gitignore", "/ignored\n");
    assert_eq!(rules(dir.path(), &["check"]).0, 0);
    write(
        dir.path(),
        ".prime/rules/debug.yaml",
        &format!("{DBG_RULE}tests: true\n"),
    );
    let (code, out, _) = rules(dir.path(), &["check"]);
    assert_eq!(
        (code, out.as_str()),
        (1, "tests/it.rs:1:10 no-dbg remove dbg!\n")
    );
}

#[test]
fn a_baseline_passes_existing_findings_and_fails_new_ones() {
    let dir = tree();
    write(dir.path(), "src/lib.rs", "fn a() { dbg!(1); }\n");
    let (code, out, _) = rules(dir.path(), &["baseline"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        dir.path()
            .join(".prime/rules/baselines/no-dbg.txt")
            .is_file()
    );
    // The baselined site moved down a line: still covered.
    write(dir.path(), "src/lib.rs", "\nfn a() { dbg!(1); }\n");
    assert_eq!(rules(dir.path(), &["check"]).0, 0);
    write(
        dir.path(),
        "src/lib.rs",
        "\nfn a() { dbg!(1); }\nfn b() { dbg!(2); }\n",
    );
    let (code, out, _) = rules(dir.path(), &["check", "--json"]);
    assert_eq!(code, 1);
    let report: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(
        (
            report["findings"][0]["line"].as_u64(),
            report["baselined"].as_u64(),
            report["ok"].as_bool()
        ),
        (Some(3), Some(1), Some(false))
    );
}

#[test]
fn an_override_needs_a_reason() {
    let dir = tree();
    write(
        dir.path(),
        "src/lib.rs",
        "fn a() {\n    // pa: allow-rule no-dbg -- the fixture prints on purpose\n    dbg!(1);\n}\n",
    );
    assert_eq!(rules(dir.path(), &["check"]).0, 0);
    write(
        dir.path(),
        "src/lib.rs",
        "fn a() {\n    dbg!(1); // pa: allow-rule no-dbg\n}\n",
    );
    let (code, out, _) = rules(dir.path(), &["check"]);
    assert_eq!(code, 1);
    assert!(
        out.starts_with("src/lib.rs:2:1 pa-rules-override-reason"),
        "{out}"
    );
}

#[test]
fn warnings_print_without_failing_and_broken_rules_fail() {
    let dir = tree();
    write(
        dir.path(),
        ".prime/rules/debug.yaml",
        &DBG_RULE.replace("action: refuse", "action: warn"),
    );
    write(dir.path(), "src/lib.rs", "fn a() { dbg!(1); }\n");
    let (code, out, _) = rules(dir.path(), &["check"]);
    assert_eq!(
        (code, out.as_str()),
        (0, "src/lib.rs:1:10 no-dbg remove dbg!\n")
    );
    // A rule whose good example matches fails its self-test: it does not
    // load, and the gate fails.
    write(
        dir.path(),
        ".prime/rules/bad.yaml",
        &DBG_RULE
            .replace("id: no-dbg", "id: broken")
            .replace("println!()", "dbg!(2)"),
    );
    let (code, _, err) = rules(dir.path(), &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("broken: self-test failed: good[0] is matched"),
        "{err}"
    );
    let (code, _, err) = rules(dir.path(), &["self-test"]);
    assert_eq!(code, 1, "{err}");
}

#[test]
fn usage_errors_exit_two() {
    let dir = tree();
    assert_eq!(rules(dir.path(), &[]).0, 2);
    assert_eq!(rules(dir.path(), &["frobnicate"]).0, 2);
    assert_eq!(rules(dir.path(), &["check", "--bogus"]).0, 2);
    assert_eq!(rules(dir.path(), &["baseline", "no-such-rule"]).0, 2);
}

#[test]
fn list_shows_user_and_project_rules() {
    let dir = tree();
    write(
        dir.path(),
        "agent/rules/mine.yaml",
        &DBG_RULE
            .replace("id: no-dbg", "id: mine")
            .replace("lifecycle", "x"),
    );
    let (code, out, _) = rules(dir.path(), &["list", "--json"]);
    assert_eq!(code, 0);
    let listed: serde_json::Value = serde_json::from_str(&out).expect("json");
    let ids: Vec<(&str, &str)> = listed["rules"]
        .as_array()
        .expect("rules")
        .iter()
        .map(|rule| {
            (
                rule["id"].as_str().unwrap_or_default(),
                rule["origin"].as_str().unwrap_or_default(),
            )
        })
        .filter(|(_, origin)| *origin != "builtin")
        .collect();
    assert_eq!(ids, vec![("mine", "user"), ("no-dbg", "project")]);
    // The built-in rules are listed too (pa-bash's guards are always built).
    assert!(
        listed["rules"]
            .as_array()
            .expect("rules")
            .iter()
            .any(|rule| {
                rule["id"] == "pa-bash-grep"
                    && rule["origin"] == "builtin"
                    && rule["state"] == "enforced"
            })
    );
}

#[test]
fn commit_messages_are_checked_with_commit_rules() {
    let dir = tree();
    write(
        dir.path(),
        ".prime/rules/commit.yaml",
        "id: no-trailer\nscope: commit\naction: refuse\nmessage: no co-author trailers\nmatch: {regex: '(?m)^Co-authored-by:'}\nbad: [\"x\\n\\nCo-authored-by: a\"]\ngood: ['x']\n",
    );
    write(dir.path(), "MSG", "subject\n\nCo-authored-by: someone\n");
    let (code, out, _) = rules(dir.path(), &["check", "--commit-message", "MSG"]);
    assert_eq!(
        (code, out.as_str()),
        (1, "MSG:3:1 no-trailer no co-author trailers\n")
    );
}

#[test]
fn promote_and_retire_record_the_state_without_touching_the_rule_file() {
    let dir = tree();
    let rule_file = dir.path().join(".prime/rules/debug.yaml");
    let (code, _, err) = rules(dir.path(), &["retire", "no-dbg"]);
    assert_eq!(
        (code, err.as_str()),
        (
            1,
            "prime-agent rules retire: retiring a rule needs a `reason`\n"
        )
    );
    let (code, out, _) = rules(dir.path(), &["retire", "no-dbg", "--reason", "noisy here"]);
    assert_eq!(
        (code, out.as_str()),
        (
            0,
            "no-dbg: enforced -> retired (0 hits, 0 overrides since the last change)\n"
        )
    );
    // Retired: a dbg! no longer fails the check, and the rule file is as written.
    write(dir.path(), "src/lib.rs", "fn f() { dbg!(1); }\n");
    assert_eq!(rules(dir.path(), &["check"]).0, 0);
    assert_eq!(std::fs::read_to_string(rule_file).expect("rule"), DBG_RULE);
    let (_, listed, _) = rules(dir.path(), &["list"]);
    let line = listed
        .lines()
        .find(|line| line.starts_with("no-dbg "))
        .expect("listed");
    assert!(
        line.contains(" off ") && line.contains(" retired ") && line.contains(" user "),
        "{line}"
    );
    // The user may promote it back, and change a built-in rule.
    assert_eq!(rules(dir.path(), &["promote", "no-dbg"]).0, 0);
    assert_eq!(rules(dir.path(), &["check"]).0, 1);
    assert_eq!(
        rules(
            dir.path(),
            &["retire", "pa-bash-sleep", "--reason", "bounded loops"]
        )
        .0,
        0
    );
    assert_eq!(rules(dir.path(), &["promote"]).0, 2);
}
