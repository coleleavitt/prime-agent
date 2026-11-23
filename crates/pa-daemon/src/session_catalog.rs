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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::session_store::{SessionFile, session_file_name};

    fn temp_dir() -> crate::test_support::TestDir {
        crate::test_support::TestDir::new("pa-catalog-")
    }

    fn write_session(dir: &Path, cwd: &str, name: Option<&str>) -> (String, PathBuf) {
        let mut session = SessionFile::create(cwd, None, 0);
        if let Some(name) = name {
            session.append_session_info(name);
        }
        session.append_message(&serde_json::json!({
            "role": "user", "content": "hi", "timestamp": 1u64
        }));
        let path = dir.join(session_file_name(session.session_id()));
        session.set_path(path.clone());
        session.rewrite().unwrap();
        (session.session_id().to_string(), path)
    }

    #[test]
    fn resolves_by_id_prefix_and_exact_name() {
        let dir = temp_dir();
        let (id, _path) = write_session(&dir, "/work/a", Some("alpha"));
        let found = resolve_saved_session(&dir, &dir.join("archive"), &id[..8], "/work/a")
            .unwrap()
            .expect("id prefix resolves");
        assert_eq!(found.id, id);
        let found = resolve_saved_session(&dir, &dir.join("archive"), "alpha", "/work/a")
            .unwrap()
            .expect("name resolves");
        assert_eq!(found.id, id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_scope_wins_and_global_is_the_fallback() {
        let dir = temp_dir();
        let (id, _path) = write_session(&dir, "/work/a", Some("alpha"));
        // A different cwd still resolves through the global pass.
        let found = resolve_saved_session(&dir, &dir.join("archive"), "alpha", "/work/other")
            .unwrap()
            .expect("global fallback");
        assert_eq!(found.id, id);
        // The local pass serves the session's own cwd.
        let found = resolve_saved_session(&dir, &dir.join("archive"), &id[..8], "/work/a")
            .unwrap()
            .expect("local pass");
        assert_eq!(found.cwd, "/work/a");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ambiguous_selectors_carry_the_ts_error() {
        let dir = temp_dir();
        write_session(&dir, "/work/a", Some("alpha"));
        write_session(&dir, "/work/a", Some("alpha"));
        let error =
            resolve_saved_session(&dir, &dir.join("archive"), "alpha", "/work/a").unwrap_err();
        assert_eq!(error.to_string(), "Ambiguous session selector \"alpha\"");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exact_ids_outrank_names_in_every_catalog_scope() {
        let dir = temp_dir();
        let archive = dir.join("archive");
        std::fs::create_dir(&archive).unwrap();
        let (id, path) = write_session(&dir, "/work/exact", Some("intended"));
        write_session(&dir, "/work/exact", Some(&id));
        write_session(&dir, "/work/alias", Some(&id));
        for cwd in ["/work/exact", "/work/alias"] {
            let resolved = resolve_saved_session(&dir, &archive, &id, cwd)
                .unwrap()
                .unwrap();
            assert_eq!(resolved.path, path);
        }
        std::fs::rename(&path, archive.join(path.file_name().unwrap())).unwrap();
        let restored = resolve_saved_session(&dir, &archive, &id, "/work/alias")
            .unwrap()
            .unwrap();
        assert_eq!(restored.path, path);
        assert_eq!(restored.id, id);
    }

    #[test]
    fn archived_roots_restore_by_id_prefix_or_name_and_resolve_again() {
        for selector_index in 0..3 {
            let root = tempfile::TempDir::new().unwrap();
            let sessions = root.path().join("sessions");
            let archive = root.path().join("sessions-archive");
            std::fs::create_dir_all(&archive).unwrap();
            let (id, path) = write_session(&archive, "/work/a", Some("alpha"));
            let bytes = std::fs::read(&path).unwrap();
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            let mut expected = crate::session_store::read_session_info(&path).unwrap();
            expected.path = sessions.join(session_file_name(&id));
            let selector = [id.as_str(), &id[..8], "alpha"][selector_index];
            // A global lookup must still recover a root created before upgrade.
            let restored = resolve_saved_session(&sessions, &archive, selector, "/other")
                .unwrap()
                .expect("archived selector resolves");
            assert_eq!(restored, expected);
            assert_eq!(std::fs::read(&restored.path).unwrap(), bytes);
            assert_eq!(
                std::fs::metadata(&restored.path)
                    .unwrap()
                    .modified()
                    .unwrap(),
                modified
            );
            assert!(!path.exists(), "restored file leaves the archive");
            let again = resolve_saved_session(&sessions, &archive, selector, "/other")
                .unwrap()
                .expect("restored session resolves again");
            assert_eq!(again.id, id);
            assert_eq!(again.path, restored.path);
            assert_eq!(std::fs::read(&again.path).unwrap(), bytes);
        }
    }

    #[test]
    fn a_restore_never_clobbers_an_unreadable_live_session() {
        let root = tempfile::TempDir::new().unwrap();
        let sessions = root.path().join("sessions");
        let archive = root.path().join("sessions-archive");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        let (id, path) = write_session(&archive, "/work/a", Some("alpha"));
        let bytes = std::fs::read(&path).unwrap();
        let live_path = sessions.join(session_file_name(&id));
        let live_bytes = b"unparseable live session bytes\n";
        std::fs::write(&live_path, live_bytes).unwrap();
        for _ in 0..2 {
            assert!(resolve_saved_session(&sessions, &archive, "alpha", "/work/a").is_err());
            assert_eq!(std::fs::read(&live_path).unwrap(), live_bytes);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            let remaining: Vec<_> = std::fs::read_dir(&sessions)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(remaining, vec![live_path.clone()]);
        }
    }

    #[test]
    fn live_matches_win_over_archived_ones() {
        let root = tempfile::TempDir::new().unwrap();
        let sessions = root.path().join("sessions");
        let archive = root.path().join("sessions-archive");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        let (live_id, _) = write_session(&sessions, "/other", Some("alpha"));
        let (_, archived_path) = write_session(&archive, "/work/a", Some("alpha"));
        let bytes = std::fs::read(&archived_path).unwrap();
        let found = resolve_saved_session(&sessions, &archive, "alpha", "/work/a")
            .unwrap()
            .expect("live global match wins over archived local match");
        assert_eq!(found.id, live_id);
        assert_eq!(std::fs::read(&archived_path).unwrap(), bytes);
    }

    #[test]
    fn archived_matches_keep_local_scope_and_ambiguity_rules() {
        let root = tempfile::TempDir::new().unwrap();
        let sessions = root.path().join("sessions");
        let archive = root.path().join("sessions-archive");
        std::fs::create_dir_all(&archive).unwrap();
        let (local_id, _) = write_session(&archive, "/work/a", Some("alpha"));
        let (_, other_path) = write_session(&archive, "/other", Some("alpha"));
        let error = resolve_saved_session(&sessions, &archive, "alpha", "/third").unwrap_err();
        assert_eq!(error.to_string(), "Ambiguous session selector \"alpha\"");
        let found = resolve_saved_session(&sessions, &archive, "alpha", "/work/a")
            .unwrap()
            .expect("local archived match wins");
        assert_eq!(found.id, local_id);
        assert!(other_path.is_file(), "unselected archives stay in place");
    }

    #[test]
    fn a_miss_is_none_not_an_error() {
        let dir = temp_dir();
        write_session(&dir, "/work/a", Some("alpha"));
        let found = resolve_saved_session(&dir, &dir.join("archive"), "ghost", "/work/a").unwrap();
        assert!(found.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
