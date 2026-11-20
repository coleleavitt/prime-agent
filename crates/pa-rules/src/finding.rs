//! Findings, in-code overrides (`pa: allow-rule <id> -- <reason>`), and
//! the finding text every surface prints.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::engine::Hit;
use crate::rule::{Action, Rule};

/// The id findings about overrides carry (an override with no reason).
pub(crate) const OVERRIDE_RULE_ID: &str = "pa-rules-override-reason";

/// One rule finding at one place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    pub(crate) rule_id: String,
    /// What the finding does now (the rule's effective action).
    pub(crate) action: Action,
    /// The file (tree-relative), or a label (`<command>`, `<cell>`).
    pub(crate) path: String,
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) end_line: usize,
    pub(crate) message: String,
    pub(crate) snippet: String,
}

impl Finding {
    pub(crate) fn from_hit(rule: &Rule, action: Action, path: &str, hit: Hit) -> Self {
        Self {
            rule_id: rule.id.clone(),
            action,
            path: path.to_string(),
            line: hit.line,
            column: hit.column,
            end_line: hit.end_line,
            message: hit.message,
            snippet: hit.snippet,
        }
    }

    /// `path:line:col rule-id message`.
    pub(crate) fn line_text(&self) -> String {
        format!(
            "{}:{}:{} {} {}",
            self.path, self.line, self.column, self.rule_id, self.message
        )
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "rule": self.rule_id,
            "action": self.action.name(),
            "path": self.path,
            "line": self.line,
            "column": self.column,
            "endLine": self.end_line,
            "message": self.message,
        })
    }
}

/// `pa: allow-rule <id>[,<id>...] [-- <reason>]` in a `#` or `//` comment.
static OVERRIDE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"pa:\s*allow-rule\s+([A-Za-z0-9_.,-]+)(?:\s+--(.*))?")
        .expect("a constant, valid regex")
});

/// One override comment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Override {
    line: usize,
    ids: Vec<String>,
    reason: Option<String>,
}

fn overrides_in(text: &str) -> Vec<Override> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let captures = OVERRIDE.captures(line)?;
            let ids = captures[1]
                .split(',')
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .collect();
            let reason = captures
                .get(2)
                .map(|reason| {
                    reason
                        .as_str()
                        .trim()
                        .trim_end_matches("*/")
                        .trim()
                        .to_string()
                })
                .filter(|reason| !reason.is_empty());
            Some(Override {
                line: index + 1,
                ids,
                reason,
            })
        })
        .collect()
}

/// Whether `text` overrides rule `id` anywhere (a built-in check reports no
/// precise line): `Some(true)` when the first override naming it gives a
/// reason, `Some(false)` when it gives none.
pub(crate) fn override_anywhere(text: &str, id: &str) -> Option<bool> {
    overrides_in(text)
        .into_iter()
        .find(|candidate| candidate.ids.iter().any(|named| named == id))
        .map(|candidate| candidate.reason.is_some())
}

/// What overrides made of a document's findings.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Overridden {
    /// Findings no override covers.
    pub(crate) kept: Vec<Finding>,
    /// Findings an override suppressed, with the override's reason.
    pub(crate) suppressed: Vec<(Finding, Option<String>)>,
}

/// Apply the override comments in `text` to `findings`: an override on a
/// finding's line or the line above suppresses it, and an override with
/// no reason that suppressed something is itself a `refuse` finding.
pub(crate) fn apply_overrides(findings: Vec<Finding>, text: &str) -> Overridden {
    let overrides = overrides_in(text);
    let mut outcome = Overridden::default();
    if overrides.is_empty() {
        outcome.kept = findings;
        return outcome;
    }
    let mut reasonless_lines = Vec::new();
    for finding in findings {
        let cover = overrides.iter().find(|candidate| {
            (candidate.line == finding.line || candidate.line + 1 == finding.line)
                && candidate.ids.contains(&finding.rule_id)
        });
        match cover {
            Some(cover) => {
                if cover.reason.is_none() && !reasonless_lines.contains(&cover.line) {
                    reasonless_lines.push(cover.line);
                    outcome.kept.push(Finding {
                        rule_id: OVERRIDE_RULE_ID.to_string(),
                        action: Action::Refuse,
                        path: finding.path.clone(),
                        line: cover.line,
                        column: 1,
                        end_line: cover.line,
                        message: format!(
                            "`pa: allow-rule {}` needs a reason: `pa: allow-rule {} -- <why>`",
                            finding.rule_id, finding.rule_id
                        ),
                        snippet: format!("allow-rule {}", finding.rule_id),
                    });
                }
                outcome.suppressed.push((finding, cover.reason.clone()));
            }
            None => outcome.kept.push(finding),
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(line: usize) -> Finding {
        Finding {
            rule_id: "no-x".to_string(),
            action: Action::Refuse,
            path: "a.rs".to_string(),
            line,
            column: 1,
            end_line: line,
            message: "m".to_string(),
            snippet: "x".to_string(),
        }
    }

    #[test]
    fn an_override_with_a_reason_suppresses_on_its_line_and_the_next() {
        let text = "let a = x; // pa: allow-rule no-x -- fixture\n// pa: allow-rule other,no-x -- ok\nlet b = x;\nlet c = x;\n";
        let outcome = apply_overrides(vec![finding(1), finding(3), finding(4)], text);
        assert_eq!(
            outcome,
            Overridden {
                kept: vec![finding(4)],
                suppressed: vec![
                    (finding(1), Some("fixture".to_string())),
                    (finding(3), Some("ok".to_string())),
                ],
            }
        );
    }

    #[test]
    fn an_override_without_a_reason_is_itself_a_refusing_finding() {
        let text = "# pa: allow-rule no-x\nx\n";
        let outcome = apply_overrides(vec![finding(2)], text);
        assert_eq!(outcome.suppressed, vec![(finding(2), None)]);
        assert_eq!(outcome.kept.len(), 1);
        assert_eq!(
            (
                outcome.kept[0].rule_id.as_str(),
                outcome.kept[0].action,
                outcome.kept[0].line
            ),
            (OVERRIDE_RULE_ID, Action::Refuse, 1)
        );
    }

    #[test]
    fn an_override_for_another_rule_suppresses_nothing() {
        let text = "x // pa: allow-rule no-y -- other rule\n";
        let outcome = apply_overrides(vec![finding(1)], text);
        assert_eq!(outcome.kept, vec![finding(1)]);
        assert!(outcome.suppressed.is_empty());
    }
}
