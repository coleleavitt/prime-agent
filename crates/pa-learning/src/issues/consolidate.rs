//! The consolidation pass: every project's episodes and session records,
//! grouped by key across sessions. A key the classifier calls the
//! harness's fault or fixable in code, met in [`MIN_ISSUE_SESSIONS`] or more
//! sessions, opens one issue; a key that has an issue only adds its new
//! evidence. Then the outer loop: for a merged fix, the sessions on builds
//! that contain it and ran the key's kind are compared with the sessions on
//! builds without it; [`CLEAN_SESSIONS_TO_CLOSE`] clean ones close the issue,
//! one that met the key again reopens it with that evidence.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use pa_ledger::{EpisodeFile, SessionRecord, load_episode_files};

use super::{
    Evidence,
    ISSUE_VERSION,
    Issue,
    IssueStatus,
    MAX_EVIDENCE,
    MAX_ISSUE_SESSIONS,
    Outcome,
    classify,
    issue_id,
    issues_lock,
    list_issues,
    save_issue,
};

/// Sessions a key must recur in before it is an issue.
pub const MIN_ISSUE_SESSIONS: usize = 2;
/// Clean sessions on builds with a merged fix that close its issue.
pub const CLEAN_SESSIONS_TO_CLOSE: usize = 3;

/// Whether a build contains a commit: the outer loop's question about a
/// merged fix. Implementations answer from a git repository; a test answers
/// from a table.
pub trait Ancestry {
    /// `Some(true)` when the commit `build` contains `commit` in `repo`,
    /// `Some(false)` when it does not, `None` when the repository cannot
    /// tell (a commit it does not have).
    fn includes(&self, repo: &Path, commit: &str, build: &str) -> Option<bool>;
}

/// [`Ancestry`] from `git merge-base --is-ancestor`, cached per pass.
#[derive(Debug, Default)]
pub struct GitAncestry {
    cache: RefCell<HashMap<(PathBuf, String, String), Option<bool>>>,
}

impl Ancestry for GitAncestry {
    fn includes(&self, repo: &Path, commit: &str, build: &str) -> Option<bool> {
        let key = (repo.to_path_buf(), commit.to_string(), build.to_string());
        if let Some(known) = self.cache.borrow().get(&key) {
            return *known;
        }
        let answer = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["merge-base", "--is-ancestor", commit, build])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()
            .and_then(|status| match status.code() {
                Some(0) => Some(true),
                Some(1) => Some(false),
                _ => None,
            });
        self.cache.borrow_mut().insert(key, answer);
        answer
    }
}

/// What a pass changed, by issue id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConsolidationReport {
    pub opened: Vec<String>,
    pub updated: Vec<String>,
    pub closed: Vec<String>,
    pub reopened: Vec<String>,
}

/// One key across every session.
#[derive(Debug, Default)]
struct KeyStats {
    kind: String,
    sessions: BTreeSet<String>,
    occurrences: u64,
    /// The newest evidence per session.
    evidence: BTreeMap<String, Evidence>,
}

fn record_evidence(
    file: &EpisodeFile,
    record: &SessionRecord,
    excerpt: &str,
    runs: u32,
) -> Evidence {
    Evidence {
        session: record.session.clone(),
        project: file.project.clone(),
        build: record.build.clone(),
        at: record.updated_at.clone(),
        excerpt: excerpt.to_string(),
        failed_runs: runs,
        fix: Vec::new(),
    }
}

/// Group every key the stores hold, skipping the projects in `skip` (the
/// fixers' own worktrees: a fixer reproducing a key is not a recurrence).
fn key_stats(files: &[EpisodeFile], skip: &HashSet<String>) -> BTreeMap<String, KeyStats> {
    let mut stats: BTreeMap<String, KeyStats> = BTreeMap::new();
    for file in files.iter().filter(|file| !skip.contains(&file.project)) {
        let mut recorded: HashSet<(String, String)> = HashSet::new();
        for record in &file.sessions {
            for (key, seen) in &record.keys {
                let entry = stats.entry(key.clone()).or_default();
                entry.kind.clone_from(&seen.kind);
                entry.sessions.insert(record.session.clone());
                entry.occurrences += u64::from(seen.runs);
                entry.evidence.insert(
                    record.session.clone(),
                    record_evidence(file, record, &seen.excerpt, seen.runs),
                );
                recorded.insert((key.clone(), record.session.clone()));
            }
        }
        for episode in &file.episodes {
            let entry = stats.entry(episode.key.clone()).or_default();
            entry.kind.clone_from(&episode.kind);
            entry.sessions.insert(episode.session.clone());
            if !recorded.contains(&(episode.key.clone(), episode.session.clone())) {
                entry.occurrences += u64::from(episode.failed_runs);
            }
            // An episode's evidence (with its fix) wins over the record's.
            entry.evidence.insert(
                episode.session.clone(),
                Evidence {
                    session: episode.session.clone(),
                    project: episode.project.clone(),
                    build: episode.build.clone(),
                    at: episode.at.clone(),
                    excerpt: episode.excerpt.clone(),
                    failed_runs: episode.failed_runs,
                    fix: episode.fix.clone(),
                },
            );
        }
    }
    stats
}

/// Merge `stats` into `issue`; whether anything changed.
fn attach(issue: &mut Issue, stats: &KeyStats, now: &str) -> bool {
    let new_sessions: Vec<&String> = stats
        .sessions
        .iter()
        .filter(|session| !issue.sessions.contains(session))
        .collect();
    let mut changed = !new_sessions.is_empty() || issue.occurrences != stats.occurrences;
    for session in &new_sessions {
        issue.sessions.push((*session).clone());
    }
    let excess = issue.sessions.len().saturating_sub(MAX_ISSUE_SESSIONS);
    issue.sessions.drain(..excess);
    issue.occurrences = stats.occurrences;
    for evidence in stats.evidence.values() {
        match issue
            .evidence
            .iter_mut()
            .find(|held| held.session == evidence.session)
        {
            Some(held) if held != evidence && (held.fix.is_empty() || !evidence.fix.is_empty()) => {
                *held = evidence.clone();
                changed = true;
            }
            Some(_) => {}
            None => {
                issue.evidence.push(evidence.clone());
                changed = true;
            }
        }
    }
    issue.evidence.sort_by(|a, b| a.at.cmp(&b.at));
    let excess = issue.evidence.len().saturating_sub(MAX_EVIDENCE);
    issue.evidence.drain(..excess);
    if !new_sessions.is_empty() {
        issue.note(
            now,
            format!(
                "{} new session(s) met the key ({} in all)",
                new_sessions.len(),
                issue.sessions.len()
            ),
        );
    } else if changed {
        issue.updated_at = now.to_string();
    }
    changed
}

fn open_issue(key: &str, stats: &KeyStats, now: &str) -> Option<Issue> {
    let (class, reason) = classify(key)?;
    let mut issue = Issue {
        version: ISSUE_VERSION,
        id: issue_id(key),
        key: key.to_string(),
        kind: stats.kind.clone(),
        class,
        class_reason: reason.to_string(),
        status: IssueStatus::Open,
        opened_at: now.to_string(),
        updated_at: now.to_string(),
        sessions: Vec::new(),
        occurrences: 0,
        evidence: Vec::new(),
        attempts: Vec::new(),
        reviews: Vec::new(),
        merged: None,
        outcome: None,
        log: Vec::new(),
    };
    attach(&mut issue, stats, now);
    issue.log.clear();
    issue.note(
        now,
        format!(
            "opened: {} in {} sessions ({})",
            key,
            issue.sessions.len(),
            class.label()
        ),
    );
    Some(issue)
}

/// The outer loop over one merged (or closed) issue; whether it changed.
fn watch_merged(
    issue: &mut Issue,
    files: &[EpisodeFile],
    ancestry: &dyn Ancestry,
    now: &str,
    report: &mut ConsolidationReport,
) -> bool {
    let Some(merged) = issue.merged.clone() else {
        return false;
    };
    let before = issue.outcome.clone().unwrap_or_default();
    let mut outcome = Outcome {
        clean_sessions: before.clean_sessions.clone(),
        recurrences: before.recurrences.clone(),
        before_sessions: 0,
        before_hits: 0,
    };
    let mut recurred: Option<Evidence> = None;
    for file in files {
        for record in &file.sessions {
            if !record.kinds.contains(&issue.kind) {
                continue;
            }
            let Some(build) = record.build.commit.as_deref() else {
                continue;
            };
            let hit = record.keys.get(&issue.key);
            match ancestry.includes(&merged.repo, &merged.commit, build) {
                Some(true) => match hit {
                    Some(seen) => {
                        if !outcome
                            .recurrences
                            .iter()
                            .any(|held| held.session == record.session)
                        {
                            let evidence = record_evidence(file, record, &seen.excerpt, seen.runs);
                            outcome.recurrences.push(evidence.clone());
                            recurred.get_or_insert(evidence);
                        }
                        outcome
                            .clean_sessions
                            .retain(|held| held != &record.session);
                    }
                    None => {
                        if !outcome.clean_sessions.contains(&record.session) {
                            outcome.clean_sessions.push(record.session.clone());
                        }
                    }
                },
                Some(false) => {
                    outcome.before_sessions += 1;
                    outcome.before_hits += u64::from(hit.is_some());
                }
                None => {}
            }
        }
    }
    let mut changed = issue.outcome.as_ref() != Some(&outcome);
    issue.outcome = Some(outcome);
    if let Some(evidence) = recurred {
        issue.status = IssueStatus::Open;
        issue.note(
            now,
            format!(
                "reopened: the key recurred in session {} on build {}, which contains the fix {}",
                evidence.session,
                evidence.build.commit.as_deref().unwrap_or("?"),
                merged.commit
            ),
        );
        report.reopened.push(issue.id.clone());
        return true;
    }
    let clean = issue
        .outcome
        .as_ref()
        .map_or(0, |outcome| outcome.clean_sessions.len());
    if issue.status == IssueStatus::Merged && clean >= CLEAN_SESSIONS_TO_CLOSE {
        issue.status = IssueStatus::Closed;
        issue.note(
            now,
            format!("closed: {clean} sessions on builds with the fix ran without the key"),
        );
        report.closed.push(issue.id.clone());
        changed = true;
    }
    if changed {
        issue.updated_at = now.to_string();
    }
    changed
}

/// Run the pass over `agent_dir`'s episode stores and issue files.
///
/// # Errors
///
/// The issue list stayed locked, or an issue file could not be written.
pub fn consolidate(
    agent_dir: &Path,
    now: &str,
    ancestry: &dyn Ancestry,
) -> std::io::Result<ConsolidationReport> {
    let _lock = issues_lock(agent_dir)?;
    let files = load_episode_files(agent_dir);
    let mut issues: BTreeMap<String, Issue> = list_issues(agent_dir)
        .into_iter()
        .map(|issue| (issue.id.clone(), issue))
        .collect();
    let fixer_worktrees: HashSet<String> = issues
        .values()
        .flat_map(|issue| issue.attempts.iter())
        .map(|attempt| attempt.worktree.to_string_lossy().into_owned())
        .collect();
    let mut report = ConsolidationReport::default();
    let mut dirty: BTreeSet<String> = BTreeSet::new();
    for (key, stats) in key_stats(&files, &fixer_worktrees) {
        if classify(&key).is_none() {
            continue;
        }
        let id = issue_id(&key);
        if let Some(issue) = issues.get_mut(&id) {
            if attach(issue, &stats, now) {
                dirty.insert(id.clone());
                report.updated.push(id);
            }
        } else if stats.sessions.len() >= MIN_ISSUE_SESSIONS
            && let Some(issue) = open_issue(&key, &stats, now)
        {
            dirty.insert(id.clone());
            report.opened.push(id.clone());
            issues.insert(id, issue);
        }
    }
    let watched: Vec<EpisodeFile> = files
        .iter()
        .filter(|file| !fixer_worktrees.contains(&file.project))
        .cloned()
        .collect();
    for issue in issues.values_mut() {
        if matches!(issue.status, IssueStatus::Merged | IssueStatus::Closed)
            && watch_merged(issue, &watched, ancestry, now, &mut report)
        {
            dirty.insert(issue.id.clone());
        }
    }
    for id in &dirty {
        if let Some(issue) = issues.get(id) {
            save_issue(agent_dir, issue)?;
        }
    }
    report
        .updated
        .retain(|id| !report.reopened.contains(id) && !report.closed.contains(id));
    Ok(report)
}
