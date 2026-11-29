//! The release manifest fetch: the channel manifest at the download base URL,
//! validated with the same rules so a malformed manifest can never stage a wrong binary.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::install::{KNOWN_PLATFORMS, current_platform_alias};
use super::version::{UpdateChannel, normalize_release_version};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseArtifact {
    pub platform: String,
    pub file: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LatestRelease {
    pub version: String,
    pub artifacts: Vec<ReleaseArtifact>,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    version: String,
    #[serde(default)]
    binaries: Option<Vec<RawArtifact>>,
    /// The v2 schema (TS prefers it, v1 as fallback).
    #[serde(default)]
    binaries_v2: Option<Vec<RawArtifact>>,
    /// Unknown fields are ignored; TS reads `package`/`tarball` only for the
    /// npm path, which the Rust port does not serve.
    #[serde(flatten)]
    _rest: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct RawArtifact {
    platform: String,
    file: String,
    sha256: String,
}

/// The `User-Agent` of update requests (TS `getPiUserAgent` shape, with the
/// Rust runtime in the runtime slot).
#[must_use]
pub fn update_user_agent(version: &str) -> String {
    format!(
        "prime-agent/{version} ({}; rust/{}; {})",
        std::env::consts::OS,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH
    )
}

/// Fetch and validate the channel's latest release.
/// `PI_SKIP_VERSION_CHECK`/`PI_OFFLINE` short-circuit to `None`; a missing or
/// malformed manifest is `None`, never an error - `Planning` decides skip.
///
/// # Errors
///
/// Returns an error only when the manifest body cannot be read after a successful fetch.
///
/// # Panics
///
/// Panics if the HTTP client cannot be built.
pub async fn latest_release(
    current_version: &str,
    channel: Option<UpdateChannel>,
    base_url: &str,
    timeout: Duration,
) -> Result<Option<LatestRelease>> {
    if std::env::var("PI_SKIP_VERSION_CHECK").is_ok() || std::env::var("PI_OFFLINE").is_ok() {
        return Ok(None);
    }
    let manifest_path =
        super::version::resolve_update_channel(current_version, channel).manifest_path();
    let url = format!("{}/{manifest_path}", base_url.trim_end_matches('/'));
    let response = pa_ai::utils::tls::http_client_builder()
        .build()
        .expect("release client")
        .get(&url)
        .header("User-Agent", update_user_agent(current_version))
        .header("accept", "application/json")
        .timeout(timeout)
        .send()
        .await;
    let response = match response {
        Ok(response) if response.status().is_success() => response,
        // Network, timeout, and malformed-manifest failures all mean the
        // same thing here: nothing to install.
        _ => return Ok(None),
    };
    let body = response
        .bytes()
        .await
        .context("read the release manifest")?;
    Ok(parse_channel_manifest(&body))
}

/// Parse and validate one channel-manifest body — the manifest half of [`latest_release`] without
/// the fetch (the producer's byte contract): the v2 `binaries_v2` list wins over the v1 fallback,
/// an unverifiable artifact row empties the artifacts (never the release), and a non-manifest body
/// without a version is `None`.
#[must_use]
pub fn parse_channel_manifest(body: &[u8]) -> Option<LatestRelease> {
    let manifest: ManifestFile = match serde_json::from_slice(body) {
        Ok(manifest) => manifest,
        Err(_) => return None,
    };
    let version = normalize_release_version(&manifest.version).to_string();
    if version.is_empty() {
        return None;
    }
    let Some(raw) = manifest.binaries_v2.or(manifest.binaries) else {
        return Some(LatestRelease {
            version,
            artifacts: Vec::new(),
        });
    };
    let mut artifacts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for artifact in raw {
        if !KNOWN_PLATFORMS.contains(&artifact.platform.as_str()) {
            continue;
        }
        let file = format!("prime-agent-{version}-{}.tar.gz", artifact.platform);
        let sha_valid =
            artifact.sha256.len() == 64 && artifact.sha256.bytes().all(|b| b.is_ascii_hexdigit());
        if artifact.file != file || !sha_valid || !seen.insert(artifact.platform.clone()) {
            return Some(LatestRelease {
                version,
                artifacts: Vec::new(),
            });
        }
        artifacts.push(ReleaseArtifact {
            platform: artifact.platform,
            file: artifact.file,
            sha256: artifact.sha256,
        });
    }
    Some(LatestRelease { version, artifacts })
}

/// The artifact row for this platform, if the release carries one.
///
/// # Errors
///
/// Returns an error when the release carries no verified archive for the running platform.
pub fn artifact_for_platform(release: &LatestRelease) -> Result<&ReleaseArtifact> {
    let platform = current_platform_alias();
    release
        .artifacts
        .iter()
        .find(|artifact| artifact.platform == platform)
        .ok_or_else(|| anyhow!("No verified compiled archive is available for {platform}."))
}

#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().fold(String::new(), |mut output, b| {
        let _ = write!(output, "{b:02x}");
        output
    })
}
