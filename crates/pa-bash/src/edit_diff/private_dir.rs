//! The private git directory a repository's snapshots live in (Claude Code
//! 2.1.330's bash edit diff, `MWi`/`Ybe`).
//!
//! One directory per repository per kernel, `<base>/<name>-<16 hex>/`, mode
//! 0700, its files written create-new (0600). It borrows the repository's
//! objects through `objects/info/alternates` and keeps its own index, so a
//! snapshot hashes only what changed and never writes the repository.
//!
//! Every git call runs with `GIT_DIR` pointed here and `GIT_CONFIG_GLOBAL`
//! at the private `config.global` (system config off, the environment
//! cleared): the repository's own `.git/config` is never read, so no filter,
//! hook, `core.fsmonitor` or other program the repository configures can
//! run. `info/attributes` turns every attribute that could start a program
//! or rewrite bytes off (`-filter`, `-text`, `-eol`, `-ident`,
//! `-working-tree-encoding`, `!diff`) and wins over the work tree's
//! `.gitattributes`.
//!
//! Before every git step the directory is verified again: the files written
//! here keep their exact bytes, the directory holds only the names git and
//! this module put there, nothing is a symbolic link, and the alternates
//! chain is at most [`MAX_ALTERNATES_DEPTH`] deep with no link and no loop.
//! A changed directory fails the step, and the snapshot is given up.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The `info/attributes` line: no repository filter, encoding, end-of-line
/// conversion, keyword expansion or diff driver.
pub(crate) const ATTRIBUTES: &str = "* -filter -working-tree-encoding -text -eol -ident !diff\n";
/// The deepest alternates chain the snapshot follows (`RWi`).
pub(crate) const MAX_ALTERNATES_DEPTH: usize = 5;
/// The largest repository index copied in (`uGo`); a larger one starts the
/// private index empty.
const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;
/// The most output one git call may write (`TWi`).
pub(crate) const MAX_GIT_OUTPUT: usize = 5 * 1024 * 1024;
/// The fixed identity of the snapshot commits (`BGo`).
const IDENTITY_NAME: &str = "bash-edit-diff";
const IDENTITY_EMAIL: &str = "bash-edit-diff@localhost";
/// How long one git step may take (`z5`; Windows is slower to spawn).
#[cfg(windows)]
pub(crate) const STEP_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(not(windows))]
pub(crate) const STEP_TIMEOUT: Duration = Duration::from_millis(750);
/// How long a snapshot's listing and `write-tree` may take (`Cre`).
pub(crate) const LONG_STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a snapshot step failed. Every failure counts toward giving the
/// repository up.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Failure {
    #[error("the private snapshot directory changed: {0}")]
    Tampered(String),
    #[error("git {0} timed out")]
    Timeout(String),
    #[error("git {0} wrote more than the output cap")]
    OutputCap(String),
    #[error("git {0} failed: {1}")]
    Git(String, String),
    #[error("{0}")]
    Io(String),
}

impl Failure {
    fn io(context: &str, error: &std::io::Error) -> Self {
        Failure::Io(format!("{context}: {error}"))
    }
}

/// Where a repository keeps what the snapshot needs, found without running
/// git (running git in the repository would read its config).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repository {
    /// The work tree's top directory.
    pub root: PathBuf,
    /// The repository's git directory (a linked worktree's own).
    pub git_dir: PathBuf,
    /// The shared directory holding `objects`, `config` and `info`.
    pub common_dir: PathBuf,
}

impl Repository {
    /// The repository whose work tree holds `cwd`, if any: the nearest
    /// ancestor with a `.git` directory, or a `.git` file naming one.
    pub(crate) fn discover(cwd: &Path) -> Option<Self> {
        let mut dir = Some(cwd);
        while let Some(candidate) = dir {
            if candidate.file_name().is_some_and(|name| name == ".git") {
                return None;
            }
            let dot_git = candidate.join(".git");
            if let Some(repository) = Self::at(candidate, &dot_git) {
                return Some(repository);
            }
            dir = candidate.parent();
        }
        None
    }

    fn at(root: &Path, dot_git: &Path) -> Option<Self> {
        let meta = fs::symlink_metadata(dot_git).ok()?;
        let git_dir = if meta.is_dir() {
            dot_git.to_path_buf()
        } else if meta.is_file() {
            let text = fs::read_to_string(dot_git).ok()?;
            let named = text.strip_prefix("gitdir:")?.trim();
            root.join(named)
        } else {
            return None;
        };
        if !git_dir.join("HEAD").is_file() {
            return None;
        }
        let common_dir = match fs::read_to_string(git_dir.join("commondir")) {
            Ok(text) => git_dir.join(text.trim()),
            Err(_) => git_dir.clone(),
        };
        if !common_dir.join("objects").is_dir() {
            return None;
        }
        Some(Self {
            root: root.to_path_buf(),
            git_dir,
            common_dir,
        })
    }

    fn objects(&self) -> PathBuf {
        self.common_dir.join("objects")
    }

    /// The repository stores SHA-256 object ids (`extensions.objectFormat`).
    fn uses_sha256(&self) -> bool {
        let Ok(config) = fs::read_to_string(self.common_dir.join("config")) else {
            return false;
        };
        config.lines().any(|line| {
            let line: String = line
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase();
            line == "objectformat=sha256"
        })
    }
}

/// Which index a git call reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexChoice {
    /// The private index (`<dir>/index`).
    Private,
    /// None: `GIT_INDEX_FILE` names a file that does not exist, so a diff
    /// between trees never touches the private index.
    Absent,
}

/// One repository's private directory.
#[derive(Debug)]
pub(crate) struct PrivateDir {
    pub(crate) path: PathBuf,
    pub(crate) repository: Repository,
    /// The files this module wrote, relative to `path`, with their bytes.
    written: BTreeMap<&'static str, Vec<u8>>,
}

/// The top-level names the directory may hold: what this module writes and
/// what git creates while it works.
const ALLOWED_TOP: [&str; 8] = [
    "HEAD",
    "config",
    "config.global",
    "objects",
    "refs",
    "info",
    "index",
    "index.lock",
];

impl PrivateDir {
    /// Create the directory for `repository` under `base` (fresh: a
    /// leftover of an earlier kernel is removed first).
    pub(crate) fn create(base: &Path, repository: Repository) -> Result<Self, Failure> {
        create_private_dir_all(base)?;
        let path = base.join(dir_name(&repository.root));
        if fs::symlink_metadata(&path).is_ok() {
            fs::remove_dir_all(&path).map_err(|error| Failure::io("remove stale dir", &error))?;
        }
        create_private_dir(&path)?;
        for sub in ["objects", "objects/info", "refs", "refs/heads", "info"] {
            create_private_dir(&path.join(sub))?;
        }
        let mut config = String::from(
            "[core]\n\trepositoryformatversion = 1\n\tbare = false\n\tlogallrefupdates = false\n\
             \tuntrackedCache = true\n\tfsmonitor = false\n\tsymlinks = true\n",
        );
        if repository.uses_sha256() {
            config.push_str("[extensions]\n\tobjectformat = sha256\n");
        }
        let exclude =
            fs::read(repository.common_dir.join("info").join("exclude")).unwrap_or_default();
        let objects = repository.objects();
        let mut dir = Self {
            path,
            repository,
            written: BTreeMap::new(),
        };
        dir.write("HEAD", b"ref: refs/heads/main\n".to_vec())?;
        dir.write("config", config.into_bytes())?;
        dir.write(
            "objects/info/alternates",
            format!("{}\n", objects.display()).into_bytes(),
        )?;
        dir.write("info/exclude", exclude)?;
        dir.write("info/attributes", ATTRIBUTES.as_bytes().to_vec())?;
        // The user's own ignore file, so the snapshot ignores what `git
        // status` ignores (`config.global` holds nothing else).
        let mut global = String::new();
        if let Some(excludes) = user_excludes_file(&dir.path) {
            global.push_str("[core]\n\texcludesFile = ");
            global.push_str(&git_config_quote(&excludes));
            global.push('\n');
        }
        dir.write("config.global", global.into_bytes())?;
        dir.verify()?;
        dir.copy_index();
        Ok(dir)
    }

    fn write(&mut self, name: &'static str, bytes: Vec<u8>) -> Result<(), Failure> {
        let path = self.path.join(name);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .map_err(|error| Failure::io(name, &error))?;
        file.write_all(&bytes)
            .map_err(|error| Failure::io(name, &error))?;
        self.written.insert(name, bytes);
        Ok(())
    }

    /// Copy the repository's index in when it is small enough and every
    /// entry is a plain stage-0 entry at a safe path; otherwise the private
    /// index starts empty (the first snapshot then hashes the whole tree).
    fn copy_index(&self) {
        let source = self.repository.git_dir.join("index");
        let small = fs::symlink_metadata(&source)
            .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_INDEX_BYTES);
        let target = self.path.join("index");
        if !small || fs::copy(&source, &target).is_err() {
            let _ = fs::remove_file(&target);
            return;
        }
        let entries = self.git(
            &["ls-files", "--stage", "-z"],
            None,
            LONG_STEP_TIMEOUT,
            IndexChoice::Private,
        );
        let usable = entries.is_ok_and(|listing| {
            listing
                .split(|byte| *byte == 0)
                .filter(|entry| !entry.is_empty())
                .all(|entry| {
                    let text = String::from_utf8_lossy(entry);
                    let Some((meta, path)) = text.split_once('\t') else {
                        return false;
                    };
                    let mut fields = meta.split(' ');
                    let mode = fields.next().unwrap_or_default();
                    let stage = fields.nth(1).unwrap_or_default();
                    stage == "0"
                        && matches!(mode, "100644" | "100755" | "120000" | "160000")
                        && safe_relative_path(path)
                })
        });
        if !usable {
            let _ = fs::remove_file(&target);
        }
    }

    /// Verify the directory is as this module left it (see the module doc).
    pub(crate) fn verify(&self) -> Result<(), Failure> {
        let tampered = |what: String| Err(Failure::Tampered(what));
        let meta = fs::symlink_metadata(&self.path)
            .map_err(|error| Failure::Tampered(format!("directory: {error}")))?;
        if !meta.is_dir() {
            return tampered("the directory is not a directory".to_string());
        }
        let entries =
            fs::read_dir(&self.path).map_err(|error| Failure::Tampered(error.to_string()))?;
        for entry in entries {
            let entry = entry.map_err(|error| Failure::Tampered(error.to_string()))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !ALLOWED_TOP.contains(&name.as_ref()) {
                return tampered(format!("unexpected entry {name:?}"));
            }
        }
        for sub in ["objects", "objects/info", "refs", "info"] {
            let meta = fs::symlink_metadata(self.path.join(sub))
                .map_err(|error| Failure::Tampered(format!("{sub}: {error}")))?;
            if !meta.is_dir() {
                return tampered(format!("{sub} is not a directory"));
            }
        }
        for (name, bytes) in &self.written {
            let path = self.path.join(name);
            let meta = fs::symlink_metadata(&path)
                .map_err(|error| Failure::Tampered(format!("{name}: {error}")))?;
            if !meta.is_file() {
                return tampered(format!("{name} is not a file"));
            }
            let actual = fs::read(&path).map_err(|error| Failure::Tampered(error.to_string()))?;
            if &actual != bytes {
                return tampered(format!("{name} changed"));
            }
        }
        for name in ["index", "index.lock"] {
            if let Ok(meta) = fs::symlink_metadata(self.path.join(name))
                && !meta.is_file()
            {
                return tampered(format!("{name} is not a file"));
            }
        }
        verify_alternates(&self.repository.objects())
    }

    /// Run `git args` against this directory, verified first: the
    /// environment cleared but for `PATH`, `HOME` and `XDG_CONFIG_HOME`,
    /// config only from the private files, optional locks on, no prompt,
    /// literal pathspecs. Answers stdout, capped at [`MAX_GIT_OUTPUT`].
    pub(crate) fn git(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        timeout: Duration,
        index: IndexChoice,
    ) -> Result<Vec<u8>, Failure> {
        self.verify()?;
        let step = args.first().copied().unwrap_or_default().to_string();
        let mut command = Command::new("git");
        command.env_clear();
        for name in ["PATH", "HOME", "XDG_CONFIG_HOME", "SystemRoot"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let index_file = match index {
            IndexChoice::Private => self.path.join("index"),
            IndexChoice::Absent => self.path.join("index.none"),
        };
        command
            .env("GIT_DIR", &self.path)
            .env("GIT_WORK_TREE", &self.repository.root)
            .env("GIT_INDEX_FILE", index_file)
            .env("GIT_CONFIG_GLOBAL", self.path.join("config.global"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_OPTIONAL_LOCKS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_AUTHOR_NAME", IDENTITY_NAME)
            .env("GIT_AUTHOR_EMAIL", IDENTITY_EMAIL)
            .env("GIT_AUTHOR_DATE", "1000000000 +0000")
            .env("GIT_COMMITTER_NAME", IDENTITY_NAME)
            .env("GIT_COMMITTER_EMAIL", IDENTITY_EMAIL)
            .env("GIT_COMMITTER_DATE", "1000000000 +0000")
            .env("LC_ALL", "C")
            .current_dir(&self.path)
            .arg("--literal-pathspecs")
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args);
        run_bounded(command, &step, stdin, timeout)
    }
}

/// Spawn `command`, feed it `stdin`, and collect its stdout within
/// `timeout` and [`MAX_GIT_OUTPUT`]; past either it is killed.
fn run_bounded(
    mut command: Command,
    step: &str,
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<Vec<u8>, Failure> {
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| Failure::io("spawn git", &error))?;
    let writer = child
        .stdin
        .take()
        .zip(stdin.map(<[u8]>::to_vec))
        .map(|(mut pipe, bytes)| {
            std::thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
            })
        });
    let reader = child.stdout.take().map(|pipe| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = pipe
                .take(u64::try_from(MAX_GIT_OUTPUT).unwrap_or(u64::MAX) + 1)
                .read_to_end(&mut out);
            out
        })
    });
    let errors = child.stderr.take().map(|pipe| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = pipe.take(4096).read_to_end(&mut out);
            out
        })
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => break None,
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure::io("wait for git", &error));
            }
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Failure::Timeout(step.to_string()));
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let out = reader
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    let err = errors
        .and_then(|errors| errors.join().ok())
        .unwrap_or_default();
    if out.len() > MAX_GIT_OUTPUT {
        return Err(Failure::OutputCap(step.to_string()));
    }
    if !status.success() {
        return Err(Failure::Git(
            step.to_string(),
            String::from_utf8_lossy(&err).trim().to_string(),
        ));
    }
    Ok(out)
}

/// The user's `core.excludesFile`, read from the user's global config only
/// (the private directory as `GIT_DIR`, so no repository config is read).
fn user_excludes_file(private: &Path) -> Option<String> {
    let mut command = Command::new("git");
    command.env_clear();
    for name in [
        "PATH",
        "HOME",
        "XDG_CONFIG_HOME",
        "GIT_CONFIG_GLOBAL",
        "SystemRoot",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("GIT_DIR", private)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(private)
        .args(["config", "--global", "--path", "--get", "core.excludesFile"]);
    let out = run_bounded(command, "config", None, STEP_TIMEOUT).ok()?;
    let text = String::from_utf8(out).ok()?;
    let text = text.trim_end_matches('\n');
    (!text.is_empty() && !text.contains(['\n', '\0'])).then(|| text.to_string())
}

/// `value` as a quoted git config value.
fn git_config_quote(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Each alternate object directory in the chain from `objects` is a real
/// directory (no symbolic link), the chain is at most
/// [`MAX_ALTERNATES_DEPTH`] deep, and it does not loop.
fn verify_alternates(objects: &Path) -> Result<(), Failure> {
    let mut seen = std::collections::HashSet::new();
    let mut frontier = vec![(objects.to_path_buf(), 1usize)];
    while let Some((dir, depth)) = frontier.pop() {
        if depth > MAX_ALTERNATES_DEPTH {
            return Err(Failure::Tampered("the alternates chain is too deep".into()));
        }
        let meta = fs::symlink_metadata(&dir)
            .map_err(|error| Failure::Tampered(format!("alternate {}: {error}", dir.display())))?;
        if !meta.is_dir() {
            return Err(Failure::Tampered(format!(
                "alternate {} is not a directory",
                dir.display()
            )));
        }
        if !seen.insert(dir.clone()) {
            return Err(Failure::Tampered("the alternates chain loops".into()));
        }
        let file = dir.join("info").join("alternates");
        let Ok(meta) = fs::symlink_metadata(&file) else {
            continue;
        };
        if !meta.is_file() {
            return Err(Failure::Tampered(format!(
                "{} is not a file",
                file.display()
            )));
        }
        let text = fs::read_to_string(&file).map_err(|error| Failure::io("alternates", &error))?;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            frontier.push((dir.join(line), depth + 1));
        }
    }
    Ok(())
}

/// A path git reported that the snapshot may act on (`l$`): relative, no
/// control character, no empty, `.` or `..` segment, and no `.git` segment
/// (nor a Windows short name `git~N` for one).
pub(crate) fn safe_relative_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.chars().any(char::is_control) {
        return false;
    }
    path.split(['/', '\\']).all(|segment| {
        let lower = segment.to_ascii_lowercase();
        let short_git = lower
            .strip_prefix("git~")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && lower.trim_end_matches(['.', ' ']) != ".git"
            && !short_git
            && !(cfg!(windows) && segment.contains(':'))
    })
}

/// `<name>-<16 hex>`: the work tree's last component (sanitized) and a
/// stable hash of its path.
fn dir_name(root: &Path) -> String {
    let name: String = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(32)
        .collect();
    // FNV-1a: stable across builds and runs, unlike `DefaultHasher`.
    let hash = root
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    let name = if name.is_empty() { "repo" } else { &name };
    format!("{name}-{hash:016x}")
}

fn create_private_dir(path: &Path) -> Result<(), Failure> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|error| Failure::io("create private dir", &error))
}

fn create_private_dir_all(path: &Path) -> Result<(), Failure> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|error| Failure::io("create snapshot root", &error))?;
    let meta = fs::symlink_metadata(path).map_err(|error| Failure::io("snapshot root", &error))?;
    if !meta.is_dir() {
        return Err(Failure::Tampered(
            "the snapshot root is not a directory".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::safe_relative_path;

    #[test]
    fn unsafe_paths_are_refused() {
        for path in [
            "",
            "/etc/passwd",
            "a/../b",
            "./a",
            "a//b",
            ".git/config",
            "sub/.GIT/x",
            "git~1/x",
            "a\nb",
            ".git./x",
        ] {
            assert!(!safe_relative_path(path), "{path:?}");
        }
        for path in ["a", "src/main.rs", ".gitignore", "dir/.github/x", "git~x"] {
            assert!(safe_relative_path(path), "{path:?}");
        }
    }
}
