//! The launch directory's git branch for the branch filter, read from the repository's `HEAD`
//! file (no `git` spawn on the view's path): the nearest `.git` above the directory, a linked
//! worktree's `.git` file followed to its own `HEAD`. The repository's worktrees (Claude Code's
//! `git worktree list` grouping of the resume picker) are read the same way, from the common git
//! directory's `worktrees/<name>/gitdir` records.

use std::path::{Path, PathBuf};

/// The repository a directory belongs to and the branch its `HEAD` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitHead {
    /// The working tree's top directory (the directory holding `.git`).
    pub(super) root: PathBuf,
    /// `None` on a detached `HEAD`.
    pub(super) branch: Option<String>,
}

/// The working tree holding `dir` and its git directory (a linked worktree's `.git` file
/// followed to its admin directory), or `None` outside a repository.
fn locate(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let start = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let root = start
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())?;
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_file() {
        let pointer = std::fs::read_to_string(&dot_git).ok()?;
        let target = pointer.trim().strip_prefix("gitdir:")?.trim();
        let target = PathBuf::from(target);
        if target.is_absolute() {
            target
        } else {
            root.join(target)
        }
    } else {
        dot_git
    };
    Some((root.to_path_buf(), git_dir))
}

/// The git head of `dir`, or `None` outside a repository.
pub(super) fn read_git_head(dir: &Path) -> Option<GitHead> {
    let (root, git_dir) = locate(dir)?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    Some(GitHead {
        root,
        branch: head
            .trim()
            .strip_prefix("ref: refs/heads/")
            .map(str::to_string)
            .filter(|branch| !branch.is_empty()),
    })
}

/// Every worktree of the repository holding `dir` (Claude Code's `git worktree list`): the
/// main worktree, then each linked worktree its common git directory records, in name order.
/// Empty outside a repository; a linked worktree whose directory is gone still lists (git lists
/// it as prunable), so its saved sessions keep their group.
pub(super) fn read_worktrees(dir: &Path) -> Vec<PathBuf> {
    let Some((root, git_dir)) = locate(dir) else {
        return Vec::new();
    };
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(pointer) => normalize(&git_dir.join(pointer.trim())),
        Err(_) => git_dir.clone(),
    };
    let mut worktrees = Vec::new();
    // The main worktree holds the common directory as its `.git`; a repository whose git
    // directory lives elsewhere names no main worktree here, except the one `dir` is in.
    match common.file_name().zip(common.parent()) {
        Some((name, parent)) if name == ".git" => worktrees.push(parent.to_path_buf()),
        _ if common == git_dir => worktrees.push(root.clone()),
        _ => {}
    }
    let mut linked: Vec<PathBuf> = std::fs::read_dir(common.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let pointer = std::fs::read_to_string(entry.path().join("gitdir")).ok()?;
            let dot_git = PathBuf::from(pointer.trim());
            let dot_git = if dot_git.is_absolute() {
                dot_git
            } else {
                entry.path().join(dot_git)
            };
            normalize(&dot_git).parent().map(Path::to_path_buf)
        })
        .collect();
    linked.sort();
    for worktree in linked {
        if !worktrees.contains(&worktree) {
            worktrees.push(worktree);
        }
    }
    if !worktrees.contains(&root) {
        worktrees.push(root);
    }
    worktrees
}

/// Fold `.` and `..` components lexically (`commondir` is usually `../..`).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}
