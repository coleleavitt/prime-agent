//! The git environment that selects a repository.
//!
//! `GIT_DIR`, `GIT_WORK_TREE` and their siblings override repository discovery: a `git`
//! child that inherits them operates on the repository they name, whatever its
//! `current_dir`. Git exports them to every hook and `rebase --exec` command, so a process
//! started from one inherits the outer repository's.
//!
//! Two postures, chosen per call site:
//!
//! - A git call about a directory the caller owns or names (a package checkout, a workspace
//!   snapshot of `cwd`) scrubs them with [`scrub_repository_selection`], so it always sees that
//!   directory's own repository.
//! - A git call made on the user's behalf in the user's shell environment (the bash tool and its
//!   guards' probes, the session header's git context) keeps them: an exported `GIT_DIR` is the
//!   user's explicit choice, and the probe must see the repository the guarded command will.

/// Variables that select the repository, index, object store, or ref namespace a git
/// command operates on, or reinterpret its pathspecs relative to another directory.
pub const REPOSITORY_SELECTION_ENV: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

/// Remove every [`REPOSITORY_SELECTION_ENV`] variable from `command`'s environment, so the
/// child discovers its repository from its `current_dir`.
pub fn scrub_repository_selection(
    command: &mut std::process::Command,
) -> &mut std::process::Command {
    for name in REPOSITORY_SELECTION_ENV {
        command.env_remove(name);
    }
    command
}

/// `env` with every [`REPOSITORY_SELECTION_ENV`] variable removed: for children whose
/// environment is an explicit map (the bash tool's spawn hook, a guard context).
pub fn without_repository_selection<M>(mut env: M) -> M
where
    M: RepositorySelectionMap,
{
    for name in REPOSITORY_SELECTION_ENV {
        env.remove_name(name);
    }
    env
}

/// An environment map [`without_repository_selection`] can scrub.
pub trait RepositorySelectionMap {
    /// Remove `name`.
    fn remove_name(&mut self, name: &str);
}

impl<S: std::hash::BuildHasher> RepositorySelectionMap
    for std::collections::HashMap<String, String, S>
{
    fn remove_name(&mut self, name: &str) {
        self.remove(name);
    }
}

impl RepositorySelectionMap for std::collections::BTreeMap<String, String> {
    fn remove_name(&mut self, name: &str) {
        self.remove(name);
    }
}
