//! Bash rule content, Claude Code's three kinds (`Dxe`): a legacy prefix
//! (`npm run test:*`: the command is the prefix or starts with it and a
//! space), a wildcard (an unescaped `*` matches any run of characters; a
//! single trailing ` *` also matches the bare command, so `git status *`
//! covers `git status`), or an exact command. Matching normalizes runs of
//! spaces and tabs, like Claude Code's.

use regex::Regex;

use crate::rule::{has_unescaped_star, legacy_prefix};

/// One Bash rule's content, compiled.
#[derive(Debug, Clone)]
pub enum BashPattern {
    Exact(String),
    Prefix(String),
    Wildcard { pattern: String, regex: Regex },
}

/// Runs of spaces and tabs as one space.
fn normalize_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for ch in text.chars() {
        if ch == ' ' || ch == '\t' {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(ch);
            in_run = false;
        }
    }
    out
}

/// A pattern piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Piece {
    Literal(char),
    Star,
}

/// Compile a wildcard pattern the way Claude Code's `oZ` does: `\*` is a
/// literal star and `\\` a literal backslash; `*` matches anything
/// (newlines included); `/**/` also matches `/`; a pattern whose only star
/// is a trailing ` *` also matches without the space and the rest.
fn wildcard_regex(pattern: &str) -> Option<Regex> {
    if pattern.contains('\0') {
        return None;
    }
    let normalized = normalize_whitespace(pattern.trim());
    let chars: Vec<char> = normalized.chars().collect();
    let mut pieces = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' && index + 1 < chars.len() && matches!(chars[index + 1], '*' | '\\') {
            pieces.push(Piece::Literal(chars[index + 1]));
            index += 2;
            continue;
        }
        pieces.push(if ch == '*' {
            Piece::Star
        } else {
            Piece::Literal(ch)
        });
        index += 1;
    }
    let stars = pieces.iter().filter(|piece| **piece == Piece::Star).count();
    let mut regex = String::from("(?s)^");
    let mut index = 0;
    while index < pieces.len() {
        // `/**/` (repeated): any run of directories, or none.
        if pieces[index] == Piece::Literal('/') {
            let mut end = index + 1;
            while pieces.get(end) == Some(&Piece::Star)
                && pieces.get(end + 1) == Some(&Piece::Star)
                && pieces.get(end + 2) == Some(&Piece::Literal('/'))
            {
                end += 3;
            }
            if end > index + 1 {
                regex.push_str("/(?:.*/)?");
                index = end;
                continue;
            }
        }
        let trailing_space_star = stars == 1
            && index + 2 == pieces.len()
            && pieces[index] == Piece::Literal(' ')
            && pieces[index + 1] == Piece::Star;
        if trailing_space_star {
            regex.push_str("( .*)?");
            break;
        }
        match pieces[index] {
            Piece::Star => regex.push_str(".*"),
            Piece::Literal(ch) => regex.push_str(&regex::escape(&ch.to_string())),
        }
        index += 1;
    }
    regex.push('$');
    Regex::new(&regex).ok()
}

impl BashPattern {
    /// Compile a Bash rule's content.
    #[must_use]
    pub fn new(content: &str) -> Self {
        if let Some(prefix) = legacy_prefix(content) {
            return BashPattern::Prefix(prefix.to_string());
        }
        if has_unescaped_star(content)
            && let Some(regex) = wildcard_regex(content)
        {
            return BashPattern::Wildcard {
                pattern: content.to_string(),
                regex,
            };
        }
        BashPattern::Exact(content.to_string())
    }

    /// Whether the pattern matches one simple command's text. `xargs`
    /// widens it to the command run through `xargs` (Claude Code does for
    /// prefixes always, for wildcards on deny and ask rules).
    #[must_use]
    pub fn matches(&self, command: &str, xargs: bool) -> bool {
        match self {
            BashPattern::Exact(exact) => exact == command,
            BashPattern::Prefix(prefix) => {
                let prefix = normalize_whitespace(prefix);
                let command = normalize_whitespace(command);
                let starts =
                    |with: &str| command == with || command.starts_with(&format!("{with} "));
                starts(&prefix) || starts(&format!("xargs {prefix}"))
            }
            BashPattern::Wildcard { pattern, regex } => {
                let command = normalize_whitespace(command);
                if regex.is_match(&command) {
                    return true;
                }
                xargs
                    && wildcard_regex(&format!("xargs {pattern}"))
                        .is_some_and(|regex| regex.is_match(&command))
            }
        }
    }

    /// Whether the pattern may approve a part of a compound command (an
    /// exact pattern names a whole command line).
    #[must_use]
    pub fn is_exact(&self) -> bool {
        matches!(self, BashPattern::Exact(_))
    }
}
