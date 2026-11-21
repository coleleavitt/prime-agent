//! Built-in rules: the hard-coded checks of pa-bash (its `bash()` guards)
//! and of the features that publish theirs in
//! `pa_core::features::checks` (pa-guards' text-search refusal, slop
//! guard and scaffold detector), registered under stable ids so they share
//! search, stats, overrides and the lifecycle with YAML rules.
//!
//! Each is a YAML document shipped in `builtin/` whose `match` is
//! `builtin: <key>`: the engine dispatches to the check's own classifier,
//! unchanged (`bash.<guard>` to `pa_bash::check_guard`, any other key to
//! the registered classifier). The checks keep acting where they always
//! did (the guard pipeline, pa-guards' hooks); the rules feature relaxes a
//! check that is overridden, a draft or retired (`crate::feature`). A key
//! whose check is not in this build (pa-guards left out) loads no rule.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use pa_bash::{GuardContext, GuardKind, Script};

use crate::lang::Document;
use crate::rule::{Origin, Rule, RuleError, parse_rules};

/// The built-in rule documents.
const DOCUMENTS: &[(&str, &str)] = &[
    ("builtin/bash.yaml", include_str!("../builtin/bash.yaml")),
    (
        "builtin/guards.yaml",
        include_str!("../builtin/guards.yaml"),
    ),
    (
        "builtin/models.yaml",
        include_str!("../builtin/models.yaml"),
    ),
];

/// The prefix of a pa-bash guard's key (`bash.grep`).
const BASH_PREFIX: &str = "bash.";

/// The pa-bash guard a key names.
pub(crate) fn bash_guard(key: &str) -> Option<GuardKind> {
    GuardKind::from_key(key.strip_prefix(BASH_PREFIX)?)
}

/// Whether `key` names a check this build has.
pub(crate) fn is_known(key: &str) -> bool {
    bash_guard(key).is_some() || pa_core::features::checks::builtin_check(key).is_some()
}

/// The workspace a document with none is checked in (self-tests): a
/// directory that does not exist, so no check reads the machine's files.
pub(crate) const DETACHED_CWD: &str = "/nonexistent/pa-rules-builtin";

/// The workspace a document is checked in.
fn cwd_of(document: &Document<'_>) -> std::path::PathBuf {
    document
        .cwd
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from(DETACHED_CWD))
}

/// The hits (line, the check's own message) of check `key` on `document`.
pub(crate) fn run(key: &str, document: &Document<'_>) -> Vec<(usize, String)> {
    let cwd = cwd_of(document);
    if let Some(guard) = bash_guard(key) {
        return bash_refusal(guard, document.text, &cwd)
            .map(|message| vec![(1, message)])
            .unwrap_or_default();
    }
    let Some(check) = pa_core::features::checks::builtin_check(key) else {
        return Vec::new();
    };
    (check.classify)(&pa_core::features::checks::CheckSubject {
        text: document.text,
        path: document.path.as_deref(),
        cwd: &cwd,
    })
    .into_iter()
    .map(|hit| (hit.line.max(1), hit.message))
    .collect()
}

/// The refusal message pa-bash's `guard` gives `command` run in `cwd`.
pub(crate) fn bash_refusal(guard: GuardKind, command: &str, cwd: &Path) -> Option<String> {
    let context = GuardContext::new(cwd, BTreeMap::new());
    pa_bash::check_guard(guard, &Script::bare(command), &context)
        .err()
        .map(|refusal| refusal.message)
}

/// Every built-in rule this build has, and the documents that did not
/// load (a shipped document that fails is a bug the tests catch).
pub(crate) fn load() -> (Vec<Arc<Rule>>, Vec<RuleError>) {
    let mut rules = Vec::new();
    let mut errors = Vec::new();
    for (name, text) in DOCUMENTS {
        for document in parse_rules_lenient(text, Path::new(name)) {
            match document {
                Ok(Some(rule)) => match crate::selftest::self_test(&rule) {
                    Ok(()) => rules.push(rule),
                    Err(message) => errors.push(RuleError {
                        id: Some(rule.id.clone()),
                        file: rule.file.clone(),
                        message,
                    }),
                },
                Ok(None) => {}
                Err(error) => errors.push(error),
            }
        }
    }
    (rules, errors)
}

/// Parse `text`'s documents; a document whose check this build lacks is
/// skipped (`Ok(None)`), not an error.
fn parse_rules_lenient(text: &str, file: &Path) -> Vec<Result<Option<Arc<Rule>>, RuleError>> {
    parse_rules(text, Origin::Builtin, Some(file))
        .into_iter()
        .map(|parsed| match parsed {
            Ok(rule) => Ok(Some(rule)),
            Err(error) if error.message.contains("names no available built-in check") => Ok(None),
            Err(error) => Err(error),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selftest::self_test;

    #[test]
    fn every_pa_bash_guard_is_a_built_in_rule_that_passes_its_self_test() {
        let (rules, errors) = load();
        assert!(errors.is_empty(), "{errors:?}");
        for guard in GuardKind::ALL {
            let key = format!("{BASH_PREFIX}{}", guard.key());
            let rule = rules
                .iter()
                .find(|rule| rule.builtin_key() == Some(key.as_str()))
                .unwrap_or_else(|| panic!("no built-in rule for {key}"));
            assert_eq!(rule.origin, Origin::Builtin);
            self_test(rule).unwrap_or_else(|error| panic!("{}: {error}", rule.id));
        }
    }

    #[test]
    fn a_built_in_finding_carries_the_guards_own_message() {
        let command = "grep -rn 'fn handle_request' crates/";
        let document = Document::new(command, None, false);
        let hits = run("bash.grep", &document);
        assert_eq!(
            hits,
            vec![(
                1,
                bash_refusal(GuardKind::Grep, command, Path::new(DETACHED_CWD)).expect("refused")
            )]
        );
        assert!(hits[0].1.contains("allow_grep=True"));
    }

    /// models.json has one writer: a direct write from a cell or a shell
    /// command is a refusing built-in rule.
    #[test]
    fn direct_writes_to_models_json_are_refusing_built_in_rules() {
        let (rules, errors) = load();
        assert!(errors.is_empty(), "{errors:?}");
        for id in ["pa-models-json-write", "pa-models-json-write-shell"] {
            let rule = rules
                .iter()
                .find(|rule| rule.id == id)
                .unwrap_or_else(|| panic!("no built-in rule {id}"));
            assert_eq!(rule.origin, Origin::Builtin);
            assert_eq!(rule.action, crate::rule::Action::Refuse, "{id}");
        }
    }

    #[test]
    fn a_yaml_rule_cannot_name_a_built_in_check() {
        let error = crate::rule::parse_rule(
            "id: x\nscope: bash\naction: refuse\nmessage: m\nmatch: {builtin: bash.grep}\nbad: [a]\n",
            Origin::User,
            None,
        )
        .expect_err("refused");
        assert!(error.message.contains("only built-in rules"), "{error}");
    }
}
