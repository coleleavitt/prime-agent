//! Baselines: the findings a rule already had in the tree when it was
//! adopted, so `rules check` fails only on new occurrences.
//!
//! `<rules dir>/baselines/<rule id>.txt`, one finding per line:
//! `<path>\t<fingerprint>\t<line>\t<excerpt>`. A finding is baselined when
//! an entry has its path and fingerprint (a hash of the rule id, the path
//! and the matched text with whitespace collapsed), so it survives the
//! code around it moving; the line and excerpt are for the reader. Entries
//! are a multiset: three identical sites in one file need three entries.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::finding::Finding;

/// The directory under a rules dir that holds baselines.
pub(crate) const BASELINES_DIR: &str = "baselines";

/// A finding's fingerprint (16 hex characters).
pub(crate) fn fingerprint(finding: &Finding) -> String {
    let mut hasher = Sha256::new();
    hasher.update(finding.rule_id.as_bytes());
    hasher.update([0]);
    hasher.update(finding.path.as_bytes());
    hasher.update([0]);
    hasher.update(finding.snippet.as_bytes());
    let digest = hasher.finalize();
    digest[..8].iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// The baseline file of `rule_id` under `rules_dir`.
pub(crate) fn baseline_path(rules_dir: &Path, rule_id: &str) -> PathBuf {
    rules_dir.join(BASELINES_DIR).join(format!("{rule_id}.txt"))
}

/// One rule's baseline: `(path, fingerprint)` -> remaining count.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Baseline {
    entries: HashMap<(String, String), usize>,
}

impl Baseline {
    /// Read `file`; a missing file is an empty baseline.
    pub(crate) fn load(file: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(file) else {
            return Self::default();
        };
        Self::parse(&text)
    }

    pub(crate) fn parse(text: &str) -> Self {
        let mut entries = HashMap::new();
        for line in text.lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let mut fields = line.split('\t');
            if let (Some(path), Some(print)) = (fields.next(), fields.next()) {
                *entries
                    .entry((path.to_string(), print.to_string()))
                    .or_insert(0) += 1;
            }
        }
        Self { entries }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.values().sum()
    }

    /// Take one entry for `finding`; `true` when it was baselined.
    pub(crate) fn absorb(&mut self, finding: &Finding) -> bool {
        let key = (finding.path.clone(), fingerprint(finding));
        match self.entries.get_mut(&key) {
            Some(count) if *count > 0 => {
                *count -= 1;
                true
            }
            Some(_) | None => false,
        }
    }
}

/// The baseline text for `findings` (one rule's, any order).
pub(crate) fn render(rule_id: &str, findings: &[&Finding]) -> String {
    let mut sorted: Vec<&&Finding> = findings.iter().collect();
    sorted.sort_by(|a, b| (&a.path, a.line, a.column).cmp(&(&b.path, b.line, b.column)));
    let mut text = format!(
        "# Baseline for rule `{rule_id}`: findings already in the tree when it was written.\n\
         # `prime-agent rules check` fails only on findings not listed here; \
         `prime-agent rules baseline {rule_id}` rewrites it.\n\
         # <path>\\t<fingerprint>\\t<line>\\t<excerpt>\n"
    );
    for finding in sorted {
        let excerpt: String = finding
            .snippet
            .chars()
            .take(100)
            .map(|c| if c == '\t' { ' ' } else { c })
            .collect();
        let _ = writeln!(
            text,
            "{}\t{}\t{}\t{excerpt}",
            finding.path,
            fingerprint(finding),
            finding.line
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::Action;

    fn finding(path: &str, line: usize, snippet: &str) -> Finding {
        Finding {
            rule_id: "r".to_string(),
            action: Action::Refuse,
            path: path.to_string(),
            line,
            column: 1,
            end_line: line,
            message: "m".to_string(),
            snippet: snippet.to_string(),
        }
    }

    #[test]
    fn a_baseline_absorbs_each_listed_site_once_wherever_it_moved() {
        let old = [
            finding("a.rs", 3, "m.lock().unwrap()"),
            finding("a.rs", 9, "m.lock().unwrap()"),
        ];
        let text = render("r", &old.iter().collect::<Vec<_>>());
        let mut baseline = Baseline::parse(&text);
        assert_eq!(baseline.len(), 2);
        // The same two sites moved down; a third identical one is new.
        assert!(baseline.absorb(&finding("a.rs", 5, "m.lock().unwrap()")));
        assert!(baseline.absorb(&finding("a.rs", 11, "m.lock().unwrap()")));
        assert!(!baseline.absorb(&finding("a.rs", 20, "m.lock().unwrap()")));
        assert!(!baseline.absorb(&finding("b.rs", 3, "m.lock().unwrap()")));
    }
}
