//! Saved-session catalog resolve (TS catalog `resolve`): the selector-to-session-file
//! lookup the supervisor uses when a client command addresses a session that is not
//! resident. Exact IDs precede cwd-scoped and global aliases; an ambiguous selector fails
//! with the TS error so callers can tell it apart from an unknown-target miss.

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use pa_types::platform::same_directory;

use crate::session_store::{SessionInfo, list_sessions, session_file_name};

/// Search aliases in this catalog, preferring the caller's working directory.
fn catalog_session_match<'a>(
    sessions: &'a [SessionInfo],
    selector: &str,
    cwd: &str,
) -> Result<Option<&'a SessionInfo>> {
    let matches = sessions
        .iter()
        .filter(|info| info.id.starts_with(selector) || info.name.as_deref() == Some(selector));
    if let Some(info) = unique_catalog_match(
        matches
            .clone()
            .filter(|info| same_directory(Path::new(&info.cwd), Path::new(cwd))),
        selector,
    )? {
        return Ok(Some(info));
    }
    unique_catalog_match(matches, selector)
}

fn unique_catalog_match<'a>(
    mut matches: impl Iterator<Item = &'a SessionInfo>,
    selector: &str,
) -> Result<Option<&'a SessionInfo>> {
    let first = matches.next();
    if matches.next().is_some() {
        return Err(anyhow!("Ambiguous session selector \"{selector}\""));
    }
    Ok(first)
}

/// Resolve one selector to a saved session. Exact IDs win before alias matches,
/// which search the cwd first within each catalog. A match in the archive restores from
/// `sessions-archive/` (written by older Rust releases) before waking its worker. Misses are `None` (the caller
/// answers its unknown-target error, not a catalog one).
pub(crate) fn resolve_saved_session(
    sessions_dir: &Path,
    archive_dir: &Path,
    selector: &str,
    cwd: &str,
) -> Result<Option<SessionInfo>> {
    let all = list_sessions(sessions_dir);
    if let Some(info) =
        unique_catalog_match(all.iter().filter(|info| info.id == selector), selector)?
    {
        return Ok(Some(info.clone()));
    }
    let archived = list_sessions(archive_dir);
    let matched = if let Some(info) =
        unique_catalog_match(archived.iter().filter(|info| info.id == selector), selector)?
    {
        Some(info)
    } else {
        if let Some(info) = catalog_session_match(&all, selector, cwd)? {
            return Ok(Some(info.clone()));
        }
        catalog_session_match(&archived, selector, cwd)?
    };
    let Some(info) = matched else {
        return Ok(None);
    };
    let destination = sessions_dir.join(session_file_name(&info.id));
    std::fs::create_dir_all(sessions_dir)?;
    // Stage in the live directory so custom sessions dirs on another
    // filesystem work too. Publish a complete file without replacing any
    // live path, even one the catalog could not parse.
    let temp = sessions_dir.join(format!(".restore-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    pa_core::platform::perms::set_private_mode(&mut options);
    let mut target = options.open(&temp)?;
    let result = (|| -> Result<()> {
        let mut source = std::fs::File::open(&info.path)?;
        std::io::copy(&mut source, &mut target)?;
        target.set_times(std::fs::FileTimes::new().set_modified(source.metadata()?.modified()?))?;
        target.sync_all()?;
        Ok(())
    })();
    drop(target);
    let result = result
        .and_then(|()| std::fs::hard_link(&temp, &destination).context("publish restored session"));
    let cleanup = std::fs::remove_file(&temp);
    result.with_context(|| format!("restore archived session {}", info.id))?;
    cleanup.with_context(|| format!("remove restore staging file {}", temp.display()))?;
    std::fs::remove_file(&info.path)
        .with_context(|| format!("unlink restored archive {}", info.path.display()))?;
    let mut restored = info.clone();
    restored.path = destination;
    Ok(Some(restored))
}
