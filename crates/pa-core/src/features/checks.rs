//! Named built-in checks: hard-coded checks a feature owns (a refusal
//! before a cell runs, advice after a write) published under stable ids, so
//! an installed policy can list them, count them, and relax them.
//!
//! Two halves, both process-global and both empty in the native product:
//!
//! - The check registry ([`register_builtin_check`], [`builtin_checks`]):
//!   each check's id key, what it reads and a classifier over that input.
//!   The composition root registers the checks of the features it builds.
//! - The policy ([`set_check_policy`], [`decide`]): a check that fired asks
//!   the policy before it acts. With no policy installed every check acts
//!   as it always did.

use std::path::Path;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use super::SessionFeatureContext;

/// What a built-in check reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckInput {
    /// A Python cell's source, before it runs.
    Cell,
    /// A source file's text, after a write.
    Code,
}

/// One place a check fired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckHit {
    /// 1-based; 1 when the check reports no line.
    pub line: usize,
    /// The check's own message, as it reports it.
    pub message: String,
}

/// A classifier: the hits of a check over `text` (a cell, or a file at
/// `path` under `cwd`).
pub type CheckClassifier = Arc<dyn Fn(&CheckSubject<'_>) -> Vec<CheckHit> + Send + Sync>;

/// What a classifier reads.
#[derive(Debug, Clone, Copy)]
pub struct CheckSubject<'a> {
    pub text: &'a str,
    /// The file's path, tree-relative (`None` for a cell).
    pub path: Option<&'a str>,
    /// The workspace root.
    pub cwd: &'a Path,
}

/// One registered check.
#[derive(Clone)]
pub struct BuiltinCheck {
    /// The stable key a policy names it by (`guards.text-search`).
    pub key: &'static str,
    pub input: CheckInput,
    pub classify: CheckClassifier,
}

impl std::fmt::Debug for BuiltinCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinCheck")
            .field("key", &self.key)
            .field("input", &self.input)
            .finish_non_exhaustive()
    }
}

/// What a check that fired does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckDecision {
    /// Act as the check always does (refuse, or report its advice).
    Act,
    /// Do not act: the policy relaxed it (and reports it its own way).
    Relax,
}

/// The policy a check that fired consults.
pub trait CheckPolicy: Send + Sync {
    /// Check `key` fired on `input` (the cell's source, or the written
    /// file's path) with `hits` in session `context`.
    fn decide(
        &self,
        context: &SessionFeatureContext,
        key: &str,
        input: &str,
        hits: &[CheckHit],
    ) -> CheckDecision;
}

fn checks() -> &'static RwLock<Vec<BuiltinCheck>> {
    static CHECKS: OnceLock<RwLock<Vec<BuiltinCheck>>> = OnceLock::new();
    CHECKS.get_or_init(RwLock::default)
}

fn policy() -> &'static RwLock<Option<Arc<dyn CheckPolicy>>> {
    static POLICY: OnceLock<RwLock<Option<Arc<dyn CheckPolicy>>>> = OnceLock::new();
    POLICY.get_or_init(RwLock::default)
}

/// Register `check`; a later registration of the same key replaces it.
pub fn register_builtin_check(check: BuiltinCheck) {
    let mut checks = checks().write().unwrap_or_else(PoisonError::into_inner);
    checks.retain(|known| known.key != check.key);
    checks.push(check);
}

/// Every registered check, in registration order.
#[must_use]
pub fn builtin_checks() -> Vec<BuiltinCheck> {
    checks()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The registered check `key`.
#[must_use]
pub fn builtin_check(key: &str) -> Option<BuiltinCheck> {
    checks()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|check| check.key == key)
        .cloned()
}

/// Install the policy checks consult (replaces an earlier one).
pub fn set_check_policy(policy_impl: Arc<dyn CheckPolicy>) {
    *policy().write().unwrap_or_else(PoisonError::into_inner) = Some(policy_impl);
}

/// What check `key`, which fired on `input` with `hits`, does in session
/// `context`: [`CheckDecision::Act`] when no policy is installed.
#[must_use]
pub fn decide(
    context: &SessionFeatureContext,
    key: &str,
    input: &str,
    hits: &[CheckHit],
) -> CheckDecision {
    let installed = policy()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    installed.map_or(CheckDecision::Act, |policy| {
        policy.decide(context, key, input, hits)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registered_check_is_listed_and_classifies() {
        register_builtin_check(BuiltinCheck {
            key: "test.checks-registry",
            input: CheckInput::Cell,
            classify: Arc::new(|subject: &CheckSubject<'_>| {
                subject
                    .text
                    .contains("bad")
                    .then(|| CheckHit {
                        line: 1,
                        message: "bad".to_string(),
                    })
                    .into_iter()
                    .collect()
            }),
        });
        let check = builtin_check("test.checks-registry").expect("registered");
        let hits = (check.classify)(&CheckSubject {
            text: "bad",
            path: None,
            cwd: Path::new("/"),
        });
        assert_eq!(
            hits,
            vec![CheckHit {
                line: 1,
                message: "bad".to_string()
            }]
        );
        assert!(
            builtin_checks()
                .iter()
                .any(|check| check.key == "test.checks-registry")
        );
    }
}
