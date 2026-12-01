//! The lessons pass: every project's fixed episodes, grouped by key across
//! sessions, routed to one destination each and written there.
//!
//! A key is a lesson only from 2 or more sessions (2 or more of one project
//! for a project fact). Each lesson has one line in its destination: a repeat
//! replaces the line in place. Nothing is written when nothing changed, so
//! running the pass again is free.

use std::collections::BTreeMap;
use std::path::PathBuf;

use pa_core::definitions::{DefinitionKind, Severity, proposals, scan};
use pa_core::resources::auto_memory::{claude_code_overlay_sources, memory_dir};
use pa_ledger::load_episode_files;
use pa_memory::{MemoryDb, TreeScope};
use pa_rules::{AddRuleError, add_draft_rule};

use super::collect::{Evidence, Project, collect};
use super::companion::{self, Written};
use super::coverage::OwnerSkill;
use super::facts::{Tier, write_facts};
use super::proposal;
use super::route::{Destination, MIN_PROJECT_SESSIONS, destination};
use super::rule::draft_rule;
use super::state::LessonState;
use super::text::{Audience, Entry, date_of, lesson_text};
use crate::backfill::parse_iso_ms;
use crate::issues::{fixer_worktrees, issues_lock, list_issues};

/// The skill whose gaps the companion fills and the proposals go to.
pub const OWNER_SKILL: &str = "rust";

/// Where prime-agent's own project memory lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectMemory {
    /// `memory.db`, written through the memory crate (the build has the
    /// `memory` feature).
    Database,
    /// Plain files in the project's auto-memory directory.
    Files,
}

/// What the pass reads and writes around the agent directory.
#[derive(Debug, Clone)]
pub struct LessonEnv {
    pub agent_dir: PathBuf,
    /// Where the user's skill (`rust`) may live: the directories holding
    /// `<name>/SKILL.md`.
    pub skill_roots: Vec<PathBuf>,
    pub memory: ProjectMemory,
    /// Claude Code's memory root (its `projects/<slug>/memory` directories
    /// are written when `projects` exists); `None` skips Claude Code.
    pub claude_memory_root: Option<PathBuf>,
}

impl LessonEnv {
    /// The locations on this machine: the agent's skills and Claude Code's
    /// (`~/.claude/skills`), and Claude Code's memory root.
    #[must_use]
    pub fn from_environment(agent_dir: &std::path::Path, memory: ProjectMemory) -> Self {
        let claude = pa_core::settings::claude_code::ClaudePaths::resolve(agent_dir);
        let mut skill_roots = vec![agent_dir.join("skills")];
        skill_roots.extend(claude.claude_dir.map(|dir| dir.join("skills")));
        Self {
            agent_dir: agent_dir.to_path_buf(),
            skill_roots,
            memory,
            claude_memory_root: claude.memory_root,
        }
    }
}

/// What one pass changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct LessonReport {
    /// `<project slug>: <key>` for each project fact written or replaced.
    pub facts: Vec<String>,
    /// The keys written to the companion skill.
    pub skill: Vec<String>,
    /// Keys the 25-line cap pushed out of the companion skill.
    pub dropped: Vec<String>,
    /// Keys the user's skill already says (not written).
    pub covered: Vec<String>,
    /// Draft rules stored.
    pub rules: Vec<String>,
    /// Proposals made to the user's skill.
    pub proposed: Vec<String>,
    /// Things that went wrong, one line each.
    pub errors: Vec<String>,
}

impl LessonReport {
    /// Whether the pass wrote nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.facts.is_empty()
            && self.skill.is_empty()
            && self.rules.is_empty()
            && self.proposed.is_empty()
    }
}

/// Whether the safety scan would refuse `text` (a secret in a source line).
fn blocked(text: &str) -> bool {
    scan::scan(text)
        .iter()
        .any(|finding| finding.severity == Severity::Block)
}

fn entry_of(
    key: &str,
    evidence: &Evidence,
    slug: Option<&str>,
    audience: Audience,
) -> Option<Entry> {
    let newest = evidence.newest(slug)?;
    let text = lesson_text(key, &newest.episode, audience)?;
    (!blocked(&text)).then(|| Entry {
        key: key.to_string(),
        text,
        sessions: evidence.sessions(slug).len(),
        last_seen: date_of(&newest.episode.at),
    })
}

/// Write `entries` to a project's memory: prime-agent's own tier, and
/// Claude Code's when it has a `projects` directory. The keys either tier
/// got new or different.
fn write_project(
    env: &LessonEnv,
    project: &Project,
    entries: &[Entry],
) -> Result<Vec<String>, String> {
    let own = match env.memory {
        ProjectMemory::Database => {
            let db = MemoryDb::open(&env.agent_dir).map_err(|error| error.to_string())?;
            db.import_project_files(&project.slug, &memory_dir(&env.agent_dir, &project.root))
                .map_err(|error| error.to_string())?;
            Tier::Database {
                db,
                scope: TreeScope::Project(project.slug.clone()),
            }
        }
        ProjectMemory::Files => Tier::Directory(memory_dir(&env.agent_dir, &project.root)),
    };
    let mut changed = write_facts(&own, entries)?;
    if let Some(root) = env
        .claude_memory_root
        .as_deref()
        .filter(|root| root.join("projects").is_dir())
        && let Some(source) = claude_code_overlay_sources(root, &project.root).first()
    {
        for key in write_facts(&Tier::Directory(source.dir.clone()), entries)? {
            if !changed.contains(&key) {
                changed.push(key);
            }
        }
    }
    Ok(changed)
}

/// Run the pass.
///
/// # Errors
///
/// The learning lock stayed held by another pass. A failed write is in the
/// report's `errors`, not here, so one broken destination blocks no other.
pub fn consolidate_lessons(env: &LessonEnv, now: &str) -> std::io::Result<LessonReport> {
    let _lock = issues_lock(&env.agent_dir)?;
    let now_ms = parse_iso_ms(now).unwrap_or_default();
    let files = load_episode_files(&env.agent_dir);
    let evidence = collect(&files, &fixer_worktrees(&list_issues(&env.agent_dir)));
    let owner = OwnerSkill::find(&env.skill_roots, OWNER_SKILL);
    let mut report = LessonReport::default();
    let mut facts: BTreeMap<String, (Project, Vec<Entry>)> = BTreeMap::new();
    let mut habits: Vec<Entry> = Vec::new();
    for (key, found) in &evidence {
        match destination(key, found.spread()) {
            Destination::Nothing => {}
            Destination::ProjectMemory => {
                for (slug, project) in found.projects() {
                    if found.sessions(Some(slug)).len() < MIN_PROJECT_SESSIONS {
                        continue;
                    }
                    if let Some(entry) = entry_of(key, found, Some(slug), Audience::Project) {
                        facts
                            .entry(slug.to_string())
                            .or_insert_with(|| (project.clone(), Vec::new()))
                            .1
                            .push(entry);
                    }
                }
            }
            Destination::CompanionSkill => {
                if owner.as_ref().is_some_and(|owner| owner.covers(key)) {
                    report.covered.push(key.clone());
                } else if let Some(entry) = entry_of(key, found, None, Audience::Habit) {
                    habits.push(entry);
                }
            }
            Destination::DraftRule => {
                let Some(fixed) = found
                    .fixed
                    .iter()
                    .filter(|fixed| fixed.episode.command.is_some())
                    .max_by(|a, b| a.episode.at.cmp(&b.episode.at))
                else {
                    continue;
                };
                let sessions = found.sessions(None).len();
                let Some((id, yaml)) = draft_rule(key, &fixed.episode, sessions, &date_of(now))
                else {
                    continue;
                };
                if blocked(&yaml) {
                    continue;
                }
                match add_draft_rule(&env.agent_dir, &fixed.project.root, &yaml) {
                    Ok(_) => report.rules.push(id),
                    Err(AddRuleError::Exists(_)) => {}
                    Err(AddRuleError::Refused(why)) => {
                        report.errors.push(format!("rule {id} not stored: {why}"));
                    }
                }
            }
        }
    }
    for (slug, (project, entries)) in facts {
        if !project.root.exists() {
            continue;
        }
        match write_project(env, &project, &entries) {
            Ok(changed) => report
                .facts
                .extend(changed.iter().map(|key| format!("{slug}: {key}"))),
            Err(error) => report
                .errors
                .push(format!("project memory {slug}: {error}")),
        }
    }
    write_companion(env, owner.as_ref(), &habits, now, now_ms, &mut report);
    propose(env, owner.as_ref(), &habits, now, now_ms, &mut report);
    Ok(report)
}

fn write_companion(
    env: &LessonEnv,
    owner: Option<&OwnerSkill>,
    habits: &[Entry],
    now: &str,
    now_ms: i64,
    report: &mut LessonReport,
) {
    match companion::write(&env.agent_dir, habits, owner, now, now_ms) {
        Ok(Written::Saved {
            changed, dropped, ..
        }) => {
            report.skill = changed;
            report.dropped = dropped;
        }
        Ok(Written::Unchanged) => {}
        Ok(Written::NotOurs) => report.errors.push(format!(
            "skill {} exists and is not agent-owned: left alone",
            companion::COMPANION
        )),
        Err(error) => report
            .errors
            .push(format!("skill {}: {error}", companion::COMPANION)),
    }
}

/// At most one proposal per skill every 30 days: the habits with 3 or more
/// sessions that the skill does not say, under one of its headings.
fn propose(
    env: &LessonEnv,
    owner: Option<&OwnerSkill>,
    habits: &[Entry],
    now: &str,
    now_ms: i64,
    report: &mut LessonReport,
) {
    let Some(owner) = owner else {
        return;
    };
    let mut state = LessonState::load(&env.agent_dir);
    if !proposal::due(state.skills.get(OWNER_SKILL), now_ms) {
        return;
    }
    let asked = state
        .skills
        .get(OWNER_SKILL)
        .map(|history| history.proposed_keys.clone())
        .unwrap_or_default();
    let mut picks: Vec<&Entry> = habits
        .iter()
        .filter(|entry| entry.sessions >= proposal::MIN_SESSIONS && !asked.contains(&entry.key))
        .collect();
    picks.sort_by(|a, b| b.sessions.cmp(&a.sessions).then_with(|| a.key.cmp(&b.key)));
    picks.truncate(proposal::MAX_LINES);
    if picks.is_empty() {
        return;
    }
    let lines: Vec<String> = picks.iter().map(|entry| proposal::line(entry)).collect();
    let Some((text, heading)) = proposal::insert_under_heading(owner.skill_text(), &lines) else {
        return;
    };
    let keys: Vec<String> = picks.iter().map(|entry| entry.key.clone()).collect();
    let reason = format!(
        "{} line(s) under \"{heading}\" for errors fixed in {} or more sessions that this skill does not name: {}",
        keys.len(),
        proposal::MIN_SESSIONS,
        keys.join(", ")
    );
    match proposals::create(
        &env.agent_dir,
        DefinitionKind::Skill,
        OWNER_SKILL,
        owner.skill_file(),
        &text,
        Some(&reason),
        "lessons",
    ) {
        Ok(made) => {
            report.proposed.push(made.id);
            let history = state.skills.entry(OWNER_SKILL.to_string()).or_default();
            history.last_proposed_at = Some(now.to_string());
            history.proposed_keys.extend(keys);
            if let Err(error) = state.save(&env.agent_dir) {
                report
                    .errors
                    .push(format!("lesson state not saved: {error}"));
            }
        }
        Err(error) => report
            .errors
            .push(format!("proposal for {OWNER_SKILL}: {error}")),
    }
}
