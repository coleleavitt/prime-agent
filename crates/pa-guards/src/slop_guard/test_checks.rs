//! Test-suite checks: implementation coupling, metric mimicry, conditional assertions.

use super::SlopFinding;

// ─── 6. Test Quality ────────────────────────────────────────────────────

/// Check for implementation-coupled test patterns.
/// Test names whose shape means "passes by compiling / not panicking", which
/// legitimately carry no assertion.
fn is_compile_smoke_test(name: &str) -> bool {
    const MARKERS: &[&str] = &[
        "builds",
        "compiles",
        "is_copyable",
        "is_clone",
        "is_send",
        "is_sync",
        "constructs",
        "default",
        "smoke",
        "roundtrips_without_panic",
        "without_panic",
    ];
    let n = name.to_ascii_lowercase();
    MARKERS.iter().any(|m| n.contains(m))
}

#[must_use]
pub fn check_test_quality(file_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    // Only check test code.
    let Some(idx) = file_content.find("#[cfg(test)]") else {
        return findings;
    };
    let test_section = &file_content[idx..];
    // Line numbers below are file-relative: the test section starts after this
    // many lines, so add it to each in-section index.
    let base = file_content[..idx].lines().count();

    // Mask string/char/comment content for the brace-depth walk below: a `}`
    // inside a string (`r#"...}..."#`) or char literal (`'}'`) in a test body
    // would otherwise decrement depth to 0 early, ending the function scan
    // before its `assert!` line and producing a spurious "no assertions"
    // finding. `assert`/`fn`/`#[test]` are code, so they survive masking and
    // the substring checks still match. Lines map 1:1, so line numbers align.
    let masked_section = crate::rust_lex::mask_source(test_section);

    // Check: assertions on very long string literals (fragile snapshot tests).
    for (i, line) in test_section.lines().enumerate() {
        let t = line.trim();
        if (t.contains("assert_eq!") || t.contains("assert_ne!")) && t.len() > 200 {
            findings.push(SlopFinding {
                rule: "test_quality".into(),
                message: format!(
                    "Test assertion at line ~{} is >200 chars — fragile string snapshot; consider semantic checks",
                    base + i + 1
                ),
                file: None,
                line: Some(base + i + 1),
            });
        }
    }

    // Check: test functions with no assertions. Walk the *masked* section so
    // braces/`assert` tokens inside string or char literals don't perturb the
    // depth counter (masking maps every char 1:1, so line numbers still align).
    let fn_re = regex::Regex::new(r"fn\s+(\w+)\s*\(").unwrap();
    let mut in_test_fn = false;
    let mut fn_name = String::new();
    let mut fn_start = 0;
    let mut has_assert = false;
    let mut depth: i32 = 0;

    for (i, line) in masked_section.lines().enumerate() {
        if line.contains("#[test]") || line.contains("#[tokio::test]") {
            in_test_fn = true;
            has_assert = false;
            depth = 0;
            continue;
        }
        if in_test_fn
            && depth == 0
            && let Some(m) = fn_re.captures(line)
        {
            fn_name = m.get(1).map(|m| m.as_str().to_owned()).unwrap_or_default();
            fn_start = base + i + 1;
        }
        if in_test_fn {
            for ch in line.chars() {
                if ch == '{' {
                    depth += 1;
                }
                if ch == '}' {
                    depth -= 1;
                }
            }
            if line.contains("assert") || line.contains("panic!") || line.contains("should_panic") {
                has_assert = true;
            }
            if depth == 0 && !fn_name.is_empty() {
                // A compile/smoke test legitimately has no assertion: it passes
                // by building or not panicking (`*_builds`, `*_is_copyable`,
                // `*_compiles`, `*_constructs`, `*_default`). Flagging those is a
                // false positive, so skip them.
                if !has_assert && fn_start > 0 && !is_compile_smoke_test(&fn_name) {
                    findings.push(SlopFinding {
                        rule: "test_quality".into(),
                        message: format!(
                            "Test `{fn_name}` at line ~{fn_start} has no assertions — tests should verify behavior"
                        ),
                        file: None,
                        line: Some(fn_start),
                    });
                }
                in_test_fn = false;
                fn_name.clear();
            }
        }
    }

    findings
}

// ─── 9. Metric Mimicry Detection ────────────────────────────────────────

/// Detect trivial/meaningless assertions that technically pass but verify nothing.
#[must_use]
pub fn check_metric_mimicry(file_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    // Only check test code
    let Some(idx) = file_content.find("#[cfg(test)]") else {
        return findings;
    };
    let test_section = &file_content[idx..];
    // Line numbers below are file-relative: the test section starts after this
    // many lines, so add it to each in-section index.
    let base = file_content[..idx].lines().count();

    for (i, line) in test_section.lines().enumerate() {
        let t = line.trim();

        // assert!(true)
        if t.contains("assert!(true)") {
            findings.push(SlopFinding {
                rule: "metric_mimicry".into(),
                message: format!(
                    "Line ~{}: `assert!(true)` always passes — test verifies nothing",
                    base + i + 1
                ),
                file: None,
                line: Some(base + i + 1),
            });
        }

        // assert_eq!(x, x) — same expression on both sides
        if t.contains("assert_eq!") {
            // Extract the two args (simple heuristic: split on first comma)
            if let Some(start) = t.find("assert_eq!(") {
                let inner = &t[start + "assert_eq!(".len()..];
                if let Some(end) = inner.rfind(')') {
                    let args = &inner[..end];
                    // Find the top-level comma (not inside nested parens)
                    let mut depth = 0;
                    let mut comma_pos = None;
                    for (ci, ch) in args.char_indices() {
                        match ch {
                            '(' | '[' | '{' => depth += 1,
                            ')' | ']' | '}' => depth -= 1,
                            ',' if depth == 0 => {
                                comma_pos = Some(ci);
                                break;
                            }
                            _ => {}
                        }
                    }
                    if let Some(cp) = comma_pos {
                        let left = args[..cp].trim();
                        let right = args[cp + 1..].trim();
                        if left == right && !left.is_empty() {
                            findings.push(SlopFinding {
                                rule: "metric_mimicry".into(),
                                message: format!(
                                    "Line ~{}: `assert_eq!({left}, {right})` compares identical expressions — always passes",
                                    base + i + 1
                                ),
                                file: None,
                                line: Some(base + i + 1),
                            });
                        }
                    }
                }
            }
        }

        // assert!(!false)
        if t.contains("assert!(!false)")
            || t.contains("assert!(1 == 1)")
            || t.contains("assert!(0 == 0)")
        {
            findings.push(SlopFinding {
                rule: "metric_mimicry".into(),
                message: format!(
                    "Line ~{}: tautological assertion — always passes, verifies nothing",
                    base + i + 1
                ),
                file: None,
                line: Some(base + i + 1),
            });
        }
    }

    findings.truncate(5);
    findings
}

// ─── 10. Conditional Test Detection ─────────────────────────────────────

/// Flag control flow (if, match, while) inside test functions.
#[must_use]
pub fn check_conditional_tests(file_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    let Some(idx) = file_content.find("#[cfg(test)]") else {
        return findings;
    };
    let test_section = &file_content[idx..];
    // Line numbers below are file-relative: the test section starts after this
    // many lines, so add it to each in-section index.
    let base = file_content[..idx].lines().count();

    let control_flow_keywords = ["if ", "match ", "while ", "for "];
    let mut in_test_fn = false;
    let mut fn_name = String::new();
    let mut fn_start = 0;
    let mut depth: i32 = 0;
    let mut has_conditional = false;
    let mut conditional_count = 0;

    let fn_re = regex::Regex::new(r"fn\s+(\w+)\s*\(").unwrap();

    for (i, line) in test_section.lines().enumerate() {
        if line.contains("#[test]") || line.contains("#[tokio::test]") {
            in_test_fn = true;
            has_conditional = false;
            conditional_count = 0;
            depth = 0;
            continue;
        }
        if in_test_fn
            && depth == 0
            && let Some(m) = fn_re.captures(line)
        {
            fn_name = m.get(1).map(|m| m.as_str().to_owned()).unwrap_or_default();
            fn_start = base + i + 1;
        }
        if in_test_fn {
            for ch in line.chars() {
                if ch == '{' {
                    depth += 1;
                }
                if ch == '}' {
                    depth -= 1;
                }
            }

            let t = line.trim();
            // Skip comments
            if !t.starts_with("//") && !t.starts_with('*') {
                for kw in &control_flow_keywords {
                    if t.starts_with(kw) || t.contains(&format!(" {kw}")) {
                        // Exclude `if let` which is idiomatic pattern matching
                        if !(*kw == "if " && t.contains("if let ")) {
                            has_conditional = true;
                            conditional_count += 1;
                        }
                        break;
                    }
                }
            }

            if depth == 0 && !fn_name.is_empty() {
                // Only flag if there are multiple conditionals (1 is often fine)
                if has_conditional && conditional_count >= 4 {
                    findings.push(SlopFinding {
                        rule: "conditional_test".into(),
                        message: format!(
                            "Test `{fn_name}` at line ~{fn_start} has {conditional_count} control-flow branches — consider splitting into separate test cases"
                        ),
                        file: None,
                        line: Some(fn_start),
                    });
                }
                in_test_fn = false;
                fn_name.clear();
            }
        }
    }

    findings.truncate(5);
    findings
}
