//! `flow:` predicates, answered by the codeflow skill's CLI
//! (`uv run --project <codeflow> codeflow cfg <file> <line> --json ...`).
//!
//! - `callers-include: <regex>`: the function around the finding is
//!   reachable from a caller whose name matches (codeflow's `--callers N`
//!   tree, from the language servers).
//! - `held-across: {acquire, across, release?}`: in the function's MIR
//!   graph (`--level mir`), a block at the finding's line whose label
//!   matches `acquire` reaches a block matching `across` along a path with
//!   no block matching `release` (default: a `drop` call or a drop of a
//!   named local). A std guard across an `.await`: acquire `Mutex::lock`,
//!   across `discriminant of Poll`.
//!
//! Flow predicates are expensive (a MIR build, language servers), so only
//! `prime-agent rules check` evaluates them, and only on findings no
//! baseline or override covers, each rule within a time budget. A finding
//! every predicate confirms stays; one a predicate clears is dropped; one
//! that could not be checked (codeflow or the toolchain missing, a syntax
//! graph only, the budget spent) stays as the syntactic match found it, and
//! the check says why.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use crate::finding::Finding;
use crate::rule::{Flow, HeldAcross};

/// Where the codeflow skill lives, overriding `<agent dir>/skills/codeflow`.
pub(crate) const CODEFLOW_DIR_ENV: &str = "PRIME_AGENT_CODEFLOW_DIR";

/// The default `release` of `held-across`: an explicit `drop(..)` call or a
/// drop of a named local (not the awaited future's own `__awaitee`).
const DEFAULT_RELEASE: &str = r"^call (\w+::)*drop\(|^drop [A-Za-z_]";

/// How many caller levels `callers-include` walks by default.
const DEFAULT_DEPTH: u32 = 3;

/// The codeflow CLI.
#[derive(Debug, Clone)]
pub(crate) struct Codeflow {
    project: PathBuf,
    uv: PathBuf,
}

/// `program` on `PATH`.
fn on_path(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
    })
}

impl Codeflow {
    /// The skill under `agent_dir` (or `PRIME_AGENT_CODEFLOW_DIR`), with
    /// `uv` to run it; why not, when either is missing.
    pub(crate) fn locate(agent_dir: &Path) -> Result<Self, String> {
        let project = std::env::var_os(CODEFLOW_DIR_ENV)
            .map_or_else(|| agent_dir.join("skills").join("codeflow"), PathBuf::from);
        if !project.join("pyproject.toml").is_file() {
            return Err(format!(
                "codeflow is not installed at {} (set {CODEFLOW_DIR_ENV})",
                project.display()
            ));
        }
        let uv = on_path("uv").ok_or("`uv` is not on PATH")?;
        Ok(Self { project, uv })
    }

    /// `codeflow cfg <file> <line> --json <extra>` in `root`, killed at
    /// `deadline`; its JSON.
    fn cfg(
        &self,
        root: &Path,
        file: &Path,
        line: usize,
        extra: &[&str],
        deadline: Instant,
    ) -> Result<Value, String> {
        // pa: allow-rule pa-spawn-without-text-busy-retry -- `uv` is found on PATH; this process never writes it
        let mut child = Command::new(&self.uv)
            .arg("run")
            .arg("--quiet")
            .arg("--project")
            .arg(&self.project)
            .arg("codeflow")
            .arg("cfg")
            .arg(file)
            .arg(line.to_string())
            .arg("--json")
            .arg("--root")
            .arg(root)
            .args(extra)
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("cannot run codeflow: {error}"))?;
        let mut stdout = child.stdout.take().ok_or("codeflow has no stdout")?;
        let mut stderr = child.stderr.take().ok_or("codeflow has no stderr")?;
        let out = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            text
        });
        let err = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("the flow budget ran out".to_string());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(error) => return Err(format!("codeflow: {error}")),
            }
        };
        let text = out.join().unwrap_or_default();
        let error_text = err.join().unwrap_or_default();
        if !status.success() {
            let tail: String = error_text
                .lines()
                .last()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect();
            return Err(format!("codeflow failed: {tail}"));
        }
        serde_json::from_str(&text).map_err(|error| format!("codeflow answered no JSON: {error}"))
    }
}

/// What the flow predicates made of one finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Every predicate holds: the finding stays.
    Confirmed,
    /// A predicate does not hold: the finding is dropped.
    Cleared(String),
    /// Not checked (why): the finding stays.
    Unchecked(String),
}

/// Evaluate `flow` on `finding` (in the tree at `root`) by `deadline`.
pub(crate) fn evaluate(
    codeflow: &Codeflow,
    flow: &Flow,
    root: &Path,
    finding: &Finding,
    deadline: Instant,
) -> Verdict {
    let file = root.join(&finding.path);
    if let Some(held) = &flow.held_across {
        let graph = match codeflow.cfg(root, &file, finding.line, &["--level", "mir"], deadline) {
            Ok(value) => value,
            Err(error) => return Verdict::Unchecked(error),
        };
        if graph_is_syntax_only(&graph) {
            return Verdict::Unchecked("codeflow built a syntax graph only (no MIR)".to_string());
        }
        match held_across(&graph["graph"], finding.line, held) {
            Ok(true) => {}
            Ok(false) => return Verdict::Cleared("not held across".to_string()),
            Err(why) => return Verdict::Unchecked(why),
        }
    }
    if let Some(pattern) = &flow.callers_include {
        let depth = flow.depth.unwrap_or(DEFAULT_DEPTH).to_string();
        let answer = match codeflow.cfg(root, &file, finding.line, &["--callers", &depth], deadline)
        {
            Ok(value) => value,
            Err(error) => return Verdict::Unchecked(error),
        };
        let Ok(regex) = Regex::new(pattern) else {
            return Verdict::Unchecked("`callers-include` is not a regex".to_string());
        };
        match callers_include(answer["text"].as_str().unwrap_or_default(), &regex) {
            Some(true) => {}
            Some(false) => return Verdict::Cleared("no matching caller".to_string()),
            None => return Verdict::Unchecked("codeflow reported no caller tree".to_string()),
        }
    }
    Verdict::Confirmed
}

fn graph_is_syntax_only(answer: &Value) -> bool {
    answer["text"]
        .as_str()
        .and_then(|text| text.lines().next())
        .is_some_and(|header| header.contains("syntax only"))
}

/// Whether, in a codeflow graph (`{blocks: [{id, lines, label, succ, cleanup}]}`),
/// an `acquire` block at `line` reaches an `across` block with no `release`
/// block in between (cleanup paths left out).
///
/// # Errors
///
/// The graph has no `acquire` block at `line`, or a pattern is no regex.
pub(crate) fn held_across(graph: &Value, line: usize, spec: &HeldAcross) -> Result<bool, String> {
    let compile = |pattern: &str| Regex::new(pattern).map_err(|error| error.to_string());
    let acquire = compile(&spec.acquire)?;
    let across = compile(&spec.across)?;
    let release = compile(spec.release.as_deref().unwrap_or(DEFAULT_RELEASE))?;
    let blocks: Vec<&Value> = graph["blocks"]
        .as_array()
        .map(|blocks| blocks.iter().collect())
        .unwrap_or_default();
    let label = |block: &Value| block["label"].as_str().unwrap_or_default().to_string();
    let covers = |block: &Value| {
        let lines = block["lines"].as_array();
        let at = |index: usize| {
            lines
                .and_then(|lines| lines.get(index))
                .and_then(Value::as_u64)
                .and_then(|line| usize::try_from(line).ok())
        };
        matches!((at(0), at(1)), (Some(start), Some(end)) if start <= line && line <= end)
    };
    let by_id = |id: u64| {
        blocks
            .iter()
            .copied()
            .find(|block| block["id"].as_u64() == Some(id))
    };
    let starts: Vec<&Value> = blocks
        .iter()
        .copied()
        .filter(|block| acquire.is_match(&label(block)) && covers(block))
        .collect();
    if starts.is_empty() {
        return Err(format!("no block at line {line} matches `acquire`"));
    }
    let successors = |block: &Value| -> Vec<u64> {
        block["succ"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|edge| edge["to"].as_u64())
            .collect()
    };
    for start in starts {
        let mut seen = std::collections::HashSet::new();
        let mut stack = successors(start);
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(block) = by_id(id) else {
                continue;
            };
            if block["cleanup"].as_bool() == Some(true) {
                continue;
            }
            let text = label(block);
            if release.is_match(&text) && !text.contains("__awaitee") {
                continue;
            }
            if across.is_match(&text) {
                return Ok(true);
            }
            stack.extend(successors(block));
        }
    }
    Ok(false)
}

/// Whether codeflow's caller tree (the `[is called by ...]` section of its
/// text) names a caller matching `regex`; `None` when the text has none.
pub(crate) fn callers_include(text: &str, regex: &Regex) -> Option<bool> {
    let mut lines = text
        .lines()
        .skip_while(|line| !line.contains("[is called by"));
    lines.next()?;
    let names: Vec<&str> = lines
        .take_while(|line| !line.trim().is_empty())
        .filter_map(|line| {
            line.trim_start_matches(|c: char| c.is_whitespace() || "│├└─".contains(c))
                .split_whitespace()
                .next()
        })
        .collect();
    Some(names.iter().any(|name| regex.is_match(name)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A guard rule's `held-across`, as `pa-std-guard-across-await` spells it.
    fn guard_spec() -> HeldAcross {
        HeldAcross {
            acquire:
                r"call (\w+::)*(lock|read|write|lock_or_recover|read_or_recover|write_or_recover)\("
                    .to_string(),
            across: r"discriminant of Poll|IntoFuture>::into_future".to_string(),
            release: None,
        }
    }

    fn block(id: u64, lines: [u64; 2], label: &str, succ: &[u64]) -> Value {
        json!({
            "id": id, "lines": lines, "label": label, "cleanup": false,
            "succ": succ.iter().map(|to| json!({"to": to, "label": ""})).collect::<Vec<_>>(),
        })
    }

    // The shapes codeflow's `--level mir` printed for
    // `let guard = m.lock().unwrap(); other().await; drop(guard);` and for
    // the same function with `drop(guard)` before the await (2026-11-20).
    #[test]
    fn a_guard_dropped_before_the_await_is_cleared() {
        let held = json!({"blocks": [
            block(21, [5, 6], "call Mutex::lock(..)", &[1]),
            block(1, [6, 6], "call Result::unwrap(..)", &[2]),
            block(2, [6, 7], "call other(..)", &[3]),
            block(3, [7, 7], "call <{async fn body of other()} as IntoFuture>::into_future(..)", &[4]),
            block(4, [7, 7], "switch on _12 (discriminant of Poll<()>)", &[5]),
            block(5, [8, 8], "call drop(..)", &[]),
        ]});
        assert_eq!(held_across(&held, 6, &guard_spec()), Ok(true));
        let released = json!({"blocks": [
            block(21, [11, 12], "call Mutex::lock(..)", &[1]),
            block(1, [12, 12], "call Result::unwrap(..)", &[3]),
            block(3, [13, 14], "call drop(..)", &[4]),
            block(4, [15, 15], "call other(..)", &[5]),
            block(5, [15, 15], "switch on _16 (discriminant of Poll<()>)", &[6]),
            block(6, [15, 15], "drop __awaitee", &[]),
        ]});
        assert_eq!(held_across(&released, 12, &guard_spec()), Ok(false));
        assert!(held_across(&released, 40, &guard_spec()).is_err());
    }

    #[test]
    fn the_caller_tree_is_read_from_codeflows_text() {
        let text = "helper  a.py:1   [is called by, depth 2, python]\n└─ main  a.py:4  (at lines 5, 7)\n   └─ serve  b.py:9\n\nhelper  a.py:1   [control flow, 2 blocks, ast]\n";
        assert_eq!(
            callers_include(text, &Regex::new("^serve$").expect("regex")),
            Some(true)
        );
        assert_eq!(
            callers_include(text, &Regex::new("^paint$").expect("regex")),
            Some(false)
        );
        assert_eq!(
            callers_include(
                "f  a.py:1   [control flow]\n",
                &Regex::new("x").expect("regex")
            ),
            None
        );
    }
}
