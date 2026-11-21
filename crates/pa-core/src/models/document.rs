//! The custom-model document the registry loads: `models.json` with each
//! provider's discovered models (`models/discovered/<provider>.json`) under
//! its authored ones, parsed and validated once per change of those files
//! and shared by every registry in the process.
//!
//! A model turn used to build two or three registries, each reading and
//! parsing `models.json` twice; a worker's create-time refresh parsed it
//! about six times. The inputs are still read on every load (a 44 KB file
//! is cheap to read, and its hash is what decides), but parsing, composing
//! and validating happen once per distinct content. A document that fails
//! to load is logged once per content, instead of the registry silently
//! falling back to the built-in models.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde::{Deserialize, Serialize};

use super::custom::{ModelDefinition, ModelsConfig, parse_models_config, validate_config};

/// One provider's discovered models, as `discovery` writes them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiscoveredFile {
    pub provider: String,
    /// Milliseconds since the epoch of the listing.
    pub fetched_at: u64,
    /// The URL listed (no credentials).
    pub source: String,
    pub models: Vec<ModelDefinition>,
}

/// The loaded document: the composed config, or why there is none.
#[derive(Debug, Default)]
pub(crate) struct Loaded {
    /// `None` without a `models.json`, or when it failed to load.
    pub(crate) config: Option<ModelsConfig>,
    /// The parse or validation error, as the registry reports it.
    pub(crate) error: Option<String>,
}

/// Where `models_json`'s discovered files live.
#[must_use]
pub fn discovered_dir(models_json: &Path) -> PathBuf {
    models_json
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("models")
        .join("discovered")
}

/// The discovered file of `provider` beside `models_json`.
#[must_use]
pub fn discovered_path(models_json: &Path, provider: &str) -> PathBuf {
    discovered_dir(models_json).join(format!("{provider}.json"))
}

/// Whether `provider` names a discovered file safely (no path separators).
#[must_use]
pub fn valid_provider_name(provider: &str) -> bool {
    !provider.is_empty()
        && provider != "."
        && provider != ".."
        && provider
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The discovered files beside `models_json`, by provider, with their raw
/// bytes (for the fingerprint).
fn discovered_inputs(models_json: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let Ok(entries) = std::fs::read_dir(discovered_dir(models_json)) else {
        return Vec::new();
    };
    let mut inputs: Vec<(PathBuf, Vec<u8>)> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter_map(|path| std::fs::read(&path).ok().map(|bytes| (path, bytes)))
        .collect();
    inputs.sort_by(|a, b| a.0.cmp(&b.0));
    inputs
}

/// `config` with each provider's discovered models appended after its
/// authored ones; an authored id wins, and a discovered file whose provider
/// is not in `config` is ignored.
pub(crate) fn compose(config: &mut ModelsConfig, discovered: &[DiscoveredFile]) {
    for file in discovered {
        let Some(provider) = config.providers.get_mut(&file.provider) else {
            continue;
        };
        let models = provider.models.get_or_insert_with(Vec::new);
        let authored: std::collections::HashSet<String> =
            models.iter().map(|model| model.id.clone()).collect();
        models.extend(
            file.models
                .iter()
                .filter(|model| !authored.contains(&model.id))
                .cloned(),
        );
    }
}

fn built_in_provider(provider: &str) -> bool {
    !pa_ai::models_generated::get_models(provider).is_empty()
}

/// Read, compose and validate the document of `models_json` (uncached).
fn load_uncached(models_json: &Path, content: &str, discovered: &[(PathBuf, Vec<u8>)]) -> Loaded {
    let mut config = match parse_models_config(content) {
        Ok(config) => config,
        Err(error) => {
            return Loaded {
                config: None,
                error: Some(error),
            };
        }
    };
    let files: Vec<DiscoveredFile> = discovered
        .iter()
        .filter_map(
            |(path, bytes)| match serde_json::from_slice::<DiscoveredFile>(bytes) {
                Ok(file) => Some(file),
                Err(error) => {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "discovered models file is not valid; ignored"
                    );
                    None
                }
            },
        )
        .collect();
    compose(&mut config, &files);
    if let Err(error) = validate_config(&config, &built_in_provider) {
        return Loaded {
            config: None,
            error: Some(format!("{error}\n\nFile: {}", models_json.display())),
        };
    }
    Loaded {
        config: Some(config),
        error: None,
    }
}

type Cache = Mutex<HashMap<PathBuf, (u64, Arc<Loaded>)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(Cache::default)
}

/// The loaded document of `models_json`, parsed once per distinct content of
/// it and its discovered files.
pub(crate) fn load(models_json: &Path) -> Arc<Loaded> {
    let content = match std::fs::read(models_json) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Arc::new(Loaded::default());
        }
        Err(_) => {
            return Arc::new(Loaded {
                config: None,
                error: Some(format!(
                    "Failed to load models.json\n\nFile: {}",
                    models_json.display()
                )),
            });
        }
    };
    let discovered = discovered_inputs(models_json);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut hasher);
    discovered.hash(&mut hasher);
    let fingerprint = hasher.finish();
    if let Some((known, loaded)) = cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(models_json)
        && *known == fingerprint
    {
        return Arc::clone(loaded);
    }
    let text = String::from_utf8_lossy(&content);
    let loaded = Arc::new(load_uncached(models_json, &text, &discovered));
    if let Some(error) = &loaded.error {
        tracing::warn!(
            path = %models_json.display(),
            %error,
            "models.json does not load; only the built-in models are available until it is fixed"
        );
    }
    cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            models_json.to_path_buf(),
            (fingerprint, Arc::clone(&loaded)),
        );
    loaded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, value: &serde_json::Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }

    fn ids(loaded: &Loaded, provider: &str) -> Vec<String> {
        loaded.config.as_ref().unwrap().providers[provider]
            .models
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|model| model.id.clone())
            .collect()
    }

    #[test]
    fn discovered_models_join_their_provider_under_the_authored_ones() {
        let dir = tempfile::tempdir().unwrap();
        let models_json = dir.path().join("models.json");
        write(
            &models_json,
            &serde_json::json!({"providers": {"gw": {
                "baseUrl": "http://127.0.0.1:1/v1", "apiKey": "K", "api": "openai-completions",
                "models": [{"id": "a", "contextWindow": 9000}]
            }}}),
        );
        write(
            &discovered_path(&models_json, "gw"),
            &serde_json::json!({"provider": "gw", "fetchedAt": 1, "source": "x",
                "models": [{"id": "a", "contextWindow": 1}, {"id": "b"}]}),
        );
        write(
            &discovered_path(&models_json, "orphan"),
            &serde_json::json!({"provider": "orphan", "models": [{"id": "z"}]}),
        );
        let loaded = load(&models_json);
        assert_eq!(loaded.error, None);
        assert_eq!(ids(&loaded, "gw"), ["a", "b"]);
        let config = loaded.config.as_ref().unwrap();
        assert_eq!(
            config.providers["gw"].models.as_ref().unwrap()[0].context_window,
            Some(9_000),
            "the authored model wins"
        );
        assert!(!config.providers.contains_key("orphan"));
    }

    #[test]
    fn the_same_content_is_parsed_once_and_a_change_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let models_json = dir.path().join("models.json");
        let document = |id: &str| {
            serde_json::json!({"providers": {"gw": {
                "baseUrl": "http://127.0.0.1:1/v1", "apiKey": "K", "api": "openai-completions",
                "models": [{"id": id}]
            }}})
        };
        write(&models_json, &document("a"));
        let first = load(&models_json);
        assert!(Arc::ptr_eq(&first, &load(&models_json)), "cached");
        write(&models_json, &document("b"));
        assert_eq!(ids(&load(&models_json), "gw"), ["b"]);
    }

    #[test]
    fn an_invalid_document_reports_its_error_and_a_missing_one_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let models_json = dir.path().join("models.json");
        assert!(load(&models_json).config.is_none());
        assert!(load(&models_json).error.is_none());
        write(
            &models_json,
            &serde_json::json!({"providers": {"gw": {"models": [{"id": "a"}]}}}),
        );
        let loaded = load(&models_json);
        assert!(loaded.config.is_none());
        assert!(loaded.error.as_deref().unwrap().contains("baseUrl"));
    }

    #[test]
    fn provider_names_with_separators_are_refused() {
        assert!(valid_provider_name("glm5"));
        assert!(valid_provider_name("frontier-gw_2.x"));
        assert!(!valid_provider_name("../x"));
        assert!(!valid_provider_name("a/b"));
        assert!(!valid_provider_name(".."));
        assert!(!valid_provider_name(""));
    }
}
