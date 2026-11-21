//! Who owns a managed worktree, and whether anything still works in it.
//!
//! The owner marker is git's own worktree lock (Claude Code's design): its
//! reason names the session and the process that made the worktree, with the
//! process's start identity so a reused pid is not mistaken for the owner.
//! git itself then refuses `git worktree remove` and `prune` on it, so a
//! stray cleanup by hand cannot take it either.
//!
//! The creating process is not always the one working in the worktree (the
//! client of a `--worktree` session may exit while the daemon's worker goes
//! on), so the lock alone never proves a worktree idle: [`processes_inside`]
//! also looks for any live process whose working directory is inside it.

use std::path::{Path, PathBuf};

use super::{WorktreeError, git};

/// The first word of every lock reason prime-agent writes.
pub const LOCK_PREFIX: &str = "prime-agent";

/// The session and process a lock names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub session_id: Option<String>,
    pub pid: u32,
    /// [`pa_types::platform::process::process_start_id`] when it was readable.
    pub start_id: Option<String>,
}

impl Owner {
    /// This process, for the session `session_id`.
    #[must_use]
    pub fn current(session_id: Option<&str>) -> Self {
        let pid = std::process::id();
        Self {
            session_id: session_id.map(str::to_string),
            pid,
            start_id: pa_types::platform::process::process_start_id(pid),
        }
    }

    /// The lock reason: `prime-agent session <id|-> pid <pid> start <id|->`.
    /// The start identity comes last because the BSD form holds spaces.
    #[must_use]
    pub fn reason(&self) -> String {
        format!(
            "{LOCK_PREFIX} session {} pid {} start {}",
            self.session_id.as_deref().unwrap_or("-"),
            self.pid,
            self.start_id.as_deref().unwrap_or("-")
        )
    }

    /// The owner a reason written by [`Owner::reason`] names; `None` for any
    /// other text (a lock someone else wrote).
    #[must_use]
    pub fn parse(reason: &str) -> Option<Self> {
        let rest = reason
            .trim()
            .strip_prefix(LOCK_PREFIX)?
            .strip_prefix(" session ")?;
        let (session, rest) = rest.split_once(" pid ")?;
        let (pid, start) = rest.split_once(" start ")?;
        let pid = pid.parse().ok()?;
        let present = |text: &str| (text != "-" && !text.is_empty()).then(|| text.to_string());
        Some(Self {
            session_id: present(session),
            pid,
            start_id: present(start.trim()),
        })
    }

    /// Whether the owning process still runs: its pid is live and, when a
    /// start identity was recorded and can be read now, it is the same
    /// process. A liveness probe that fails counts as alive.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        if let Ok(false) = pa_types::platform::process::is_process_alive(self.pid) {
            return false;
        }
        match (
            self.start_id.as_deref(),
            pa_types::platform::process::process_start_id(self.pid),
        ) {
            (Some(recorded), Some(current)) => recorded == current,
            (None, _) | (_, None) => true,
        }
    }
}

/// A worktree's lock, as git lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockState {
    Unlocked,
    /// A lock prime-agent wrote.
    Ours(Owner),
    /// A lock with any other reason (or none), written by a person or another
    /// tool: never released here.
    Foreign(String),
}

/// The lock on `path`, read from `git worktree list --porcelain -z` in
/// `repo_root`.
///
/// # Errors
///
/// git's failure, or a path git does not list.
pub fn lock_state(repo_root: &Path, path: &Path) -> Result<LockState, WorktreeError> {
    let listing = git::stdout(repo_root, &["worktree", "list", "--porcelain", "-z"])?;
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let wanted = canonical(path);
    // Records are runs of NUL-terminated attributes separated by an empty one.
    let mut current: Option<PathBuf> = None;
    let mut found = false;
    let mut lock = LockState::Unlocked;
    for field in listing.split('\0') {
        if field.is_empty() {
            if found {
                return Ok(lock);
            }
            current = None;
            continue;
        }
        if let Some(listed) = field.strip_prefix("worktree ") {
            current = Some(canonical(Path::new(listed)));
            found = current.as_deref() == Some(wanted.as_path());
            lock = LockState::Unlocked;
        } else if found && (field == "locked" || field.starts_with("locked ")) {
            let reason = field.strip_prefix("locked").unwrap_or_default().trim();
            lock = Owner::parse(reason)
                .map_or_else(|| LockState::Foreign(reason.to_string()), LockState::Ours);
        }
    }
    if found && current.is_some() {
        return Ok(lock);
    }
    Err(WorktreeError::NotAWorktree {
        name: path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default(),
        path: path.to_path_buf(),
    })
}

/// Lock `path` for `owner`. Best effort: a worktree that cannot be locked
/// still works; the failure is logged.
pub(super) fn lock(repo_root: &Path, path: &Path, owner: &Owner) {
    let reason = owner.reason();
    let path_text = path.to_string_lossy();
    match git::run(
        repo_root,
        &["worktree", "lock", "--reason", &reason, &path_text],
    ) {
        Ok(output) if output.success => {}
        Ok(output) => tracing::warn!(
            path = %path.display(),
            stderr = output.stderr.trim(),
            "worktree: could not lock the new worktree"
        ),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "worktree: could not lock the new worktree");
        }
    }
}

/// Release the lock on `path`.
///
/// # Errors
///
/// git's failure.
pub(super) fn unlock(repo_root: &Path, path: &Path) -> Result<(), WorktreeError> {
    let path_text = path.to_string_lossy();
    git::run(repo_root, &["worktree", "unlock", &path_text])?.ok("git worktree unlock")?;
    Ok(())
}

/// The live processes (other than this one) whose working directory is
/// `path` or inside it: the daemon worker of a session working there, its
/// kernel, a shell. `None` when the platform does not expose working
/// directories (only Linux's `/proc` is read): the caller must treat that as
/// "maybe in use".
#[must_use]
pub fn processes_inside(path: &Path) -> Option<Vec<u32>> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let root = std::fs::canonicalize(path).ok()?;
    let entries = std::fs::read_dir("/proc").ok()?;
    let own = std::process::id();
    let mut inside = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own {
            continue;
        }
        // Another user's process is unreadable and cannot work in this
        // user's worktree anyway.
        if let Ok(cwd) = std::fs::read_link(entry.path().join("cwd"))
            && cwd.starts_with(&root)
        {
            inside.push(pid);
        }
    }
    inside.sort_unstable();
    Some(inside)
}
