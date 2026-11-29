//! Product-wide constants and environment handling.

use std::path::PathBuf;

pub const APP_NAME: &str = "prime-agent";

pub const CONFIG_DIR_NAME: &str = ".prime/agent";

pub const ENV_AGENT_DIR: &str = "PRIME_AGENT_CODING_AGENT_DIR";

pub const ENV_SESSION_DIR: &str = "PRIME_AGENT_SESSION_DIR";

/// `PRIME_AGENT_DAEMON_SOCKET`: overrides the daemon socket path when no explicit
/// `--daemon-socket` flag is given. The launcher pins it so the Rust daemon runs
/// beside — never replacing — the TS daemon (a Rust CLI that found the TS daemon
/// on the default socket would treat the schema-id mismatch as staleness).
pub const ENV_DAEMON_SOCKET: &str = "PRIME_AGENT_DAEMON_SOCKET";

/// The daemon socket path: an explicit `--daemon-socket` flag wins, then
/// [`ENV_DAEMON_SOCKET`], then the per-user default.
pub fn resolve_daemon_socket_path(daemon_socket: Option<&str>) -> PathBuf {
    daemon_socket
        .map(expand_tilde_path)
        .or_else(|| {
            std::env::var_os(ENV_DAEMON_SOCKET)
                .filter(|value| !value.is_empty())
                .as_deref()
                .map(expand_tilde_path_os)
        })
        .unwrap_or_else(pa_daemon::socket::default_daemon_socket_path)
}

/// [`expand_tilde_path`] over a raw environment value: anything but a
/// tilde-prefixed value passes through as the original bytes — a lossy read
/// here would rewrite a non-UTF-8 socket path.
pub fn expand_tilde_path_os(value: &std::ffi::OsStr) -> PathBuf {
    if value.to_str().is_some_and(|path| path.starts_with('~')) {
        return expand_tilde_path(&value.to_string_lossy());
    }
    PathBuf::from(value)
}

pub const ENV_LEGACY_SESSION_DIR: &str = "PRIME_AGENT_CODING_AGENT_SESSION_DIR";

/// The version compiled into this build, used when no packaged manifest
/// overrides it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The product version: the packaged `package.json` manifest next to the
/// executable wins, falling back to the compiled-in version.
pub fn version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| match packaged_manifest_version() {
        Some(version) => version,
        None => crate::config::VERSION.to_string(),
    })
}

/// The packaged package-dir (`PI_PACKAGE_DIR` wins, else the directory of
/// the executable, launcher symlinks resolved through pa-core's
/// `exe_dir_of`).
fn package_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("PI_PACKAGE_DIR")
        && !env_dir.is_empty()
    {
        return expand_tilde_path(&env_dir);
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| pa_core::packages::exe_dir_of(&exe))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn packaged_manifest_version() -> Option<String> {
    let manifest = std::fs::read_to_string(package_dir().join("package.json")).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    let version = parsed.get("version")?.as_str()?.trim();
    (!version.is_empty()).then(|| version.to_string())
}

pub const ENV_OFFLINE: &str = "PI_OFFLINE";

pub const ENV_STARTUP_BENCHMARK: &str = "PI_STARTUP_BENCHMARK";

/// Expand a leading `~`, `~/`, or (Windows) `~\` segment against the
/// home directory.
pub fn expand_tilde_path(path: &str) -> PathBuf {
    let Some(home) = pa_types::platform::home_dir() else {
        return PathBuf::from(path);
    };
    if path == "~" {
        return home;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest);
    }
    #[cfg(windows)]
    if let Some(rest) = path.strip_prefix("~\\") {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// The agent state directory: the `PRIME_AGENT_CODING_AGENT_DIR` override, else
/// `~/.prime/agent`.
pub fn get_agent_dir() -> PathBuf {
    match std::env::var(ENV_AGENT_DIR) {
        Ok(dir) if !dir.is_empty() => expand_tilde_path(&dir),
        _ => pa_types::platform::home_dir()
            .expect("HOME or PRIME_AGENT_CODING_AGENT_DIR is required for agent settings")
            .join(CONFIG_DIR_NAME),
    }
}

/// The CLI checks this before any command can read agent settings. Keep the
/// error at the command boundary so a missing home is reported without a
/// panic or a fallback into the repository.
pub fn require_agent_dir() -> Result<(), String> {
    if std::env::var(ENV_AGENT_DIR).is_ok_and(|dir| !dir.is_empty())
        || pa_types::platform::home_dir().is_some()
    {
        Ok(())
    } else {
        Err(format!(
            "HOME or {ENV_AGENT_DIR} is required for agent settings"
        ))
    }
}

pub fn get_session_dir_env_override() -> Option<PathBuf> {
    std::env::var(ENV_SESSION_DIR)
        .ok()
        .or_else(|| std::env::var(ENV_LEGACY_SESSION_DIR).ok())
        .filter(|value| !value.is_empty())
        .map(|value| expand_tilde_path(&value))
}

/// Truthy environment flag check: only `1`, `true`, and `yes`
/// (case-insensitive) count.
pub fn is_truthy_env_flag(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some(value) => {
            let lower = value.to_ascii_lowercase();
            value == "1" || lower == "true" || lower == "yes"
        }
    }
}
