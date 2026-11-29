//! The no-cold-start chain and refresh cadence.
//! Disk cache -> bundled snapshot -> compiled fallback: a user always has
//! models, offline or not. Resolution returns fresh snapshots: a
//! mid-session refresh never retargets the active model.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use pa_types::sync::MutexExt;

use crate::bundled::{BundledAssets, load_bundled_models};
use crate::cache::{CatalogCache, PUBLIC_SCOPE, RefreshOptions};
use crate::fetch::{CatalogFetcher, MODEL_CATALOG_URL};
use crate::pinning::{PinnedTemplates, parse_provider_model_catalog};
use crate::prime_inference::{
    PrimeInferenceCatalog,
    PrimeInferenceCredentials,
    merge_prime_inference_models,
};
use crate::{Model, transports};

/// The provider-model-catalog cache file, beside models.json.
pub const PROVIDER_CATALOG_CACHE_FILE: &str = "provider-model-catalog.v1.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshTrigger {
    /// Process startup (background, non-blocking, forced).
    Startup,
    /// The hourly timer (interval-gated).
    Hourly,
    /// The model/plugin picker opened (interval-gated).
    PickerOpen,
    /// Auth changed (forced — the account's view may be different).
    AuthChange,
}

impl RefreshTrigger {
    /// Forced triggers skip the hourly gating window.
    #[must_use]
    pub fn forced(self) -> bool {
        matches!(self, RefreshTrigger::Startup | RefreshTrigger::AuthChange)
    }
}

#[derive(Debug, Clone)]
pub struct PrimeCredentials {
    pub api_key: String,
    pub team_id: Option<String>,
}

impl PrimeCredentials {
    fn as_inference(&self) -> PrimeInferenceCredentials {
        PrimeInferenceCredentials {
            api_key: self.api_key.clone(),
            team_id: self.team_id.clone(),
        }
    }
}

/// The catalog subsystem facade: no-cold-start resolution + refresh.
pub struct ModelCatalog {
    provider_cache: CatalogCache<Vec<Model>>,
    prime_inference: PrimeInferenceCatalog,
    bundled: BundledAssets,
    templates: PinnedTemplates,
    compiled: Arc<Vec<Model>>,
    /// Guards [`ModelCatalog::spawn_hourly_refresh`]: one loop per instance.
    hourly_loop: OnceLock<()>,
    /// The Prime Inference credential scope the last catalog request in this process observed:
    /// `None` until the first observation (the disk snapshot's stored scope seeds it, so a login or
    /// logout that predates this process's first request is still detected), then the live scope
    /// (`Some(None)` = no credentials). Both levels carry meaning (the documented three states), so
    /// nesting is the contract, not an accidental Option<Option>.
    #[expect(
        clippy::option_option,
        reason = "both levels carry meaning (unseen, no credentials, a scope): the documented three states"
    )]
    pi_scope_seen: Mutex<Option<Option<String>>>,
}

impl ModelCatalog {
    /// The production catalog: caches beside `models_dir` (None = in-memory
    /// registry use), bundled assets at the package root.
    #[must_use]
    pub fn new(models_dir: Option<PathBuf>) -> Self {
        let templates = PinnedTemplates::from_compiled();
        let compiled = Arc::new(transports::compiled_models().to_vec());
        let pin_templates = templates.clone();
        let parse: crate::cache::CatalogParse<Vec<Model>> =
            Arc::new(move |payload, _scope| parse_provider_model_catalog(payload, &pin_templates));
        let cache_path = models_dir
            .as_ref()
            .map(|dir| dir.join(PROVIDER_CATALOG_CACHE_FILE));
        Self {
            provider_cache: CatalogCache::new(
                MODEL_CATALOG_URL,
                cache_path,
                Arc::new(CatalogFetcher::new()),
                parse,
            ),
            prime_inference: PrimeInferenceCatalog::new(models_dir),
            bundled: BundledAssets::at_package_root(),
            templates,
            compiled,
            hourly_loop: OnceLock::new(),
            pi_scope_seen: Mutex::new(None),
        }
    }

    /// Whether the live Prime Inference credential scope changed since the last catalog request
    /// this process served — the split-process port of TS `authStorage.onChange`: the stored disk
    /// scope only seeds the first observation; afterwards only live credentials are trusted. Every
    /// call records the current scope as the next comparison base.
    pub fn credentials_changed(&self, credentials: Option<&PrimeCredentials>) -> bool {
        let current = credentials
            .map(|credentials| self.prime_inference.scope_for(&credentials.as_inference()));
        let mut seen = self.pi_scope_seen.lock_or_recover();
        let last = seen
            .clone()
            .unwrap_or_else(|| self.prime_inference.stored_scope());
        *seen = Some(current.clone());
        last != current
    }

    /// Resolve the current catalog through the no-cold-start chain, merging
    /// the live Prime Inference snapshot for `credentials` when given.
    /// Never fails; never blocks on the network.
    pub fn resolve(&self, credentials: Option<&PrimeCredentials>) -> Vec<Model> {
        let base = match self.provider_cache.get(PUBLIC_SCOPE) {
            Some(remote) => {
                // Step 1: validated last-good cache + the compiled offline
                // Prime Inference entries (private/live entries come from
                // the credentialed snapshot below).
                let mut models = remote;
                for model in transports::prime_inference_offline_entries() {
                    models.push(model);
                }
                models
            }
            // Step 2: packaged bundled snapshot (damaged assets are None).
            None => match self
                .bundled
                .read_models()
                .and_then(|asset| load_bundled_models(&asset, &self.templates))
            {
                Some(bundled) => bundled,
                // Step 3: compiled fallback.
                None => self.compiled.as_ref().clone(),
            },
        };
        let live = credentials
            .and_then(|credentials| self.prime_inference.get(&credentials.as_inference()));
        match live {
            Some(live) => merge_prime_inference_models(&base, Some(&live)),
            None => base,
        }
    }

    /// Fire-and-forget refresh for `trigger`; errors are caught and last-good
    /// retained, never surfaced into a session.
    pub fn trigger_refresh(self: &Arc<Self>, trigger: RefreshTrigger) {
        self.trigger_refresh_with_credentials(trigger, None);
    }

    /// [`ModelCatalog::trigger_refresh`] plus a credentialed Prime Inference
    /// refresh (auth change, picker open with entitlements).
    pub fn trigger_refresh_with_credentials(
        self: &Arc<Self>,
        trigger: RefreshTrigger,
        credentials: Option<PrimeCredentials>,
    ) {
        let catalog = Arc::clone(self);
        // Fire-and-forget: the spawned task must never keep the runtime
        // alive on its own and must never propagate errors.
        tokio::spawn(async move {
            let force = trigger.forced();
            let refreshed = catalog
                .provider_cache
                .refresh(
                    PUBLIC_SCOPE,
                    RefreshOptions {
                        force,
                        headers: Vec::new(),
                        is_current: None,
                    },
                )
                .await;
            if let Some(credentials) = credentials {
                let inference = credentials.as_inference();
                catalog.prime_inference.refresh(&inference, force).await;
            }
            tracing::debug!(
                trigger = ?trigger,
                refreshed = refreshed.map(|models| models.len()),
                "catalog refresh settled"
            );
        });
    }

    /// The hourly background refresh loop. One loop per catalog instance: the process-shared
    /// catalog (pa-core's `catalog_chain`) serves the whole process, so the first caller arms it
    /// and later calls are no-ops.
    pub fn spawn_hourly_refresh(
        self: &Arc<Self>,
        credentials: impl Fn() -> Option<PrimeCredentials> + Send + Sync + 'static,
    ) {
        if self.hourly_loop.set(()).is_err() {
            return;
        }
        let catalog = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(
                crate::CATALOG_REFRESH_INTERVAL_MS,
            ));
            loop {
                interval.tick().await;
                let credentials = credentials();
                catalog.trigger_refresh_with_credentials(RefreshTrigger::Hourly, credentials);
            }
        });
    }

    /// Await a direct (non-spawned) refresh — `refreshModelCatalog` in the
    /// TS reference.
    pub async fn refresh(&self, force: bool) -> Option<Vec<Model>> {
        self.provider_cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force,
                    headers: Vec::new(),
                    is_current: None,
                },
            )
            .await
    }

    /// Awaited refresh of both catalog layers — the public provider catalog and, when `credentials`
    /// are given, the credentialed Prime Inference snapshot. Unlike
    /// [`ModelCatalog::trigger_refresh_with_credentials`] (fire-and-forget), `resolve` reflects the
    /// refreshed state as soon as this future returns.
    pub async fn refresh_with_credentials(
        &self,
        force: bool,
        credentials: Option<&PrimeCredentials>,
    ) {
        self.provider_cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force,
                    headers: Vec::new(),
                    is_current: None,
                },
            )
            .await;
        if let Some(credentials) = credentials {
            let inference = credentials.as_inference();
            self.prime_inference.refresh(&inference, force).await;
        }
    }
}
