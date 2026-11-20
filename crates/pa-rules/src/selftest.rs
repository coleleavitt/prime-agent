//! A rule's own test: it must match every `bad` example and none of the
//! `good` ones. A rule that fails it never runs.

use crate::engine;
use crate::lang::Document;
use crate::rule::Rule;

/// Why `rule` fails its self-test, or `Ok` when it passes.
pub(crate) fn self_test(rule: &Rule) -> Result<(), String> {
    if rule.bad.is_empty() {
        return Err("a rule needs at least one `bad` example it matches".to_string());
    }
    let language = rule.document_language();
    let mut failures = Vec::new();
    for (index, example) in rule.bad.iter().enumerate() {
        let document = Document::new(example, language, false);
        if engine::run(rule, &document).is_empty() {
            failures.push(format!("bad[{index}] is not matched"));
        }
    }
    for (index, example) in rule.good.iter().enumerate() {
        let document = Document::new(example, language, false);
        let hits = engine::run(rule, &document);
        if let Some(hit) = hits.first() {
            failures.push(format!(
                "good[{index}] is matched at line {} (`{}`)",
                hit.line,
                hit.snippet.chars().take(60).collect::<String>()
            ));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("self-test failed: {}", failures.join("; ")))
    }
}
