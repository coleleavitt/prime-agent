//! Running one rule over one document: tree-sitter matches filtered by the
//! `where` predicates, or regex matches.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use tree_sitter::{Node, Query, QueryCursor, StreamingIterator};

use crate::lang::{Document, Language, line_col};
use crate::rule::{Enclosing, Pattern, PatternKind, QueryPattern, ROOT_CAPTURE, Rule, Where};

/// The most matches one pattern may report in one document (a runaway
/// query on a huge file stops there).
const MAX_MATCHES_PER_PATTERN: usize = 5_000;

/// One place a rule matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hit {
    /// 1-based.
    pub(crate) line: usize,
    /// 1-based, in characters.
    pub(crate) column: usize,
    /// The last line the matched node spans.
    pub(crate) end_line: usize,
    /// The rule's message with its `{capture}` names expanded.
    pub(crate) message: String,
    /// The matched text with whitespace collapsed (the baseline
    /// fingerprint's input).
    pub(crate) snippet: String,
}

/// Every hit of `rule` in `document`, in source order, one per matched
/// location.
pub(crate) fn run(rule: &Rule, document: &Document<'_>) -> Vec<Hit> {
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    for pattern in &rule.patterns {
        for hit in run_pattern(rule, pattern, document) {
            if seen.insert((hit.line, hit.column, hit.end_line)) {
                hits.push(hit);
            }
        }
    }
    hits.sort_by_key(|hit| (hit.line, hit.column));
    hits
}

fn run_pattern(rule: &Rule, pattern: &Pattern, document: &Document<'_>) -> Vec<Hit> {
    match &pattern.kind {
        PatternKind::Regex(regex) => regex_hits(rule, regex, document.text),
        PatternKind::Builtin(key) => crate::builtin::run(key, document)
            .into_iter()
            .map(|(line, message)| {
                let snippet = document
                    .text
                    .lines()
                    .nth(line.saturating_sub(1))
                    .map(collapse)
                    .unwrap_or_default();
                Hit {
                    line,
                    column: 1,
                    end_line: line,
                    message,
                    snippet,
                }
            })
            .collect(),
        PatternKind::Query(query) => {
            if document.language != Some(query.language) {
                return Vec::new();
            }
            let Some(tree) = &document.tree else {
                return Vec::new();
            };
            query_hits(rule, query, &pattern.wheres, tree.root_node(), document)
        }
    }
}

fn regex_hits(rule: &Rule, regex: &Regex, text: &str) -> Vec<Hit> {
    regex
        .find_iter(text)
        .take(MAX_MATCHES_PER_PATTERN)
        .map(|found| {
            let (line, column) = line_col(text, found.start());
            let (end_line, _) = line_col(text, found.end());
            Hit {
                line,
                column,
                end_line,
                message: rule.message.clone(),
                snippet: collapse(found.as_str()),
            }
        })
        .collect()
}

fn node_text<'a>(node: Node<'_>, text: &'a str) -> &'a str {
    text.get(node.byte_range()).unwrap_or_default()
}

/// Whitespace collapsed to single spaces, at most 4 KiB.
fn collapse(text: &str) -> String {
    let mut collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() > 4096 {
        let mut end = 4096;
        while !collapsed.is_char_boundary(end) {
            end -= 1;
        }
        collapsed.truncate(end);
    }
    collapsed
}

/// The ranges of an `inside` query's matched roots, computed once per
/// document.
struct InsideRanges<'w> {
    query: &'w Query,
    ranges: Option<Vec<Range<usize>>>,
}

fn query_hits(
    rule: &Rule,
    pattern: &QueryPattern,
    wheres: &[Where],
    root: Node<'_>,
    document: &Document<'_>,
) -> Vec<Hit> {
    let text = document.text;
    let mut insides: Vec<InsideRanges<'_>> = wheres
        .iter()
        .filter_map(|predicate| match predicate {
            Where::Inside { query, .. } => Some(InsideRanges {
                query,
                ranges: None,
            }),
            Where::Capture { .. } | Where::EnclosingFunction(_) => None,
        })
        .collect();
    let names = pattern.query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&pattern.query, root, text.as_bytes());
    let mut hits = Vec::new();
    while let Some(found) = matches.next() {
        if hits.len() >= MAX_MATCHES_PER_PATTERN {
            break;
        }
        let captures = found.captures();
        let Some(at) = (match pattern.at {
            Some(index) => found.nodes_for_capture_index(index).next(),
            None => captures
                .iter()
                .map(|capture| capture.node)
                .max_by_key(|node| node.byte_range().len()),
        }) else {
            continue;
        };
        let capture_text = |index: u32| {
            found
                .nodes_for_capture_index(index)
                .next()
                .map(|node| node_text(node, text))
        };
        let mut inside_index = 0;
        let mut accepted = true;
        for predicate in wheres {
            let holds = match predicate {
                Where::Capture {
                    index,
                    regex,
                    negate,
                } => {
                    let text_matches =
                        capture_text(*index).is_some_and(|value| regex.is_match(value));
                    text_matches != *negate
                }
                Where::EnclosingFunction(enclosing) => {
                    enclosing_holds(enclosing, at, pattern.language, document)
                }
                Where::Inside { negate, .. } => {
                    let inside = &mut insides[inside_index];
                    inside_index += 1;
                    let ranges = inside
                        .ranges
                        .get_or_insert_with(|| root_ranges(inside.query, root, text));
                    let within = ranges
                        .iter()
                        .any(|range| range.start <= at.start_byte() && at.end_byte() <= range.end);
                    within != *negate
                }
            };
            if !holds {
                accepted = false;
                break;
            }
        }
        if !accepted {
            continue;
        }
        let mut message = rule.message.clone();
        for capture in captures {
            let name = names[capture.index as usize];
            let placeholder = format!("{{{name}}}");
            if message.contains(&placeholder) {
                let value = node_text(capture.node, text);
                let first = value.lines().next().unwrap_or_default().trim();
                let shown: String = first.chars().take(80).collect();
                message = message.replace(&placeholder, &shown);
            }
        }
        let (line, column) = line_col(text, at.start_byte());
        hits.push(Hit {
            line,
            column,
            end_line: at.end_position().row + 1,
            message,
            snippet: collapse(node_text(at, text)),
        });
    }
    hits
}

fn root_ranges(query: &Query, root: Node<'_>, text: &str) -> Vec<Range<usize>> {
    let Some(index) = query.capture_index_for_name(ROOT_CAPTURE) else {
        return Vec::new();
    };
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, root, text.as_bytes());
    let mut ranges = Vec::new();
    while let Some(found) = matches.next() {
        ranges.extend(
            found
                .nodes_for_capture_index(index)
                .map(|node| node.byte_range()),
        );
    }
    ranges
}

/// The function around `node` (the nearest of the language's function
/// kinds).
fn enclosing_function(node: Node<'_>, language: Language) -> Option<Node<'_>> {
    let kinds = language.function_kinds();
    let mut current = node.parent();
    while let Some(candidate) = current {
        if kinds.contains(&candidate.kind()) {
            return Some(candidate);
        }
        current = candidate.parent();
    }
    None
}

fn enclosing_holds(
    enclosing: &Enclosing,
    at: Node<'_>,
    language: Language,
    document: &Document<'_>,
) -> bool {
    let Some(function) = enclosing_function(at, language) else {
        return false;
    };
    let text = document.text;
    if let Some(expected) = enclosing.is_test
        && is_test_function(function, language, document) != expected
    {
        return false;
    }
    if enclosing.calls.is_some() || enclosing.calls_not.is_some() {
        let callees = callees(function, language, text);
        if let Some(calls) = &enclosing.calls
            && !callees.iter().any(|callee| calls.is_match(callee))
        {
            return false;
        }
        if let Some(calls_not) = &enclosing.calls_not
            && callees.iter().any(|callee| calls_not.is_match(callee))
        {
            return false;
        }
    }
    if let Some(query) = &enclosing.contains
        && !query_matches_in(query, function, text)
    {
        return false;
    }
    if let Some(query) = &enclosing.contains_not
        && query_matches_in(query, function, text)
    {
        return false;
    }
    true
}

fn query_matches_in(query: &Query, node: Node<'_>, text: &str) -> bool {
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, node, text.as_bytes());
    matches.next().is_some()
}

/// The text of everything `function` calls (the callee expression of each
/// call, a macro's name).
fn callees(function: Node<'_>, language: Language, text: &str) -> Vec<String> {
    let kinds = language.call_kinds();
    let mut found = Vec::new();
    let mut stack = vec![function];
    while let Some(node) = stack.pop() {
        if let Some((_, field)) = kinds.iter().find(|(kind, _)| *kind == node.kind())
            && let Some(callee) = node.child_by_field_name(field)
        {
            found.push(node_text(callee, text).to_string());
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    found
}

/// The attribute items (and comments between them) right before `node`.
fn preceding_attributes<'a>(node: Node<'_>, text: &'a str) -> Vec<&'a str> {
    let mut attributes = Vec::new();
    let mut current = node.prev_named_sibling();
    while let Some(sibling) = current {
        match sibling.kind() {
            "attribute_item" => attributes.push(node_text(sibling, text)),
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        current = sibling.prev_named_sibling();
    }
    attributes
}

/// A `#[test]`-family attribute (`#[test]`, `#[tokio::test(...)]`,
/// `#[rstest]`, `#[test_case(..)]`).
static TEST_ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^#\[\s*(\w+::)*(test|rstest|test_case)\b").expect("a constant, valid regex")
});

/// Whether `function` is test code: the document is a test file, or (Rust)
/// it carries a `#[test]`-family attribute or sits in a `#[cfg(test)]`
/// module, or (Python) it is a `test*` function or a `Test*` class's
/// method.
fn is_test_function(function: Node<'_>, language: Language, document: &Document<'_>) -> bool {
    if document.test_file {
        return true;
    }
    let text = document.text;
    match language {
        Language::Rust => {
            if preceding_attributes(function, text)
                .iter()
                .any(|attribute| TEST_ATTRIBUTE.is_match(attribute))
            {
                return true;
            }
            let mut current = function.parent();
            while let Some(node) = current {
                if node.kind() == "mod_item"
                    && preceding_attributes(node, text).iter().any(|attribute| {
                        attribute.contains("cfg(test)") || attribute.contains("cfg(all(test")
                    })
                {
                    return true;
                }
                current = node.parent();
            }
            false
        }
        Language::Python => {
            let named = |node: Node<'_>| {
                node.child_by_field_name("name")
                    .map(|name| node_text(name, text))
                    .unwrap_or_default()
                    .to_string()
            };
            if named(function).starts_with("test") {
                return true;
            }
            let mut current = function.parent();
            while let Some(node) = current {
                if node.kind() == "class_definition" && named(node).starts_with("Test") {
                    return true;
                }
                current = node.parent();
            }
            false
        }
        Language::Typescript | Language::Tsx | Language::Bash => false,
    }
}
