//! Crate-level tests: the repository's own rules, parsing and matching,
//! the CLI, the session seams and the `rules.*` requests.

mod cli;
mod matching;
mod ported;
mod seams;

use std::sync::Arc;

use crate::rule::{Origin, Rule, parse_rule};

/// Compile one rule document (panics on a schema error).
fn rule(yaml: &str) -> Arc<Rule> {
    Arc::new(parse_rule(yaml, Origin::Inline, None).unwrap_or_else(|error| panic!("{error}")))
}

/// The schema error of one rule document.
fn rule_error(yaml: &str) -> String {
    parse_rule(yaml, Origin::Inline, None)
        .err()
        .map(|error| error.message)
        .unwrap_or_default()
}
