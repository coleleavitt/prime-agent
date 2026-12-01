//! The verifier a fix must pass before the user is asked: what the fixer
//! committed, a test that the first commit adds and that fails there
//! (red) and passes at the branch's tip (green), no assertion removed, and
//! the gates on every package it touched (fmt, clippy `-D warnings`,
//! tests). It never trusts the fixer's report: every check runs here, in
//! the fix worktree, with the fix's own cargo target directory.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// The output tail a gate or a test run keeps.
const OUTPUT_TAIL_CHARS: usize = 3000;
/// Tests of the first commit that are run red and green.
const MAX_RED_TESTS: usize = 3;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern)
        .unwrap_or_else(|error| panic!("invalid built-in pattern {pattern}: {error}"))
}

static TEST_ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^\s*#\[(?:[\w:]+::)?test(?:\(.*\))?\]"));
static TEST_FN: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)"));
static ASSERTION: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\b(?:debug_)?assert(?:_eq|_ne|_matches)?!"));
static PASSED: LazyLock<Regex> = LazyLock::new(|| regex(r"test result: ok\. (\d+) passed"));
static PYTHON_TEST_FN: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^\s*(?:async\s+)?def\s+(test_\w+)\s*\("));
static PYTHON_ASSERTION: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^\s*assert\b|\.assert\w*\(|\bpytest\.raises\("));
static PYTHON_RAN: LazyLock<Regex> = LazyLock::new(|| regex(r"(?m)^Ran (\d+) tests?"));
static PACKAGE_NAME: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?m)^\s*name\s*=\s*"([^"]+)""#));

/// One gate's run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gate {
    pub name: String,
    pub command: String,
    pub passed: bool,
    /// The output's tail.
    pub output: String,
}

/// The reproduction test, run on the first commit and on the tip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedGreen {
    pub package: String,
    pub test: String,
    pub red_commit: String,
    /// It failed on the first commit (the test alone).
    pub red_failed: bool,
    /// How it failed there: `assertion`, `compile` or `other`.
    pub red_kind: String,
    pub red_output: String,
    /// It passed at the tip, and ran at least one test.
    pub green_passed: bool,
    pub green_output: String,
}

/// Everything the verifier found about one fix branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Verification {
    /// `<short hash> <subject>`, oldest first.
    pub commits: Vec<String>,
    pub diff_stat: String,
    /// The Cargo packages the branch changed.
    pub packages: Vec<String>,
    #[serde(default)]
    pub red_green: Vec<RedGreen>,
    #[serde(default)]
    pub gates: Vec<Gate>,
    /// What stops the fix from being accepted.
    #[serde(default)]
    pub problems: Vec<String>,
}

impl Verification {
    /// Commits; among the first commit's tests at least one red there (the
    /// reproduction; the others may guard behavior that must not change)
    /// and every one green at the tip; every gate passed; no problem.
    #[must_use]
    pub fn passed(&self) -> bool {
        !self.commits.is_empty()
            && self.problems.is_empty()
            && self.red_green.iter().any(|test| test.red_failed)
            && self.red_green.iter().all(|test| test.green_passed)
            && self.gates.iter().all(|gate| gate.passed)
    }
}

fn tail(text: &str) -> String {
    let count = text.chars().count();
    if count <= OUTPUT_TAIL_CHARS {
        return text.to_string();
    }
    let skip = count - OUTPUT_TAIL_CHARS;
    format!("...{}", text.chars().skip(skip).collect::<String>())
}

/// The fix's uv project environment, beside its cargo builds: `uv run
/// --project prime-agent-runtime` never leaves a `.venv` in the worktree.
#[must_use]
pub fn uv_environment(target_dir: &Path) -> PathBuf {
    target_dir.join("uv-project-env")
}

/// Run `program args` in `dir` with `CARGO_TARGET_DIR=target_dir`,
/// `UV_PROJECT_ENVIRONMENT` and `CLIPPY_CONF_DIR=dir`: its exit
/// code (-1 when it could not start or was killed) and its output (stdout,
/// then stderr).
fn run(dir: &Path, target_dir: &Path, program: &str, args: &[&str]) -> (i32, String) {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", target_dir)
        .env("UV_PROJECT_ENVIRONMENT", uv_environment(target_dir))
        // The repository's clippy.toml, never a personal ~/.clippy.toml.
        .env("CLIPPY_CONF_DIR", dir)
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) => {
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            (output.status.code().unwrap_or(-1), text)
        }
        Err(error) => (-1, format!("{program} could not start: {error}")),
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let (code, output) = run(dir, Path::new(""), "git", args);
    if code == 0 {
        Ok(output)
    } else {
        Err(format!("git {}: {}", args.join(" "), output.trim()))
    }
}

/// The package a changed file belongs to: `crates/<dir>/...` names its
/// manifest's package.
fn package_of(worktree: &Path, file: &str) -> Option<String> {
    let rest = file.strip_prefix("crates/")?;
    let dir = rest.split('/').next()?;
    let manifest =
        std::fs::read_to_string(worktree.join("crates").join(dir).join("Cargo.toml")).ok()?;
    PACKAGE_NAME
        .captures(&manifest)
        .map(|captures| captures[1].to_string())
}

/// A test the first commit adds: a Rust `#[test]` in a Cargo package, or a
/// `def test_...` in a Python test file (`test_*.py`, `*_test.py`, ending in
/// `unittest.main()`) run with the runtime's Python.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReproTest {
    Cargo { package: String, name: String },
    Python { file: String, name: String },
}

impl ReproTest {
    /// The package (`python` for a Python test) and the test's name.
    fn label(&self) -> (String, String) {
        match self {
            Self::Cargo { package, name } => (package.clone(), name.clone()),
            Self::Python { file, name } => ("python".to_string(), format!("{file}::{name}")),
        }
    }

    fn run(&self, worktree: &Path, target_dir: &Path) -> (i32, String) {
        match self {
            Self::Cargo { package, name } => run(
                worktree,
                target_dir,
                "cargo",
                &["test", "--locked", "-p", package, "--", name],
            ),
            // `unittest.main()`'s `-k` runs this test alone.
            Self::Python { file, name } => run(
                worktree,
                target_dir,
                "uv",
                &[
                    "run",
                    "--project",
                    "prime-agent-runtime",
                    "python",
                    file,
                    "-k",
                    name,
                ],
            ),
        }
    }

    /// The run passed and ran at least one test.
    fn passed(&self, code: i32, output: &str) -> bool {
        code == 0
            && match self {
                Self::Cargo { .. } => tests_passed(output) > 0,
                Self::Python { .. } => PYTHON_RAN
                    .captures(output)
                    .and_then(|captures| captures[1].parse::<u64>().ok())
                    .is_some_and(|ran| ran > 0),
            }
    }
}

fn is_python_test_file(file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or(file);
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
        && (name.starts_with("test_") || name.ends_with("_test.py"))
}

/// The test functions a commit adds: `(file, name)`, Rust `#[test]`s and
/// Python `def test_...` in test files.
fn added_tests(patch: &str) -> Vec<(String, String)> {
    let mut tests = Vec::new();
    let mut file = String::new();
    let mut waiting = false;
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            file = path.to_string();
            waiting = false;
            continue;
        }
        let Some(added) = line.strip_prefix('+') else {
            continue;
        };
        if is_python_test_file(&file) {
            if let Some(captures) = PYTHON_TEST_FN.captures(added) {
                tests.push((file.clone(), captures[1].to_string()));
            }
        } else if TEST_ATTRIBUTE.is_match(added) {
            waiting = true;
        } else if waiting && let Some(captures) = TEST_FN.captures(added) {
            tests.push((file.clone(), captures[1].to_string()));
            waiting = false;
        }
    }
    tests
}

/// Assertion lines the branch removes and does not add back elsewhere.
fn removed_assertions(patch: &str) -> Vec<String> {
    let mut file = String::new();
    let mut removed: Vec<(String, String)> = Vec::new();
    let mut added: HashSet<String> = HashSet::new();
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("--- a/") {
            file = path.to_string();
        } else if line.starts_with("---") || line.starts_with("+++") {
            // Another header (`--- /dev/null`, `+++ b/...`).
        } else if let Some(text) = line.strip_prefix('-') {
            let extension = Path::new(&file)
                .extension()
                .map(std::ffi::OsStr::to_ascii_lowercase);
            let assertion = match extension.as_ref().and_then(|ext| ext.to_str()) {
                Some("rs") => ASSERTION.is_match(text),
                Some("py") => PYTHON_ASSERTION.is_match(text),
                _ => false,
            };
            if assertion {
                removed.push((file.clone(), text.trim().to_string()));
            }
        } else if let Some(text) = line.strip_prefix('+') {
            added.insert(text.trim().to_string());
        }
    }
    removed
        .into_iter()
        .filter(|(_, text)| !added.contains(text))
        .map(|(file, text)| format!("{file}: {text}"))
        .collect()
}

fn red_kind(output: &str) -> &'static str {
    if output.contains("error[E")
        || output.contains("could not compile")
        || output.contains("SyntaxError")
        || output.contains("ModuleNotFoundError")
        || output.contains("ImportError")
    {
        "compile"
    } else if output.contains("panicked")
        || output.contains("test result: FAILED")
        || output.contains("FAILED (failures")
    {
        "assertion"
    } else if output.contains("FAILED (errors") {
        "error"
    } else {
        "other"
    }
}

fn tests_passed(output: &str) -> u64 {
    PASSED
        .captures_iter(output)
        .filter_map(|captures| captures[1].parse::<u64>().ok())
        .sum()
}

/// Verify the fix on `branch` (cut from `base`) in `worktree`.
#[must_use]
pub fn verify_fix(worktree: &Path, base: &str, branch: &str, target_dir: &Path) -> Verification {
    let mut verification = Verification::default();
    let range = format!("{base}..{branch}");
    let since = format!("{base}...{branch}");
    let log = match git(worktree, &["log", "--reverse", "--format=%h %s", &range]) {
        Ok(log) => log,
        Err(error) => {
            verification.problems.push(error);
            return verification;
        }
    };
    verification.commits = log.lines().map(str::to_string).collect();
    if verification.commits.is_empty() {
        verification
            .problems
            .push("the fixer committed nothing on the branch".to_string());
        return verification;
    }
    verification.diff_stat = git(worktree, &["diff", "--stat", &since])
        .unwrap_or_default()
        .trim_end()
        .to_string();
    let files = git(worktree, &["diff", "--name-only", &since]).unwrap_or_default();
    for file in files.lines() {
        if let Some(package) = package_of(worktree, file)
            && !verification.packages.contains(&package)
        {
            verification.packages.push(package);
        }
    }
    // The runtime's and the bundled skills' Python (a deleted file is not
    // linted).
    let python: Vec<String> = files
        .lines()
        .filter(|file| {
            (file.starts_with("prime-agent-runtime/") || file.starts_with("skills/"))
                && Path::new(file)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
                && worktree.join(file).is_file()
        })
        .map(str::to_string)
        .collect();
    if verification.packages.is_empty() && python.is_empty() {
        verification
            .problems
            .push("no Cargo package or runtime Python changed".to_string());
    }
    let patch = git(worktree, &["diff", "--unified=0", &since]).unwrap_or_default();
    for removed in removed_assertions(&patch) {
        verification
            .problems
            .push(format!("removes an assertion: {removed}"));
    }
    let dirty = git(worktree, &["status", "--porcelain"]).unwrap_or_default();
    if !dirty.trim().is_empty() {
        verification.problems.push(format!(
            "uncommitted changes left in the worktree:\n{}",
            dirty.trim_end()
        ));
    }
    red_green(
        worktree,
        branch,
        target_dir,
        &mut verification,
        dirty.trim().is_empty(),
    );
    verification.gates = run_gates(worktree, target_dir, &verification.packages, &python);
    verification
}

/// The gates on the changed packages (fmt, clippy `-D warnings`, tests)
/// and ruff on the changed Python files.
fn run_gates(
    worktree: &Path,
    target_dir: &Path,
    packages: &[String],
    python: &[String],
) -> Vec<Gate> {
    let mut gates = Vec::new();
    let packages: Vec<&str> = packages
        .iter()
        .flat_map(|package| ["-p", package.as_str()])
        .collect();
    if !packages.is_empty() {
        let commands: [(&str, Vec<&str>); 3] = [
            (
                "fmt",
                [&["fmt"][..], &packages, &["--", "--check"]].concat(),
            ),
            (
                "clippy",
                [
                    &["clippy", "--locked", "--no-deps"][..],
                    &packages,
                    &["--all-targets", "--", "-D", "warnings"],
                ]
                .concat(),
            ),
            ("test", [&["test", "--locked"][..], &packages].concat()),
        ];
        for (name, args) in commands {
            let (code, output) = run(worktree, target_dir, "cargo", &args);
            gates.push(Gate {
                name: name.to_string(),
                command: format!("cargo {}", args.join(" ")),
                passed: code == 0,
                output: tail(&output),
            });
        }
    }
    if !python.is_empty() {
        let args: Vec<&str> = ["run", "--project", "prime-agent-runtime", "ruff", "check"]
            .into_iter()
            .chain(python.iter().map(String::as_str))
            .collect();
        let (code, output) = run(worktree, target_dir, "uv", &args);
        gates.push(Gate {
            name: "ruff".to_string(),
            command: format!("uv {}", args.join(" ")),
            passed: code == 0,
            output: tail(&output),
        });
    }
    gates
}

/// Run the first commit's tests there (they must fail) and at the tip
/// (they must pass). The worktree must be clean to move between them.
fn red_green(
    worktree: &Path,
    branch: &str,
    target_dir: &Path,
    verification: &mut Verification,
    clean: bool,
) {
    let Some(red) = verification
        .commits
        .first()
        .and_then(|commit| commit.split_whitespace().next())
        .map(str::to_string)
    else {
        return;
    };
    if verification.commits.len() < 2 {
        verification.problems.push(
            "the test and the fix are one commit: commit the failing test alone first, then the fix"
                .to_string(),
        );
        return;
    }
    let patch = git(worktree, &["show", "--format=", "--unified=0", &red]).unwrap_or_default();
    let tests: Vec<ReproTest> = added_tests(&patch)
        .into_iter()
        .filter_map(|(file, name)| {
            if is_python_test_file(&file) {
                return Some(ReproTest::Python { file, name });
            }
            Some(ReproTest::Cargo {
                package: package_of(worktree, &file)?,
                name,
            })
        })
        .take(MAX_RED_TESTS)
        .collect();
    if tests.is_empty() {
        verification.problems.push(
            "the first commit adds no test (a #[test] in a Cargo package, or a def test_ in a Python test file): reproduce first, with the failing test alone"
                .to_string(),
        );
        return;
    }
    if !clean {
        return;
    }
    if let Err(error) = git(worktree, &["checkout", "--quiet", "--detach", &red]) {
        verification.problems.push(error);
        return;
    }
    let red_runs: Vec<(i32, String)> = tests
        .iter()
        .map(|test| test.run(worktree, target_dir))
        .collect();
    if let Err(error) = git(worktree, &["checkout", "--quiet", branch]) {
        verification.problems.push(error);
        return;
    }
    for (test, (red_code, red_output)) in tests.into_iter().zip(red_runs) {
        let (green_code, green_output) = test.run(worktree, target_dir);
        let (package, name) = test.label();
        verification.red_green.push(RedGreen {
            red_commit: red.clone(),
            red_failed: red_code != 0,
            red_kind: if red_code == 0 {
                "passed".to_string()
            } else {
                red_kind(&red_output).to_string()
            },
            red_output: tail(&red_output),
            green_passed: test.passed(green_code, &green_output),
            green_output: tail(&green_output),
            package,
            test: name,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn added_tests_are_read_from_the_patch() {
        let patch = "diff --git a/crates/pa-ledger/src/a.rs b/crates/pa-ledger/src/a.rs
--- a/crates/pa-ledger/src/a.rs
+++ b/crates/pa-ledger/src/a.rs
@@ -10,0 +11,9 @@
+    #[test]
+    fn stale_read_after_cargo_fmt_is_keyed() {
+        assert!(true);
+    }
+    #[tokio::test(flavor = \"multi_thread\")]
+    async fn the_async_one() {}
+    fn helper() {}
";
        assert_eq!(
            added_tests(patch),
            [
                (
                    "crates/pa-ledger/src/a.rs".to_string(),
                    "stale_read_after_cargo_fmt_is_keyed".to_string()
                ),
                (
                    "crates/pa-ledger/src/a.rs".to_string(),
                    "the_async_one".to_string()
                ),
            ]
        );
    }

    #[test]
    fn python_tests_are_read_from_test_files_only() {
        let patch = "--- /dev/null
+++ b/prime-agent-runtime/tests/test_subagent_name.py
@@ -0,0 +1,6 @@
+import unittest
+class SubagentName(unittest.TestCase):
+    def test_name_is_the_session_name(self):
+        pass
+    def helper(self):
+        pass
--- a/prime-agent-runtime/src/rlm/__init__.py
+++ b/prime-agent-runtime/src/rlm/__init__.py
@@ -1,0 +2,1 @@
+def test_not_a_test_file(): pass
";
        assert_eq!(
            added_tests(patch),
            [(
                "prime-agent-runtime/tests/test_subagent_name.py".to_string(),
                "test_name_is_the_session_name".to_string()
            )]
        );
        let test = ReproTest::Python {
            file: "t.py".to_string(),
            name: "test_x".to_string(),
        };
        assert!(test.passed(0, "...\n----\nRan 2 tests in 0.001s\n\nOK\n"));
        assert!(!test.passed(0, "Ran 0 tests in 0.000s\n\nNO TESTS RAN\n"));
        assert_eq!(red_kind("FAILED (errors=1)"), "error");
        assert_eq!(
            red_kind("AssertionError: 1 != 2\nFAILED (failures=1)"),
            "assertion"
        );
    }

    #[test]
    fn a_removed_assertion_is_a_problem_unless_it_moved() {
        let patch = "--- a/crates/x/src/lib.rs
+++ b/crates/x/src/lib.rs
@@ -3,2 +3,1 @@
-        assert_eq!(parse(\"a\"), 1);
-        assert!(ok);
+        assert!(ok);
";
        assert_eq!(
            removed_assertions(patch),
            ["crates/x/src/lib.rs: assert_eq!(parse(\"a\"), 1);"]
        );
    }

    #[test]
    fn one_reproduction_is_enough_beside_a_guard_test() {
        let test = |red_failed, green_passed| RedGreen {
            package: "demo".to_string(),
            test: "t".to_string(),
            red_commit: "abc".to_string(),
            red_failed,
            red_kind: String::new(),
            red_output: String::new(),
            green_passed,
            green_output: String::new(),
        };
        let mut verification = Verification {
            commits: vec!["abc test".to_string(), "def fix".to_string()],
            red_green: vec![test(true, true), test(false, true)],
            ..Verification::default()
        };
        assert!(verification.passed());
        verification.red_green = vec![test(false, true), test(false, true)];
        assert!(!verification.passed(), "nothing reproduces the failure");
        verification.red_green = vec![test(true, true), test(false, false)];
        assert!(!verification.passed(), "a guard test broke");
    }

    #[test]
    fn red_runs_are_told_apart() {
        assert_eq!(red_kind("error[E0425]: cannot find function"), "compile");
        assert_eq!(
            red_kind("thread 'x' panicked at src/lib.rs:3:5"),
            "assertion"
        );
        assert_eq!(
            tests_passed("test result: ok. 2 passed; 0 failed\ntest result: ok. 0 passed;"),
            2
        );
    }
}
