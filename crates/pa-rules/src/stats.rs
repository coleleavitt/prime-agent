//! Per-rule counters in `<agent dir>/rules/stats.json`: how often each rule
//! fired in a session and how often an in-code override suppressed it.
//! Never written into a rule's YAML or a project file. Phase 3's
//! promotion and retirement read these counts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::store::user_rules_dir;

/// The stats file under the user rules dir.
pub(crate) const STATS_FILE: &str = "stats.json";

/// One rule's counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuleStats {
    /// Findings reported to the model (any action).
    #[serde(default)]
    pub(crate) hits: u64,
    /// Actions a finding refused.
    #[serde(default)]
    pub(crate) refusals: u64,
    /// Findings an in-code override suppressed.
    #[serde(default)]
    pub(crate) overrides: u64,
    /// When the rule last fired (unix milliseconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_hit_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StatsFile {
    #[serde(default = "version")]
    pub(crate) version: u32,
    #[serde(default)]
    pub(crate) rules: BTreeMap<String, RuleStats>,
}

fn version() -> u32 {
    1
}

/// One batch of counts to add.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StatsDelta {
    pub(crate) hits: Vec<String>,
    pub(crate) refusals: Vec<String>,
    pub(crate) overrides: Vec<String>,
}

impl StatsDelta {
    pub(crate) fn is_empty(&self) -> bool {
        self.hits.is_empty() && self.refusals.is_empty() && self.overrides.is_empty()
    }
}

/// Serializes this process's read-modify-write of the stats file.
static STATS_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn stats_path(agent_dir: &Path) -> PathBuf {
    user_rules_dir(agent_dir).join(STATS_FILE)
}

/// The counters on disk (empty when there are none or they are corrupt).
pub(crate) fn read(agent_dir: &Path) -> StatsFile {
    std::fs::read_to_string(stats_path(agent_dir))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| StatsFile {
            version: version(),
            rules: BTreeMap::new(),
        })
}

/// Add `delta` to the counters (an atomic rename; failures are logged, a
/// lost count never fails the action it counted).
pub(crate) fn record(agent_dir: &Path, delta: &StatsDelta, now_ms: u64) {
    if delta.is_empty() {
        return;
    }
    let _guard = STATS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut stats = read(agent_dir);
    for id in &delta.hits {
        let entry = stats.rules.entry(id.clone()).or_default();
        entry.hits += 1;
        entry.last_hit_ms = Some(now_ms);
    }
    for id in &delta.refusals {
        stats.rules.entry(id.clone()).or_default().refusals += 1;
    }
    for id in &delta.overrides {
        stats.rules.entry(id.clone()).or_default().overrides += 1;
    }
    let path = stats_path(agent_dir);
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let text = serde_json::to_string_pretty(&stats).map_err(std::io::Error::other)?;
        std::fs::write(&tmp, text + "\n")?;
        std::fs::rename(&tmp, &path)
    };
    if let Err(error) = write() {
        tracing::warn!(target: "pa_rules", %error, path = %path.display(), "could not write rule stats");
    }
}

/// The current time in unix milliseconds.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_accumulate_across_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        let delta = StatsDelta {
            hits: vec!["a".to_string(), "a".to_string(), "b".to_string()],
            refusals: vec!["a".to_string()],
            overrides: vec!["b".to_string()],
        };
        record(dir.path(), &delta, 5);
        record(dir.path(), &delta, 7);
        let stats = read(dir.path());
        assert_eq!(
            stats.rules.get("a"),
            Some(&RuleStats {
                hits: 4,
                refusals: 2,
                overrides: 0,
                last_hit_ms: Some(7),
            })
        );
        assert_eq!(
            stats.rules.get("b"),
            Some(&RuleStats {
                hits: 2,
                refusals: 0,
                overrides: 2,
                last_hit_ms: Some(7),
            })
        );
    }
}
