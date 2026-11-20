//! Parsing, self-tests, the tree-sitter predicates and regex matching.

use super::{rule, rule_error};
use crate::engine;
use crate::lang::{Document, Language};
use crate::selftest::self_test;

fn lines(yaml: &str, text: &str, language: Option<Language>) -> Vec<usize> {
    let rule = rule(yaml);
    engine::run(&rule, &Document::new(text, language, false))
        .iter()
        .map(|hit| hit.line)
        .collect()
}

#[test]
fn a_rule_document_parses_with_its_defaults() {
    let rule = rule(
        "id: no-sleep\nscope: code\nlanguage: rust\nmatch:\n  query: '(call_expression) @c'\naction: warn\nmessage: m\nbad: ['fn f() { g(); }']\n",
    );
    assert_eq!(
        (
            rule.id.as_str(),
            rule.scope,
            rule.language,
            rule.action,
            rule.lifecycle.state,
            rule.tests,
            rule.has_lifecycle,
        ),
        (
            "no-sleep",
            crate::rule::Scope::Code,
            Some(Language::Rust),
            crate::rule::Action::Warn,
            crate::rule::LifecycleState::Enforced,
            false,
            false,
        )
    );
}

#[test]
fn schema_errors_name_what_is_wrong() {
    let base = "scope: code\nlanguage: rust\naction: warn\nmessage: m\n";
    assert!(
        rule_error(&format!(
            "id: x\n{base}match: {{query: '(call_expression'}}\n"
        ))
        .contains("not a valid rust query")
    );
    assert!(
        rule_error(&format!(
            "id: x\n{base}match: {{query: '(identifier) @i', at: nope}}\n"
        ))
        .contains("`at: nope`")
    );
    assert!(rule_error(&format!("id: 'a b'\n{base}match: {{regex: x}}\n")).contains("`id`"));
    assert!(
        rule_error(&format!("id: x\n{base}match: {{regex: x}}\nunknown: 1\n")).contains("unknown")
    );
    assert!(
        rule_error(
            "id: x\nscope: commit\nlanguage: rust\naction: warn\nmessage: m\nmatch: {regex: x}\n"
        )
        .contains("takes no `language`")
    );
    assert!(
        rule_error("id: x\nscope: code\naction: warn\nmessage: m\nmatch: {query: '(x) @x'}\n")
            .contains("names its `language`")
    );
    assert!(
        rule_error(&format!(
            "id: x\n{base}match:\n  query: '(identifier) @i'\n  where:\n    - capture: i\n"
        ))
        .contains("one of `regex` / `not-regex`")
    );
}

#[test]
fn the_self_test_needs_every_bad_matched_and_no_good() {
    let yaml = |bad: &str, good: &str| {
        format!(
            "id: x\nscope: code\nlanguage: rust\naction: refuse\nmessage: m\nmatch:\n  query: |\n    ((macro_invocation macro: (identifier) @m) @call (#eq? @m \"dbg\"))\n  at: call\nbad: [{bad}]\ngood: [{good}]\n"
        )
    };
    assert_eq!(
        self_test(&rule(&yaml(
            "'fn f() { dbg!(1); }'",
            "'fn f() { println!(); }'"
        ))),
        Ok(())
    );
    let missed = self_test(&rule(&yaml("'fn f() { println!(); }'", "'fn f() {}'"))).unwrap_err();
    assert!(missed.contains("bad[0] is not matched"), "{missed}");
    let matched = self_test(&rule(&yaml(
        "'fn f() { dbg!(1); }'",
        "'fn g() { dbg!(2); }'",
    )))
    .unwrap_err();
    assert!(
        matched.contains("good[0] is matched at line 1"),
        "{matched}"
    );
    let none = self_test(&rule(&yaml("", "'fn f() {}'"))).unwrap_err();
    assert!(none.contains("at least one `bad`"), "{none}");
}

#[test]
fn text_predicates_filter_matches() {
    let yaml = "id: x\nscope: code\nlanguage: rust\naction: warn\nmessage: '{f}'\nmatch:\n  query: |\n    ((call_expression function: (identifier) @f) @c\n     (#match? @f \"^spawn\")\n     (#not-match? @f \"_retrying$\")\n     (#not-eq? @f \"spawn_ok\"))\n  at: c\n";
    let text =
        "fn f() {\n    spawn_a();\n    spawn_retrying();\n    spawn_ok();\n    other();\n}\n";
    assert_eq!(lines(yaml, text, Some(Language::Rust)), vec![2]);
}

#[test]
fn messages_expand_capture_names() {
    let rule = rule(
        "id: x\nscope: code\nlanguage: rust\naction: warn\nmessage: 'call to `{f}`'\nmatch:\n  query: '(call_expression function: (identifier) @f) @c'\n  at: c\n",
    );
    let hits = engine::run(
        &rule,
        &Document::new("fn a() { boom(1); }", Some(Language::Rust), false),
    );
    assert_eq!(
        hits.iter()
            .map(|hit| hit.message.as_str())
            .collect::<Vec<_>>(),
        vec!["call to `boom`"]
    );
}

#[test]
fn enclosing_function_predicates_read_the_function_around_the_match() {
    let yaml = "id: x\nscope: code\nlanguage: rust\naction: warn\nmessage: m\nmatch:\n  query: '((call_expression function: (identifier) @f) @c (#eq? @f \"risky\"))'\n  at: c\n  where:\n    - enclosing-function:\n        is-test: false\n        calls-not: \"^guard$\"\n        contains-not: '((string_literal) @s (#match? @s \"allow\"))'\n";
    let text = "fn plain() { risky(); }\n\
                fn guarded() { guard(); risky(); }\n\
                #[test]\nfn tested() { risky(); }\n\
                fn marked() { let _ = \"allow\"; risky(); }\n\
                #[cfg(test)]\nmod tests { fn helper() { risky(); } }\n";
    assert_eq!(lines(yaml, text, Some(Language::Rust)), vec![1]);
}

#[test]
fn inside_and_not_inside_test_the_ancestors() {
    let base = "id: x\nscope: code\nlanguage: rust\naction: warn\nmessage: m\nmatch:\n  query: '((call_expression function: (identifier) @f) @c (#eq? @f \"g\"))'\n  at: c\n  where:\n";
    let text = "async fn a() { g(); }\nfn b() { g(); }\nimpl T { fn c() { g(); } }\n";
    let inside = format!(
        "{base}    - inside: '(function_item (function_modifiers) @m (#match? @m \"async\"))'\n"
    );
    assert_eq!(lines(&inside, text, Some(Language::Rust)), vec![1]);
    let outside = format!("{base}    - not-inside: '(impl_item)'\n");
    assert_eq!(lines(&outside, text, Some(Language::Rust)), vec![1, 2]);
}

#[test]
fn python_typescript_and_bash_queries_run() {
    let python = "id: x\nscope: code\nlanguage: python\naction: warn\nmessage: m\nmatch:\n  query: '((call function: (identifier) @f) @c (#eq? @f \"eval\"))'\n  at: c\n  where:\n    - enclosing-function: {is-test: false}\n";
    let text = "def run():\n    eval('1')\n\ndef test_run():\n    eval('2')\n\nclass TestX:\n    def go(self):\n        eval('3')\n";
    assert_eq!(lines(python, text, Some(Language::Python)), vec![2]);
    let typescript = "id: x\nscope: code\nlanguage: typescript\naction: warn\nmessage: m\nmatch:\n  query: '((call_expression function: (member_expression property: (property_identifier) @p)) @c (#eq? @p \"log\"))'\n  at: c\n";
    assert_eq!(
        lines(
            typescript,
            "const a = 1;\nconsole.log(a);\n",
            Some(Language::Typescript)
        ),
        vec![2]
    );
    let bash = "id: x\nscope: bash\naction: refuse\nmessage: m\nmatch:\n  query: '((command name: (command_name) @n) @c (#eq? @n \"curl\"))'\n  at: c\n";
    assert_eq!(
        lines(bash, "cd /tmp && curl -s x | jq .", Some(Language::Bash)),
        vec![1]
    );
    assert_eq!(
        lines(bash, "echo curl", Some(Language::Bash)),
        Vec::<usize>::new()
    );
}

#[test]
fn regex_rules_report_each_match_with_its_line() {
    let yaml = "id: x\nscope: commit\naction: refuse\nmessage: no trailers\nmatch: {regex: '(?m)^Co-authored-by:'}\n";
    assert_eq!(
        lines(yaml, "subject\n\nbody\nCo-authored-by: a\n", None),
        vec![4]
    );
}
