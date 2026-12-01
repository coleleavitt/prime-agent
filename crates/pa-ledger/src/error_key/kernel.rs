//! Keys for the kernel's own refusals and its misused APIs, read from a
//! cell's raised exception (never from what the cell printed): the edit
//! skill's stale-read refusal, the `bash()` guards' and the cell checks'
//! `*RefusalError`s, the rule store's refusals, and the runtime names a cell
//! called wrongly (`agent_observe.observe`, `await` on a `BashResult`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{KeyedError, kinds};

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern)
        .unwrap_or_else(|error| panic!("invalid built-in pattern {pattern}: {error}"))
}

/// The edit skill's refusal of a file that changed since the model read it
/// (`rlm/file_access.py` `MODIFIED_SINCE_READ_MESSAGE`).
const MODIFIED_SINCE_READ: &str = "File has been modified since read";
/// The edit skill's refusal of a file the model never read.
const NOT_READ: &str = "File has not been read yet";
/// How the rule store's refusal begins (`pa-rules` `refusal_text`).
const RULES_REFUSAL: &str = "Refused by the project's rules:";
/// How a refusal for an override without a reason begins.
const RULES_OVERRIDE_REFUSAL: &str = "Refused by the rules:";

/// Module-level names the kernel pre-imports.
const RUNTIME_NAMES: &[&str] = &[
    "rlm",
    "agent_observe",
    "agent_message",
    "tasks",
    "compact",
    "ctx",
    "edit",
    "attach_image",
    "present_artifact",
    "brain",
    "goal",
    "computer_use",
    "system_router",
    "mcp",
    "bash",
];
/// The runtime's result and handle types.
const RUNTIME_TYPES: &[&str] = &[
    "BashResult",
    "BashHandle",
    "RLMSubagent",
    "RLMSpawnHandle",
    "RLMAgent",
    "RLMMessage",
    "RLMChildResult",
    "RLMModel",
    "RLMPathWatch",
    "LspResult",
    "WebSearchResult",
    "WebFetchResult",
];

static RULE_FINDING: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^- \S+:\d+:\d+ ([A-Za-z0-9_.-]+) "));
static MODULE_ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^module '([\w.]+)' has no attribute '(\w+)'"));
static OBJECT_ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^'(\w+)' object has no attribute '(\w+)'"));
static UNEXPECTED_KEYWORD: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^([\w.]+)\(\) got an unexpected keyword argument '(\w+)'"));
static POSITIONAL: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^([\w.]+)\(\) (?:takes .* positional arguments? but .* given|missing \d+ required (?:positional|keyword-only) arguments?)",
    )
});
static NOT_AWAITABLE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^object (\w+) can't be used in 'await' expression"));
static EDIT_CALL: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\bedit(?:\.(?:run|write|notebook_edit))?\s*\("));
static BASH_CALL: LazyLock<Regex> = LazyLock::new(|| regex(r"\bbash\s*\("));
static OUTPUT_CALLED: LazyLock<Regex> = LazyLock::new(|| regex(r"\.output\(\)"));
static FRAME: LazyLock<Regex> = LazyLock::new(|| regex(r#"File "([^"]+)", line \d+"#));
static EXTRACTED_RUNTIME: LazyLock<Regex> = LazyLock::new(|| regex(r"/runtime/[0-9a-f]{8,}/(.+)$"));

/// Exception classes that mean a bug in the code that raised them (not a
/// refusal, a bad input the code reported, or the environment).
const BUG_CLASSES: &[&str] = &[
    "TypeError",
    "AttributeError",
    "KeyError",
    "IndexError",
    "NameError",
    "UnboundLocalError",
    "AssertionError",
    "ZeroDivisionError",
    "RecursionError",
];

/// What a finished cell left for the key extractor.
#[derive(Debug, Clone, Copy)]
pub struct CellFacts<'a> {
    /// The cell's source.
    pub code: &'a str,
    /// The tool result's details (`status`, `error`, ...); `Null` when none.
    pub details: &'a Value,
    /// The text the model sees.
    pub text: &'a str,
    pub is_error: bool,
    /// Whether this cell or the one before it ran a formatter.
    pub after_formatter: bool,
    /// Whether the cell's `bash()` commands ran.
    pub ran_bash: bool,
}

impl CellFacts<'_> {
    /// The cell ran (it was not refused before it started, and the kernel
    /// did not die).
    fn executed(&self) -> bool {
        matches!(
            self.details.get("status").and_then(Value::as_str),
            Some("ok" | "error" | "aborted")
        ) && self.details.get("kernelCrashed").is_none()
    }

    /// The exception the cell itself raised: `(ename, evalue)`.
    fn raised(&self) -> Option<(&str, &str)> {
        let error = self.details.get("error")?;
        Some((
            error.get("ename")?.as_str()?,
            error.get("evalue")?.as_str()?,
        ))
    }
}

/// The kinds a finished cell ran: every executed cell, a cell that called
/// `edit`, a cell whose `bash()` commands ran.
#[must_use]
pub fn kernel_cell_kinds(facts: &CellFacts<'_>) -> Vec<String> {
    let mut out = Vec::new();
    if facts.executed() {
        out.push(kinds::KERNEL_CELL.to_string());
        if EDIT_CALL.is_match(facts.code) {
            out.push(kinds::KERNEL_EDIT.to_string());
        }
        if facts.ran_bash || BASH_CALL.is_match(facts.code) {
            out.push(kinds::KERNEL_BASH.to_string());
        }
    }
    out
}

/// `SleepRefusalError` -> `sleep`, `PrivilegeEscalationRefusalError` ->
/// `privilege-escalation`.
fn refusal_name(ename: &str) -> Option<String> {
    let stem = ename.rsplit('.').next()?.strip_suffix("RefusalError")?;
    let mut out = String::new();
    for (index, ch) in stem.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if index > 0 {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn rule_errors(message: &str) -> Vec<KeyedError> {
    if !message.trim_start().starts_with(RULES_REFUSAL) {
        return Vec::new();
    }
    message
        .lines()
        .filter_map(|line| RULE_FINDING.captures(line.trim()))
        .map(|captures| {
            KeyedError::new(
                format!("kernel:rule:{}", &captures[1]),
                kinds::KERNEL_CELL,
                message,
                None,
            )
        })
        .collect()
}

/// The runtime name a cell called with `func()` as written in its code
/// (`agent_observe.recent_messages(`), when it is one.
fn runtime_owner(code: &str, func: &str) -> Option<String> {
    let short = func.rsplit('.').next().unwrap_or(func);
    if RUNTIME_NAMES.contains(&short) && code.contains(&format!("{short}(")) {
        return Some(short.to_string());
    }
    RUNTIME_NAMES
        .iter()
        .find(|name| {
            let call = Regex::new(&format!(r"\b{name}(?:\.\w+)*\.{short}\s*\(")).ok();
            call.is_some_and(|call| call.is_match(code))
        })
        .map(|name| format!("{name}.{short}"))
}

fn api_error(ename: &str, evalue: &str, code: &str) -> Option<String> {
    match ename {
        "AttributeError" => {
            if let Some(captures) = MODULE_ATTRIBUTE.captures(evalue) {
                let module = captures[1].rsplit('.').next().unwrap_or(&captures[1]);
                return RUNTIME_NAMES
                    .contains(&module)
                    .then(|| format!("kernel:api:{module}.{}", &captures[2]));
            }
            let captures = OBJECT_ATTRIBUTE.captures(evalue)?;
            RUNTIME_TYPES
                .contains(&&captures[1])
                .then(|| format!("kernel:api:{}.{}", &captures[1], &captures[2]))
        }
        "TypeError" => {
            if let Some(captures) = NOT_AWAITABLE.captures(evalue) {
                return RUNTIME_TYPES
                    .contains(&&captures[1])
                    .then(|| format!("kernel:api:await:{}", &captures[1]));
            }
            if let Some(captures) = UNEXPECTED_KEYWORD.captures(evalue) {
                let owner = runtime_owner(code, &captures[1])?;
                return Some(format!(
                    "kernel:api:{owner}:unexpected-keyword:{}",
                    &captures[2]
                ));
            }
            if let Some(captures) = POSITIONAL.captures(evalue) {
                let owner = runtime_owner(code, &captures[1])?;
                return Some(format!("kernel:api:{owner}:arguments"));
            }
            (evalue.starts_with("'str' object is not callable") && OUTPUT_CALLED.is_match(code))
                .then(|| "kernel:api:BashResult.output:called".to_string())
        }
        _ => None,
    }
}

/// The runtime file (`rlm/bash.py`, `skills/edit/src/edit/__init__.py`) a
/// traceback path lies in: the checkout's `prime-agent-runtime/src` or the
/// extracted `<agent dir>/runtime/<hash>/`.
fn runtime_file(path: &str) -> Option<String> {
    const SOURCE: &str = "prime-agent-runtime/src/";
    if let Some(index) = path.find(SOURCE) {
        return Some(path[index + SOURCE.len()..].to_string());
    }
    let relative = EXTRACTED_RUNTIME.captures(path)?[1].to_string();
    Some(
        relative
            .strip_prefix(SOURCE)
            .map_or_else(|| relative.clone(), str::to_string),
    )
}

/// A programming error raised inside the runtime's own code (its last
/// traceback frame is there): `kernel:raised:KeyError@rlm/bash.py`.
fn runtime_bug(ename: &str, details: &Value) -> Option<String> {
    let class = ename.rsplit('.').next().unwrap_or(ename);
    if !BUG_CLASSES.contains(&class) {
        return None;
    }
    let lines = details.get("error")?.get("traceback")?.as_array()?;
    let last = lines
        .iter()
        .filter_map(Value::as_str)
        .flat_map(|line| {
            FRAME
                .captures_iter(line)
                .map(|captures| captures[1].to_string())
        })
        .last()?;
    runtime_file(&last).map(|file| format!("kernel:raised:{class}@{file}"))
}

/// The keyed failures of one cell: its raised exception (a refusal, the
/// edit skill's read check, a misused runtime API, a bug in the runtime's
/// own code) or, for a call refused before it ran, the refusal text.
#[must_use]
pub fn kernel_cell_errors(facts: &CellFacts<'_>) -> Vec<KeyedError> {
    if let Some((ename, evalue)) = facts.raised() {
        let excerpt = format!("{ename}: {evalue}");
        if evalue.contains(MODIFIED_SINCE_READ) {
            let key = if facts.after_formatter {
                "kernel:edit-stale:after-formatter"
            } else {
                "kernel:edit-stale"
            };
            return vec![KeyedError::new(
                key.to_string(),
                kinds::KERNEL_EDIT,
                &excerpt,
                None,
            )];
        }
        if evalue.contains(NOT_READ) {
            return vec![KeyedError::new(
                "kernel:edit-not-read".to_string(),
                kinds::KERNEL_EDIT,
                &excerpt,
                None,
            )];
        }
        if let Some(name) = refusal_name(ename) {
            let kind = if name == "sleep" {
                kinds::KERNEL_CELL
            } else {
                kinds::KERNEL_BASH
            };
            return vec![KeyedError::new(
                format!("kernel:refused:{name}"),
                kind,
                &excerpt,
                None,
            )];
        }
        let rules = rule_errors(evalue);
        if !rules.is_empty() {
            return rules;
        }
        if evalue.trim_start().starts_with(RULES_OVERRIDE_REFUSAL) {
            return vec![KeyedError::new(
                "kernel:rule:override-without-reason".to_string(),
                kinds::KERNEL_CELL,
                &excerpt,
                None,
            )];
        }
        return api_error(ename, evalue, facts.code)
            .or_else(|| runtime_bug(ename, facts.details))
            .map(|key| KeyedError::new(key, kinds::KERNEL_CELL, &excerpt, None))
            .into_iter()
            .collect();
    }
    if facts.is_error && !facts.executed() {
        return rule_errors(facts.text);
    }
    Vec::new()
}
