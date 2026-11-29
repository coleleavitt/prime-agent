//! Session-tree operations over the worker's session store: leaf moves
//! (`branch`/`resetLeaf`), the `branch_summary` and `label` entries, the flat
//! tree the `/tree` view reads, and the branched-file creation behind `fork`.
//! Typed-entry queries round-trip through `pa_types::session::FileEntry`.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use pa_types::session::FileEntry;
use serde_json::{Value, json};

use crate::session_store::{SessionEntry, SessionFile, new_entry_id, session_file_name};

/// The active label state: latest `label` entry per target (TS `labelsById`/`labelTimestampsById`).
#[derive(Debug, Default)]
pub struct LabelState {
    pub labels: HashMap<String, String>,
    pub timestamps: HashMap<String, String>,
}

impl LabelState {
    /// Scan the entries in file order; the last label entry for a target
    /// wins, and a null label clears it.
    pub fn from_entries(entries: &[SessionEntry]) -> Self {
        let mut state = LabelState::default();
        for entry in entries {
            if entry.type_ == "label" {
                let target = entry.fields.get("targetId").and_then(Value::as_str);
                let (Some(target), Some(label)) =
                    (target, entry.fields.get("label").and_then(Value::as_str))
                else {
                    if let Some(target) = target {
                        state.labels.remove(target);
                        state.timestamps.remove(target);
                    }
                    continue;
                };
                state.labels.insert(target.to_string(), label.to_string());
                state
                    .timestamps
                    .insert(target.to_string(), entry.timestamp.clone());
            }
        }
        state
    }
}

/// The full entry list as typed pa-types entries (wire-identical JSON
/// round-trip; unknown kinds degrade to `FileEntry::Unknown`).
#[must_use]
pub fn file_entries(store: &SessionFile) -> Vec<FileEntry> {
    store
        .entries()
        .iter()
        .filter_map(|entry| serde_json::to_value(entry).ok())
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect()
}

/// `get_session_tree`: every entry in file order with its active label, the
/// wire `flatNodes` shape.
#[must_use]
pub fn flat_tree(store: &SessionFile) -> Vec<Value> {
    let labels = LabelState::from_entries(store.entries());
    store
        .entries()
        .iter()
        .map(|entry| {
            let entry = serde_json::to_value(entry).unwrap_or(Value::Null);
            let mut node = json!({ "entry": entry });
            if let Some(id) = entry.get("id").and_then(Value::as_str)
                && let Some(label) = labels.labels.get(id)
            {
                node["label"] = json!(label);
                node["labelTimestamp"] = json!(
                    labels
                        .timestamps
                        .get(id)
                        .map(String::as_str)
                        .unwrap_or_default()
                );
            }
            node
        })
        .collect()
}

/// `get_user_messages_for_forking`: user messages with their text, in file order.
#[must_use]
pub fn user_messages_for_forking(store: &SessionFile) -> Vec<Value> {
    store
        .entries()
        .iter()
        .filter(|entry| entry.type_ == "message")
        .filter_map(|entry| entry.fields.get("message"))
        .filter(|message| message_role(message) == Some("user"))
        .filter_map(|message| {
            let text = message_text(message);
            (!text.is_empty())
                .then_some(json!({ "entryId": entry_id_of(store, message), "text": text }))
        })
        .collect()
}

/// The durable entry id of one message value: messages persist as the only
/// entry kind carrying a `message` field, so the owning entry matches by identity.
fn entry_id_of(store: &SessionFile, message: &Value) -> String {
    store
        .entries()
        .iter()
        .find(|entry| entry.fields.get("message") == Some(message))
        .map(|entry| entry.id.clone())
        .unwrap_or_default()
}

fn message_role(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}

/// Concatenated text of a message's string or text-block content.
fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

impl SessionFile {
    /// `branch`: move the leaf onto an existing entry; the next append
    /// parents from there.
    ///
    /// # Errors
    ///
    /// Returns an error when the target entry does not exist; a `None` id clears the leaf.
    pub fn branch_to(&mut self, id: Option<&str>) -> Result<()> {
        match id {
            Some(id) => {
                if self.entry(id).is_none() {
                    return Err(anyhow!("Entry {id} not found"));
                }
                self.set_leaf(Some(id.to_string()));
            }
            None => self.set_leaf(None),
        }
        Ok(())
    }

    /// `branchWithSummary`: move the leaf, then append the
    /// `branch_summary` entry describing the abandoned branch. Returns the
    /// summary entry id.
    ///
    /// # Errors
    ///
    /// Returns an error when the target does not exist or the summary cannot be persisted.
    pub fn append_branch_summary(
        &mut self,
        from_id: Option<&str>,
        summary: &str,
        details: Option<Value>,
        from_hook: Option<bool>,
        usage: Option<Value>,
        model: Option<(&str, &str)>,
    ) -> Result<String> {
        self.branch_to(from_id)?;
        let mut fields = json!({
            "fromId": from_id.unwrap_or("root"),
            "summary": summary,
            "details": details.unwrap_or(Value::Null),
        });
        if let Some(from_hook) = from_hook {
            fields["fromHook"] = json!(from_hook);
        }
        if let Some(usage) = usage {
            fields["usage"] = usage;
        }
        if let Some((provider, model_id)) = model {
            // The serving model of the summary call: the per-model cost fold
            // bills the row on the model that billed it.
            fields["provider"] = json!(provider);
            fields["modelId"] = json!(model_id);
        }
        self.persist_entry("branch_summary", fields)
    }

    /// `appendLabelChange`: persist the `label` entry for a target and
    /// keep the label state consistent (a null label clears it).
    ///
    /// # Errors
    ///
    /// Returns an error when the target does not exist or the label entry cannot be persisted.
    pub fn append_label_change(&mut self, target_id: &str, label: Option<&str>) -> Result<String> {
        if self.entry(target_id).is_none() {
            return Err(anyhow!("Entry {target_id} not found"));
        }
        let mut fields = json!({ "targetId": target_id });
        match label {
            Some(label) => fields["label"] = json!(label),
            None => fields["label"] = Value::Null,
        }
        self.persist_entry("label", fields)
    }

    /// The root-to-leaf path of the (new) current leaf as typed entries.
    #[must_use]
    pub fn branch_file_entries(&self) -> Vec<FileEntry> {
        self.branch()
            .iter()
            .filter_map(|entry| serde_json::to_value(*entry).ok())
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect()
    }

    /// `createBranchedSession`: write a new session file holding the
    /// root-to-`leaf_id` path, with a new header whose `parentSession` is
    /// this file. The caller re-points the worker at the returned store.
    ///
    /// # Errors
    ///
    /// Returns an error when the leaf does not exist, the lease cannot be acquired, or
    /// the forked file cannot be written.
    pub fn create_branched_file(&self, leaf_id: &str, session_dir: &Path) -> Result<SessionFile> {
        let path = self
            .branch_path_entries(leaf_id)
            .ok_or_else(|| anyhow!("Entry {leaf_id} not found"))?;
        let path_without_labels: Vec<&SessionEntry> =
            path.iter().filter(|entry| entry.type_ != "label").collect();
        let labels = LabelState::from_entries(self.entries());
        let path_ids: Vec<&str> = path_without_labels
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();

        let mut forked = SessionFile::create(
            &self.header.cwd,
            parent_session_of(self),
            self.header.rlm_depth.unwrap_or(0) as u32,
        );
        forked.header.git =
            pa_core::session::manager::capture_git_context(Path::new(&self.header.cwd));
        // Same directory as the source session, like TS `createUniqueSessionFileTarget`.
        let file = session_dir.join(session_file_name(forked.session_id()));
        forked.set_path(file);
        forked.trace_upload = self
            .trace_upload
            .as_ref()
            .and_then(|traces| traces.forked(&forked.path));
        if let Some(lease) = &self.lease {
            forked.lease = Some(lease.acquire_target(&forked.path)?);
        }

        for entry in &path_without_labels {
            forked.index_entry((*entry).clone());
        }
        // Re-record the carried labels after the path (TS appends them
        // parented onto the path tail, keeping their original timestamps).
        let mut parent = path_without_labels.last().map(|entry| entry.id.clone());
        for id in &path_ids {
            if let Some(label) = labels.labels.get(*id) {
                let entry = SessionEntry {
                    type_: "label".to_string(),
                    id: new_entry_id(&forked.by_id),
                    parent_id: parent.clone(),
                    timestamp: labels
                        .timestamps
                        .get(*id)
                        .cloned()
                        .unwrap_or_else(crate::util::now_iso),
                    fields: json!({ "targetId": id, "label": label }),
                };
                parent = Some(entry.id.clone());
                forked.index_entry(entry);
            }
        }
        forked.rewrite().context("write forked session file")?;
        Ok(forked)
    }

    /// The root-to-`leaf_id` entry path (None when the leaf is unknown),
    /// guarded against a corrupt parent cycle.
    fn branch_path_entries(&self, leaf_id: &str) -> Option<Vec<SessionEntry>> {
        let mut path = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut current = self.entry(leaf_id).cloned();
        while let Some(entry) = current {
            if !visited.insert(entry.id.clone()) {
                break;
            }
            current = entry
                .parent_id
                .as_deref()
                .and_then(|id| self.entry(id).cloned());
            path.push(entry);
        }
        path.reverse();
        (!path.is_empty()).then_some(path)
    }

    /// In-memory fork: replace this store's entries with the root-to-`leaf_id`
    /// path, carrying the labels of the kept entries.
    ///
    /// # Errors
    ///
    /// Returns an error when the leaf does not exist (a `None` id clears and never errors).
    pub fn replace_with_branch(&mut self, leaf_id: Option<&str>) -> Result<()> {
        let path: Vec<SessionEntry> = match leaf_id {
            Some(leaf_id) => self
                .branch_path_entries(leaf_id)
                .ok_or_else(|| anyhow!("Entry {leaf_id} not found"))?,
            None => Vec::new(),
        };
        let labels = LabelState::from_entries(self.entries());
        let path_without_labels: Vec<SessionEntry> = path
            .into_iter()
            .filter(|entry| entry.type_ != "label")
            .collect();
        let path_ids: Vec<String> = path_without_labels
            .iter()
            .map(|entry| entry.id.clone())
            .collect();
        self.clear_index();
        for entry in path_without_labels {
            self.index_entry(entry);
        }
        let mut parent = self.leaf_id().map(str::to_string);
        for id in &path_ids {
            if let Some(label) = labels.labels.get(id) {
                let entry = SessionEntry {
                    type_: "label".to_string(),
                    id: new_entry_id(&self.by_id),
                    parent_id: parent.clone(),
                    timestamp: labels
                        .timestamps
                        .get(id)
                        .cloned()
                        .unwrap_or_else(crate::util::now_iso),
                    fields: json!({ "targetId": id, "label": label }),
                };
                parent = Some(entry.id.clone());
                self.index_entry(entry);
            }
        }
        Ok(())
    }
}

/// The `parentSession` of a forked header: the source file's path; empty
/// for an in-memory session.
fn parent_session_of(store: &SessionFile) -> Option<&str> {
    (!store.path.as_os_str().is_empty())
        .then(|| store.path.to_str())
        .flatten()
}

/// Extract the plain text of a user-message entry (string or text-block content).
#[must_use]
pub fn user_entry_text(entry: &SessionEntry) -> Option<String> {
    if entry.type_ != "message" {
        return None;
    }
    let message = entry.fields.get("message")?;
    if message_role(message) != Some("user") {
        return None;
    }
    Some(message_text(message))
}

/// One user prompt on the active branch (`/rewind`'s picker row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchUserPrompt {
    pub entry_id: String,
    pub text: String,
    /// When the prompt's entry was written (Unix ms): its file checkpoint.
    pub timestamp_ms: u64,
}

/// The user prompts with text on the active branch, oldest first. A prompt
/// whose entry time does not parse is left out (it names no checkpoint).
#[must_use]
pub fn branch_user_prompts(store: &SessionFile) -> Vec<BranchUserPrompt> {
    store
        .branch()
        .into_iter()
        .filter_map(|entry| {
            let text = user_entry_text(entry).filter(|text| !text.trim().is_empty())?;
            Some(BranchUserPrompt {
                entry_id: entry.id.clone(),
                text,
                timestamp_ms: crate::util::iso_to_unix_ms(&entry.timestamp)?,
            })
        })
        .collect()
}

/// The typed-entry form of one store entry (None when it does not
/// round-trip; unknown kinds still parse as `FileEntry::Unknown`).
#[must_use]
pub fn entry_as_file_entry(entry: &SessionEntry) -> Option<FileEntry> {
    serde_json::to_value(entry)
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
}

/// The serialized wire form of one store entry (`set_session_entry_label`
/// responses and the flat-tree node `entry` field).
#[must_use]
pub fn entry_json(entry: &SessionEntry) -> Value {
    serde_json::to_value(entry).unwrap_or(Value::Null)
}
