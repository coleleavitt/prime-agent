//! Batched proposals into the user's own skill: lines for the keys that
//! reached [`MIN_SESSIONS`] sessions and that the skill does not say, added
//! under an existing heading, at most one proposal per skill every
//! [`MIN_INTERVAL_DAYS`] days. The text is the skill with those lines
//! inserted at the end of one section (never a rewrite); the user accepts or
//! rejects it through `prime-agent proposals`, where it waits beside every
//! other proposed change to their skills.

use super::state::SkillProposals;
use super::text::Entry;
use crate::backfill::parse_iso_ms;

/// Sessions a key needs before it is proposed to the user's skill.
pub const MIN_SESSIONS: usize = 3;
/// Days between two proposals to one skill.
pub const MIN_INTERVAL_DAYS: i64 = 30;
/// Lines in one proposal.
pub const MAX_LINES: usize = 10;
/// The headings a proposal may go under, in order of preference.
const HEADINGS: &[&str] = &["Anti-slop quick pass"];
/// A heading holding one of these words is the fallback.
const HEADING_WORDS: &[&str] = &["slop", "lint", "clippy"];

const DAY_MS: i64 = 86_400_000;

/// Whether `skill` may be asked now: it was never asked, or the last
/// proposal is 30 days old.
#[must_use]
pub fn due(history: Option<&SkillProposals>, now_ms: i64) -> bool {
    history
        .and_then(|history| history.last_proposed_at.as_deref())
        .and_then(parse_iso_ms)
        .is_none_or(|last| now_ms - last >= MIN_INTERVAL_DAYS * DAY_MS)
}

/// A markdown heading: its level and title, outside code fences.
fn headings(lines: &[&str]) -> Vec<(usize, usize, String)> {
    let mut found = Vec::new();
    let mut fenced = false;
    for (index, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        let level = line.chars().take_while(|ch| *ch == '#').count();
        if !fenced && (1..=6).contains(&level) && line[level..].starts_with(' ') {
            found.push((index, level, line[level..].trim().to_string()));
        }
    }
    found
}

/// `text` with `lines` added at the end of the section the heading names
/// (`HEADINGS`, else a heading about slop, lints or clippy), and the
/// heading used. `None` when the skill has no such section.
#[must_use]
pub fn insert_under_heading(text: &str, lines: &[String]) -> Option<(String, String)> {
    let source: Vec<&str> = text.lines().collect();
    let all = headings(&source);
    let (start, level, title) = HEADINGS
        .iter()
        .find_map(|wanted| {
            all.iter()
                .find(|(_, _, title)| title.eq_ignore_ascii_case(wanted))
        })
        .or_else(|| {
            all.iter().find(|(_, _, title)| {
                let lowered = title.to_lowercase();
                HEADING_WORDS.iter().any(|word| lowered.contains(word))
            })
        })?
        .clone();
    let end = all
        .iter()
        .find(|(index, other, _)| *index > start && *other <= level)
        .map_or(source.len(), |(index, _, _)| *index);
    let last = (start + 1..end)
        .rev()
        .find(|index| !source[*index].trim().is_empty())
        .unwrap_or(start);
    let has_list = (start + 1..end).any(|index| {
        let line = source[index].trim_start();
        line.starts_with("- ") || line.starts_with("* ")
    });
    let mut out: Vec<String> = source[..=last].iter().map(ToString::to_string).collect();
    if !has_list {
        out.push(String::new());
    }
    out.extend(lines.iter().cloned());
    out.extend(source[last + 1..].iter().map(ToString::to_string));
    let mut joined = out.join("\n");
    if text.ends_with('\n') {
        joined.push('\n');
    }
    Some((joined, title))
}

/// The line a proposal adds for `entry`.
#[must_use]
pub fn line(entry: &Entry) -> String {
    let noun = if entry.sessions == 1 {
        "session"
    } else {
        "sessions"
    };
    format!(
        "- {} (fixed in {} {noun}, last {})",
        entry.text, entry.sessions, entry.last_seen
    )
}
