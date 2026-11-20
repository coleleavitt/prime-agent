//! The repository's `.prime/rules/` (the ported codegraph rules): every one
//! loads and passes its own bad/good self-test.

use std::path::PathBuf;

use crate::store::{RuleSet, Sources};

fn repo_rules_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.prime/rules")
}

#[test]
fn every_repository_rule_loads_and_passes_its_self_test() {
    let set = RuleSet::load(&Sources {
        user_dir: None,
        project_dir: Some(repo_rules_dir()),
        project_trusted: true,
        ..Sources::default()
    });
    let errors: Vec<String> = set.errors.iter().map(ToString::to_string).collect();
    assert_eq!(errors, Vec::<String>::new());
    let mut ids: Vec<&str> = set
        .rules
        .iter()
        .map(|loaded| loaded.rule.id.as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec![
            "pa-float-parse-js-parity",
            "pa-lock-unwrap-outside-tests",
            "pa-spawn-without-text-busy-retry",
            "pa-std-guard-across-await",
            "pa-test-engine-on-resolved-agent-dir",
            "pa-test-env-mutation-without-lock",
            "pa-test-git-without-isolation",
            "pa-test-global-count-assertion",
            "pa-test-proc-self-fd-number",
            "pa-test-spawn-without-state-isolation",
            "pa-unvalidated-name-path-join",
        ]
    );
}
