//! The interactive `--resume <selector>` and `/resume <selector>` resolve (Claude Code's
//! `--resume <value>`): an existing session file, then a saved session id (exact or a unique
//! prefix/suffix, this directory's sessions first), then a saved session's title (exact,
//! case-insensitive, this directory's sessions first). A selector that matches several saved
//! sessions opens the agents view searching for it. One that matches none tries the installed
//! external session sources (a Claude Code session id or exact title, imported into a new
//! session file that resumes), then attaches a running session by that selector, and that
//! attach's miss opens the same search.

use std::path::Path;

use pa_core::session::discovery::{
    ResolvedSession,
    SessionSelectorError,
    looks_like_session_path,
    resolve_session_path,
};
use pa_core::session::external_sessions::{self, ExternalMatch, ImportedSession};
use pa_daemon::session_store::{SessionInfo, list_sessions};
use pa_tui::interactive::SessionSelection;

use crate::config;

/// Where a resume selector leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeLaunch {
    /// Open this session (a saved file, or a running session by its selector).
    Open(SessionSelection),
    /// Several saved sessions match: the agents view opens searching for the selector.
    Search { query: String, notice: String },
}

/// Resolve one resume selector against the saved sessions in `session_dir`.
pub(crate) fn resolve_resume_launch(
    selector: &str,
    cwd: &Path,
    session_dir: &Path,
) -> ResumeLaunch {
    let selector = selector.trim();
    let path = config::expand_tilde_path(selector);
    if path.is_file() {
        return ResumeLaunch::Open(SessionSelection::Resume(path));
    }
    let candidate = session_dir.join(format!("{selector}.jsonl"));
    if candidate.is_file() {
        return ResumeLaunch::Open(SessionSelection::Resume(candidate));
    }
    if selector.is_empty() || looks_like_session_path(selector) {
        return ResumeLaunch::Open(SessionSelection::Attach(selector.to_string()));
    }
    match resolve_session_path(selector, cwd, session_dir) {
        Ok(
            ResolvedSession::Path(path)
            | ResolvedSession::Local(path)
            | ResolvedSession::Global { path, .. },
        ) => return ResumeLaunch::Open(SessionSelection::Resume(path)),
        Err(SessionSelectorError::Ambiguous { matches, .. }) => {
            return search(selector, matches.len());
        }
        Err(SessionSelectorError::NotFound { .. }) => {}
    }
    let sessions = list_sessions(session_dir);
    let titled = sessions_titled(&sessions, selector, cwd);
    match titled.as_slice() {
        [] => {}
        [only] => return ResumeLaunch::Open(SessionSelection::Resume(only.path.clone())),
        several => return search(selector, several.len()),
    }
    // Another product's session (a Claude Code session id or title): imported into a new
    // session file, which resumes.
    match import_external(selector, cwd, session_dir) {
        None => ResumeLaunch::Open(SessionSelection::Attach(selector.to_string())),
        Some(Ok(imported)) => ResumeLaunch::Open(SessionSelection::Resume(imported.path)),
        Some(Err(notice)) => ResumeLaunch::Search {
            query: selector.to_string(),
            notice,
        },
    }
}

/// Resolve `selector` against the installed external session sources (Claude Code's
/// transcripts) and import the one it names into `session_dir`. `None` when no source
/// knows it; `Err` carries the notice for several matches or a failed import.
pub(crate) fn import_external(
    selector: &str,
    cwd: &Path,
    session_dir: &Path,
) -> Option<Result<ImportedSession, String>> {
    let (source, found) = external_sessions::find(selector, cwd)?;
    let label = source.label().to_string();
    Some(match found {
        ExternalMatch::None => return None,
        ExternalMatch::Many(count) => Err(format!(
            "{count} {label} sessions match \"{selector}\" — pick one."
        )),
        ExternalMatch::One(row) => source
            .import(&row.id, session_dir)
            .map_err(|error| format!("Could not import the {label} session: {error}")),
    })
}

fn search(selector: &str, matches: usize) -> ResumeLaunch {
    ResumeLaunch::Search {
        query: selector.to_string(),
        notice: format!("{matches} saved sessions match \"{selector}\" — pick one."),
    }
}

/// The saved sessions whose title (the `session_info` name) equals `title` ignoring case and
/// surrounding whitespace: this directory's when any match here, else every directory's.
pub(crate) fn sessions_titled<'a>(
    sessions: &'a [SessionInfo],
    title: &str,
    cwd: &Path,
) -> Vec<&'a SessionInfo> {
    let wanted = title.trim().to_lowercase();
    let named: Vec<&SessionInfo> = sessions
        .iter()
        .filter(|info| {
            info.name
                .as_deref()
                .is_some_and(|name| name.trim().to_lowercase() == wanted)
        })
        .collect();
    let here: Vec<&SessionInfo> = named
        .iter()
        .copied()
        .filter(|info| pa_types::platform::same_directory(Path::new(&info.cwd), cwd))
        .collect();
    if here.is_empty() { named } else { here }
}
