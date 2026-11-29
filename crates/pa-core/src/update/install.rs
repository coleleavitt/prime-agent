//! The managed install-root layout: `bin/prime-agent` and `bin/previous` symlinks into
//! `releases/<version>-<platform>-<sha256>/`, the `.managed` marker, and the `.activation-state`
//! rollback pointer. Divergence: the release payload is the Rust asset list, never the TS one.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

/// The release platforms the update flow knows; the manifest ignores
/// unknown entries, so future platforms pass through unvalidated.
pub const KNOWN_PLATFORMS: &[&str] = &[
    "darwin-arm64",
    "darwin-x64",
    "linux-arm64",
    "linux-x64",
    "win32-x64",
];

/// The TS release-platform alias of the running build (baseline/musl variants
/// cannot be distinguished at runtime; the plain alias matches the download).
#[must_use]
pub fn current_platform_alias() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "darwin-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "darwin-x64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-arm64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "win32-x64"
    }
}

/// One symlink target under the install root: the release directory name,
/// version, platform, and archive sha256 parsed from the launcher-link shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallTarget {
    pub root: PathBuf,
    pub launcher: PathBuf,
    pub executable: PathBuf,
    pub release_dir: PathBuf,
    pub version: String,
    pub platform: String,
    pub sha256: String,
}

/// A validated installation plus its download base URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    pub target: InstallTarget,
    pub base_url: String,
}

impl Installation {
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.target.root
    }
    #[must_use]
    pub fn executable(&self) -> &Path {
        &self.target.executable
    }
    #[must_use]
    pub fn version(&self) -> &str {
        &self.target.version
    }
}

/// The marker file proving the root belongs to the Prime Agent installer layout.
pub const MANAGED_MARKER: &str = "prime-agent-native-v1";

/// The payload every staged release must carry.
pub const RELEASE_ASSETS: &[&str] = &[
    "prime-agent",
    "prime-agent-runtime",
    "skills",
    "LICENSE",
    "README.md",
];

/// The launcher symlink names under `<root>/bin/`.
pub const CURRENT_LAUNCHER: &str = "prime-agent";
pub const PREVIOUS_LAUNCHER: &str = "previous";

/// Read the install root of `executable`'s managed layout: the executable resolves
/// through `<root>/bin/<link>`; the root is `<root>/.managed`'s directory.
#[must_use]
pub fn install_root_of(executable: &Path) -> Option<PathBuf> {
    let resolved = executable.canonicalize().ok()?;
    // The resolved executable is <root>/releases/<name>/prime-agent: walk up
    // through the release directory to `releases`, then one more level.
    let releases = resolved.parent()?.parent()?;
    if !releases.ends_with("releases") {
        return None;
    }
    let root = releases.parent()?;
    let marker = std::fs::read_to_string(root.join(".managed")).ok()?;
    if marker.trim() != MANAGED_MARKER {
        return None;
    }
    Some(root.to_path_buf())
}

/// Parse one launcher's symlink into a validated [`InstallTarget`]: the
/// link must point at `../releases/<version>-<platform>-<sha256>/prime-agent`,
/// the payload must exist, and `.archive-sha256` must match the recorded digest.
fn read_target(root: &Path, link: &str) -> Result<InstallTarget> {
    let launcher = root.join("bin").join(link);
    let target_text = std::fs::read_link(&launcher)
        .with_context(|| format!("read the {} launcher at {}", link, launcher.display()))?;
    let target = parse_release_link(&target_text).ok_or_else(|| {
        anyhow!(
            "launcher {link} does not target a managed release: {}",
            target_text.display()
        )
    })?;
    let release_dir = root.join("releases").join(release_directory_name(&target));
    let executable = release_dir.join("prime-agent");
    validate_release_dir(&release_dir, &target.sha256)?;
    Ok(InstallTarget {
        root: root.to_path_buf(),
        launcher,
        executable,
        release_dir,
        version: target.version,
        platform: target.platform,
        sha256: target.sha256,
    })
}

/// The version of a release directory name (the launcher-link parse over the
/// same shape; `None` for anything that is not a managed release name).
#[must_use]
pub fn release_version_of(directory_name: &str) -> Option<String> {
    parse_release_link(Path::new(&format!(
        "../releases/{directory_name}/prime-agent"
    )))
    .map(|link| link.version)
}

/// The `releases/` directory name of a parsed link (`<version>-<platform>-<sha256>`).
fn release_directory_name(link: &ReleaseLink) -> String {
    format!("{}-{}-{}", link.version, link.platform, link.sha256)
}

/// The release a running executable lives in: its release directory and the version parsed from the
/// directory name — the updater's baseline anchor, never a launcher that can point elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningRelease {
    pub release_dir: PathBuf,
    pub version: String,
}

/// # Errors
///
/// Returns an error when the executable cannot be resolved or does not
/// live in a managed release directory.
pub fn running_release(executable: &Path) -> Result<RunningRelease> {
    let resolved = executable
        .canonicalize()
        .with_context(|| format!("resolve {}", executable.display()))?;
    let directory = resolved
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .ok_or_else(|| {
            anyhow!(
                "{} does not live in a release directory",
                resolved.display()
            )
        })?;
    let version = release_version_of(&directory).ok_or_else(|| {
        anyhow!(
            "{} runs from release directory {directory:?}, which is not a managed release name (<version>-<platform>-<sha256>)",
            resolved.display()
        )
    })?;
    let release_dir = resolved
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", resolved.display()))?
        .to_path_buf();
    Ok(RunningRelease {
        release_dir,
        version,
    })
}

/// Whether an install source is one the release layout accepts
/// (`http://`/`https://`, the `validate_release_dir` read-side contract).
#[must_use]
pub fn install_source_is_valid(source: &str) -> bool {
    let protocol = source.trim().split("://").next().unwrap_or_default();
    protocol == "https" || protocol == "http"
}

pub use crate::platform::fs::sync_directory;

/// The parsed shape of a launcher link target.
struct ReleaseLink {
    version: String,
    platform: String,
    sha256: String,
}

/// Parse `../releases/<version>-<platform>-<sha256>/prime-agent` (TS `NATIVE_RELEASE_DIRECTORY`):
/// strip the digest from the right, then match the longest known platform suffix (the TS layout
/// allows an optional 6-character build id after the digest, which must be accepted too).
fn parse_release_link(target: &Path) -> Option<ReleaseLink> {
    let text = target.to_str()?;
    if !text.starts_with("../releases/") || !text.ends_with("/prime-agent") {
        return None;
    }
    let directory = &text["../releases/".len()..text.len() - "/prime-agent".len()];
    let digest_start = directory.rfind('-')?;
    let mut sha256 = &directory[digest_start + 1..];
    if sha256.len() > 64 + 1 + 6 {
        // Strip the TS build-id suffix: `<64 hex>.<6 alnum>`.
        let (digest, suffix) = sha256.split_once('.')?;
        if suffix.len() != 6 || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        sha256 = digest;
    }
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let head = &directory[..digest_start];
    let mut platforms: Vec<&str> = KNOWN_PLATFORMS.to_vec();
    platforms.sort_by_key(|platform| std::cmp::Reverse(platform.len()));
    let platform = platforms.into_iter().find(|platform| {
        head.strip_suffix(&format!("-{platform}"))
            .is_some_and(|version| !version.is_empty())
    })?;
    let version = head.strip_suffix(&format!("-{platform}"))?;
    Some(ReleaseLink {
        version: version.to_string(),
        platform: platform.to_string(),
        sha256: sha256.to_string(),
    })
}

/// Validate a release directory's payload and archive digest (the Rust payload list).
pub(super) fn validate_release_dir(release_dir: &Path, archive_sha256: &str) -> Result<()> {
    for asset in RELEASE_ASSETS {
        let path = release_dir.join(asset);
        if !path.exists() {
            anyhow::bail!(
                "release {} is damaged: {asset} is missing",
                release_dir.display()
            );
        }
    }
    let recorded = std::fs::read_to_string(release_dir.join(".archive-sha256"))
        .with_context(|| format!("read the archive digest of {}", release_dir.display()))?;
    if recorded.trim() != archive_sha256 {
        anyhow::bail!(
            "release {} is damaged: the archive digest does not match its name",
            release_dir.display()
        );
    }
    let source = std::fs::read_to_string(release_dir.join(".install-source"))
        .with_context(|| format!("read the install source of {}", release_dir.display()))?;
    if !install_source_is_valid(&source) {
        anyhow::bail!(
            "release {} has an invalid install source {source:?}",
            release_dir.display()
        );
    }
    Ok(())
}

/// Read the active installation (`bin/prime-agent`). Falls back to
/// `bin/previous` when the active link is missing (the coordinator's
/// rollback planning path).
///
/// # Errors
///
/// Returns an error when the launcher link or `.install-source` cannot be read or validated.
pub fn read_installation(root: &Path, link: &str) -> Result<Installation> {
    let target = read_target(root, link)?;
    let base_url = std::fs::read_to_string(target.release_dir.join(".install-source"))
        .context("read the install source")?
        .trim()
        .to_string();
    Ok(Installation { target, base_url })
}

/// The rollback installation: the `.activation-state` record wins when
/// present — trusting the bare `previous` link alone would be ambiguous
/// after a partial repoint.
///
/// # Errors
///
/// Returns an error when the rollback record or fallback `previous` cannot be read.
pub fn read_rollback_installation(root: &Path) -> Result<Installation> {
    let state_path = root.join(".activation-state");
    if !state_path.exists() {
        return read_installation(root, PREVIOUS_LAUNCHER);
    }
    let state = std::fs::read_to_string(&state_path)
        .with_context(|| format!("read {}", state_path.display()))?;
    // `<current-target>\n<previous-target>\n` (the coordinator's activation
    // writes exactly this shape).
    let mut lines = state.lines();
    let _current = lines
        .next()
        .ok_or_else(|| anyhow!("the activation state at {} is empty", state_path.display()))?;
    let previous = lines.next().ok_or_else(|| {
        anyhow!(
            "the activation state at {} is truncated",
            state_path.display()
        )
    })?;
    // The state's second line is the previous launcher's TARGET text: parse it and never re-read a
    // link - a rollback must not depend on links a partial swap may not have written yet.
    let target = parse_release_link(Path::new(previous)).ok_or_else(|| {
        anyhow!(
            "the previous target recorded in {} is not a release",
            state_path.display()
        )
    })?;
    let release_dir = root.join("releases").join(release_directory_name(&target));
    validate_release_dir(&release_dir, &target.sha256)?;
    let base_url = std::fs::read_to_string(release_dir.join(".install-source"))?
        .trim()
        .to_string();
    let executable = release_dir.join("prime-agent");
    Ok(Installation {
        target: InstallTarget {
            root: root.to_path_buf(),
            launcher: root.join("bin").join(PREVIOUS_LAUNCHER),
            executable,
            release_dir,
            version: target.version,
            platform: target.platform,
            sha256: target.sha256,
        },
        base_url,
    })
}
