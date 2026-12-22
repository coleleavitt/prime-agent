//! The kernel-state disclosure after a rewind (`ipython_rewind_state`): a
//! conversation move keeps the Python kernel warm, so the names the rewound
//! `python_repl` cells bound, and the background work they started, outlive
//! the turns the model can no longer see. The session appends one hidden row
//! saying so, like the post-compaction `ipython_state` notice.

use std::fmt::Write as _;

use pa_types::ai::AssistantContentBlock;
use pa_types::session::{AgentMessage, CustomMessage, FileEntry};

pub const REWOUND_KERNEL_STATE_CUSTOM_TYPE: &str = "ipython_rewind_state";

/// The tool names a kernel cell ran under (`ipython` before upstream #3400).
const CELL_TOOL_NAMES: [&str; 2] = ["python_repl", "ipython"];

/// The calls that start work which outlives its cell, and what the notice
/// calls each.
const BACKGROUND_CALLS: [(&str, &str); 6] = [
    ("rlm.spawn(", "subagents (`rlm.spawn`)"),
    ("rlm.monitor(", "monitors (`rlm.monitor`)"),
    ("rlm.cron.create(", "scheduled tasks (`rlm.cron.create`)"),
    ("rlm.schedule_wakeup(", "wakeups (`rlm.schedule_wakeup`)"),
    ("rlm.workflow.start(", "workflows (`rlm.workflow.start`)"),
    ("persistent=True", "persistent `bash()` shells"),
];

/// A rewound cell's result when the cell itself was moved to the
/// background and may still run (`rlm/repl.py`'s detach marker).
const STILL_RUNNING_PREFIX: &str = "[Still running.";

/// The most names the notice spells out, and their byte budget (the
/// compaction notice's caps; `dir()` lists the rest).
const MAX_LISTED_NAMES: usize = 200;
const MAX_LIST_BYTES: usize = 4_096;

const PYTHON_KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// What the rewound turns left in the kernel, read from the abandoned
/// entries.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RewoundCells {
    /// How many kernel cells the rewound turns ran.
    pub cells: usize,
    /// The top-level names those cells bound, in first-binding order.
    pub names: Vec<String>,
    /// The kinds of background work they started.
    pub background: Vec<&'static str>,
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_alphabetic())
        && chars.all(|rest| rest == '_' || rest.is_alphanumeric())
        && !PYTHON_KEYWORDS.contains(&text)
}

/// The leading identifier of `text`.
fn leading_identifier(text: &str) -> Option<&str> {
    let end = text
        .find(|ch: char| !(ch == '_' || ch.is_alphanumeric()))
        .unwrap_or(text.len());
    Some(&text[..end]).filter(|name| is_identifier(name))
}

/// The names one `import` / `from ... import` clause list binds.
fn imported_names(clauses: &str) -> impl Iterator<Item = &str> {
    clauses
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(['(', ')', '\\'])
        .split(',')
        .filter_map(|clause| {
            let clause = clause.trim();
            match clause.split_once(" as ") {
                Some((_, alias)) => Some(alias.trim()),
                None => clause.split('.').next(),
            }
        })
        .filter(|name| is_identifier(name))
}

/// The targets of an assignment's left-hand side (`a`, `a, b`, `(a, *b)`,
/// `a: int`); attribute and subscript targets bind no top-level name.
fn assignment_targets(lhs: &str) -> Vec<&str> {
    let lhs = lhs.split(':').next().unwrap_or(lhs);
    lhs.split(',')
        .map(|target| target.trim_matches(['(', ')', '[', ']', '*', ' ']))
        .filter(|target| is_identifier(target))
        .collect()
}

/// The top-level names one cell binds, read line by line: `def`, `class`,
/// imports, `for` and `with ... as` targets, and plain or augmented
/// assignments at column zero. A heuristic over source text (an indented
/// block, a multi-line string or `globals()[...]` is not read), so the
/// caller checks the names against the live namespace when it can.
fn cell_bindings(code: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for line in code.lines() {
        if line.is_empty() || line.starts_with(char::is_whitespace) || line.starts_with('#') {
            continue;
        }
        let line = line.trim_end();
        if let Some(rest) = line
            .strip_prefix("async def ")
            .or_else(|| line.strip_prefix("def "))
            .or_else(|| line.strip_prefix("class "))
        {
            names.extend(leading_identifier(rest.trim_start()));
        } else if let Some(rest) = line.strip_prefix("import ") {
            names.extend(imported_names(rest));
        } else if let Some(rest) = line.strip_prefix("from ") {
            if let Some((_, clauses)) = rest.split_once(" import ") {
                names.extend(imported_names(clauses));
            }
        } else if let Some(rest) = line
            .strip_prefix("async for ")
            .or_else(|| line.strip_prefix("for "))
        {
            if let Some((targets, _)) = rest.split_once(" in ") {
                names.extend(assignment_targets(targets));
            }
        } else if line.starts_with("with ") || line.starts_with("async with ") {
            names.extend(
                line.split(" as ")
                    .skip(1)
                    .filter_map(|target| leading_identifier(target.trim_start())),
            );
        } else {
            let bytes = line.as_bytes();
            let assignment = bytes.iter().enumerate().position(|(index, byte)| {
                *byte == b'='
                    && bytes.get(index + 1) != Some(&b'=')
                    && !index
                        .checked_sub(1)
                        .is_some_and(|before| matches!(bytes[before], b'=' | b'!' | b'<' | b'>'))
            });
            if let Some(index) = assignment {
                let lhs = line[..index].trim_end_matches(|ch: char| {
                    matches!(
                        ch,
                        '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^' | '@' | '<' | '>'
                    )
                });
                names.extend(assignment_targets(lhs));
            }
        }
    }
    names
}

/// The text of a tool result's content.
fn result_text(message: &pa_types::ai::ToolResultMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            pa_types::ai::UserContentBlock::Text(text) => Some(text.text.as_str()),
            pa_types::ai::UserContentBlock::Image(_) | pa_types::ai::UserContentBlock::Raw(_) => {
                None
            }
        })
        .collect()
}

/// The kernel cells among the abandoned entries, what they bound, and the
/// background work they started.
#[must_use]
pub fn rewound_cells(abandoned: &[FileEntry]) -> RewoundCells {
    let mut found = RewoundCells::default();
    for entry in abandoned {
        let FileEntry::Message { message, .. } = entry else {
            continue;
        };
        match message {
            AgentMessage::Assistant(assistant) => {
                for block in &assistant.content {
                    let AssistantContentBlock::ToolCall(call) = block else {
                        continue;
                    };
                    if !CELL_TOOL_NAMES.contains(&call.name.as_str()) {
                        continue;
                    }
                    found.cells += 1;
                    let Some(code) = call
                        .arguments
                        .get("code")
                        .and_then(serde_json::Value::as_str)
                    else {
                        continue;
                    };
                    for name in cell_bindings(code) {
                        if !found.names.iter().any(|known| known == name) {
                            found.names.push(name.to_string());
                        }
                    }
                    for (call, kind) in BACKGROUND_CALLS {
                        if code.contains(call) && !found.background.contains(&kind) {
                            found.background.push(kind);
                        }
                    }
                }
            }
            AgentMessage::ToolResult(result)
                if CELL_TOOL_NAMES.contains(&result.tool_name.as_str())
                    && result_text(result).starts_with(STILL_RUNNING_PREFIX) =>
            {
                let kind = "cells moved to the background";
                if !found.background.contains(&kind) {
                    found.background.push(kind);
                }
            }
            _ => {}
        }
    }
    found
}

/// The notice text. `live` is the kernel's current namespace when it could
/// be listed: the rewound names are then the ones still defined; without
/// it they are what the cells bound.
#[must_use]
pub fn notice_content(rewound: &RewoundCells, live: Option<&[String]>) -> String {
    let cells = match rewound.cells {
        1 => "1 Python cell".to_string(),
        count => format!("{count} Python cells"),
    };
    let mut text = format!(
        "[python-state]\n\nThe conversation was rewound past {cells}, but your Python kernel was not reset: variables, imports, and helpers those cells created or changed are still in it."
    );
    let names: Vec<String> = match live {
        Some(live) => rewound
            .names
            .iter()
            .filter(|name| live.contains(name))
            .cloned()
            .collect(),
        None => rewound.names.clone(),
    };
    if !names.is_empty() {
        let (listed, omitted) =
            super::ipython_state::capped_names(&names, MAX_LISTED_NAMES, MAX_LIST_BYTES);
        let more = if omitted > 0 {
            format!(", +{omitted} more")
        } else {
            String::new()
        };
        let verb = if live.is_some() {
            "still defined"
        } else {
            "bound by those cells"
        };
        let _ = write!(text, " Names {verb}: {listed}{more}.");
    }
    if !rewound.background.is_empty() {
        let _ = write!(
            text,
            " Those cells also started background work that may still be running: {}.",
            rewound.background.join(", ")
        );
    }
    text.push_str(" Do not rely on that state; redefine what you need and check it first.");
    text
}

/// The hidden notice row.
#[must_use]
pub fn notice_message(content: String) -> CustomMessage {
    CustomMessage {
        custom_type: REWOUND_KERNEL_STATE_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(content),
        display: false,
        details: None,
        timestamp: super::now_millis(),
        rest: serde_json::Map::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cell_binds_its_top_level_names() {
        let code = "import json, os.path as osp\nfrom collections import (OrderedDict, deque as dq)\ndef helper(x=1):\n    inner = 2\n    return x\nclass Thing:\n    pass\nresult = helper()\na, (b, *c) = 1, (2, 3)\ntotal += 1\nconfig: dict = {}\nobj.attr = 3\nitems[0] = 4\nprint(key=5)\nif x == 1: pass\nfor i in range(3):\n    pass\nwith open('f') as fh:\n    pass\n";
        assert_eq!(
            cell_bindings(code),
            vec![
                "json",
                "osp",
                "OrderedDict",
                "dq",
                "helper",
                "Thing",
                "result",
                "a",
                "b",
                "c",
                "total",
                "config",
                "i",
                "fh"
            ]
        );
    }

    #[test]
    fn the_notice_lists_only_names_still_defined_when_the_kernel_answers() {
        let rewound = RewoundCells {
            cells: 2,
            names: vec!["df".to_string(), "gone".to_string()],
            background: vec!["subagents (`rlm.spawn`)"],
        };
        let live = vec!["df".to_string(), "older".to_string()];
        let text = notice_content(&rewound, Some(&live));
        assert!(text.contains("rewound past 2 Python cells"), "{text}");
        assert!(text.contains("Names still defined: df."), "{text}");
        assert!(!text.contains("gone"), "{text}");
        assert!(text.contains("subagents (`rlm.spawn`)"), "{text}");
        let offline = notice_content(&rewound, None);
        assert!(
            offline.contains("Names bound by those cells: df, gone."),
            "{offline}"
        );
    }
}
