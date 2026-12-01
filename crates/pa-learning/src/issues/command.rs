//! `prime-agent learning issues | show <id> | fix <id> | accept <id> |
//! reject <id> --reason ...`: the self-repair loop's commands. `issues`
//! runs the consolidation pass first, so the list is current.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::{
    FixAttempt,
    FixOptions,
    GitAncestry,
    Issue,
    IssueStatus,
    Verification,
    WorktreeFixerHost,
    accept_issue,
    consolidate,
    find_issue,
    fix_issue,
    list_issues,
    reject_issue,
};
use crate::command::{
    LearningCommandIo,
    LearningCommandOutcome,
    LearningOutcome,
    LearningRunReport,
    LearningSubcommand,
};

/// The `learning` subcommands this module answers.
pub const ISSUE_SUBCOMMANDS: &[&str] = &[
    "issues",
    "consolidate",
    "show",
    "fix",
    "accept",
    "reject",
    "lessons",
];

/// Where the commands run.
#[derive(Debug, Clone)]
pub struct IssueCommandContext {
    pub agent_dir: PathBuf,
    pub cwd: PathBuf,
    /// This prime-agent binary (the fixer session runs it).
    pub exe: PathBuf,
    /// Where this build keeps a project's memory (`learning lessons`).
    pub project_memory: crate::lessons::ProjectMemory,
}

fn iso(io: &dyn LearningCommandIo) -> String {
    pa_ledger::iso_from_millis(io.now())
}

fn outcome(subcommand: LearningSubcommand, ok: bool) -> LearningCommandOutcome {
    LearningCommandOutcome {
        exit_code: i32::from(!ok),
        report: Some(LearningRunReport {
            subcommand,
            outcome: if ok {
                LearningOutcome::Reported
            } else {
                LearningOutcome::Failed
            },
            days: 0,
            sealed: 0,
            backfill: false,
        }),
    }
}

fn usage_error(
    io: &mut dyn LearningCommandIo,
    message: &str,
    usage: &str,
) -> LearningCommandOutcome {
    io.stderr(&format!("Error: {message}"));
    io.stderr(&format!("Usage: prime-agent learning {usage}"));
    LearningCommandOutcome {
        exit_code: 1,
        report: None,
    }
}

/// Run `learning <subcommand> ...` (`args` starts at the subcommand).
pub fn run_issue_command(
    args: &[String],
    context: &IssueCommandContext,
    io: &mut dyn LearningCommandIo,
) -> LearningCommandOutcome {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("issues") => run_list(rest, context, io),
        Some("consolidate") => run_consolidate(rest, context, io),
        Some("show") => run_show(rest, context, io),
        Some("fix") => run_fix(rest, context, io),
        Some("accept") => run_accept(rest, context, io),
        Some("reject") => run_reject(rest, context, io),
        Some("lessons") => crate::lessons::command::run_lessons(rest, context, io),
        _ => usage_error(
            io,
            "unknown issue command",
            "issues | consolidate [--lessons] | show <id> | fix <id> [--background] | accept <id> [--install] | reject <id> --reason <text> | lessons [--json]",
        ),
    }
}

/// `learning consolidate`: one consolidation pass, for a routine. Prints
/// what changed, or `NOTHING` when nothing did (an only-if-found routine
/// then keeps no result and notifies no one).
fn run_consolidate(
    args: &[String],
    context: &IssueCommandContext,
    io: &mut dyn LearningCommandIo,
) -> LearningCommandOutcome {
    let lessons = args.iter().any(|arg| arg == "--lessons");
    let report = match consolidate(&context.agent_dir, &iso(io), &GitAncestry::default()) {
        Ok(report) => report,
        Err(error) => {
            io.stderr(&format!(
                "Error: the consolidation pass could not save an issue: {error}"
            ));
            return outcome(LearningSubcommand::Issues, false);
        }
    };
    let issues = list_issues(&context.agent_dir);
    let key_of = |id: &String| {
        issues
            .iter()
            .find(|issue| &issue.id == id)
            .map_or_else(|| id.clone(), |issue| format!("{id} ({})", issue.key))
    };
    let lines: Vec<String> = [
        ("New issue", &report.opened),
        ("Came back after a fix", &report.reopened),
        ("Closed (fix confirmed)", &report.closed),
    ]
    .into_iter()
    .flat_map(|(label, ids)| ids.iter().map(move |id| (label, id)))
    .map(|(label, id)| format!("{label}: {}", key_of(id)))
    .collect();
    let mut lines = lines;
    if !lines.is_empty() {
        lines.push(
            "prime-agent learning issues lists them; learning fix <id> starts a fixer.".to_string(),
        );
    }
    if lessons {
        let env =
            crate::lessons::LessonEnv::from_environment(&context.agent_dir, context.project_memory);
        match crate::lessons::consolidate_lessons(&env, &iso(io)) {
            Ok(report) => {
                let learned = [
                    ("Project fact", &report.facts),
                    ("rust-lessons line", &report.skill),
                    ("Draft rule", &report.rules),
                    ("Proposal to your skill", &report.proposed),
                ];
                for (label, keys) in learned {
                    for key in keys {
                        lines.push(format!("{label}: {key}"));
                    }
                }
                for error in &report.errors {
                    io.stderr(&format!("lessons: {error}"));
                }
            }
            Err(error) => io.stderr(&format!("Error: the lessons pass could not run: {error}")),
        }
    }
    if lines.is_empty() {
        io.stdout(pa_core::routines::NOTHING);
    } else {
        for line in &lines {
            io.stdout(line);
        }
    }
    outcome(LearningSubcommand::Issues, true)
}

fn run_list(
    args: &[String],
    context: &IssueCommandContext,
    io: &mut dyn LearningCommandIo,
) -> LearningCommandOutcome {
    let mut all = false;
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--all" | "-a" => all = true,
            "--json" => json = true,
            other => {
                return usage_error(
                    io,
                    &format!("unknown option {other}"),
                    "issues [--all] [--json]",
                );
            }
        }
    }
    let now = iso(io);
    let report = match consolidate(&context.agent_dir, &now, &GitAncestry::default()) {
        Ok(report) => report,
        Err(error) => {
            io.stderr(&format!(
                "Error: the consolidation pass could not save an issue: {error}"
            ));
            return outcome(LearningSubcommand::Issues, false);
        }
    };
    let issues: Vec<Issue> = list_issues(&context.agent_dir)
        .into_iter()
        .filter(|issue| all || issue.status != IssueStatus::Closed)
        .collect();
    if json {
        io.stdout(&serde_json::to_string_pretty(&issues).unwrap_or_default());
        return outcome(LearningSubcommand::Issues, true);
    }
    let changes: Vec<String> = [
        ("opened", &report.opened),
        ("updated", &report.updated),
        ("closed", &report.closed),
        ("reopened", &report.reopened),
    ]
    .into_iter()
    .filter(|(_, ids)| !ids.is_empty())
    .map(|(label, ids)| format!("{label} {}", ids.join(", ")))
    .collect();
    if !changes.is_empty() {
        io.stdout(&format!("Consolidated: {}.", changes.join("; ")));
    }
    if issues.is_empty() {
        io.stdout("No issues: no key that is the harness's fault or fixable in code recurs in two sessions.");
        return outcome(LearningSubcommand::Issues, true);
    }
    io.stdout(&format!(
        "{:<9} {:<10} {:<9} {:>8}  KEY",
        "ID", "STATUS", "CLASS", "SESSIONS"
    ));
    for issue in &issues {
        let class = match issue.class {
            super::IssueClass::Harness => "harness",
            super::IssueClass::Code => "code",
        };
        io.stdout(&format!(
            "{:<9} {:<10} {:<9} {:>8}  {}",
            issue.id,
            issue.status.as_str(),
            class,
            issue.sessions.len(),
            issue.key
        ));
    }
    io.stdout("Details: prime-agent learning show <id>. A fixer: prime-agent learning fix <id>.");
    outcome(LearningSubcommand::Issues, true)
}

fn indent(text: &str, prefix: &str) -> String {
    text.lines()
        .map(|line| format!("{prefix}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn describe_verification(text: &mut String, verification: &Verification) {
    let _ = writeln!(text, "    commits:");
    for commit in &verification.commits {
        let _ = writeln!(text, "      {commit}");
    }
    if !verification.diff_stat.is_empty() {
        let _ = writeln!(
            text,
            "    diff stat:\n{}",
            indent(&verification.diff_stat, "      ")
        );
    }
    if !verification.packages.is_empty() {
        let _ = writeln!(text, "    packages: {}", verification.packages.join(", "));
    }
    for test in &verification.red_green {
        let _ = writeln!(
            text,
            "    test {} ({}): {} at {}, {} at the tip",
            test.test,
            test.package,
            if test.red_failed {
                format!("red ({})", test.red_kind)
            } else {
                "NOT red (it passed)".to_string()
            },
            test.red_commit,
            if test.green_passed {
                "green"
            } else {
                "NOT green"
            }
        );
    }
    for gate in &verification.gates {
        let _ = writeln!(
            text,
            "    gate {}: {} ({})",
            gate.name,
            if gate.passed { "passed" } else { "FAILED" },
            gate.command
        );
        if !gate.passed {
            let _ = writeln!(text, "{}", indent(gate.output.trim_end(), "      | "));
        }
    }
    for problem in &verification.problems {
        let _ = writeln!(text, "    problem: {problem}");
    }
    let _ = writeln!(
        text,
        "    verified: {}",
        if verification.passed() { "yes" } else { "no" }
    );
}

/// One fix attempt: where it ran, how the fixer ended, what the verifier
/// found, and the fixer's report.
fn describe_attempt(text: &mut String, attempt: &FixAttempt) {
    let _ = writeln!(
        text,
        "\nFix {} (from {}) in {}",
        attempt.branch,
        attempt.base,
        attempt.worktree.display()
    );
    let _ = writeln!(
        text,
        "    started {}, finished {}, fixer exit {}",
        attempt.started_at,
        attempt.finished_at.as_deref().unwrap_or("-"),
        attempt
            .exit
            .map_or_else(|| "-".to_string(), |exit| exit.to_string())
    );
    if let Some(verification) = &attempt.verification {
        describe_verification(text, verification);
    }
    if let Some(output) = &attempt.output_file {
        let _ = writeln!(text, "    fixer output: {}", output.display());
    }
    if !attempt.summary.is_empty() {
        let _ = writeln!(
            text,
            "    fixer report:\n{}",
            indent(attempt.summary.trim(), "      ")
        );
    }
}

/// The issue as `show` prints it.
#[must_use]
pub fn describe_issue(issue: &Issue) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "Issue {}: {}", issue.id, issue.key);
    let _ = writeln!(text, "  status: {}", issue.status.as_str());
    let _ = writeln!(
        text,
        "  class: {} ({})",
        issue.class.label(),
        issue.class_reason
    );
    let _ = writeln!(text, "  kind: {}", issue.kind);
    let _ = writeln!(
        text,
        "  met in {} sessions, {} failed runs; opened {}, updated {}",
        issue.sessions.len(),
        issue.occurrences,
        issue.opened_at,
        issue.updated_at
    );
    let _ = writeln!(text, "\nEvidence (newest first):");
    for evidence in issue.evidence.iter().rev().take(3) {
        let _ = writeln!(
            text,
            "  session {} in {} on {}{} ({} failed runs, {})",
            evidence.session,
            evidence.project,
            evidence.build.version,
            evidence
                .build
                .commit
                .as_deref()
                .map_or_else(String::new, |commit| format!(
                    " {}",
                    &commit[..commit.len().min(12)]
                )),
            evidence.failed_runs,
            evidence.at
        );
        let _ = writeln!(text, "{}", indent(evidence.excerpt.trim(), "    | "));
        for hunk in &evidence.fix {
            let _ = writeln!(text, "    fixed in that session by {}:", hunk.path);
            let _ = writeln!(text, "{}", indent(hunk.diff.trim_end(), "      "));
        }
    }
    for attempt in &issue.attempts {
        describe_attempt(&mut text, attempt);
    }
    for review in &issue.reviews {
        let _ = writeln!(
            text,
            "\nReview of {}: {:?}{} ({})",
            review.branch,
            review.verdict,
            review
                .reason
                .as_deref()
                .map_or_else(String::new, |reason| format!(": {reason}")),
            review.at
        );
    }
    if let Some(merged) = &issue.merged {
        let _ = writeln!(
            text,
            "\nMerged into {} at {} ({})",
            merged.base, merged.commit, merged.at
        );
        if let Some(outcome) = &issue.outcome {
            let _ = writeln!(
                text,
                "  after the fix: {} clean sessions, {} recurrences; before it: {} of {} sessions met the key",
                outcome.clean_sessions.len(),
                outcome.recurrences.len(),
                outcome.before_hits,
                outcome.before_sessions
            );
        }
    }
    let _ = writeln!(text, "\nHistory:");
    for entry in &issue.log {
        let _ = writeln!(text, "  {}  {}", entry.at, entry.text);
    }
    text.trim_end().to_string()
}

fn run_show(
    args: &[String],
    context: &IssueCommandContext,
    io: &mut dyn LearningCommandIo,
) -> LearningCommandOutcome {
    let json = args.iter().any(|arg| arg == "--json");
    let ids: Vec<&String> = args.iter().filter(|arg| !arg.starts_with('-')).collect();
    let [id] = ids.as_slice() else {
        return usage_error(io, "show needs one issue id", "show <id> [--json]");
    };
    match find_issue(&context.agent_dir, id) {
        Ok(issue) => {
            if json {
                io.stdout(&serde_json::to_string_pretty(&issue).unwrap_or_default());
            } else {
                io.stdout(&describe_issue(&issue));
            }
            outcome(LearningSubcommand::Show, true)
        }
        Err(error) => {
            io.stderr(&format!("Error: {error}"));
            outcome(LearningSubcommand::Show, false)
        }
    }
}

/// `--name value` / `--name=value`.
fn take_option(args: &[String], index: &mut usize, name: &str) -> Option<Result<String, String>> {
    let arg = &args[*index];
    if arg == name {
        *index += 1;
        return Some(
            args.get(*index)
                .filter(|value| !value.starts_with("--"))
                .cloned()
                .ok_or_else(|| format!("{name} needs a value")),
        );
    }
    arg.strip_prefix(&format!("{name}="))
        .map(|value| Ok(value.to_string()))
}

const FIX_USAGE: &str = "fix <id> [--background] [--repo <dir>] [--base <branch>] [--worktree <dir>] [--target-dir <dir>] [--model <id>] [--thinking <level>] [--force]";

fn run_fix(
    args: &[String],
    context: &IssueCommandContext,
    io: &mut dyn LearningCommandIo,
) -> LearningCommandOutcome {
    let mut options = FixOptions::default();
    let mut background = false;
    let mut id: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let mut matched = false;
        for name in [
            "--repo",
            "--base",
            "--worktree",
            "--target-dir",
            "--model",
            "--thinking",
        ] {
            let Some(value) = take_option(args, &mut index, name) else {
                continue;
            };
            let value = match value {
                Ok(value) => value,
                Err(error) => return usage_error(io, &error, FIX_USAGE),
            };
            match name {
                "--repo" => options.repo = Some(PathBuf::from(value)),
                "--base" => options.base = Some(value),
                "--worktree" => options.worktree = Some(PathBuf::from(value)),
                "--target-dir" => options.target_dir = Some(PathBuf::from(value)),
                "--model" => options.model = Some(value),
                _ => options.thinking = Some(value),
            }
            matched = true;
            break;
        }
        if !matched {
            match args[index].as_str() {
                "--force" => options.force = true,
                "--background" => background = true,
                other if other.starts_with('-') => {
                    return usage_error(io, &format!("unknown option {other}"), FIX_USAGE);
                }
                other if id.is_none() => id = Some(other.to_string()),
                other => {
                    return usage_error(io, &format!("unexpected argument {other}"), FIX_USAGE);
                }
            }
        }
        index += 1;
    }
    let Some(id) = id else {
        return usage_error(io, "fix needs an issue id", FIX_USAGE);
    };
    if background {
        return run_fix_in_background(args, &id, context, io);
    }
    let host = WorktreeFixerHost {
        agent_dir: context.agent_dir.clone(),
        exe: context.exe.clone(),
    };
    io.stdout(&format!(
        "Starting a fixer for {id}; it runs until it finishes (at most 30 minutes)."
    ));
    let clock = || pa_ledger::now_iso();
    match fix_issue(
        &context.agent_dir,
        &context.cwd,
        &id,
        &options,
        &host,
        &clock,
    ) {
        Ok(issue) => {
            report_fix(io, &issue);
            outcome(LearningSubcommand::Fix, true)
        }
        Err(error) => {
            io.stderr(&format!("Error: {error}"));
            if let Ok(issue) = find_issue(&context.agent_dir, &id) {
                report_fix(io, &issue);
            }
            outcome(LearningSubcommand::Fix, false)
        }
    }
}

fn report_fix(io: &mut dyn LearningCommandIo, issue: &Issue) {
    let Some(attempt) = issue.latest_attempt() else {
        return;
    };
    let mut text = format!("Issue {} is {}.", issue.id, issue.status.as_str());
    describe_attempt(&mut text, attempt);
    if issue.status == IssueStatus::Review {
        let _ = writeln!(
            text,
            "Review it: prime-agent learning show {0}; then prime-agent learning accept {0}, or reject {0} --reason \"...\".",
            issue.id
        );
    }
    io.stdout(text.trim_end());
}

fn single_id<'a>(
    args: &'a [String],
    io: &mut dyn LearningCommandIo,
    usage: &str,
) -> Result<&'a str, LearningCommandOutcome> {
    let ids: Vec<&String> = args.iter().filter(|arg| !arg.starts_with('-')).collect();
    match ids.as_slice() {
        [id] if args.len() == 1 => Ok(id.as_str()),
        _ => Err(usage_error(io, "one issue id expected", usage)),
    }
}

/// `fix <id> --background`: the same command, detached in its own process
/// group (it survives the terminal), output to
/// `<agent dir>/learning/fix-<id>.log`. The issue file is the source of
/// truth for progress: `learning show <id>` reports the attempt.
fn run_fix_in_background(
    args: &[String],
    id: &str,
    context: &IssueCommandContext,
    io: &mut dyn LearningCommandIo,
) -> LearningCommandOutcome {
    let log = crate::store::learning_dir(&context.agent_dir).join(format!("fix-{id}.log"));
    let started = std::fs::create_dir_all(crate::store::learning_dir(&context.agent_dir))
        .and_then(|()| std::fs::File::create(&log))
        .and_then(|file| {
            let err = file.try_clone()?;
            let mut command = std::process::Command::new(&context.exe);
            command
                .arg("learning")
                .arg("fix")
                .args(args.iter().filter(|arg| arg.as_str() != "--background"))
                .current_dir(&context.cwd)
                .stdin(std::process::Stdio::null())
                .stdout(file)
                .stderr(err);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                command.process_group(0);
            }
            command.spawn()
        });
    match started {
        Ok(child) => {
            io.stdout(&format!(
                "Fixer for {id} started in the background (pid {}); output: {}",
                child.id(),
                log.display()
            ));
            io.stdout(&format!(
                "prime-agent learning show {id} reports its progress; the inbox lists it when it is ready for review."
            ));
            outcome(LearningSubcommand::Fix, true)
        }
        Err(error) => {
            io.stderr(&format!("Error: could not start the fixer: {error}"));
            outcome(LearningSubcommand::Fix, false)
        }
    }
}

fn run_accept(
    args: &[String],
    context: &IssueCommandContext,
    io: &mut dyn LearningCommandIo,
) -> LearningCommandOutcome {
    let install = args.iter().any(|arg| arg == "--install");
    let rest: Vec<String> = args
        .iter()
        .filter(|arg| *arg != "--install")
        .cloned()
        .collect();
    let id = match single_id(&rest, io, "accept <id> [--install]") {
        Ok(id) => id,
        Err(outcome) => return outcome,
    };
    match accept_issue(&context.agent_dir, id, &iso(io)) {
        Ok(accepted) => {
            io.stdout(&format!(
                "Merged {} into {} (now {}) for issue {}.",
                accepted.branch,
                accepted.base,
                &accepted.commit[..accepted.commit.len().min(12)],
                accepted.issue
            ));
            match (&accepted.checkout, install) {
                (Some(checkout), true) => {
                    io.stdout("Installing the merged build (cargo install, a few minutes)...");
                    if let Err(error) = install_build(checkout) {
                        io.stderr(&format!(
                            "Error: the merge stands, but the install failed: {error}"
                        ));
                        io.stderr(&format!("Install it yourself: {}", accepted.install));
                        return outcome(LearningSubcommand::Accept, false);
                    }
                    io.stdout("Installed. Running sessions use it after `prime-agent shutdown` restarts the daemon.");
                }
                _ => io.stdout(&format!(
                    "Install it yourself when you are ready: {}",
                    accepted.install
                )),
            }
            io.stdout("The issue closes after sessions on a build with the fix run clean; it reopens if the key comes back.");
            outcome(LearningSubcommand::Accept, true)
        }
        Err(error) => {
            io.stderr(&format!("Error: {error}"));
            outcome(LearningSubcommand::Accept, false)
        }
    }
}

/// `cargo install` the prime-agent CLI from `checkout`, into its own target
/// directory so it never shares a build lock with a working checkout.
fn install_build(checkout: &Path) -> Result<(), String> {
    let target = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".cargo-targets/prime-agent-install");
    let status = std::process::Command::new("cargo")
        .arg("install")
        .arg("--path")
        .arg(checkout.join("crates/pa-cli"))
        .arg("--locked")
        .arg("--force")
        .env("CARGO_TARGET_DIR", target)
        .current_dir(checkout)
        .stdin(std::process::Stdio::null())
        .status()
        .map_err(|error| format!("could not run cargo: {error}"))?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("cargo install exited with {status}"))
}

fn run_reject(
    args: &[String],
    context: &IssueCommandContext,
    io: &mut dyn LearningCommandIo,
) -> LearningCommandOutcome {
    const USAGE: &str = "reject <id> --reason <text>";
    let mut reason: Option<String> = None;
    let mut id: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        if let Some(value) = take_option(args, &mut index, "--reason") {
            match value {
                Ok(value) => reason = Some(value),
                Err(error) => return usage_error(io, &error, USAGE),
            }
        } else if args[index].starts_with('-') || id.is_some() {
            return usage_error(io, &format!("unexpected argument {}", args[index]), USAGE);
        } else {
            id = Some(args[index].clone());
        }
        index += 1;
    }
    let (Some(id), Some(reason)) = (id, reason) else {
        return usage_error(io, "reject needs an issue id and --reason", USAGE);
    };
    match reject_issue(&context.agent_dir, &id, &reason, &iso(io)) {
        Ok(status) => {
            io.stdout(&format!(
                "Rejected; the issue is {}. Every later fixer reads the reason as a rule.",
                status.as_str()
            ));
            outcome(LearningSubcommand::Reject, true)
        }
        Err(error) => {
            io.stderr(&format!("Error: {error}"));
            outcome(LearningSubcommand::Reject, false)
        }
    }
}

/// Open issues and fixes waiting for review, for the inbox: `(id, line)`.
#[must_use]
pub fn awaiting_user(agent_dir: &Path) -> Vec<(String, String)> {
    list_issues(agent_dir)
        .into_iter()
        .filter_map(|issue| {
            let line = match issue.status {
                IssueStatus::Review => format!(
                    "fix {} waits for review: {} (prime-agent learning show {})",
                    issue
                        .latest_attempt()
                        .map_or("", |attempt| attempt.branch.as_str()),
                    issue.key,
                    issue.id
                ),
                IssueStatus::Open => format!(
                    "open issue, {} sessions: {} (prime-agent learning fix {})",
                    issue.sessions.len(),
                    issue.key,
                    issue.id
                ),
                IssueStatus::Escalated => format!(
                    "fixes failed, needs you: {} (prime-agent learning show {})",
                    issue.key, issue.id
                ),
                IssueStatus::Fixing | IssueStatus::Merged | IssueStatus::Closed => return None,
            };
            Some((issue.id, line))
        })
        .collect()
}
