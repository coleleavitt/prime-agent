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
use std::path::{Path, PathBuf};

use pa_core::refinement::extension::{
    ExtensionContext,
    ExtensionEdit,
    ExtensionTarget,
    RefinementExtension,
};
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

/// Everything loaded for a session in `cwd` (built-ins, user and project
/// rules): a new rule may not reuse any of their ids.
fn loaded(cwd: &Path, agent_dir: &Path) -> RuleSet {
    RuleSet::load(&Sources {
        user_dir: Some(user_rules_dir(agent_dir)),
        project_dir: Some(project_rules_dir(cwd)),
        project_trusted: true,
        agent_dir: Some(agent_dir.to_path_buf()),
        builtins: true,
    })
}

/// Why [`add_draft_rule`] stored nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddRuleError {
    /// A rule with the id exists (loaded, or its file is there).
    Exists(String),
    /// The document did not parse, failed its self-test, or could not be
    /// written.
    Refused(String),
}

impl std::fmt::Display for AddRuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exists(message) | Self::Refused(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for AddRuleError {}

/// Store `yaml` (one rule document) as a draft user rule, the way
/// `rlm.rules.add` does: validated, self-tested, a code rule dry-run over
/// the tree at `cwd`, written to `<agent dir>/rules/<id>.yaml` with
/// `lifecycle: {state: draft}`, so it only reminds until the lifecycle
/// promotes it. Returns the file's path.
///
/// # Errors
///
/// [`AddRuleError::Exists`] when the id is taken; [`AddRuleError::Refused`]
/// for any other reason the rule store gives.
pub fn add_draft_rule(agent_dir: &Path, cwd: &Path, yaml: &str) -> Result<PathBuf, AddRuleError> {
    let set = loaded(cwd, agent_dir);
    let reply = crate::requests::add(
        &set,
        cwd,
        agent_dir,
        &json!({"yaml": yaml, "scope": "user"}),
    );
    if let Some(message) = reply.get("error").and_then(serde_json::Value::as_str) {
        let message = message.to_string();
        return Err(
            if reply.get("code").and_then(serde_json::Value::as_str) == Some("already_exists") {
                AddRuleError::Exists(message)
            } else {
                AddRuleError::Refused(message)
            },
        );
    }
    Ok(PathBuf::from(
        reply
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
    ))
}

impl RefinementExtension for RuleProposals {
    fn kind(&self) -> &'static str {
        RULE_KIND
    }

    fn guidance(&self) -> String {
        GUIDANCE.to_string()
    }

    fn validate(
        &self,
        edit: &ExtensionEdit,
        context: &ExtensionContext,
    ) -> Result<ExtensionTarget, String> {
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
        let set = loaded(&context.cwd, agent_dir);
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
        Ok(ExtensionTarget::New)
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
        add_draft_rule(agent_dir, &context.cwd, &yaml)
            .map(|path| path.display().to_string())
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = "id: lesson-unlace-raw-image
scope: bash
match:
  regex: '\\bunlace\\b[^;&|]*\\s--raw-image(?:[\\s=]|$)'
action: remind
message: unlace has no --raw-image option
bad: [\"unlace disassemble --raw-image fw.bin\"]
good: [\"unlace disassemble --raw fw.bin\"]
";

    fn agent_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pa-rules-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn a_draft_rule_is_stored_once_and_only_when_its_examples_hold() {
        let dir = agent_dir("draft");
        let path = add_draft_rule(&dir, &dir, YAML).expect("stored");
        assert_eq!(path, dir.join("rules").join("lesson-unlace-raw-image.yaml"));
        let text = std::fs::read_to_string(&path).expect("rule file");
        assert!(text.contains("lifecycle: {state: draft"));
        assert!(matches!(
            add_draft_rule(&dir, &dir, YAML),
            Err(AddRuleError::Exists(_))
        ));
        let wide = YAML
            .replace("lesson-unlace-raw-image", "lesson-too-wide")
            .replace("--raw fw.bin", "--raw-image fw.bin");
        assert!(matches!(
            add_draft_rule(&dir, &dir, &wide),
            Err(AddRuleError::Refused(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
