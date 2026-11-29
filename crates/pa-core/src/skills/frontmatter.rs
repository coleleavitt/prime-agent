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

/// Parse `---` YAML frontmatter into a JSON object plus the body.
#[must_use]
pub fn parse_frontmatter(content: &str) -> (Value, String) {
    let (yaml_string, body) = extract_frontmatter(content);
    let Some(yaml_string) = yaml_string else {
        return (serde_json::Map::new().into(), body);
    };
    // A block that is not valid YAML, or whose mapping keys are not strings, is no frontmatter.
    let converted: Value = match serde_saphyr::from_str_with_options(&yaml_string, yaml_options()) {
        Ok(parsed) => parsed,
        Err(_) => return (serde_json::Map::new().into(), body),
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
