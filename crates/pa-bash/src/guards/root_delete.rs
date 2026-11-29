//! Root-delete rule (Claude Code 2.1.330's `rm` check, `tengu_typed_hummingbird`,
//! `src/utils/shell/rmGuard.ts`): an `rm` whose target is the filesystem
//! root, a system folder, `/home`, `/root` or the user's home folder itself
//! is refused, and so are many entries directly inside one of those at once
//! (a bare glob such as `~/*` or `/usr/*`, or 20 or more paths with that
//! parent) and a path that only an empty variable keeps from being the root
//! (`rm -rf "$DIR/"`, `rm -rf $DIR/*`).
//!
//! Matches are exact, like Claude Code's: `/usr` is refused, `/usr/local/bin/x`
//! and `~/.cache/x` are not. Targets resolve the way the shell and `rm` will
//! (after the `cd`s before the command, globs expanded, symlinks followed).
//! An `rm` on a remote host (`ssh host 'rm ...'`) and paths only known at run
//! time (`xargs rm`, `find -exec rm`) are not judged.
//!
//! The 2026-11-21 corpus (1,022 `rm` commands over 457 sessions) had no
//! command this rule refuses; the near misses it must allow (under the home
//! folder, under `/tmp`, under `/etc/nginx`, `$VAR/sub`) are the cases it must allow.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{Check, Rule};
use crate::model::files::{expand, join, unescape};
use crate::model::{Arg, Invocation, Via};
use crate::verdict::GuardKind;

pub(crate) struct RootDelete;

const BYPASS_ENV: &str = "PI_BASH_ALLOW_ROOT_DELETE";
const LATE_BYPASS_WARNING: &str = "prime-agent bash: PI_BASH_ALLOW_ROOT_DELETE appeared after kernel start and is ignored; the root-delete guard only honors it when the kernel is started with it set.";

/// Paths with one parent that make a command "many entries" (Claude Code's
/// run of 20).
const MANY: usize = 20;

/// Claude Code's Linux system folders, plus `/tmp` itself and the macOS
/// equivalents. Exact matches only.
const SYSTEM_FOLDERS: [&str; 44] = [
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/nix",
    "/nix/store",
    "/opt",
    "/proc",
    "/run",
    "/sbin",
    "/srv",
    "/sys",
    "/usr",
    "/var",
    "/var/lib",
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/lib32",
    "/usr/lib64",
    "/usr/libexec",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/usr/local",
    "/usr/share",
    "/usr/include",
    "/usr/lib64/ld-linux-x86-64.so.2",
    "/usr/lib/ld-linux-aarch64.so.1",
    "/home",
    "/root",
    "/tmp",
    "/Applications",
    "/Library",
    "/System",
    "/Users",
    "/Volumes",
    "/private",
    "/private/etc",
    "/private/var",
    "/private/tmp",
];

impl Rule for RootDelete {
    const GUARD: GuardKind = GuardKind::RootDelete;
    const LATE_BYPASS_WARNING: Option<&'static str> = Some(LATE_BYPASS_WARNING);

    fn judge(check: &Check<'_>) -> Option<String> {
        let home = check
            .context
            .var("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| resolve(Path::new(home)));
        check
            .model
            .invocations
            .iter()
            .find_map(|invocation| judge_invocation(invocation, home.as_deref()))
    }
}

/// What an `rm` would delete that it must not.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reason {
    Root,
    System(PathBuf),
    Home(PathBuf),
    /// Many entries directly inside a protected folder.
    ManyInside(PathBuf),
    /// A variable that, empty, leaves the root (`"$X/"`).
    EmptyVariable(String),
}

impl Reason {
    fn phrase(&self) -> String {
        match self {
            Reason::Root => "the filesystem root (/)".to_string(),
            Reason::System(path) => format!("the system folder {}", path.display()),
            Reason::Home(path) => format!("the home folder {}", path.display()),
            Reason::ManyInside(parent) => {
                format!("many entries directly inside {}", parent.display())
            }
            Reason::EmptyVariable(written) => format!(
                "{written}, which is the filesystem root when that variable is empty or unset (write ${{VAR:?}} to make an empty value an error)"
            ),
        }
    }
}

fn judge_invocation(invocation: &Invocation, home: Option<&Path>) -> Option<String> {
    if !invocation.runs("rm")
        || invocation
            .context
            .iter()
            .any(|via| matches!(via, Via::Remote { .. }))
    {
        return None;
    }
    let mut options_done = false;
    let mut targets: Vec<&Arg> = Vec::new();
    for arg in &invocation.argv[1..] {
        match arg {
            Arg::Known(text) if !options_done && text == "--" => options_done = true,
            Arg::Known(text) if !options_done && text.starts_with('-') && text.len() > 1 => {}
            Arg::Known(_) | Arg::Pattern(_) | Arg::Unknown(_) => targets.push(arg),
        }
    }
    let reason = targets_reason(invocation, &targets, home)?;
    Some(message(invocation, &reason))
}

fn targets_reason(
    invocation: &Invocation,
    targets: &[&Arg],
    home: Option<&Path>,
) -> Option<Reason> {
    let mut parents: BTreeMap<PathBuf, usize> = BTreeMap::new();
    for target in targets {
        let text = match target {
            Arg::Known(text) | Arg::Pattern(text) => text,
            Arg::Unknown(unknown) => {
                if !unknown.input
                    && unknown.prefix.is_empty()
                    && only_a_variable_before_root(&unknown.written)
                {
                    return Some(Reason::EmptyVariable(unknown.written.clone()));
                }
                continue;
            }
        };
        // `rm` refuses `.` and `..` itself.
        let last = text
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default();
        if matches!(last, "." | "..") && text != "/" {
            continue;
        }
        if !text.starts_with('/') && invocation.cwd.unknown.is_some() {
            continue;
        }
        for dir in &invocation.cwd.dirs {
            if let Arg::Pattern(pattern) = target
                && let Some(parent) = bare_glob_parent(dir, pattern)
                && protected(&parent, home).is_some()
            {
                return Some(Reason::ManyInside(parent));
            }
            let paths = match target {
                Arg::Pattern(pattern) => match expand(dir, pattern) {
                    Some(paths) if !paths.is_empty() => paths,
                    Some(_) | None => vec![join(dir, &unescape(pattern))],
                },
                Arg::Known(_) | Arg::Unknown(_) => vec![join(dir, text)],
            };
            for path in paths {
                let resolved = resolve(&path);
                if let Some(reason) = protected(&resolved, home) {
                    return Some(reason);
                }
                if let Some(parent) = resolved.parent() {
                    *parents.entry(parent.to_path_buf()).or_default() += 1;
                }
            }
        }
    }
    parents
        .into_iter()
        .find(|(parent, count)| *count >= MANY && protected(parent, home).is_some())
        .map(|(parent, _)| Reason::ManyInside(parent))
}

/// Why deleting `path` itself is refused.
fn protected(path: &Path, home: Option<&Path>) -> Option<Reason> {
    if path == Path::new("/") {
        return Some(Reason::Root);
    }
    if home == Some(path) {
        return Some(Reason::Home(path.to_path_buf()));
    }
    SYSTEM_FOLDERS
        .iter()
        .any(|folder| Path::new(folder) == path)
        .then(|| Reason::System(path.to_path_buf()))
}

/// The folder a pattern whose last component is only wildcards (`*`, `.*`,
/// `?*`) lists in full: `~/*` and `/usr/*` name every entry of their folder,
/// however many there are.
fn bare_glob_parent(dir: &Path, pattern: &str) -> Option<PathBuf> {
    let trimmed = pattern.trim_end_matches('/');
    let (parent, last) = match trimmed.rsplit_once('/') {
        Some(("", last)) => ("/", last),
        Some(split) => split,
        None => (".", trimmed),
    };
    let wildcard_only = !last.is_empty()
        && last
            .trim_start_matches('.')
            .chars()
            .all(|ch| matches!(ch, '*' | '?'))
        && last.contains(['*', '?']);
    if !wildcard_only || parent.contains(['*', '?', '[']) {
        return None;
    }
    Some(resolve(&join(dir, &unescape(parent))))
}

/// A word that is one variable expansion and then `/` or `/*` (quotes
/// aside): `"$DIR/"`, `${DIR}/*`. `${DIR:?}` errors on an empty value and
/// does not match.
fn only_a_variable_before_root(written: &str) -> bool {
    let word: String = written.chars().filter(|ch| *ch != '"').collect();
    let Some(rest) = word.strip_prefix('$') else {
        return false;
    };
    let (name, tail) = if let Some(braced) = rest.strip_prefix('{') {
        match braced.split_once('}') {
            Some((name, tail)) => (name, tail),
            None => return false,
        }
    } else {
        let end = rest
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .unwrap_or(rest.len());
        rest.split_at(end)
    };
    let plain_name = !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        && !name.starts_with(|ch: char| ch.is_ascii_digit());
    plain_name && matches!(tail, "/" | "/*")
}

fn message(invocation: &Invocation, reason: &Reason) -> String {
    let place = invocation.place();
    let place = if place.is_empty() {
        String::new()
    } else {
        format!(" ({place})")
    };
    format!(
        "Refusing to run this command: `{}`{place} would delete {}. Nothing was removed. Don't delete it another way: tell the user what you were trying to do. To delete your own files, name paths inside your work folder.\n\nIf this deletion is really intended, retry with bash(command, allow_root_delete=True), or start the kernel with {BYPASS_ENV}=1.",
        invocation.shown(),
        reason.phrase()
    )
}

/// `path` with every existing symlink resolved (missing tail components
/// kept as written), like `os.path.realpath`.
fn resolve(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            let mut out = real;
            for component in tail.iter().rev() {
                out.push(component);
            }
            return out;
        }
        match (
            existing.file_name().map(std::ffi::OsStr::to_os_string),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}
