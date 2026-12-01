//! The human seam: `accept` fast-forwards a verified fix branch into its
//! base and says how to install it (it never installs); `reject` records
//! why, and every later fixer reads that reason as a rule.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{IssueStatus, MAX_FAILED_ATTEMPTS, Merge, Review, Verdict, update_issue};

/// What an accept did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptOutcome {
    pub issue: String,
    pub branch: String,
    pub base: String,
    /// The base's new tip.
    pub commit: String,
    /// The checkout the base is in (where to install from); `None` when no
    /// worktree has it checked out (only its ref moved).
    pub checkout: Option<PathBuf>,
    /// How to install the merged build; run by the user.
    pub install: String,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("git could not start: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// The worktree that has `branch` checked out, if any.
fn checkout_of(repo: &Path, branch: &str) -> Option<PathBuf> {
    let list = git(repo, &["worktree", "list", "--porcelain"]).ok()?;
    let wanted = format!("branch refs/heads/{branch}");
    let mut current: Option<PathBuf> = None;
    for line in list.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(PathBuf::from(path));
        } else if line == wanted {
            return current;
        }
    }
    None
}

/// Why an attempt's verification did not pass, in one line.
fn verification_problems(attempt: &super::FixAttempt) -> String {
    let Some(verification) = &attempt.verification else {
        return "it was never verified".to_string();
    };
    let mut problems = verification.problems.clone();
    problems.extend(
        verification
            .gates
            .iter()
            .filter(|gate| !gate.passed)
            .map(|gate| format!("gate {} failed", gate.name)),
    );
    problems.extend(
        verification
            .red_green
            .iter()
            .filter(|test| !test.green_passed)
            .map(|test| format!("test {} is not green at the tip", test.test)),
    );
    if !verification.red_green.iter().any(|test| test.red_failed) {
        problems.push(
            "no test of the first commit failed there (nothing reproduces the failure)".to_string(),
        );
    }
    problems.join("; ")
}

/// Accept the fix waiting for review on issue `id`: fast-forward its base
/// to the fix branch, but only when the verifier passed it and the base
/// has not moved since the fix began.
///
/// # Errors
///
/// No fix waits for review, it did not pass its checks, the merge is not a
/// fast-forward or failed, or the issue could not be saved.
pub fn accept_issue(agent_dir: &Path, id: &str, now: &str) -> Result<AcceptOutcome, String> {
    let (issue, accepted) = update_issue(agent_dir, id, |issue| {
        if issue.status != IssueStatus::Review {
            return Err(format!(
                "{} has no fix waiting for review (it is {})",
                issue.id,
                issue.status.as_str()
            ));
        }
        let attempt = issue
            .latest_attempt()
            .cloned()
            .ok_or_else(|| format!("{} has no fix attempt", issue.id))?;
        if !attempt.passed() {
            return Err(format!(
                "the fix on {} did not pass its checks ({}); reject it with a reason, or merge it yourself",
                attempt.branch,
                verification_problems(&attempt)
            ));
        }
        let repo = &attempt.repo;
        let base_tip = git(
            repo,
            &["rev-parse", &format!("refs/heads/{}", attempt.base)],
        )?;
        let tip = git(
            repo,
            &["rev-parse", &format!("refs/heads/{}", attempt.branch)],
        )?;
        if git(repo, &["merge-base", "--is-ancestor", &base_tip, &tip]).is_err() {
            return Err(format!(
                "{} is not a fast-forward of {}: the base moved since the fix began; reject it (--reason \"base moved\") and run the fix again",
                attempt.branch, attempt.base
            ));
        }
        // Where the base is checked out, a fast-forward merge moves that
        // worktree with it; elsewhere the ref moves only if it is still
        // where the check above saw it.
        let checkout = checkout_of(repo, &attempt.base);
        if let Some(checkout) = &checkout {
            git(
                checkout,
                &["merge", "--ff-only", "--quiet", &attempt.branch],
            )?;
        } else {
            let reference = format!("refs/heads/{}", attempt.base);
            git(repo, &["update-ref", &reference, &tip, &base_tip])?;
        }
        let install = match &checkout {
            Some(checkout) => format!(
                "cargo install --path {} --locked --force",
                checkout.join("crates/pa-cli").display()
            ),
            None => format!(
                "{} is checked out nowhere: check it out, then run cargo install --path <that checkout>/crates/pa-cli --locked --force",
                attempt.base
            ),
        };
        issue.reviews.push(Review {
            verdict: Verdict::Accepted,
            reason: None,
            branch: attempt.branch.clone(),
            at: now.to_string(),
        });
        issue.merged = Some(Merge {
            commit: tip.clone(),
            base: attempt.base.clone(),
            repo: repo.clone(),
            at: now.to_string(),
        });
        issue.outcome = None;
        issue.status = IssueStatus::Merged;
        issue.note(
            now,
            format!(
                "accepted: {} fast-forwarded {} to {}",
                attempt.branch,
                attempt.base,
                &tip[..tip.len().min(12)]
            ),
        );
        Ok(AcceptOutcome {
            issue: issue.id.clone(),
            branch: attempt.branch,
            base: attempt.base,
            install,
            commit: tip,
            checkout,
        })
    })?;
    debug_assert_eq!(issue.status, IssueStatus::Merged);
    Ok(accepted)
}

/// Reject the fix waiting for review on issue `id`, with the reason later
/// fixers read as a rule. The issue goes back to `open`, or to the user
/// (`escalated`) after [`MAX_FAILED_ATTEMPTS`] failed fixes.
///
/// # Errors
///
/// The reason is empty, no fix waits for review, or the issue could not
/// be saved.
pub fn reject_issue(
    agent_dir: &Path,
    id: &str,
    reason: &str,
    now: &str,
) -> Result<IssueStatus, String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(
            "a rejection needs a reason (--reason \"...\"): later fixers read it as a rule"
                .to_string(),
        );
    }
    let (issue, ()) = update_issue(agent_dir, id, |issue| {
        if !matches!(issue.status, IssueStatus::Review | IssueStatus::Fixing) {
            return Err(format!(
                "{} has no fix waiting for review (it is {})",
                issue.id,
                issue.status.as_str()
            ));
        }
        let branch = issue
            .latest_attempt()
            .map(|attempt| attempt.branch.clone())
            .ok_or_else(|| format!("{} has no fix attempt", issue.id))?;
        if let Some(attempt) = issue.attempts.last_mut()
            && attempt.finished_at.is_none()
        {
            attempt.finished_at = Some(now.to_string());
        }
        issue.reviews.push(Review {
            verdict: Verdict::Rejected,
            reason: Some(reason.to_string()),
            branch: branch.clone(),
            at: now.to_string(),
        });
        issue.status = if issue.failed_attempts() >= MAX_FAILED_ATTEMPTS {
            IssueStatus::Escalated
        } else {
            IssueStatus::Open
        };
        issue.note(now, format!("rejected {branch}: {reason}"));
        Ok(())
    })?;
    Ok(issue.status)
}
