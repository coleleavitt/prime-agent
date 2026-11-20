//! `prime-agent rules`: check the tree, self-test, list, and write
//! baselines. `pa-cli` dispatches here with the process's stdout/stderr.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::baseline::{BASELINES_DIR, baseline_path, render};
use crate::finding::Finding;
use crate::lifecycle::ChangedBy;
use crate::rule::{Action, LifecycleState, Scope};
use crate::scan::{is_skipped, scan_text, scan_tree, tree_files};
use crate::store::{RuleSet, Sources, project_rules_dir, user_rules_dir};

/// The command's usage line.
pub const RULES_USAGE: &str =
    "rules <check|self-test|list|baseline|promote|retire> [options] [paths... | id]";
/// The one-line summary.
pub const RULES_SUMMARY: &str =
    "Check the tree against the project's rules, self-test and list them";
/// The help description.
pub const RULES_DESCRIPTION: &str = "Rules are YAML documents in .prime/rules/ (project) and <agent dir>/rules/ \
(user): a tree-sitter query with where predicates, or a regex, proved by its own bad/good examples. \
`check` self-tests every rule, then runs the code rules over the tree (gitignore respected, target/ \
skipped, test files only for rules that ask for them) and prints `path:line:col rule-id message`; it \
exits 1 on a rule that fails to load or its self-test and on any refusing finding not covered by a \
baseline (.prime/rules/baselines/<id>.txt) or an in-code `pa: allow-rule <id> -- <reason>`. \
`baseline` rewrites the project rules' baselines from the current tree (syntactic matches; flow \
predicates are not applied). A rule's `flow:` predicates (codeflow) run only here, on findings no \
baseline or override covers, within the `rules.flowBudgetSecs` budget per rule; findings they could not \
check stay. `promote <id>` enforces a draft and `retire <id> --reason <why>` retires a rule, recorded in \
<agent dir>/rules/lifecycle.json (never in the rule file); `list` shows each rule's state and counts. \
Built-in rules (pa-bash's guards, pa-guards' checks) are listed with origin `builtin`.";
/// The options help.
pub const RULES_OPTIONS: &[&str] = &[
    "--changed               check only files changed against HEAD (and untracked ones)",
    "--json                  print JSON",
    "--with-user             also run the user's rules (default: the project's only)",
    "--commit-message <file> also run the commit rules over a commit message",
    "--root <dir>            the tree root (default: the current directory)",
    "--no-flow               check: skip the rules' codeflow flow predicates",
    "--flow-budget <secs>    check: codeflow time per rule (default: rules.flowBudgetSecs, 120)",
    "--reason <why>          promote/retire: why (required to retire)",
];
/// Examples.
pub const RULES_EXAMPLES: &[&str] = &[
    "rules check",
    "rules check --changed",
    "rules check crates/pa-core --json",
    "rules self-test",
    "rules list",
    "rules baseline pa-lock-unwrap-outside-tests",
    "rules promote my-draft-rule",
    "rules retire pa-bash-sleep --reason \"the polling loops here are bounded\"",
];

#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent command-line flags"
)]
struct Options {
    changed: bool,
    json: bool,
    with_user: bool,
    commit_message: Option<PathBuf>,
    root: Option<PathBuf>,
    paths: Vec<PathBuf>,
    no_flow: bool,
    flow_budget: Option<u64>,
    reason: Option<String>,
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--changed" => options.changed = true,
            "--json" => options.json = true,
            "--with-user" => options.with_user = true,
            "--commit-message" => {
                let file = args.next().ok_or("--commit-message needs a file")?;
                options.commit_message = Some(PathBuf::from(file));
            }
            "--root" => {
                let dir = args.next().ok_or("--root needs a directory")?;
                options.root = Some(PathBuf::from(dir));
            }
            "--no-flow" => options.no_flow = true,
            "--flow-budget" => {
                let secs = args.next().ok_or("--flow-budget needs seconds")?;
                options.flow_budget =
                    Some(secs.parse().map_err(|_| {
                        format!("--flow-budget: `{secs}` is not a number of seconds")
                    })?);
            }
            "--reason" => {
                let reason = args.next().ok_or("--reason needs text")?;
                options.reason = Some(reason.clone());
            }
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            path => options.paths.push(PathBuf::from(path)),
        }
    }
    Ok(options)
}

/// Run `prime-agent rules <args>`; returns the exit code (0 clean, 1
/// findings or broken rules, 2 usage).
pub fn run(
    args: &[String],
    cwd: &Path,
    agent_dir: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let Some((subcommand, rest)) = args.split_first() else {
        let _ = writeln!(err, "Usage: prime-agent {RULES_USAGE}");
        return 2;
    };
    let options = match parse_options(rest) {
        Ok(options) => options,
        Err(message) => {
            let _ = writeln!(err, "prime-agent rules: {message}");
            return 2;
        }
    };
    let root = options
        .root
        .clone()
        .map_or_else(|| cwd.to_path_buf(), |root| cwd.join(root));
    let sources = |with_user: bool| Sources {
        user_dir: with_user.then(|| user_rules_dir(agent_dir)),
        project_dir: Some(project_rules_dir(&root)),
        // The user runs this on their own tree.
        project_trusted: true,
        agent_dir: Some(agent_dir.to_path_buf()),
        builtins: true,
    };
    let result = match subcommand.as_str() {
        "check" => check(
            &options,
            &root,
            agent_dir,
            &RuleSet::load(&sources(options.with_user)),
            out,
            err,
        ),
        "self-test" => self_test(&options, &RuleSet::load(&sources(true)), out, err),
        "list" => list(&options, agent_dir, &RuleSet::load(&sources(true)), out),
        "baseline" => baseline(&options, &root, &RuleSet::load(&sources(false)), out, err),
        "promote" | "retire" => change(
            subcommand,
            &options,
            agent_dir,
            &RuleSet::load(&sources(true)),
            out,
            err,
        ),
        other => {
            let _ = writeln!(
                err,
                "prime-agent rules: unknown subcommand `{other}` (check, self-test, list, baseline, promote, retire)"
            );
            return 2;
        }
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(err, "prime-agent rules: {error}");
            1
        }
    }
}

fn print_errors(set: &RuleSet, err: &mut dyn Write) -> std::io::Result<()> {
    for error in &set.errors {
        writeln!(err, "rule error: {error}")?;
    }
    Ok(())
}

/// The files changed against HEAD and the untracked ones, under `root`.
fn changed_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for args in [
        &["diff", "--name-only", "--relative", "HEAD", "--"][..],
        &["ls-files", "--others", "--exclude-standard"][..],
    ] {
        // pa: allow-rule pa-test-git-without-isolation -- reads the user's own repository, as their git would
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()?;
        if !output.status.success() {
            return Err(std::io::Error::other(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        files.extend(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|line| !line.is_empty())
                .map(|line| root.join(line))
                .filter(|path| path.is_file() && !is_skipped(root, path)),
        );
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// `promote <id>` / `retire <id> --reason <why>`.
fn change(
    subcommand: &str,
    options: &Options,
    agent_dir: &Path,
    set: &RuleSet,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::io::Result<i32> {
    let [id] = options.paths.as_slice() else {
        writeln!(err, "prime-agent rules {subcommand}: name one rule id")?;
        return Ok(2);
    };
    let to = if subcommand == "promote" {
        LifecycleState::Enforced
    } else {
        LifecycleState::Retired
    };
    let reply = crate::requests::change_state(
        set,
        agent_dir,
        &json!({"id": id.display().to_string(), "reason": options.reason}),
        to,
        ChangedBy::User,
    );
    if let Some(error) = reply.get("error").and_then(serde_json::Value::as_str) {
        writeln!(err, "prime-agent rules {subcommand}: {error}")?;
        return Ok(1);
    }
    writeln!(
        out,
        "{}: {} -> {} ({} hits, {} overrides since the last change)",
        reply["id"].as_str().unwrap_or_default(),
        reply["from"].as_str().unwrap_or_default(),
        reply["to"].as_str().unwrap_or_default(),
        reply["counts"]["hits"],
        reply["counts"]["overrides"]
    )?;
    Ok(0)
}

/// Apply the `flow:` predicates of `set`'s rules to `report`'s findings
/// (each rule within the budget); one note per rule that had any.
fn apply_flow(
    options: &Options,
    root: &Path,
    agent_dir: &Path,
    set: &RuleSet,
    report: &mut crate::scan::ScanReport,
) -> Vec<String> {
    let flows: Vec<(&str, &crate::rule::Flow)> = set
        .rules
        .iter()
        .filter_map(|loaded| Some((loaded.rule.id.as_str(), loaded.rule.flow.as_ref()?)))
        .collect();
    let mut notes = Vec::new();
    for (id, flow_spec) in flows {
        let candidates = report
            .findings
            .iter()
            .filter(|finding| finding.rule_id == id)
            .count();
        if candidates == 0 {
            continue;
        }
        if options.no_flow {
            notes.push(format!(
                "flow: {id}: {candidates} findings not flow-checked (--no-flow)"
            ));
            continue;
        }
        let codeflow = match crate::flow::Codeflow::locate(agent_dir) {
            Ok(codeflow) => codeflow,
            Err(why) => {
                notes.push(format!(
                    "flow: {id}: {candidates} findings not flow-checked: {why}"
                ));
                continue;
            }
        };
        let budget = options.flow_budget.unwrap_or_else(|| {
            crate::settings::RulesSettings::load(root, agent_dir).flow_budget_secs
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(budget);
        let (mut cleared, mut unchecked) = (0usize, Vec::new());
        report.findings.retain(|finding| {
            if finding.rule_id != id {
                return true;
            }
            match crate::flow::evaluate(&codeflow, flow_spec, root, finding, deadline) {
                crate::flow::Verdict::Confirmed => true,
                crate::flow::Verdict::Cleared(_) => {
                    cleared += 1;
                    false
                }
                crate::flow::Verdict::Unchecked(why) => {
                    unchecked.push(why);
                    true
                }
            }
        });
        let mut note = format!("flow: {id}: {candidates} findings checked, {cleared} cleared");
        if let Some(first) = unchecked.first() {
            let _ = write!(note, ", {} not checked ({first})", unchecked.len());
        }
        notes.push(note);
    }
    notes
}

fn check(
    options: &Options,
    root: &Path,
    agent_dir: &Path,
    set: &RuleSet,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::io::Result<i32> {
    print_errors(set, err)?;
    let files = if options.changed {
        let changed = changed_files(root)?;
        if options.paths.is_empty() {
            changed
        } else {
            let narrowed = tree_files(root, &options.paths);
            changed
                .into_iter()
                .filter(|file| narrowed.contains(file))
                .collect()
        }
    } else {
        tree_files(root, &options.paths)
    };
    let mut report = scan_tree(set, root, &files);
    let flow_notes = apply_flow(options, root, agent_dir, set, &mut report);
    if let Some(message_file) = &options.commit_message {
        let text = std::fs::read_to_string(root.join(message_file))?;
        let label = message_file.display().to_string();
        let outcome = scan_text(set, Scope::Commit, &text, &label, |_| true);
        report.findings.extend(outcome.kept);
        report.overridden.extend(outcome.suppressed);
    }
    let refusing = report
        .findings
        .iter()
        .filter(|finding| finding.action == Action::Refuse)
        .count();
    let failed = refusing > 0 || !set.errors.is_empty();
    if options.json {
        let value = json!({
            "findings": report.findings.iter().map(Finding::to_json).collect::<Vec<_>>(),
            "overridden": report.overridden.iter().map(|(finding, reason)| {
                let mut value = finding.to_json();
                value["reason"] = json!(reason);
                value
            }).collect::<Vec<_>>(),
            "baselined": report.baselined.len(),
            "files": report.files,
            "rules": set.rules.len(),
            "errors": set.errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "flow": flow_notes,
            "ok": !failed,
        });
        writeln!(out, "{value:#}")?;
    } else {
        for finding in &report.findings {
            writeln!(out, "{}", finding.line_text())?;
        }
        for note in &flow_notes {
            writeln!(err, "{note}")?;
        }
        writeln!(
            err,
            "rules: {} rules, {} files, {} findings ({refusing} refusing), {} baselined, {} overridden{}",
            set.rules.len(),
            report.files,
            report.findings.len(),
            report.baselined.len(),
            report.overridden.len(),
            if set.errors.is_empty() {
                String::new()
            } else {
                format!(", {} rule errors", set.errors.len())
            }
        )?;
    }
    Ok(i32::from(failed))
}

fn self_test(
    options: &Options,
    set: &RuleSet,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::io::Result<i32> {
    // Loading self-tests every rule: the failures are the set's errors.
    if options.json {
        let value = json!({
            "passed": set.rules.iter().map(|loaded| loaded.rule.id.clone()).collect::<Vec<_>>(),
            "errors": set.errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
        });
        writeln!(out, "{value:#}")?;
    } else {
        for loaded in &set.rules {
            writeln!(
                out,
                "ok   {} ({} bad, {} good)",
                loaded.rule.id,
                loaded.rule.bad.len(),
                loaded.rule.good.len()
            )?;
        }
        print_errors(set, err)?;
    }
    Ok(i32::from(!set.errors.is_empty()))
}

fn list(
    options: &Options,
    agent_dir: &Path,
    set: &RuleSet,
    out: &mut dyn Write,
) -> std::io::Result<i32> {
    let counts = crate::stats::read(agent_dir);
    let records = crate::lifecycle::read(agent_dir);
    if options.json {
        let rules: Vec<_> = set
            .rules
            .iter()
            .map(|loaded| {
                let mut value = crate::requests::rule_summary(loaded);
                value["stats"] = json!(counts.rules.get(&loaded.rule.id));
                value["lifecycle"] = json!(records.record(&loaded.rule));
                value
            })
            .collect();
        let value = json!({
            "rules": rules,
            "errors": set.errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
        });
        writeln!(out, "{value:#}")?;
        return Ok(0);
    }
    for loaded in &set.rules {
        let rule = &loaded.rule;
        let own = counts.rules.get(&rule.id).cloned().unwrap_or_default();
        // Where the state comes from: the YAML, or a recorded change.
        let since = records
            .record(rule)
            .and_then(|record| record.history.last())
            .map_or_else(
                || "yaml".to_string(),
                |last| {
                    format!(
                        "{} {}",
                        serde_json::to_value(last.by)
                            .ok()
                            .and_then(|by| by.as_str().map(str::to_string))
                            .unwrap_or_default(),
                        crate::lifecycle::date(last.at_ms)
                    )
                },
            );
        writeln!(
            out,
            "{:<44} {:<12} {:<7} {:<9} {:<16} {:>5} {:>5} {:<8} {}",
            rule.id,
            rule.scope.name(),
            loaded.action.map_or("off", Action::name),
            loaded.state.name(),
            since,
            own.hits,
            own.overrides,
            rule.origin.name(),
            rule.file
                .as_deref()
                .map_or_else(String::new, |file| file.display().to_string())
        )?;
    }
    for error in &set.errors {
        writeln!(out, "error: {error}")?;
    }
    Ok(0)
}

fn baseline(
    options: &Options,
    root: &Path,
    set: &RuleSet,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::io::Result<i32> {
    print_errors(set, err)?;
    let wanted: Vec<String> = options
        .paths
        .iter()
        .map(|id| id.display().to_string())
        .collect();
    let selected: Vec<_> = set
        .rules
        .iter()
        .filter(|loaded| loaded.rule.scope == Scope::Code)
        .filter(|loaded| wanted.is_empty() || wanted.contains(&loaded.rule.id))
        .cloned()
        .collect();
    if let Some(missing) = wanted
        .iter()
        .find(|id| !selected.iter().any(|l| &l.rule.id == *id))
    {
        writeln!(err, "prime-agent rules: no project code rule `{missing}`")?;
        return Ok(2);
    }
    // The tree as it is, with no baselines applied.
    let unbaselined =
        RuleSet::from_rules(selected.iter().map(|loaded| loaded.rule.clone()).collect());
    let report = scan_tree(&unbaselined, root, &tree_files(root, &[]));
    let mut by_rule: HashMap<&str, Vec<&Finding>> = HashMap::new();
    for finding in &report.findings {
        by_rule
            .entry(finding.rule_id.as_str())
            .or_default()
            .push(finding);
    }
    for loaded in &selected {
        let Some(dir) = loaded.rule.file.as_deref().and_then(Path::parent) else {
            continue;
        };
        let findings = by_rule.remove(loaded.rule.id.as_str()).unwrap_or_default();
        let file = baseline_path(dir, &loaded.rule.id);
        if findings.is_empty() {
            if file.exists() {
                std::fs::remove_file(&file)?;
            }
            writeln!(out, "{}: no findings, no baseline", loaded.rule.id)?;
            continue;
        }
        std::fs::create_dir_all(dir.join(BASELINES_DIR))?;
        std::fs::write(&file, render(&loaded.rule.id, &findings))?;
        writeln!(
            out,
            "{}: {} findings -> {}",
            loaded.rule.id,
            findings.len(),
            file.display()
        )?;
    }
    Ok(0)
}
