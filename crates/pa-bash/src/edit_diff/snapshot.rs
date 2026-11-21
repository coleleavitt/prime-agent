//! A working tree as a git tree id (`UWi`), incrementally: the private
//! index already holds every file as the previous snapshot saw it, so only
//! the paths git lists as changed since are hashed again.
//!
//! 1. `git diff-files` (tracked paths whose bytes or stat changed) and
//!    `git ls-files --others --exclude-standard` (new, not ignored).
//! 2. Each path is opened `O_NOFOLLOW | O_NONBLOCK` and stat'ed: a missing
//!    file is removed from the index, a symbolic link or special file is
//!    left alone, a file over [`MAX_FILE_BYTES`] is *oversized* (not hashed,
//!    only reported by path).
//! 3. `git update-index` (paths on stdin, batched) and `git write-tree`.
//!
//! With nothing changed the previous tree is the answer, without a write.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use super::private_dir::{
    Failure,
    IndexChoice,
    LONG_STEP_TIMEOUT,
    PrivateDir,
    STEP_TIMEOUT,
    safe_relative_path,
};

/// Files larger than this are not hashed (`vWi`).
pub(crate) const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// Paths per `update-index` call, by bytes on stdin (`EWi`).
const UPDATE_BATCH_BYTES: usize = 28_000;

/// An oversized file's identity, to tell whether a command touched it.
pub(crate) type Stamp = (u64, Option<SystemTime>);

/// What one snapshot saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    /// The working tree's tree id (oversized files at their previous bytes).
    pub tree: String,
    /// Files too large to hash, by repository-relative path.
    pub oversized: BTreeMap<String, Stamp>,
}

/// One repository's incremental snapshot state.
#[derive(Debug)]
pub(crate) struct Snapshotter {
    pub(crate) dir: PrivateDir,
    tree: Option<String>,
}

/// What the stat of one listed path decided.
enum Candidate {
    Hash,
    Remove,
    Skip,
    Oversized(Stamp),
}

impl Snapshotter {
    pub(crate) fn new(dir: PrivateDir) -> Self {
        Self { dir, tree: None }
    }

    /// Snapshot the working tree now.
    pub(crate) fn snapshot(&mut self) -> Result<Snapshot, Failure> {
        let mut listed = split_z(&self.dir.git(
            &["diff-files", "-z", "--name-only", "--ignore-submodules=all"],
            None,
            LONG_STEP_TIMEOUT,
            IndexChoice::Private,
        )?);
        listed.extend(split_z(&self.dir.git(
            &["ls-files", "-z", "--others", "--exclude-standard"],
            None,
            LONG_STEP_TIMEOUT,
            IndexChoice::Private,
        )?));
        let mut hash = Vec::new();
        let mut remove = Vec::new();
        let mut oversized = BTreeMap::new();
        for path in listed {
            // A nested repository's directory, or anything unsafe.
            if path.ends_with('/') || !safe_relative_path(&path) {
                continue;
            }
            match candidate(&self.dir.repository.root, &path) {
                Candidate::Hash => hash.push(path),
                Candidate::Remove => remove.push(path),
                Candidate::Skip => {}
                Candidate::Oversized(stamp) => {
                    oversized.insert(path, stamp);
                }
            }
        }
        if let Some(tree) = &self.tree
            && hash.is_empty()
            && remove.is_empty()
        {
            return Ok(Snapshot {
                tree: tree.clone(),
                oversized,
            });
        }
        self.update(
            &["update-index", "-z", "--force-remove", "--stdin"],
            &remove,
        )?;
        self.update(
            &["update-index", "-z", "--add", "--remove", "--stdin"],
            &hash,
        )?;
        let out = self.dir.git(
            &["write-tree"],
            None,
            LONG_STEP_TIMEOUT,
            IndexChoice::Private,
        )?;
        let tree = String::from_utf8_lossy(&out).trim().to_string();
        if tree.is_empty() || !tree.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(Failure::Git("write-tree".into(), "no tree id".into()));
        }
        self.tree = Some(tree.clone());
        Ok(Snapshot { tree, oversized })
    }

    fn update(&self, args: &[&str], paths: &[String]) -> Result<(), Failure> {
        let mut batch = Vec::new();
        for path in paths {
            batch.extend_from_slice(path.as_bytes());
            batch.push(0);
            if batch.len() >= UPDATE_BATCH_BYTES {
                self.dir
                    .git(args, Some(&batch), STEP_TIMEOUT, IndexChoice::Private)?;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            self.dir
                .git(args, Some(&batch), STEP_TIMEOUT, IndexChoice::Private)?;
        }
        Ok(())
    }
}

/// Classify one listed path by opening it without following a link and
/// without blocking on a FIFO (`zWi`).
fn candidate(root: &Path, relative: &str) -> Candidate {
    // Git treats a path below a symbolic link as gone; so does the
    // snapshot (opening it would follow the link out of the work tree).
    let mut parent = root.to_path_buf();
    let segments: Vec<&str> = relative.split('/').collect();
    for segment in &segments[..segments.len().saturating_sub(1)] {
        parent.push(segment);
        match fs::symlink_metadata(&parent) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) | Err(_) => return Candidate::Remove,
        }
    }
    let path = root.join(relative);
    let path = path.as_path();
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits();
        options.custom_flags(i32::try_from(flags).unwrap_or_default());
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A dangling parent link reads as missing too: check the path
            // itself is really gone before removing it.
            return if fs::symlink_metadata(path).is_err() {
                Candidate::Remove
            } else {
                Candidate::Skip
            };
        }
        Err(_) => return Candidate::Skip,
    };
    let Ok(meta) = file.metadata() else {
        return Candidate::Skip;
    };
    if !meta.is_file() {
        return Candidate::Skip;
    }
    if meta.len() > MAX_FILE_BYTES {
        return Candidate::Oversized((meta.len(), meta.modified().ok()));
    }
    Candidate::Hash
}

/// NUL-separated git output as paths (lossy: git quotes nothing under `-z`).
pub(crate) fn split_z(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect()
}
