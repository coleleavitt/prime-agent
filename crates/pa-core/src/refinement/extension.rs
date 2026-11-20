//! Refinement extension kinds: edit kinds an installed feature owns, beside
//! the native harness kinds (`prompt`, `memory`, ...).
//!
//! A feature registers a [`RefinementExtension`] (the composition root does,
//! once, at startup). The refiner is told about each registered kind
//! ([`planner_guidance`]); a proposal edit whose `kind` names one is kept,
//! with the kind moved into its `metadata.extensionKind`
//! ([`lift_extension_kind`]), instead of being dropped as an unknown kind.
//! Before a gate judges the proposal, each such edit passes the extension's
//! deterministic validation ([`validate_extension_edits`]): a refused edit
//! is dropped and recorded. After the gate admitted the proposal, the
//! extension stores the edit ([`apply_extension_edits`]); the outcomes ride
//! the refinement result under [`EXTENSION_EDITS_KEY`]. Extension edits never
//! enter the harness store.
//!
//! With nothing registered (the native product) none of this changes a
//! refinement: an unknown kind is dropped as before.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use serde_json::{Value, json};

use super::REFINEMENT_KINDS;
use super::planner::{RefinementEdit, RefinementProposal};

/// The metadata key an extension edit carries its kind under.
pub const EXTENSION_KIND_KEY: &str = "extensionKind";

/// The refinement result key the extension edits' outcomes ride under.
pub const EXTENSION_EDITS_KEY: &str = "extensionEdits";

/// One extension edit as its extension reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionEdit {
    pub kind: String,
    pub id: Option<String>,
    pub title: Option<String>,
    /// The edit's payload (for a rule: one rule YAML document).
    pub content: String,
    pub reason: Option<String>,
}

/// Where a refinement runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionContext {
    /// The session's working directory.
    pub cwd: PathBuf,
    /// The agent directory, when the session has one.
    pub agent_dir: Option<PathBuf>,
    /// The id the refinement is recorded under.
    pub proposal_id: String,
}

/// An edit kind a feature owns.
pub trait RefinementExtension: Send + Sync {
    /// The `kind` the refiner writes (`rule`); never a native kind.
    fn kind(&self) -> &'static str;

    /// What the refiner is told about the kind: when to propose it and
    /// what its `content` holds.
    fn guidance(&self) -> String;

    /// The deterministic gate: `Err` (the reason) refuses the edit before
    /// any gate or model judges it. Must not write anything.
    ///
    /// # Errors
    ///
    /// Why the edit is refused.
    fn validate(&self, edit: &ExtensionEdit, context: &ExtensionContext) -> Result<(), String>;

    /// Store an admitted edit; `Ok` says where.
    ///
    /// # Errors
    ///
    /// Why the edit could not be stored.
    fn apply(&self, edit: &ExtensionEdit, context: &ExtensionContext) -> Result<String, String>;
}

fn registry() -> &'static RwLock<Vec<Arc<dyn RefinementExtension>>> {
    static EXTENSIONS: OnceLock<RwLock<Vec<Arc<dyn RefinementExtension>>>> = OnceLock::new();
    EXTENSIONS.get_or_init(RwLock::default)
}

/// Register `extension`; a native kind is refused, and a later
/// registration of the same kind replaces the earlier one.
pub fn register_refinement_extension(extension: Arc<dyn RefinementExtension>) {
    if REFINEMENT_KINDS.contains(&extension.kind()) {
        tracing::warn!(target: "pa_core::refinement", kind = extension.kind(), "a refinement extension cannot claim a native kind");
        return;
    }
    let mut extensions = registry().write().unwrap_or_else(PoisonError::into_inner);
    extensions.retain(|known| known.kind() != extension.kind());
    extensions.push(extension);
}

/// Every registered extension.
#[must_use]
pub fn refinement_extensions() -> Vec<Arc<dyn RefinementExtension>> {
    registry()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn find(kind: &str) -> Option<Arc<dyn RefinementExtension>> {
    registry()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|extension| extension.kind() == kind)
        .cloned()
}

/// The extension kind `edit` carries, when it is an extension edit.
#[must_use]
pub fn extension_kind(edit: &RefinementEdit) -> Option<&str> {
    edit.metadata.as_ref()?.get(EXTENSION_KIND_KEY)?.as_str()
}

/// `edit` as its extension reads it.
#[must_use]
pub fn extension_edit(edit: &RefinementEdit) -> Option<ExtensionEdit> {
    Some(ExtensionEdit {
        kind: extension_kind(edit)?.to_string(),
        id: edit.id.clone(),
        title: edit.title.clone(),
        content: edit.content.clone().unwrap_or_default(),
        reason: edit.reason.clone(),
    })
}

/// A raw proposal edit whose `kind` names a registered extension: move the
/// kind into `metadata.extensionKind`, so the edit parses (its native
/// `kind` is absent). Anything else is left alone.
pub fn lift_extension_kind(edit: &mut Value) {
    let Some(object) = edit.as_object_mut() else {
        return;
    };
    let Some(kind) = object
        .get("kind")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    if REFINEMENT_KINDS.contains(&kind.as_str()) || find(&kind).is_none() {
        return;
    }
    object.remove("kind");
    let metadata = object
        .entry("metadata")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !metadata.is_object() {
        *metadata = Value::Object(serde_json::Map::new());
    }
    if let Some(metadata) = metadata.as_object_mut() {
        metadata.insert(EXTENSION_KIND_KEY.to_string(), Value::String(kind));
    }
}

/// The refiner prompt section describing the registered kinds; `None` when
/// none is registered.
#[must_use]
pub fn planner_guidance() -> Option<String> {
    let extensions = refinement_extensions();
    if extensions.is_empty() {
        return None;
    }
    let mut text = String::from(
        "<extension_kinds>\nBesides the harness kinds, these edit kinds are available. Each is a create edit \
         (`\"action\": \"create\"`) whose `content` is described below; it is validated deterministically \
         before review, and an invalid one is dropped.\n",
    );
    for extension in extensions {
        let _ = writeln!(
            text,
            "- kind `{}`: {}",
            extension.kind(),
            extension.guidance().trim()
        );
    }
    text.push_str("</extension_kinds>");
    Some(text)
}

/// Run each extension edit of `proposal` through its extension's
/// validation; refused edits (and edits of an unregistered kind) are
/// removed from the proposal. Returns the refusals as result records.
pub fn validate_extension_edits(
    proposal: &mut RefinementProposal,
    context: &ExtensionContext,
) -> Vec<Value> {
    let mut refused = Vec::new();
    proposal.edits.retain(|edit| {
        let Some(extension_edit) = extension_edit(edit) else {
            return true;
        };
        let verdict = match find(&extension_edit.kind) {
            Some(extension) => extension.validate(&extension_edit, context),
            None => Err(format!("no extension owns kind `{}`", extension_edit.kind)),
        };
        match verdict {
            Ok(()) => true,
            Err(reason) => {
                refused.push(record(&extension_edit, false, None, Some(&reason)));
                false
            }
        }
    });
    refused
}

/// Remove and return the extension edits of `proposal`.
pub fn take_extension_edits(proposal: &mut RefinementProposal) -> Vec<RefinementEdit> {
    let (extension, native): (Vec<_>, Vec<_>) = std::mem::take(&mut proposal.edits)
        .into_iter()
        .partition(|edit| extension_kind(edit).is_some());
    proposal.edits = native;
    extension
}

/// Store each admitted extension edit through its extension; returns the
/// outcome records.
#[must_use]
pub fn apply_extension_edits(edits: &[RefinementEdit], context: &ExtensionContext) -> Vec<Value> {
    edits
        .iter()
        .filter_map(extension_edit)
        .map(|edit| {
            let outcome = match find(&edit.kind) {
                Some(extension) => extension
                    .validate(&edit, context)
                    .and_then(|()| extension.apply(&edit, context)),
                None => Err(format!("no extension owns kind `{}`", edit.kind)),
            };
            match outcome {
                Ok(location) => record(&edit, true, Some(&location), None),
                Err(error) => record(&edit, false, None, Some(&error)),
            }
        })
        .collect()
}

fn record(
    edit: &ExtensionEdit,
    applied: bool,
    location: Option<&str>,
    error: Option<&str>,
) -> Value {
    let mut value = json!({
        "kind": edit.kind,
        "id": edit.id,
        "title": edit.title,
        "applied": applied,
    });
    if let Some(location) = location {
        value["location"] = json!(location);
    }
    if let Some(error) = error {
        value["error"] = json!(error);
    }
    value
}

/// Append `records` to `extensions[EXTENSION_EDITS_KEY]`.
pub fn record_extension_edits(
    extensions: &mut serde_json::Map<String, Value>,
    records: Vec<Value>,
) {
    if records.is_empty() {
        return;
    }
    let entry = extensions
        .entry(EXTENSION_EDITS_KEY.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(list) = entry.as_array_mut() {
        list.extend(records);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refinement::planner::normalize_refinement_proposal;

    struct Notes;

    impl RefinementExtension for Notes {
        fn kind(&self) -> &'static str {
            "test-note"
        }
        fn guidance(&self) -> String {
            "a note".to_string()
        }
        fn validate(&self, edit: &ExtensionEdit, _: &ExtensionContext) -> Result<(), String> {
            if edit.content.contains("bad") {
                Err("bad content".to_string())
            } else {
                Ok(())
            }
        }
        fn apply(&self, edit: &ExtensionEdit, _: &ExtensionContext) -> Result<String, String> {
            Ok(format!("stored {}", edit.content))
        }
    }

    #[test]
    fn a_registered_kind_survives_parsing_validates_and_applies() {
        register_refinement_extension(Arc::new(Notes));
        let mut proposal = normalize_refinement_proposal(&json!({
            "summary": "s",
            "edits": [
                {"action": "create", "kind": "test-note", "id": "a", "content": "good"},
                {"action": "create", "kind": "test-note", "id": "b", "content": "bad"},
                {"action": "create", "kind": "unknown-kind", "id": "c", "content": "x"},
                {"action": "create", "kind": "memory", "title": "t", "content": "m"},
            ]
        }));
        // The unregistered kind is dropped as before; the registered one stays.
        assert_eq!(proposal.edits.len(), 3);
        assert_eq!(extension_kind(&proposal.edits[0]), Some("test-note"));
        let context = ExtensionContext {
            cwd: PathBuf::from("/"),
            agent_dir: None,
            proposal_id: "p".to_string(),
        };
        let refused = validate_extension_edits(&mut proposal, &context);
        assert_eq!(
            refused,
            vec![
                json!({"kind": "test-note", "id": "b", "title": null, "applied": false, "error": "bad content"})
            ]
        );
        let taken = take_extension_edits(&mut proposal);
        assert_eq!(taken.len(), 1);
        assert_eq!(proposal.edits.len(), 1);
        assert_eq!(
            apply_extension_edits(&taken, &context),
            vec![
                json!({"kind": "test-note", "id": "a", "title": null, "applied": true, "location": "stored good"})
            ]
        );
        assert!(planner_guidance().is_some_and(|text| text.contains("kind `test-note`: a note")));
    }
}
