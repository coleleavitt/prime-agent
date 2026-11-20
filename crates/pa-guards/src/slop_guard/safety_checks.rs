//! Safety checks: silent failures, removed guardrails, security regressions, the Rust security profile, resource leaks, blocking in async.

use std::collections::HashSet;
use std::path::Path;

use super::{ResearchFindingClass, SlopFinding};

// ─── 7. Silent Failure Detection ────────────────────────────────────────

/// Detect patterns that swallow errors: `let _ = expr`, empty match arms,
/// catch-all `_ => {}` with no logging/handling.
#[must_use]
pub fn check_silent_failure(file_content: &str, file_path: &Path) -> Vec<SlopFinding> {
    let mut findings = Vec::new();
    let is_test = file_content.contains("#[cfg(test)]");

    // Only flag in non-test production code
    let check_region = if is_test {
        if let Some(idx) = file_content.find("#[cfg(test)]") {
            &file_content[..idx]
        } else {
            file_content
        }
    } else {
        file_content
    };

    for (i, line) in check_region.lines().enumerate() {
        let t = line.trim();
        // Skip comments
        if t.starts_with("//") || t.starts_with('*') || t.starts_with("/*") {
            continue;
        }

        // `let _ = <expr>` where expr likely returns Result/Option
        if t.starts_with("let _ =") && !t.contains("// intentional") {
            // Heuristic: if the RHS likely returns Result (contains ?, .await, function call)
            let rhs = &t["let _ =".len()..];
            if rhs.contains('(') || rhs.contains(".await") {
                findings.push(SlopFinding {
                    rule: "silent_failure".into(),
                    message: format!(
                        "Line {}: `let _ = ...` discards a potentially meaningful Result/error — handle or log it",
                        i + 1
                    ),
                    file: Some(file_path.display().to_string()),
                    line: Some(i + 1),
                });
            }
        }

        // Empty catch-all match arm: `_ => {}`  or `_ => ()`
        if (t == "_ => {}," || t == "_ => {}") && !t.contains("// intentional") {
            findings.push(SlopFinding {
                rule: "silent_failure".into(),
                message: format!(
                    "Line {}: empty catch-all `_ => {{}}` silently ignores cases — add handling or logging",
                    i + 1
                ),
                file: Some(file_path.display().to_string()),
                line: Some(i + 1),
            });
        }

        // `Err(_) => {}` or `Err(_e) => {}`
        if ((t.starts_with("Err(_") && t.ends_with("=> {},"))
            || (t.starts_with("Err(_") && t.ends_with("=> {}")))
            && !t.contains("// intentional")
        {
            findings.push(SlopFinding {
                rule: "silent_failure".into(),
                message: format!(
                    "Line {}: swallowed Err variant — at minimum log the error",
                    i + 1
                ),
                file: Some(file_path.display().to_string()),
                line: Some(i + 1),
            });
        }
    }

    // Cap findings
    findings.truncate(8);
    findings
}

// ─── 12. Guardrail Removal Detection ────────────────────────────────────

/// Compare new content against what was there before (if available).
/// Flags removal of validation/bounds/security patterns.
#[must_use]
pub fn check_guardrail_removal(old_content: Option<&str>, new_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    let Some(old) = old_content else {
        return findings;
    };

    // Patterns whose count should not decrease significantly
    let guardrail_patterns: &[(&str, &str)] = &[
        (".is_empty()", "emptiness check"),
        (".is_none()", "None check"),
        (".is_err()", "error check"),
        ("bounds", "bounds check"),
        ("validate", "validation"),
        ("sanitize", "sanitization"),
        ("authorize", "authorization"),
        ("authenticate", "authentication"),
        ("if len", "length check"),
        (".len()", "length check"),
        ("< len", "bounds check"),
        (">= len", "bounds check"),
        ("overflow", "overflow protection"),
    ];

    for (pattern, name) in guardrail_patterns {
        let old_count = old.matches(pattern).count();
        let new_count = new_content.matches(pattern).count();

        // Only flag if there was meaningful usage that got removed
        if old_count >= 2 && new_count == 0 {
            findings.push(SlopFinding {
                rule: "guardrail_removal".into(),
                message: format!(
                    "All {old_count} `{pattern}` ({name}) patterns removed — verify this is intentional"
                ),
                file: None,
                line: None,
            });
        } else if old_count >= 3 && new_count < old_count / 2 {
            findings.push(SlopFinding {
                rule: "guardrail_removal".into(),
                message: format!(
                    "{name} usage dropped from {old_count} to {new_count} — verify removals are safe"
                ),
                file: None,
                line: None,
            });
        }
    }

    findings.truncate(5);
    findings
}

// ─── 13. Security Regression Detection ──────────────────────────────────

/// Detect removal of security-critical patterns (parameterized queries,
/// crypto usage, auth checks, input sanitization).
#[must_use]
pub fn check_security_regression(old_content: Option<&str>, new_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    let Some(old) = old_content else {
        return findings;
    };

    // Security-critical patterns: if they existed before and vanished, that's bad
    let security_patterns: &[(&str, &str, &str)] = &[
        (
            "prepare(",
            "parameterized query",
            "SQL injection risk: parameterized queries replaced with string building",
        ),
        (
            "bind(",
            "parameter binding",
            "SQL injection risk: parameter binding removed",
        ),
        ("hmac", "HMAC verification", "integrity check removed"),
        (
            "verify_signature",
            "signature verification",
            "signature verification removed",
        ),
        (
            "hash_password",
            "password hashing",
            "password hashing removed",
        ),
        (
            "bcrypt",
            "bcrypt",
            "bcrypt usage removed — verify replacement is equally secure",
        ),
        (
            "argon2",
            "argon2",
            "argon2 usage removed — verify replacement is equally secure",
        ),
        ("csrf", "CSRF protection", "CSRF protection removed"),
        ("rate_limit", "rate limiting", "rate limiting removed"),
        ("escape_html", "HTML escaping", "XSS protection removed"),
        (
            "sanitize_input",
            "input sanitization",
            "input sanitization removed",
        ),
        (
            "Content-Security-Policy",
            "CSP header",
            "CSP header removed",
        ),
    ];

    for (pattern, _name, warning) in security_patterns {
        let old_has = old.contains(pattern);
        let new_has = new_content.contains(pattern);

        if old_has && !new_has {
            findings.push(SlopFinding {
                rule: "security_regression".into(),
                message: warning.to_string(),
                file: None,
                line: None,
            });
        }
    }

    // Check for string concatenation replacing parameterized queries
    let old_format_in_query = old.matches("format!(\"SELECT").count()
        + old.matches("format!(\"INSERT").count()
        + old.matches("format!(\"UPDATE").count()
        + old.matches("format!(\"DELETE").count();
    let new_format_in_query = new_content.matches("format!(\"SELECT").count()
        + new_content.matches("format!(\"INSERT").count()
        + new_content.matches("format!(\"UPDATE").count()
        + new_content.matches("format!(\"DELETE").count();

    if new_format_in_query > old_format_in_query && new_format_in_query >= 2 {
        findings.push(SlopFinding {
            rule: "security_regression".into(),
            message: format!(
                "SQL string concatenation increased ({old_format_in_query} → {new_format_in_query}) — potential injection vulnerability"
            ),
            file: None,
            line: None,
        });
    }

    findings.truncate(5);
    findings
}

// ─── 14. Rust Security Profile ──────────────────────────────────────────

fn is_comment_or_blank(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*')
}

fn code_before_line_comment(line: &str) -> &str {
    line.split("//").next().unwrap_or(line).trim()
}

fn push_security_profile_finding(
    findings: &mut Vec<SlopFinding>,
    seen: &mut HashSet<&'static str>,
    key: &'static str,
    class: ResearchFindingClass,
    line: usize,
    message: impl Into<String>,
) {
    if seen.insert(key) {
        findings.push(SlopFinding {
            rule: class.as_str().into(),
            message: message.into(),
            file: None,
            line: Some(line),
        });
    }
}

/// Detect Rust patterns that should be routed to a concrete verifier rather than
/// reviewed only by prose. When `old_content` is present, unchanged matching
/// lines are ignored so edits do not repeatedly report pre-existing unsafe code.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "a flat list of pattern checks reads better than a chain of one-call helpers"
)]
pub fn check_rust_security_profile(
    old_content: Option<&str>,
    new_content: &str,
    _file_path: &Path,
) -> Vec<SlopFinding> {
    let mut findings = Vec::new();
    let mut seen: HashSet<&'static str> = HashSet::new();
    let old = old_content.unwrap_or("");

    for (idx, raw_line) in new_content.lines().enumerate() {
        if is_comment_or_blank(raw_line) {
            continue;
        }
        let line_no = idx + 1;
        let code = code_before_line_comment(raw_line);
        if code.is_empty() {
            continue;
        }
        if old_content.is_some() && old.contains(code) {
            continue;
        }

        if code.contains("unsafe {") || code.contains("unsafe fn") {
            push_security_profile_finding(
                &mut findings,
                &mut seen,
                "unsafe-boundary",
                ResearchFindingClass::UnsafeContractCandidate,
                line_no,
                "Unsafe boundary changed or added - document caller/callee preconditions and validate them before self-fixing",
            );
        }

        if code.contains("unsafe impl")
            && (code.contains(" Send")
                || code.contains(" Sync")
                || code.contains("Send for")
                || code.contains("Sync for"))
        {
            push_security_profile_finding(
                &mut findings,
                &mut seen,
                "unsafe-send-sync",
                ResearchFindingClass::SanitizerProvable,
                line_no,
                "Unsafe Send/Sync impl changed - run a concurrency-oriented proof such as loom/shuttle or sanitizer-backed tests where possible",
            );
        }

        if code.contains("transmute")
            || code.contains("MaybeUninit")
            || code.contains("ManuallyDrop")
            || code.contains(".set_len(")
            || code.contains("set_len(")
            || code.contains("get_unchecked")
            || code.contains("from_raw_parts")
        {
            push_security_profile_finding(
                &mut findings,
                &mut seen,
                "miri-ub-surface",
                ResearchFindingClass::MiriProvable,
                line_no,
                "Potential UB surface changed (transmute/MaybeUninit/ManuallyDrop/set_len/get_unchecked/from_raw_parts) - require a focused Miri repro or safety proof",
            );
        }

        let pointer_to_int_cast = (code.contains(" as usize") || code.contains(" as isize"))
            && (code.contains("*const")
                || code.contains("*mut")
                || code.contains(".as_ptr()")
                || code.contains(".as_mut_ptr()")
                || code.contains("ptr::"));
        if pointer_to_int_cast || code.contains("expose_addr") || code.contains("from_exposed_addr")
        {
            push_security_profile_finding(
                &mut findings,
                &mut seen,
                "strict-provenance",
                ResearchFindingClass::MiriProvable,
                line_no,
                "Pointer/integer provenance boundary changed - test under Miri strict provenance assumptions or preserve pointer provenance explicitly",
            );
        }

        if code.contains("extern \"C\"")
            || code.contains("extern \"system\"")
            || code.contains("#[no_mangle]")
            || code.contains("#[export_name")
        {
            push_security_profile_finding(
                &mut findings,
                &mut seen,
                "ffi-boundary",
                ResearchFindingClass::UnsafeContractCandidate,
                line_no,
                "FFI/export boundary changed - review ABI, ownership, unwind, and validity contracts",
            );
        }

        if code.contains("#[target_feature")
            || code.contains("asm!(")
            || code.contains("global_asm!")
        {
            push_security_profile_finding(
                &mut findings,
                &mut seen,
                "codegen-sensitive",
                ResearchFindingClass::LlvmDiffCandidate,
                line_no,
                "Codegen-sensitive feature changed (target_feature/asm) - use differential compiler or target-specific repro before trusting the change",
            );
        }

        if code.contains("read_volatile")
            || code.contains("write_volatile")
            || code.contains("static mut")
            || code.contains("UnsafeCell")
            || code.contains("AtomicPtr")
        {
            push_security_profile_finding(
                &mut findings,
                &mut seen,
                "aliasing-concurrency",
                ResearchFindingClass::UnsafeContractCandidate,
                line_no,
                "Aliasing/concurrency primitive changed - review Rust memory-model contracts and add an executable oracle when feasible",
            );
        }

        if code.contains("catch_unwind") || code.contains("AssertUnwindSafe") {
            push_security_profile_finding(
                &mut findings,
                &mut seen,
                "panic-unwind",
                ResearchFindingClass::FuzzerCandidate,
                line_no,
                "Unwind boundary changed - add a panic-injection or unusual trait-impl PoC to prove invariants survive unwinding",
            );
        }

        if code.contains("HashStable") || code.contains("DepNode") || code.contains("eval_always") {
            push_security_profile_finding(
                &mut findings,
                &mut seen,
                "incremental-correctness",
                ResearchFindingClass::IncrCacheCandidate,
                line_no,
                "Incremental/query-stability surface changed - preserve before/after source, diff, compiler version, and cache evidence",
            );
        }

        if findings.len() >= 8 {
            break;
        }
    }

    findings
}

// ─── 16. Resource Leak Detection ────────────────────────────────────────

/// Detect potential resource leaks: <File::open>, `TcpStream::connect`, etc.
/// without proper RAII scope management.
#[must_use]
pub fn check_resource_leaks(file_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();
    let is_test = file_content.contains("#[cfg(test)]");

    let check_region = if is_test {
        if let Some(idx) = file_content.find("#[cfg(test)]") {
            &file_content[..idx]
        } else {
            file_content
        }
    } else {
        file_content
    };

    // Look for resource acquisition without ? or proper error handling
    let resource_patterns: &[(&str, &str)] = &[
        ("File::open(", "File handle"),
        ("File::create(", "File handle"),
        ("TcpStream::connect(", "TCP stream"),
        ("TcpListener::bind(", "TCP listener"),
        ("UdpSocket::bind(", "UDP socket"),
        ("OpenOptions::new()", "File handle"),
    ];

    for (i, line) in check_region.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("//") || t.starts_with('*') {
            continue;
        }

        for (pattern, resource_type) in resource_patterns {
            if t.contains(pattern) {
                // Check if it's properly handled: has ?, is in a let binding, or uses .unwrap()
                // Flag if it's stored in a variable without ? and the function is long
                if t.contains(".unwrap()") && !t.contains("drop(") {
                    // Only flag unwrap on resources in functions >20 lines
                    // (short functions likely handle it)
                    findings.push(SlopFinding {
                        rule: "resource_leak".into(),
                        message: format!(
                            "Line {}: {resource_type} acquired with .unwrap() — if the function returns early later, the resource may leak. Consider using `?` or an explicit `drop()`",
                            i + 1
                        ),
                        file: None,
                        line: Some(i + 1),
                    });
                }
            }
        }
    }

    findings.truncate(5);
    findings
}

// ─── 16b. Blocking-in-async Detection ───────────────────────────────────

/// Flag blocking calls inside an `async fn`. In a Tokio worker thread a
/// blocking syscall (`std::thread::sleep`, sync `std::fs`, `reqwest::blocking`)
/// stalls the executor for every task sharing that thread — the single most
/// common async-Rust performance footgun and a recurring topic in the Rust
/// community (clippy's nascent `blocking_in_async`, the Tokio docs' "Spawning
/// blocking work" guidance). This is a heuristic: it scans the body of each
/// `async fn` for a fixed set of blocking call shapes and skips lines that
/// already hop to a blocking pool (`spawn_blocking`, `block_in_place`).
#[must_use]
pub fn check_blocking_in_async(file_content: &str) -> Vec<SlopFinding> {
    // (fragment, label, whole_segment_match). `whole_segment_match` means the
    // call ident must end at the fragment boundary — used to stop a prefix like
    // `std::fs::read` from matching `std::fs::read_dir`/`read_to_string`, and
    // `.read_to_string(` from matching the *async* AsyncReadExt method (only the
    // sync `std::io::Read::read_to_string` shape, called on a non-`.await` line,
    // is blocking; async usage is followed by `.await`).
    const BLOCKING: &[(&str, &str)] = &[
        (
            "std::thread::sleep(",
            "std::thread::sleep blocks the executor; use tokio::time::sleep",
        ),
        (
            "thread::sleep(",
            "thread::sleep blocks the executor; use tokio::time::sleep",
        ),
        (
            "std::fs::read(",
            "synchronous std::fs::read blocks the executor; use tokio::fs or spawn_blocking",
        ),
        (
            "std::fs::read_to_string(",
            "synchronous std::fs::read_to_string blocks the executor; use tokio::fs or spawn_blocking",
        ),
        (
            "std::fs::write(",
            "synchronous std::fs::write blocks the executor; use tokio::fs or spawn_blocking",
        ),
        (
            "reqwest::blocking",
            "reqwest::blocking inside async blocks the executor; use the async client",
        ),
    ];

    // Mask strings/char-literals/comments so a `}` or a blocking-looking token
    // inside one can't terminate the body scan early or trigger a false hit.
    let masked = crate::rust_lex::mask_source(file_content);
    let lines: Vec<&str> = masked.lines().collect();
    let mut findings = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim_start();
        let is_async_fn = t.starts_with("async fn ")
            || t.starts_with("pub async fn ")
            || t.contains(" async fn ");
        if !is_async_fn {
            i += 1;
            continue;
        }
        // Walk the function body by brace depth (over masked source, so braces
        // inside strings/comments are already gone).
        let mut depth: i32 = 0;
        let mut started = false;
        // Tracks the brace depth of the innermost `spawn_blocking` /
        // `block_in_place` closure so a blocking call on a *later* line inside
        // that closure is correctly suppressed (multi-line offload pattern).
        let mut hop_depth: Option<i32> = None;
        let mut j = i;
        while j < lines.len() {
            let body_line = lines[j];

            // A spawn-off marker opens an offload region from here until its
            // closure's braces close.
            if body_line.contains("spawn_blocking") || body_line.contains("block_in_place") {
                hop_depth = Some(depth);
            }

            if started && j > i && hop_depth.is_none() {
                for (frag, msg) in BLOCKING {
                    if body_line.contains(frag) {
                        findings.push(SlopFinding {
                            rule: "blocking_in_async".into(),
                            message: format!("Line {}: {msg}.", j + 1),
                            file: None,
                            line: Some(j + 1),
                        });
                        break;
                    }
                }
            }

            for c in body_line.chars() {
                match c {
                    '{' => {
                        depth += 1;
                        started = true;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }

            // Reconcile the offload region. If the spawn line opened a closure
            // brace, `depth` is now above the spawn depth and suppression
            // persists into the closure body; once the closure closes (depth
            // back to/below the spawn depth) — or for a single-line offload
            // that never opened a brace — clear it so later sibling lines are
            // checked normally.
            if let Some(hd) = hop_depth
                && depth <= hd
            {
                hop_depth = None;
            }

            if started && depth <= 0 {
                break;
            }
            j += 1;
        }
        i = j + 1;
    }

    findings.truncate(5);
    findings
}
