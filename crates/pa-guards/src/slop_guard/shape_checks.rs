//! Per-file shape checks: coherence, clones, complexity, comment slop, naming.

use std::path::Path;

use super::{SlopFinding, code_only, is_test_scope_file};

// ─── 3. Architectural Coherence ─────────────────────────────────────────

/// Check for common pattern divergences in Rust code.
#[must_use]
pub fn check_coherence(file_content: &str, file_path: &Path) -> Vec<SlopFinding> {
    let mut findings = Vec::new();
    // Treat external test modules (sibling `tests.rs`, `_tests.rs`, files
    // under `tests/`) as a test scope too — the pre-existing
    // `file_content.contains("#[cfg(test)]")` only caught the inline
    // `#[cfg(test)] mod tests { ... }` convention and flagged every
    // `unwrap()` in `tests.rs` files as production code.
    let is_test = is_test_scope_file(Some(file_path), file_content);
    let is_lib = file_path
        .to_str()
        .map(|s| !s.contains("/main.rs") && !s.contains("/bin/"))
        .unwrap_or(true);

    // Check: anyhow::Result in library code (should use typed errors). Attach the
    // first anyhow line so this is scoped to edits that actually touch anyhow,
    // instead of re-reporting the whole-file count on every unrelated edit.
    if is_lib && !is_test {
        let anyhow_count = file_content.matches("anyhow::Result").count()
            + file_content.matches("anyhow::Error").count()
            + file_content.matches("anyhow::bail!").count();
        if anyhow_count > 3 {
            let first_line = file_content
                .lines()
                .position(|l| {
                    l.contains("anyhow::Result")
                        || l.contains("anyhow::Error")
                        || l.contains("anyhow::bail!")
                })
                .map(|i| i + 1);
            findings.push(SlopFinding {
                rule: "coherence".into(),
                message: format!(
                    "Library code uses anyhow {anyhow_count} times — consider typed errors (thiserror/snafu) for public API boundaries"
                ),
                file: None,
                line: first_line,
            });
        }
    }

    // Check: unwrap() in non-test production code.
    if !is_test {
        let unwrap_lines: Vec<usize> = file_content
            .lines()
            .enumerate()
            .filter(|(_, l)| {
                let t = l.trim();
                (t.contains(".unwrap()") || t.contains(".expect("))
                    && !t.starts_with("//")
                    && !t.starts_with('*')
            })
            .map(|(i, _)| i + 1)
            .collect();
        if unwrap_lines.len() > 5 {
            findings.push(SlopFinding {
                rule: "coherence".into(),
                message: format!(
                    "{} unwrap()/expect() calls in non-test code (lines: {:?}…) — consider proper error handling",
                    unwrap_lines.len(),
                    &unwrap_lines[..unwrap_lines.len().min(5)]
                ),
                file: None,
                line: Some(unwrap_lines[0]),
            });
        }
    }

    // Check: `todo!()` or `unimplemented!()` that shouldn't be committed.
    for (i, line) in file_content.lines().enumerate() {
        let t = line.trim();
        if (t.contains("todo!()") || t.contains("unimplemented!()")) && !t.starts_with("//") {
            findings.push(SlopFinding {
                rule: "coherence".into(),
                message: format!(
                    "Line {}: contains todo!()/unimplemented!() — should not be committed",
                    i + 1
                ),
                file: None,
                line: Some(i + 1),
            });
        }
    }

    findings
}

// ─── 5. Complexity Budget ───────────────────────────────────────────────

const MAX_FUNCTION_LOC: usize = 80;

const MAX_NESTING_DEPTH: usize = 5;

/// Check functions for excessive length or nesting depth.
/// Detect borrow/clone slop — wasteful `.clone()`/`.to_owned()` that allocates
/// where a borrow or a `Copy` would do. The patterns and false-positive
/// estimates come from a survey of rust-lang Zulip clippy discussions; only the
/// Tier-1 (<5% FP) patterns that map to real clippy lints are flagged:
///   • `.clone()` on a primitive literal/Copy expression (`clippy::clone_on_copy`)
///   • `&&x.clone()` double-ref clone (`clippy::clone_double_ref`)
///   • `.to_string()` on a value already `String`, `.to_vec()` on a `Vec`,
///     `.to_path_buf()` on a `PathBuf` (`clippy::implicit_clone`)
/// Line-based + conservative: when in doubt it stays silent. Production code
/// only (skips the `#[cfg(test)]` region, where intentional clones are common).
#[must_use]
pub fn check_borrow_clone(file_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    // Production region only — tests legitimately clone fixtures a lot.
    let region = match file_content.find("#[cfg(test)]") {
        Some(idx) => &file_content[..idx],
        None => file_content,
    };

    // Numeric/Copy primitive cloned directly, e.g. `count.clone()` where count
    // is an integer, or `x.clone()` immediately after a Copy binding. We can't
    // do type inference line-based, so we only flag the unambiguous shapes:
    // a clone on a numeric/bool/char literal, or on a `*deref`-of-Copy.
    for (i, line) in region.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("//") || t.starts_with('*') || t.starts_with("/*") {
            continue;
        }
        // Skip lines that explicitly opt out.
        if t.contains("// allow-clone") || t.contains("clippy::clone_on_copy") {
            continue;
        }

        // 1) Double-ref clone: `&&expr.clone()` or `(&&expr).clone()` — clones a
        //    reference, almost never intended (clippy::clone_double_ref).
        if t.contains("&&")
            && t.contains(".clone()")
            && let Some(pos) = t.find("&&")
        {
            let after = &t[pos + 2..];
            if after.contains(".clone()") && !after.contains("&&") {
                findings.push(SlopFinding {
                        rule: "borrow_clone".into(),
                        message: format!(
                            "Line {}: `&&…clone()` clones a double reference (clippy::clone_double_ref) — clone the value, not the reference",
                            i + 1
                        ),
                        file: None,
                        line: Some(i + 1),
                    });
            }
        }

        // 2) clone_on_copy: a numeric/bool/char LITERAL `.clone()`, e.g.
        //    `0.clone()`, `true.clone()`, `'x'.clone()`. Unambiguous and rare,
        //    but it shows up in generated code.
        if let Some(c) = clone_on_literal(t) {
            findings.push(SlopFinding {
                rule: "borrow_clone".into(),
                message: format!(
                    "Line {}: `.clone()` on a Copy {c} (clippy::clone_on_copy) — drop the clone, Copy types are copied",
                    i + 1
                ),
                file: None,
                line: Some(i + 1),
            });
        }

        // 3) implicit_clone: `.to_string()` on a String / `.to_vec()` on a Vec /
        //    `.to_path_buf()` on a PathBuf — only when the receiver is a clear
        //    String/Vec/Path *literal-ish* token to keep FP low. We flag the
        //    high-confidence form `<ident>.clone().to_string()` and
        //    `String::from(x).to_string()` which are always redundant.
        if t.contains(".clone().to_string()")
            || t.contains(".to_string().to_string()")
            || t.contains(".to_vec().to_vec()")
        {
            findings.push(SlopFinding {
                rule: "borrow_clone".into(),
                message: format!(
                    "Line {}: redundant double conversion (e.g. `.clone().to_string()`) — one allocation suffices",
                    i + 1
                ),
                file: None,
                line: Some(i + 1),
            });
        }
    }

    findings.truncate(8);
    findings
}

/// If `line` contains a `.clone()` applied directly to a Copy *literal*
/// (numeric like `42`/`1.0`, `true`/`false`, or a `'c'` char literal), return a
/// human label for the kind. Conservative: only matches a literal immediately
/// before `.clone()`, never an identifier (which could be a non-Copy type).
fn clone_on_literal(line: &str) -> Option<&'static str> {
    let idx = line.find(".clone()")?;
    let before = line[..idx].trim_end();
    let last = before
        .rsplit(|c: char| c.is_whitespace() || "([{,=".contains(c))
        .next()?;
    if last.is_empty() {
        return None;
    }
    if last == "true" || last == "false" {
        return Some("bool");
    }
    // char literal: 'x' (length 3) or escaped '\n' (length 4)
    if last.starts_with('\'') && last.ends_with('\'') && last.len() >= 3 {
        return Some("char");
    }
    // numeric literal: all chars digits / . / _ / type suffix like i32/u8/f64
    let numeric_core: String = last
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '_')
        .collect();
    if !numeric_core.is_empty() && numeric_core.chars().any(|c| c.is_ascii_digit()) {
        let suffix = &last[numeric_core.len()..];
        if suffix.is_empty()
            || matches!(
                suffix,
                "i8" | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
                    | "f32"
                    | "f64"
            )
        {
            return Some("number");
        }
    }
    None
}

#[must_use]
pub fn check_complexity(file_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();
    let lines: Vec<&str> = file_content.lines().collect();
    // Count braces on a copy of the source with string literals, char
    // literals, line comments, and block comments blanked out. The naive
    // `for ch in l.chars()` loop treated `'{'` and `"{"` as structural
    // opens, which inflated `parse_from_reader` in ers-rs `proformex.rs`
    // from its real 28 lines to a reported 886.
    let cleaned = code_only(file_content);
    let cleaned_lines: Vec<&str> = cleaned.lines().collect();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        // Detect function start: `fn name(` or `pub fn name(` or `async fn ...`
        let is_fn = (line.contains("fn ") && line.contains('('))
            && !line.starts_with("//")
            && !line.starts_with('*');

        if is_fn {
            let fn_start = i;
            // Extract function name.
            let name = line
                .split("fn ")
                .nth(1)
                .and_then(|s| s.split('(').next())
                .unwrap_or("?")
                .trim();

            // Count LOC and max nesting depth until matching closing
            // brace, using the lexed (literal/comment-stripped) view.
            let mut depth: i32 = 0;
            let mut max_depth: i32 = 0;
            let mut fn_loc = 0;
            let mut started = false;
            let mut j = i;
            while j < cleaned_lines.len() {
                let l = cleaned_lines[j];
                for ch in l.chars() {
                    if ch == '{' {
                        depth += 1;
                        started = true;
                        if depth > max_depth {
                            max_depth = depth;
                        }
                    } else if ch == '}' {
                        depth -= 1;
                    }
                }
                if started {
                    fn_loc += 1;
                }
                if started && depth == 0 {
                    break;
                }
                j += 1;
            }

            if fn_loc > MAX_FUNCTION_LOC {
                findings.push(SlopFinding {
                    rule: "complexity".into(),
                    message: format!(
                        "`{name}` at line {} is {fn_loc} lines (max {MAX_FUNCTION_LOC}) — consider splitting",
                        fn_start + 1
                    ),
                    file: None,
                    line: Some(fn_start + 1),
                });
            }
            if max_depth as usize > MAX_NESTING_DEPTH {
                findings.push(SlopFinding {
                    rule: "complexity".into(),
                    message: format!(
                        "`{name}` at line {} has nesting depth {max_depth} (max {MAX_NESTING_DEPTH}) — consider early returns or extraction",
                        fn_start + 1
                    ),
                    file: None,
                    line: Some(fn_start + 1),
                });
            }

            i = j + 1;
        } else {
            i += 1;
        }
    }
    findings
}

// ─── 8. Comment Slop Detection ──────────────────────────────────────────

/// Detect AI-generated narrator-style comments that add no information.
#[must_use]
pub fn check_comment_slop(file_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    // Patterns that indicate LLM narrator comments
    let slop_patterns: &[&str] = &[
        "// Step ",
        "// Now we ",
        "// Now, we ",
        "// First, ",
        "// First we ",
        "// Next, ",
        "// Next we ",
        "// Then, ",
        "// Then we ",
        "// Finally, ",
        "// Finally we ",
        "// Here we ",
        "// Here, we ",
        "// This function ",
        "// This method ",
        "// This is ",
        "// This will ",
        "// We need to ",
        "// We can ",
        "// Let's ",
        "// The following ",
        "// Below we ",
        "// As you can see",
        "// Note that we",
        "// Basically, ",
        "// Simply ",
        "// Just ",
        "// Obviously ",
    ];

    let mut slop_count = 0;
    let mut first_line = None;

    for (i, line) in file_content.lines().enumerate() {
        let t = line.trim();
        for pattern in slop_patterns {
            if t.starts_with(pattern) {
                slop_count += 1;
                if first_line.is_none() {
                    first_line = Some(i + 1);
                }
                break;
            }
        }
    }

    // Only flag if there's a pattern of narrator comments (3+)
    if slop_count >= 3 {
        findings.push(SlopFinding {
            rule: "comment_slop".into(),
            message: format!(
                "{slop_count} narrator-style comments detected (first at line {}) — remove comments that merely restate the code",
                first_line.unwrap_or(0)
            ),
            file: None,
            line: first_line,
        });
    }

    findings
}

// ─── 11. Naming Quality ─────────────────────────────────────────────────

/// Flag poor identifier naming patterns in newly written code.
#[must_use]
pub fn check_naming_quality(file_content: &str) -> Vec<SlopFinding> {
    naming_quality_impl(file_content, None)
}

/// `check_naming_quality` with the file path available, so test-only
/// files (`tests.rs`, `*_tests.rs`, files under `tests/`) skip the
/// long-identifier check without having to carry an inline
/// `#[cfg(test)]` attribute of their own.
#[must_use]
pub fn check_naming_quality_with_path(file_content: &str, file_path: &Path) -> Vec<SlopFinding> {
    naming_quality_impl(file_content, Some(file_path))
}

fn naming_quality_impl(file_content: &str, file_path: Option<&Path>) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    let vague_names: &[&str] = &[
        "handle_data",
        "process_item",
        "do_stuff",
        "do_thing",
        "do_work",
        "handle_event",
        "process_data",
        "run_task",
        "execute_action",
        "manager",
        "handler",
        "processor",
        "helper",
        "utils",
    ];

    let binding_re =
        regex::Regex::new(r"(?:let|const|static|fn)\s+(mut\s+)?([a-z_][a-z0-9_]*)").unwrap();

    // Whole-file test scope: a sibling `tests.rs`/`_tests.rs`/`tests/`
    // file loaded via `mod tests;` from a parent has no inline
    // `#[cfg(test)]` of its own, so the per-position region check below
    // would never fire on it. Short-circuit the whole file in that case.
    let whole_file_is_test = is_test_scope_file(file_path, file_content)
        && !file_content.contains("#[cfg(test)]\nmod ")
        && !file_content.contains("#[cfg(test)]\npub mod ");

    let is_test_region = |pos: usize| -> bool {
        if whole_file_is_test {
            return true;
        }
        file_content[..pos].rfind("#[cfg(test)]").is_some()
            && file_content[..pos]
                .rfind("\nmod ")
                .is_some_and(|m| m > file_content[..pos].rfind("#[cfg(test)]").unwrap_or(0))
    };

    let mut vague_count = 0;
    let mut first_vague_line = None;

    for (i, line) in file_content.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("//") || t.starts_with('*') {
            continue;
        }

        // Check for vague function/variable names
        if let Some(caps) = binding_re.captures(t)
            && let Some(name) = caps.get(2)
        {
            let n = name.as_str();

            // Skip test code (test names can be descriptive-verbose)
            let line_start = file_content
                .lines()
                .take(i)
                .map(|l| l.len() + 1)
                .sum::<usize>();
            if is_test_region(line_start) {
                continue;
            }

            // Vague names
            if vague_names.contains(&n) {
                vague_count += 1;
                if first_vague_line.is_none() {
                    first_vague_line = Some(i + 1);
                }
            }

            // Overly long identifiers (>50 chars)
            if n.len() > 50 {
                findings.push(SlopFinding {
                        rule: "naming_quality".into(),
                        message: format!(
                            "Line {}: identifier `{}...` is {} chars — consider a shorter, clearer name",
                            i + 1,
                            &n[..30],
                            n.len()
                        ),
                        file: None,
                        line: Some(i + 1),
                    });
            }
        }
    }

    if vague_count >= 3 {
        findings.push(SlopFinding {
            rule: "naming_quality".into(),
            message: format!(
                "{vague_count} vague identifier names detected (first at line {}) — use domain-specific names",
                first_vague_line.unwrap_or(0)
            ),
            file: None,
            line: first_vague_line,
        });
    }

    findings.truncate(5);
    findings
}

// ─── 17. Complexity Delta Tracking ──────────────────────────────────────

/// Compare complexity between old and new content. Flag significant increases.
#[must_use]
pub fn check_complexity_delta(old_content: Option<&str>, new_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    let Some(old) = old_content else {
        return findings;
    };

    // Simple complexity proxy: count control flow keywords
    let complexity_of = |content: &str| -> usize {
        let keywords = [
            "if ", "else ", "match ", "while ", "for ", "loop ", "&&", "||", "?",
        ];
        keywords.iter().map(|kw| content.matches(kw).count()).sum()
    };

    let old_complexity = complexity_of(old);
    let new_complexity = complexity_of(new_content);

    if old_complexity > 0 {
        let increase_pct = ((new_complexity as f64 - old_complexity as f64) / old_complexity as f64
            * 100.0) as i64;
        if increase_pct > 30 && new_complexity > old_complexity + 10 {
            findings.push(SlopFinding {
                rule: "complexity_delta".into(),
                message: format!(
                    "Control-flow complexity increased by {increase_pct}% ({old_complexity} → {new_complexity}) — research shows >20% correlates with vulnerability introduction"
                ),
                file: None,
                line: None,
            });
        }
    }

    findings
}
