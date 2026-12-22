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
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use serde_json::{Value, json};

use super::planner::{RefinementEdit, RefinementProposal};
use super::{HarnessScope, REFINEMENT_KINDS};

/// The metadata key an extension edit carries its kind under.
pub const EXTENSION_KIND_KEY: &str = "extensionKind";

/// The metadata key an extension edit carries its planning-time
/// [`ExtensionTarget`] under.
pub const EXTENSION_TARGET_KEY: &str = "extensionTarget";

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
    /// What the edit's name resolved to when the refinement was planned;
    /// `None` for an edit that was never validated at planning.
    pub planned_target: Option<ExtensionTarget>,
}

/// What an extension edit's name resolves to in its extension's catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionTarget {
    /// Nothing has the name: the edit creates it.
    New,
    /// One the extension wrote and may change directly.
    Owned,
    /// One someone else wrote (the user, a project): changed only through
    /// a proposal the user reviews, or not at all.
    Foreign,
}

impl ExtensionTarget {
    fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Owned => "owned",
            Self::Foreign => "foreign",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "new" => Some(Self::New),
            "owned" => Some(Self::Owned),
            "foreign" => Some(Self::Foreign),
            _ => None,
        }
    }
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
    /// The store the refinement writes. A kind stored for every session
    /// refuses a local refinement.
    pub scope: HarnessScope,
}

/// An edit kind a feature owns.
pub trait RefinementExtension: Send + Sync {
    /// The `kind` the refiner writes (`rule`); never a native kind.
    fn kind(&self) -> &'static str;

    /// What the refiner is told about the kind: when to propose it and
    /// what its `content` holds.
    fn guidance(&self) -> String;

    /// [`Self::guidance`] for a refinement running in `agent_dir`, for a kind
    /// whose guidance depends on what is already stored there. Defaults to
    /// the plain guidance.
    fn guidance_in(&self, _agent_dir: Option<&Path>) -> String {
        self.guidance()
    }

    /// What the automatic refine review gate is told about the kind: the
    /// trajectory evidence it turns into, so the gate lets that evidence
    /// through. `None` (the default) adds nothing to the gate.
    fn review_hint(&self) -> Option<String> {
        None
    }

    /// A native kind this one takes over (`subagent` for teammates): the
    /// refiner is pointed at this kind instead, and an edit of the native
    /// kind is stored as this kind. `None` (the default) replaces nothing.
    fn replaces_native_kind(&self) -> Option<&'static str> {
        None
    }

    /// The deterministic gate: `Err` (the reason) refuses the edit before
    /// any gate or model judges it; `Ok` says what the edit's name resolves
    /// to now. It runs at planning and again at the commit, where a name
    /// that was [`ExtensionTarget::New`] at planning and is
    /// [`ExtensionTarget::Foreign`] now is refused. Must not write anything.
    ///
    /// # Errors
    ///
    /// Why the edit is refused.
    fn validate(
        &self,
        edit: &ExtensionEdit,
        context: &ExtensionContext,
    ) -> Result<ExtensionTarget, String>;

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
        planned_target: edit
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get(EXTENSION_TARGET_KEY))
            .and_then(Value::as_str)
            .and_then(ExtensionTarget::parse),
    })
}

/// The extension that took over native `kind`, when one did.
fn replacing(kind: &str) -> Option<Arc<dyn RefinementExtension>> {
    refinement_extensions()
        .into_iter()
        .find(|extension| extension.replaces_native_kind() == Some(kind))
}

/// The refiner's system prompt with each native kind an extension took
/// over pointed at that extension's kind (its line in the prompt's kind
/// list is replaced). The refiner call takes a `'static` prompt, and the
/// result depends only on the registered extensions, so each distinct
/// prompt is built once and kept.
#[must_use]
pub fn refinement_system_prompt(base: &'static str) -> &'static str {
    static BUILT: OnceLock<RwLock<Vec<&'static str>>> = OnceLock::new();
    let prompt = replaced_kinds_prompt(base);
    if prompt == base {
        return base;
    }
    let built = BUILT.get_or_init(RwLock::default);
    if let Some(known) = built
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|known| **known == prompt)
    {
        return known;
    }
    let leaked: &'static str = Box::leak(prompt.into_boxed_str());
    built
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push(leaked);
    leaked
}

fn replaced_kinds_prompt(base: &str) -> String {
    let mut prompt = base.to_string();
    for extension in refinement_extensions() {
        let Some(native) = extension.replaces_native_kind() else {
            continue;
        };
        let marker = format!("\n- {native}:");
        let Some(start) = prompt.find(&marker) else {
            continue;
        };
        let end = prompt[start + 1..]
            .find('\n')
            .map_or(prompt.len(), |offset| start + 1 + offset);
        let line = format!(
            "\n- {native}: replaced by the `{}` kind described in <extension_kinds>; propose `{}` edits for it (a `{native}` edit is stored as one).",
            extension.kind(),
            extension.kind()
        );
        prompt.replace_range(start..end, &line);
    }
    prompt
}

/// A raw proposal edit whose `kind` names a registered extension, or a
/// native kind an extension took over: move the extension's kind into
/// `metadata.extensionKind`, so the edit parses (its native `kind` is
/// absent). Anything else is left alone.
pub fn lift_extension_kind(edit: &mut Value) {
    let Some(object) = edit.as_object_mut() else {
        return;
    };
    let Some(raw_kind) = object
        .get("kind")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    let kind = if let Some(extension) = replacing(&raw_kind) {
        extension.kind().to_string()
    } else if REFINEMENT_KINDS.contains(&raw_kind.as_str()) || find(&raw_kind).is_none() {
        return;
    } else {
        raw_kind
    };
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
pub fn planner_guidance(agent_dir: Option<&Path>) -> Option<String> {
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
            extension.guidance_in(agent_dir).trim()
        );
    }
    text.push_str("</extension_kinds>");
    Some(text)
}

/// The review gate prompt section naming the evidence each registered kind
/// turns into; `None` when no registered kind has a [review
/// hint](RefinementExtension::review_hint).
#[must_use]
pub fn review_guidance() -> Option<String> {
    let hints: Vec<String> = refinement_extensions()
        .iter()
        .filter_map(|extension| {
            let hint = extension.review_hint()?;
            Some(format!("- kind `{}`: {}", extension.kind(), hint.trim()))
        })
        .collect();
    if hints.is_empty() {
        return None;
    }
    Some(format!(
        "<extension_kinds>\n/refine can also write these kinds. Each is stored for every session, so a local refine \
         refuses it. The trajectory evidence each kind is made from:\n{}\n</extension_kinds>",
        hints.join("\n")
    ))
}

/// The judge prompt section for a proposal's extension edits: which kinds
/// exist and how to judge them; `None` when none is registered.
#[must_use]
pub fn judge_guidance() -> Option<String> {
    let kinds: Vec<String> = refinement_extensions()
        .iter()
        .map(|extension| format!("`{}`", extension.kind()))
        .collect();
    if kinds.is_empty() {
        return None;
    }
    Some(format!(
        "<extension_kinds>\nAn edit whose `metadata.extensionKind` is one of {} is a valid edit kind an installed \
         feature owns, not a harness entry: it already passed that feature's deterministic validation, and its \
         `content` is the format that kind stores (a learned skill is Markdown, a rule is YAML), so the python \
         reference and arguments contract does not apply to it. Judge it on evidence, scope, minimality and \
         novelty like any other edit.\n</extension_kinds>",
        kinds.join(", ")
    ))
}

/// Run each extension edit of `proposal` through its extension's
/// validation; refused edits (and edits of an unregistered kind) are
/// removed from the proposal, and each kept edit records what its name
/// resolved to (the commit checks it again). Returns the refusals as
/// result records.
pub fn validate_extension_edits(
    proposal: &mut RefinementProposal,
    context: &ExtensionContext,
) -> Vec<Value> {
    let mut refused = Vec::new();
    proposal.edits.retain_mut(|edit| {
        let Some(extension_edit) = extension_edit(edit) else {
            return true;
        };
        match validate_one(&extension_edit, context) {
            Ok((_, target)) => {
                edit.metadata.get_or_insert_default().insert(
                    EXTENSION_TARGET_KEY.to_string(),
                    Value::String(target.as_str().to_string()),
                );
                true
            }
            Err(reason) => {
                refused.push(record(&extension_edit, false, None, Some(&reason)));
                false
            }
        }
    });
    refused
}

/// `edit` through its extension's validation, and, for an edit validated at
/// planning, the check that a name free then was not taken by someone
/// else's definition since (a concurrent refinement's own creation is
/// updated instead).
fn validate_one(
    edit: &ExtensionEdit,
    context: &ExtensionContext,
) -> Result<(Arc<dyn RefinementExtension>, ExtensionTarget), String> {
    let Some(extension) = find(&edit.kind) else {
        return Err(format!("no extension owns kind `{}`", edit.kind));
    };
    let target = extension.validate(edit, context)?;
    match (edit.planned_target, target) {
        (Some(ExtensionTarget::New), ExtensionTarget::Foreign) => Err(format!(
            "`{}` was created by someone else while this refinement was planned; it is left unchanged",
            edit.id.as_deref().unwrap_or_default()
        )),
        (
            Some(ExtensionTarget::New | ExtensionTarget::Owned | ExtensionTarget::Foreign) | None,
            ExtensionTarget::New | ExtensionTarget::Owned | ExtensionTarget::Foreign,
        ) => Ok((extension, target)),
    }
}

/// Remove and return the extension edits of `proposal`.
pub fn take_extension_edits(proposal: &mut RefinementProposal) -> Vec<RefinementEdit> {
    let (extension, native): (Vec<_>, Vec<_>) = std::mem::take(&mut proposal.edits)
        .into_iter()
        .partition(|edit| extension_kind(edit).is_some());
    proposal.edits = native;
    extension
}

/// Store each admitted extension edit through its extension, validated
/// again against the catalog as it is now; returns the outcome records.
#[must_use]
pub fn apply_extension_edits(edits: &[RefinementEdit], context: &ExtensionContext) -> Vec<Value> {
    edits
        .iter()
        .filter_map(extension_edit)
        .map(|edit| {
            let outcome = validate_one(&edit, context)
                .and_then(|(extension, _)| extension.apply(&edit, context));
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

/// What [`RefinementExtension::apply`] returns, before the proposal id,
/// when it filed the edit for the user to review instead of storing it.
pub const PROPOSED_PREFIX: &str = "proposal:";

/// One history line per applied extension edit recorded in
/// `extensions[EXTENSION_EDITS_KEY]`: `store learned-skill:<id>`, or for an
/// edit filed for review `propose learned-skill:<id> for review (...)`.
#[must_use]
pub fn applied_extension_changes(extensions: &serde_json::Map<String, Value>) -> Vec<String> {
    extensions
        .get(EXTENSION_EDITS_KEY)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|record| record["applied"] == true)
        .map(|record| {
            let kind = record["kind"].as_str().unwrap_or_default();
            let id = record["id"].as_str().unwrap_or_default();
            match record["location"]
                .as_str()
                .and_then(|location| location.strip_prefix(PROPOSED_PREFIX))
            {
                Some(proposal) => format!(
                    "propose {kind}:{id} for review (prime-agent proposals show {proposal})"
                ),
                None => format!("store {kind}:{id}"),
            }
        })
        .collect()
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

    /// Reads the agent directory it is given, as a kind that lists its own
    /// stored entries would.
    struct DirAware;

    impl RefinementExtension for DirAware {
        fn kind(&self) -> &'static str {
            "test-dir-aware"
        }

        fn guidance(&self) -> String {
            "plain guidance".to_string()
        }

        fn guidance_in(&self, agent_dir: Option<&Path>) -> String {
            agent_dir.map_or_else(
                || self.guidance(),
                |dir| format!("guidance for {}", dir.display()),
            )
        }

        fn validate(
            &self,
            _edit: &ExtensionEdit,
            _context: &ExtensionContext,
        ) -> Result<ExtensionTarget, String> {
            Ok(ExtensionTarget::New)
        }

        fn apply(
            &self,
            _edit: &ExtensionEdit,
            _context: &ExtensionContext,
        ) -> Result<String, String> {
            Ok(String::new())
        }
    }

    #[test]
    fn applied_extension_edits_become_history_changes() {
        let edit = |id: &str| ExtensionEdit {
            kind: "learned-skill".to_string(),
            id: Some(id.to_string()),
            title: None,
            content: String::new(),
            reason: None,
            planned_target: None,
        };
        let mut extensions = serde_json::Map::new();
        record_extension_edits(
            &mut extensions,
            vec![
                record(&edit("kept"), true, Some("/skills/kept/SKILL.md"), None),
                record(&edit("refused"), false, None, Some("bad name")),
            ],
        );
        assert_eq!(
            applied_extension_changes(&extensions),
            ["store learned-skill:kept"]
        );
    }

    #[test]
    fn planner_guidance_hands_the_agent_dir_to_each_kind() {
        register_refinement_extension(Arc::new(DirAware));
        let with_dir = planner_guidance(Some(Path::new("/agent"))).expect("a kind is registered");
        assert!(with_dir.contains("guidance for /agent"), "{with_dir}");
        let without_dir = planner_guidance(None).expect("a kind is registered");
        assert!(without_dir.contains("plain guidance"), "{without_dir}");
    }

    struct Hinted;

    impl RefinementExtension for Hinted {
        fn kind(&self) -> &'static str {
            "test-hinted"
        }

        fn guidance(&self) -> String {
            String::new()
        }

        fn review_hint(&self) -> Option<String> {
            Some("hinted evidence".to_string())
        }

        fn validate(
            &self,
            _edit: &ExtensionEdit,
            _context: &ExtensionContext,
        ) -> Result<ExtensionTarget, String> {
            Ok(ExtensionTarget::New)
        }

        fn apply(
            &self,
            _edit: &ExtensionEdit,
            _context: &ExtensionContext,
        ) -> Result<String, String> {
            Ok(String::new())
        }
    }

    #[test]
    fn judge_guidance_names_every_registered_kind() {
        register_refinement_extension(Arc::new(DirAware));
        let text = judge_guidance().expect("a kind is registered");
        assert!(text.contains("`test-dir-aware`"), "{text}");
    }

    #[test]
    fn review_guidance_lists_only_kinds_with_a_hint() {
        register_refinement_extension(Arc::new(DirAware));
        register_refinement_extension(Arc::new(Hinted));
        let text = review_guidance().expect("a hinted kind is registered");
        assert!(
            text.contains("- kind `test-hinted`: hinted evidence"),
            "{text}"
        );
        assert!(!text.contains("test-dir-aware"), "{text}");
    }

    /// A catalog whose answer for every name the test sets.
    static CATALOG: RwLock<ExtensionTarget> = RwLock::new(ExtensionTarget::New);

    struct Catalog;

    impl RefinementExtension for Catalog {
        fn kind(&self) -> &'static str {
            "test-catalog"
        }

        fn guidance(&self) -> String {
            String::new()
        }

        fn validate(
            &self,
            _edit: &ExtensionEdit,
            _context: &ExtensionContext,
        ) -> Result<ExtensionTarget, String> {
            Ok(*CATALOG.read().unwrap_or_else(PoisonError::into_inner))
        }

        fn apply(
            &self,
            _edit: &ExtensionEdit,
            _context: &ExtensionContext,
        ) -> Result<String, String> {
            Ok("stored".to_string())
        }
    }

    #[test]
    fn a_name_taken_since_planning_is_updated_only_when_the_extension_owns_it() {
        register_refinement_extension(Arc::new(Catalog));
        let set_catalog =
            |target| *CATALOG.write().unwrap_or_else(PoisonError::into_inner) = target;
        let context = ExtensionContext {
            cwd: PathBuf::from("/work"),
            agent_dir: Some(PathBuf::from("/agent")),
            proposal_id: "refine_test".to_string(),
            scope: HarnessScope::Global,
        };
        let mut metadata = serde_json::Map::new();
        metadata.insert(EXTENSION_KIND_KEY.to_string(), json!("test-catalog"));
        let mut proposal = RefinementProposal {
            edits: vec![RefinementEdit {
                id: Some("procedure".to_string()),
                metadata: Some(metadata),
                ..RefinementEdit::default()
            }],
            ..RefinementProposal::default()
        };
        set_catalog(ExtensionTarget::New);
        assert!(validate_extension_edits(&mut proposal, &context).is_empty());
        let edits = take_extension_edits(&mut proposal);
        assert_eq!(
            extension_edit(&edits[0]).and_then(|edit| edit.planned_target),
            Some(ExtensionTarget::New)
        );

        set_catalog(ExtensionTarget::Foreign);
        let refused = apply_extension_edits(&edits, &context);
        assert_eq!(refused[0]["applied"], false);
        assert!(
            refused[0]["error"]
                .as_str()
                .is_some_and(|error| error.contains("created by someone else")),
            "{refused:?}"
        );

        set_catalog(ExtensionTarget::Owned);
        let updated = apply_extension_edits(&edits, &context);
        assert_eq!(updated[0]["applied"], true);
        assert_eq!(updated[0]["location"], "stored");
    }
}
