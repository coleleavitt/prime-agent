//! The self-repair loop's issue list (plan parts A4 and C,
//! `docs/plan-error-learning-and-protocol.md`): an error key that recurs in
//! two or more sessions and is the harness's fault or fixable in
//! prime-agent's code becomes one issue, `<agent dir>/learning/issues/<id>.json`.
//!
//! - [`consolidate`] groups every project's episodes and session records by
//!   key, opens an issue for a key that qualifies, attaches new evidence to
//!   the issue a key already has (never a second one), and runs the outer
//!   loop over merged fixes.
//! - [`fixer`] starts one fixer session for an issue in its own worktree of
//!   the prime-agent repository and verifies what it committed (the test
//!   failed before the fix and passes after it, the gates pass).
//! - [`review`] is the human seam: accept fast-forwards the fix branch into
//!   its base (never installs); reject records the reason, which every later
//!   fixer reads as a rule.

pub mod command;
mod consolidate;
mod fixer;
mod review;
mod verify;

use std::path::{Path, PathBuf};

pub use consolidate::{
    Ancestry,
    CLEAN_SESSIONS_TO_CLOSE,
    ConsolidationReport,
    GitAncestry,
    MIN_ISSUE_SESSIONS,
    consolidate,
};
pub use fixer::{
    FIXER_TEAMMATE,
    FixOptions,
    FixerHost,
    FixerOutcome,
    FixerRun,
    WorktreeFixerHost,
    ensure_fixer_teammate,
    fix_issue,
    fixer_prompt,
};
use pa_ledger::{BuildId, FixHunk};
pub use review::{AcceptOutcome, accept_issue, reject_issue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
pub use verify::{Gate, RedGreen, Verification, verify_fix};

use crate::store::learning_dir;

/// The issue file's version.
pub const ISSUE_VERSION: u64 = 1;
/// The evidence one issue keeps, newest last.
pub const MAX_EVIDENCE: usize = 10;
/// The sessions one issue lists.
pub const MAX_ISSUE_SESSIONS: usize = 100;
/// Failed or rejected fix attempts after which an issue goes back to the
/// user instead of to another fixer.
pub const MAX_FAILED_ATTEMPTS: usize = 2;

/// Why a key is worth a code fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IssueClass {
    /// The harness is at fault: its own refusal, or an API the model keeps
    /// misusing.
    Harness,
    /// A bug in prime-agent's code: a panic in a prime-agent crate, a
    /// programming error raised inside the runtime.
    Code,
}

impl IssueClass {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Harness => "harness at fault",
            Self::Code => "fixable in code",
        }
    }
}

/// Where an issue stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IssueStatus {
    /// Waiting for a fixer.
    Open,
    /// A fixer session is running.
    Fixing,
    /// A fix waits for the user's accept or reject.
    Review,
    /// The fix is merged; the outer loop watches the key on builds with it.
    Merged,
    /// The key stayed gone on enough sessions with the fix.
    Closed,
    /// Fixes failed or were rejected too often: back to the user.
    Escalated,
}

impl IssueStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Fixing => "fixing",
            Self::Review => "review",
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Escalated => "escalated",
        }
    }
}

/// One occurrence of the key: where, on which build, and (when an episode
/// fixed it) how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    pub session: String,
    pub project: String,
    pub build: BuildId,
    pub at: String,
    pub excerpt: String,
    /// Runs that failed with the key (an episode's; else the session's).
    pub failed_runs: u32,
    /// The edits that made the key go away in that session, when any did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fix: Vec<FixHunk>,
}

/// One fixer run and what the verifier found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FixAttempt {
    pub branch: String,
    pub base: String,
    pub repo: PathBuf,
    pub worktree: PathBuf,
    pub target_dir: PathBuf,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// The fixer session's exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// The fixer's final answer, clipped.
    #[serde(default)]
    pub summary: String,
    /// Where the run kept its full output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
}

impl FixAttempt {
    /// Whether the verifier passed it (commits, red then green, gates).
    #[must_use]
    pub fn passed(&self) -> bool {
        self.verification.as_ref().is_some_and(Verification::passed)
    }
}

/// The user's answer to a fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    Accepted,
    Rejected,
}

/// One review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub branch: String,
    pub at: String,
}

/// A fix merged into its base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Merge {
    /// The fix branch's tip, now the base's.
    pub commit: String,
    pub base: String,
    pub repo: PathBuf,
    pub at: String,
}

/// The outer loop's count for a merged fix: sessions on builds with the
/// fix that ran the key's kind, with and without the key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    #[serde(default)]
    pub clean_sessions: Vec<String>,
    #[serde(default)]
    pub recurrences: Vec<Evidence>,
    /// Sessions on builds without the fix that ran the kind, and how many of
    /// them met the key (the rate the fix is compared with).
    #[serde(default)]
    pub before_sessions: u64,
    #[serde(default)]
    pub before_hits: u64,
}

/// A dated note in an issue's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub at: String,
    pub text: String,
}

/// One recurring key worth a code fix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub version: u64,
    pub id: String,
    pub key: String,
    /// The command kind whose runs show the key gone.
    pub kind: String,
    pub class: IssueClass,
    /// Why the classifier chose the class.
    pub class_reason: String,
    pub status: IssueStatus,
    pub opened_at: String,
    pub updated_at: String,
    /// Distinct sessions that met the key.
    pub sessions: Vec<String>,
    /// Failed runs across them.
    pub occurrences: u64,
    pub evidence: Vec<Evidence>,
    #[serde(default)]
    pub attempts: Vec<FixAttempt>,
    #[serde(default)]
    pub reviews: Vec<Review>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged: Option<Merge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(default)]
    pub log: Vec<LogEntry>,
}

impl Issue {
    /// Note `text` in the history and bump `updated_at`.
    pub fn note(&mut self, at: &str, text: impl Into<String>) {
        self.log.push(LogEntry {
            at: at.to_string(),
            text: text.into(),
        });
        self.updated_at = at.to_string();
    }

    /// The newest fix attempt.
    #[must_use]
    pub fn latest_attempt(&self) -> Option<&FixAttempt> {
        self.attempts.last()
    }

    /// Attempts that ended without an accepted fix: no passing
    /// verification, or a rejection.
    #[must_use]
    pub fn failed_attempts(&self) -> usize {
        self.attempts
            .iter()
            .filter(|attempt| {
                attempt.finished_at.is_some()
                    && (!attempt.passed()
                        || self.reviews.iter().any(|review| {
                            review.branch == attempt.branch && review.verdict == Verdict::Rejected
                        }))
            })
            .count()
    }
}

/// The worktrees fixers ran in. A fixer reproduces a key on purpose, so
/// episodes recorded there are no recurrence and no lesson.
pub(crate) fn fixer_worktrees<'a>(
    issues: impl IntoIterator<Item = &'a Issue>,
) -> std::collections::HashSet<String> {
    issues
        .into_iter()
        .flat_map(|issue| issue.attempts.iter())
        .map(|attempt| attempt.worktree.to_string_lossy().into_owned())
        .collect()
}

/// The issue id of a key: the first 8 hex digits of its SHA-256, stable
/// across runs and machines.
#[must_use]
pub fn issue_id(key: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(key.as_bytes())[..4]
        .iter()
        .fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Whether a key is worth a code fix, and why: a runtime API the model
/// misused, or a read check that fires right after a formatter the kernel
/// itself ran (harness at fault); a panic in a prime-agent crate, or a
/// programming error raised inside the runtime (fixable in code).
///
/// A guard refusal (`kernel:refused:*`, `kernel:rule:*`, a plain
/// `kernel:edit-stale`) is the guard doing its job, not a defect: the
/// replay of 247 sessions would have opened issues for `self-match` (36
/// sessions) and `privilege-escalation` (29). Those, and every other key
/// (compiler errors, lints, formatting, git, missing programs, other
/// programs' panics), stay lessons, not issues.
#[must_use]
pub fn classify(key: &str) -> Option<(IssueClass, &'static str)> {
    if key.starts_with("kernel:api:") {
        return Some((IssueClass::Harness, "harness API misuse"));
    }
    if key.starts_with("kernel:raised:") {
        return Some((
            IssueClass::Code,
            "a programming error raised inside the runtime",
        ));
    }
    if key == "kernel:edit-stale:after-formatter" {
        return Some((
            IssueClass::Harness,
            "the read check refused an edit after the kernel's own formatter",
        ));
    }
    if key.starts_with("kernel:") {
        return None;
    }
    let panicked = key.strip_prefix("panic:")?;
    let owner = panicked.split(':').next()?;
    (owner.starts_with("pa-") || owner == "prime-agent")
        .then_some((IssueClass::Code, "a prime-agent crate in the trace"))
}

/// `<agent dir>/learning/issues`.
#[must_use]
pub fn issues_dir(agent_dir: &Path) -> PathBuf {
    learning_dir(agent_dir).join("issues")
}

/// An issue id: lowercase hex, as [`issue_id`] makes them.
fn is_valid_issue_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 16 && id.chars().all(|ch| matches!(ch, '0'..='9' | 'a'..='f'))
}

/// `<issues>/<id>.json`; `None` for anything that is not an issue id.
fn issue_path(agent_dir: &Path, id: &str) -> Option<PathBuf> {
    is_valid_issue_id(id).then(|| issues_dir(agent_dir).join(format!("{id}.json")))
}

/// Read one issue file.
fn read_issue(path: &Path) -> Option<Issue> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Issue>(&text) {
        Ok(issue) => Some(issue),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "issue file is unreadable; skipping it");
            None
        }
    }
}

/// Every issue, oldest opened first.
#[must_use]
pub fn list_issues(agent_dir: &Path) -> Vec<Issue> {
    let Ok(entries) = std::fs::read_dir(issues_dir(agent_dir)) else {
        return Vec::new();
    };
    let mut issues: Vec<Issue> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| read_issue(&path))
        .collect();
    issues.sort_by(|a, b| a.opened_at.cmp(&b.opened_at).then(a.id.cmp(&b.id)));
    issues
}

/// The issue whose id is `id` or starts with it (when only one does).
///
/// # Errors
///
/// No issue matches, or several do.
pub fn find_issue(agent_dir: &Path, id: &str) -> Result<Issue, String> {
    if let Some(issue) = issue_path(agent_dir, id).and_then(|path| read_issue(&path)) {
        return Ok(issue);
    }
    let matches: Vec<Issue> = list_issues(agent_dir)
        .into_iter()
        .filter(|issue| !id.is_empty() && issue.id.starts_with(id))
        .collect();
    match matches.len() {
        1 => Ok(matches.into_iter().next().unwrap_or_else(|| unreachable!())),
        0 => Err(format!(
            "no issue has the id {id} (prime-agent learning issues lists them)"
        )),
        _ => Err(format!("{id} names several issues; give more of the id")),
    }
}

/// Write an issue (owner-only: evidence carries source excerpts), temp
/// file + rename.
///
/// # Errors
///
/// The directory or the file could not be written.
pub fn save_issue(agent_dir: &Path, issue: &Issue) -> std::io::Result<()> {
    let dir = issues_dir(agent_dir);
    crate::fs::create_private_dir(&dir)?;
    let path = issue_path(agent_dir, &issue.id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not an issue id: {}", issue.id),
        )
    })?;
    let staged = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(issue).map_err(std::io::Error::other)?;
    crate::fs::write_private_file_synced(&staged, format!("{text}\n").as_bytes(), false, true)?;
    std::fs::rename(&staged, &path)
}

/// How long a writer waits for the issue list's lock, and when a lock left
/// by a dead process is taken over.
const LOCK_ATTEMPTS: u32 = 500;
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(20);
const LOCK_STALE: std::time::Duration = std::time::Duration::from_secs(60);

/// Hold the issue list's lock (`<issues>/.lock`): every read-modify-write
/// of an issue (the consolidation pass, a fix's start and end, a review)
/// runs under it, so a pass never writes back a status a review changed.
///
/// # Errors
///
/// Another writer held it through every attempt, or the directory could
/// not be made.
pub(crate) fn issues_lock(agent_dir: &Path) -> std::io::Result<pa_core::platform::LockDir> {
    let dir = issues_dir(agent_dir);
    crate::fs::create_private_dir(&dir)?;
    let path = dir.join(".lock");
    for attempt in 0..LOCK_ATTEMPTS {
        match pa_core::platform::LockDir::acquire_at(&path, LOCK_STALE) {
            Ok(lock) => return Ok(lock),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if attempt + 1 < LOCK_ATTEMPTS {
                    std::thread::sleep(LOCK_RETRY);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        format!("{} stayed locked", path.display()),
    ))
}

/// Re-read issue `id` under the lock, `change` it, and save it.
///
/// # Errors
///
/// The lock, the issue, `change` or the save failed; nothing is saved
/// when `change` fails.
pub(crate) fn update_issue<T>(
    agent_dir: &Path,
    id: &str,
    change: impl FnOnce(&mut Issue) -> Result<T, String>,
) -> Result<(Issue, T), String> {
    let _lock =
        issues_lock(agent_dir).map_err(|error| format!("the issue list is locked: {error}"))?;
    let mut issue = find_issue(agent_dir, id)?;
    let value = change(&mut issue)?;
    save_issue(agent_dir, &issue).map_err(|error| error.to_string())?;
    Ok((issue, value))
}

/// The reasons the user gave for rejected fixes, newest last: the rules a
/// fixer reads (the case study's memory loop).
#[must_use]
pub fn rejection_rules(agent_dir: &Path) -> Vec<(String, String)> {
    let mut rules: Vec<(String, String, String)> = list_issues(agent_dir)
        .into_iter()
        .flat_map(|issue| {
            issue
                .reviews
                .into_iter()
                .filter(|review| review.verdict == Verdict::Rejected)
                .filter_map(move |review| Some((review.at, issue.key.clone(), review.reason?)))
        })
        .collect();
    rules.sort();
    rules
        .into_iter()
        .map(|(_, key, reason)| (key, reason))
        .collect()
}

#[cfg(test)]
mod tests;
