//! `prime-agent learning fix <id>`: one fixer session for one issue, the
//! case study's inner loop. The fix gets its own worktree of the
//! prime-agent repository (`wt switch --create fix-<id> --base <base>`) and
//! its own cargo target directory, and runs as a headless session of the
//! `prime-agent-fixer` teammate through the routines' run path. The
//! verifier then checks what it committed; the issue waits for the
//! user's review. A fixer never merges and never installs.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use pa_core::definitions::{self, DefinitionKind};
use pa_core::routines::{Delivery, Routine};

use super::verify::{uv_environment, verify_fix};
use super::{
    FixAttempt,
    Issue,
    IssueClass,
    IssueStatus,
    MAX_FAILED_ATTEMPTS,
    list_issues,
    rejection_rules,
    update_issue,
};

/// The teammate a fixer session runs as.
pub const FIXER_TEAMMATE: &str = "prime-agent-fixer";
/// Its definition, written to `<agent dir>/agents/` when missing.
const FIXER_DEFINITION: &str = include_str!("fixer.md");
/// The fixer's answer kept on the issue.
const MAX_SUMMARY_CHARS: usize = 4000;
/// Evidence entries a fixer's prompt shows.
const PROMPT_EVIDENCE: usize = 4;

/// What the user chose for one `fix`.
#[derive(Debug, Clone, Default)]
pub struct FixOptions {
    /// The prime-agent checkout (default: the git worktree holding the cwd).
    pub repo: Option<PathBuf>,
    /// The branch the fix starts from (default: the checkout's branch).
    pub base: Option<String>,
    /// Where the worktree goes (default: `<repo>.fix-<id>` beside the checkout).
    pub worktree: Option<PathBuf>,
    /// The fix's cargo target directory (default:
    /// `~/.cargo-targets/prime-agent-fix-<id>`).
    pub target_dir: Option<PathBuf>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    /// Start even when another fixer runs or the issue waits for review.
    pub force: bool,
}

/// One fixer session to run.
#[derive(Debug, Clone)]
pub struct FixerRun {
    pub issue_id: String,
    pub worktree: PathBuf,
    pub prompt: String,
    pub target_dir: PathBuf,
    pub model: Option<String>,
    pub thinking: Option<String>,
}

/// How a fixer session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixerOutcome {
    pub exit: i32,
    /// Its final answer.
    pub text: String,
    /// Where its output was kept.
    pub output_file: Option<PathBuf>,
}

/// The two steps of a fix that leave this process: making the worktree and
/// running the fixer session in it. The product runs `wt` and a headless
/// prime-agent session ([`WorktreeFixerHost`]); a test scripts both.
pub trait FixerHost {
    /// Create `path` as a worktree of `repo` on the new branch `branch`,
    /// cut from `base`.
    ///
    /// # Errors
    ///
    /// The worktree could not be created.
    fn create_worktree(
        &self,
        repo: &Path,
        branch: &str,
        base: &str,
        path: &Path,
    ) -> Result<(), String>;

    /// Run the fixer session to its end.
    ///
    /// # Errors
    ///
    /// The session could not start or did not finish.
    fn run_fixer(&self, run: &FixerRun) -> Result<FixerOutcome, String>;
}

/// The product's [`FixerHost`]: Worktrunk makes the worktree, and the
/// session is `exe -p <prompt> --agent prime-agent-fixer --no-session` in
/// it, the routines' headless run (`pa_core::routines::run`), with
/// `CARGO_TARGET_DIR` set to the fix's own directory.
#[derive(Debug, Clone)]
pub struct WorktreeFixerHost {
    pub agent_dir: PathBuf,
    /// This prime-agent binary.
    pub exe: PathBuf,
}

impl FixerHost for WorktreeFixerHost {
    fn create_worktree(
        &self,
        repo: &Path,
        branch: &str,
        base: &str,
        path: &Path,
    ) -> Result<(), String> {
        let output = Command::new("wt")
            .args(["switch", "--create", branch, "--base", base, "--path"])
            .arg(path)
            .arg("--no-cd")
            .current_dir(repo)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| {
                format!("wt could not start (Worktrunk makes the fix worktree): {error}")
            })?;
        if output.status.success() && path.is_dir() {
            return Ok(());
        }
        Err(format!(
            "wt switch --create {branch} failed: {}{}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }

    fn run_fixer(&self, run: &FixerRun) -> Result<FixerOutcome, String> {
        // The session and every command it runs inherit the fix's own
        // target directory and uv environment (this process exits when the
        // fix ends).
        pa_types::env::set_var("CARGO_TARGET_DIR", &run.target_dir);
        pa_types::env::set_var("UV_PROJECT_ENVIRONMENT", uv_environment(&run.target_dir));
        let routine = Routine {
            name: format!("fix-{}", run.issue_id),
            prompt: run.prompt.clone(),
            command: Vec::new(),
            cron: String::new(),
            teammate: Some(FIXER_TEAMMATE.to_string()),
            model: run.model.clone(),
            thinking: run.thinking.clone(),
            cwd: run.worktree.clone(),
            paused: None,
            delivery: Delivery::Always,
            notify: false,
            quiet: false,
            created_ms: pa_core::routines::now_ms(),
            next_run_ms: None,
            last_run_ms: None,
            last_exit: None,
            runs: 0,
            unread: Vec::new(),
            last_read_ms: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let outcome = runtime
            .block_on(pa_core::routines::run(&self.agent_dir, &self.exe, &routine))
            .map_err(|error| error.to_string())?;
        Ok(FixerOutcome {
            exit: outcome.exit,
            text: outcome.text,
            output_file: outcome.output,
        })
    }
}

/// Write the fixer teammate's definition into `<agent dir>/agents/` unless
/// one is there (the user's edits stay); its path.
///
/// # Errors
///
/// The definition could not be saved.
pub fn ensure_fixer_teammate(agent_dir: &Path) -> Result<PathBuf, String> {
    let path = agent_dir
        .join("agents")
        .join(format!("{FIXER_TEAMMATE}.md"));
    if path.is_file() {
        return Ok(path);
    }
    definitions::save(
        agent_dir,
        DefinitionKind::Teammate,
        FIXER_TEAMMATE,
        &path,
        FIXER_DEFINITION,
        "learning",
        Some("the fixer `prime-agent learning fix` runs"),
    )
    .map_err(|error| format!("could not save the {FIXER_TEAMMATE} teammate: {error}"))?;
    Ok(path)
}

fn git_output(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|text| !text.is_empty())
}

/// The prompt's evidence section: the newest occurrences and how each
/// session got past the key.
fn write_evidence(text: &mut String, issue: &Issue) {
    use std::fmt::Write as _;
    let _ = writeln!(text, "\n## Evidence (newest first)\n");
    for evidence in issue.evidence.iter().rev().take(PROMPT_EVIDENCE) {
        let _ = writeln!(
            text,
            "Session {} in {}, build {} {}, {} failed run(s):\n```\n{}\n```",
            evidence.session,
            evidence.project,
            evidence.build.version,
            evidence.build.commit.as_deref().unwrap_or("(no commit)"),
            evidence.failed_runs,
            evidence.excerpt.trim()
        );
        if !evidence.fix.is_empty() {
            let _ = writeln!(text, "What made it go away in that session:");
            for hunk in &evidence.fix {
                let _ = writeln!(text, "{}:\n```\n{}\n```", hunk.path, hunk.diff.trim_end());
            }
        }
    }
}

/// The prompt's section on the issue's earlier attempts and their reviews.
fn write_attempts(text: &mut String, issue: &Issue, branch: &str) {
    use std::fmt::Write as _;
    let earlier: Vec<&FixAttempt> = issue
        .attempts
        .iter()
        .filter(|attempt| attempt.branch != branch)
        .collect();
    if !earlier.is_empty() {
        let _ = writeln!(text, "\n## Earlier attempts on this issue\n");
        for attempt in earlier {
            let problems = attempt
                .verification
                .as_ref()
                .map(|verification| verification.problems.join("; "))
                .unwrap_or_default();
            let review = issue
                .reviews
                .iter()
                .rev()
                .find(|review| review.branch == attempt.branch)
                .and_then(|review| review.reason.clone())
                .unwrap_or_default();
            let _ = writeln!(
                text,
                "- `{}`: {}{}",
                attempt.branch,
                if problems.is_empty() {
                    "verified"
                } else {
                    &problems
                },
                if review.is_empty() {
                    String::new()
                } else {
                    format!("; rejected: {review}")
                }
            );
        }
    }
}

/// The prompt a fixer starts from: the failure, its evidence, the rules
/// from earlier reviews, and what happened to earlier attempts.
#[must_use]
pub fn fixer_prompt(
    issue: &Issue,
    rules: &[(String, String)],
    branch: &str,
    base: &str,
    target_dir: &Path,
) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    let _ = writeln!(
        text,
        "Fix issue {id} of prime-agent's self-repair loop in this worktree (branch `{branch}`, cut from `{base}`). \
Follow your instructions as the {FIXER_TEAMMATE} teammate: reproduce with a failing test first, then fix.\n",
        id = issue.id
    );
    let _ = writeln!(text, "## The failure\n");
    let _ = writeln!(text, "- Error key: `{}`", issue.key);
    let _ = writeln!(
        text,
        "- Class: {} ({})",
        issue.class.label(),
        issue.class_reason
    );
    let _ = writeln!(text, "- Command kind that shows it gone: `{}`", issue.kind);
    let _ = writeln!(
        text,
        "- Met in {} sessions, {} failed runs.",
        issue.sessions.len(),
        issue.occurrences
    );
    match issue.class {
        IssueClass::Harness => {
            let _ = writeln!(
                text,
                "- The harness is at fault: the fix belongs in prime-agent (its kernel runtime under `prime-agent-runtime/`, \
a bundled skill under `skills/`, or the host crates), so the model stops meeting this. A clearer message alone is not a fix \
unless the failure is that the message misleads."
            );
        }
        IssueClass::Code => {
            let _ = writeln!(
                text,
                "- A bug in prime-agent's code: find the cause, not only the symptom."
            );
        }
    }
    write_evidence(&mut text, issue);
    if !rules.is_empty() {
        let _ = writeln!(text, "\n## Rules from earlier reviews (follow every one)\n");
        for (key, reason) in rules {
            let _ = writeln!(text, "- {reason} (review of a fix for `{key}`)");
        }
    }
    write_attempts(&mut text, issue, branch);
    let _ = writeln!(
        text,
        "\n## Build\n\n`CARGO_TARGET_DIR` is `{}` (already set). Plain cargo with `--locked`.\n",
        target_dir.display()
    );
    let _ = writeln!(
        text,
        "When you finish, the verifier checks out your first commit and runs its new test (it must fail), runs it again at \
the branch tip (it must pass), and runs fmt, clippy -D warnings and the tests of every package you changed. Then the user \
reviews the branch."
    );
    text
}

/// The issue's next branch: `fix-<id>`, then `fix-<id>-2`, ...
fn attempt_branch(issue: &Issue) -> String {
    match issue.attempts.len() {
        0 => format!("fix-{}", issue.id),
        attempts => format!("fix-{}-{}", issue.id, attempts + 1),
    }
}

/// Where one attempt runs, decided before it starts.
struct Place {
    repo: PathBuf,
    base: String,
    branch: String,
    worktree: PathBuf,
    target_dir: PathBuf,
}

/// Refuse a fixer the issue cannot take now: one waiting for review, one
/// running (here or for another issue: one fixer at a time), one that
/// failed too often, or a merged fix.
fn check_fixable(agent_dir: &Path, issue: &Issue, force: bool) -> Result<(), String> {
    let id = &issue.id;
    let refusal = match issue.status {
        IssueStatus::Open => None,
        IssueStatus::Review | IssueStatus::Fixing | IssueStatus::Escalated if force => None,
        IssueStatus::Review => Some(format!(
            "a fix of {id} waits for review: prime-agent learning accept {id} or reject {id} --reason ..."
        )),
        IssueStatus::Fixing => Some(format!(
            "a fixer for {id} is already running (--force if it died)"
        )),
        IssueStatus::Escalated => Some(format!(
            "{id} failed {MAX_FAILED_ATTEMPTS} fixes and waits for you (--force to try again)"
        )),
        IssueStatus::Merged | IssueStatus::Closed => Some(format!(
            "{id} is {}: its fix is merged",
            issue.status.as_str()
        )),
    };
    if let Some(refusal) = refusal {
        return Err(refusal);
    }
    match list_issues(agent_dir)
        .into_iter()
        .find(|other| &other.id != id && other.status == IssueStatus::Fixing)
    {
        Some(running) if !force => Err(format!(
            "a fixer for {} is running; one fixer at a time (--force to start another)",
            running.id
        )),
        _ => Ok(()),
    }
}

impl Place {
    /// The checkout, base, branch, worktree and target directory of the
    /// issue's next attempt.
    fn resolve(issue: &Issue, cwd: &Path, options: &FixOptions) -> Result<Self, String> {
        let repo = match &options.repo {
            Some(repo) => repo.clone(),
            None => git_output(cwd, &["rev-parse", "--show-toplevel"])
                .map(PathBuf::from)
                .ok_or("not inside a git checkout: pass --repo <prime-agent checkout>")?,
        };
        if !repo.join("crates/pa-core/Cargo.toml").is_file() {
            return Err(format!(
                "{} is not a prime-agent checkout (no crates/pa-core)",
                repo.display()
            ));
        }
        let base = match &options.base {
            Some(base) => base.clone(),
            None => git_output(&repo, &["symbolic-ref", "--short", "HEAD"])
                .ok_or("the checkout is on no branch: pass --base <branch>")?,
        };
        let branch = attempt_branch(issue);
        let worktree = options.worktree.clone().unwrap_or_else(|| {
            let name = repo
                .file_name()
                .map_or_else(|| "prime-agent".into(), |name| name.to_string_lossy());
            repo.with_file_name(format!("{name}.{branch}"))
        });
        let target_dir = match &options.target_dir {
            Some(target_dir) => target_dir.clone(),
            None => pa_types::platform::home_dir()
                .ok_or("no home directory for the default target directory: pass --target-dir")?
                .join(format!(".cargo-targets/prime-agent-{branch}")),
        };
        Ok(Self {
            repo,
            base,
            branch,
            worktree,
            target_dir,
        })
    }
}

/// Start a fixer for issue `id` and verify what it committed. Returns the
/// issue as it now stands (status `review` when the fixer committed, else
/// `open`, or `escalated` after [`MAX_FAILED_ATTEMPTS`] failures).
///
/// # Errors
///
/// The issue cannot take a fixer now, the checkout is not prime-agent's,
/// the worktree or the session could not start, or the issue could not
/// be saved.
pub fn fix_issue(
    agent_dir: &Path,
    cwd: &Path,
    id: &str,
    options: &FixOptions,
    host: &dyn FixerHost,
    now: &dyn Fn() -> String,
) -> Result<Issue, String> {
    ensure_fixer_teammate(agent_dir)?;
    let rules = rejection_rules(agent_dir);
    // Claim the issue under the lock: a second `fix` sees it fixing.
    let (issue, (place, prompt)) = update_issue(agent_dir, id, |issue| {
        check_fixable(agent_dir, issue, options.force)?;
        let place = Place::resolve(issue, cwd, options)?;
        let prompt = fixer_prompt(issue, &rules, &place.branch, &place.base, &place.target_dir);
        let started = now();
        issue.attempts.push(FixAttempt {
            branch: place.branch.clone(),
            base: place.base.clone(),
            repo: place.repo.clone(),
            worktree: place.worktree.clone(),
            target_dir: place.target_dir.clone(),
            started_at: started.clone(),
            finished_at: None,
            exit: None,
            summary: String::new(),
            output_file: None,
            verification: None,
        });
        issue.status = IssueStatus::Fixing;
        issue.note(
            &started,
            format!(
                "fixer started on {} in {}",
                place.branch,
                place.worktree.display()
            ),
        );
        Ok((place, prompt))
    })?;
    let outcome = host
        .create_worktree(&place.repo, &place.branch, &place.base, &place.worktree)
        .and_then(|()| {
            host.run_fixer(&FixerRun {
                issue_id: issue.id.clone(),
                worktree: place.worktree.clone(),
                prompt,
                target_dir: place.target_dir.clone(),
                model: options.model.clone(),
                thinking: options.thinking.clone(),
            })
        });
    let verification = outcome.is_ok().then(|| {
        verify_fix(
            &place.worktree,
            &place.base,
            &place.branch,
            &place.target_dir,
        )
    });
    let (issue, ()) = update_issue(agent_dir, &issue.id, |issue| {
        record_outcome(issue, &place.branch, &outcome, verification, &now());
        Ok(())
    })?;
    outcome.map(|_| issue)
}

/// Write how the attempt on `branch` ended, and the issue's next status.
fn record_outcome(
    issue: &mut Issue,
    branch: &str,
    outcome: &Result<FixerOutcome, String>,
    verification: Option<super::Verification>,
    finished: &str,
) {
    let committed = verification
        .as_ref()
        .is_some_and(|verification| !verification.commits.is_empty());
    if let Some(attempt) = issue
        .attempts
        .iter_mut()
        .rev()
        .find(|attempt| attempt.branch == branch)
    {
        attempt.finished_at = Some(finished.to_string());
        match outcome {
            Ok(outcome) => {
                attempt.exit = Some(outcome.exit);
                attempt.summary = outcome.text.chars().take(MAX_SUMMARY_CHARS).collect();
                attempt.output_file.clone_from(&outcome.output_file);
            }
            Err(error) => attempt.summary = format!("the fixer did not run: {error}"),
        }
        attempt.verification = verification;
    }
    let verdict = if !committed {
        "the fixer committed nothing"
    } else if issue.latest_attempt().is_some_and(FixAttempt::passed) {
        "fix committed and verified; waits for review"
    } else {
        "fix committed but not verified; waits for review"
    };
    issue.status = if committed {
        IssueStatus::Review
    } else if issue.failed_attempts() >= MAX_FAILED_ATTEMPTS {
        IssueStatus::Escalated
    } else {
        IssueStatus::Open
    };
    issue.note(finished, format!("{branch}: {verdict}"));
}
