//! The companion skill `rust-lessons`: agent-owned (`created_by: agent`),
//! saved through [`pa_core::definitions::save`] so every text is scanned and
//! versioned. One line per key, ranked by sessions in the last
//! [`RECENT_DAYS`] days, at most [`MAX_LINES`] lines: a new key past the cap
//! pushes the lowest-ranked line out instead of growing the file.
//!
//! The description tells the model to load it whenever it loads the user's
//! `rust` skill. That is the whole mechanism: the skill inventory lists every
//! skill with its description, so two skills that name the same work load
//! together. A key the `rust` skill already covers is never written here.

use std::path::{Path, PathBuf};

use pa_core::definitions::{self, DefinitionKind};
use pa_core::skills::frontmatter::parse_frontmatter;
use serde_json::Value;

use super::coverage::OwnerSkill;
use super::text::{Entry, parse_inline};
use crate::backfill::parse_iso_ms;

/// The skill's name: `<language>-lessons`.
pub const COMPANION: &str = "rust-lessons";
/// Lines the skill holds.
pub const MAX_LINES: usize = 25;
/// Sessions older than this no longer rank a line.
pub const RECENT_DAYS: i64 = 60;

const DAY_MS: i64 = 86_400_000;
const DESCRIPTION: &str = "Use together with the `rust` skill: load it every time `rust` is loaded or Rust work starts. Short fixes for clippy lints and compiler errors that earlier sessions had to make and that `rust` does not cover (agent-written, at most 25 lines).";

/// What a write did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written {
    /// The file already says it.
    Unchanged,
    /// The file was saved as this version; `changed` are the keys whose
    /// line is new or different, `dropped` the keys the cap pushed out.
    Saved {
        version: u32,
        changed: Vec<String>,
        dropped: Vec<String>,
    },
    /// A skill of this name exists that the agent did not write, or that is
    /// pinned: it is left alone.
    NotOurs,
}

/// `<agent dir>/skills/rust-lessons/SKILL.md`.
#[must_use]
pub fn skill_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("skills").join(COMPANION).join("SKILL.md")
}

fn age_days(date: &str, now_ms: i64) -> i64 {
    parse_iso_ms(date).map_or(i64::MAX, |then| (now_ms - then).div_euclid(DAY_MS))
}

/// Rank `entries`: sessions in the last [`RECENT_DAYS`] days, then the
/// newest, then the key.
fn rank(entries: &mut [Entry], now_ms: i64) {
    let recent = |entry: &Entry| {
        if age_days(&entry.last_seen, now_ms) <= RECENT_DAYS {
            entry.sessions
        } else {
            0
        }
    };
    entries.sort_by(|a, b| {
        recent(b)
            .cmp(&recent(a))
            .then_with(|| b.last_seen.cmp(&a.last_seen))
            .then_with(|| a.key.cmp(&b.key))
    });
}

/// `existing` with each of `new` replacing the line of its key (or joining
/// as a new one), ranked and cut to [`MAX_LINES`]; the keys cut.
#[must_use]
pub fn merge(existing: &[Entry], new: &[Entry], now_ms: i64) -> (Vec<Entry>, Vec<String>) {
    let mut entries = existing.to_vec();
    for entry in new {
        match entries.iter_mut().find(|slot| slot.key == entry.key) {
            Some(slot) => *slot = entry.clone(),
            None => entries.push(entry.clone()),
        }
    }
    rank(&mut entries, now_ms);
    let dropped = entries
        .split_off(MAX_LINES.min(entries.len()))
        .into_iter()
        .map(|entry| entry.key)
        .collect();
    (entries, dropped)
}

fn agent_owned(text: &str) -> bool {
    let (frontmatter, _) = parse_frontmatter(text);
    frontmatter.get("created_by").and_then(Value::as_str) == Some("agent")
        && frontmatter.get("pinned").and_then(Value::as_bool) != Some(true)
}

fn created_at(text: &str) -> Option<String> {
    let (frontmatter, _) = parse_frontmatter(text);
    frontmatter
        .get("created_at")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn render(entries: &[Entry], created_at: &str, updated_at: &str) -> String {
    let quoted = |text: &str| Value::String(text.to_string());
    let lines: Vec<String> = entries.iter().map(Entry::inline).collect();
    format!(
        "---\nname: {COMPANION}\ndescription: {}\ncreated_by: agent\ncreated_at: {}\nupdated_at: {}\n---\n\nFixes from errors that earlier sessions made and then fixed, in clippy lints and rustc codes the `rust` skill does not name. One line per key, the most recent first, at most {MAX_LINES}. Each line: what goes wrong, what fixed it, then where it came from. The `rust` skill wins where they differ.\n\n{}\n",
        quoted(DESCRIPTION),
        quoted(created_at),
        quoted(updated_at),
        lines.join("\n"),
    )
}

/// Merge `new` into the companion skill and save it when its lines changed.
/// A line whose key the user's skill (`owner`) now names is removed.
///
/// # Errors
///
/// The scan refused the text (a secret in a source line) or the file could
/// not be written.
pub fn write(
    agent_dir: &Path,
    new: &[Entry],
    owner: Option<&OwnerSkill>,
    now: &str,
    now_ms: i64,
) -> Result<Written, String> {
    let path = skill_path(agent_dir);
    let current = std::fs::read_to_string(&path).ok();
    if current.as_deref().is_some_and(|text| !agent_owned(text)) {
        return Ok(Written::NotOurs);
    }
    let held: Vec<Entry> = current
        .as_deref()
        .map(|text| text.lines().filter_map(parse_inline).collect())
        .unwrap_or_default();
    let still_ours: Vec<Entry> = held
        .iter()
        .filter(|entry| !owner.is_some_and(|owner| owner.covers(&entry.key)))
        .cloned()
        .collect();
    let (entries, dropped) = merge(&still_ours, new, now_ms);
    if entries == held {
        return Ok(Written::Unchanged);
    }
    let created = current
        .as_deref()
        .and_then(created_at)
        .unwrap_or_else(|| now.to_string());
    let text = render(&entries, &created, now);
    let removed = held
        .iter()
        .filter(|entry| !entries.iter().any(|kept| kept.key == entry.key))
        .count();
    let reason = format!(
        "{} line(s) new or changed, {removed} removed (covered by the user's skill, or past the cap)",
        entries.iter().filter(|entry| !held.contains(entry)).count()
    );
    let saved = definitions::save(
        agent_dir,
        DefinitionKind::Skill,
        COMPANION,
        &path,
        &text,
        "lessons",
        Some(&reason),
    )
    .map_err(|error| error.to_string())?;
    let changed = new
        .iter()
        .filter(|entry| !held.contains(entry) && !dropped.contains(&entry.key))
        .map(|entry| entry.key.clone())
        .collect();
    Ok(Written::Saved {
        version: saved.version,
        changed,
        dropped,
    })
}
