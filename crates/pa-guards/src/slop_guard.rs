//! Slop Guard — automated quality checks for LLM-generated code.
//!
//! Runs after every file-modifying tool (Write/Edit/MultiEdit)
//! and surfaces findings to the model via system-reminder so it can
//! self-correct before moving to the next step.
//!
//! Checks:
//! 1. Duplication detection (5+ line sliding-window hash match)
//! 2. Dead code (cargo check --message-format=json `dead_code` warnings)
//! 3. Architectural coherence (pattern divergence heuristics)
//! 4. Churn tracking (git log frequency per file)
//! 5. Complexity budget (LOC + nesting depth per function)
//! 6. Test quality (implementation-coupling heuristics)
//! 7. Rust security profile (unsafe/UB/codegen patterns routed to proof oracles)

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::path::Path;

mod project_checks;
mod safety_checks;
mod shape_checks;
mod test_checks;

pub use project_checks::{
    check_churn,
    check_dead_code,
    check_duplication,
    check_duplication_scoped,
    check_premature_abstraction,
    check_unused_imports,
};
pub use safety_checks::{
    check_blocking_in_async,
    check_guardrail_removal,
    check_resource_leaks,
    check_rust_security_profile,
    check_security_regression,
    check_silent_failure,
};
pub use shape_checks::{
    check_borrow_clone,
    check_coherence,
    check_comment_slop,
    check_complexity,
    check_complexity_delta,
    check_naming_quality,
    check_naming_quality_with_path,
};
pub use test_checks::{check_conditional_tests, check_metric_mimicry, check_test_quality};

/// Whether the per-file checks look at the whole file or only the lines the
/// current edit changed. Per-edit callers want `Changed` (measured to cut ~90%
/// of the noise — findings about untouched code); an on-demand full audit wants
/// `Full`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SlopScope {
    /// Scan the whole file (every function, every window).
    Full,
    /// Only report findings on lines this edit added (needs the old content;
    /// falls back to `Full` for a new file with no previous version).
    #[default]
    Changed,
}

/// Report produced by `run_all_checks`.
pub struct SlopReport {
    pub has_findings: bool,
    pub findings: Vec<SlopFinding>,
}

/// A single quality finding.
pub struct SlopFinding {
    pub rule: String,
    pub message: String,
    pub file: Option<String>,
    pub line: Option<usize>,
}

/// The research lane a finding should enter before an LLM tries to "fix" it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResearchFindingClass {
    MiriProvable,
    SanitizerProvable,
    FuzzerCandidate,
    LlvmDiffCandidate,
    IncrCacheCandidate,
    UnsafeContractCandidate,
    StaticReviewCandidate,
}

impl ResearchFindingClass {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MiriProvable => "miri_provable",
            Self::SanitizerProvable => "sanitizer_provable",
            Self::FuzzerCandidate => "fuzzer_candidate",
            Self::LlvmDiffCandidate => "llvm_diff_candidate",
            Self::IncrCacheCandidate => "incr_cache_candidate",
            Self::UnsafeContractCandidate => "unsafe_contract_candidate",
            Self::StaticReviewCandidate => "static_review_candidate",
        }
    }
}

impl std::fmt::Display for ResearchFindingClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Concrete proof artifact the agent should produce or ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProofArtifact {
    MiriTest,
    SanitizerRun,
    FuzzReproducer,
    LlvmDiff,
    IncrementalCacheBundle,
    UnsafeContractReview,
    StaticReview,
}

impl ProofArtifact {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MiriTest => "focused Miri test",
            Self::SanitizerRun => "sanitizer command",
            Self::FuzzReproducer => "minimized fuzz/PoC input",
            Self::LlvmDiff => "LLVM/rustc differential repro",
            Self::IncrementalCacheBundle => "incremental cache + before/after diff",
            Self::UnsafeContractReview => "unsafe contract review",
            Self::StaticReview => "static code review",
        }
    }
}

impl std::fmt::Display for ProofArtifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl SlopFinding {
    /// Classify this finding into the research lane that should validate it.
    #[must_use]
    pub fn research_class(&self) -> ResearchFindingClass {
        match self.rule.as_str() {
            "miri_provable" => ResearchFindingClass::MiriProvable,
            "sanitizer_provable" => ResearchFindingClass::SanitizerProvable,
            "fuzzer_candidate" => ResearchFindingClass::FuzzerCandidate,
            "llvm_diff_candidate" => ResearchFindingClass::LlvmDiffCandidate,
            "incr_cache_candidate" => ResearchFindingClass::IncrCacheCandidate,
            "unsafe_contract_candidate" => ResearchFindingClass::UnsafeContractCandidate,
            "security_regression" | "guardrail_removal" => {
                ResearchFindingClass::UnsafeContractCandidate
            }
            _ => ResearchFindingClass::StaticReviewCandidate,
        }
    }

    /// Suggested concrete artifact(s) to request before treating a finding as fixed.
    #[must_use]
    pub fn suggested_proof_artifacts(&self) -> Vec<ProofArtifact> {
        match self.research_class() {
            ResearchFindingClass::MiriProvable => {
                vec![ProofArtifact::MiriTest, ProofArtifact::UnsafeContractReview]
            }
            ResearchFindingClass::SanitizerProvable => vec![ProofArtifact::SanitizerRun],
            ResearchFindingClass::FuzzerCandidate => {
                vec![ProofArtifact::FuzzReproducer, ProofArtifact::MiriTest]
            }
            ResearchFindingClass::LlvmDiffCandidate => vec![ProofArtifact::LlvmDiff],
            ResearchFindingClass::IncrCacheCandidate => {
                vec![ProofArtifact::IncrementalCacheBundle]
            }
            ResearchFindingClass::UnsafeContractCandidate => {
                vec![
                    ProofArtifact::UnsafeContractReview,
                    ProofArtifact::StaticReview,
                ]
            }
            ResearchFindingClass::StaticReviewCandidate => Vec::new(),
        }
    }
}

/// New-file line numbers (1-based) whose trimmed content is not present in the
/// previous version — a cheap "what did this edit add" set, used to scope the
/// whole-file checks to the change. Returns `None` when there is no previous
/// version (a freshly created file: everything is new, so nothing is scoped out).
///
/// Measured motivation (2026-11-12, re-scan of 218 real jfc edits): unscoped,
/// 97% of complexity findings and 62% of duplication findings were about code
/// the edit never touched.
fn changed_lines(old: Option<&str>, new: &str) -> Option<HashSet<usize>> {
    let old = old?;
    let mut old_counts: HashMap<&str, i32> = HashMap::new();
    for l in old.lines() {
        *old_counts.entry(l.trim()).or_default() += 1;
    }
    let mut changed = HashSet::new();
    for (idx, l) in new.lines().enumerate() {
        let t = l.trim();
        let c = old_counts.entry(t).or_default();
        if *c > 0 {
            *c -= 1; // matched an unchanged line
        } else {
            changed.insert(idx + 1); // genuinely new content
        }
    }
    Some(changed)
}

/// Keep a finding only when it falls on a changed line, or when there is no
/// change set (new file / direct call). Findings without a line always pass.
fn on_changed_line(f: &SlopFinding, changed: Option<&HashSet<usize>>) -> bool {
    match (changed, f.line) {
        (Some(set), Some(l)) => set.contains(&l),
        _ => true,
    }
}

/// Return true when `file_path` or `file_content` identifies a test scope:
/// test code is allowed to use `unwrap`/`expect`, long descriptive test
/// names, and other patterns that would otherwise be flagged. Separately
/// from the inline `#[cfg(test)] mod tests { ... }` convention this picks
/// up the "whole file is a test module" case where a parent declares
/// `mod tests;` and the sibling file has no `#[cfg(test)]` attribute of
/// its own.
///
/// Signals, in order:
/// - filename is `test.rs`/`tests.rs` or ends in `_test.rs`/`_tests.rs`
/// - path has a `tests/` directory component (cargo integration-test
///   convention)
/// - content starts with `#![cfg(test)]` (inner attribute, whole file)
/// - content has any `#[cfg(test)]` (inline test module, pre-existing signal)
fn is_test_scope_file(file_path: Option<&Path>, file_content: &str) -> bool {
    if let Some(path) = file_path {
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && (name == "test.rs"
                || name == "tests.rs"
                || name.ends_with("_test.rs")
                || name.ends_with("_tests.rs"))
        {
            return true;
        }
        if path.components().any(|c| c.as_os_str() == "tests") {
            return true;
        }
    }
    let trimmed = file_content.trim_start();
    if trimmed.starts_with("#![cfg(test)]") {
        return true;
    }
    file_content.contains("#[cfg(test)]")
}

/// Return `source` rewritten so that every byte inside a string literal,
/// raw string, char literal, line comment, or block comment is replaced
/// with ' '. Newlines are preserved so line numbers survive and `'{'`
/// / `'}'` / `"{"` /  `"\n}"` no longer trip a structural brace counter.
///
/// Block comments nest as rustc nests them; raw strings are closed by the
/// matching `"` with the right number of trailing `#`s.
#[expect(
    clippy::too_many_lines,
    reason = "one flat state-machine match reads better than scattered mini-helpers"
)]
fn code_only(source: &str) -> String {
    #[derive(Clone, Copy)]
    enum Lex {
        Normal,
        LineCmt,
        BlockCmt(u32),
        Str,
        StrEsc,
        RawStr(u32),
    }
    let bytes = source.as_bytes();
    let mut out: Vec<u8> = vec![b' '; bytes.len()];
    let mut state = Lex::Normal;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match state {
            Lex::Normal => {
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    state = Lex::LineCmt;
                    i += 2;
                    continue;
                }
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    state = Lex::BlockCmt(1);
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    state = Lex::Str;
                    i += 1;
                    continue;
                }
                if b == b'r'
                    && i + 1 < bytes.len()
                    && (bytes[i + 1] == b'"' || bytes[i + 1] == b'#')
                {
                    let mut hashes = 0u32;
                    let mut k = i + 1;
                    while k < bytes.len() && bytes[k] == b'#' {
                        hashes += 1;
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b'"' {
                        state = Lex::RawStr(hashes);
                        i = k + 1;
                        continue;
                    }
                }
                if b == b'\'' {
                    if let Some(close_off) = char_literal_end(&bytes[i + 1..]) {
                        // Char literal: consume everything up to and including
                        // the closing `'`, dropping its bytes so a `'{'`
                        // doesn't bump the brace counter.
                        i += 1 + close_off + 1;
                        continue;
                    }
                    // Lifetime (`'a`), not a char literal — leave it visible.
                    out[i] = b;
                    i += 1;
                    continue;
                }
                out[i] = b;
                i += 1;
            }
            Lex::LineCmt => {
                if b == b'\n' {
                    out[i] = b'\n';
                    state = Lex::Normal;
                }
                i += 1;
            }
            Lex::BlockCmt(d) => {
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    state = Lex::BlockCmt(d + 1);
                    i += 2;
                    continue;
                }
                if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    state = if d == 1 {
                        Lex::Normal
                    } else {
                        Lex::BlockCmt(d - 1)
                    };
                    i += 2;
                    continue;
                }
                if b == b'\n' {
                    out[i] = b'\n';
                }
                i += 1;
            }
            Lex::Str => {
                match b {
                    b'\\' => state = Lex::StrEsc,
                    b'"' => state = Lex::Normal,
                    b'\n' => out[i] = b'\n',
                    _ => {}
                }
                i += 1;
            }
            Lex::StrEsc => {
                if b == b'\n' {
                    out[i] = b'\n';
                }
                state = Lex::Str;
                i += 1;
            }
            Lex::RawStr(h) => {
                if b == b'"' {
                    // Need `h` trailing `#` to close.
                    let mut seen = 0u32;
                    let mut k = i + 1;
                    while k < bytes.len() && bytes[k] == b'#' && seen < h {
                        seen += 1;
                        k += 1;
                    }
                    if seen == h {
                        state = Lex::Normal;
                        i = k;
                        continue;
                    }
                }
                if b == b'\n' {
                    out[i] = b'\n';
                }
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| source.to_string())
}

/// Return the byte offset (relative to the opening `'`) of the closing
/// `'` of a char literal starting at `rest[0]`, or `None` if the opening
/// `'` is part of a lifetime (`'a`) rather than a char literal. Covers
/// `'x'`, `'\n'`, `'\\'`, `'\''`, `'\0'`, `'\xHH'`, `'\u{...}'`, and
/// multi-byte UTF-8 chars.
fn char_literal_end(rest: &[u8]) -> Option<usize> {
    if rest.is_empty() {
        return None;
    }
    if rest[0] == b'\\' {
        if rest.len() < 3 {
            return None;
        }
        match rest[1] {
            b'x' => {
                // `\xHH` → 4 bytes before closing `'`.
                if rest.len() >= 5 && rest[4] == b'\'' {
                    Some(4)
                } else {
                    None
                }
            }
            b'u' => {
                // `\u{HHHH..}` → variable length.
                if rest[2] != b'{' {
                    return None;
                }
                let mut k = 3;
                while k < rest.len() && rest[k] != b'}' {
                    k += 1;
                }
                if k + 1 < rest.len() && rest[k + 1] == b'\'' {
                    Some(k + 1)
                } else {
                    None
                }
            }
            _ => {
                // Simple escape: `\n`, `\t`, `\\`, `\'`, `\"`, `\0`, etc.
                if rest[2] == b'\'' { Some(2) } else { None }
            }
        }
    } else {
        // Non-escape: a single char (one Unicode scalar).
        let char_len = utf8_char_len(rest[0]);
        if rest.len() > char_len && rest[char_len] == b'\'' {
            Some(char_len)
        } else {
            // Opening `'` isn't followed by a scalar + `'`; treat as a
            // lifetime (e.g. `'a`), not a char literal.
            None
        }
    }
}

fn utf8_char_len(first: u8) -> usize {
    // ASCII and continuation / invalid leading bytes read as one byte; a
    // leading byte with 2/3/4 high bits set names a 2/3/4-byte codepoint.
    if first < 0xC0 {
        1
    } else if first < 0xE0 {
        2
    } else if first < 0xF0 {
        3
    } else {
        4
    }
}

/// Is `line` substantive enough to count toward a 5-line "duplicated"
/// block? Bare closing braces, attribute lines, and plain `use`/`mod`
/// declarations are all shapes LLMs legitimately re-emit without
/// duplicating any logic, so a 5-line block that is only such lines is
/// never a real duplicate.
fn is_substantive_dup_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 4 {
        return false;
    }
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return false;
    }
    if trimmed.starts_with("#[") || trimmed.starts_with("#![") {
        return false;
    }
    let is_import_or_mod = trimmed.starts_with("use ")
        || trimmed.starts_with("pub use ")
        || trimmed.starts_with("pub(crate) use ")
        || trimmed.starts_with("pub(super) use ")
        || trimmed.starts_with("mod ")
        || trimmed.starts_with("pub mod ")
        || trimmed.starts_with("pub(crate) mod ")
        || trimmed.starts_with("extern crate ")
        || trimmed.starts_with("extern ");
    if is_import_or_mod {
        return false;
    }
    let non_punct = trimmed
        .chars()
        .filter(|c| !c.is_ascii_punctuation() && !c.is_whitespace())
        .count();
    if non_punct < 3 {
        return false;
    }
    let ident_chars = trimmed
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .count();
    ident_chars >= 3
}

// ─── Unified Runner ─────────────────────────────────────────────────────

/// Run all applicable checks. Fast path: only runs checks relevant to the
/// file type (.rs → all checks; other → duplication + complexity only).
///
/// `old_content` is the file's previous content (from `file_checkpoint`) if available,
/// enabling diff-based checks like `guardrail_removal` and `security_regression`.
#[must_use]
pub fn run_all_checks(file_path: &Path, file_content: &str, cwd: &Path) -> SlopReport {
    run_all_checks_with_old(file_path, file_content, None, cwd)
}

/// Full version with optional old content for diff-based checks.
#[must_use]
pub fn run_all_checks_with_old(
    file_path: &Path,
    file_content: &str,
    old_content: Option<&str>,
    cwd: &Path,
) -> SlopReport {
    run_all_checks_scoped(
        file_path,
        file_content,
        old_content,
        cwd,
        SlopScope::Changed,
    )
}

/// Full control over scoping. `SlopScope::Full` reports the whole file even when
/// the old content is known; `SlopScope::Changed` restricts the per-file checks
/// to the edit's added lines.
#[must_use]
pub fn run_all_checks_scoped(
    file_path: &Path,
    file_content: &str,
    old_content: Option<&str>,
    cwd: &Path,
    scope: SlopScope,
) -> SlopReport {
    let is_rust = file_path.extension().and_then(|e| e.to_str()) == Some("rs");

    // `Changed` scopes the whole-file checks to the lines this edit added
    // (2026-11-12 re-scan of 218 real jfc edits: unscoped, 97% of complexity and
    // 62% of duplication findings were about untouched code). `Full`, or a new
    // file with no previous version, leaves every check whole-file.
    let changed = match scope {
        SlopScope::Full => None,
        SlopScope::Changed => changed_lines(old_content, file_content),
    };

    // Line-scoped checks: keep only findings on a changed line.
    let mut scoped: Vec<SlopFinding> = Vec::new();
    scoped.extend(check_complexity(file_content));
    if is_rust {
        scoped.extend(check_coherence(file_content, file_path));
        scoped.extend(check_silent_failure(file_content, file_path));
        scoped.extend(check_borrow_clone(file_content));
        scoped.extend(check_naming_quality_with_path(file_content, file_path));
        scoped.extend(check_resource_leaks(file_content));
        scoped.extend(check_blocking_in_async(file_content));
    }
    scoped.retain(|f| on_changed_line(f, changed.as_ref()));

    let mut findings = scoped;

    // Comment slop is a file-level ratio signal, not line-scoped.
    findings.extend(check_comment_slop(file_content));

    if is_rust {
        // Rust security profile already diffs against old_content internally.
        findings.extend(check_rust_security_profile(
            old_content,
            file_content,
            file_path,
        ));

        // Test quality (only if file has tests).
        if file_content.contains("#[cfg(test)]") {
            findings.extend(check_test_quality(file_content));
            findings.extend(check_metric_mimicry(file_content));
            findings.extend(check_conditional_tests(file_content));
        }

        // Duplication (skip for very large files — too slow), scoped to the
        // windows this edit touched when we have a previous version.
        if file_content.len() < 200_000 {
            findings.extend(check_duplication_scoped(
                file_content,
                file_path,
                cwd,
                changed.as_ref(),
            ));
        }

        // Diff-based checks (require old content).
        if old_content.is_some() {
            findings.extend(check_guardrail_removal(old_content, file_content));
            findings.extend(check_security_regression(old_content, file_content));
            findings.extend(check_complexity_delta(old_content, file_content));
        }
    }

    // Churn (whole-repo, file-independent) and the cargo-check-based checks
    // (dead_code, unused_imports) are deliberately NOT run per edit — churn
    // alone produced ~⅓ of all findings and never concerned the edited file.
    // Call `check_churn`/`check_dead_code`/`check_unused_imports` explicitly
    // from an on-demand command instead.

    SlopReport {
        has_findings: !findings.is_empty(),
        findings,
    }
}

/// Format a `SlopReport` into a concise bulleted list.
#[must_use]
pub fn format_report(report: &SlopReport) -> String {
    if !report.has_findings || report.findings.is_empty() {
        return String::new();
    }
    let mut out = String::from("Slop Guard findings:\n");
    for finding in &report.findings {
        let loc = match (&finding.file, finding.line) {
            (Some(f), Some(l)) => format!(" ({f}:{l})"),
            (None, Some(l)) => format!(" (line {l})"),
            (Some(f), None) => format!(" ({f})"),
            (None, None) => String::new(),
        };
        out.push_str(&format!(
            "  • [{}]{loc}: {}\n",
            finding.rule, finding.message
        ));
        let artifacts = finding.suggested_proof_artifacts();
        if !artifacts.is_empty() {
            let proof = artifacts
                .iter()
                .map(|artifact| artifact.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "    route: {}; proof: {proof}\n",
                finding.research_class()
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests;
