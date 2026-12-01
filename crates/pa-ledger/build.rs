//! Stamps the git commit this crate is built from as
//! `PA_LEDGER_BUILD_COMMIT`, so every recorded error episode names the build
//! that produced it (the self-repair loop compares builds with and without
//! a fix). Outside a git checkout the variable is empty.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|text| !text.is_empty())
}

/// Re-run when the checked-out commit moves: `HEAD`, the branch it names,
/// and the packed refs (only paths that exist: a missing one would re-run
/// every build).
fn watch(dir: &Path) {
    let mut watched: Vec<PathBuf> = Vec::new();
    if let Some(head) = git(dir, &["rev-parse", "--git-path", "HEAD"]) {
        watched.push(dir.join(head));
    }
    if let Some(reference) = git(dir, &["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git(dir, &["rev-parse", "--git-path", &reference])
    {
        watched.push(dir.join(path));
    }
    if let Some(packed) = git(dir, &["rev-parse", "--git-path", "packed-refs"]) {
        watched.push(dir.join(packed));
    }
    for path in watched.into_iter().filter(|path| path.exists()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn main() {
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    println!("cargo:rerun-if-changed=build.rs");
    watch(&dir);
    let commit = git(&dir, &["rev-parse", "HEAD"]).unwrap_or_default();
    println!("cargo:rustc-env=PA_LEDGER_BUILD_COMMIT={commit}");
}
