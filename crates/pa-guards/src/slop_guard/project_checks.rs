//! Project-level checks: cross-file duplication, compiler-reported dead code and unused imports, git churn, premature abstraction.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;

use super::{SlopFinding, is_substantive_dup_line};

// ─── 1. Duplication Detection ───────────────────────────────────────────

const DUP_WINDOW: usize = 5;

/// Hash a normalized 5-line window (trimmed, lowercased).
fn hash_window(lines: &[&str]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for line in lines {
        line.trim().hash(&mut hasher);
    }
    hasher.finish()
}

/// Find 5+ line blocks in `new_content` that already exist in other files
/// under `cwd`. Returns (`existing_file`, `existing_line`, `matched_text_preview`).
#[must_use]
pub fn check_duplication(new_content: &str, file_path: &Path, cwd: &Path) -> Vec<SlopFinding> {
    check_duplication_scoped(new_content, file_path, cwd, None)
}

/// Duplication check, optionally restricted to windows that overlap a set of
/// changed line numbers (1-based). With `changed = None` every window counts
/// (the original whole-file behavior). With a set, only blocks the current edit
/// *introduced* are flagged — measured to cut ~62% of pre-existing-duplicate noise.
#[must_use]
pub fn check_duplication_scoped(
    new_content: &str,
    file_path: &Path,
    cwd: &Path,
    changed: Option<&HashSet<usize>>,
) -> Vec<SlopFinding> {
    let new_lines: Vec<&str> = new_content.lines().collect();
    if new_lines.len() < DUP_WINDOW {
        return Vec::new();
    }

    // Build hashes for all windows in the new file.
    let mut new_hashes: HashSet<u64> = HashSet::new();
    for (start, window) in new_lines.windows(DUP_WINDOW).enumerate() {
        // Skip windows whose content is mostly boilerplate. The previous
        // "trim.len() > 3" heuristic let in windows of just closing
        // braces, `#[derive(...)]`, bare `use` lines and `#[cfg(test)]`,
        // which clustered 1,296 false positives across one real repo
        // (every Orion decoder's `use serde::Serialize;\n#[derive(...)]`
        // header matched every other decoder's).
        let substantive = window.iter().filter(|l| is_substantive_dup_line(l)).count();
        if substantive < 3 {
            continue;
        }
        // When scoped, only consider windows that overlap a changed line.
        if let Some(set) = changed {
            let overlaps = (start + 1..=start + DUP_WINDOW).any(|ln| set.contains(&ln));
            if !overlaps {
                continue;
            }
        }
        new_hashes.insert(hash_window(window));
    }

    if new_hashes.is_empty() {
        return Vec::new();
    }

    let mut findings = Vec::new();
    let canonical_new = file_path.canonicalize().ok();

    // Walk .rs files in workspace looking for matches.
    let walker = ignore::WalkBuilder::new(cwd)
        .hidden(true)
        .git_ignore(true)
        .max_depth(Some(12))
        .build();

    for entry in walker.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        // Skip self.
        if let Some(ref cn) = canonical_new
            && path.canonicalize().ok().as_ref() == Some(cn)
        {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let lines: Vec<&str> = content.lines().collect();
        if lines.len() < DUP_WINDOW {
            continue;
        }
        for (i, window) in lines.windows(DUP_WINDOW).enumerate() {
            let substantive = window.iter().filter(|l| is_substantive_dup_line(l)).count();
            if substantive < 3 {
                continue;
            }
            let h = hash_window(window);
            if new_hashes.contains(&h) {
                let preview = window[0..2].join(" / ");
                // Slice on a char boundary — `preview` is arbitrary
                // source code (file paths in module separators, em-dashes
                // in comments, …) and a fixed-byte cap blew up at runtime
                // when a multi-byte glyph straddled byte 80
                // (`thread 'tokio-rt-worker' panicked at slop_guard.rs:114:
                //  end byte index 80 is not a char boundary; it is inside
                //  '─' (bytes 79..82)`). `floor_char_boundary` rounds DOWN
                // to the nearest char boundary at or before the requested
                // index, so we get at most 80 bytes of preview without
                // ever splitting a UTF-8 sequence.
                let preview_slice: &str = if preview.len() > 80 {
                    &preview[..preview.floor_char_boundary(80)]
                } else {
                    &preview
                };
                findings.push(SlopFinding {
                    rule: "duplication".into(),
                    message: format!(
                        "5+ line block already exists at {}:{} — consider reusing: `{}`",
                        path.strip_prefix(cwd).unwrap_or(path).display(),
                        i + 1,
                        preview_slice
                    ),
                    file: Some(path.strip_prefix(cwd).unwrap_or(path).display().to_string()),
                    line: Some(i + 1),
                });
                // One finding per file is enough.
                break;
            }
        }

        // Cap total duplication findings.
        if findings.len() >= 5 {
            break;
        }
    }

    findings
}

// ─── 2. Dead Code Detection ─────────────────────────────────────────────

/// Run `cargo check --message-format=json` and extract `dead_code` warnings.
/// Returns quickly — uses cached incremental compilation.
#[must_use]
pub fn check_dead_code(cwd: &Path) -> Vec<SlopFinding> {
    let output = std::process::Command::new("cargo")
        .args(["check", "--message-format=json", "-q"])
        .current_dir(cwd)
        .output();

    let Ok(output) = output else {
        return Vec::new();
    };
    let stdout = String::from_utf8_lossy(&output.stdout);

    let mut findings = Vec::new();
    for line in stdout.lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if msg.get("reason").and_then(|v| v.as_str()) != Some("compiler-message") {
            continue;
        }
        let Some(message) = msg.get("message") else {
            continue;
        };
        let code = message
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(|c| c.as_str())
            .unwrap_or("");
        if code != "dead_code" {
            continue;
        }
        let text = message
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("");
        let span = message
            .get("spans")
            .and_then(|s| s.as_array())
            .and_then(|a| a.first());
        let file = span
            .and_then(|s| s.get("file_name"))
            .and_then(|f| f.as_str())
            .unwrap_or("?");
        let line_num = span
            .and_then(|s| s.get("line_start"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;

        findings.push(SlopFinding {
            rule: "dead_code".into(),
            message: format!("{file}:{line_num}: {text}"),
            file: Some(file.to_string()),
            line: Some(line_num),
        });

        if findings.len() >= 10 {
            break;
        }
    }
    findings
}

// ─── 4. Churn Tracking ──────────────────────────────────────────────────

/// Check git log for files with high edit frequency in the last 7 days.
#[must_use]
pub fn check_churn(cwd: &Path) -> Vec<SlopFinding> {
    let output = std::process::Command::new("git")
        .args([
            "log",
            "--since=7 days ago",
            "--name-only",
            "--pretty=format:",
        ])
        .current_dir(cwd)
        .output();

    let Ok(output) = output else {
        return Vec::new();
    };
    let stdout = String::from_utf8_lossy(&output.stdout);

    let mut counts: HashMap<&str, u32> = HashMap::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        *counts.entry(line).or_default() += 1;
    }

    let mut findings = Vec::new();
    let mut high_churn: Vec<(&&str, &u32)> = counts.iter().filter(|&(_, &v)| v > 5).collect();
    high_churn.sort_by(|a, b| b.1.cmp(a.1));

    for (file, count) in high_churn.into_iter().take(5) {
        findings.push(SlopFinding {
            rule: "churn".into(),
            message: format!(
                "{file} edited {count} times in 7 days — consider a consolidation/refactoring pass"
            ),
            file: Some(file.to_string()),
            line: None,
        });
    }
    findings
}

// ─── 15. Premature Abstraction Detection ────────────────────────────────

/// Detect trait definitions that have exactly one implementor in the same file.
#[must_use]
pub fn check_premature_abstraction(file_content: &str) -> Vec<SlopFinding> {
    let mut findings = Vec::new();

    let trait_re = regex::Regex::new(r"(?:pub\s+)?trait\s+(\w+)").unwrap();
    let impl_re = regex::Regex::new(r"impl\s+(\w+)\s+for\s+").unwrap();

    // Collect trait definitions
    let mut traits: Vec<(String, usize)> = Vec::new();
    for (i, line) in file_content.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("//") || t.starts_with('*') {
            continue;
        }
        if let Some(caps) = trait_re.captures(t)
            && let Some(name) = caps.get(1)
        {
            // Skip well-known patterns
            let n = name.as_str();
            if ![
                "Debug", "Clone", "Default", "Display", "Error", "From", "Into", "Iterator",
            ]
            .contains(&n)
            {
                traits.push((n.to_string(), i + 1));
            }
        }
    }

    // Count implementations per trait
    for (trait_name, def_line) in &traits {
        let impl_count = impl_re
            .captures_iter(file_content)
            .filter(|caps| caps.get(1).map(|m| m.as_str()) == Some(trait_name.as_str()))
            .count();

        if impl_count == 1 {
            findings.push(SlopFinding {
                rule: "premature_abstraction".into(),
                message: format!(
                    "Trait `{trait_name}` at line {def_line} has exactly 1 implementor in this file — consider using concrete types until a second impl is needed"
                ),
                file: None,
                line: Some(*def_line),
            });
        }
    }

    findings.truncate(3);
    findings
}

// ─── 15. Unused Imports Detection ───────────────────────────────────────

/// Run `cargo check --message-format=json` and extract `unused_imports` warnings.
/// Similar to `check_dead_code` but specifically for imports.
#[must_use]
pub fn check_unused_imports(cwd: &Path) -> Vec<SlopFinding> {
    let output = std::process::Command::new("cargo")
        .args(["check", "--message-format=json", "-q"])
        .current_dir(cwd)
        .output();

    let Ok(output) = output else {
        return Vec::new();
    };
    let stdout = String::from_utf8_lossy(&output.stdout);

    let mut findings = Vec::new();
    for line in stdout.lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if msg.get("reason").and_then(|v| v.as_str()) != Some("compiler-message") {
            continue;
        }
        let Some(message) = msg.get("message") else {
            continue;
        };
        let code = message
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(|c| c.as_str())
            .unwrap_or("");
        if code != "unused_imports" {
            continue;
        }
        let text = message
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("");
        let span = message
            .get("spans")
            .and_then(|s| s.as_array())
            .and_then(|a| a.first());
        let file = span
            .and_then(|s| s.get("file_name"))
            .and_then(|f| f.as_str())
            .unwrap_or("?");
        let line_num = span
            .and_then(|s| s.get("line_start"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;

        findings.push(SlopFinding {
            rule: "unused_imports".into(),
            message: format!("{file}:{line_num}: {text}"),
            file: Some(file.to_string()),
            line: Some(line_num),
        });

        if findings.len() >= 10 {
            break;
        }
    }
    findings
}
