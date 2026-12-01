//! # pa-rules
//!
//! One self-checking rule store (`docs/rules-design.md`): a rule is a YAML
//! document (a tree-sitter query with `where` predicates, or a regex) that
//! proves itself on its own `bad` and `good` examples before it runs.
//!
//! - `prime-agent rules check` ([`cli`]) runs the project's rules over the
//!   tree for the merge gate, with baselines for findings that predate a
//!   rule and in-code overrides that carry a reason.
//! - [`RulesFeature`] runs them in sessions: before a command or a cell,
//!   before a host request, and over the lines a write changed; the model
//!   reads and adds rules through `rlm.rules.*` (`rules.*` host requests).
//!
//! Wired by `pa-cli` behind `feature = "rules"`; see `README.md`.

mod baseline;
mod builtin;
pub mod cli;
mod diff;
mod engine;
mod feature;
mod finding;
mod flow;
mod lang;
mod lifecycle;
mod proposals;
mod requests;
mod rule;
mod scan;
mod selftest;
mod settings;
mod stats;
mod store;

pub use feature::{RulesFeature, TrustProbe};
pub use proposals::{AddRuleError, RULE_KIND, RuleProposals, add_draft_rule};
pub use store::PROJECT_RULES_DIR;
