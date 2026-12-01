//! One lesson line: a trigger and an action, taken from the key and from the
//! episode that fixed it, never composed by a model. A line carries its
//! provenance: the key, how many sessions fixed it, and when it was last seen.
//!
//! Two layouts share the parts. The companion skill keeps one physical line
//! per key (`- trigger -> action (`key`; 3 sessions; last seen 2026-12-01)`),
//! which is what its 25-line cap counts. A project's memory file keeps the
//! fact and, below it, a provenance line.

use std::path::Path;
use std::sync::LazyLock;

use pa_ledger::{CELL_FIX_PATH, COMMAND_FIX_PATH, Episode};
use regex::Regex;

/// Longest trigger and longest quoted code piece in a line (characters).
const MAX_TRIGGER_CHARS: usize = 110;
const MAX_CODE_CHARS: usize = 90;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern)
        .unwrap_or_else(|error| panic!("invalid built-in pattern {pattern}: {error}"))
}

static HEADLINE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?m)^(?:error|warning)(?:\[E\d{4}\])?: (.+)$"));
static NUMBERED: LazyLock<Regex> = LazyLock::new(|| regex(r"^\s*\d+ (.*)$"));
static DEPENDENCY: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^[A-Za-z0-9_-]+(?:\.workspace)?\s*=|^[A-Za-z0-9_-]+\.\w+\s*="));
static INLINE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^- (?P<text>.+) \(`(?P<key>[^`]+)`; (?P<n>\d+) sessions?; last seen (?P<date>\d{4}-\d{2}-\d{2})\)$",
    )
});
static PROVENANCE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^  - provenance: `(?P<key>[^`]+)`, (?P<n>\d+) sessions?, last seen (?P<date>\d{4}-\d{2}-\d{2})$",
    )
});

/// One lesson: what it says, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The lesson's key: the line's identity, so a repeat updates the line.
    pub key: String,
    /// The trigger and the action, one line.
    pub text: String,
    /// Distinct sessions that fixed it.
    pub sessions: usize,
    /// `YYYY-MM-DD` of the newest fix.
    pub last_seen: String,
}

impl Entry {
    fn provenance(&self, separator: &str) -> String {
        let noun = if self.sessions == 1 {
            "session"
        } else {
            "sessions"
        };
        format!(
            "`{}`{separator}{} {noun}{separator}last seen {}",
            self.key, self.sessions, self.last_seen
        )
    }

    /// The companion skill's single line.
    #[must_use]
    pub fn inline(&self) -> String {
        format!("- {} ({})", self.text, self.provenance("; "))
    }

    /// A project memory file's fact with its provenance line.
    #[must_use]
    pub fn block(&self) -> String {
        format!("- {}\n  - provenance: {}", self.text, self.provenance(", "))
    }
}

/// The entry a companion skill line holds.
#[must_use]
pub fn parse_inline(line: &str) -> Option<Entry> {
    let captures = INLINE.captures(line.trim_end())?;
    Some(Entry {
        key: captures["key"].to_string(),
        text: captures["text"].to_string(),
        sessions: captures["n"].parse().ok()?,
        last_seen: captures["date"].to_string(),
    })
}

/// The entries a project memory file holds: each fact line followed by its
/// provenance line. A fact without one is not ours and is left alone.
#[must_use]
pub fn parse_blocks(text: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut previous: Option<&str> = None;
    for line in text.lines() {
        if let (Some(fact), Some(captures)) = (previous, PROVENANCE.captures(line))
            && let Some(text) = fact.strip_prefix("- ")
            && let Ok(sessions) = captures["n"].parse()
        {
            entries.push(Entry {
                key: captures["key"].to_string(),
                text: text.to_string(),
                sessions,
                last_seen: captures["date"].to_string(),
            });
        }
        previous = Some(line);
    }
    entries
}

/// Who reads the line: a project's memory may name its files; a habit
/// holds in every project and names none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    Project,
    Habit,
}

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}...", text[..cut].trim_end()),
        None => text.to_string(),
    }
}

/// `text` as one markdown code span: one line, its backticks kept (a span
/// that holds one is fenced with two, which is what `clippy::doc_markdown`
/// is about).
fn code_span(text: &str) -> String {
    let flat = clip(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        MAX_CODE_CHARS,
    );
    if flat.contains("``") {
        format!("`{}`", flat.replace('`', "'"))
    } else if flat.contains('`') {
        format!("`` {flat} ``")
    } else {
        format!("`{flat}`")
    }
}

fn headline(excerpt: &str) -> Option<String> {
    HEADLINE
        .captures(excerpt)
        .map(|captures| clip(captures[1].trim(), MAX_TRIGGER_CHARS))
}

/// What goes wrong, from the key and the error's own headline.
fn trigger(key: &str, episode: &Episode, audience: Audience) -> Option<String> {
    let mut parts = key.splitn(4, ':');
    match (parts.next()?, parts.next()) {
        ("clippy", Some(lint)) => {
            let note = headline(&episode.excerpt).map(|text| format!(" ({text})"));
            Some(format!("`clippy::{lint}`{}", note.unwrap_or_default()))
        }
        ("rustc", Some(code)) => {
            let krate = key
                .rsplit_once('@')
                .map(|(_, krate)| krate)
                .filter(|_| audience == Audience::Project);
            let what = headline(&episode.excerpt)
                .map_or_else(|| code.to_string(), |text| format!("{code} {text}"));
            Some(match krate {
                Some(krate) => format!("`{krate}`: {what}"),
                None => what,
            })
        }
        ("cli", Some(program)) => {
            let kind = parts.next()?;
            let argument = parts.next()?;
            let noun = if kind == "unknown-subcommand" {
                "subcommand"
            } else {
                "option"
            };
            Some(format!("`{program}` has no {noun} `{argument}`"))
        }
        ("git", Some("unknown-revision")) => Some(match parts.next() {
            Some(name) => format!("git: unknown revision `{name}`"),
            None => "git: unknown revision".to_string(),
        }),
        ("git", Some("unknown-pathspec")) => Some(match parts.next() {
            Some(name) => format!("git: no path `{name}`"),
            None => "git: no such path".to_string(),
        }),
        _ => None,
    }
}

/// A diff's first removed and first added line that say something (a line
/// of brackets does not). The edit tool numbers its lines (`+12 text`).
fn changed_lines(diff: &str) -> (Option<String>, Option<String>) {
    let meaningful = |line: &str| line.chars().filter(|ch| ch.is_alphanumeric()).count() >= 2;
    let mut removed = None;
    let mut added = None;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        let slot = match line.chars().next() {
            Some('-') => &mut removed,
            Some('+') => &mut added,
            _ => continue,
        };
        let rest = &line[1..];
        let code = NUMBERED
            .captures(rest)
            .map_or(rest, |captures| {
                captures.get(1).map_or(rest, |found| found.as_str())
            })
            .trim();
        if slot.is_none() && meaningful(code) {
            *slot = Some(code.to_string());
        }
    }
    (removed, added)
}

/// `path` as the reader's project knows it.
fn shown_path(path: &str, project: &str) -> String {
    if let Ok(relative) = Path::new(path).strip_prefix(project) {
        return relative.display().to_string();
    }
    if !Path::new(path).is_absolute() {
        return path.to_string();
    }
    if let Some((_, rest)) = path.split_once("/crates/") {
        return format!("crates/{rest}");
    }
    let parts: Vec<&str> = path.rsplit('/').take(2).collect();
    parts.into_iter().rev().collect::<Vec<_>>().join("/")
}

/// What fixed it: the edit's changed line, or the command that then ran
/// clean (only for a CLI or git key, where the command is the fix).
fn action(key: &str, episode: &Episode, audience: Audience) -> Option<String> {
    let edit = episode
        .fix
        .iter()
        .find(|hunk| hunk.path != COMMAND_FIX_PATH && hunk.path != CELL_FIX_PATH);
    if let Some(hunk) = edit {
        let (removed, added) = changed_lines(&hunk.diff);
        let file = shown_path(&hunk.path, &episode.project);
        let place = match audience {
            Audience::Project => format!(" in {file}"),
            Audience::Habit => String::new(),
        };
        return match (removed, added) {
            (_, Some(added))
                if hunk.path.ends_with("Cargo.toml") && DEPENDENCY.is_match(&added) =>
            {
                Some(format!("add {} to {file}", code_span(&added)))
            }
            (Some(removed), Some(added)) => Some(format!(
                "change {} to {}{place}",
                code_span(&removed),
                code_span(&added)
            )),
            (None, Some(added)) => Some(format!("add {}{place}", code_span(&added))),
            (Some(removed), None) => Some(format!("remove {}{place}", code_span(&removed))),
            (None, None) => None,
        };
    }
    let command = episode
        .fix
        .iter()
        .find(|hunk| hunk.path == COMMAND_FIX_PATH)?;
    let mut parts = key.splitn(3, ':');
    let names_the_tool = match (parts.next()?, parts.next()) {
        ("cli", Some(program)) => command
            .diff
            .split_whitespace()
            .any(|word| word.rsplit('/').next() == Some(program)),
        ("git", _) => command.diff.split_whitespace().next() == Some("git"),
        _ => false,
    };
    names_the_tool.then(|| format!("run {}", code_span(&command.diff)))
}

/// The line for `key`, from the episode that fixed it; `None` when the
/// episode shows no concrete change (a lesson without an action is advice,
/// and the miner found advice does not work).
#[must_use]
pub fn lesson_text(key: &str, episode: &Episode, audience: Audience) -> Option<String> {
    let trigger = trigger(key, episode, audience)?;
    let action = action(key, episode, audience)?;
    Some(format!("{trigger} -> {action}"))
}

/// `YYYY-MM-DD` of an ISO timestamp.
#[must_use]
pub fn date_of(timestamp: &str) -> String {
    timestamp.chars().take(10).collect()
}
