//! A server command that is a rustup proxy (`rust-analyzer` in
//! `~/.cargo/bin` links to `rustup`) runs the binary of the toolchain the
//! project pins. A pinned toolchain without that component (an official
//! release installed without `rust-analyzer`) makes the server exit at once
//! with "Unknown binary 'rust-analyzer' in official toolchain …", and every
//! request in that project fails. This picks an installed toolchain that has
//! the binary instead (the default first), through `RUSTUP_TOOLCHAIN`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The environment variable rustup's proxies read.
const RUSTUP_TOOLCHAIN: &str = "RUSTUP_TOOLCHAIN";

/// `command` found on `PATH` (or as given when it has a directory part).
fn resolve(command: &str) -> Option<PathBuf> {
    let given = Path::new(command);
    if given.components().count() > 1 {
        return given.is_file().then(|| given.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(command))
        .find(|candidate| candidate.is_file())
}

/// Whether `command` resolves to rustup itself (a proxy link).
fn is_rustup_proxy(command: &str) -> bool {
    resolve(command)
        .and_then(|path| std::fs::canonicalize(path).ok())
        .and_then(|target| target.file_name().map(std::borrow::ToOwned::to_owned))
        .is_some_and(|name| name == "rustup" || name == "rustup.exe")
}

/// Whether rustup finds `binary` for the project in `cwd` (with `toolchain`
/// forced, or the one the project pins).
fn has_binary(binary: &str, cwd: &Path, toolchain: Option<&str>) -> bool {
    let mut which = Command::new("rustup");
    which.arg("which").arg(binary).current_dir(cwd);
    if let Some(toolchain) = toolchain {
        which.arg("--toolchain").arg(toolchain);
    }
    which.output().is_ok_and(|output| output.status.success())
}

/// The installed toolchains, the default first.
fn toolchains() -> Vec<String> {
    let Ok(output) = Command::new("rustup").args(["toolchain", "list"]).output() else {
        return Vec::new();
    };
    let listed = String::from_utf8_lossy(&output.stdout);
    let mut names: Vec<(bool, String)> = listed
        .lines()
        .filter_map(|line| {
            let name = line.split_whitespace().next()?.to_string();
            Some((line.contains("(default"), name))
        })
        .collect();
    names.sort_by_key(|(default, _)| !default);
    names.into_iter().map(|(_, name)| name).collect()
}

/// The `RUSTUP_TOOLCHAIN` override that makes `command` start in `cwd`, or
/// `None` when it needs none: not a rustup proxy, already overridden in
/// `env`, or the project's toolchain has the binary.
pub(crate) fn proxy_override(
    command: &str,
    cwd: &Path,
    env: &[(String, String)],
) -> Option<(String, String)> {
    if env.iter().any(|(key, _)| key == RUSTUP_TOOLCHAIN) || !is_rustup_proxy(command) {
        return None;
    }
    let binary = Path::new(command).file_name()?.to_str()?;
    if has_binary(binary, cwd, None) {
        return None;
    }
    let toolchain = toolchains()
        .into_iter()
        .find(|toolchain| has_binary(binary, cwd, Some(toolchain)))?;
    tracing::info!(
        target: "pa_lsp::server",
        binary,
        %toolchain,
        "the project's toolchain has no {binary}; starting it from another toolchain"
    );
    Some((RUSTUP_TOOLCHAIN.to_string(), toolchain))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_binary_or_an_explicit_override_needs_nothing() {
        let cwd = std::env::temp_dir();
        assert_eq!(proxy_override("sh", &cwd, &[]), None);
        assert_eq!(
            proxy_override(
                "rust-analyzer",
                &cwd,
                &[(RUSTUP_TOOLCHAIN.to_string(), "stable".to_string())]
            ),
            None
        );
        assert_eq!(proxy_override("no-such-server-binary", &cwd, &[]), None);
    }
}
