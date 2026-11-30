//! Supersession: which memories a newer one replaced. Explicit records win
//! (the user's or model's `brain.supersede`, an entry's own
//! `metadata.supersededBy`); then two mechanical rules for legacy data, both
//! keeping the newest: a `<stem>_part_<N>` handoff series keeps its highest
//! part, and identical normalized content keeps one copy.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;

/// Why a memory counts as superseded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Reason {
    /// A `brain.supersede` record.
    Recorded,
    /// The memory's own `metadata.supersededBy`.
    Declared,
    /// An older part of a `<stem>_part_<N>` series.
    Series,
    /// The same content as a newer memory.
    Duplicate,
}

/// One memory's supersession.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Superseded {
    /// The key of the memory that replaces it.
    pub(crate) by: String,
    pub(crate) reason: Reason,
}

/// What the rules read of one memory.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Item<'a> {
    pub(crate) key: &'a str,
    /// The name a series is spotted in (the harness id or the file stem).
    pub(crate) name: &'a str,
    pub(crate) content: &'a str,
    pub(crate) updated_at: &'a str,
    pub(crate) declared: Option<&'a str>,
}

/// The shortest normalized content the duplicate rule considers: shorter
/// texts ("done", "n/a") collide by accident.
const MIN_DUPLICATE_CHARS: usize = 24;

/// The superseded memories among `items`, keyed by key.
pub(crate) fn superseded(
    items: &[Item<'_>],
    recorded: &BTreeMap<String, String>,
) -> BTreeMap<String, Superseded> {
    let mut out = BTreeMap::new();
    for item in items {
        if let Some(by) = recorded.get(item.key) {
            out.insert(
                item.key.to_string(),
                Superseded {
                    by: by.clone(),
                    reason: Reason::Recorded,
                },
            );
        } else if let Some(by) = item.declared.filter(|by| *by != item.key) {
            out.insert(
                item.key.to_string(),
                Superseded {
                    by: by.to_string(),
                    reason: Reason::Declared,
                },
            );
        }
    }

    let mut series: HashMap<&str, Vec<(u64, &Item<'_>)>> = HashMap::new();
    for item in items {
        if let Some((stem, part)) = series_part(item.name) {
            series.entry(stem).or_default().push((part, item));
        }
    }
    for members in series.values_mut().filter(|members| members.len() > 1) {
        members.sort_by(|a, b| (a.0, a.1.updated_at, a.1.key).cmp(&(b.0, b.1.updated_at, b.1.key)));
        chain(
            &mut out,
            members.iter().map(|(_, item)| *item),
            Reason::Series,
        );
    }

    let mut copies: HashMap<String, Vec<&Item<'_>>> = HashMap::new();
    for item in items {
        let normalized = normalize(item.content);
        if normalized.chars().count() >= MIN_DUPLICATE_CHARS {
            copies.entry(normalized).or_default().push(item);
        }
    }
    for members in copies.values_mut().filter(|members| members.len() > 1) {
        members.sort_by(|a, b| (a.updated_at, a.key).cmp(&(b.updated_at, b.key)));
        chain(&mut out, members.iter().copied(), Reason::Duplicate);
    }

    // A record naming a vanished memory is still honoured (the user said
    // so); only self-references are dropped.
    out.retain(|key, superseded| superseded.by != *key);
    out
}

/// Link each of `members` (oldest first) to the one after it, so the
/// versions form a chain; an explicit record already in `out` wins.
fn chain<'a>(
    out: &mut BTreeMap<String, Superseded>,
    members: impl Iterator<Item = &'a Item<'a>>,
    reason: Reason,
) {
    let members: Vec<&Item<'_>> = members.collect();
    for pair in members.windows(2) {
        out.entry(pair[0].key.to_string())
            .or_insert_with(|| Superseded {
                by: pair[1].key.to_string(),
                reason,
            });
    }
}

/// The versions around `key`: the ones it replaced, nearest first, and the
/// ones that replaced it, ending at the current memory.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Lineage {
    pub(crate) older: Vec<String>,
    pub(crate) newer: Vec<String>,
}

/// The lineage of `key` in `superseded`.
pub(crate) fn lineage(superseded: &BTreeMap<String, Superseded>, key: &str) -> Lineage {
    let mut seen = std::collections::BTreeSet::from([key.to_string()]);
    let mut newer = Vec::new();
    let mut at = key;
    while let Some(next) = superseded.get(at) {
        if !seen.insert(next.by.clone()) {
            break;
        }
        newer.push(next.by.clone());
        at = &next.by;
    }

    let mut replaced: HashMap<&str, Vec<&str>> = HashMap::new();
    for (old, superseded) in superseded {
        replaced
            .entry(superseded.by.as_str())
            .or_default()
            .push(old);
    }
    let mut older = Vec::new();
    let mut frontier = vec![key];
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for at in frontier {
            for old in replaced.get(at).into_iter().flatten() {
                if seen.insert((*old).to_string()) {
                    older.push((*old).to_string());
                    next.push(*old);
                }
            }
        }
        frontier = next;
    }
    Lineage { older, newer }
}

/// `(stem, N)` of a `<stem>_part_<N>[_<rest>]` / `<stem>-part-<N>[-<rest>]`
/// name (live handoff ids carry a description after the part number:
/// `..._review_part_37_all_deploys_done`).
fn series_part(name: &str) -> Option<(&str, u64)> {
    const MARKER_LEN: usize = "_part_".len();
    let at = name.rfind("_part_").or_else(|| name.rfind("-part-"))?;
    let rest = &name[at + MARKER_LEN..];
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let boundary_ok = rest[digits..].is_empty() || rest[digits..].starts_with(['_', '-']);
    let part = rest[..digits].parse().ok().filter(|_| boundary_ok)?;
    let stem = &name[..at];
    (!stem.is_empty()).then_some((stem, part))
}

/// Case-folded, whitespace-collapsed content.
fn normalize(content: &str) -> String {
    content
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item<'a>(key: &'a str, content: &'a str, updated_at: &'a str) -> Item<'a> {
        Item {
            key,
            name: key,
            content,
            updated_at,
            declared: None,
        }
    }

    #[test]
    fn a_part_series_chains_each_part_to_the_next() {
        let items = [
            item("s:run_part_3", "third", "2026-11-03"),
            item("s:run_part_1", "first", "2026-11-01"),
            item("s:run_part_2", "second", "2026-11-02"),
        ];
        let superseded = superseded(&items, &BTreeMap::new());
        assert_eq!(superseded["s:run_part_1"].by, "s:run_part_2");
        assert_eq!(superseded["s:run_part_2"].by, "s:run_part_3");
        assert!(!superseded.contains_key("s:run_part_3"));

        let middle = lineage(&superseded, "s:run_part_2");
        assert_eq!(middle.older, ["s:run_part_1"]);
        assert_eq!(middle.newer, ["s:run_part_3"]);
        assert_eq!(
            lineage(&superseded, "s:run_part_3").older,
            ["s:run_part_2", "s:run_part_1"]
        );
    }

    #[test]
    fn a_recorded_link_wins_over_the_chain_and_a_cycle_ends_the_walk() {
        let items = [
            item("s:a_part_1", "one", "2026-11-01"),
            item("s:a_part_2", "two", "2026-11-02"),
        ];
        let recorded = BTreeMap::from([
            ("s:a_part_1".to_string(), "g:canon".to_string()),
            ("g:canon".to_string(), "s:a_part_1".to_string()),
        ]);
        let superseded = superseded(&items, &recorded);
        assert_eq!(superseded["s:a_part_1"].reason, Reason::Recorded);
        assert_eq!(lineage(&superseded, "s:a_part_1").newer, ["g:canon"]);
    }
}
