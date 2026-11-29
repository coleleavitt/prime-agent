//! Bundled snapshot loading: the second step of the no-cold-start chain.
//! The packaged assets ship beside the executable; the models asset joins
//! the compiled offline Prime Inference entries (onboarding works before
//! the first credentialed fetch).

use std::path::{Path, PathBuf};

use crate::pinning::{PinnedTemplates, pin_catalog_models};
use crate::prime_inference::is_private_prime_inference_model_id;
use crate::schema::{InvalidEntries, parse_model_catalog};
use crate::{Model, transports};

pub const PACKAGED_MODEL_CATALOG_FILE: &str = "models.bundled.json";

/// The packaged MCP services asset file name (parsed by the plugins lane).
pub const PACKAGED_MCP_CATALOG_FILE: &str = "mcp-services.bundled.json";

#[derive(Debug, Clone)]
pub struct BundledAssets {
    dir: PathBuf,
}

impl BundledAssets {
    /// The package directory: `PI_PACKAGE_DIR` when set (the wire-internal
    /// identifier, kept for TS parity), else the executable's directory
    /// (launcher symlinks resolve through [`exe_dir_of`]).
    pub fn package_dir() -> PathBuf {
        std::env::var_os("PI_PACKAGE_DIR")
            .filter(|value| !value.is_empty())
            .map_or_else(
                || {
                    std::env::current_exe()
                        .ok()
                        .and_then(|exe| exe_dir_of(&exe))
                        .unwrap_or_default()
                },
                PathBuf::from,
            )
    }

    /// Assets at the package root ([`BundledAssets::package_dir`]).
    #[must_use]
    pub fn at_package_root() -> Self {
        Self {
            dir: Self::package_dir(),
        }
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Raw bytes of the bundled models snapshot, when the install has one.
    #[must_use]
    pub fn read_models(&self) -> Option<String> {
        std::fs::read_to_string(self.dir.join(PACKAGED_MODEL_CATALOG_FILE)).ok()
    }

    /// Raw bytes of the bundled MCP services snapshot (the plugins lane owns
    /// parsing it).
    #[must_use]
    pub fn read_mcp_services(&self) -> Option<String> {
        std::fs::read_to_string(self.dir.join(PACKAGED_MCP_CATALOG_FILE)).ok()
    }
}

/// Load + pin the bundled models snapshot. `None` (missing/damaged asset)
/// falls back to the compiled model definitions.
#[must_use]
pub fn load_bundled_models(asset: &str, templates: &PinnedTemplates) -> Option<Vec<Model>> {
    let payload: serde_json::Value = serde_json::from_str(asset).ok()?;
    let catalog = parse_model_catalog(&payload, InvalidEntries::Reject).ok()?;
    let mut models = pin_catalog_models(catalog.models.clone(), templates).ok()?;
    // Prime Inference ships compiled (110 offline entries) — the packaged
    // aggregate never carries it. Join any asset-provided prime entries
    // (pinned to the compiled tuple) plus the compiled offline entries.
    for model in catalog.models {
        if model.provider != "prime-inference"
            || model.api != "openai-completions"
            || model.base_url != crate::prime_inference::PRIME_INFERENCE_BASE_URL
            || is_private_prime_inference_model_id(&model.id)
        {
            continue;
        }
        models.push(model);
    }
    let offline = transports::prime_inference_offline_entries();
    for model in offline {
        if !models
            .iter()
            .any(|existing| existing.id == model.id && existing.provider == model.provider)
        {
            models.push(model);
        }
    }
    Some(models)
}

/// The directory beside the binary's real file: a launcher symlink (the
/// Homebrew formula's `bin` link) must resolve, or the assets shipped
/// beside the real binary are invisible; a plain path stays untouched
/// (pa-core's package-dir lookups resolve the same way).
fn exe_dir_of(exe: &Path) -> Option<PathBuf> {
    let is_symlink =
        std::fs::symlink_metadata(exe).is_ok_and(|metadata| metadata.file_type().is_symlink());
    let resolved = if is_symlink {
        exe.canonicalize().ok()?
    } else {
        exe.to_path_buf()
    };
    resolved.parent().map(Path::to_path_buf)
}
