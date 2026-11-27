//! The changes between two snapshots (`hGo`): `git diff-tree --raw` for the
//! change list, then `git cat-file` for the before and after bytes of the
//! first files. The bytes, not git's patch text, leave the crate, so the
//! host renders its own numbered rows.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::private_dir::{
    Failure,
    IndexChoice,
    LONG_STEP_TIMEOUT,
    MAX_GIT_OUTPUT,
    PrivateDir,
    safe_relative_path,
};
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
/// The largest prior content kept for a checkpoint: one `cat-file` answer
/// must fit [`MAX_GIT_OUTPUT`] with its header.
const MAX_PRIOR_FILE_BYTES: u64 = MAX_GIT_OUTPUT as u64 - 4096;
/// The prior bytes one command keeps in all, until the host takes them.
const MAX_PRIOR_TOTAL_BYTES: u64 = 32 * 1024 * 1024;

/// Why a changed file's prior content is not kept.
pub const PRIOR_TOO_LARGE: &str = "it was too large for the command's snapshot";
/// The path held a symbolic link or a submodule before the command.
pub const PRIOR_NOT_REGULAR: &str = "it was not a regular file before the command";
/// The command changed more bytes than one snapshot keeps.
pub const PRIOR_PAST_BUDGET: &str = "the command changed more than its snapshot keeps";
/// The snapshot's objects could not be read.
pub const PRIOR_UNREADABLE: &str = "the command's snapshot could not be read";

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

/// A changed file's content before the command, for the host's file
/// checkpoints (`/rewind`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PriorContent {
    /// No file at the path (the command created it).
    Absent,
    /// The file's bytes.
    Bytes(Vec<u8>),
    /// Not kept, with the reason ([`PRIOR_TOO_LARGE`] and kin).
    Unavailable(&'static str),
}

/// One changed path with its content before the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorFile {
    /// The file's absolute path.
    pub path: PathBuf,
    pub before: PriorContent,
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
    /// Every changed path's content before the command, in change order,
    /// when the request asked for them (`editDiffPriors`); end-of-line-only
    /// changes included.
    pub priors: Vec<PriorFile>,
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
            priors: Vec::new(),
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

/// The changes from `before` to `after` in `dir`'s repository, with each
/// changed path's prior content when `with_priors`.
pub(crate) fn diff(
    dir: &PrivateDir,
    before: &Snapshot,
    after: &Snapshot,
    shared: bool,
    with_priors: bool,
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
    // Oversized files the command created or touched: listed, not hashed.
    let oversized: Vec<&String> = after
        .oversized
        .iter()
        .filter(|(path, stamp)| before.oversized.get(*path) != Some(stamp))
        .map(|(path, _)| path)
        .collect();
    let priors = if with_priors {
        read_priors(dir, before, &changes, &oversized)
    } else {
        Vec::new()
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
        priors,
    })
}

/// Where one changed path's prior content comes from.
enum PriorSource {
    Known(PriorContent),
    /// A regular file's blob in the private objects.
    Blob(String),
}

/// Each changed path's content before the command: the old blob of each
/// raw change, and for an oversized file the command touched, its entry
/// in the snapshot before (absent when it had none and was not oversized
/// then either: a file git did not ignore is always in one of the two).
/// A read failure leaves the files unavailable; it never fails the diff.
fn read_priors(
    dir: &PrivateDir,
    before: &Snapshot,
    changes: &[RawChange],
    oversized: &[&String],
) -> Vec<PriorFile> {
    let sources = prior_sources(dir, before, changes, oversized);
    let ids: Vec<&str> = sources
        .iter()
        .filter_map(|(_, source)| match source {
            PriorSource::Blob(id) => Some(id.as_str()),
            PriorSource::Known(_) => None,
        })
        .collect();
    let (blobs, refused) = read_prior_blobs(dir, &ids);
    let root = &dir.repository.root;
    sources
        .iter()
        .map(|(path, source)| {
            let before = match source {
                PriorSource::Known(content) => content.clone(),
                // A blob two paths share is fetched once.
                PriorSource::Blob(id) => match (blobs.get(id), refused.get(id)) {
                    (Some(bytes), _) => PriorContent::Bytes(bytes.clone()),
                    (None, Some(reason)) => PriorContent::Unavailable(reason),
                    (None, None) => PriorContent::Unavailable(PRIOR_UNREADABLE),
                },
            };
            PriorFile {
                path: root.join(path),
                before,
            }
        })
        .collect()
}

/// Where each changed path's prior content comes from, in change order,
/// oversized files last.
fn prior_sources(
    dir: &PrivateDir,
    before: &Snapshot,
    changes: &[RawChange],
    oversized: &[&String],
) -> Vec<(String, PriorSource)> {
    let regular = |mode: &str| matches!(mode, "100644" | "100755");
    let mut sources: Vec<(String, PriorSource)> = changes
        .iter()
        .map(|change| {
            let source = if is_zero(&change.old_id) {
                PriorSource::Known(PriorContent::Absent)
            } else if regular(&change.old_mode) {
                PriorSource::Blob(change.old_id.clone())
            } else {
                PriorSource::Known(PriorContent::Unavailable(PRIOR_NOT_REGULAR))
            };
            (change.path.clone(), source)
        })
        .collect();
    let untouched: Vec<&str> = oversized
        .iter()
        .map(|path| path.as_str())
        .filter(|path| !changes.iter().any(|change| change.path == *path))
        .collect();
    let entries = if untouched
        .iter()
        .any(|path| !before.oversized.contains_key(*path))
    {
        tree_entries(dir, &before.tree, &untouched)
    } else {
        Ok(BTreeMap::new())
    };
    for path in untouched {
        let source = if before.oversized.contains_key(path) {
            PriorSource::Known(PriorContent::Unavailable(PRIOR_TOO_LARGE))
        } else {
            match &entries {
                Err(_) => PriorSource::Known(PriorContent::Unavailable(PRIOR_UNREADABLE)),
                Ok(entries) => match entries.get(path) {
                    None => PriorSource::Known(PriorContent::Absent),
                    Some((mode, id)) if regular(mode) => PriorSource::Blob(id.clone()),
                    Some(_) => PriorSource::Known(PriorContent::Unavailable(PRIOR_NOT_REGULAR)),
                },
            }
        };
        sources.push((path.to_string(), source));
    }
    sources
}

/// The bytes of the blobs `ids` within the caps, in order, each fetch
/// sized to fit one git answer; the refused ones with the reason.
fn read_prior_blobs(
    dir: &PrivateDir,
    ids: &[&str],
) -> (BTreeMap<String, Vec<u8>>, BTreeMap<String, &'static str>) {
    let mut blobs = BTreeMap::new();
    let mut refused = BTreeMap::new();
    if ids.is_empty() {
        return (blobs, refused);
    }
    let Ok(sizes) = blob_sizes(dir, ids) else {
        return (blobs, refused);
    };
    let mut kept: Vec<(&str, u64)> = Vec::new();
    let mut total = 0u64;
    for &id in ids {
        match sizes.get(id) {
            None => {}
            Some(&size) if size > MAX_PRIOR_FILE_BYTES => {
                refused.insert(id.to_string(), PRIOR_TOO_LARGE);
            }
            Some(_) if kept.iter().any(|(kept, _)| *kept == id) => {}
            Some(&size) if total + size > MAX_PRIOR_TOTAL_BYTES => {
                refused.insert(id.to_string(), PRIOR_PAST_BUDGET);
            }
            Some(&size) => {
                total += size;
                kept.push((id, size));
            }
        }
    }
    for batch in fetch_batches(&kept) {
        blobs.extend(fetch_blobs(dir, &batch).unwrap_or_default());
    }
    (blobs, refused)
}

/// The `(mode, id)` of each of `paths` in `tree` (a path the tree lacks is
/// missing from the answer).
fn tree_entries(
    dir: &PrivateDir,
    tree: &str,
    paths: &[&str],
) -> Result<BTreeMap<String, (String, String)>, Failure> {
    let mut args = vec!["ls-tree", "-z", "--full-tree", tree, "--"];
    args.extend_from_slice(paths);
    let out = dir.git(&args, None, LONG_STEP_TIMEOUT, IndexChoice::Absent)?;
    Ok(split_z(&out)
        .into_iter()
        .filter_map(|record| {
            let (meta, path) = record.split_once('\t')?;
            let mut parts = meta.split(' ');
            let (mode, _kind, id) = (parts.next()?, parts.next()?, parts.next()?);
            Some((path.to_string(), (mode.to_string(), id.to_string())))
        })
        .collect())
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
/// Fetched in batches that each fit one git answer: twenty changed files
/// hold up to forty such blobs, past [`MAX_GIT_OUTPUT`] in one call.
fn read_blobs(dir: &PrivateDir, ids: &[&str]) -> Result<BTreeMap<String, Vec<u8>>, Failure> {
    let small: Vec<(String, u64)> = blob_sizes(dir, ids)?
        .into_iter()
        .filter(|(_, size)| *size <= MAX_BLOB_BYTES)
        .collect();
    let small: Vec<(&str, u64)> = small
        .iter()
        .map(|(id, size)| (id.as_str(), *size))
        .collect();
    let mut blobs = BTreeMap::new();
    for batch in fetch_batches(&small) {
        blobs.extend(fetch_blobs(dir, &batch)?);
    }
    Ok(blobs)
}

/// `blobs` (id, size) split, in order, into `cat-file --batch` requests
/// whose answers (each blob plus its header line) stay within
/// [`MAX_GIT_OUTPUT`]; a single blob too large for that goes alone.
fn fetch_batches<'a>(blobs: &[(&'a str, u64)]) -> Vec<Vec<&'a str>> {
    let mut batches = Vec::new();
    let mut batch: Vec<&str> = Vec::new();
    let mut batch_bytes = 0u64;
    for &(id, size) in blobs {
        let size = size + 256;
        if !batch.is_empty() && batch_bytes + size > MAX_GIT_OUTPUT as u64 {
            batches.push(std::mem::take(&mut batch));
            batch_bytes = 0;
        }
        batch.push(id);
        batch_bytes += size;
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

/// The size of each blob among `ids` (a missing object or a non-blob is
/// left out).
fn blob_sizes(dir: &PrivateDir, ids: &[&str]) -> Result<BTreeMap<String, u64>, Failure> {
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
    Ok(String::from_utf8_lossy(&sizes)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(' ');
            let (id, kind, size) = (parts.next()?, parts.next()?, parts.next()?);
            (kind == "blob").then_some((id.to_string(), size.parse::<u64>().ok()?))
        })
        .collect())
}

/// The bytes of the blobs `ids`, in one `cat-file --batch`.
fn fetch_blobs(dir: &PrivateDir, ids: &[&str]) -> Result<BTreeMap<String, Vec<u8>>, Failure> {
    let request = lines(ids.iter().copied());
    let out = dir.git(
        &["cat-file", "--batch"],
        Some(request.as_bytes()),
        LONG_STEP_TIMEOUT,
        IndexChoice::Absent,
    )?;
    let mut blobs = BTreeMap::new();
    let mut rest = out.as_slice();
    while let Some(newline) = rest.iter().position(|byte| *byte == b'\n') {
        let header = String::from_utf8_lossy(&rest[..newline]).into_owned();
        rest = &rest[newline + 1..];
        let mut parts = header.split(' ');
        let (Some(id), Some(kind)) = (parts.next(), parts.next()) else {
            break;
        };
        // A missing (or ambiguous) object has a header only, no size and no
        // body: skip it and keep reading the later blobs.
        if matches!(kind, "missing" | "ambiguous") {
            continue;
        }
        let Some(size) = parts.next().and_then(|size| size.parse::<usize>().ok()) else {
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
