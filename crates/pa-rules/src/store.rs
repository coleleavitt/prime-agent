//! Where rules live and how a set of them loads: the user's
//! `<agent dir>/rules/*.yaml` and the project's `.prime/rules/*.yaml`,
//! each rule compiled and self-tested, with its baseline.
//!
//! Trust: a project's rules apply in full only in a trusted workspace. An
//! untrusted project's rules may only add restrictions the model reads
//! (`refuse` and `remind`; a `warn` reads as `remind`) and never replace a
//! user rule of the same id.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::baseline::{Baseline, baseline_path};
use crate::rule::{Action, LifecycleState, Origin, Rule, RuleError, parse_rules};
use crate::selftest::self_test;

/// The project rules directory, relative to the workspace root.
pub const PROJECT_RULES_DIR: &str = ".prime/rules";

/// The user rules directory under the agent dir.
pub(crate) const USER_RULES_DIR: &str = "rules";

/// The user rules directory of `agent_dir`.
pub(crate) fn user_rules_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join(USER_RULES_DIR)
}

/// The project rules directory of the workspace `root`.
pub(crate) fn project_rules_dir(root: &Path) -> PathBuf {
    root.join(PROJECT_RULES_DIR)
}

/// What to load.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sources {
    pub(crate) user_dir: Option<PathBuf>,
    pub(crate) project_dir: Option<PathBuf>,
    /// Whether the project's rules apply in full.
    pub(crate) project_trusted: bool,
    /// The agent dir whose `rules/lifecycle.json` records the rules'
    /// states (`crate::lifecycle`); `None` keeps every YAML state.
    pub(crate) agent_dir: Option<PathBuf>,
    /// Whether the built-in rules (`crate::builtin`) join the set.
    pub(crate) builtins: bool,
}

/// One loaded rule and the action it may take in this set.
#[derive(Debug, Clone)]
pub(crate) struct Loaded {
    pub(crate) rule: Arc<Rule>,
    /// The rule's effective action after its lifecycle and the trust
    /// clamp; `None`: it does not run (retired).
    pub(crate) action: Option<Action>,
    /// The rule's lifecycle state: the recorded one
    /// (`crate::lifecycle`), else its YAML's.
    pub(crate) state: LifecycleState,
}

/// A loaded set of rules.
#[derive(Debug, Default, Clone)]
pub(crate) struct RuleSet {
    pub(crate) rules: Vec<Loaded>,
    /// Documents that did not load, rules that failed their self-test, and
    /// project rules the trust gate dropped.
    pub(crate) errors: Vec<RuleError>,
    baselines: HashMap<String, Baseline>,
}

/// The `*.yaml` / `*.yml` files of `dir`, sorted.
pub(crate) fn rule_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("yaml" | "yml")
                )
        })
        .collect();
    files.sort();
    files
}

fn load_dir(dir: &Path, origin: Origin) -> (Vec<Arc<Rule>>, Vec<RuleError>) {
    let mut rules = Vec::new();
    let mut errors = Vec::new();
    for file in rule_files(dir) {
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) => {
                errors.push(RuleError {
                    id: None,
                    file: Some(file.clone()),
                    message: format!("cannot read: {error}"),
                });
                continue;
            }
        };
        for parsed in parse_rules(&text, origin, Some(&file)) {
            match parsed {
                Ok(rule) => match self_test(&rule) {
                    Ok(()) => rules.push(rule),
                    Err(message) => errors.push(RuleError {
                        id: Some(rule.id.clone()),
                        file: Some(file.clone()),
                        message,
                    }),
                },
                Err(error) => errors.push(error),
            }
        }
    }
    (rules, errors)
}

impl RuleSet {
    /// Load every rule `sources` names. Never fails: what does not load
    /// is reported in [`RuleSet::errors`].
    pub(crate) fn load(sources: &Sources) -> Self {
        let mut set = RuleSet::default();
        let (user, user_errors) = sources
            .user_dir
            .as_deref()
            .map(|dir| load_dir(dir, Origin::User))
            .unwrap_or_default();
        let (project, project_errors) = sources
            .project_dir
            .as_deref()
            .map(|dir| load_dir(dir, Origin::Project))
            .unwrap_or_default();
        let (builtins, builtin_errors) = if sources.builtins {
            crate::builtin::load()
        } else {
            (Vec::new(), Vec::new())
        };
        set.errors.extend(builtin_errors);
        set.errors.extend(user_errors);
        set.errors.extend(project_errors);
        let mut by_id: Vec<Arc<Rule>> = builtins;
        let mut push = |rule: Arc<Rule>, set: &mut RuleSet| {
            if let Some(existing) = by_id.iter().position(|known| known.id == rule.id) {
                let known = &by_id[existing];
                if known.origin == Origin::Builtin {
                    set.errors.push(RuleError {
                        id: Some(rule.id.clone()),
                        file: rule.file.clone(),
                        message: "the id is a built-in rule's".to_string(),
                    });
                    return;
                }
                if known.origin == rule.origin {
                    set.errors.push(RuleError {
                        id: Some(rule.id.clone()),
                        file: rule.file.clone(),
                        message: format!(
                            "duplicate id (also in {})",
                            known
                                .file
                                .as_deref()
                                .map_or_else(String::new, |file| file.display().to_string())
                        ),
                    });
                    return;
                }
                if rule.origin == Origin::Project && !sources.project_trusted {
                    set.errors.push(RuleError {
                        id: Some(rule.id.clone()),
                        file: rule.file.clone(),
                        message: "an untrusted project's rule cannot replace the user rule \
                                  of the same id"
                            .to_string(),
                    });
                    return;
                }
                by_id[existing] = rule;
                return;
            }
            by_id.push(rule);
        };
        for rule in user {
            push(rule, &mut set);
        }
        for rule in project {
            push(rule, &mut set);
        }
        let records = sources
            .agent_dir
            .as_deref()
            .map(crate::lifecycle::read)
            .unwrap_or_default();
        for rule in by_id {
            let state = records.state(&rule);
            let action = rule.action_in(state).map(|action| {
                if rule.origin == Origin::Project && !sources.project_trusted {
                    clamp_untrusted(action)
                } else {
                    action
                }
            });
            if let Some(dir) = rule.file.as_deref().and_then(Path::parent) {
                let baseline = Baseline::load(&baseline_path(dir, &rule.id));
                if baseline.len() > 0 {
                    set.baselines.insert(rule.id.clone(), baseline);
                }
            }
            set.rules.push(Loaded {
                rule,
                action,
                state,
            });
        }
        set
    }

    /// A set of already compiled rules with no baselines (tests, dry runs).
    pub(crate) fn from_rules(rules: Vec<Arc<Rule>>) -> Self {
        Self {
            rules: rules
                .into_iter()
                .map(|rule| Loaded {
                    action: rule.effective_action(),
                    state: rule.lifecycle.state,
                    rule,
                })
                .collect(),
            errors: Vec::new(),
            baselines: HashMap::new(),
        }
    }

    /// A fresh copy of every rule's baseline (each check consumes one).
    pub(crate) fn baselines(&self) -> HashMap<String, Baseline> {
        self.baselines.clone()
    }

    pub(crate) fn find(&self, id: &str) -> Option<&Loaded> {
        self.rules.iter().find(|loaded| loaded.rule.id == id)
    }
}

/// An untrusted project's rule may refuse or remind; anything else reads
/// as a reminder.
fn clamp_untrusted(action: Action) -> Action {
    match action {
        Action::Refuse => Action::Refuse,
        Action::Warn | Action::Remind => Action::Remind,
    }
}
