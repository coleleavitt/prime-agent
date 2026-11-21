//! Host requests for `rlm.models.*`: the kernel's face of [`super::store`]
//! and [`super::discovery`], so an agent changes `models.json` through the
//! one writer instead of rewriting the file. A refused change comes back as
//! `{"error": <message>, "code": <stable>}` for the runtime to raise as
//! `rlm.ModelsError`. `models.list` never returns a key, only whether one
//! is configured.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::store::{Edit, StoreError};
use crate::kernel::shared::{HostRequestHandlers, HostRequestPayload, host_handler};

/// Every host-request name this module answers.
pub const MODELS_HOST_REQUESTS: &[&str] = &[
    "models.list",
    "models.set_provider",
    "models.add",
    "models.remove",
    "models.import",
    "models.discover",
    "models.split",
];

/// Register the `models.*` handlers against `agent_dir/models.json`.
pub fn register_host_handlers(handlers: &mut HostRequestHandlers, agent_dir: &Path) {
    let models_json = Arc::new(agent_dir.join("models.json"));
    for &name in MODELS_HOST_REQUESTS {
        let models_json = Arc::clone(&models_json);
        handlers.register(
            name,
            host_handler(move |payload| {
                let models_json = Arc::clone(&models_json);
                async move { Ok(dispatch(name, &models_json, &payload).await) }
            }),
        );
    }
}

fn code(error: &StoreError) -> &'static str {
    match error {
        StoreError::Invalid(_) => "invalid",
        StoreError::HasComments { .. } => "has_comments",
        StoreError::Io(_) => "io",
    }
}

fn refused(error: &StoreError) -> Value {
    json!({ "error": error.to_string(), "code": code(error) })
}

fn text<'a>(data: &'a Value, key: &str) -> Result<&'a str, StoreError> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| StoreError::Invalid(format!("`{key}` is required")))
}

fn dry_run(data: &Value) -> bool {
    data.get("dryRun").and_then(Value::as_bool).unwrap_or(false)
}

async fn dispatch(request: &str, models_json: &Path, payload: &HostRequestPayload) -> Value {
    let data = &payload.data;
    let outcome: Result<Value, StoreError> = async {
        let edit = match request {
            "models.list" => return Ok(list(models_json)),
            "models.discover" => {
                let found =
                    super::discovery::discover(models_json, text(data, "provider")?, dry_run(data))
                        .await?;
                return Ok(serde_json::to_value(found).unwrap_or_default());
            }
            "models.split" => {
                let wanted: Vec<String> = data
                    .get("providers")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                let outcome = super::store::split(models_json, &wanted, dry_run(data))?;
                return Ok(serde_json::to_value(outcome).unwrap_or_default());
            }
            "models.set_provider" => Edit::SetProvider {
                name: text(data, "name")?.to_string(),
                fields: data
                    .get("fields")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_else(Map::new),
            },
            "models.add" => Edit::AddModel {
                provider: text(data, "provider")?.to_string(),
                model: data
                    .get("model")
                    .cloned()
                    .ok_or_else(|| StoreError::Invalid("`model` is required".to_string()))?,
            },
            "models.remove" => match data.get("id").and_then(Value::as_str) {
                Some(id) => Edit::RemoveModel {
                    provider: text(data, "provider")?.to_string(),
                    id: id.to_string(),
                },
                None => Edit::RemoveProvider {
                    name: text(data, "provider")?.to_string(),
                },
            },
            "models.import" => Edit::Import {
                document: data
                    .get("document")
                    .cloned()
                    .ok_or_else(|| StoreError::Invalid("`document` is required".to_string()))?,
            },
            other => {
                return Err(StoreError::Invalid(format!(
                    "models host request: unknown operation `{other}`"
                )));
            }
        };
        let outcome = super::store::apply(models_json, &[edit], dry_run(data))?;
        Ok(serde_json::to_value(outcome).unwrap_or_default())
    }
    .await;
    outcome.unwrap_or_else(|error| refused(&error))
}

/// The configured providers: settings without the key, authored and
/// discovered model counts, and the load error when the document does not
/// load.
fn list(models_json: &Path) -> Value {
    let loaded = super::document::load(models_json);
    let authored: Value = std::fs::read_to_string(models_json)
        .ok()
        .and_then(|text| serde_json::from_str(&super::custom::strip_json_comments(&text)).ok())
        .unwrap_or(Value::Null);
    let providers: Vec<Value> = authored["providers"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, provider)| {
            let discovered: Option<super::document::DiscoveredFile> =
                std::fs::read(super::document::discovered_path(models_json, name))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok());
            json!({
                "name": name,
                "baseUrl": provider.get("baseUrl"),
                "api": provider.get("api"),
                "apiKeySet": provider.get("apiKey").is_some(),
                "models": provider["models"].as_array().map_or(0, Vec::len),
                "discovered": discovered.as_ref().map_or(0, |file| file.models.len()),
                "discoveredAt": discovered.as_ref().map(|file| file.fetched_at),
            })
        })
        .collect();
    json!({
        "path": models_json.display().to_string(),
        "providers": providers,
        "loadError": loaded.error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(handlers: &HostRequestHandlers, request: &str, data: Value) -> Value {
        let handler = handlers.get(request).unwrap().clone();
        handler(HostRequestPayload { data }).await.unwrap()
    }

    #[tokio::test]
    async fn the_kernel_changes_models_json_through_the_store_and_never_sees_keys() {
        let dir = tempfile::tempdir().unwrap();
        let mut handlers = HostRequestHandlers::new();
        register_host_handlers(&mut handlers, dir.path());
        let set = call(
            &handlers,
            "models.set_provider",
            json!({"name": "gw", "fields": {"baseUrl": "http://127.0.0.1:1/v1",
                   "api": "openai-completions", "apiKey": "secret-literal"}}),
        )
        .await;
        assert_eq!(set["written"], true, "{set}");
        let added = call(
            &handlers,
            "models.add",
            json!({"provider": "gw", "model": {"id": "m", "contextWindow": 8192}}),
        )
        .await;
        assert_eq!(added["changes"][0]["modelsAdded"], json!(["m"]));
        let listed = call(&handlers, "models.list", json!({})).await;
        assert_eq!(listed["providers"][0]["apiKeySet"], true);
        assert_eq!(listed["providers"][0]["models"], 1);
        assert!(!listed.to_string().contains("secret-literal"));
        let refused = call(
            &handlers,
            "models.add",
            json!({"provider": "nope", "model": {"id": "x"}}),
        )
        .await;
        assert_eq!(refused["code"], "invalid");
        let removed = call(
            &handlers,
            "models.remove",
            json!({"provider": "gw", "dryRun": true}),
        )
        .await;
        assert_eq!(removed["written"], false);
        assert_eq!(removed["changes"][0]["removed"], true);
    }
}
