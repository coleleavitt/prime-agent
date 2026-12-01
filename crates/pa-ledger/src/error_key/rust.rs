//! Parsers for the Rust toolchain's output: rustc errors (with their
//! location), clippy lints, rustfmt diffs, failed cargo tests and panics.

use std::sync::LazyLock;

use regex::Regex;

use super::{KeyedError, Segment, kinds};

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern)
        .unwrap_or_else(|error| panic!("invalid built-in pattern {pattern}: {error}"))
}

static RUSTC_ERROR: LazyLock<Regex> = LazyLock::new(|| regex(r"^error\[(E\d{4})\]: (.+)$"));
static LOCATION: LazyLock<Regex> = LazyLock::new(|| regex(r"^\s*--> (.+?):(\d+):(\d+)\s*$"));
static COULD_NOT_COMPILE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^error: could not compile `([^`]+)`"));
static DIAGNOSTIC_HEADER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(error|warning)(\[\w+\])?: "));
static CLIPPY_URL: LazyLock<Regex> = LazyLock::new(|| regex(r"rust-clippy/[^\s#]+#([a-z0-9_]+)"));
static CLIPPY_LEVEL: LazyLock<Regex> = LazyLock::new(|| regex(r"`-D clippy::([a-z0-9_-]+)`"));
static RUSTFMT_DIFF: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^Diff in (.+?)(?: at line \d+)?(?::\d+)?:$"));
static TEST_FAILED: LazyLock<Regex> = LazyLock::new(|| regex(r"^test (\S+) \.\.\. FAILED$"));
static TEST_BINARY: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"^\s*Running .*\((?:[^()]*/)?([A-Za-z0-9_]+)-[0-9a-f]{8,}(?:\.exe)?\)")
});
static TEST_RERUN: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^error: test failed, to rerun pass `([^`]*)`"));
static PANIC: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^thread '[^']*'(?: \(\d+\))? panicked at (.+?):(\d+):(\d+):?$"));
static BACKTICKED: LazyLock<Regex> = LazyLock::new(|| regex(r"`([^`]+)`"));
static GENERICS: LazyLock<Regex> = LazyLock::new(|| regex(r"<[^<>]*>"));

/// Phrases of a rustc headline that tell its subject's role, in match order.
const RUSTC_TAGS: &[(&str, &str)] = &[
    ("unlinked crate", "unlinked-crate"),
    ("undeclared crate or module", "undeclared-module"),
    ("undeclared type", "undeclared-type"),
    ("unresolved module", "unresolved-module"),
    ("unresolved import", "unresolved-import"),
    ("no method named", "no-method"),
    ("no field", "no-field"),
    ("no variant", "no-variant"),
    ("no function or associated item", "no-assoc-fn"),
    ("no associated item", "no-assoc"),
    ("cannot find value", "no-value"),
    ("cannot find function", "no-fn"),
    ("cannot find type", "no-type"),
    ("cannot find macro", "no-macro"),
    ("cannot find trait", "no-trait"),
    ("cannot find struct", "no-struct"),
    ("is private", "private"),
    ("not satisfied", "unsatisfied"),
];

/// The most names of a headline a key keeps, and their longest length.
const MAX_KEY_NAMES: usize = 2;
const MAX_KEY_NAME_CHARS: usize = 48;

/// A headline's backticked names, generics and references stripped:
/// `` no method named `push_str` found for struct `Vec<u8>` `` gives
/// `push_str`, `Vec`.
fn headline_names(headline: &str) -> Vec<String> {
    BACKTICKED
        .captures_iter(headline)
        .filter_map(|captures| {
            let mut name = captures[1].to_string();
            while GENERICS.is_match(&name) {
                name = GENERICS.replace_all(&name, "").into_owned();
            }
            let name = name
                .trim_start_matches('&')
                .trim_start_matches("mut ")
                .trim_start_matches("dyn ")
                .trim_start_matches("impl ")
                .split_whitespace()
                .collect::<String>();
            let name = name.trim_matches([':', ',']).to_string();
            (!name.is_empty() && name.chars().count() <= MAX_KEY_NAME_CHARS).then_some(name)
        })
        .take(MAX_KEY_NAMES)
        .collect()
}

/// `crates/<name>/...` names the crate; `None` for any other path.
fn crate_of_path(path: &str) -> Option<String> {
    let mut parts = path.split(['/', '\\']);
    while let Some(part) = parts.next() {
        if part == "crates" {
            return parts
                .next()
                .filter(|name| !name.is_empty())
                .map(str::to_string);
        }
    }
    None
}

/// The lines of the diagnostic starting at `start`: up to the next header,
/// blank line pair or summary.
fn diagnostic_block(lines: &[&str], start: usize) -> (String, usize) {
    let mut end = start + 1;
    while end < lines.len() && !DIAGNOSTIC_HEADER.is_match(lines[end]) {
        end += 1;
    }
    (lines[start..end].join("\n"), end)
}

/// rustc's `error[E....]` diagnostics, each only with its `-->` location
/// line (a printed message is not a compile). The key keeps the code, the
/// headline's subject and the crate: `rustc:E0433:unlinked-crate:chrono@pa-cli`.
pub(super) fn rustc_errors(output: &str) -> Vec<KeyedError> {
    let lines: Vec<&str> = output.lines().collect();
    // (code, headline, path, excerpt) until the crate is known.
    let mut pending: Vec<(String, String, String, String)> = Vec::new();
    let mut errors = Vec::new();
    let finish = |pending: &mut Vec<(String, String, String, String)>,
                  errors: &mut Vec<KeyedError>,
                  krate: Option<&str>| {
        for (code, headline, path, excerpt) in pending.drain(..) {
            let lowered = headline.to_lowercase();
            let mut key = format!("rustc:{code}");
            if let Some((_, tag)) = RUSTC_TAGS
                .iter()
                .find(|(phrase, _)| lowered.contains(phrase))
            {
                key.push(':');
                key.push_str(tag);
            }
            for name in headline_names(&headline) {
                key.push(':');
                key.push_str(&name);
            }
            if let Some(krate) = crate_of_path(&path).or_else(|| krate.map(str::to_string)) {
                key.push('@');
                key.push_str(&krate);
            }
            errors.push(KeyedError::new(
                key,
                kinds::CARGO_COMPILE,
                &excerpt,
                Some(path),
            ));
        }
    };
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if let Some(captures) = COULD_NOT_COMPILE.captures(line) {
            finish(&mut pending, &mut errors, Some(&captures[1]));
            index += 1;
            continue;
        }
        let Some(captures) = RUSTC_ERROR.captures(line) else {
            index += 1;
            continue;
        };
        let location = lines
            .iter()
            .skip(index + 1)
            .take(2)
            .find_map(|next| LOCATION.captures(next));
        let Some(location) = location else {
            index += 1;
            continue;
        };
        let (excerpt, end) = diagnostic_block(&lines, index);
        pending.push((
            captures[1].to_string(),
            captures[2].to_string(),
            location[1].to_string(),
            excerpt,
        ));
        index = end;
    }
    finish(&mut pending, &mut errors, None);
    errors
}

/// Clippy lints that failed the run (`error:` severity), keyed by lint
/// name from the help URL's `#lint` or the `-D clippy::lint` note:
/// `clippy:doc_markdown`.
pub(super) fn clippy_errors(output: &str) -> Vec<KeyedError> {
    let lines: Vec<&str> = output.lines().collect();
    let mut errors = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if !lines[index].starts_with("error: ") || COULD_NOT_COMPILE.is_match(lines[index]) {
            index += 1;
            continue;
        }
        let (block, end) = diagnostic_block(&lines, index);
        let lint = CLIPPY_URL
            .captures(&block)
            .map(|captures| captures[1].to_string())
            .or_else(|| {
                CLIPPY_LEVEL
                    .captures(&block)
                    .map(|captures| captures[1].replace('-', "_"))
            });
        if let Some(lint) = lint {
            let path = block
                .lines()
                .find_map(|line| LOCATION.captures(line))
                .map(|location| location[1].to_string());
            errors.push(KeyedError::new(
                format!("clippy:{lint}"),
                kinds::CARGO_CLIPPY,
                &block,
                path,
            ));
        }
        index = end;
    }
    errors
}

/// A `cargo fmt --check` / `rustfmt --check` diff: one `rustfmt:diff` key
/// per run, the first file's hunk as the excerpt.
pub(super) fn rustfmt_errors(output: &str) -> Vec<KeyedError> {
    let lines: Vec<&str> = output.lines().collect();
    let Some(start) = lines.iter().position(|line| RUSTFMT_DIFF.is_match(line)) else {
        return Vec::new();
    };
    let path = RUSTFMT_DIFF
        .captures(lines[start])
        .map(|captures| captures[1].to_string());
    let end = lines
        .iter()
        .skip(start + 1)
        .position(|line| RUSTFMT_DIFF.is_match(line))
        .map_or(lines.len(), |offset| start + 1 + offset);
    vec![KeyedError::new(
        "rustfmt:diff".to_string(),
        kinds::RUSTFMT,
        &lines[start..end].join("\n"),
        path,
    )]
}

/// The package a `--test`/`--lib` rerun hint names (`-p pa-core --lib`).
fn rerun_package(hint: &str) -> Option<String> {
    let mut words = hint.split_whitespace();
    while let Some(word) = words.next() {
        if word == "-p" || word == "--package" {
            return words.next().map(str::to_string);
        }
    }
    None
}

/// Failed cargo tests, one key per test: `cargo-test:pa-core:skills::registry::tests::name`.
/// The package comes from the rerun hint, else the test binary's name.
pub(super) fn cargo_test_errors(output: &str) -> Vec<KeyedError> {
    let lines: Vec<&str> = output.lines().collect();
    let mut binary: Option<String> = None;
    // (test, binary) until a rerun hint names the package.
    let mut pending: Vec<(String, Option<String>)> = Vec::new();
    let mut errors = Vec::new();
    let excerpt_of = |test: &str| -> (String, Option<String>) {
        let header = format!("---- {test} stdout ----");
        let Some(start) = lines.iter().position(|line| line.trim() == header) else {
            return (format!("test {test} ... FAILED"), None);
        };
        let end = lines
            .iter()
            .skip(start + 1)
            .position(|line| line.starts_with("---- ") || line.trim() == "failures:")
            .map_or(lines.len(), |offset| start + 1 + offset);
        let block = lines[start..end].join("\n");
        let path = block
            .lines()
            .find_map(|line| PANIC.captures(line.trim()))
            .map(|captures| captures[1].to_string());
        (block, path)
    };
    let mut finish = |pending: &mut Vec<(String, Option<String>)>, package: Option<String>| {
        for (test, binary) in pending.drain(..) {
            let package = package
                .clone()
                .or(binary)
                .unwrap_or_else(|| "unknown".to_string());
            let (excerpt, path) = excerpt_of(&test);
            errors.push(KeyedError::new(
                format!("cargo-test:{package}:{test}"),
                kinds::CARGO_TEST,
                &excerpt,
                path,
            ));
        }
    };
    for line in &lines {
        if let Some(captures) = TEST_BINARY.captures(line) {
            binary = Some(captures[1].replace('_', "-"));
        } else if let Some(captures) = TEST_FAILED.captures(line.trim_end()) {
            let test = captures[1].to_string();
            if !pending.iter().any(|(held, _)| *held == test) {
                pending.push((test, binary.clone()));
            }
        } else if let Some(captures) = TEST_RERUN.captures(line) {
            finish(&mut pending, rerun_package(&captures[1]));
        }
    }
    finish(&mut pending, None);
    errors
}

/// Programs that only filter or print what another command wrote.
const FILTERS: &[&str] = &[
    "tail", "head", "grep", "rg", "egrep", "fgrep", "sed", "awk", "tee", "less", "more", "cat",
    "sort", "uniq", "wc", "cut", "tr", "column", "jq", "xargs", "echo", "printf", "true",
];

static REGISTRY_CRATE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"/registry/src/[^/]+/([A-Za-z0-9_-]+?)-\d+\.\d+[^/]*/"));

/// A panic of a program that is not a test run, keyed by where it
/// panicked: `panic:pa-core:session_engine/mod.rs` for a workspace crate,
/// `panic:<crate>:<file>` for a registry crate, `panic:<program>:<file>`
/// otherwise (the program: the line's last command that is not a filter).
pub(super) fn panic_errors(output: &str, segments: &[Segment]) -> Vec<KeyedError> {
    let lines: Vec<&str> = output.lines().collect();
    let Some(index) = lines.iter().position(|line| PANIC.is_match(line.trim())) else {
        return Vec::new();
    };
    let Some(captures) = PANIC.captures(lines[index].trim()) else {
        return Vec::new();
    };
    let path = captures[1].replace('\\', "/");
    let program = segments
        .iter()
        .rev()
        .find(|segment| !FILTERS.contains(&segment.program.as_str()))
        .map_or_else(|| "unknown".to_string(), |segment| segment.program.clone());
    let file_in = |krate: &str| {
        path.split_once(&format!("{krate}/src/")).map_or_else(
            || super::basename(&path).to_string(),
            |(_, rest)| rest.to_string(),
        )
    };
    let (owner, file) = if let Some(krate) = crate_of_path(&path) {
        let file = file_in(&krate);
        (krate, file)
    } else if let Some(captures) = REGISTRY_CRATE.captures(&path) {
        let krate = captures[1].to_string();
        let rest = captures.get(0).map_or("", |found| &path[found.end()..]);
        let file = rest.strip_prefix("src/").unwrap_or(rest).to_string();
        (krate, file)
    } else {
        (program.clone(), super::basename(&path).to_string())
    };
    let excerpt = lines[index..lines.len().min(index + 4)].join("\n");
    vec![KeyedError::new(
        format!("panic:{owner}:{file}"),
        &format!("{}{program}", kinds::EXEC_PREFIX),
        &excerpt,
        Some(path),
    )]
}
