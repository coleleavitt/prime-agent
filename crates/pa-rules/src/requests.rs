//! The `rules.*` host requests behind `rlm.rules`: `search`, `show`, `add`
//! and `stats`.
//!
//! Every answer is a JSON object; a refused request answers
//! `{"error": <message>, "code": <stable code>}` (the kernel client raises
//! it as `RulesError`).

use std::path::Path;

use serde_json::{Value, json};

use crate::baseline::{BASELINES_DIR, baseline_path, render};
use crate::finding::Finding;
use crate::lifecycle::{self, ChangedBy};
use crate::rule::{LifecycleState, Origin, Scope, parse_rules};
use crate::scan::{scan_tree, tree_files};
use crate::selftest::self_test;
use crate::stats;
use crate::store::{Loaded, RuleSet, project_rules_dir, user_rules_dir};

pub const SEARCH: &str = "rules.search";
pub const SHOW: &str = "rules.show";
pub const ADD: &str = "rules.add";
pub const STATS: &str = "rules.stats";
pub const PROMOTE: &str = "rules.promote";
pub const RETIRE: &str = "rules.retire";

/// Every request type this crate serves.
pub(crate) const REQUEST_TYPES: &[&str] = &[SEARCH, SHOW, ADD, STATS, PROMOTE, RETIRE];

/// The most rules one search returns.
const SEARCH_LIMIT: usize = 20;

/// How many dry-run findings `add` echoes back.
const DRY_RUN_SAMPLE: usize = 10;

fn refused(code: &str, message: impl Into<String>) -> Value {
    json!({ "error": message.into(), "code": code })
}

/// The summary row of one loaded rule (`list --json`, `search`, `stats`).
pub(crate) fn rule_summary(loaded: &Loaded) -> Value {
    let rule = &loaded.rule;
    json!({
        "id": rule.id,
        "scope": rule.scope.name(),
        "language": rule.language.map(crate::lang::Language::name),
        "action": loaded.action.map(crate::rule::Action::name),
        "declaredAction": rule.action.name(),
        "state": loaded.state.name(),
        "origin": rule.origin.name(),
        "file": rule.file.as_ref().map(|file| file.display().to_string()),
        "paths": rule.path_globs,
        "message": rule.message,
        "description": rule.description,
    })
}

/// `rules.search {query}`: rules whose id, message, description or review
/// notes contain every word of `query` (case-insensitive).
pub(crate) fn search(set: &RuleSet, data: &Value) -> Value {
    let query = data
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let rules: Vec<Value> = set
        .rules
        .iter()
        .filter(|loaded| {
            let rule = &loaded.rule;
            let haystack = format!(
                "{} {} {} {} {}",
                rule.id,
                rule.scope.name(),
                rule.message,
                rule.description.as_deref().unwrap_or_default(),
                rule.review.join(" ")
            )
            .to_lowercase();
            words.iter().all(|word| haystack.contains(word))
        })
        .take(SEARCH_LIMIT)
        .map(rule_summary)
        .collect();
    json!({ "rules": rules })
}

/// `rules.show {id}`: one rule in full, with its examples, YAML and counts.
pub(crate) fn show(set: &RuleSet, agent_dir: &Path, data: &Value) -> Value {
    let Some(id) = data.get("id").and_then(Value::as_str) else {
        return refused("invalid_request", "`id` is required");
    };
    let Some(loaded) = set.find(id) else {
        return refused("not_found", format!("no rule `{id}`"));
    };
    let rule = &loaded.rule;
    let mut value = rule_summary(loaded);
    value["review"] = json!(rule.review);
    value["bad"] = json!(rule.bad);
    value["good"] = json!(rule.good);
    value["tests"] = json!(rule.tests);
    value["provenance"] = rule.provenance.as_ref().map_or(Value::Null, |provenance| {
        json!({
            "source": provenance.source,
            "session": provenance.session,
            "date": provenance.date,
            "note": provenance.note,
        })
    });
    value["yaml"] = json!(rule.source);
    value["stats"] = stats::read(agent_dir)
        .rules
        .get(id)
        .map_or(Value::Null, |counts| json!(counts));
    value["lifecycle"] = lifecycle::read(agent_dir)
        .record(rule)
        .map_or(Value::Null, |record| json!(record));
    value
}

/// `rules.promote {id, reason?}` / `rules.retire {id, reason}`: move a rule
/// to `to`, recorded in the lifecycle file (never in the rule's YAML). A
/// built-in rule changes only by the user's `prime-agent rules
/// promote|retire`.
pub(crate) fn change_state(
    set: &RuleSet,
    agent_dir: &Path,
    data: &Value,
    to: LifecycleState,
    by: ChangedBy,
) -> Value {
    let Some(id) = data.get("id").and_then(Value::as_str) else {
        return refused("invalid_request", "`id` is required");
    };
    let reason = data
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(str::to_string);
    if to == LifecycleState::Retired && reason.is_none() {
        return refused("invalid_request", "retiring a rule needs a `reason`");
    }
    let Some(loaded) = set.find(id) else {
        return refused("not_found", format!("no rule `{id}`"));
    };
    if by == ChangedBy::Model && loaded.rule.origin == Origin::Builtin {
        return refused(
            "builtin",
            format!(
                "`{id}` is a built-in rule: only the user changes its state (`prime-agent rules {} {id}`); override one site with `# pa: allow-rule {id} -- <why>`",
                if to == LifecycleState::Retired {
                    "retire"
                } else {
                    "promote"
                }
            ),
        );
    }
    let own = stats::read(agent_dir)
        .rules
        .get(id)
        .cloned()
        .unwrap_or_default();
    match lifecycle::change(
        agent_dir,
        &loaded.rule,
        to,
        by,
        reason,
        &own,
        stats::now_ms(),
    ) {
        Ok(transition) => json!({
            "id": id,
            "from": transition.from.name(),
            "to": transition.to.name(),
            "by": transition.by,
            "reason": transition.reason,
            "counts": transition.counts,
            "action": loaded.rule.action_in(to).map(crate::rule::Action::name),
        }),
        Err(error) => refused("unchanged", error),
    }
}

/// `rules.stats {}`: every loaded rule's counters (and the counters of
/// rules no longer loaded).
pub(crate) fn stats_reply(set: &RuleSet, agent_dir: &Path) -> Value {
    let counts = stats::read(agent_dir);
    let rules: Vec<Value> = set
        .rules
        .iter()
        .map(|loaded| {
            let mut value = json!({
                "id": loaded.rule.id,
                "action": loaded.action.map(crate::rule::Action::name),
                "state": loaded.state.name(),
                "origin": loaded.rule.origin.name(),
            });
            let own = counts
                .rules
                .get(&loaded.rule.id)
                .cloned()
                .unwrap_or_default();
            value["hits"] = json!(own.hits);
            value["refusals"] = json!(own.refusals);
            value["overrides"] = json!(own.overrides);
            value["lastHitMs"] = json!(own.last_hit_ms);
            value
        })
        .collect();
    let unloaded: Vec<&String> = counts
        .rules
        .keys()
        .filter(|id| set.find(id).is_none())
        .collect();
    json!({ "rules": rules, "unloaded": unloaded, "errors": set.errors.iter().map(ToString::to_string).collect::<Vec<_>>() })
}

/// Where `rules.add` stores a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddScope {
    User,
    Project,
}

/// `rules.add {yaml, scope}`: validate the YAML (one document), run its
/// self-test and, for a code rule, a dry run over the tree; store it as a
/// `draft` under the user or project rules dir. A project rule that
/// already has findings in the tree gets a baseline of them, so only new
/// occurrences remind.
pub(crate) fn add(set: &RuleSet, cwd: &Path, agent_dir: &Path, data: &Value) -> Value {
    let Some(yaml) = data.get("yaml").and_then(Value::as_str) else {
        return refused("invalid_request", "`yaml` is required");
    };
    let scope = match data.get("scope").and_then(Value::as_str).unwrap_or("user") {
        "user" => AddScope::User,
        "project" => AddScope::Project,
        other => {
            return refused(
                "invalid_request",
                format!("`scope` is `user` or `project`, not `{other}`"),
            );
        }
    };
    let mut parsed = parse_rules(yaml, Origin::Inline, None);
    if parsed.len() != 1 {
        return refused(
            "invalid_rule",
            format!(
                "`yaml` must hold exactly one rule document, found {}",
                parsed.len()
            ),
        );
    }
    let rule = match parsed.remove(0) {
        Ok(rule) => rule,
        Err(error) => return refused("invalid_rule", error.to_string()),
    };
    if rule.has_lifecycle && rule.lifecycle.state != LifecycleState::Draft {
        return refused(
            "invalid_rule",
            "a new rule starts as `lifecycle: {state: draft}`; drop `lifecycle` or set state: draft",
        );
    }
    if let Err(message) = self_test(&rule) {
        return refused("self_test_failed", message);
    }
    if set.find(&rule.id).is_some() {
        return refused(
            "already_exists",
            format!("a rule `{}` already exists", rule.id),
        );
    }
    let dir = match scope {
        AddScope::User => user_rules_dir(agent_dir),
        AddScope::Project => project_rules_dir(cwd),
    };
    let file = dir.join(format!("{}.yaml", rule.id));
    if file.exists() {
        return refused("already_exists", format!("{} exists", file.display()));
    }
    // The dry run: the rule over the session's tree as it is now.
    let findings: Vec<Finding> = if rule.scope == Scope::Code {
        let probe = RuleSet::from_rules(vec![rule.clone()]);
        scan_tree(&probe, cwd, &tree_files(cwd, &[])).findings
    } else {
        Vec::new()
    };
    let mut text = yaml.trim_end().to_string();
    text.push('\n');
    if !rule.has_lifecycle {
        text.push_str("lifecycle: {state: draft, hits: 0, overrides: 0}\n");
    }
    let write = || -> std::io::Result<Option<String>> {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&file, &text)?;
        if scope == AddScope::Project && !findings.is_empty() {
            std::fs::create_dir_all(dir.join(BASELINES_DIR))?;
            let path = baseline_path(&dir, &rule.id);
            std::fs::write(
                &path,
                render(&rule.id, &findings.iter().collect::<Vec<_>>()),
            )?;
            return Ok(Some(path.display().to_string()));
        }
        Ok(None)
    };
    let baseline = match write() {
        Ok(baseline) => baseline,
        Err(error) => return refused("write_failed", format!("{}: {error}", file.display())),
    };
    json!({
        "id": rule.id,
        "path": file.display().to_string(),
        "state": LifecycleState::Draft.name(),
        "action": "remind",
        "dryRun": {
            "findings": findings.len(),
            "sample": findings.iter().take(DRY_RUN_SAMPLE).map(Finding::line_text).collect::<Vec<_>>(),
        },
        "baseline": baseline,
    })
}
