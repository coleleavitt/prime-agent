//! A project's lessons file, written where both harnesses read it.
//!
//! The file is `project_error_lessons.md` in the project's memory directory
//! (Claude Code's memdir layout: frontmatter, then the facts; a one-line
//! entry in `MEMORY.md` points at it). Each fact is a trigger -> action line
//! with a provenance line below it. A key has one fact: a repeat replaces it
//! in place, and past [`MAX_PROJECT_FACTS`] the facts last seen longest ago
//! make room.
//!
//! Two places get the same text:
//!
//! - prime-agent's own project memory (`<agent dir>/projects/<slug>/memory`),
//!   through the memory database's tree (`memory.db` is authoritative for
//!   those files, so a raw file write would be lost or overwritten), or as a
//!   plain file when the build has no memory database;
//! - Claude Code's project memory (`<claude dir>/projects/<slug>/memory`),
//!   which Claude Code reads and prime-agent reads back as a mirror (and
//!   shows as an overlay under `claudeCodeMemory`). Those files are the
//!   origin, so they are written as files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pa_core::memory::{MemoryError, MemoryPath};
use pa_memory::{MemoryDb, TreeScope};

use super::text::{Entry, parse_blocks};

/// The lessons file in a memory directory.
pub const FACTS_FILE: &str = "project_error_lessons.md";
/// Facts one project keeps.
pub const MAX_PROJECT_FACTS: usize = 30;
const INDEX_FILE: &str = "MEMORY.md";

/// The two files a tier holds for this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoryFile {
    Facts,
    Index,
}

impl MemoryFile {
    fn file_name(self) -> &'static str {
        match self {
            Self::Facts => FACTS_FILE,
            Self::Index => INDEX_FILE,
        }
    }
}

const INDEX_LINE: &str = "- [Error lessons](project_error_lessons.md) - trigger -> action facts from errors fixed in 2 or more sessions (agent-written)";

/// One place a project's memory file lives.
pub enum Tier {
    /// prime-agent's project memory in the memory database.
    Database { db: Arc<MemoryDb>, scope: TreeScope },
    /// A memory directory: prime-agent's own without a database, or Claude
    /// Code's.
    Directory(PathBuf),
}

impl Tier {
    fn read(&self, file: MemoryFile) -> Result<Option<String>, String> {
        match self {
            Self::Database { db, scope } => {
                let path =
                    MemoryPath::parse(file.file_name()).map_err(|error| error.to_string())?;
                match db.tree_read(scope, &path) {
                    Ok(text) => Ok(Some(text)),
                    Err(MemoryError::NotFound { .. }) => Ok(None),
                    Err(error) => Err(error.to_string()),
                }
            }
            Self::Directory(dir) => {
                let path = dir.join(file.file_name());
                match std::fs::read_to_string(&path) {
                    Ok(text) => Ok(Some(text)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(format!("{}: {error}", path.display())),
                }
            }
        }
    }

    fn write(&self, file: MemoryFile, text: &str) -> Result<(), String> {
        match self {
            Self::Database { db, scope } => {
                let path =
                    MemoryPath::parse(file.file_name()).map_err(|error| error.to_string())?;
                db.tree_write(scope, &path, text)
                    .map_err(|error| error.to_string())
            }
            Self::Directory(dir) => {
                let path = dir.join(file.file_name());
                write_atomically(dir, &path, text)
                    .map_err(|error| format!("{}: {error}", path.display()))
            }
        }
    }
}

/// Write `path` (in `dir`) through a temp file and a rename.
fn write_atomically(dir: &Path, path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let staged = path.with_extension(format!("md.{}.tmp", std::process::id()));
    std::fs::write(&staged, text)?;
    std::fs::rename(&staged, path)
}

/// Facts last seen longest ago are dropped past the cap; among equals the
/// one fewer sessions fixed goes first.
fn cap_by_age(entries: &mut Vec<Entry>, cap: usize) {
    while entries.len() > cap {
        let oldest = entries
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                a.last_seen
                    .cmp(&b.last_seen)
                    .then(a.sessions.cmp(&b.sessions))
                    .then(b.key.cmp(&a.key))
            })
            .map(|(index, _)| index);
        match oldest {
            Some(index) => entries.remove(index),
            None => break,
        };
    }
}

/// The file's entries after `new` replaced the ones with the same key and
/// added the rest, capped.
fn merged_entries(existing: Option<&str>, new: &[Entry]) -> Vec<Entry> {
    let mut held = existing.map(parse_blocks).unwrap_or_default();
    for entry in new {
        match held.iter_mut().find(|slot| slot.key == entry.key) {
            Some(slot) => *slot = entry.clone(),
            None => held.push(entry.clone()),
        }
    }
    cap_by_age(&mut held, MAX_PROJECT_FACTS);
    held
}

fn render(entries: &[Entry]) -> String {
    let facts: Vec<String> = entries.iter().map(Entry::block).collect();
    format!(
        "---\nname: project_error_lessons\ndescription: Facts from errors this project's sessions fixed in 2 or more sessions (written by the agent: a trigger and what fixed it, one line each)\ntype: project\n---\n\nEach fact is replaced when it changes. Check one against the code before relying on it.\n\n{}\n",
        facts.join("\n")
    )
}

/// The file text after merging `new` into `existing`.
#[must_use]
pub fn merged_file(existing: Option<&str>, new: &[Entry]) -> String {
    render(&merged_entries(existing, new))
}

/// Merge `entries` into `tier`'s lessons file and make sure its `MEMORY.md`
/// points at it. The keys whose line is new or different now.
///
/// # Errors
///
/// The tier could not be read or written.
pub fn write_facts(tier: &Tier, entries: &[Entry]) -> Result<Vec<String>, String> {
    let current = tier.read(MemoryFile::Facts)?;
    let text = merged_file(current.as_deref(), entries);
    let held = current.as_deref().map(parse_blocks).unwrap_or_default();
    let changed: Vec<String> = entries
        .iter()
        .filter(|entry| !held.contains(entry))
        .map(|entry| entry.key.clone())
        .collect();
    if current.as_deref() != Some(text.as_str()) {
        tier.write(MemoryFile::Facts, &text)?;
    }
    let index = tier.read(MemoryFile::Index)?;
    if !index
        .as_deref()
        .is_some_and(|text| text.contains(&format!("({FACTS_FILE})")))
    {
        let mut text = index.unwrap_or_default().trim_end().to_string();
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(INDEX_LINE);
        text.push('\n');
        tier.write(MemoryFile::Index, &text)?;
    }
    Ok(changed)
}
