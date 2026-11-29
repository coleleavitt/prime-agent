//! The strict `models/catalog.v1.json` schema.
//! `schemaVersion` must be exactly `1`; an entry carrying a `headers`
//! key is invalid (request headers live in the compiled transport
//! templates).

use std::collections::BTreeSet;

use pa_types::JsNumber;
use pa_types::ai::{Model, ModelCompat, ModelCost, ModelInput, ThinkingLevelMap};
use serde::Deserialize;

use crate::compat::is_model_compat;

const MAX_MODEL_CATALOG_MODELS: usize = 20_000;

#[derive(Debug, Clone)]
pub struct ModelCatalogV1 {
    pub schema_version: u64,
    pub models: Vec<Model>,
}

/// How an invalid entry is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidEntries {
    /// Remote refresh: drop bad entries, keep the rest.
    SkipInvalid,
    /// Bundled/strict loads: one bad entry rejects the payload.
    Reject,
}

/// The strict catalog entry schema (TS `strictObject`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CatalogModelSchema {
    id: String,
    name: String,
    api: String,
    provider: String,
    #[serde(rename = "baseUrl")]
    base_url: String,
    reasoning: bool,
    #[serde(default)]
    thinking_level_map: Option<ThinkingLevelMap>,
    input: Vec<ModelInput>,
    cost: CatalogCost,
    #[serde(rename = "contextWindow")]
    context_window: u64,
    #[serde(rename = "maxTokens")]
    max_tokens: u64,
    #[serde(default)]
    featured: Option<bool>,
    #[serde(default)]
    compat: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogCost {
    input: JsNumber,
    output: JsNumber,
    cache_read: JsNumber,
    cache_write: JsNumber,
}

#[derive(Debug, Deserialize)]
struct CatalogEnvelope {
    models: Vec<serde_json::Value>,
}

/// Parse a catalog payload against the strict schema.
///
/// # Errors
///
/// Fails on an unsupported `schemaVersion`, an empty or oversized `models`
/// list, invalid entries, duplicates, or no surviving entry.
pub fn parse_model_catalog(
    value: &serde_json::Value,
    policy: InvalidEntries,
) -> Result<ModelCatalogV1, String> {
    let Some(object) = value.as_object() else {
        return Err("Unsupported model catalog schema version".into());
    };
    if object
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        != Some(1)
    {
        return Err("Unsupported model catalog schema version".into());
    }
    let Some(models) = object.get("models").and_then(serde_json::Value::as_array) else {
        return Err("Invalid model catalog model count".into());
    };
    if models.is_empty() || models.len() > MAX_MODEL_CATALOG_MODELS {
        return Err("Invalid model catalog model count".into());
    }
    // The envelope accepts only the declared keys (schemaVersion literal +
    // the models array); unknown top-level keys are not rejected (TS parity).
    let envelope: CatalogEnvelope = serde_json::from_value(value.clone())
        .map_err(|_| "Invalid model catalog entry".to_string())?;
    let _ = envelope.models.len();

    let mut parsed: Vec<Model> = Vec::with_capacity(models.len());
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for candidate in models {
        let model = match parse_entry(candidate) {
            Ok(model) => model,
            Err(error) => match policy {
                InvalidEntries::SkipInvalid => {
                    tracing::debug!(error, "skipping invalid model catalog entry");
                    continue;
                }
                InvalidEntries::Reject => return Err(error),
            },
        };
        if !seen.insert((model.provider.clone(), model.id.clone())) {
            return Err(format!(
                "Duplicate model catalog entry [\"{}\",\"{}\"]",
                model.provider, model.id
            ));
        }
        parsed.push(model);
    }
    if parsed.is_empty() {
        return Err("Model catalog has no compatible entries".into());
    }
    Ok(ModelCatalogV1 {
        schema_version: 1,
        models: parsed,
    })
}

fn parse_entry(candidate: &serde_json::Value) -> Result<Model, String> {
    let entry: CatalogModelSchema = serde_json::from_value(candidate.clone())
        .map_err(|_| "Invalid model catalog entry".to_string())?;
    validate_entry(&entry)?;
    if !is_model_compat(&entry.api, entry.compat.as_ref()) {
        return Err("Invalid model catalog entry".into());
    }
    Ok(Model {
        id: entry.id,
        name: entry.name,
        api: entry.api,
        provider: entry.provider,
        base_url: entry.base_url,
        reasoning: entry.reasoning,
        thinking_level_map: entry.thinking_level_map,
        input: entry.input,
        cost: ModelCost {
            input: entry.cost.input,
            output: entry.cost.output,
            cache_read: entry.cost.cache_read,
            cache_write: entry.cost.cache_write,
        },
        context_window: entry.context_window,
        max_tokens: entry.max_tokens,
        max_tokens_explicit: false,
        featured: entry.featured,
        serving: None,
        headers: None,
        compat: entry.compat.map(|raw| ModelCompat { raw }),
    })
}

fn validate_entry(entry: &CatalogModelSchema) -> Result<(), String> {
    no_control_chars_nonempty(&entry.id, 1_024)?;
    no_control_chars_nonempty(&entry.name, 1_024)?;
    bounded(&entry.api, 1, 128)?;
    bounded(&entry.provider, 1, 128)?;
    bounded(&entry.base_url, 0, 2_048)?;
    if entry.input.is_empty() || entry.input.len() > 2 {
        return Err("Invalid model catalog entry".into());
    }
    for cost in [
        entry.cost.input,
        entry.cost.output,
        entry.cost.cache_read,
        entry.cost.cache_write,
    ] {
        let value = cost.as_f64();
        if !value.is_finite() || !(0.0..=1_000_000.0).contains(&value) {
            return Err("Invalid model catalog entry".into());
        }
    }
    if !(1..=100_000_000).contains(&entry.context_window)
        || !(1..=100_000_000).contains(&entry.max_tokens)
    {
        return Err("Invalid model catalog entry".into());
    }
    if let Some(map) = &entry.thinking_level_map {
        for value in map.values().flatten() {
            bounded(value, 1, 128)?;
        }
    }
    Ok(())
}

fn bounded(value: &str, min: usize, max: usize) -> Result<(), String> {
    let length = value.chars().count();
    if length < min || length > max {
        return Err("Invalid model catalog entry".into());
    }
    Ok(())
}

fn no_control_chars_nonempty(value: &str, max: usize) -> Result<(), String> {
    bounded(value, 1, max)?;
    if value
        .chars()
        .any(|c| (c as u32) <= 0x1f || (0x7f..=0x9f).contains(&(c as u32)))
    {
        return Err("Invalid model catalog entry".into());
    }
    Ok(())
}
