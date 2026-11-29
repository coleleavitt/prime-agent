//! Prime Inference: the live, credentialed model catalog.
//!
//! `X-Prime-Team-ID` (when a team is configured) is what makes
//! private/internal models appear for entitled users.

use std::path::PathBuf;
use std::sync::Arc;

use hmac::{Hmac, Mac};
use pa_types::JsNumber;
use pa_types::ai::{
    CompatKind,
    Model,
    ModelCompat,
    ModelCost,
    ModelInput,
    ModelServing,
    ModelThinkingLevel,
    OpenAiCompletionsCompat,
    ThinkingFormat,
    ThinkingLevelMap,
};
use serde::Deserialize;
use sha2::Sha256;

use crate::cache::{CatalogCache, RefreshOptions};
use crate::fetch::CatalogFetcher;
use crate::transports;

pub const PRIME_INFERENCE_BASE_URL: &str = "https://api.pinference.ai/api/v1";

const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Minimum share of compiled entries a live fetch must cover.
const MIN_CATALOG_COVERAGE: f64 = 0.5;

const CACHE_FILE: &str = "prime-inference-models-cache.json";

/// One entry of the Prime Inference `/models` response.
#[derive(Debug, Clone, Default)]
pub struct PrimeInferenceEntry {
    pub id: String,
    pub name: Option<String>,
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    pub vision: Option<bool>,
    pub reasoning: Option<bool>,
    /// Request parameter names the live route declares; absent when the
    /// route reports none.
    pub supported_parameters: Option<Vec<String>>,
    /// Reasoning effort values the live route declares; absent when the
    /// route has no effort selector.
    pub reasoning_efforts: Option<Vec<String>>,
    pub reasoning_mandatory: Option<bool>,
    /// How the route is served (the live `serving` field): `Some(Hosted)`
    /// on Prime's own clusters, `Some(Gateway)` through the Prime gateway;
    /// `None` when the route does not declare it.
    pub serving: Option<ModelServing>,
}

/// Reasoning request controls derived from a live Prime Inference catalog
/// entry. The gateway validates reasoning values per route and rejects
/// undeclared efforts, so only declared values are ever sent.
#[derive(Debug, Clone, PartialEq)]
pub struct PrimeInferenceReasoningControls {
    pub supports_reasoning_effort: bool,
    /// Thinking format required to address the route's declared reasoning
    /// parameters.
    pub thinking_format: Option<ThinkingFormat>,
    /// Local-to-route effort map; absent when the route exposes no reasoning
    /// parameter.
    pub thinking_level_map: Option<ThinkingLevelMap>,
}

const REASONING_EFFORT_LEVELS: [ModelThinkingLevel; 6] = [
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::Xhigh,
    ModelThinkingLevel::Max,
];

/// Derive reasoning request controls from the parameters a live route declares. Returns `None`
/// when the route does not report parameter support; callers then keep their bundled template
/// compat.
#[must_use]
pub fn prime_inference_reasoning_controls(
    entry: &PrimeInferenceEntry,
) -> Option<PrimeInferenceReasoningControls> {
    let supported = entry.supported_parameters.as_ref()?;
    let includes = |parameter: &str| supported.iter().any(|p| p == parameter);
    let supports_reasoning_effort = includes("reasoning_effort");
    let mandatory = entry.reasoning_mandatory == Some(true);
    let mut thinking_level_map = None;
    if supports_reasoning_effort && entry.reasoning_efforts.is_some() {
        // Efforts are only addressable through reasoning_effort; without
        // that parameter the route falls through to the reasoning-object
        // toggle.
        let efforts = entry.reasoning_efforts.as_deref().unwrap_or_default();
        let mut map = ThinkingLevelMap::new();
        // Mandatory routes cannot disable reasoning; non-mandatory effort
        // routes accept "none" as the disable value even when they do not
        // list it.
        map.insert(
            ModelThinkingLevel::Off,
            (!mandatory).then(|| "none".to_string()),
        );
        for level in REASONING_EFFORT_LEVELS {
            map.insert(
                level,
                efforts
                    .contains(&level.wire_name().to_string())
                    .then(|| level.wire_name().to_string()),
            );
        }
        thinking_level_map = Some(map);
    } else if includes("reasoning") {
        // The route can only toggle reasoning on or off; expose a single
        // generic level.
        let mut map = ThinkingLevelMap::new();
        if mandatory {
            map.insert(ModelThinkingLevel::Off, None);
        }
        for level in [
            ModelThinkingLevel::Minimal,
            ModelThinkingLevel::Low,
            ModelThinkingLevel::Medium,
            ModelThinkingLevel::Xhigh,
            ModelThinkingLevel::Max,
        ] {
            map.insert(level, None);
        }
        map.insert(ModelThinkingLevel::High, Some("high".to_string()));
        thinking_level_map = Some(map);
    }
    let thinking_format = if includes("enable_thinking") {
        Some(ThinkingFormat::Zai)
    } else if includes("reasoning") && !supports_reasoning_effort {
        Some(ThinkingFormat::Openrouter)
    } else {
        None
    };
    Some(PrimeInferenceReasoningControls {
        supports_reasoning_effort,
        thinking_format,
        thinking_level_map,
    })
}

#[derive(Debug, Clone)]
pub struct PrimeInferenceCredentials {
    pub api_key: String,
    pub team_id: Option<String>,
}

#[must_use]
pub fn is_private_prime_inference_model_id(model_id: &str) -> bool {
    let normalized = model_id.to_ascii_lowercase();
    normalized.starts_with("internal/")
        || normalized.starts_with("dev/")
        || normalized.contains(':')
}

/// The scope key for a credential+team pair: HMAC-SHA256 of the team id over the api key with a
/// domain-separation prefix (`privatePrimeAuthorizationFingerprint`). The api key is the MAC key,
/// never a hashed password: the fingerprint stays stable for disk cache reuse without leaking it.
///
/// # Panics
///
/// Never for any input: `Hmac::<Sha256>::new_from_slice` accepts api keys of every length.
#[must_use]
pub fn scope_key(api_key: &str, team_id: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(api_key.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"prime-agent:private-prime-authorization:v1\0");
    mac.update(team_id.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

#[derive(Debug, Deserialize)]
struct WireItem {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    pricing: WirePricing,
    #[serde(default)]
    specs: WireSpecs,
    /// The raw `supported_parameters` list: non-strings drop during
    /// sanitization, so a mixed array must not fail the whole item. Feeds
    /// the tool-capability filter and the reasoning controls.
    #[serde(default)]
    supported_parameters: Option<serde_json::Value>,
    /// The raw `reasoning` object (`supported_efforts`, `mandatory`).
    #[serde(default)]
    reasoning: Option<serde_json::Value>,
    /// The raw `serving` field (`hosted` or `gateway`): any other value
    /// drops to `None` instead of failing the item, so a future value
    /// never hides the model.
    #[serde(default)]
    serving: Option<serde_json::Value>,
}

#[expect(
    clippy::struct_field_names,
    reason = "wire contract: the field names mirror the Prime Inference `/models` pricing keys (`*_usd_per_mtok`), so the shared postfix is not renamable"
)]
#[derive(Debug, Default, Deserialize)]
struct WirePricing {
    #[serde(default)]
    input_usd_per_mtok: Option<f64>,
    #[serde(default)]
    output_usd_per_mtok: Option<f64>,
    #[serde(default)]
    cache_read_usd_per_mtok: Option<f64>,
    #[serde(default)]
    cache_write_usd_per_mtok: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
struct WireSpecs {
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    #[serde(default)]
    supports_reasoning: Option<bool>,
    #[serde(default)]
    modalities: WireModalities,
}

#[derive(Debug, Default, Deserialize)]
struct WireModalities {
    #[serde(default)]
    input: Vec<String>,
    #[serde(default)]
    output: Vec<String>,
}

fn positive_integer(value: Option<u64>) -> Option<u64> {
    value.filter(|value| *value > 0)
}

/// A non-empty, de-duplicated list of non-empty strings: absent or
/// empty input is `None`, non-strings drop silently.
fn parse_string_array(value: Option<&serde_json::Value>) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    let mut entries: Vec<String> = Vec::with_capacity(items.len());
    // Membership goes through a HashSet (a hostile-but-valid item with tens
    // of thousands of unique strings must not turn the synchronous refresh
    // parse quadratic); `entries` keeps the first-occurrence order.
    let mut seen: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(items.len());
    for item in items {
        if let Some(text) = item.as_str()
            && !text.is_empty()
            && seen.insert(text)
        {
            entries.push(text.to_string());
        }
    }
    (!entries.is_empty()).then_some(entries)
}

/// Parse the Prime Inference `/models` payload.
///
/// # Errors
///
/// Fails when the payload carries no `data` array, on a duplicate model
/// id, or when every entry was dropped and `allow_empty` is false.
#[expect(
    clippy::too_many_lines,
    reason = "TS-parity parser: entry sanitization stays one pass over each item"
)]
pub fn parse_prime_inference_model_catalog(
    value: &serde_json::Value,
    allow_empty: bool,
) -> Result<Vec<PrimeInferenceEntry>, String> {
    let Some(items) = value.get("data").and_then(serde_json::Value::as_array) else {
        return Err("Invalid Prime Inference model catalog".into());
    };
    let mut entries = Vec::with_capacity(items.len());
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut null_specs: Vec<&str> = Vec::new();
    for item in items {
        let Ok(wire) = serde_json::from_value::<WireItem>(item.clone()) else {
            if let (Some(serde_json::Value::Null), Some(id)) = (
                item.get("specs"),
                item.get("id").and_then(serde_json::Value::as_str),
            ) {
                null_specs.push(id);
            }
            continue;
        };
        if wire.id.is_empty() || wire.id.chars().count() > 1_024 {
            continue;
        }
        if wire
            .id
            .chars()
            .any(|c| (c as u32) <= 0x1f || (0x7f..=0x9f).contains(&(c as u32)))
        {
            continue;
        }
        let Some(input) = wire
            .pricing
            .input_usd_per_mtok
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            continue;
        };
        let Some(output) = wire
            .pricing
            .output_usd_per_mtok
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            continue;
        };
        if !seen.insert(wire.id.clone()) {
            return Err(format!("Duplicate Prime Inference model {}", wire.id));
        }
        let supported_parameters = parse_string_array(wire.supported_parameters.as_ref());
        // Capability filtering (a documented deviation from the TS parser, which never reads this
        // field): a route declaring its supported parameters without "tools" can never serve a
        // session (the router answers `404 No endpoints found that support tool use`); entries
        // without the field stay.
        if supported_parameters
            .as_ref()
            .is_some_and(|parameters| !parameters.iter().any(|parameter| parameter == "tools"))
        {
            continue;
        }
        let name = wire
            .display_name
            .map(|name| {
                name.chars()
                    .filter(|c| (*c as u32) > 0x1f && !(0x7f..=0x9f).contains(&(*c as u32)))
                    .collect::<String>()
                    .trim()
                    .to_string()
            })
            .filter(|name| !name.is_empty());
        let has_specs = wire.specs.context_window.is_some()
            && wire.specs.max_output_tokens.is_some()
            && wire.specs.supports_reasoning.is_some()
            && !wire.specs.modalities.input.is_empty()
            && !wire.specs.modalities.output.is_empty();
        let reasoning_spec = wire
            .reasoning
            .as_ref()
            .and_then(serde_json::Value::as_object);
        let reasoning_efforts =
            reasoning_spec.and_then(|spec| parse_string_array(spec.get("supported_efforts")));
        let reasoning_mandatory = reasoning_spec
            .and_then(|spec| spec.get("mandatory"))
            .and_then(serde_json::Value::as_bool)
            .filter(|mandatory| *mandatory);
        let serving = wire
            .serving
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .and_then(|serving| match serving {
                "hosted" => Some(ModelServing::Hosted),
                "gateway" => Some(ModelServing::Gateway),
                _ => None,
            });
        let mut entry = PrimeInferenceEntry {
            id: wire.id,
            name,
            input,
            output,
            serving,
            cache_read: wire
                .pricing
                .cache_read_usd_per_mtok
                .filter(|v| v.is_finite() && *v >= 0.0),
            cache_write: wire
                .pricing
                .cache_write_usd_per_mtok
                .filter(|v| v.is_finite() && *v >= 0.0),
            supported_parameters,
            reasoning_efforts,
            reasoning_mandatory,
            ..PrimeInferenceEntry::default()
        };
        if has_specs {
            let context_window = positive_integer(wire.specs.context_window).unwrap_or_default();
            let max_tokens = positive_integer(wire.specs.max_output_tokens)
                .map(|max| max.min(context_window))
                .unwrap_or_default();
            entry.context_window = Some(context_window);
            entry.max_tokens = Some(max_tokens);
            entry.vision = Some(wire.specs.modalities.input.iter().any(|m| m == "image"));
            entry.reasoning = wire.specs.supports_reasoning;
        }
        entries.push(entry);
    }
    if !null_specs.is_empty() {
        tracing::warn!(
            models = ?null_specs,
            "dropped Prime Inference models whose /models entry has null specs"
        );
    }
    if entries.is_empty() && !allow_empty {
        return Err("Prime Inference model catalog is empty".into());
    }
    Ok(entries)
}

/// The compiled-template default compat for live entries: routes that do
/// not describe their reasoning controls get no unconfirmed
/// `reasoning_effort` parameter (live `supported_parameters` drive the
/// override in [`build_prime_inference_models`]).
fn default_compat() -> ModelCompat {
    ModelCompat::from_kind(CompatKind::OpenAiCompletions(Box::new(
        OpenAiCompletionsCompat {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_reasoning_effort: Some(false),
            max_tokens_field: Some(pa_types::ai::MaxTokensField::MaxTokens),
            supports_strict_mode: Some(false),
            ..OpenAiCompletionsCompat::default()
        },
    )))
}

/// Build the live model list from fetched entries against the compiled
/// templates. `None` means the coverage gate rejected the result.
///
/// # Panics
///
/// Panics if a `ThinkingFormat` fails to serialize into JSON (unreachable: a plain string enum).
#[expect(
    clippy::too_many_lines,
    reason = "entry merge/coverage is one pass over the bundled templates"
)]
pub fn build_prime_inference_models(
    bundled: &[Model],
    entries: &[PrimeInferenceEntry],
    include_private: bool,
    minimum_models: Option<usize>,
) -> Option<Vec<Model>> {
    let templates: std::collections::HashMap<String, &Model> = bundled
        .iter()
        .map(|model| (model.id.to_ascii_lowercase(), model))
        .collect();
    let mut models = Vec::with_capacity(entries.len());
    for entry in entries {
        if !include_private && is_private_prime_inference_model_id(&entry.id) {
            continue;
        }
        let template = templates.get(&entry.id.to_ascii_lowercase()).copied();
        if template.is_none()
            && (entry.context_window.is_none()
                || entry.max_tokens.is_none()
                || entry.reasoning.is_none())
        {
            continue;
        }
        let context_window = entry
            .context_window
            .or_else(|| template.map(|t| t.context_window))
            .unwrap_or_default();
        let max_tokens = entry
            .max_tokens
            .or_else(|| template.map(|t| t.max_tokens))
            .unwrap_or_default()
            .min(context_window);
        let anthropic = entry.id.to_ascii_lowercase().starts_with("anthropic/");
        let mut compat = template
            .and_then(|t| t.compat.clone())
            .unwrap_or_else(default_compat);
        if anthropic {
            let mut raw = compat.raw.clone();
            raw.insert("cacheControlFormat".into(), serde_json::json!("anthropic"));
            compat = ModelCompat { raw };
        }
        let controls = prime_inference_reasoning_controls(entry);
        if let Some(controls) = &controls {
            // The live catalog is authoritative for which reasoning
            // parameters the route accepts; never emit one it does not
            // declare.
            compat.raw.insert(
                "supportsReasoningEffort".into(),
                serde_json::json!(controls.supports_reasoning_effort),
            );
            match controls.thinking_format {
                Some(format) => {
                    compat.raw.insert(
                        "thinkingFormat".into(),
                        serde_json::to_value(format).expect("thinking format serializes"),
                    );
                }
                None => {
                    compat.raw.remove("thinkingFormat");
                }
            }
        }
        // Live declarations rebuild the thinking levels; routes without
        // declarations keep the stale template map.
        let thinking_level_map = match &controls {
            Some(controls) => controls.thinking_level_map.clone(),
            None => template.and_then(|t| t.thinking_level_map.clone()),
        };
        let cache_read = entry.cache_read.or_else(|| {
            template.map(|t| t.cost.cache_read.as_f64()).or({
                if anthropic {
                    Some(entry.input * 0.1)
                } else {
                    Some(0.0)
                }
            })
        });
        let cache_write = entry.cache_write.or_else(|| {
            template.map(|t| t.cost.cache_write.as_f64()).or({
                if anthropic {
                    Some(entry.input * 1.25)
                } else {
                    Some(0.0)
                }
            })
        });
        let vision = entry
            .vision
            .or_else(|| {
                template.map(|t| t.input.iter().any(|mode| matches!(mode, ModelInput::Image)))
            })
            .unwrap_or(false);
        models.push(Model {
            id: entry.id.clone(),
            name: entry
                .name
                .clone()
                .or_else(|| template.map(|t| t.name.clone()))
                .unwrap_or_else(|| entry.id.clone()),
            api: "openai-completions".into(),
            provider: "prime-inference".into(),
            base_url: PRIME_INFERENCE_BASE_URL.into(),
            reasoning: entry
                .reasoning
                .or_else(|| template.map(|t| t.reasoning))
                .unwrap_or_default(),
            thinking_level_map,
            input: if vision {
                vec![ModelInput::Text, ModelInput::Image]
            } else {
                vec![ModelInput::Text]
            },
            cost: ModelCost {
                input: JsNumber::from(entry.input),
                output: JsNumber::from(entry.output),
                cache_read: JsNumber::from(cache_read.unwrap_or_default()),
                cache_write: JsNumber::from(cache_write.unwrap_or_default()),
            },
            context_window,
            max_tokens,
            // Catalog chain models (the live Prime Inference snapshot)
            // stay capped: only explicit configuration flips the flag.
            max_tokens_explicit: false,
            featured: template.and_then(|t| t.featured),
            serving: entry.serving,
            headers: None,
            compat: Some(compat),
        });
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "coverage gate: the float round-trip is the intended computation; `ceil()` fits `usize` for any real catalog"
    )]
    let minimum_models = minimum_models
        .unwrap_or_else(|| ((bundled.len() as f64) * MIN_CATALOG_COVERAGE).ceil() as usize);
    let covered = models
        .iter()
        .filter(|model| templates.contains_key(&model.id.to_ascii_lowercase()))
        .count();
    (covered >= minimum_models).then_some(models)
}

/// Replace the base list's prime-inference section with the live models.
#[must_use]
pub fn merge_prime_inference_models(bundled: &[Model], live: Option<&[Model]>) -> Vec<Model> {
    match live {
        None => bundled.to_vec(),
        Some(live) => {
            let mut merged: Vec<Model> = bundled
                .iter()
                .filter(|model| model.provider != "prime-inference")
                .cloned()
                .collect();
            merged.extend(live.iter().cloned());
            merged
        }
    }
}

/// The scope-keyed Prime Inference catalog: one last-good snapshot per
/// credential+team scope, fetched live with credentials. The snapshot keeps
/// the scope's private routes, so it is the private-model authorization. The
/// coverage gate counts only public templates: an empty or thin response
/// keeps the last-good snapshot instead of wiping the public routes.
pub struct PrimeInferenceCatalog {
    cache: CatalogCache<Vec<Model>>,
}

impl PrimeInferenceCatalog {
    /// A catalog persisted beside `models_dir`, using the compiled entries
    /// as templates.
    #[must_use]
    pub fn new(models_dir: Option<PathBuf>) -> Self {
        let templates = Arc::new(transports::prime_inference_offline_entries());
        let cache_path = models_dir.map(|dir| dir.join(CACHE_FILE));
        let parse_templates = Arc::clone(&templates);
        let parse: crate::cache::CatalogParse<Vec<Model>> = Arc::new(move |payload, _scope| {
            let entries = parse_prime_inference_model_catalog(payload, false)?;
            build_prime_inference_models(&parse_templates, &entries, true, None)
                .ok_or_else(|| "Prime Inference catalog coverage gate failed".to_string())
        });
        Self {
            cache: CatalogCache::new(
                &format!("{PRIME_INFERENCE_BASE_URL}/models"),
                cache_path,
                Arc::new(CatalogFetcher::with_limits(
                    crate::fetch::FETCH_TIMEOUT,
                    MAX_RESPONSE_BYTES,
                )),
                parse,
            ),
        }
    }

    pub fn scope_for(&self, credentials: &PrimeInferenceCredentials) -> String {
        scope_key(
            &credentials.api_key,
            credentials.team_id.as_deref().unwrap_or_default(),
        )
    }

    /// The scope recorded in the stored disk snapshot, when one exists (the
    /// auth-scope observation's first-request seed; a login or logout that
    /// predates the process is still detected).
    pub fn stored_scope(&self) -> Option<String> {
        self.cache.stored_scope()
    }

    /// The last-good snapshot for a scope, or None (callers fall back to the
    /// compiled offline entries).
    pub fn get(&self, credentials: &PrimeInferenceCredentials) -> Option<Vec<Model>> {
        self.cache.get(&self.scope_for(credentials))
    }

    /// Clear one scope's cache (revocation, logout).
    pub fn clear(&self, credentials: &PrimeInferenceCredentials) {
        self.cache.clear(&self.scope_for(credentials));
    }

    /// Live credentialed refresh: coalesced, hourly gated, scope-isolated;
    /// 401/403 clears only this scope. Never blocks on errors.
    pub async fn refresh(
        &self,
        credentials: &PrimeInferenceCredentials,
        force: bool,
    ) -> Option<Vec<Model>> {
        let mut headers = vec![(
            "Authorization".to_string(),
            format!("Bearer {}", credentials.api_key),
        )];
        if let Some(team_id) = &credentials.team_id {
            headers.push(("X-Prime-Team-ID".to_string(), team_id.clone()));
        }
        self.cache
            .refresh(
                &self.scope_for(credentials),
                RefreshOptions {
                    force,
                    headers,
                    is_current: None,
                },
            )
            .await
    }
}
