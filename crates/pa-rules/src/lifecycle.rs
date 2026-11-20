//! The trust lifecycle: `draft` (reminds only) -> `enforced` (the rule's own
//! action) -> `retired` (inert, still searchable).
//!
//! A rule's YAML states where it starts (`lifecycle: {state: ...}`). Every
//! later change is recorded in `<agent dir>/rules/lifecycle.json`, never in
//! the rule file (a project's rule files are not rewritten), keyed by the
//! rule id and the hash of its YAML document: a record applies while the
//! rule's content is the one it was made for, so an edited rule starts over
//! from its YAML.
//!
//! Changes:
//! - promotion: a draft whose hits since its last change reach
//!   `promoteAfterHits` with no override is enforced (automatic), or
//!   `prime-agent rules promote <id>` / `rlm.rules.promote(id)`;
//! - retirement: a rule (not a built-in one) whose overrides since its last
//!   change exceed `retireOverrideShare` of its matches (hits + overrides),
//!   over at least `retireMinMatches` matches, is retired (automatic), or
//!   `prime-agent rules retire <id> --reason ...` / `rlm.rules.retire(id,
//!   reason)`. A built-in rule changes only by an explicit user command.
//!
//! Each change records when, by whom (`auto`, `user`, `model`), why, and
//! the counts that triggered it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::rule::{LifecycleState, Origin, Rule};
use crate::settings::RulesSettings;
use crate::stats::RuleStats;
use crate::store::user_rules_dir;

/// The lifecycle file under the user rules dir.
pub(crate) const LIFECYCLE_FILE: &str = "lifecycle.json";

/// Who changed a rule's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ChangedBy {
    /// The thresholds (`crate::settings`).
    Auto,
    /// `prime-agent rules promote|retire`.
    User,
    /// `rlm.rules.promote|retire`.
    Model,
}

/// The counts a change saw (since the rule's previous change).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Counts {
    #[serde(default)]
    pub(crate) hits: u64,
    #[serde(default)]
    pub(crate) overrides: u64,
}

/// One recorded change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Transition {
    pub(crate) from: LifecycleState,
    pub(crate) to: LifecycleState,
    pub(crate) at_ms: u64,
    pub(crate) by: ChangedBy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    /// The counts since the previous change that triggered this one.
    pub(crate) counts: Counts,
}

/// One rule's recorded state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    /// The rule content this record applies to ([`Rule::content_hash`]).
    pub(crate) hash: String,
    pub(crate) state: LifecycleState,
    /// The lifetime stats when the state last changed: later counts are
    /// measured from here.
    #[serde(default)]
    pub(crate) baseline: Counts,
    #[serde(default)]
    pub(crate) history: Vec<Transition>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LifecycleFile {
    #[serde(default = "version")]
    pub(crate) version: u32,
    #[serde(default)]
    pub(crate) rules: BTreeMap<String, Record>,
}

fn version() -> u32 {
    1
}

/// Serializes this process's read-modify-write of the file.
static LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lifecycle_path(agent_dir: &Path) -> PathBuf {
    user_rules_dir(agent_dir).join(LIFECYCLE_FILE)
}

/// The records on disk (empty when there are none or they are corrupt).
pub(crate) fn read(agent_dir: &Path) -> LifecycleFile {
    std::fs::read_to_string(lifecycle_path(agent_dir))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| LifecycleFile {
            version: version(),
            rules: BTreeMap::new(),
        })
}

fn write(agent_dir: &Path, file: &LifecycleFile) -> std::io::Result<()> {
    let path = lifecycle_path(agent_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(file).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, text + "\n")?;
    std::fs::rename(&tmp, &path)
}

impl LifecycleFile {
    /// `rule`'s record, when one applies to its current content.
    pub(crate) fn record(&self, rule: &Rule) -> Option<&Record> {
        self.rules
            .get(&rule.id)
            .filter(|record| record.hash == rule.content_hash())
    }

    /// `rule`'s state: the record's, else the YAML's.
    pub(crate) fn state(&self, rule: &Rule) -> LifecycleState {
        self.record(rule)
            .map_or(rule.lifecycle.state, |record| record.state)
    }
}

/// `at_ms` as a UTC date (`2026-11-20`).
pub(crate) fn date(at_ms: u64) -> String {
    let days = i64::try_from(at_ms / 86_400_000).unwrap_or(0);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The counts since `rule`'s last change.
fn since(file: &LifecycleFile, rule: &Rule, stats: &RuleStats) -> Counts {
    let baseline = file
        .record(rule)
        .map(|record| record.baseline)
        .unwrap_or_default();
    Counts {
        hits: stats.hits.saturating_sub(baseline.hits),
        overrides: stats.overrides.saturating_sub(baseline.overrides),
    }
}

/// Record `rule`'s move to `to`; the transition, or why it is refused.
///
/// # Errors
///
/// The rule is already in `to`, or the file could not be written.
pub(crate) fn change(
    agent_dir: &Path,
    rule: &Rule,
    to: LifecycleState,
    by: ChangedBy,
    reason: Option<String>,
    stats: &RuleStats,
    now_ms: u64,
) -> Result<Transition, String> {
    let _guard = LIFECYCLE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut file = read(agent_dir);
    let from = file.state(rule);
    if from == to {
        return Err(format!("`{}` is already {}", rule.id, to.name()));
    }
    let transition = Transition {
        from,
        to,
        at_ms: now_ms,
        by,
        reason,
        counts: since(&file, rule, stats),
    };
    let mut history = file
        .record(rule)
        .map(|record| record.history.clone())
        .unwrap_or_default();
    history.push(transition.clone());
    file.rules.insert(
        rule.id.clone(),
        Record {
            hash: rule.content_hash(),
            state: to,
            baseline: Counts {
                hits: stats.hits,
                overrides: stats.overrides,
            },
            history,
        },
    );
    write(agent_dir, &file)
        .map_err(|error| format!("{}: {error}", lifecycle_path(agent_dir).display()))?;
    Ok(transition)
}

/// The automatic change `rule` (now in `state`) earns from `stats`, by
/// `settings`'s thresholds.
pub(crate) fn due(
    file: &LifecycleFile,
    rule: &Rule,
    state: LifecycleState,
    lifetime: &RuleStats,
    settings: &RulesSettings,
) -> Option<(LifecycleState, String)> {
    let counts = since(file, rule, lifetime);
    let matches = counts.hits + counts.overrides;
    if state != LifecycleState::Retired
        && rule.origin != Origin::Builtin
        && settings.retire_min_matches > 0
        && matches >= settings.retire_min_matches
    {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a share of small counters; exactness past 2^52 is irrelevant"
        )]
        let share = counts.overrides as f64 / matches as f64;
        if share > settings.retire_override_share {
            return Some((
                LifecycleState::Retired,
                format!(
                    "overridden {} of {matches} matches ({:.0}% > {:.0}%)",
                    counts.overrides,
                    share * 100.0,
                    settings.retire_override_share * 100.0
                ),
            ));
        }
    }
    if state == LifecycleState::Draft
        && settings.promote_after_hits > 0
        && counts.hits >= settings.promote_after_hits
        && counts.overrides == 0
    {
        return Some((
            LifecycleState::Enforced,
            format!("{} hits with no override", counts.hits),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::parse_rule;

    fn rule(state: &str) -> Rule {
        parse_rule(
            &format!(
                "id: r1\nscope: bash\naction: refuse\nmessage: m\nmatch: {{regex: x}}\nbad: [x]\nlifecycle: {{state: {state}}}\n"
            ),
            Origin::User,
            None,
        )
        .expect("rule")
    }

    fn stats(hits: u64, overrides: u64) -> RuleStats {
        RuleStats {
            hits,
            overrides,
            ..RuleStats::default()
        }
    }

    #[test]
    fn a_draft_is_promoted_after_clean_hits_and_retired_after_overrides() {
        let settings = RulesSettings::default();
        let file = LifecycleFile::default();
        let draft = rule("draft");
        assert_eq!(
            due(
                &file,
                &draft,
                LifecycleState::Draft,
                &stats(4, 0),
                &settings
            ),
            None
        );
        assert_eq!(
            due(
                &file,
                &draft,
                LifecycleState::Draft,
                &stats(5, 0),
                &settings
            ),
            Some((
                LifecycleState::Enforced,
                "5 hits with no override".to_string()
            ))
        );
        // One override blocks promotion; past the share it retires.
        assert_eq!(
            due(
                &file,
                &draft,
                LifecycleState::Draft,
                &stats(9, 1),
                &settings
            ),
            None
        );
        let enforced = rule("enforced");
        assert_eq!(
            due(
                &file,
                &enforced,
                LifecycleState::Enforced,
                &stats(3, 2),
                &settings
            ),
            Some((
                LifecycleState::Retired,
                "overridden 2 of 5 matches (40% > 30%)".to_string()
            ))
        );
        assert_eq!(
            due(
                &file,
                &enforced,
                LifecycleState::Enforced,
                &stats(4, 1),
                &settings
            ),
            None
        );
    }

    #[test]
    fn a_change_is_recorded_for_the_rule_content_and_counts_restart_from_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let draft = rule("draft");
        let transition = change(
            dir.path(),
            &draft,
            LifecycleState::Enforced,
            ChangedBy::User,
            Some("trusted".to_string()),
            &stats(2, 0),
            7,
        )
        .expect("changed");
        assert_eq!(
            transition,
            Transition {
                from: LifecycleState::Draft,
                to: LifecycleState::Enforced,
                at_ms: 7,
                by: ChangedBy::User,
                reason: Some("trusted".to_string()),
                counts: Counts {
                    hits: 2,
                    overrides: 0
                },
            }
        );
        let file = read(dir.path());
        assert_eq!(file.state(&draft), LifecycleState::Enforced);
        // Counts restart: 3 more matches with 2 overrides is 40%, but under
        // the 5-match floor nothing is due yet.
        assert_eq!(
            due(
                &file,
                &draft,
                LifecycleState::Enforced,
                &stats(3, 2),
                &RulesSettings::default()
            ),
            None
        );
        // An edited rule is a different content: the record no longer applies.
        let edited = parse_rule(
            "id: r1\nscope: bash\naction: warn\nmessage: m2\nmatch: {regex: x}\nbad: [x]\nlifecycle: {state: draft}\n",
            Origin::User,
            None,
        )
        .expect("rule");
        assert_eq!(file.state(&edited), LifecycleState::Draft);
        assert!(
            change(
                dir.path(),
                &draft,
                LifecycleState::Enforced,
                ChangedBy::User,
                None,
                &stats(2, 0),
                8
            )
            .expect_err("same state")
            .contains("already enforced")
        );
    }
}
