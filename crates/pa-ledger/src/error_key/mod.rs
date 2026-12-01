//! Error keys: the identity of a failure a command or a cell reported,
//! precise enough that one bug's occurrences group and two bugs' do not.
//!
//! A key is `tool:code[:detail]`: `rustc:E0433:unlinked-crate:chrono@pa-cli`,
//! `clippy:doc_markdown`, `cli:unlace:unknown-flag:--raw-image`,
//! `kernel:edit-stale:after-formatter`. Unlike the ledger's fingerprint
//! (which lowercases the message and folds quoted names), a key keeps the
//! error code, the crate, the lint, the flag and the API name, and drops
//! what changes from one run of the same bug to the next (paths, line
//! numbers, hashes). Python exceptions keep the fingerprint; the kernel's own
//! refusals and its misused APIs get a key as well.
//!
//! Each key carries the command kind that can show it gone (a later
//! `cargo clippy` for a clippy lint, a later cell calling `edit` for a
//! stale-read refusal), which is what an episode waits for.

mod kernel;
mod rust;
mod shell;

pub use kernel::{CellFacts, kernel_cell_errors, kernel_cell_kinds};

/// Longest excerpt kept with a key (characters).
pub const MAX_KEY_EXCERPT_CHARS: usize = 600;

/// One failure a run reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyedError {
    /// `tool:code[:detail]`.
    pub key: String,
    /// The command kind whose later clean run shows the key gone.
    pub kind: String,
    /// The error's own lines, at most [`MAX_KEY_EXCERPT_CHARS`].
    pub excerpt: String,
    /// The file the error points at, when it names one.
    pub path: Option<String>,
}

impl KeyedError {
    pub(crate) fn new(key: String, kind: &str, excerpt: &str, path: Option<String>) -> Self {
        Self {
            key,
            kind: kind.to_string(),
            excerpt: clip_chars(excerpt.trim(), MAX_KEY_EXCERPT_CHARS),
            path,
        }
    }
}

/// Command kinds: what a run compiled, tested, formatted or executed.
pub(crate) mod kinds {
    /// Anything that compiles Rust (`cargo check|build|clippy|test|run|doc`, `rustc`).
    pub const CARGO_COMPILE: &str = "cargo-compile";
    pub const CARGO_CLIPPY: &str = "cargo-clippy";
    pub const CARGO_TEST: &str = "cargo-test";
    /// `cargo fmt`, `rustfmt`.
    pub const RUSTFMT: &str = "rustfmt";
    pub const GIT_PUSH: &str = "git-push";
    /// A git command that resolves revisions or paths.
    pub const GIT_REV: &str = "git-rev";
    /// A git command that merges (merge, rebase, pull, cherry-pick, ...).
    pub const GIT_MERGE: &str = "git-merge";
    /// Every cell that ran.
    pub const KERNEL_CELL: &str = "kernel:cell";
    /// A cell that called the `edit` skill.
    pub const KERNEL_EDIT: &str = "kernel:edit";
    /// A cell that ran `bash()` commands.
    pub const KERNEL_BASH: &str = "kernel:bash";
    /// The prefix of a program's own kind: `exec:<program>`.
    pub const EXEC_PREFIX: &str = "exec:";
}

/// `text` cut to `max` characters.
pub(crate) fn clip_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text.to_string(),
    }
}

/// One simple command of a shell line: its program (basename) and the
/// words after it, wrappers and environment assignments removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Segment {
    pub program: String,
    pub args: Vec<String>,
}

impl Segment {
    /// The first argument that is not an option (a subcommand), skipping a
    /// `+toolchain` and the options listed as taking a value.
    pub(crate) fn subcommand(&self, valued_options: &[&str]) -> Option<&str> {
        let mut args = self.args.iter();
        while let Some(arg) = args.next() {
            if valued_options.contains(&arg.as_str()) {
                args.next();
                continue;
            }
            if arg.starts_with('-') || arg.starts_with('+') {
                continue;
            }
            return Some(arg);
        }
        None
    }
}

/// How the simple commands of a line are joined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Joiner {
    /// `&&`, or the line's start.
    And,
    /// `|`, `||`, `;`, `&` or a newline: the line's exit status no longer
    /// says whether every command before it succeeded.
    Other,
}

/// A shell line split into its simple commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellLine {
    pub segments: Vec<Segment>,
    /// Whether the exit status speaks for every command: a single command
    /// or an `&&` chain (no pipe, `||`, `;` or background job).
    pub exit_is_reliable: bool,
}

/// Programs that only run another command.
const WRAPPERS: &[&str] = &[
    "env", "time", "nice", "nohup", "command", "exec", "sudo", "doas", "stdbuf", "ionice",
];

/// Split `line` at the operators outside quotes; each piece is tokenized
/// like a shell would (quotes removed, `\` escapes kept literal).
pub(crate) fn parse_shell_line(line: &str) -> ShellLine {
    let mut segments: Vec<Segment> = Vec::new();
    let mut reliable = true;
    // An operator other than `&&` came after the first command.
    let mut other_joiner = false;
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();
    let mut finish = |words: &mut Vec<String>, segments: &mut Vec<Segment>, other_joiner: bool| {
        if let Some(segment) = segment_of(std::mem::take(words)) {
            if other_joiner && !segments.is_empty() {
                reliable = false;
            }
            segments.push(segment);
        }
    };
    while let Some(ch) = chars.next() {
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            } else if ch == '\\' && open == '"' {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            } else {
                word.push(ch);
            }
            continue;
        }
        let joiner = match ch {
            '\'' | '"' => {
                quote = Some(ch);
                in_word = true;
                continue;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    word.push(next);
                    in_word = true;
                }
                continue;
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                Some(Joiner::And)
            }
            '&' if matches!(chars.peek(), Some('>')) || word.ends_with(['>', '<']) => {
                // `&>file`, `2>&1`: a redirection, part of the word stream.
                word.push(ch);
                in_word = true;
                None
            }
            '|' => {
                // `||` and `|&` are one operator.
                if matches!(chars.peek(), Some('|' | '&')) {
                    chars.next();
                }
                Some(Joiner::Other)
            }
            ';' | '\n' | '&' => Some(Joiner::Other),
            ch if ch.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
                continue;
            }
            _ => {
                word.push(ch);
                in_word = true;
                None
            }
        };
        if let Some(joiner) = joiner {
            if in_word {
                words.push(std::mem::take(&mut word));
                in_word = false;
            }
            finish(&mut words, &mut segments, other_joiner);
            if joiner == Joiner::Other && !segments.is_empty() {
                other_joiner = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    finish(&mut words, &mut segments, other_joiner);
    ShellLine {
        segments,
        exit_is_reliable: reliable,
    }
}

/// The simple command in `words`: redirections, environment assignments,
/// wrappers and their options dropped; `None` for an empty one or a `cd`.
fn segment_of(words: Vec<String>) -> Option<Segment> {
    let mut words: Vec<String> = words
        .into_iter()
        .filter(|word| !is_redirection(word))
        .collect();
    loop {
        let first = words.first()?;
        if is_assignment(first) {
            words.remove(0);
            continue;
        }
        let program = basename(first);
        if WRAPPERS.contains(&program) {
            words.remove(0);
            while words
                .first()
                .is_some_and(|word| word.starts_with('-') || is_assignment(word))
            {
                words.remove(0);
            }
            continue;
        }
        if program == "timeout" {
            words.remove(0);
            while words.first().is_some_and(|word| word.starts_with('-')) {
                words.remove(0);
            }
            // The duration.
            if !words.is_empty() {
                words.remove(0);
            }
            continue;
        }
        break;
    }
    let program = basename(words.first()?).to_string();
    if matches!(
        program.as_str(),
        "cd" | "pushd" | "popd" | "export" | "set" | "source" | "."
    ) {
        return None;
    }
    Some(Segment {
        program,
        args: words.into_iter().skip(1).collect(),
    })
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            && !name.starts_with(|ch: char| ch.is_ascii_digit())
    })
}

fn is_redirection(word: &str) -> bool {
    let rest = word.trim_start_matches(|ch: char| ch.is_ascii_digit() || ch == '&');
    rest.starts_with('>') || rest.starts_with('<')
}

pub(crate) fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// The git options that take a value before the subcommand.
const GIT_VALUED_OPTIONS: &[&str] = &["-C", "-c", "--git-dir", "--work-tree", "--namespace"];

/// The kinds one simple command runs.
fn segment_kinds(segment: &Segment, kinds_out: &mut Vec<String>) {
    let mut push = |kind: &str| {
        if !kinds_out.iter().any(|held| held == kind) {
            kinds_out.push(kind.to_string());
        }
    };
    push(&format!("{}{}", kinds::EXEC_PREFIX, segment.program));
    match segment.program.as_str() {
        "cargo" => match segment.subcommand(&["--manifest-path", "--config", "-Z"]) {
            Some(
                "check" | "c" | "build" | "b" | "run" | "r" | "doc" | "d" | "install" | "rustc",
            ) => {
                push(kinds::CARGO_COMPILE);
            }
            Some("clippy") => {
                push(kinds::CARGO_COMPILE);
                push(kinds::CARGO_CLIPPY);
            }
            Some("test" | "t" | "nextest" | "bench") => {
                push(kinds::CARGO_COMPILE);
                push(kinds::CARGO_TEST);
            }
            Some("fmt") => push(kinds::RUSTFMT),
            _ => {}
        },
        "rustc" => push(kinds::CARGO_COMPILE),
        "clippy-driver" | "cargo-clippy" => {
            push(kinds::CARGO_COMPILE);
            push(kinds::CARGO_CLIPPY);
        }
        "rustfmt" => push(kinds::RUSTFMT),
        "git" => match segment.subcommand(GIT_VALUED_OPTIONS) {
            Some("push") => push(kinds::GIT_PUSH),
            Some("merge" | "rebase" | "pull" | "cherry-pick" | "revert" | "am" | "stash") => {
                push(kinds::GIT_MERGE);
                push(kinds::GIT_REV);
            }
            Some(_) => push(kinds::GIT_REV),
            None => {}
        },
        _ => {}
    }
}

/// The command kinds a shell line runs, in order, each once.
#[must_use]
pub fn command_kinds(command: &str) -> Vec<String> {
    let line = parse_shell_line(command);
    let mut out = Vec::new();
    for segment in &line.segments {
        segment_kinds(segment, &mut out);
    }
    out
}

/// Whether `command` runs a formatter that rewrites files in place
/// (`cargo fmt`, `rustfmt`, `ruff format`, `black`, `prettier`, ...), the
/// usual reason a file changed since the model read it.
#[must_use]
pub fn runs_formatter(command: &str) -> bool {
    parse_shell_line(command).segments.iter().any(|segment| {
        let sub = segment.subcommand(&[]);
        let checks = segment.args.iter().any(|arg| arg == "--check");
        !checks
            && match segment.program.as_str() {
                "cargo" => sub == Some("fmt"),
                "ruff" => sub == Some("format"),
                "rustfmt" | "black" | "prettier" | "gofmt" | "clang-format" | "biome"
                | "dprint" | "taplo" | "shfmt" | "isort" | "autopep8" => true,
                _ => false,
            }
    })
}

/// The failures one finished `bash()` command reported, read from its
/// output. A command whose exit status is reliable (one command or an `&&`
/// chain) and zero reported none; otherwise each tool's parser reads the
/// output only when the command ran that tool, so prose, a search's
/// matches and printed source code never count.
#[must_use]
pub fn command_errors(command: &str, exit_code: i64, output: &str) -> Vec<KeyedError> {
    let line = parse_shell_line(command);
    if exit_code == 0 && line.exit_is_reliable {
        return Vec::new();
    }
    let mut kinds = Vec::new();
    for segment in &line.segments {
        segment_kinds(segment, &mut kinds);
    }
    let has = |kind: &str| kinds.iter().any(|held| held == kind);
    let mut errors = Vec::new();
    if has(kinds::CARGO_COMPILE) {
        errors.extend(rust::rustc_errors(output));
    }
    if has(kinds::CARGO_CLIPPY) {
        errors.extend(rust::clippy_errors(output));
    }
    if has(kinds::RUSTFMT) {
        errors.extend(rust::rustfmt_errors(output));
    }
    if has(kinds::CARGO_TEST) {
        errors.extend(rust::cargo_test_errors(output));
    } else {
        errors.extend(rust::panic_errors(output, &line.segments));
    }
    if has(kinds::GIT_PUSH) || has(kinds::GIT_REV) || has(kinds::GIT_MERGE) {
        errors.extend(shell::git_errors(output, &kinds));
    }
    errors.extend(shell::command_not_found_errors(output, &line.segments));
    errors.extend(shell::unknown_flag_errors(output, &line.segments));
    let mut seen = std::collections::HashSet::new();
    errors.retain(|error| seen.insert(error.key.clone()));
    errors
}

#[cfg(test)]
mod tests;
