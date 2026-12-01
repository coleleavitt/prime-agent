//! Parsers for git's failures, a missing program and a CLI's unknown
//! option.

use std::sync::LazyLock;

use regex::Regex;

use super::{KeyedError, Segment, kinds};

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern)
        .unwrap_or_else(|error| panic!("invalid built-in pattern {pattern}: {error}"))
}

static PUSH_REJECTED: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^\s*! \[(?:remote )?rejected\]\s+\S+ -> \S+ \(([^)]+)\)"));
static UNKNOWN_REVISION: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^fatal: (?:ambiguous argument '([^']*)': unknown revision or path not in the working tree|bad revision '([^']*)'|invalid reference: (\S+)|Needed a single revision)",
    )
});
static PATHSPEC: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^error: pathspec '([^']*)' did not match any file\(s\) known to git"));
static CONFLICT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^CONFLICT \(([^)]+)\): .*?(?:Merge conflict in|in) (\S+)"));
static NOT_FOUND: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^(?:(?:/\S*/)?(?:bash|sh|zsh|dash)(?:: line \d+)?: (?:\d+: )?)?([^\s:]+): (?:command )?not found$",
    )
});
static CLAP_UNEXPECTED: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^error: (?:unexpected argument|unrecognized subcommand|unknown option|unrecognized option|Found argument) '([^']+)'",
    )
});

/// A revision name worth keeping in a key: not a hash, not a path.
fn revision_detail(name: &str) -> Option<String> {
    let hex_like = name.len() >= 7 && name.chars().all(|ch| ch.is_ascii_hexdigit());
    let simple = name.chars().all(|ch| {
        ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '_' | '.' | '~' | '^' | '@')
    });
    (!name.is_empty() && !hex_like && simple && name.len() <= 64).then(|| name.to_string())
}

/// git's rejected push (`git:push-rejected:non-fast-forward`), unknown
/// revision (`git:unknown-revision[:<name>]`), unmatched pathspec and merge
/// conflict (`git:merge-conflict:<path>`).
pub(super) fn git_errors(output: &str, command_kinds: &[String]) -> Vec<KeyedError> {
    let has = |kind: &str| command_kinds.iter().any(|held| held == kind);
    let mut errors = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim_end();
        if has(kinds::GIT_PUSH)
            && let Some(captures) = PUSH_REJECTED.captures(trimmed)
        {
            let reason = captures[1].trim().replace(' ', "-");
            errors.push(KeyedError::new(
                format!("git:push-rejected:{reason}"),
                kinds::GIT_PUSH,
                trimmed,
                None,
            ));
        } else if has(kinds::GIT_REV)
            && let Some(captures) = UNKNOWN_REVISION.captures(trimmed)
        {
            let name = captures
                .get(1)
                .or_else(|| captures.get(2))
                .or_else(|| captures.get(3))
                .and_then(|name| revision_detail(name.as_str()));
            let key = match name {
                Some(name) => format!("git:unknown-revision:{name}"),
                None => "git:unknown-revision".to_string(),
            };
            errors.push(KeyedError::new(key, kinds::GIT_REV, trimmed, None));
        } else if has(kinds::GIT_REV)
            && let Some(captures) = PATHSPEC.captures(trimmed)
        {
            let key = match revision_detail(&captures[1]) {
                Some(name) => format!("git:unknown-pathspec:{name}"),
                None => "git:unknown-pathspec".to_string(),
            };
            errors.push(KeyedError::new(key, kinds::GIT_REV, trimmed, None));
        } else if has(kinds::GIT_MERGE)
            && let Some(captures) = CONFLICT.captures(trimmed)
        {
            let path = captures[2].to_string();
            errors.push(KeyedError::new(
                format!("git:merge-conflict:{path}"),
                kinds::GIT_MERGE,
                trimmed,
                Some(path),
            ));
        }
    }
    errors
}

/// A program the shell could not find (`bash: line 1: foo: command not
/// found`), only when the command itself runs it: `shell:command-not-found:foo`.
pub(super) fn command_not_found_errors(output: &str, segments: &[Segment]) -> Vec<KeyedError> {
    output
        .lines()
        .filter_map(|line| {
            let captures = NOT_FOUND.captures(line.trim_end())?;
            let program = super::basename(&captures[1]).to_string();
            segments
                .iter()
                .any(|segment| segment.program == program)
                .then(|| {
                    KeyedError::new(
                        format!("shell:command-not-found:{program}"),
                        &format!("{}{program}", kinds::EXEC_PREFIX),
                        line,
                        None,
                    )
                })
        })
        .collect()
}

/// A CLI's refusal of an option or subcommand the command passed it (clap's
/// `error: unexpected argument '--raw-image' found`):
/// `cli:<program>:unknown-flag:--raw-image`.
pub(super) fn unknown_flag_errors(output: &str, segments: &[Segment]) -> Vec<KeyedError> {
    output
        .lines()
        .filter_map(|line| {
            let captures = CLAP_UNEXPECTED.captures(line.trim_end())?;
            let argument = captures[1].to_string();
            let segment = segments.iter().find(|segment| {
                segment
                    .args
                    .iter()
                    .any(|arg| arg == &argument || arg.starts_with(&format!("{argument}=")))
            })?;
            let what = if argument.starts_with('-') {
                "unknown-flag"
            } else {
                "unknown-subcommand"
            };
            Some(KeyedError::new(
                format!("cli:{}:{what}:{argument}", segment.program),
                &format!("{}{}", kinds::EXEC_PREFIX, segment.program),
                line,
                None,
            ))
        })
        .collect()
}
