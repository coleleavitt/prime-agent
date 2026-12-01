//! The user's standing rules: what Claude must not do and when to ask,
//! one numbered rule per line in `<agent dir>/rules/standing-rules.md`.
//! Every session loads that directory as user instructions, so the rules
//! reach the agent with no other plumbing; the file's header tells it that
//! safety checks come first, that no rule lets it pay, delete, sign or
//! agree without asking, and to name the rule it acts under.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The file, inside the agent directory.
pub const RULES_FILE: &str = "rules/standing-rules.md";
/// The definition name the file's versions are kept under.
pub const RULES_NAME: &str = "standing-rules";

const HEADER: &str = "# Standing rules\n\nRules the user approved for how you work (`prime-agent user-rules` manages them). Follow them in every session. Safety checks come before these rules, and no rule lets you pay, delete, sign or agree to anything on the user's behalf without asking first. When you do something because of one of these rules, say which one (for example \"under your rule 2\").\n";

/// The rules file of `agent_dir`.
#[must_use]
pub fn path(agent_dir: &Path) -> PathBuf {
    agent_dir.join(RULES_FILE)
}

/// The rules, in order.
#[must_use]
pub fn list(agent_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(path(agent_dir))
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// The numbered rules of a rules file's text.
#[must_use]
pub fn parse(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let (number, rule) = line.split_once(". ")?;
            number.trim().parse::<u32>().ok()?;
            let rule = rule.trim();
            (!rule.is_empty()).then(|| rule.to_string())
        })
        .collect()
}

/// The file text for `rules`.
#[must_use]
pub fn render(rules: &[String]) -> String {
    let mut text = HEADER.to_string();
    text.push('\n');
    for (index, rule) in rules.iter().enumerate() {
        let _ = writeln!(text, "{}. {}", index + 1, rule);
    }
    text
}

/// Why `rule` cannot be a rule, if it cannot: empty, more than one line,
/// too long, or one that would let Claude pay, delete, sign or agree
/// without asking.
#[must_use]
pub fn refusal(rule: &str) -> Option<String> {
    let rule = rule.trim();
    if rule.is_empty() {
        return Some("a rule needs text".to_string());
    }
    if rule.contains('\n') {
        return Some("a rule is one line".to_string());
    }
    if rule.chars().count() > 400 {
        return Some("a rule is at most 400 characters".to_string());
    }
    let lower = rule.to_lowercase();
    let unattended = [
        "without asking",
        "without confirm",
        "don't ask",
        "do not ask",
        "never ask",
        "automatically",
        "no need to ask",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    let guarded = [
        "pay",
        "purchase",
        "buy ",
        "delete",
        "remove permanently",
        "sign ",
        "signing",
        "agree",
        "accept the terms",
    ]
    .iter()
    .any(|word| lower.contains(word));
    if unattended && guarded {
        return Some(
            "a rule cannot let Claude pay, delete, sign or agree to anything without asking; those always ask".to_string(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_round_trip_through_the_file() {
        let rules = vec![
            "Never push to main.".to_string(),
            "Ask before emailing anyone.".to_string(),
        ];
        let text = render(&rules);
        assert!(text.starts_with("# Standing rules"));
        assert!(text.contains("1. Never push to main.\n2. Ask before emailing anyone.\n"));
        assert_eq!(parse(&text), rules);
    }

    #[test]
    fn rules_that_unlock_paying_or_deleting_are_refused() {
        assert!(refusal("Pay invoices under $50 without asking.").is_some());
        assert!(refusal("Delete old branches automatically.").is_some());
        assert!(refusal("Always ask before deleting anything.").is_none());
        assert!(refusal("Never push to main.").is_none());
        assert!(refusal("two\nlines").is_some());
    }
}
