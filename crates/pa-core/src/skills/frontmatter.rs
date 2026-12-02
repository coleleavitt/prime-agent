//! YAML frontmatter parsing.

use serde_json::Value;

fn normalize_newlines(value: &str) -> String {
    value
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

fn extract_frontmatter(content: &str) -> (Option<String>, String) {
    let normalized = normalize_newlines(content);
    if !normalized.starts_with("---") {
        return (None, normalized);
    }
    let Some(end_index) = normalized[3..].find("\n---") else {
        return (None, normalized);
    };
    // end_index is relative to offset 3; the yaml block runs from offset 4 to the absolute close,
    // the body starts after "\n---" (4 chars from the find position). An EMPTY block (the close
    // follows the open, e.g. `---\n---`) is NO frontmatter on the TS side (`!yamlString`): fall
    // back to the whole document instead of slicing.
    let Some(yaml) = normalized.get(4..end_index + 3) else {
        return (None, normalized);
    };
    if yaml.is_empty() {
        return (None, normalized);
    }
    let body = normalized[end_index + 3 + 4..].trim().to_string();
    (Some(yaml.to_string()), body)
}

/// YAML 1.2 core resolution, as the TS `yaml` reader resolves frontmatter: only `true`/`false`
/// are booleans (YAML 1.1 `yes`/`no`/`on`/`off` stay strings) and `<<` is an ordinary key.
fn yaml_options() -> serde_saphyr::Options {
    let mut options = serde_saphyr::Options::default();
    options.strict_booleans = true;
    options.merge_keys = serde_saphyr::MergeKeyPolicy::AsOrdinary;
    options
}

fn parse_yaml(yaml: &str) -> Result<Value, serde_saphyr::Error> {
    serde_saphyr::from_str_with_options(yaml, yaml_options())
}

/// Claude Code's retry for frontmatter written for lenient parsers: a top-level `key: value`
/// whose unquoted value holds a YAML indicator (`: `, `#`, `{`, `>`, ...) is double-quoted, and
/// leading tabs become two spaces each. The Agent Skills client guide asks for the same fallback.
fn quote_plain_values(yaml: &str) -> String {
    const INDICATORS: &[char] = &[
        '{', '}', '[', ']', '*', '&', '#', '!', '|', '>', '%', '@', '`',
    ];
    yaml.split('\n')
        .map(|line| {
            let quoted = line.split_once(':').and_then(|(key, rest)| {
                let value = rest.trim_start();
                let is_key = !key.is_empty()
                    && key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphabetic() || byte == b'_' || byte == b'-');
                if !is_key || value.is_empty() || value.len() == rest.len() {
                    return None;
                }
                let already_quoted = (value.starts_with('"') && value.ends_with('"'))
                    || (value.starts_with('\'') && value.ends_with('\''));
                let flow_sequence = value.starts_with('[')
                    && value.ends_with(']')
                    && matches!(parse_yaml(value), Ok(Value::Array(_)));
                if already_quoted || flow_sequence {
                    return None;
                }
                (value.contains(INDICATORS) || value.contains(": ")).then(|| {
                    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
                    format!("{key}: \"{escaped}\"")
                })
            });
            let line = quoted.unwrap_or_else(|| line.to_string());
            let tabs = line.len() - line.trim_start_matches('\t').len();
            format!("{}{}", "  ".repeat(tabs), &line[tabs..])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parse `---` YAML frontmatter into a JSON object plus the body.
#[must_use]
pub fn parse_frontmatter(content: &str) -> (Value, String) {
    let (yaml_string, body) = extract_frontmatter(content);
    let Some(yaml_string) = yaml_string else {
        return (serde_json::Map::new().into(), body);
    };
    // A block that is not valid YAML even after quoting its plain values, or whose mapping keys
    // are not strings, is no frontmatter.
    let converted =
        match parse_yaml(&yaml_string).or_else(|_| parse_yaml(&quote_plain_values(&yaml_string))) {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::warn!(%error, "frontmatter is not valid YAML; read as no frontmatter");
                return (serde_json::Map::new().into(), body);
            }
        };
    let frontmatter = if converted.is_null() {
        serde_json::Map::new().into()
    } else {
        converted
    };
    (frontmatter, body)
}

/// The body with frontmatter stripped.
#[must_use]
pub fn strip_frontmatter(content: &str) -> String {
    parse_frontmatter(content).1
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::parse_frontmatter;

    #[test]
    fn an_unquoted_colon_in_a_value_still_parses() {
        let (frontmatter, body) = parse_frontmatter(
            "---\nname: effort-low\ndescription: Lower effort when the turn is mechanical: applying a pattern\neffort: low\n---\n\nBody",
        );
        assert_eq!(
            frontmatter,
            json!({
                "name": "effort-low",
                "description": "Lower effort when the turn is mechanical: applying a pattern",
                "effort": "low",
            })
        );
        assert_eq!(body, "Body");
    }

    #[test]
    fn the_retry_keeps_quoted_values_and_flow_lists() {
        let (frontmatter, _) = parse_frontmatter(
            "---\ndescription: Triggers: 'wt switch', #tag\ntitle: \"a: b\"\nallowed-tools: [Read, Bash]\n---\n",
        );
        assert_eq!(
            frontmatter,
            json!({
                "description": "Triggers: 'wt switch', #tag",
                "title": "a: b",
                "allowed-tools": ["Read", "Bash"],
            })
        );
    }
}
