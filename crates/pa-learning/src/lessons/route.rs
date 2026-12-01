//! Where a lesson key goes: exactly one destination, decided from the key's
//! class and how far its fixed episodes spread.
//!
//! | class (from the key) | destination |
//! |---|---|
//! | crate or path fact: an unresolved import or undeclared crate, a missing method, field or variant, a private item, a git unknown ref | the project's memory, when 2 or more sessions of one project fixed it |
//! | tool misuse: a CLI's unknown flag or subcommand | the project's memory, when 2 or more sessions of one project fixed it; else a draft bash rule, when 2 or more sessions anywhere did |
//! | language habit: a clippy lint, any other rustc error code | the companion skill, when 2 or more sessions fixed it |
//! | everything else: test failures, formatting, panics, a missing program, push and merge failures, the kernel's own refusals | nothing (an automation, an issue, or a one-off) |
//!
//! A key whose every fix was a plain re-run, or whose error says the network
//! or a rate limit failed, is transient and never reaches this table.

use std::sync::LazyLock;

use pa_ledger::{COMMAND_FIX_PATH, Episode};
use regex::Regex;

/// Sessions a language habit or a tool misuse needs before it is a lesson.
pub const MIN_SESSIONS: usize = 2;
/// Sessions of one project a project fact needs before it is a lesson.
pub const MIN_PROJECT_SESSIONS: usize = 2;

/// The one place a lesson key is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// The project's memory, which both harnesses read.
    ProjectMemory,
    /// The agent-owned companion skill of the language.
    CompanionSkill,
    /// A draft bash rule built from the episode.
    DraftRule,
    /// Not a lesson.
    Nothing,
}

/// How far a key's fixed episodes spread, in distinct sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spread {
    /// Sessions in all projects.
    pub sessions: usize,
    /// Sessions in the one project with the most.
    pub best_project_sessions: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// A fact about one project's crates, paths or refs.
    ProjectFact,
    /// A CLI used wrongly: a project fact in one project, else a rule.
    ToolMisuse,
    /// A habit of the language, true in every project.
    Habit,
    Other,
}

/// rustc error codes that name something of the project's own code or its
/// dependencies (`E0599`: the method a crate does not have), not a habit of
/// the language.
const PROJECT_FACT_CODES: &[&str] = &[
    "E0061", "E0412", "E0425", "E0432", "E0433", "E0560", "E0599", "E0603", "E0609", "E0616",
    "E0624",
];

fn class(key: &str) -> Class {
    if let Some(rest) = key.strip_prefix("rustc:") {
        let code = rest.split([':', '@']).next().unwrap_or_default();
        return if PROJECT_FACT_CODES.contains(&code) {
            Class::ProjectFact
        } else {
            Class::Habit
        };
    }
    if key.starts_with("clippy:") {
        return Class::Habit;
    }
    if key.starts_with("cli:") {
        return Class::ToolMisuse;
    }
    if key.starts_with("git:unknown-revision") || key.starts_with("git:unknown-pathspec") {
        return Class::ProjectFact;
    }
    Class::Other
}

/// The identity of a lesson: a habit's key without the crate it was met in
/// (`rustc:E0277:unsatisfied:Send@pa-core` and the same error in another
/// crate are one habit); any other key as it is.
#[must_use]
pub fn lesson_key(key: &str) -> String {
    if class(key) == Class::Habit {
        key.split('@').next().unwrap_or(key).to_string()
    } else {
        key.to_string()
    }
}

/// The destination of `key` given its spread.
#[must_use]
pub fn destination(key: &str, spread: Spread) -> Destination {
    let in_one_project = spread.best_project_sessions >= MIN_PROJECT_SESSIONS;
    match class(key) {
        Class::ProjectFact | Class::ToolMisuse if in_one_project => Destination::ProjectMemory,
        Class::ToolMisuse if spread.sessions >= MIN_SESSIONS => Destination::DraftRule,
        Class::Habit if spread.sessions >= MIN_SESSIONS => Destination::CompanionSkill,
        Class::ProjectFact | Class::ToolMisuse | Class::Habit | Class::Other => {
            Destination::Nothing
        }
    }
}

static TRANSIENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)timed? ?out|connection (?:reset|refused|closed)|could not resolve host|temporary failure in name resolution|network is unreachable|too many requests|rate.?limit|service unavailable|spurious|flaky",
    )
    .unwrap_or_else(|error| panic!("invalid built-in pattern: {error}"))
});

/// Whether an episode shows a transient failure, not a mistake: its fix was
/// the same command run again, or its error names the network, a timeout or
/// a rate limit. Such an episode is no evidence for a lesson.
#[must_use]
pub fn is_transient(episode: &Episode) -> bool {
    let rerun = match (&episode.fix[..], episode.command.as_deref()) {
        ([hunk], Some(command)) => hunk.path == COMMAND_FIX_PATH && same_words(command, &hunk.diff),
        _ => false,
    };
    rerun || TRANSIENT.is_match(&episode.excerpt)
}

fn same_words(left: &str, right: &str) -> bool {
    left.split_whitespace().eq(right.split_whitespace())
}
