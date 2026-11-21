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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listings_of_each_shape_name_their_models_once() {
        let openai = serde_json::json!({"data": [
            {"id": "a", "context_length": 32_768}, {"id": "b"}, {"id": "a"}
        ]});
        let ids = |models: Vec<ModelDefinition>| -> Vec<String> {
            models.into_iter().map(|model| model.id).collect()
        };
        let parsed = parse_listing(&openai);
        assert_eq!(parsed[0].context_window, Some(32_768));
        assert_eq!(ids(parsed), ["a", "b"]);
        let ollama = serde_json::json!({"models": [{"name": "qwen3:8b"}]});
        assert_eq!(ids(parse_listing(&ollama)), ["qwen3:8b"]);
        assert_eq!(ids(parse_listing(&serde_json::json!(["x"]))), ["x"]);
        assert!(parse_listing(&serde_json::json!({"error": "no"})).is_empty());
    }

    #[test]
    fn a_relisting_keeps_stored_fields_and_reports_the_difference() {
        let previous = DiscoveredFile {
            provider: "gw".to_string(),
            models: vec![
                ModelDefinition {
                    id: "a".to_string(),
                    context_window: Some(9_000),
                    ..ModelDefinition::default()
                },
                ModelDefinition {
                    id: "gone".to_string(),
                    ..ModelDefinition::default()
                },
            ],
            ..DiscoveredFile::default()
        };
        let listed = parse_listing(&serde_json::json!({"data": [{"id": "a"}, {"id": "new"}]}));
        let (models, added, removed) = merge(&previous, listed);
        assert_eq!(models[0].context_window, Some(9_000));
        assert_eq!(added, ["new"]);
        assert_eq!(removed, ["gone"]);
    }

    /// A local server's listing lands in the discovered file and the
    /// registry loads it under the provider.
    #[tokio::test]
    async fn discover_lists_a_local_server_into_the_discovered_file() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let read = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]).to_string();
            let body = r#"{"data":[{"id":"m1"},{"id":"m2","context_length":64000}]}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            request
        });
        let dir = tempfile::tempdir().unwrap();
        let models_json = dir.path().join("models.json");
        std::fs::write(
            &models_json,
            format!(
                r#"{{"providers": {{"local": {{"baseUrl": "http://127.0.0.1:{port}/v1", "api": "openai-completions", "apiKey": "literal-key"}}}}}}"#
            ),
        )
        .unwrap();
        let found = discover(&models_json, "local", false).await.unwrap();
        let request = server.await.unwrap();
        assert!(request.starts_with("GET /v1/models "), "{request}");
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer literal-key")
        );
        assert_eq!(found.added, ["m1", "m2"]);
        assert_eq!(found.total, 2);
        let loaded = super::super::document::load(&models_json);
        assert!(loaded.error.is_none(), "{:?}", loaded.error);
        let models = loaded.config.as_ref().unwrap().providers["local"]
            .models
            .clone()
            .unwrap();
        assert_eq!(models[1].context_window, Some(64_000));
    }

    #[tokio::test]
    async fn discover_refuses_unknown_providers_and_unsafe_names() {
        let dir = tempfile::tempdir().unwrap();
        let models_json = dir.path().join("models.json");
        std::fs::write(&models_json, r#"{"providers": {}}"#).unwrap();
        assert!(discover(&models_json, "nope", true).await.is_err());
        assert!(discover(&models_json, "../x", true).await.is_err());
    }
}
