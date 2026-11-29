//! Claude Code's environment-variable expansion in MCP server configs:
//! `${VAR}` and `${VAR:-default}`, where `VAR` is `[A-Za-z_][A-Za-z0-9_]*`
//! and a default runs to the first `}`. A set variable expands to its value
//! (an empty value included); an unset one takes its default, or stays as
//! written and is reported missing. Anything else (`$VAR`, `${1}`, an
//! unclosed `${`) is literal text.

/// One expanded string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expansion {
    pub text: String,
    /// Referenced variables that are unset and have no default, in order of
    /// first reference.
    pub missing: Vec<String>,
    /// Referenced variables read as empty because they never expand toward
    /// this destination (a provider credential in a remote server's URL or
    /// headers).
    pub blanked: Vec<String>,
}

/// One `${...}` reference at the start of `text`: the variable, its
/// default, and the reference's length in bytes.
fn reference(text: &str) -> Option<(&str, Option<&str>, usize)> {
    let body = text.strip_prefix("${")?;
    let name_len = body
        .char_indices()
        .take_while(|(index, char)| {
            char.is_ascii_alphabetic() || *char == '_' || (*index > 0 && char.is_ascii_digit())
        })
        .count();
    if name_len == 0 {
        return None;
    }
    let (name, rest) = body.split_at(name_len);
    if let Some(after) = rest.strip_prefix('}') {
        return Some((name, None, text.len() - after.len()));
    }
    let default_and_rest = rest.strip_prefix(":-")?;
    let close = default_and_rest.find('}')?;
    let default = &default_and_rest[..close];
    let consumed = text.len() - default_and_rest.len() + close + 1;
    Some((name, Some(default), consumed))
}

/// Expand the `${VAR}` / `${VAR:-default}` references in `text`. `lookup`
/// reads a variable; `blank` names the variables that read as empty
/// whatever their value (and win over a default).
pub fn expand_env_vars(
    text: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
    blank: &dyn Fn(&str) -> bool,
) -> Expansion {
    let mut expanded = String::with_capacity(text.len());
    let mut missing: Vec<String> = Vec::new();
    let mut blanked: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        expanded.push_str(&rest[..start]);
        let candidate = &rest[start..];
        let Some((name, default, consumed)) = reference(candidate) else {
            expanded.push_str("${");
            rest = &candidate[2..];
            continue;
        };
        if blank(name) {
            if !blanked.iter().any(|known| known == name) {
                blanked.push(name.to_string());
            }
        } else if let Some(value) = lookup(name) {
            expanded.push_str(&value);
        } else if let Some(default) = default {
            expanded.push_str(default);
        } else {
            if !missing.iter().any(|known| known == name) {
                missing.push(name.to_string());
            }
            expanded.push_str(&candidate[..consumed]);
        }
        rest = &candidate[consumed..];
    }
    expanded.push_str(rest);
    Expansion {
        text: expanded,
        missing,
        blanked,
    }
}
