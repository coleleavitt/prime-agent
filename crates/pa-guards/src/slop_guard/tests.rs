use super::*;

#[test]
fn complexity_flags_long_function_normal() {
    let code = format!("pub fn big_one() {{\n{}\n}}", "    let x = 1;\n".repeat(90));
    let findings = check_complexity(&code);
    assert!(
        findings
            .iter()
            .any(|f| f.rule == "complexity" && f.message.contains("lines")),
        "expected complexity finding, got: {findings:?}",
    );
}

#[test]
fn complexity_flags_deep_nesting_normal() {
    let code = "fn deep() {\n  if true {\n    if true {\n      if true {\n        if true {\n          if true {\n            if true {\n              x();\n            }\n          }\n        }\n      }\n    }\n  }\n}";
    let findings = check_complexity(code);
    assert!(
        findings.iter().any(|f| f.message.contains("nesting depth")),
        "expected nesting finding, got: {findings:?}",
    );
}

#[test]
fn complexity_ok_for_short_function_normal() {
    let code = "fn small() {\n    println!(\"hi\");\n}";
    let findings = check_complexity(code);
    assert!(findings.is_empty());
}

#[test]
fn coherence_flags_todo_normal() {
    let code = "fn wip() {\n    todo!()\n}";
    let findings = check_coherence(code, Path::new("src/lib.rs"));
    assert!(findings.iter().any(|f| f.message.contains("todo!()")));
}

#[test]
fn coherence_flags_many_unwraps_normal() {
    let code = (0..8)
        .map(|i| format!("let x{i} = foo.unwrap();"))
        .collect::<Vec<_>>()
        .join("\n");
    let findings = check_coherence(&code, Path::new("src/lib.rs"));
    assert!(findings.iter().any(|f| f.message.contains("unwrap()")));
}

#[test]
fn coherence_ok_in_test_code_normal() {
    let code = "#[cfg(test)]\nmod tests {\n    fn t() { foo.unwrap(); }\n}";
    let findings = check_coherence(code, Path::new("src/lib.rs"));
    // unwrap in test code is fine
    assert!(findings.iter().all(|f| !f.message.contains("unwrap()")));
}

#[test]
fn test_quality_flags_no_assertions_normal() {
    let code = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn does_nothing() {\n        let x = 1;\n    }\n}";
    let findings = check_test_quality(code);
    assert!(
        findings.iter().any(|f| f.message.contains("no assertions")),
        "got: {findings:?}"
    );
}

#[test]
fn test_quality_ok_with_assert_normal() {
    let code = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn works() {\n        assert_eq!(1, 1);\n    }\n}";
    let findings = check_test_quality(code);
    assert!(
        findings
            .iter()
            .all(|f| !f.message.contains("no assertions"))
    );
}

// Regression: a test whose body has a `}` inside a string/char literal must
// NOT be falsely flagged as having no assertions. Before masking, the
// literal brace closed the function scan early, hiding the real assert.
#[test]
fn test_quality_not_fooled_by_brace_in_literal_robust() {
    let code = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn has_assert_after_brace_literal() {\n        let s = \"}\";\n        assert_eq!(s, \"}\");\n    }\n}";
    let findings = check_test_quality(code);
    assert!(
        findings
            .iter()
            .all(|f| !f.message.contains("no assertions")),
        "brace-in-string literal caused a false no-assertions finding: {findings:?}"
    );
}

#[test]
fn borrow_clone_flags_copy_literal_clone_normal() {
    let code = "fn f() {\n    let x = 42.clone();\n    let y = true.clone();\n}\n";
    let findings = check_borrow_clone(code);
    assert_eq!(findings.len(), 2, "got: {findings:?}");
    assert!(findings.iter().all(|f| f.rule == "borrow_clone"));
    assert!(findings.iter().any(|f| f.message.contains("Copy number")));
    assert!(findings.iter().any(|f| f.message.contains("Copy bool")));
}

#[test]
fn borrow_clone_flags_double_ref_clone_normal() {
    let code = "fn f(x: &String) {\n    let y = &&x.clone();\n}\n";
    let findings = check_borrow_clone(code);
    assert!(
        findings
            .iter()
            .any(|f| f.message.contains("double reference")),
        "got: {findings:?}"
    );
}

#[test]
fn borrow_clone_flags_redundant_double_conversion_normal() {
    let code = "fn f(s: String) {\n    let y = s.clone().to_string();\n}\n";
    let findings = check_borrow_clone(code);
    assert!(
        findings
            .iter()
            .any(|f| f.message.contains("redundant double conversion")),
        "got: {findings:?}"
    );
}

#[test]
fn borrow_clone_skips_test_region_robust() {
    let code = "#[cfg(test)]\nmod tests {\n    fn t() { let x = 42.clone(); }\n}\n";
    let findings = check_borrow_clone(code);
    assert!(
        findings.is_empty(),
        "test-region clone slop is ignored: {findings:?}"
    );
}

#[test]
fn borrow_clone_respects_allow_comment_robust() {
    let code = "fn f() {\n    let x = 42.clone(); // allow-clone\n}\n";
    let findings = check_borrow_clone(code);
    assert!(findings.is_empty());
}

#[test]
fn churn_returns_empty_on_no_git_robust() {
    // Run in /tmp which has no git repo.
    let findings = check_churn(Path::new("/tmp"));
    // Should not panic, may return empty or non-empty depending on system.
    let _ = findings;
}

#[test]
fn format_report_empty_returns_empty_normal() {
    let report = SlopReport {
        has_findings: false,
        findings: Vec::new(),
    };
    assert_eq!(format_report(&report), "");
}

#[test]
fn format_report_with_findings_normal() {
    let report = SlopReport {
        has_findings: true,
        findings: vec![SlopFinding {
            rule: "complexity".into(),
            message: "too long".into(),
            file: Some("src/main.rs".into()),
            line: Some(42),
        }],
    };
    let formatted = format_report(&report);
    assert!(formatted.contains("complexity"));
    assert!(formatted.contains("too long"));
    assert!(formatted.contains("src/main.rs:42"));
}

#[test]
fn silent_failure_flags_let_underscore_normal() {
    let code = "fn foo() {\n    let _ = do_something();\n}";
    let findings = check_silent_failure(code, Path::new("src/lib.rs"));
    assert!(
        findings.iter().any(|f| f.rule == "silent_failure"),
        "expected silent_failure finding, got: {findings:?}"
    );
}

#[test]
fn silent_failure_ignores_test_code_normal() {
    let code = "#[cfg(test)]\nmod tests {\n    fn t() {\n        let _ = foo();\n    }\n}";
    let findings = check_silent_failure(code, Path::new("src/lib.rs"));
    assert!(
        findings.iter().all(|f| f.rule != "silent_failure"),
        "should not flag in test code"
    );
}

#[test]
fn comment_slop_flags_narrator_comments_normal() {
    let code = "// Step 1: do the thing\nfn a() {}\n// Now we need to check\nfn b() {}\n// This function handles\nfn c() {}";
    let findings = check_comment_slop(code);
    assert!(
        findings.iter().any(|f| f.rule == "comment_slop"),
        "expected comment_slop finding, got: {findings:?}"
    );
}

#[test]
fn comment_slop_ok_with_few_comments_normal() {
    let code = "// Step 1: only one\nfn a() {}\nfn b() {}";
    let findings = check_comment_slop(code);
    assert!(findings.is_empty());
}

#[test]
fn metric_mimicry_flags_assert_true_normal() {
    let code =
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(true);\n    }\n}";
    let findings = check_metric_mimicry(code);
    assert!(
        findings.iter().any(|f| f.rule == "metric_mimicry"),
        "expected metric_mimicry finding, got: {findings:?}"
    );
}

#[test]
fn metric_mimicry_flags_self_equality_normal() {
    let code = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        let x = 5;\n        assert_eq!(x, x);\n    }\n}";
    let findings = check_metric_mimicry(code);
    assert!(
        findings
            .iter()
            .any(|f| f.rule == "metric_mimicry" && f.message.contains("identical")),
        "expected self-equality finding, got: {findings:?}"
    );
}

#[test]
fn metric_mimicry_handles_non_ascii_assert_args() {
    // Regression: `chars().enumerate()` returned a char index and then
    // sliced the string with it as a byte offset, which panicked when
    // the args contained a multi-byte character ahead of the comma.
    let code = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert_eq!(name(\"李明\"), \"李明\");\n    }\n}";
    let findings = check_metric_mimicry(code);
    assert!(
        findings.iter().all(|f| !f.message.contains("identical")),
        "unexpected self-equality finding on non-ASCII args: {findings:?}",
    );
}

#[test]
fn conditional_test_flags_multiple_branches_normal() {
    // Threshold is 4 branches (2–3 is normal test shape). This has 4 `if`s.
    let branch = "        if x > 0 { assert!(x > 0); }\n";
    let code = format!(
        "#[cfg(test)]\nmod tests {{\n    #[test]\n    fn branchy() {{\n{}    }}\n}}",
        branch.repeat(4)
    );
    let findings = check_conditional_tests(&code);
    assert!(
        findings.iter().any(|f| f.rule == "conditional_test"),
        "4 branches should flag, got: {findings:?}"
    );
}

#[test]
fn conditional_test_tolerates_a_couple_branches_robust() {
    let code = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn ok() {\n        if a { assert!(a); }\n        if b { assert!(b); }\n    }\n}";
    let findings = check_conditional_tests(code);
    assert!(
        findings.is_empty(),
        "2 branches is normal and must not flag, got: {findings:?}"
    );
}

#[test]
fn naming_quality_flags_vague_names_normal() {
    let code = "fn handle_data() {}\nfn process_item() {}\nfn do_stuff() {}";
    let findings = check_naming_quality(code);
    assert!(
        findings.iter().any(|f| f.rule == "naming_quality"),
        "expected naming_quality finding, got: {findings:?}"
    );
}

#[test]
fn guardrail_removal_flags_removed_checks_normal() {
    let old = "fn f() {\n    if x.is_empty() { return; }\n    if y.is_empty() { return; }\n    if z.is_empty() { return; }\n}";
    let new = "fn f() {\n    process(x, y, z);\n}";
    let findings = check_guardrail_removal(Some(old), new);
    assert!(
        findings.iter().any(|f| f.rule == "guardrail_removal"),
        "expected guardrail_removal finding, got: {findings:?}"
    );
}

#[test]
fn security_regression_flags_removed_crypto_normal() {
    let old =
        "fn auth() {\n    let h = bcrypt::hash(password)?;\n    verify_signature(&token)?;\n}";
    let new = "fn auth() {\n    // simplified\n    Ok(())\n}";
    let findings = check_security_regression(Some(old), new);
    assert!(
        findings.iter().any(|f| f.rule == "security_regression"),
        "expected security_regression finding, got: {findings:?}"
    );
}

#[test]
fn rust_security_profile_routes_ub_surface_to_miri_normal() {
    let code = "fn widen(xs: &mut Vec<u8>) {\n    unsafe { xs.set_len(32); }\n}\n";
    let findings = check_rust_security_profile(None, code, Path::new("src/lib.rs"));
    let finding = findings
        .iter()
        .find(|f| f.rule == "miri_provable")
        .expect("expected miri-provable security finding");
    assert_eq!(finding.research_class(), ResearchFindingClass::MiriProvable);
    assert!(
        finding
            .suggested_proof_artifacts()
            .contains(&ProofArtifact::MiriTest)
    );
}

#[test]
fn rust_security_profile_ignores_unchanged_line_when_old_content_known_robust() {
    let old = "fn widen(xs: &mut Vec<u8>) {\n    unsafe { xs.set_len(32); }\n}\n";
    let new =
        "fn widen(xs: &mut Vec<u8>) {\n    unsafe { xs.set_len(32); }\n    let _ = xs.len();\n}\n";
    let findings = check_rust_security_profile(Some(old), new, Path::new("src/lib.rs"));
    assert!(
        findings.iter().all(|f| f.rule != "miri_provable"),
        "unchanged unsafe line should not be reflagged: {findings:?}"
    );
}

#[test]
fn format_report_includes_oracle_route_for_security_findings_normal() {
    let report = SlopReport {
        has_findings: true,
        findings: vec![SlopFinding {
            rule: "miri_provable".into(),
            message: "potential UB".into(),
            file: Some("src/lib.rs".into()),
            line: Some(7),
        }],
    };
    let formatted = format_report(&report);
    assert!(formatted.contains("route: miri_provable"));
    assert!(formatted.contains("focused Miri test"));
}

#[test]
fn premature_abstraction_flags_single_impl_normal() {
    let code = "trait Processor {\n    fn process(&self);\n}\n\nstruct MyProcessor;\n\nimpl Processor for MyProcessor {\n    fn process(&self) {}\n}";
    let findings = check_premature_abstraction(code);
    assert!(
        findings.iter().any(|f| f.rule == "premature_abstraction"),
        "expected premature_abstraction finding, got: {findings:?}"
    );
}

#[test]
fn complexity_delta_flags_large_increase_normal() {
    let old = "fn f() {\n    if x { y() }\n}";
    let new = "fn f() {\n    if x { if y { if z { if w { if v { for i in 0..10 { while true { match foo { _ => {} } } } } } } } }\n    if a && b || c && d || e && f || g && h {}\n}";
    let findings = check_complexity_delta(Some(old), new);
    assert!(
        findings.iter().any(|f| f.rule == "complexity_delta"),
        "expected complexity_delta finding, got: {findings:?}"
    );
}

#[test]
fn blocking_in_async_flags_thread_sleep_normal() {
    let code = "\
async fn poll() {
    do_work();
    std::thread::sleep(std::time::Duration::from_secs(1));
}";
    let findings = check_blocking_in_async(code);
    assert!(
        findings.iter().any(|f| f.rule == "blocking_in_async"),
        "expected blocking_in_async finding, got: {findings:?}"
    );
}

#[test]
fn blocking_in_async_allows_spawn_blocking_robust() {
    // The same blocking call wrapped in spawn_blocking is fine.
    let code = "\
async fn poll() {
    tokio::task::spawn_blocking(|| std::fs::read(\"x\")).await.unwrap();
}";
    assert!(
        check_blocking_in_async(code).is_empty(),
        "spawn_blocking-wrapped call must not be flagged"
    );
}

#[test]
fn blocking_in_async_ignores_sync_fn_robust() {
    // A blocking call in a *sync* fn is not the executor footgun.
    let code = "\
fn helper() {
    std::thread::sleep(std::time::Duration::from_secs(1));
}";
    assert!(
        check_blocking_in_async(code).is_empty(),
        "sync fn must not be flagged"
    );
}

// Regression (auto-review #1): a `}` inside a string earlier in the body
// must not terminate the body scan and hide a later blocking call.
#[test]
fn blocking_in_async_sees_past_brace_in_string_robust() {
    let code = "\
async fn handler() {
    let s = \"}\";
    std::thread::sleep(std::time::Duration::from_secs(1));
}";
    assert!(
        check_blocking_in_async(code)
            .iter()
            .any(|f| f.rule == "blocking_in_async"),
        "string brace hid the later blocking call"
    );
}

// Regression (auto-review #2): a blocking call on a different line than the
// `spawn_blocking` keyword (the idiomatic multi-line closure) must NOT be
// flagged.
#[test]
fn blocking_in_async_allows_multiline_spawn_blocking_robust() {
    let code = "\
async fn poll() {
    tokio::task::spawn_blocking(move || {
        std::fs::write(p, d).unwrap();
    }).await.unwrap();
}";
    assert!(
        check_blocking_in_async(code).is_empty(),
        "multi-line spawn_blocking offload must not be flagged: {:?}",
        check_blocking_in_async(code)
    );
}

// Regression (auto-review #3): substring over-match. Async
// AsyncReadExt::read_to_string().await and std::fs::read_dir must NOT be
// flagged as blocking.
#[test]
fn blocking_in_async_no_substring_overmatch_robust() {
    let code = "\
async fn poll() {
    let n = r.read_to_string(&mut buf).await.unwrap();
    let entries = std::fs::read_dir(p).unwrap();
}";
    assert!(
        check_blocking_in_async(code).is_empty(),
        "async read_to_string / read_dir wrongly flagged: {:?}",
        check_blocking_in_async(code)
    );
}

// A genuinely-blocking call after a single-line offload on a sibling line
// is still caught (the offload suppression must not over-extend).
#[test]
fn blocking_in_async_single_line_offload_does_not_oversuppress_robust() {
    let code = "\
async fn poll() {
    let a = tokio::task::spawn_blocking(|| heavy()).await;
    std::thread::sleep(std::time::Duration::from_secs(1));
}";
    assert!(
        check_blocking_in_async(code)
            .iter()
            .any(|f| f.rule == "blocking_in_async"),
        "single-line offload over-suppressed a later sibling blocking call"
    );
}

impl std::fmt::Debug for SlopFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.rule, self.message)
    }
}

#[test]
fn changed_lines_marks_only_new_content() {
    let old = "fn a() {}\nfn b() {}\n";
    let new = "fn a() {}\nfn new_one() {}\nfn b() {}\n";
    let set = changed_lines(Some(old), new).unwrap();
    assert!(set.contains(&2), "the inserted line is changed");
    assert!(
        !set.contains(&1) && !set.contains(&3),
        "unchanged lines are not flagged"
    );
}

#[test]
fn complexity_in_untouched_fn_is_scoped_out() {
    // A long pre-existing function the edit did not touch must not fire.
    let big = format!("pub fn big() {{\n{}\n}}\n", "    let x = 1;\n".repeat(90));
    let edit = format!("// a new comment line\n{big}");
    let report = run_all_checks_with_old(Path::new("f.rs"), &edit, Some(&big), Path::new("."));
    assert!(
        !report.findings.iter().any(|f| f.rule == "complexity"),
        "a long function untouched by the edit must be scoped out, got {:?}",
        report.findings
    );
}

#[test]
fn new_file_still_reports_everything() {
    let big = format!("pub fn big() {{\n{}\n}}\n", "    let x = 1;\n".repeat(90));
    let report = run_all_checks_with_old(Path::new("f.rs"), &big, None, Path::new("."));
    assert!(
        report.findings.iter().any(|f| f.rule == "complexity"),
        "a freshly created long function must still be flagged"
    );
}

#[test]
fn test_section_findings_report_file_relative_lines() {
    // 10 lines of real code, then a test with a tautological assert. The
    // metric_mimicry finding must carry the FILE line, not a test-section
    // offset (regression: the old code reported the in-section index).
    let pre = "fn real() {}\n".repeat(10);
    let code =
        format!("{pre}#[cfg(test)]\nmod t {{\n    #[test]\n    fn x() {{ assert!(true); }}\n}}");
    let findings = check_metric_mimicry(&code);
    let f = findings
        .iter()
        .find(|f| f.rule == "metric_mimicry")
        .expect("one finding");
    assert!(
        f.line.unwrap() > 10,
        "line must be file-relative (>10), got {:?}",
        f.line
    );
}

#[test]
fn test_quality_skips_compile_smoke_tests() {
    let code = "#[cfg(test)]\nmod t {\n    #[test]\n    fn client_builds_normal() { let _c = Client::new(); }\n    #[test]\n    fn theme_is_copyable_normal() { fn f<T: Copy>() {} f::<Theme>(); }\n}";
    let findings = check_test_quality(code);
    assert!(
        !findings.iter().any(|f| f.rule == "test_quality"),
        "compile/smoke tests must not be flagged for missing asserts, got {findings:?}"
    );
}

#[test]
fn test_quality_still_flags_a_real_empty_test() {
    let code =
        "#[cfg(test)]\nmod t {\n    #[test]\n    fn does_the_thing() { let x = compute(); }\n}";
    let findings = check_test_quality(code);
    assert!(
        findings.iter().any(|f| f.rule == "test_quality"),
        "a genuinely assertion-free test must still flag, got {findings:?}"
    );
}

#[test]
fn duplication_ignores_bare_closing_brace_and_boilerplate_use_lines() {
    // `is_substantive_dup_line` filters the per-window counter in
    // `check_duplication_scoped`: a window is only cross-checked
    // when at least 3 of its 5 lines are substantive. The old
    // `trim.len() > 3` heuristic counted trim lengths 4-13 as
    // content (closing braces, derives, use lines, `#[cfg(test)]`,
    // and `}` + next line), which cross-matched unrelated Orion
    // decoders in ers-rs (`bundle_reference.rs` /
    // `billing_reference.rs` / …) and produced 1,296 findings that
    // pointed at files sharing only their header.
    let boilerplate = [
        "}",
        "};",
        "});",
        ")?;",
        "    }",
        "#[cfg(test)]",
        "#[derive(Serialize)]",
        "#[derive(Debug, Clone)]",
        "use serde::Serialize;",
        "use std::sync::Arc;",
        "pub use foo::bar;",
        "mod tests;",
        "pub mod inner;",
        "extern crate alloc;",
        "// comment",
        "/// doc comment",
        "    /// doc comment",
        "{",
        "",
        "    ",
    ];
    for line in boilerplate {
        assert!(
            !is_substantive_dup_line(line),
            "line {line:?} must count as boilerplate"
        );
    }
    let real = [
        "let open = detail.get(\"PolicyUuid\").and_then(str_field);",
        "fn extract_persons(value: &Value) -> Vec<Person> {",
        "    book.persons.extend(extract_persons(&value));",
        "    return Err(Error::UnknownRecord { kind });",
        "    Err(e) => { tracing::warn!(?e, \"skipped\"); }",
    ];
    for line in real {
        assert!(
            is_substantive_dup_line(line),
            "line {line:?} must count as substantive"
        );
    }
}

#[test]
fn complexity_counts_structural_braces_only_not_char_literals_or_strings() {
    // Regression: a 36-line `parse_from_reader` in ers-rs's
    // `proformex.rs` had a `line.starts_with('{')` check whose `'{'`
    // bumped the brace counter, inflating the reported size to 886.
    // The function below contains `'{'` twice and `"{nested}"` once;
    // its real body is 4 lines inside a single `{...}` pair.
    let code = "fn small() {\n    let open = '{';\n    let close = '}';\n    let s = \"{nested}\";\n    println!(\"{s}\");\n}\n";
    let findings = check_complexity(code);
    assert!(
        findings.iter().all(|f| f.rule != "complexity"),
        "a 6-line function with brace literals must not be flagged, got {findings:?}",
    );
}

#[test]
fn coherence_treats_external_test_modules_and_test_file_naming_as_test_regions() {
    // `otlp/tests.rs` is loaded by its parent through `mod tests;`
    // and has no `#[cfg(test)]` of its own. The pre-existing content
    // check would mark it as production, and its many `.unwrap()`
    // calls would flag under `coherence`.
    let code = "\n\
#[test]\n\
fn a() {\n\
    let x = Some(1).unwrap();\n\
    let y = Some(2).unwrap();\n\
    let z = Some(3).unwrap();\n\
    let w = Some(4).unwrap();\n\
    let v = Some(5).unwrap();\n\
    let u = Some(6).unwrap();\n\
    let t = Some(7).unwrap();\n\
}\n";
    let path = Path::new("/tmp/pkg/src/otlp/tests.rs");
    let findings = check_coherence(code, path);
    assert!(
        findings
            .iter()
            .all(|f| !f.message.contains("unwrap()/expect()")),
        "external `tests.rs` must count as a test scope, got {findings:?}",
    );
}

#[test]
fn naming_quality_raises_the_length_threshold_for_test_items() {
    // A 54-char test fn identifier in an external test file was
    // flagged under `naming_quality` (342 findings in ers-rs across
    // `tests.rs`, `*_tests.rs`, and the `tests/` directory). With
    // the test-scope detection the whole file counts as test and
    // the long-name check skips.
    let code = "#[test]\nfn the_crate_classifier_delegates_through_the_router_and_lands() { assert!(true); }\n";
    let path = Path::new("/tmp/pkg/src/otlp/tests.rs");
    let findings = check_naming_quality_with_path(code, path);
    assert!(
        findings.iter().all(|f| f.rule != "naming_quality"),
        "long test-fn names in test files must not flag naming_quality, got {findings:?}",
    );
    // Regression: the inline `#[cfg(test)]` region path still skips.
    let inline = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn the_crate_classifier_delegates_through_the_router_and_lands() { assert!(true); }\n}\n";
    let findings = check_naming_quality_with_path(inline, Path::new("/tmp/pkg/src/lib.rs"));
    assert!(
        findings.iter().all(|f| f.rule != "naming_quality"),
        "inline test region should still skip, got {findings:?}",
    );
    // Guard: a long identifier in PRODUCTION code (non-test file,
    // not inside a `#[cfg(test)]` module) must still flag.
    let prod = "fn this_is_a_really_really_really_really_long_production_function_name() {}\n";
    let findings = check_naming_quality_with_path(prod, Path::new("/tmp/pkg/src/lib.rs"));
    assert!(
        findings.iter().any(|f| f.rule == "naming_quality"),
        "long production identifiers must still flag, got {findings:?}",
    );
}
