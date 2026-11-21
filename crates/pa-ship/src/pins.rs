//! The watch's integrity pins: what the listed commands' meaning depends on
//! (git's configuration and hooks, gh's settings, the gh and git programs,
//! shell start-up files, the project's agent settings, `.mcp.json` and the
//! steward instructions). The watch records them when it starts; a change
//! ends it (`mark_changed`), because a listed `git push` under a new
//! `core.sshCommand` or a replaced `gh` is no longer the command the user
//! was told about.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// One pinned path's fingerprint: its content's hash, a program's size and
/// modification time, a directory's entries, or absent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fingerprint {
    Absent,
    Content([u8; 32]),
    Program { len: u64, modified_ns: u128 },
    Entries(Vec<(String, [u8; 32])>),
}

/// The recorded fingerprints, by path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pins(BTreeMap<PathBuf, Fingerprint>);

fn hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn content(path: &Path) -> Fingerprint {
    match std::fs::read(path) {
        Ok(bytes) => Fingerprint::Content(hash(&bytes)),
        Err(_) => Fingerprint::Absent,
    }
}

fn program(path: &Path) -> Fingerprint {
    match std::fs::metadata(path) {
        Ok(meta) => Fingerprint::Program {
            len: meta.len(),
            modified_ns: meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_nanos()),
        },
        Err(_) => Fingerprint::Absent,
    }
}

fn entries(dir: &Path) -> Fingerprint {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Fingerprint::Absent;
    };
    let mut found: Vec<(String, [u8; 32])> = read
        .flatten()
        .map(|entry| {
            let bytes = std::fs::read(entry.path()).unwrap_or_default();
            (
                entry.file_name().to_string_lossy().into_owned(),
                hash(&bytes),
            )
        })
        .collect();
    found.sort();
    Fingerprint::Entries(found)
}

/// The checkout's git directory (`.git`, or the one a worktree's `.git`
/// file names).
fn git_dir(cwd: &Path) -> Option<PathBuf> {
    let dot_git = cwd.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let named = PathBuf::from(text.strip_prefix("gitdir:")?.trim());
    Some(if named.is_absolute() {
        named
    } else {
        cwd.join(named)
    })
}

/// The first `name` on `path_var`.
fn on_path(path_var: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path_var)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Where the pins look: the checkout, the user's home, the `PATH` the
/// commands resolve through.
#[derive(Debug, Clone)]
pub struct PinScope<'a> {
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
    pub path_var: Option<&'a OsStr>,
}

impl Pins {
    /// Record the fingerprints of everything in `scope`.
    #[must_use]
    pub fn record(scope: &PinScope<'_>) -> Self {
        let mut pins = BTreeMap::new();
        let cwd = scope.cwd;
        if let Some(git) = git_dir(cwd) {
            pins.insert(git.join("config"), content(&git.join("config")));
            pins.insert(git.join("hooks"), entries(&git.join("hooks")));
            // A worktree's shared repository keeps the config and hooks.
            if let Ok(common) = std::fs::read_to_string(git.join("commondir")) {
                let common = git.join(common.trim());
                pins.insert(common.join("config"), content(&common.join("config")));
                pins.insert(common.join("hooks"), entries(&common.join("hooks")));
            }
        }
        for relative in [
            ".mcp.json",
            ".prime/agent/settings.json",
            ".prime/agent/settings.local.json",
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/skills/steward/SKILL.md",
            ".claude/skills/babysit/SKILL.md",
            ".prime/skills/steward/SKILL.md",
            ".githooks",
            ".husky",
        ] {
            let path = cwd.join(relative);
            let fingerprint = if path.is_dir() {
                entries(&path)
            } else {
                content(&path)
            };
            pins.insert(path, fingerprint);
        }
        if let Some(home) = scope.home {
            for relative in [
                ".gitconfig",
                ".config/git/config",
                ".config/gh/config.yml",
                ".bashrc",
                ".bash_profile",
                ".profile",
                ".zshrc",
                ".zshenv",
                ".zprofile",
                ".prime/agent/settings.json",
            ] {
                let path = home.join(relative);
                pins.insert(path.clone(), content(&path));
            }
        }
        if let Some(path_var) = scope.path_var {
            for name in ["git", "gh"] {
                if let Some(found) = on_path(path_var, name) {
                    pins.insert(found.clone(), program(&found));
                }
            }
        }
        Self(pins)
    }

    /// The first pinned path whose fingerprint `now` differs from the
    /// recorded one.
    #[must_use]
    pub fn changed(&self, now: &Pins) -> Option<&Path> {
        self.0
            .iter()
            .find(|(path, fingerprint)| {
                now.0.get(*path).unwrap_or(&Fingerprint::Absent) != *fingerprint
            })
            .map(|(path, _)| path.as_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_hook_or_config_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        std::fs::create_dir_all(cwd.join(".git/hooks")).unwrap();
        std::fs::write(cwd.join(".git/config"), "[core]\n").unwrap();
        let scope = PinScope {
            cwd,
            home: None,
            path_var: None,
        };
        let pins = Pins::record(&scope);
        assert_eq!(pins.changed(&Pins::record(&scope)), None);
        std::fs::write(cwd.join(".git/hooks/pre-push"), "#!/bin/sh\n").unwrap();
        assert_eq!(
            pins.changed(&Pins::record(&scope)),
            Some(cwd.join(".git/hooks").as_path())
        );
        let pins = Pins::record(&scope);
        std::fs::write(cwd.join(".mcp.json"), "{}").unwrap();
        assert_eq!(
            pins.changed(&Pins::record(&scope)),
            Some(cwd.join(".mcp.json").as_path())
        );
    }
}
