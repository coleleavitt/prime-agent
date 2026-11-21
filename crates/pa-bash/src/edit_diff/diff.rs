//! The changes between two snapshots (`hGo`): `git diff-tree --raw` for the
//! change list, then `git cat-file` for the before and after bytes of the
//! first files. The bytes, not git's patch text, leave the crate, so the
//! host renders its own numbered rows.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::private_dir::{Failure, IndexChoice, LONG_STEP_TIMEOUT, PrivateDir, safe_relative_path};
use super::snapshot::{Snapshot, split_z};
use crate::syntax::ast::Command;
use crate::syntax::parse::parse;

/// Files whose before and after bytes are returned (`G9e`).
pub(crate) const MAX_SHOWN_FILES: usize = 5;
/// Changed paths listed (`Bbe`).
pub(crate) const MAX_LISTED_FILES: usize = 200;
/// Files whose bytes are read to find the shown ones (end-of-line-only
/// changes are dropped, so a few more than [`MAX_SHOWN_FILES`]).
const MAX_READ_FILES: usize = 20;
/// The largest blob read for display.
const MAX_BLOB_BYTES: u64 = 1024 * 1024;

/// How a file changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStatus {
    Modified,
    Created,
    Deleted,
}

/// One changed text file with its bytes before and after the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// The file's absolute path.
    pub path: PathBuf,
    pub status: ChangeStatus,
    /// The file before the command (empty when created).
    pub before: String,
    /// The file after the command (empty when deleted).
    pub after: String,
}

/// The working-tree changes one command made, for the user's display and
/// `PostToolUse` hooks; never sent to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditDiff {
    /// The work tree the command ran in.
    pub repo_root: PathBuf,
    /// The first changed text files with their bytes (at most 5).
    pub files: Vec<FileChange>,
    /// Changed paths not in `files` (binary, links, oversized, past the cap).
    pub more_files: usize,
    /// Every changed path, absolute, at most 200.
    pub changed_files: Vec<PathBuf>,
    /// The diff is incomplete: a snapshot failed or a changed file was too
    /// large to hash.
    pub unavailable: bool,
    /// Another command ran in the same repository meanwhile: the changes
    /// may be partly its.
    pub shared: bool,
}

impl EditDiff {
    /// A diff that could not be taken.
    pub(crate) fn unavailable(repo_root: PathBuf, shared: bool) -> Self {
        Self {
            repo_root,
            files: Vec::new(),
            more_files: 0,
            changed_files: Vec::new(),
            unavailable: true,
            shared,
        }
    }
}

/// One `diff-tree --raw` record.
struct RawChange {
    old_mode: String,
    new_mode: String,
    old_id: String,
    new_id: String,
    status: ChangeStatus,
    path: String,
}

impl RawChange {
    fn is_text_candidate(&self) -> bool {
        let regular = |mode: &str| matches!(mode, "100644" | "100755" | "000000");
        regular(&self.old_mode) && regular(&self.new_mode)
    }
}

fn is_zero(id: &str) -> bool {
    id.bytes().all(|byte| byte == b'0')
}

/// The changes from `before` to `after` in `dir`'s repository.
pub(crate) fn diff(
    dir: &PrivateDir,
    before: &Snapshot,
    after: &Snapshot,
    shared: bool,
) -> Result<EditDiff, Failure> {
    let root = dir.repository.root.clone();
    let mut changes = if before.tree == after.tree {
        Vec::new()
    } else {
        let raw = dir.git(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                &before.tree,
                &after.tree,
            ],
            None,
            LONG_STEP_TIMEOUT,
            IndexChoice::Absent,
        )?;
        parse_raw(&raw)
    };
    let texts = read_texts(dir, &changes)?;
    // A change of end-of-line style alone is noise (`gGo`).
    changes.retain(|change| {
        texts.get(&change.path).is_none_or(|(old, new)| {
            change.status != ChangeStatus::Modified
                || old.replace("\r\n", "\n") != new.replace("\r\n", "\n")
        })
    });
    let mut files = Vec::new();
    for change in &changes {
        if files.len() == MAX_SHOWN_FILES {
            break;
        }
        if let Some((old, new)) = texts.get(&change.path) {
            files.push(FileChange {
                path: root.join(&change.path),
                status: change.status,
                before: old.clone(),
                after: new.clone(),
            });
        }
    }
    // Oversized files the command created or touched: listed, not hashed.
    let oversized: Vec<&String> = after
        .oversized
        .iter()
        .filter(|(path, stamp)| before.oversized.get(*path) != Some(stamp))
        .map(|(path, _)| path)
        .collect();
    let total = changes.len() + oversized.len();
    let changed_files = changes
        .iter()
        .map(|change| &change.path)
        .chain(oversized.iter().copied())
        .take(MAX_LISTED_FILES)
        .map(|path| root.join(path))
        .collect();
    Ok(EditDiff {
        repo_root: root,
        more_files: total - files.len(),
        files,
        changed_files,
        unavailable: !oversized.is_empty(),
        shared,
    })
}

fn parse_raw(raw: &[u8]) -> Vec<RawChange> {
    let fields = split_z(raw);
    let mut changes = Vec::new();
    let mut fields = fields.into_iter();
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let mut parts = meta.trim_start_matches(':').split(' ');
        let (Some(old_mode), Some(new_mode), Some(old_id), Some(new_id), Some(status)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            continue;
        };
        let status = match status.chars().next() {
            Some('A') => ChangeStatus::Created,
            Some('D') => ChangeStatus::Deleted,
            Some(_) | None => ChangeStatus::Modified,
        };
        if !safe_relative_path(&path) {
            continue;
        }
        changes.push(RawChange {
            old_mode: old_mode.to_string(),
            new_mode: new_mode.to_string(),
            old_id: old_id.to_string(),
            new_id: new_id.to_string(),
            status,
            path,
        });
    }
    changes
}

/// The before and after text of the first [`MAX_READ_FILES`] regular-file
/// changes whose blobs are small UTF-8 text, by path.
fn read_texts(
    dir: &PrivateDir,
    changes: &[RawChange],
) -> Result<BTreeMap<String, (String, String)>, Failure> {
    let candidates: Vec<&RawChange> = changes
        .iter()
        .filter(|change| change.is_text_candidate())
        .take(MAX_READ_FILES)
        .collect();
    let ids: Vec<&str> = candidates
        .iter()
        .flat_map(|change| [change.old_id.as_str(), change.new_id.as_str()])
        .filter(|id| !is_zero(id))
        .collect();
    let blobs = if ids.is_empty() {
        BTreeMap::new()
    } else {
        read_blobs(dir, &ids)?
    };
    let text = |id: &str| -> Option<String> {
        if is_zero(id) {
            return Some(String::new());
        }
        let bytes = blobs.get(id)?;
        if bytes.contains(&0) {
            return None;
        }
        String::from_utf8(bytes.clone()).ok()
    };
    Ok(candidates
        .into_iter()
        .filter_map(|change| {
            Some((
                change.path.clone(),
                (text(&change.old_id)?, text(&change.new_id)?),
            ))
        })
        .collect())
}

/// `items`, one per line.
fn lines<'a>(items: impl Iterator<Item = &'a str>) -> String {
    items.fold(String::new(), |mut out, item| {
        out.push_str(item);
        out.push('\n');
        out
    })
}

/// The bytes of the blobs among `ids` no larger than [`MAX_BLOB_BYTES`].
fn read_blobs(dir: &PrivateDir, ids: &[&str]) -> Result<BTreeMap<String, Vec<u8>>, Failure> {
    let request = lines(ids.iter().copied());
    let sizes = dir.git(
        &[
            "cat-file",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ],
        Some(request.as_bytes()),
        LONG_STEP_TIMEOUT,
        IndexChoice::Absent,
    )?;
    let small: Vec<String> = String::from_utf8_lossy(&sizes)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(' ');
            let (id, kind, size) = (parts.next()?, parts.next()?, parts.next()?);
            (kind == "blob" && size.parse::<u64>().ok()? <= MAX_BLOB_BYTES).then(|| id.to_string())
        })
        .collect();
    let mut blobs = BTreeMap::new();
    if small.is_empty() {
        return Ok(blobs);
    }
    let request = lines(small.iter().map(String::as_str));
    let out = dir.git(
        &["cat-file", "--batch"],
        Some(request.as_bytes()),
        LONG_STEP_TIMEOUT,
        IndexChoice::Absent,
    )?;
    let mut rest = out.as_slice();
    while let Some(newline) = rest.iter().position(|byte| *byte == b'\n') {
        let header = String::from_utf8_lossy(&rest[..newline]).into_owned();
        rest = &rest[newline + 1..];
        let mut parts = header.split(' ');
        let (Some(id), Some(_kind), Some(size)) = (parts.next(), parts.next(), parts.next()) else {
            break;
        };
        let Ok(size) = size.parse::<usize>() else {
            break;
        };
        if rest.len() < size {
            break;
        }
        blobs.insert(id.to_string(), rest[..size].to_vec());
        rest = rest.get(size + 1..).unwrap_or_default();
    }
    Ok(blobs)
}

/// The git subcommands whose working-tree changes are not worth a diff
/// (`xWi`): a branch switch or a reset rewrites files the model did not
/// edit.
const GIT_TREE_OPERATIONS: [&str; 11] = [
    "checkout",
    "switch",
    "stash",
    "pull",
    "merge",
    "rebase",
    "reset",
    "restore",
    "clean",
    "cherry-pick",
    "revert",
];

/// Whether `command`, as a whole, is one git working-tree operation
/// (optionally after `sudo`), read from the parsed command words.
pub(crate) fn is_git_tree_operation(command: &str) -> bool {
    let parsed = parse(command);
    if !parsed.complete || parsed.list.items.len() != 1 {
        return false;
    }
    let item = &parsed.list.items[0];
    if item.background || !item.rest.is_empty() || item.first.commands.len() != 1 {
        return false;
    }
    let Command::Simple(simple) = &item.first.commands[0] else {
        return false;
    };
    let words: Option<Vec<String>> = simple
        .words
        .iter()
        .map(crate::syntax::ast::Word::as_static)
        .collect();
    let Some(words) = words else {
        return false;
    };
    let mut words = words.iter().map(String::as_str).peekable();
    if words.peek() == Some(&"sudo") {
        words.next();
    }
    let Some(program) = words.next() else {
        return false;
    };
    if program.rsplit('/').next() != Some("git") {
        return false;
    }
    // Global options before the subcommand; `-C` and `-c` take a value.
    while let Some(word) = words.next() {
        match word {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => {
                words.next();
            }
            option if option.starts_with('-') => {}
            subcommand => return GIT_TREE_OPERATIONS.contains(&subcommand),
        }
    }
    false
}
