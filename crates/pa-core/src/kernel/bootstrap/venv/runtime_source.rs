//! The runtime source concern: the packaged
//! sidecar layout, the runtime embedded in the binary, and the content identity
//! that invalidates an existing venv on any runtime change.

use super::{Digest, Path, PathBuf, RUNTIME_CONSTRAINTS_FILE, RUNTIME_REQUIREMENT, expand_home};

/// Directory of the installed `prime-agent-runtime` sources. The Rust binary ships the same sidecar
/// layout the compiled TS executable uses.
pub(in crate::kernel::bootstrap) fn package_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("PI_PACKAGE_DIR")
        && !env_dir.is_empty()
    {
        return expand_home(&env_dir);
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| crate::packages::exe_dir_of(&exe))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The packaged sidecar directory (the exe-adjacent layout): the TS `runtimeCandidateDirs`
/// bun-binary candidates. The live source checkout is never offered here
/// (`None`): a runtime the host cannot serve breaks the kernel.
pub(in crate::kernel::bootstrap) fn packaged_runtime_dir() -> Option<PathBuf> {
    resolve_runtime_source_in(&package_dir(), None)
}

/// Resolve the runtime source under a packaged base (`package`), with an
/// optional `checkout` fallback: the direct `prime-agent-runtime`, the
/// `dist/prime-agent-runtime` payload, then the checkout's
/// `prime-agent-runtime`. The first candidate that is a complete runtime
/// source — a `prime-agent-runtime` pyproject plus `src/rlm/__init__.py` and
/// `src/rlm/repl.py` — wins, returned as an absolute (canonicalized) path.
fn resolve_runtime_source_in(package: &Path, checkout: Option<&Path>) -> Option<PathBuf> {
    let mut candidates = vec![
        package.join("prime-agent-runtime"),
        package.join("dist").join("prime-agent-runtime"),
    ];
    if let Some(checkout) = checkout {
        candidates.push(checkout.join("prime-agent-runtime"));
    }
    candidates
        .into_iter()
        .find(|candidate| is_complete_runtime_source(candidate))
        .and_then(|candidate| candidate.canonicalize().ok())
}

/// A directory is a complete runtime source when its `pyproject.toml` declares
/// the `prime-agent-runtime` project and the `rlm` package carries both its
/// `__init__.py` and `repl.py` (a directory with the expected file name does
/// not count).
fn is_complete_runtime_source(dir: &Path) -> bool {
    let rlm = dir.join("src").join("rlm");
    if !rlm.join("__init__.py").is_file() || !rlm.join("repl.py").is_file() {
        return false;
    }
    let Ok(manifest) = std::fs::read_to_string(dir.join("pyproject.toml")) else {
        return false;
    };
    toml::from_str::<toml::Value>(&manifest)
        .ok()
        .and_then(|value| {
            value
                .get("project")
                .and_then(|project| project.get("name"))
                .and_then(toml::Value::as_str)
                .map(str::to_string)
        })
        .is_some_and(|name| name == "prime-agent-runtime")
}

/// Env override naming the runtime checkout to install; when set it is the
/// only candidate (a dev pointing at a specific checkout).
pub(in crate::kernel::bootstrap) const RUNTIME_SOURCE_ENV: &str = "PRIME_AGENT_RUNTIME_SOURCE";

/// Every directory searched for the runtime source, in order: the explicit
/// override alone when set; else the packaged sidecar (`PI_PACKAGE_DIR`, an
/// explicit package dir, is searched alone too); else the runtime embedded in
/// this binary, extracted beside the kernel venv. The live source checkout is
/// never a candidate: it may have moved on from the tree this binary was
/// built from, and a runtime the host cannot serve breaks the kernel.
pub(in crate::kernel::bootstrap) fn runtime_candidate_dirs() -> Vec<PathBuf> {
    if let Ok(explicit) = std::env::var(RUNTIME_SOURCE_ENV)
        && !explicit.is_empty()
    {
        return vec![expand_home(&explicit)];
    }
    if let Some(packaged) = packaged_runtime_dir() {
        return vec![packaged];
    }
    if std::env::var_os("PI_PACKAGE_DIR").is_some_and(|dir| !dir.is_empty()) {
        return Vec::new();
    }
    crate::embedded_bundle::embedded_bundle_dir()
        .map(|bundle| bundle.join(crate::embedded_bundle::RUNTIME_DIR))
        .into_iter()
        .collect()
}

pub(in crate::kernel::bootstrap) fn resolve_runtime_source_dir() -> Option<PathBuf> {
    runtime_candidate_dirs()
        .into_iter()
        .find(|candidate| candidate.join("pyproject.toml").exists())
}

/// Content identity of the runtime: a hash of every `rlm/*.py` file, the
/// packaged machine library under `src/rlm/machines` (wheel package data:
/// machine changes are runtime changes), `pyproject.toml`, and the shipped install constraints
/// (new pins are a runtime change), so any
/// runtime change invalidates an existing venv. Falls back to the bare
/// package name when the runtime resolves to a registry install (no local
/// source).
///
/// # Panics
///
/// Panics when hashing the resolved local runtime source fails.
#[must_use]
pub fn resolve_runtime_identity() -> String {
    let Some(source_dir) = resolve_runtime_source_dir() else {
        return RUNTIME_REQUIREMENT.to_string();
    };
    hash_runtime_source(&source_dir).unwrap_or_else(|error| {
        panic!(
            "cannot hash runtime source at {}: {error}",
            source_dir.display()
        )
    })
}

pub(super) fn hash_runtime_source(source_dir: &Path) -> anyhow::Result<String> {
    let rlm_dir = source_dir.join("src").join("rlm");
    let mut files = vec![source_dir.join("pyproject.toml")];
    let constraints = source_dir.join(RUNTIME_CONSTRAINTS_FILE);
    if constraints.is_file() {
        files.push(constraints);
    }
    collect_python_files(&rlm_dir, &mut files)?;
    collect_package_data_files(&rlm_dir.join("machines"), &mut files)?;
    files.sort();
    let mut hasher = sha2::Sha256::new();
    for file in &files {
        let relative = file.strip_prefix(source_dir)?;
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(&std::fs::read(file)?);
        hasher.update([0]);
    }
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

pub(super) fn collect_python_files(dir: &Path, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_python_files(&path, files)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("py") {
            files.push(path);
        }
    }
    Ok(())
}

/// Collect every file under the packaged machine library (`src/rlm/machines`,
/// any extension: the wheel ships the MACHINE.md files as package data), so
/// machine changes invalidate an existing venv exactly like a `.py` change.
fn collect_package_data_files(dir: &Path, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    if !dir.is_dir() {
        return Ok(()); // a runtime payload without a machine library is legal
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_package_data_files(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}
