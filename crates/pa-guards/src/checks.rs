//! The guards' hard-coded checks as named built-in checks
//! (`pa_core::features::checks`): the composition root registers
//! [`builtin_checks`] so a rule store can list, count and relax them. The
//! classifiers are the guards' own functions, unchanged.

use std::path::Path;
use std::sync::Arc;

use pa_core::features::checks::{BuiltinCheck, CheckHit, CheckInput, CheckSubject};

use crate::{scaffold_detector, slop_guard, steer};

/// A cell that looks a definition up by text (`src.find("fn x")`), refused
/// before it runs.
pub const TEXT_SEARCH: &str = "guards.text-search";
/// The slop guard's advice over a file a cell wrote.
pub const SLOP: &str = "guards.slop";
/// The scaffold detector (stubs, placeholders, `todo!()`) over the lines a
/// cell's write added.
pub const SCAFFOLD: &str = "guards.scaffold";

fn text_search(subject: &CheckSubject<'_>) -> Vec<CheckHit> {
    steer::refuse_text_definition_lookup(subject.text)
        .map(|message| CheckHit { line: 1, message })
        .into_iter()
        .collect()
}

pub(crate) fn slop_hits(report: &slop_guard::SlopReport) -> Vec<CheckHit> {
    report
        .findings
        .iter()
        .map(|finding| CheckHit {
            line: finding.line.unwrap_or(1),
            message: format!("[{}] {}", finding.rule, finding.message),
        })
        .collect()
}

fn slop(subject: &CheckSubject<'_>) -> Vec<CheckHit> {
    let path = Path::new(subject.path.unwrap_or("snippet.rs"));
    let report = slop_guard::run_all_checks_scoped(
        path,
        subject.text,
        None,
        subject.cwd,
        slop_guard::SlopScope::Full,
    );
    slop_hits(&report)
}

/// One scaffold finding as the check reports it.
pub(crate) fn scaffold_message(finding: &scaffold_detector::ScaffoldFinding) -> String {
    format!(
        "{} ({}): {}",
        finding.category.label(),
        finding.severity.label(),
        finding.matched
    )
}

pub(crate) fn scaffold_hits(findings: &[scaffold_detector::ScaffoldFinding]) -> Vec<CheckHit> {
    findings
        .iter()
        .map(|finding| CheckHit {
            line: finding.line,
            message: scaffold_message(finding),
        })
        .collect()
}

fn scaffold(subject: &CheckSubject<'_>) -> Vec<CheckHit> {
    let is_test = subject
        .path
        .is_some_and(|path| scaffold_detector::is_test_path(Path::new(path)));
    scaffold_hits(&scaffold_detector::scan_text(subject.text, is_test))
}

/// Every check this crate publishes.
#[must_use]
pub fn builtin_checks() -> Vec<BuiltinCheck> {
    vec![
        BuiltinCheck {
            key: TEXT_SEARCH,
            input: CheckInput::Cell,
            classify: Arc::new(text_search),
        },
        BuiltinCheck {
            key: SLOP,
            input: CheckInput::Code,
            classify: Arc::new(slop),
        },
        BuiltinCheck {
            key: SCAFFOLD,
            input: CheckInput::Code,
            classify: Arc::new(scaffold),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(key: &str, text: &str, path: Option<&str>) -> Vec<CheckHit> {
        let check = builtin_checks()
            .into_iter()
            .find(|check| check.key == key)
            .expect("published");
        (check.classify)(&CheckSubject {
            text,
            path,
            cwd: Path::new("/nonexistent"),
        })
    }

    #[test]
    fn the_published_checks_classify_with_the_guards_own_logic() {
        let code =
            "src = open('crates/a/src/lib.rs').read()\nprint(src.find('fn handle_request'))\n";
        assert_eq!(
            run(TEXT_SEARCH, code, None),
            vec![CheckHit {
                line: 1,
                message: steer::refuse_text_definition_lookup(code).expect("refused"),
            }]
        );
        assert!(run(TEXT_SEARCH, "print(1)", None).is_empty());
        assert!(!run(SCAFFOLD, "fn f() { todo!() }\n", Some("src/lib.rs")).is_empty());
        assert!(run(SCAFFOLD, "fn f() -> u32 { 1 }\n", Some("src/lib.rs")).is_empty());
    }
}
