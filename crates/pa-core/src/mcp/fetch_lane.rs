//! The plugins service-catalog fetch lane: the background keep-warm for the `/mcp` view's remote
//! catalog over pa-models' [`CatalogCache`] machinery; the reader.
//!
//! TS parity (sanctioned divergence): the TS `SERVICE_CATALOG` is compile-time baked —
//! TS never fetches at runtime.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use pa_models::CATALOG_REFRESH_INTERVAL_MS;
use pa_models::cache::{CatalogCache, CatalogParse, PUBLIC_SCOPE, RefreshOptions};
use pa_models::fetch::{CatalogFetcher, MCP_SERVICE_CATALOG_URL};
use pa_types::sync::MutexExt;

use super::catalog_schema::{PluginsCatalog, parse_plugins_catalog};
use super::remote_source::PLUGINS_CACHE_FILE;

/// The plugins-catalog parse seam for the generic cache: the fetched payload parses through the
/// same fail-closed validator the reader uses.
fn plugins_parse(payload: &serde_json::Value, _scope: &str) -> Result<PluginsCatalog, String> {
    let bytes = serde_json::to_vec(payload).map_err(|error| format!("payload encode: {error}"))?;
    parse_plugins_catalog(&bytes)
}

/// One plugins-catalog cache: the generic cache plus the per-instance hourly-loop guard (the models
/// chain guards its loop the same way, so one loop runs per agent dir).
struct PluginsCatalogCache {
    cache: CatalogCache<PluginsCatalog>,
    hourly_loop: OnceLock<()>,
}

impl PluginsCatalogCache {
    /// A cache writing `cache_path`, fetched from `url`.
    fn at_url(url: &str, cache_path: PathBuf) -> Self {
        Self {
            cache: CatalogCache::new(
                url,
                Some(cache_path),
                Arc::new(CatalogFetcher::new()),
                Arc::new(plugins_parse) as CatalogParse<PluginsCatalog>,
            ),
            hourly_loop: OnceLock::new(),
        }
    }
}

/// The process-shared plugins-catalog caches, keyed by the cache path.
type SharedCaches = HashMap<PathBuf, Arc<PluginsCatalogCache>>;

fn shared() -> &'static Mutex<SharedCaches> {
    static SHARED: OnceLock<Mutex<SharedCaches>> = OnceLock::new();
    SHARED.get_or_init(Default::default)
}

/// The process-shared plugins-catalog cache for `agent_dir`: one cache per agent dir, so the
/// supervisor's startup refresh and hourly loop share the same snapshots.
fn plugins_catalog_cache_for(agent_dir: &Path) -> Arc<PluginsCatalogCache> {
    let cache_path = agent_dir.join(PLUGINS_CACHE_FILE);
    let mut shared = shared().lock_or_recover();
    Arc::clone(shared.entry(cache_path.clone()).or_insert_with(move || {
        Arc::new(PluginsCatalogCache::at_url(
            MCP_SERVICE_CATALOG_URL,
            cache_path,
        ))
    }))
}

/// One fire-and-forget refresh of the plugins service catalog: every failure path keeps the
/// last-good snapshot, and the settle log is one debug line.
async fn refresh_plugins_catalog(cache: &PluginsCatalogCache, force: bool) {
    let fresh = cache
        .cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force,
                headers: Vec::new(),
                is_current: None,
            },
        )
        .await;
    tracing::debug!(
        forced = force,
        entries = fresh.as_ref().map(|catalog| catalog.entries.len()),
        "plugins service catalog refresh settled"
    );
}

/// The daemon's plugins-catalog warm-up: a forced fire-and-forget refresh at startup.
pub fn startup_plugins_refresh(agent_dir: &Path) {
    let cache = plugins_catalog_cache_for(agent_dir);
    tokio::spawn(async move {
        refresh_plugins_catalog(&cache, true).await;
    });
}

/// The daemon's hourly plugins-catalog refresh loop (one loop per agent
/// dir). Errors never surface; the task does not keep the runtime alive.
pub fn spawn_hourly_plugins_refresh(agent_dir: &Path) {
    let cache = plugins_catalog_cache_for(agent_dir);
    if cache.hourly_loop.set(()).is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(
            CATALOG_REFRESH_INTERVAL_MS,
        ));
        loop {
            interval.tick().await;
            refresh_plugins_catalog(&cache, false).await;
        }
    });
}
