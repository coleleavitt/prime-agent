//! Rules as refinement proposals: the `rule` edit kind
//! (`pa_core::refinement::extension`). When a correction in the trajectory
//! is mechanical (a code pattern, a command, a cell shape), the refiner
//! proposes a rule YAML with `bad` examples from the corrected code and
//! `good` ones from the fix, instead of a prose memory.
//!
//! The deterministic gate ([`RuleProposals::validate`]): the YAML is one
//! rule document that parses, has no `lifecycle` other than `draft`, passes
//! its own self-test, names an id no loaded rule has, and (a code rule)
//! flags at most [`MAX_DRY_RUN_FINDINGS`] existing sites of the session's
//! tree. RAVO then judges the proposal like any other; an admitted rule is
//! stored as a `draft` user rule (`rules.add`'s path) with
//! `provenance: {source: refinement, ...}`, so it only reminds until the
//! lifecycle promotes it.

use std::fmt::Write as _;
use std::path::Path;

use pa_core::refinement::extension::{ExtensionContext, ExtensionEdit, RefinementExtension};
use serde_json::json;

use crate::rule::{LifecycleState, Origin, Scope, parse_rules};
use crate::scan::{scan_tree, tree_files};
use crate::selftest::self_test;
use crate::store::{RuleSet, Sources, project_rules_dir, user_rules_dir};

/// The edit kind.
pub const RULE_KIND: &str = "rule";

/// A code rule flagging more existing sites than this is too broad to
/// learn from one correction.
pub(crate) const MAX_DRY_RUN_FINDINGS: usize = 50;

const GUIDANCE: &str = "a deterministic check learned from a MECHANICAL correction: the user or a failed run \
corrected a code pattern, a shell command shape or a cell shape that a matcher can recognize. Prefer it over a \
memory for such corrections; judgment calls (taste, priorities, when to ask) stay memories. `content` is ONE pa-rules \
YAML document: `id` (letters, digits, `-`), `scope: code|bash|cell`, `language: rust|python|typescript|tsx|bash` and \
`paths: [globs]` for a code rule, `match: {query: <tree-sitter query>, at: <capture>}` or `match: {regex: ...}`, \
`action: refuse|warn|remind`, `message` (what to do instead), `bad: [...]` (the corrected code or command, verbatim \
or minimal) and `good: [...]` (the fixed version). It must match every `bad` example and no `good` one, must not \
reuse an existing rule id, and a code rule must not flag more than 50 existing sites. It is stored as a draft that \
only reminds until it proves itself. Set `title` to the rule id.";

/// The `rule` refinement kind.
#[derive(Debug, Default, Clone, Copy)]
pub struct RuleProposals;

impl RuleProposals {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

fn agent_dir(context: &ExtensionContext) -> Result<&Path, String> {
    context
        .agent_dir
        .as_deref()
        .ok_or_else(|| "the session has no agent directory to store user rules in".to_string())
}

/// Everything loaded for the session (built-ins, user and project rules):
/// a proposal may not reuse any of their ids.
fn loaded(context: &ExtensionContext, agent_dir: &Path) -> RuleSet {
    RuleSet::load(&Sources {
        user_dir: Some(user_rules_dir(agent_dir)),
        project_dir: Some(project_rules_dir(&context.cwd)),
        project_trusted: true,
        agent_dir: Some(agent_dir.to_path_buf()),
        builtins: true,
    })
}

impl RefinementExtension for RuleProposals {
    fn kind(&self) -> &'static str {
        RULE_KIND
    }

    fn guidance(&self) -> String {
        GUIDANCE.to_string()
    }

    fn validate(&self, edit: &ExtensionEdit, context: &ExtensionContext) -> Result<(), String> {
        let agent_dir = agent_dir(context)?;
        let mut parsed = parse_rules(&edit.content, Origin::Inline, None);
        if parsed.len() != 1 {
            return Err(format!(
                "a rule edit holds exactly one rule document, found {}",
                parsed.len()
            ));
        }
        let rule = parsed.remove(0).map_err(|error| error.to_string())?;
        if rule.has_lifecycle && rule.lifecycle.state != LifecycleState::Draft {
            return Err("a proposed rule starts as a draft".to_string());
        }
        self_test(&rule)?;
        let set = loaded(context, agent_dir);
        if set.find(&rule.id).is_some()
            || user_rules_dir(agent_dir)
                .join(format!("{}.yaml", rule.id))
                .exists()
        {
            return Err(format!("a rule `{}` already exists", rule.id));
        }
        if rule.scope == Scope::Code {
            let probe = RuleSet::from_rules(vec![rule.clone()]);
            let findings = scan_tree(&probe, &context.cwd, &tree_files(&context.cwd, &[]))
                .findings
                .len();
            if findings > MAX_DRY_RUN_FINDINGS {
                return Err(format!(
                    "too broad: the rule flags {findings} existing sites (at most {MAX_DRY_RUN_FINDINGS}); narrow its paths or pattern"
                ));
            }
        }
        Ok(())
    }

    fn apply(&self, edit: &ExtensionEdit, context: &ExtensionContext) -> Result<String, String> {
        let agent_dir = agent_dir(context)?;
        let mut yaml = edit.content.trim_end().to_string();
        if !yaml.lines().any(|line| line.starts_with("provenance:")) {
            let date: String = pa_core::session::manager::format_iso_now()
                .chars()
                .take(10)
                .collect();
            let _ = write!(
                yaml,
                "\nprovenance: {{source: refinement, date: '{date}', note: 'refinement {}'}}",
                context.proposal_id.replace('\'', "")
            );
        }
        let set = loaded(context, agent_dir);
        let reply = crate::requests::add(
            &set,
            &context.cwd,
            agent_dir,
            &json!({"yaml": yaml, "scope": "user"}),
        );
        if let Some(error) = reply.get("error").and_then(serde_json::Value::as_str) {
            return Err(error.to_string());
        }
        Ok(reply
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "id: no-unwrap-in-handlers\nscope: code\nlanguage: rust\npaths: ['src/**']\naction: refuse\nmessage: return the error instead of unwrapping\nmatch:\n  query: '((call_expression function: (field_expression field: (field_identifier) @m)) @call (#eq? @m \"unwrap\"))'\n  at: call\nbad: ['fn f(x: Option<u8>) -> u8 { x.unwrap() }']\ngood: ['fn f(x: Option<u8>) -> Option<u8> { x }']\n";

    fn edit(content: &str) -> ExtensionEdit {
        ExtensionEdit {
            kind: RULE_KIND.to_string(),
            id: None,
            title: Some("no-unwrap-in-handlers".to_string()),
            content: content.to_string(),
            reason: Some("the user corrected an unwrap".to_string()),
        }
    }

    #[test]
    fn a_proposed_rule_is_gated_then_stored_as_a_draft_user_rule() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().join("repo");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(cwd.join("src")).expect("mkdir");
        std::fs::write(
            cwd.join("src/lib.rs"),
            "fn a(x: Option<u8>) -> u8 { x.unwrap() }\n",
        )
        .expect("write");
        let context = ExtensionContext {
            cwd: cwd.clone(),
            agent_dir: Some(agent_dir.clone()),
            proposal_id: "ref-1".to_string(),
        };
        let proposals = RuleProposals::new();
        // The deterministic gate: self-test, unique id, a draft, not too broad.
        assert!(
            proposals
                .validate(&edit(&RULE.replace("x.unwrap() }']", "x }']")), &context)
                .expect_err("self-test")
                .contains("bad[0] is not matched")
        );
        assert!(
            proposals
                .validate(
                    &edit(&RULE.replace("id: no-unwrap-in-handlers", "id: pa-bash-grep")),
                    &context
                )
                .expect_err("taken")
                .contains("already exists")
        );
        assert!(
            proposals
                .validate(
                    &edit(&format!("{RULE}lifecycle: {{state: enforced}}\n")),
                    &context
                )
                .expect_err("not a draft")
                .contains("draft")
        );
        for index in 0..=MAX_DRY_RUN_FINDINGS {
            std::fs::write(
                cwd.join(format!("src/m{index}.rs")),
                "fn b(x: Option<u8>) -> u8 { x.unwrap() }\n",
            )
            .expect("write");
        }
        assert!(
            proposals
                .validate(&edit(RULE), &context)
                .expect_err("broad")
                .contains("too broad")
        );
        for index in 0..=MAX_DRY_RUN_FINDINGS {
            std::fs::remove_file(cwd.join(format!("src/m{index}.rs"))).expect("rm");
        }
        proposals.validate(&edit(RULE), &context).expect("valid");
        let stored = proposals.apply(&edit(RULE), &context).expect("stored");
        let text = std::fs::read_to_string(&stored).expect("rule file");
        assert!(
            stored.ends_with("rules/no-unwrap-in-handlers.yaml"),
            "{stored}"
        );
        assert!(
            text.contains("provenance: {source: refinement, date: '"),
            "{text}"
        );
        assert!(text.contains("note: 'refinement ref-1'}"), "{text}");
        assert!(
            text.ends_with("lifecycle: {state: draft, hits: 0, overrides: 0}\n"),
            "{text}"
        );
        // Stored: the same proposal is now a duplicate.
        assert!(proposals.validate(&edit(RULE), &context).is_err());
    }
}
