//! The one writer of `models.json`: every change is an [`Edit`] applied to
//! the document as JSON (keys the schema does not know survive), checked
//! with the reader's own validation against the document the registry will
//! load (with the discovered models), and written under a lock, atomically,
//! after one backup of the previous version.
//!
//! Before this there was no writer: agents rewrote the whole file from
//! Python, which left nine `.bak` copies, mixed hand-written providers with
//! hundreds of listed models, and let a bad write reach the registry, which
//! then fell back to the built-in models without saying so.
//! `docs/models-config-design.md`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use super::custom::{ModelDefinition, ModelsConfig, validate_config};
use super::document::{DiscoveredFile, compose, discovered_path, valid_provider_name};

/// One change to `models.json`.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// Set provider-level keys (`baseUrl`, `api`, `apiKey`, `headers`,
    /// `compat`, `name`, `authHeader`, `modelOverrides`), creating the
    /// provider; a `null` value removes the key.
    SetProvider {
        name: String,
        fields: Map<String, Value>,
    },
    /// Add a model to a provider, replacing one with the same id.
    AddModel { provider: String, model: Value },
    /// Remove one model of a provider.
    RemoveModel { provider: String, id: String },
    /// Remove a provider and its models.
    RemoveProvider { name: String },
    /// Merge a whole document: each provider's keys are set and its models
    /// added (by id), as the edits above would.
    Import { document: Value },
}

/// What an edit did to one provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub provider: String,
    pub created: bool,
    pub removed: bool,
    pub keys_changed: Vec<String>,
    pub models_added: Vec<String>,
    pub models_removed: Vec<String>,
    pub models_changed: Vec<String>,
}

/// The outcome of [`apply`] or [`split`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub changes: Vec<Change>,
    /// Whether a file was written (false on a dry run or when nothing
    /// changed).
    pub written: bool,
    /// The copy of the previous `models.json`, when one was made.
    pub backup: Option<PathBuf>,
}

/// Why a write was refused.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{0}")]
    Invalid(String),
    #[error(
        "{path} has comments or trailing commas, which a rewrite would drop; edit it by hand or remove them first"
    )]
    HasComments { path: PathBuf },
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

fn invalid(message: impl Into<String>) -> StoreError {
    StoreError::Invalid(message.into())
}

/// The lock that serializes writers of `models_json`.
fn lock(models_json: &Path) -> Result<std::fs::File, StoreError> {
    if let Some(parent) = models_json.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(PathBuf::from(format!("{}.lock", models_json.display())))?;
    crate::platform::lock_exclusive(&file)?;
    Ok(file)
}

/// The current document (`{"providers": {}}` when there is none).
fn read_document(models_json: &Path) -> Result<Value, StoreError> {
    let content = match std::fs::read_to_string(models_json) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_json::json!({ "providers": {} }));
        }
        Err(error) => return Err(error.into()),
    };
    if content.trim().is_empty() {
        return Ok(serde_json::json!({ "providers": {} }));
    }
    match serde_json::from_str::<Value>(&content) {
        Ok(document) if document.is_object() => Ok(document),
        Ok(_) => Err(invalid("models.json is not a JSON object")),
        Err(_) => {
            if serde_json::from_str::<Value>(&super::custom::strip_json_comments(&content)).is_ok()
            {
                Err(StoreError::HasComments {
                    path: models_json.to_path_buf(),
                })
            } else {
                Err(invalid(format!(
                    "{} is not valid JSON; fix it by hand first",
                    models_json.display()
                )))
            }
        }
    }
}

fn providers(document: &mut Value) -> Result<&mut Map<String, Value>, StoreError> {
    let object = document
        .as_object_mut()
        .ok_or_else(|| invalid("models.json is not a JSON object"))?;
    object
        .entry("providers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| invalid("\"providers\" is not an object"))
}

fn model_id(model: &Value) -> Option<&str> {
    model.get("id").and_then(Value::as_str)
}

fn set_provider(
    document: &mut Value,
    name: &str,
    fields: &Map<String, Value>,
) -> Result<(), StoreError> {
    if name.is_empty() {
        return Err(invalid("a provider needs a name"));
    }
    let provider = providers(document)?
        .entry(name.to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| invalid(format!("provider {name} is not an object")))?;
    for (key, value) in fields {
        if key == "models" {
            return Err(invalid("set models with add/remove, not as a provider key"));
        }
        if value.is_null() {
            provider.remove(key);
        } else {
            provider.insert(key.clone(), value.clone());
        }
    }
    Ok(())
}

fn add_model(document: &mut Value, provider: &str, model: &Value) -> Result<(), StoreError> {
    let id = model_id(model)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid("a model needs a non-empty \"id\""))?
        .to_string();
    serde_json::from_value::<ModelDefinition>(model.clone())
        .map_err(|error| invalid(format!("model {id}: {error}")))?;
    let entry = providers(document)?
        .get_mut(provider)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            invalid(format!(
                "no provider {provider} in models.json; set it up first (baseUrl, api, apiKey)"
            ))
        })?;
    let models = entry
        .entry("models")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| invalid(format!("provider {provider}: \"models\" is not a list")))?;
    match models
        .iter()
        .position(|existing| model_id(existing) == Some(id.as_str()))
    {
        Some(index) => models[index] = model.clone(),
        None => models.push(model.clone()),
    }
    Ok(())
}

fn remove_model(document: &mut Value, provider: &str, id: &str) -> Result<(), StoreError> {
    let models = providers(document)?
        .get_mut(provider)
        .and_then(|entry| entry.get_mut("models"))
        .and_then(Value::as_array_mut)
        .ok_or_else(|| invalid(format!("provider {provider} lists no models")))?;
    let before = models.len();
    models.retain(|model| model_id(model) != Some(id));
    if models.len() == before {
        return Err(invalid(format!("provider {provider} has no model {id}")));
    }
    Ok(())
}

fn apply_edit(document: &mut Value, edit: &Edit) -> Result<(), StoreError> {
    match edit {
        Edit::SetProvider { name, fields } => set_provider(document, name, fields),
        Edit::AddModel { provider, model } => add_model(document, provider, model),
        Edit::RemoveModel { provider, id } => remove_model(document, provider, id),
        Edit::RemoveProvider { name } => providers(document)?
            .remove(name)
            .map(|_| ())
            .ok_or_else(|| invalid(format!("no provider {name} in models.json"))),
        Edit::Import { document: incoming } => {
            let incoming = incoming
                .get("providers")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid("an imported document needs a \"providers\" object"))?;
            for (name, provider) in incoming {
                let provider = provider
                    .as_object()
                    .ok_or_else(|| invalid(format!("imported provider {name} is not an object")))?;
                let mut fields = provider.clone();
                let models = fields.remove("models");
                set_provider(document, name, &fields)?;
                for model in models
                    .as_ref()
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    add_model(document, name, model)?;
                }
            }
            Ok(())
        }
    }
}

/// The models of one provider in `document`, by id.
fn models_of(document: &Value, provider: &str) -> std::collections::BTreeMap<String, Value> {
    document["providers"][provider]["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| model_id(model).map(|id| (id.to_string(), model.clone())))
        .collect()
}

/// What changed between `before` and `after`, per provider.
fn changes(before: &Value, after: &Value) -> Vec<Change> {
    let names = |document: &Value| -> BTreeSet<String> {
        document["providers"]
            .as_object()
            .map(|providers| providers.keys().cloned().collect())
            .unwrap_or_default()
    };
    let all: BTreeSet<String> = names(before).union(&names(after)).cloned().collect();
    let mut changes = Vec::new();
    for name in all {
        let old = &before["providers"][&name];
        let new = &after["providers"][&name];
        if old == new {
            continue;
        }
        let keys = |value: &Value| -> Map<String, Value> {
            let mut keys = value.as_object().cloned().unwrap_or_default();
            keys.remove("models");
            keys
        };
        let (old_keys, new_keys) = (keys(old), keys(new));
        let key_names: BTreeSet<&String> = old_keys.keys().chain(new_keys.keys()).collect();
        let (old_models, new_models) = (models_of(before, &name), models_of(after, &name));
        changes.push(Change {
            provider: name.clone(),
            created: old.is_null(),
            removed: new.is_null(),
            keys_changed: key_names
                .into_iter()
                .filter(|key| old_keys.get(*key) != new_keys.get(*key))
                .cloned()
                .collect(),
            models_added: new_models
                .keys()
                .filter(|id| !old_models.contains_key(*id))
                .cloned()
                .collect(),
            models_removed: old_models
                .keys()
                .filter(|id| !new_models.contains_key(*id))
                .cloned()
                .collect(),
            models_changed: new_models
                .iter()
                .filter(|(id, model)| old_models.get(*id).is_some_and(|old| old != *model))
                .map(|(id, _)| id.clone())
                .collect(),
        });
    }
    changes
}

/// The discovered files beside `models_json`.
fn discovered(models_json: &Path) -> Vec<DiscoveredFile> {
    let Ok(entries) = std::fs::read_dir(super::document::discovered_dir(models_json)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect()
}

/// Check `document` as the registry will load it: parsed by the reader's
/// schema, composed with `discovered`, validated by `validate_config`.
fn validate(document: &Value, discovered: &[DiscoveredFile]) -> Result<(), StoreError> {
    let mut config: ModelsConfig = serde_json::from_value(document.clone())
        .map_err(|error| invalid(format!("Invalid models.json: {error}")))?;
    compose(&mut config, discovered);
    validate_config(&config, &|provider| {
        !pa_ai::models_generated::get_models(provider).is_empty()
    })
    .map_err(StoreError::Invalid)
}

/// Write `document` over `models_json` after copying the current file to
/// `models.json.bak`; the backup path when one was made.
fn write(models_json: &Path, document: &Value) -> Result<Option<PathBuf>, StoreError> {
    let backup = if models_json.exists() {
        let backup = PathBuf::from(format!("{}.bak", models_json.display()));
        std::fs::copy(models_json, &backup)?;
        Some(backup)
    } else {
        None
    };
    let mut text = serde_json::to_string_pretty(document)
        .map_err(|error| invalid(format!("models.json does not serialize: {error}")))?;
    text.push('\n');
    crate::settings::storage::atomic_write_with(
        models_json,
        &text,
        crate::settings::storage::AtomicWriteOptions { fsync: true },
    )
    .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
    Ok(backup)
}

/// Apply `edits` to `models_json` in order, all or nothing: the result must
/// load as the registry loads it. `dry_run` reports the changes without
/// writing.
///
/// # Errors
///
/// [`StoreError::Invalid`] for an edit that does not apply or a result the
/// registry would reject (with its message), [`StoreError::HasComments`]
/// for a commented file, I/O errors otherwise.
pub fn apply(models_json: &Path, edits: &[Edit], dry_run: bool) -> Result<Outcome, StoreError> {
    let _lock = lock(models_json)?;
    let before = read_document(models_json)?;
    let mut after = before.clone();
    for edit in edits {
        apply_edit(&mut after, edit)?;
    }
    validate(&after, &discovered(models_json))?;
    let changes = changes(&before, &after);
    if dry_run || changes.is_empty() {
        return Ok(Outcome {
            changes,
            written: false,
            backup: None,
        });
    }
    let backup = write(models_json, &after)?;
    Ok(Outcome {
        changes,
        written: true,
        backup,
    })
}

/// Move the model lists of the `wanted` providers (all providers with models when
/// empty) out of `models_json` into their discovered files, merged over
/// what those files list (by id, the moved entry wins). The registry loads
/// the same models before and after; `models.json` keeps only the provider
/// settings, and a later `discover` refreshes the lists.
///
/// # Errors
///
/// As [`apply`]; a provider name that cannot name a file is refused.
pub fn split(models_json: &Path, wanted: &[String], dry_run: bool) -> Result<Outcome, StoreError> {
    let _lock = lock(models_json)?;
    let before = read_document(models_json)?;
    let mut after = before.clone();
    let names: Vec<String> = if wanted.is_empty() {
        before["providers"]
            .as_object()
            .map(|all| {
                all.iter()
                    .filter(|(_, provider)| {
                        provider["models"]
                            .as_array()
                            .is_some_and(|models| !models.is_empty())
                    })
                    .map(|(name, _)| name.clone())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        wanted.to_vec()
    };
    let mut files = Vec::new();
    for name in &names {
        if !valid_provider_name(name) {
            return Err(invalid(format!(
                "provider {name} cannot name a discovered file (letters, digits, '-', '_', '.')"
            )));
        }
        let entry = providers(&mut after)?
            .get_mut(name)
            .and_then(Value::as_object_mut)
            .ok_or_else(|| invalid(format!("no provider {name} in models.json")))?;
        let Some(Value::Array(moved)) = entry.remove("models") else {
            continue;
        };
        let path = discovered_path(models_json, name);
        let mut file: DiscoveredFile = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        file.provider.clone_from(name);
        for model in moved {
            let model: ModelDefinition = serde_json::from_value(model)
                .map_err(|error| invalid(format!("provider {name}: {error}")))?;
            match file
                .models
                .iter()
                .position(|existing| existing.id == model.id)
            {
                Some(index) => file.models[index] = model,
                None => file.models.push(model),
            }
        }
        if file.fetched_at == 0 {
            file.fetched_at = u64::try_from(pa_agent::now_ms()).unwrap_or_default();
        }
        if file.source.is_empty() {
            file.source = "models.json".to_string();
        }
        files.push((path, file));
    }
    // The registry must load the moved models from the new files.
    let mut composed = discovered(models_json);
    composed.retain(|existing| {
        !files
            .iter()
            .any(|(_, file)| file.provider == existing.provider)
    });
    composed.extend(files.iter().map(|(_, file)| file.clone()));
    validate(&after, &composed)?;
    let changes = changes(&before, &after);
    if dry_run || changes.is_empty() {
        return Ok(Outcome {
            changes,
            written: false,
            backup: None,
        });
    }
    for (path, file) in &files {
        super::discovery::write_discovered(path, file)?;
    }
    let backup = write(models_json, &after)?;
    Ok(Outcome {
        changes,
        written: true,
        backup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> Edit {
        let fields = serde_json::json!({
            "baseUrl": "http://127.0.0.1:1/v1", "api": "openai-completions", "apiKey": "GW_KEY"
        });
        Edit::SetProvider {
            name: "gw".to_string(),
            fields: fields.as_object().unwrap().clone(),
        }
    }

    fn model(id: &str) -> Edit {
        Edit::AddModel {
            provider: "gw".to_string(),
            model: serde_json::json!({ "id": id }),
        }
    }

    fn read(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn edits_write_atomically_report_changes_and_keep_one_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        let outcome = apply(&path, &[provider(), model("a")], false).unwrap();
        assert!(outcome.written && outcome.backup.is_none());
        assert_eq!(outcome.changes[0].models_added, ["a"]);
        assert!(outcome.changes[0].created);

        let second = apply(&path, &[model("b"), model("a")], false).unwrap();
        assert_eq!(second.changes[0].models_added, ["b"]);
        assert!(second.changes[0].models_changed.is_empty(), "same entry");
        let backup = second.backup.unwrap();
        assert_eq!(
            read(&backup)["providers"]["gw"]["models"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            read(&path)["providers"]["gw"]["models"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // The registry sees the written models.
        let loaded = super::super::document::load(&path);
        assert!(loaded.error.is_none());
    }

    #[test]
    fn a_dry_run_and_a_refused_edit_leave_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        apply(&path, &[provider(), model("a")], false).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let dry = apply(&path, &[model("b")], true).unwrap();
        assert!(!dry.written);
        assert_eq!(dry.changes[0].models_added, ["b"]);
        // A model on an unknown provider, and a provider the reader would
        // reject (custom models without an apiKey), are refused whole.
        let unknown = Edit::AddModel {
            provider: "nope".to_string(),
            model: serde_json::json!({ "id": "x" }),
        };
        assert!(apply(&path, &[model("c"), unknown], false).is_err());
        let keyless = Edit::SetProvider {
            name: "gw".to_string(),
            fields: serde_json::json!({ "apiKey": null })
                .as_object()
                .unwrap()
                .clone(),
        };
        let error = apply(&path, &[keyless], false).unwrap_err().to_string();
        assert!(error.contains("apiKey"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn unknown_keys_survive_and_comments_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        std::fs::write(
            &path,
            r#"{"x-note": "mine", "providers": {"gw": {"baseUrl": "http://127.0.0.1:1/v1", "api": "openai-completions", "apiKey": "K", "models": [{"id": "a"}]}}}"#,
        )
        .unwrap();
        apply(&path, &[model("b")], false).unwrap();
        assert_eq!(read(&path)["x-note"], "mine");
        std::fs::write(&path, "{\n // mine\n \"providers\": {}\n}\n").unwrap();
        assert!(matches!(
            apply(&path, &[provider()], false),
            Err(StoreError::HasComments { .. })
        ));
    }

    #[test]
    fn import_merges_by_provider_and_model_and_remove_takes_them_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        apply(&path, &[provider(), model("a")], false).unwrap();
        let document = serde_json::json!({"providers": {"gw": {"models": [{"id": "b"}]},
            "other": {"baseUrl": "http://127.0.0.1:2/v1", "api": "openai-completions", "apiKey": "K2",
                      "models": [{"id": "c"}]}}});
        apply(&path, &[Edit::Import { document }], false).unwrap();
        let after = read(&path);
        assert_eq!(
            after["providers"]["gw"]["models"].as_array().unwrap().len(),
            2
        );
        assert_eq!(after["providers"]["gw"]["apiKey"], "GW_KEY");
        let removed = apply(
            &path,
            &[
                Edit::RemoveModel {
                    provider: "gw".to_string(),
                    id: "a".to_string(),
                },
                Edit::RemoveProvider {
                    name: "other".to_string(),
                },
            ],
            false,
        )
        .unwrap();
        assert!(removed.changes.iter().any(|change| change.removed));
        assert!(read(&path)["providers"].get("other").is_none());
    }

    #[test]
    fn split_moves_model_lists_out_and_the_registry_loads_the_same_models() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        apply(&path, &[provider(), model("a"), model("b")], false).unwrap();
        let ids = |path: &Path| -> Vec<String> {
            let loaded = super::super::document::load(path);
            loaded.config.as_ref().unwrap().providers["gw"]
                .models
                .as_deref()
                .unwrap()
                .iter()
                .map(|model| model.id.clone())
                .collect()
        };
        assert_eq!(ids(&path), ["a", "b"]);
        assert!(!split(&path, &[], true).unwrap().written);
        let outcome = split(&path, &[], false).unwrap();
        assert!(outcome.written);
        assert!(read(&path)["providers"]["gw"].get("models").is_none());
        assert_eq!(read(&path)["providers"]["gw"]["apiKey"], "GW_KEY");
        assert_eq!(ids(&path), ["a", "b"]);
        assert!(split(&path, &["../x".to_string()], false).is_err());
    }
}
