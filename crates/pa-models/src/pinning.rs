//! Transport pinning — the security invariant of the catalog.
//! Every remote model must match a compiled `(provider, api, baseUrl)`
//! tuple; request headers come from the compiled transport templates,
//! never from catalog data.

use std::collections::HashMap;

use crate::Model;
use crate::schema::{InvalidEntries, parse_model_catalog};

/// The compiled `(provider, api, baseUrl)` template tables for pinning.
#[derive(Clone, Default)]
pub struct PinnedTemplates {
    /// `(provider, api, baseUrl)` -> transport template.
    transports: HashMap<(String, String, String), Model>,
    /// `(provider, id)` -> exact model template.
    exact: HashMap<(String, String), Model>,
}

impl PinnedTemplates {
    /// Index the compiled catalog (production use).
    #[must_use]
    pub fn from_compiled() -> Self {
        Self::from_models(crate::transports::compiled_models().iter().cloned())
    }

    /// Index an arbitrary template list.
    pub fn from_models<I: IntoIterator<Item = Model>>(models: I) -> Self {
        let mut pinned = PinnedTemplates::default();
        for model in models {
            pinned
                .exact
                .insert((model.provider.clone(), model.id.clone()), model.clone());
            pinned.transports.insert(
                (
                    model.provider.clone(),
                    model.api.clone(),
                    model.base_url.clone(),
                ),
                model,
            );
        }
        pinned
    }
}

/// Catalog data can select installed transports, but cannot change where credentials are sent:
/// parse the payload with skip-invalid semantics and keep only entries whose `(provider, api,
/// baseUrl)` matches a compiled tuple. `Err` means the catalog carried nothing this client
/// supports.
///
/// # Errors
///
/// Fails when the payload fails schema parsing, or when no entry pins to a compiled transport.
pub fn parse_provider_model_catalog(
    payload: &serde_json::Value,
    templates: &PinnedTemplates,
) -> Result<Vec<Model>, String> {
    let catalog = parse_model_catalog(payload, InvalidEntries::SkipInvalid)?;
    pin_catalog_models(catalog.models, templates)
}

/// Pin an already-parsed catalog's models to compiled transports.
///
/// # Errors
///
/// Fails when no entry pins to a compiled transport.
pub fn pin_catalog_models(
    catalog_models: Vec<Model>,
    templates: &PinnedTemplates,
) -> Result<Vec<Model>, String> {
    let mut models = Vec::with_capacity(catalog_models.len());
    for model in catalog_models {
        // Prime Inference is fetched live with credentials; the remote
        // catalog never carries it.
        if model.provider == "prime-inference" {
            continue;
        }
        let key = (
            model.provider.clone(),
            model.api.clone(),
            model.base_url.clone(),
        );
        let Some(transport) = templates.transports.get(&key) else {
            // Non-matching tuples drop silently: the catalog can never
            // introduce a transport.
            continue;
        };
        let exact = templates
            .exact
            .get(&(model.provider.clone(), model.id.clone()));
        let mut pinned = model;
        pinned.headers = exact
            .and_then(|template| template.headers.clone())
            .or_else(|| transport.headers.clone());
        models.push(pinned);
    }
    if models.is_empty() {
        return Err("Catalog has no models supported by this client".into());
    }
    Ok(models)
}
