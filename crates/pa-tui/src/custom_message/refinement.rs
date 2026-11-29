//! The refinement-outcome row: decode and rendering of the applied-edit
//! list with its -/+ change rows. The shared row types live in `super`.

use serde_json::Value;

use super::render::{pad_with, spacer, text_rows};
use super::{EditField, LabelPart, RefinementEditRow, RefinementOutcomeRow};
use crate::chat::{ChatEntry, Detail, StatusKind};
use crate::theme::{ColorMode, Theme, ThemeBg, ThemeColor};
use crate::width::{str_width, truncate_line, wrap_line, wrap_text};
use crate::{Line, Span};

/// Summary + scope + applied-edit list; malformed payloads render the
/// notice.
pub(crate) fn refinement_outcome_entries(message: &Value, details: &Value) -> Vec<ChatEntry> {
    let summary = details.get("summary").and_then(Value::as_str);
    let scope_ok = matches!(
        details.get("scope").and_then(Value::as_str),
        Some("local" | "global")
    );
    let edits = details.get("edits").and_then(Value::as_array);
    let valid = message.get("content").is_some_and(Value::is_string)
        && summary.is_some()
        && scope_ok
        && edits.is_some_and(|edits| {
            edits.iter().all(|edit| {
                matches!(
                    edit.get("action").and_then(Value::as_str),
                    Some("create" | "update" | "delete")
                ) && edit.get("kind").is_some_and(Value::is_string)
                    && edit.get("id").is_some_and(Value::is_string)
                    && edit.get("applied").is_some_and(Value::is_boolean)
            })
        });
    if !valid {
        return vec![ChatEntry::Status {
            text: "[Malformed refinement outcome message]".to_string(),
            kind: StatusKind::Error,
        }];
    }
    let no_edits: Vec<Value> = Vec::new();
    let edits = edits.unwrap_or(&no_edits);
    let applied: Vec<&Value> = edits
        .iter()
        .filter(|edit| edit.get("applied").and_then(Value::as_bool) == Some(true))
        .collect();
    let rollback_of = details.get("rollbackOf").and_then(Value::as_str);
    let outcome = refinement_outcome_line(edits, &applied, rollback_of);
    let header = if outcome.starts_with("Harness refined \u{b7}") {
        "Harness refined".to_string()
    } else {
        outcome.clone()
    };
    let meta = format!(
        "{outcome} \u{b7} Refinement {} \u{b7} {}{}",
        details
            .get("refinementId")
            .and_then(Value::as_str)
            .unwrap_or(""),
        details
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("local"),
        rollback_of
            .map(|id| format!(" \u{b7} rollback of {id}"))
            .unwrap_or_default()
    );
    vec![ChatEntry::RefinementOutcome(Box::new(
        RefinementOutcomeRow {
            header,
            summary: summary.unwrap_or_default().to_string(),
            meta,
            edits: edits
                .iter()
                .map(|edit| {
                    refinement_edit_row(
                        edit,
                        details
                            .get("scope")
                            .and_then(Value::as_str)
                            .unwrap_or("local"),
                    )
                })
                .collect(),
        },
    ))]
}

/// The outcome line over the applied edit list.
fn refinement_outcome_line(
    edits: &[Value],
    applied: &[&Value],
    rollback_of: Option<&str>,
) -> String {
    let operation = if rollback_of.is_some() {
        "Harness rollback"
    } else {
        "Harness refinement"
    };
    if edits.is_empty() {
        return if rollback_of.is_some() {
            "Harness rollback unchanged \u{b7} no edits applied".to_string()
        } else {
            "Harness unchanged \u{b7} no edits applied".to_string()
        };
    }
    if applied.is_empty() {
        return format!("{operation} failed \u{b7} 0/{} edits applied", edits.len());
    }
    let count = applied.len();
    if count < edits.len() {
        return if rollback_of.is_some() {
            format!(
                "Harness partially rolled back \u{b7} {count}/{} edits applied",
                edits.len()
            )
        } else {
            format!(
                "Harness partially refined \u{b7} {count}/{} edits applied",
                edits.len()
            )
        };
    }
    if rollback_of.is_some() {
        return format!(
            "Harness rollback completed \u{b7} {count} edit{} applied",
            if count == 1 { "" } else { "s" }
        );
    }
    let first_kind = applied[0].get("kind").and_then(Value::as_str).unwrap_or("");
    let same_kind = applied
        .iter()
        .all(|edit| edit.get("kind").and_then(Value::as_str) == Some(first_kind));
    if same_kind {
        // `memory` pluralizes to `memories`; mixed actions collapse to
        // `changed`.
        let kind = if first_kind == "memory" {
            if count == 1 {
                "memory".to_string()
            } else {
                "memories".to_string()
            }
        } else if count == 1 {
            first_kind.to_string()
        } else {
            format!("{first_kind}s")
        };
        let same_action = applied
            .iter()
            .all(|edit| edit.get("action") == applied[0].get("action"));
        let action = match (
            same_action,
            applied[0].get("action").and_then(Value::as_str),
        ) {
            (true, Some("create")) => "created",
            (true, Some("update")) => "updated",
            (true, Some("delete")) => "deleted",
            _ => "changed",
        };
        return format!("Harness refined \u{b7} {count} {kind} {action}");
    }
    format!("Harness refined \u{b7} {count} edits applied")
}

/// One edit; the edit's own scope, else the message scope.
fn refinement_edit_row(edit: &Value, fallback_scope: &str) -> RefinementEditRow {
    let scope = edit
        .get("after")
        .and_then(|after| after.get("scope"))
        .and_then(Value::as_str)
        .or_else(|| {
            edit.get("before")
                .and_then(|before| before.get("scope"))
                .and_then(Value::as_str)
        })
        .unwrap_or(fallback_scope)
        .to_string();
    let applied = edit.get("applied").and_then(Value::as_bool) == Some(true);
    let action = edit.get("action").and_then(Value::as_str).unwrap_or("");
    let kind = edit.get("kind").and_then(Value::as_str).unwrap_or("");
    let id = edit.get("id").and_then(Value::as_str).unwrap_or("");
    let label = if applied {
        let verb = match action {
            "create" => "Created",
            "update" => "Updated",
            _ => "Deleted",
        };
        vec![
            LabelPart {
                text: verb.to_string(),
                color: Some(ThemeColor::Success),
            },
            LabelPart {
                text: format!(" {scope} {kind} `{id}`"),
                color: None,
            },
        ]
    } else {
        let error = edit
            .get("error")
            .and_then(Value::as_str)
            .map(|error| format!(": {error}"))
            .unwrap_or_default();
        vec![LabelPart {
            text: format!("Failed to {action} {scope} {kind} `{id}`{error}"),
            color: Some(ThemeColor::Error),
        }]
    };
    RefinementEditRow {
        label,
        reason: edit
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        fields: edit_field_rows(edit),
    }
}

/// The editable harness fields shown per edit, in display order.
const EDIT_FIELDS: [&str; 6] = [
    "title",
    "content",
    "path",
    "reference",
    "arguments",
    "metadata",
];

/// Strings split on newlines, objects one JSON row, everything else no
/// rows.
fn field_value_lines(value: &Value) -> Vec<String> {
    match value {
        Value::String(text) => {
            if text.is_empty() {
                Vec::new()
            } else {
                text.split('\n').map(str::to_string).collect()
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                Vec::new()
            } else {
                vec![serde_json::to_string(value).unwrap_or_default()]
            }
        }
        _ => Vec::new(),
    }
}

/// One entry's field rows.
fn entry_field_rows(entry: &Value) -> Vec<EditField> {
    EDIT_FIELDS
        .iter()
        .filter_map(|key| {
            let value = field_value_lines(entry.get(*key).unwrap_or(&Value::Null));
            (!value.is_empty()).then(|| EditField {
                label: key_title_case(key),
                value,
                change: None,
            })
        })
        .collect()
}

fn key_title_case(key: &str) -> String {
    match key {
        "title" => "Title",
        "content" => "Description",
        "path" => "Path",
        "reference" => "Reference",
        "arguments" => "Arguments",
        "metadata" => "Metadata",
        other => other,
    }
    .to_string()
}

/// The edit fields for one edit: failed edits show before/proposed,
/// updates show -/+ changes, create and delete show added/removed rows.
fn edit_field_rows(edit: &Value) -> Vec<EditField> {
    let applied = edit.get("applied").and_then(Value::as_bool) == Some(true);
    let before = edit.get("before").filter(|v| v.is_object());
    let after = edit.get("after").filter(|v| v.is_object());
    let action = edit.get("action").and_then(Value::as_str).unwrap_or("");
    if !applied {
        let proposed = after.map_or_else(|| entry_field_rows(edit), entry_field_rows);
        return match before {
            None => proposed,
            Some(before) => {
                let mut rows: Vec<EditField> = entry_field_rows(before)
                    .into_iter()
                    .map(|field| EditField {
                        label: format!("Before {}", field.label),
                        ..field
                    })
                    .collect();
                rows.extend(
                    proposed
                        .into_iter()
                        .map(|field| EditField {
                            label: format!("Proposed {}", field.label),
                            ..field
                        })
                        .collect::<Vec<_>>(),
                );
                rows
            }
        };
    }
    if let (Some(before), Some(after)) = (before, after) {
        // One plain row per unchanged field, -/+ for changed ones.
        return EDIT_FIELDS
            .iter()
            .filter_map(|key| {
                let removed = field_value_lines(before.get(*key).unwrap_or(&Value::Null));
                let added = field_value_lines(after.get(*key).unwrap_or(&Value::Null));
                if removed.is_empty() && added.is_empty() {
                    return None;
                }
                if removed.join("\n") == added.join("\n") {
                    return Some(EditField {
                        label: key_title_case(key),
                        value: added,
                        change: None,
                    });
                }
                Some(EditField {
                    label: key_title_case(key),
                    value: Vec::new(),
                    change: Some((removed, added)),
                })
            })
            .collect();
    }
    let entry = after.or(before).unwrap_or(edit);
    let fields = entry_field_rows(entry);
    if action == "update" {
        return fields;
    }
    fields
        .into_iter()
        .map(|field| {
            // Delete moves the value to the removed rows, create to the
            // added rows — never both.
            let (removed, added) = if action == "delete" {
                (field.value, Vec::new())
            } else if action == "create" {
                (Vec::new(), field.value)
            } else {
                (Vec::new(), Vec::new())
            };
            EditField {
                label: field.label,
                value: Vec::new(),
                change: Some((removed, added)),
            }
        })
        .collect()
}

mod layout;
pub(crate) use layout::{count_refinement_outcome, render_refinement_outcome};

/// One line-diff op over the field's removed/added values.
enum DiffOp {
    Context(String),
    Removed(String),
    Added(String),
}

/// Longest-common-subsequence line diff: equal runs stay in order,
/// removals come before the additions that replace them.
fn line_diff(removed: &[String], added: &[String]) -> Vec<DiffOp> {
    let mut table = vec![vec![0usize; added.len() + 1]; removed.len() + 1];
    for (i, r) in removed.iter().enumerate().rev() {
        for (j, a) in added.iter().enumerate().rev() {
            table[i][j] = if r == a {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < removed.len() && j < added.len() {
        if removed[i] == added[j] {
            ops.push(DiffOp::Context(removed[i].clone()));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            ops.push(DiffOp::Removed(removed[i].clone()));
            i += 1;
        } else {
            ops.push(DiffOp::Added(added[j].clone()));
            j += 1;
        }
    }
    while i < removed.len() {
        ops.push(DiffOp::Removed(removed[i].clone()));
        i += 1;
    }
    while j < added.len() {
        ops.push(DiffOp::Added(added[j].clone()));
        j += 1;
    }
    ops
}
