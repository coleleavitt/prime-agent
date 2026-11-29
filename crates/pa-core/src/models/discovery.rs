//! Discovery: list a configured provider's models from the server and keep
//! the list in `models/discovered/<provider>.json`, apart from the
//! hand-written `models.json` (which keeps only the provider's settings).
//! The registry loads discovered models under the authored ones
//! (`document::compose`). `docs/models-config-design.md`.

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use super::custom::{ModelDefinition, ProviderConfig, parse_models_config};
use super::document::{DiscoveredFile, discovered_path, valid_provider_name};
use super::store::StoreError;

/// How long one listing may take.
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// What a discovery found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Discovery {
    pub provider: String,
    /// The URL listed.
    pub source: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// How many models the provider lists now.
    pub total: usize,
    pub written: bool,
}

/// Write `file` to `path` (private, atomic).
///
/// # Errors
///
/// I/O errors of the write.
pub fn write_discovered(path: &Path, file: &DiscoveredFile) -> Result<(), StoreError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = serde_json::to_string_pretty(file)
        .map_err(|error| StoreError::Invalid(error.to_string()))?;
    text.push('\n');
    crate::settings::storage::atomic_write(path, &text)
        .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))
}

/// The listing request for `provider`: its URL and headers (credentials
/// resolved like the registry resolves them: `!command`, env var, literal).
fn request(
    name: &str,
    provider: &ProviderConfig,
) -> Result<(String, Vec<(String, String)>), StoreError> {
    let base = provider
        .base_url
        .as_deref()
        .ok_or_else(|| StoreError::Invalid(format!("provider {name} has no baseUrl")))?
        .trim_end_matches('/');
    let key = provider
        .api_key
        .as_deref()
        .and_then(crate::auth::resolve_config_value::resolve_config_value);
    let anthropic = provider.api.as_deref() == Some("anthropic-messages");
    let url = if anthropic && !base.ends_with("/v1") {
        format!("{base}/v1/models")
    } else {
        format!("{base}/models")
    };
    let mut headers = Vec::new();
    for (header, value) in provider.headers.iter().flatten() {
        if let Some(value) = crate::auth::resolve_config_value::resolve_config_value(value) {
            headers.push((header.clone(), value));
        }
    }
    if let Some(key) = key {
        if anthropic {
            headers.push(("x-api-key".to_string(), key));
            headers.push(("anthropic-version".to_string(), "2023-06-01".to_string()));
        } else {
            headers.push(("authorization".to_string(), format!("Bearer {key}")));
        }
    }
    Ok((url, headers))
}

/// The models a listing names: the `{"data": [{"id"}]}` shape
/// (chat-completions servers and Anthropic), a bare list, or `{"models": [{"name"}]}`
/// (Ollama); sizes
/// when the server reports them.
pub(crate) fn parse_listing(body: &Value) -> Vec<ModelDefinition> {
    let entries = body
        .get("data")
        .or_else(|| body.get("models"))
        .unwrap_or(body)
        .as_array()
        .cloned()
        .unwrap_or_default();
    let number = |entry: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|key| entry.get(*key).and_then(Value::as_u64))
            .filter(|value| *value > 0)
    };
    let mut seen = std::collections::HashSet::new();
    entries
        .iter()
        .filter_map(|entry| {
            let id = entry
                .get("id")
                .or_else(|| entry.get("name"))
                .or_else(|| entry.get("model"))
                .and_then(Value::as_str)
                .or_else(|| entry.as_str())?
                .to_string();
            if id.is_empty() || !seen.insert(id.clone()) {
                return None;
            }
            Some(ModelDefinition {
                name: entry
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                context_window: number(
                    entry,
                    &["context_length", "context_window", "max_model_len"],
                ),
                max_tokens: number(entry, &["max_completion_tokens", "max_output_tokens"]),
                id,
                ..ModelDefinition::default()
            })
        })
        .collect()
}

/// `listed` over the previous discovered file: a model listed before keeps
/// its stored fields, a new one comes as listed, one no longer listed goes.
fn merge(
    previous: &DiscoveredFile,
    listed: Vec<ModelDefinition>,
) -> (Vec<ModelDefinition>, Vec<String>, Vec<String>) {
    let previous_ids: std::collections::HashSet<&str> = previous
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    let listed_ids: std::collections::HashSet<String> =
        listed.iter().map(|model| model.id.clone()).collect();
    let added = listed
        .iter()
        .filter(|model| !previous_ids.contains(model.id.as_str()))
        .map(|model| model.id.clone())
        .collect();
    let removed = previous
        .models
        .iter()
        .filter(|model| !listed_ids.contains(&model.id))
        .map(|model| model.id.clone())
        .collect();
    let models = listed
        .into_iter()
        .map(|model| {
            previous
                .models
                .iter()
                .find(|stored| stored.id == model.id)
                .cloned()
                .unwrap_or(model)
        })
        .collect();
    (models, added, removed)
}

/// List `provider`'s models from its server and store them in its
/// discovered file (`dry_run`: report only).
///
/// # Errors
///
/// [`StoreError::Invalid`] for a provider that is not in `models.json`, has
/// no `baseUrl`, or whose server does not answer with a model list.
pub async fn discover(
    models_json: &Path,
    provider: &str,
    dry_run: bool,
) -> Result<Discovery, StoreError> {
    if !valid_provider_name(provider) {
        return Err(StoreError::Invalid(format!(
            "provider {provider} cannot name a discovered file (letters, digits, '-', '_', '.')"
        )));
    }
    let content = std::fs::read_to_string(models_json)?;
    let config = parse_models_config(&content).map_err(StoreError::Invalid)?;
    let entry = config.providers.get(provider).ok_or_else(|| {
        StoreError::Invalid(format!(
            "no provider {provider} in models.json; set it up first"
        ))
    })?;
    let (url, headers) = request(provider, entry)?;
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|error| StoreError::Invalid(error.to_string()))?;
    let mut builder = client.get(&url);
    for (header, value) in &headers {
        builder = builder.header(header, value);
    }
    let response = builder
        .send()
        .await
        .map_err(|error| StoreError::Invalid(format!("listing {url} failed: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(StoreError::Invalid(format!(
            "listing {url} answered {status}"
        )));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|error| StoreError::Invalid(format!("listing {url} is not JSON: {error}")))?;
    let listed = parse_listing(&body);
    if listed.is_empty() {
        return Err(StoreError::Invalid(format!(
            "listing {url} named no models"
        )));
    }
    let path = discovered_path(models_json, provider);
    let previous: DiscoveredFile = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let (models, added, removed) = merge(&previous, listed);
    let total = models.len();
    if !dry_run {
        write_discovered(
            &path,
            &DiscoveredFile {
                provider: provider.to_string(),
                fetched_at: u64::try_from(pa_agent::now_ms()).unwrap_or_default(),
                source: url.clone(),
                models,
            },
        )?;
    }
    Ok(Discovery {
        provider: provider.to_string(),
        source: url,
        added,
        removed,
        total,
        written: !dry_run,
    })
}
