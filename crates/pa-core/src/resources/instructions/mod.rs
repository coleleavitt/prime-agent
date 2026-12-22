//! Instruction files: the AGENTS.md / CLAUDE.md family a session loads into
//! its prompt, with Claude Code's loading rules.
//!
//! Discovery, in load order (later files take precedence when they
//! disagree, so the nearest directory is last):
//!
//! 1. User scope: `<agent dir>/AGENTS.md` (first of `AGENTS.md`, `AGENTS.MD`,
//!    `CLAUDE.md`, `CLAUDE.MD`), then `<agent dir>/rules/**/*.md`; with
//!    `claudeCodeUserInstructions` on, also `~/.claude/CLAUDE.md` and
//!    `~/.claude/rules/**/*.md`.
//! 2. Every directory from the filesystem root down to the working
//!    directory: `AGENTS.md` (or `AGENTS.MD`), `CLAUDE.md` (or `CLAUDE.MD`),
//!    `.prime/agent/AGENTS.md`, `.claude/CLAUDE.md`, the rules under
//!    `.prime/agent/rules/` and `.claude/rules/`, then the private
//!    `AGENTS.local.md` and `CLAUDE.local.md`. The home directory's own
//!    `.claude/` is user scope, never read as a project directory.
//!
//! Each file's `@path` imports load right after it ([`imports`]), up to
//! [`imports::MAX_IMPORT_DEPTH`] hops, each file at most once (a cycle or a
//! file named twice loads once). Project and local files import only from
//! inside the directory they configure, so a checked-out repository cannot
//! pull `~/.ssh` into the prompt; user-scope files import from anywhere.
//! A file whose text repeats one already loaded (a copied CLAUDE.md beside
//! its AGENTS.md) is skipped.
//!
//! Rules with `paths:` frontmatter, and the instruction files of
//! directories below the working directory, load later, when the agent
//! first touches a file they cover ([`NestedInstructions`]).

pub mod imports;
pub mod rules;
pub mod size;

use std::borrow::Cow;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use self::rules::RuleMatcher;

/// The most bytes read from one instruction file; the rest is cut with a note.
pub const MAX_INSTRUCTION_FILE_BYTES: usize = 256 * 1024;

/// How the cut note at the end of a capped file begins ([`size`] reports it).
pub const TRUNCATION_NOTE_PREFIX: &str = "[truncated: the file is";

/// The most chars of one instruction file injected mid-session; the model
/// is pointed at the file for the rest.
pub const MAX_RENDERED_FILE_CHARS: usize = 12_000;

/// The most instruction-file chars one mid-session row carries in total.
pub const MAX_RENDERED_TOTAL_CHARS: usize = 24_000;

/// Shares [`MAX_RENDERED_TOTAL_CHARS`] across the files of one rendered row,
/// capping each at [`MAX_RENDERED_FILE_CHARS`].
#[derive(Debug)]
pub struct RenderBudget {
    remaining: usize,
}

impl Default for RenderBudget {
    fn default() -> Self {
        Self {
            remaining: MAX_RENDERED_TOTAL_CHARS,
        }
    }
}

impl RenderBudget {
    /// `content` as it fits the budget: unchanged when it fits, else cut on a
    /// char boundary with a note naming `path`, or only that note once the
    /// budget is spent.
    pub fn take<'a>(&mut self, content: &'a str, path: &str) -> Cow<'a, str> {
        let limit = MAX_RENDERED_FILE_CHARS.min(self.remaining);
        if limit == 0 && !content.is_empty() {
            return Cow::Owned(format!(
                "[not shown: this update's instruction budget is spent; read {path}]"
            ));
        }
        match content.char_indices().nth(limit) {
            None => {
                self.remaining -= content.chars().count();
                Cow::Borrowed(content)
            }
            Some((cut, _)) => {
                self.remaining -= limit;
                Cow::Owned(format!(
                    "{}\n\n[truncated at {limit} chars; read {path} for the full file]",
                    &content[..cut]
                ))
            }
        }
    }
}

const AGENTS_FAMILY: [&str; 2] = ["AGENTS.md", "AGENTS.MD"];
const CLAUDE_FAMILY: [&str; 2] = ["CLAUDE.md", "CLAUDE.MD"];
const GLOBAL_FAMILY: [&str; 4] = ["AGENTS.md", "AGENTS.MD", "CLAUDE.md", "CLAUDE.MD"];
const LOCAL_FILES: [&str; 2] = ["AGENTS.local.md", "CLAUDE.local.md"];
const CLAUDE_DIR: &str = ".claude";
const RULES_DIR: &str = "rules";

/// Whose instructions a file holds (Claude Code's memory types).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionKind {
    /// The user's own, for every project (the agent dir, `~/.claude`).
    User,
    /// Checked into a project directory.
    Project,
    /// The user's private notes for one project (`*.local.md`).
    Local,
}

impl InstructionKind {
    /// Claude Code's description of the kind, shown beside each file.
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            InstructionKind::User => "user's private global instructions for all projects",
            InstructionKind::Project => "project instructions, checked into the codebase",
            InstructionKind::Local => "user's private project instructions, not checked in",
        }
    }

    /// The wire spelling (`user` | `project` | `local`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            InstructionKind::User => "user",
            InstructionKind::Project => "project",
            InstructionKind::Local => "local",
        }
    }
}

/// One loaded instruction file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub kind: InstructionKind,
    /// The file's text (frontmatter stripped for rules); its imports are
    /// separate entries right after it.
    pub content: String,
    /// The file whose `@path` imported this one.
    pub parent: Option<PathBuf>,
    /// A conditional rule's `paths:` globs (empty: always loaded).
    pub globs: Vec<String>,
}

/// Where to look.
#[derive(Debug, Clone, Default)]
pub struct InstructionOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    /// The user's home (`~/` imports, the `~/.claude` user scope).
    pub home_dir: Option<PathBuf>,
    /// Read `~/.claude/CLAUDE.md` and `~/.claude/rules/` as user scope
    /// (the `claudeCodeUserInstructions` setting; off by default, so a
    /// Claude Code install does not silently change this agent's prompt).
    pub claude_user_files: bool,
    /// Additional working directories whose own instruction files load at
    /// session start after the working directory's chain (Claude Code's
    /// `CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD` opt-in; the caller
    /// passes none without it).
    pub additional_dirs: Vec<PathBuf>,
}

/// A conditional rule waiting for a matching path.
#[derive(Debug, Clone)]
struct DeferredRule {
    path: PathBuf,
    kind: InstructionKind,
    base: PathBuf,
    globs: Vec<String>,
    matcher: RuleMatcher,
}

/// The loader's memory: what loaded, what waits.
#[derive(Debug, Default)]
struct LoadState {
    /// Canonical paths of every file loaded (or deliberately skipped).
    processed: HashSet<PathBuf>,
    /// Hashes of loaded contents (a copied file loads once).
    contents: HashSet<u64>,
    /// Directories whose instruction files were looked at.
    visited_dirs: HashSet<PathBuf>,
    deferred: Vec<DeferredRule>,
    /// Files delivered after session start, in delivery order.
    delivered: Vec<PathBuf>,
    /// Content hashes of delivered files, by canonical path (a file the
    /// conversation lost must load again despite the duplicate check).
    delivered_hashes: std::collections::HashMap<PathBuf, u64>,
    /// Conditional rules that were delivered (they wait again once lost).
    delivered_rules: Vec<DeferredRule>,
}

impl LoadState {
    /// Move the waiting rules that have loaded to `delivered_rules`.
    fn settle_deferred(&mut self) {
        let (delivered, waiting): (Vec<DeferredRule>, Vec<DeferredRule>) =
            std::mem::take(&mut self.deferred)
                .into_iter()
                .partition(|rule| self.processed.contains(&canonical(&rule.path)));
        self.deferred = waiting;
        self.delivered_rules.extend(delivered);
    }
}

/// How a file came to load: its kind, the directory its imports must stay
/// in (`None`: anywhere), and whether it is a rule (frontmatter parsed).
#[derive(Debug, Clone, Copy)]
struct Origin<'a> {
    kind: InstructionKind,
    import_base: Option<&'a Path>,
    rule: bool,
}

impl<'a> Origin<'a> {
    fn plain(kind: InstructionKind, import_base: Option<&'a Path>) -> Self {
        Self {
            kind,
            import_base,
            rule: false,
        }
    }
}

#[derive(Debug)]
struct Loader {
    options: InstructionOptions,
    state: LoadState,
}

impl Loader {
    fn new(options: InstructionOptions) -> Self {
        Self {
            options,
            state: LoadState::default(),
        }
    }

    fn home(&self) -> Option<&Path> {
        self.options.home_dir.as_deref()
    }

    fn is_home(&self, dir: &Path) -> bool {
        self.home()
            .is_some_and(|home| canonical(home) == canonical(dir))
    }

    /// The session-start set.
    fn load_initial(&mut self) -> Vec<InstructionFile> {
        let mut out = Vec::new();
        let agent_dir = self.options.agent_dir.clone();
        if let Some(path) = first_existing(&agent_dir, &GLOBAL_FAMILY) {
            self.load_file(
                &path,
                Origin::plain(InstructionKind::User, None),
                0,
                None,
                &mut out,
            );
        }
        self.load_rules_dir(
            &agent_dir.join(RULES_DIR),
            InstructionKind::User,
            &agent_dir,
            &mut out,
        );
        if self.options.claude_user_files
            && let Some(home) = self.options.home_dir.clone()
        {
            let claude = home.join(CLAUDE_DIR);
            self.load_file(
                &claude.join("CLAUDE.md"),
                Origin::plain(InstructionKind::User, None),
                0,
                None,
                &mut out,
            );
            self.load_rules_dir(
                &claude.join(RULES_DIR),
                InstructionKind::User,
                &home,
                &mut out,
            );
        }
        let cwd = self.options.cwd.clone();
        let mut ancestors: Vec<PathBuf> = cwd.ancestors().map(Path::to_path_buf).collect();
        ancestors.reverse();
        for dir in ancestors {
            self.load_dir(&dir, &mut out);
        }
        for dir in self.options.additional_dirs.clone() {
            self.load_dir(&dir, &mut out);
        }
        out
    }

    /// One directory's instruction files, in the documented order.
    fn load_dir(&mut self, dir: &Path, out: &mut Vec<InstructionFile>) {
        if !self.state.visited_dirs.insert(canonical(dir)) {
            return;
        }
        let base = Some(dir);
        for family in [&AGENTS_FAMILY[..], &CLAUDE_FAMILY[..]] {
            if let Some(path) = first_existing(dir, family) {
                self.load_file(
                    &path,
                    Origin::plain(InstructionKind::Project, base),
                    0,
                    None,
                    out,
                );
            }
        }
        let prime_dir = dir.join(crate::settings::CONFIG_DIR_NAME);
        self.load_file(
            &prime_dir.join("AGENTS.md"),
            Origin::plain(InstructionKind::Project, base),
            0,
            None,
            out,
        );
        let claude_dir = dir.join(CLAUDE_DIR);
        // The home directory's `.claude/` is Claude Code's user scope: read
        // only when the user opted in, and then as user files (above).
        let project_claude = !self.is_home(dir);
        if project_claude {
            self.load_file(
                &claude_dir.join("CLAUDE.md"),
                Origin::plain(InstructionKind::Project, base),
                0,
                None,
                out,
            );
        }
        self.load_rules_dir(
            &prime_dir.join(RULES_DIR),
            InstructionKind::Project,
            dir,
            out,
        );
        if project_claude {
            self.load_rules_dir(
                &claude_dir.join(RULES_DIR),
                InstructionKind::Project,
                dir,
                out,
            );
        }
        for name in LOCAL_FILES {
            self.load_file(
                &dir.join(name),
                Origin::plain(InstructionKind::Local, base),
                0,
                None,
                out,
            );
        }
    }

    /// A rules directory: unconditional rules load now, conditional ones wait.
    fn load_rules_dir(
        &mut self,
        rules_dir: &Path,
        kind: InstructionKind,
        base: &Path,
        out: &mut Vec<InstructionFile>,
    ) {
        let import_base = (kind != InstructionKind::User).then_some(base);
        for path in rules::rule_files(rules_dir) {
            let Some(text) = read_instruction_text(&path) else {
                continue;
            };
            let (frontmatter, _) = crate::skills::frontmatter::parse_frontmatter(&text);
            let globs = rules::frontmatter_globs(&frontmatter);
            if globs.is_empty() {
                let origin = Origin {
                    kind,
                    import_base,
                    rule: true,
                };
                self.load_file(&path, origin, 0, None, out);
                continue;
            }
            if self.state.processed.contains(&canonical(&path)) {
                continue;
            }
            if let Some(matcher) = RuleMatcher::new(base, &globs) {
                self.state.deferred.push(DeferredRule {
                    path,
                    kind,
                    base: base.to_path_buf(),
                    globs,
                    matcher,
                });
            }
        }
    }

    /// Load one file (when it exists and is new) and its imports.
    fn load_file(
        &mut self,
        path: &Path,
        origin: Origin<'_>,
        depth: usize,
        parent: Option<&Path>,
        out: &mut Vec<InstructionFile>,
    ) {
        let Origin {
            kind,
            import_base,
            rule: is_rule,
        } = origin;
        if !path.is_file() {
            return;
        }
        let key = canonical(path);
        if !self.state.processed.insert(key) {
            return;
        }
        let Some(text) = read_instruction_text(path) else {
            return;
        };
        let (globs, content) = if is_rule {
            let (frontmatter, body) = crate::skills::frontmatter::parse_frontmatter(&text);
            (rules::frontmatter_globs(&frontmatter), body)
        } else {
            (Vec::new(), text)
        };
        let content = content.trim_end().to_string();
        if content.trim().is_empty() || !self.state.contents.insert(content_hash(&content)) {
            return;
        }
        let targets = imports::import_targets(&content);
        out.push(InstructionFile {
            path: path.to_path_buf(),
            kind,
            content,
            parent: parent.map(Path::to_path_buf),
            globs: globs.clone(),
        });
        if depth >= imports::MAX_IMPORT_DEPTH {
            return;
        }
        for target in targets {
            let Some(resolved) = imports::resolve_import(&target, path, self.home()) else {
                continue;
            };
            let resolved = lexical(&resolved);
            if let Some(base) = import_base
                && !canonical(&resolved).starts_with(canonical(base))
            {
                tracing::debug!(
                    target: "pa_core::instructions",
                    import = %resolved.display(),
                    from = %path.display(),
                    "an import outside the project directory is not loaded"
                );
                continue;
            }
            let before = out.len();
            let imported = Origin {
                rule: false,
                ..origin
            };
            self.load_file(&resolved, imported, depth + 1, Some(path), out);
            // An imported file of a conditional rule is conditional with it.
            for file in &mut out[before..] {
                if file.globs.is_empty() {
                    file.globs.clone_from(&globs);
                }
            }
        }
    }

    /// The files a touched path brings in: the instruction files of the
    /// directories between the working directory and the path, then the
    /// waiting rules the path matches.
    fn touch(&mut self, path: &Path) -> Vec<InstructionFile> {
        let mut out = Vec::new();
        let path = canonical(&absolute(&self.options.cwd, path));
        let cwd = canonical(&self.options.cwd);
        if path != cwd && path.starts_with(&cwd) {
            let dir_path: &Path = if path.is_dir() {
                &path
            } else {
                path.parent().unwrap_or(&cwd)
            };
            let depth = dir_path
                .strip_prefix(&cwd)
                .map_or(0, |rest| rest.components().count());
            let mut dirs: Vec<PathBuf> = dir_path
                .ancestors()
                .take(depth)
                .map(Path::to_path_buf)
                .collect();
            dirs.reverse();
            for dir in dirs {
                self.load_dir(&dir, &mut out);
            }
        }
        let matching: Vec<DeferredRule> = self
            .state
            .deferred
            .iter()
            .filter(|rule| rule.matcher.matches(&path))
            .cloned()
            .collect();
        for rule in matching {
            let origin = Origin {
                kind: rule.kind,
                import_base: (rule.kind != InstructionKind::User).then_some(rule.base.as_path()),
                rule: true,
            };
            self.load_file(&rule.path, origin, 0, None, &mut out);
        }
        self.state.settle_deferred();
        out
    }
}

/// Load the session-start instruction files.
#[must_use]
pub fn load_instructions(
    options: InstructionOptions,
) -> (Vec<InstructionFile>, NestedInstructions) {
    let mut loader = Loader::new(options);
    let files = loader.load_initial();
    (
        files,
        NestedInstructions {
            loader: Mutex::new(loader),
        },
    )
}

/// The instruction files a session has not loaded yet: those of directories
/// below the working directory and the conditional rules, delivered the
/// first time the agent touches a file they cover (Claude Code's nested
/// memory). One per session; the loader remembers what it delivered.
#[derive(Debug)]
pub struct NestedInstructions {
    loader: Mutex<Loader>,
}

impl NestedInstructions {
    /// The files `paths` bring in, each delivered once per session.
    pub fn touch<P: AsRef<Path>>(&self, paths: &[P]) -> Vec<InstructionFile> {
        let mut loader = self
            .loader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        for path in paths {
            out.extend(loader.touch(path.as_ref()));
        }
        for file in &out {
            loader.state.delivered.push(file.path.clone());
            loader
                .state
                .delivered_hashes
                .insert(canonical(&file.path), content_hash(&file.content));
        }
        out
    }

    /// Forget the delivered files the conversation no longer carries (a
    /// compaction summarized their rows away), so the next touch delivers
    /// them again, as Claude Code does after a compaction. `live` are the
    /// files the conversation's nested rows still name.
    pub fn forget_missing<P: AsRef<Path>>(&self, live: &[P]) {
        let mut loader = self
            .loader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let live: HashSet<PathBuf> = live.iter().map(|path| canonical(path.as_ref())).collect();
        let state = &mut loader.state;
        let lost: Vec<PathBuf> = state
            .delivered
            .iter()
            .map(|path| canonical(path))
            .filter(|key| !live.contains(key))
            .collect();
        if lost.is_empty() {
            return;
        }
        for key in &lost {
            state.processed.remove(key);
            if let Some(hash) = state.delivered_hashes.remove(key) {
                state.contents.remove(&hash);
            }
            if let Some(dir) = key.parent() {
                state.visited_dirs.remove(dir);
            }
        }
        let (waiting, kept): (Vec<DeferredRule>, Vec<DeferredRule>) =
            std::mem::take(&mut state.delivered_rules)
                .into_iter()
                .partition(|rule| lost.contains(&canonical(&rule.path)));
        state.delivered_rules = kept;
        state.deferred.extend(waiting);
        state
            .delivered
            .retain(|path| live.contains(&canonical(path)));
    }

    /// The files delivered after session start (a resumed session's
    /// earlier deliveries first), in order (for `/memory`).
    #[must_use]
    pub fn delivered(&self) -> Vec<PathBuf> {
        self.loader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .state
            .delivered
            .clone()
    }

    /// Record files an earlier run of this session already delivered (a
    /// resumed session's nested rows), so they are not delivered again.
    pub fn mark_delivered<P: AsRef<Path>>(&self, paths: &[P]) {
        let mut loader = self
            .loader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for path in paths {
            let key = canonical(path.as_ref());
            loader.state.processed.insert(key.clone());
            loader.state.settle_deferred();
            let path = path.as_ref().to_path_buf();
            if !loader.state.delivered.contains(&path) {
                loader.state.delivered.push(path);
            }
        }
    }

    /// Conditional rules still waiting (for `/memory`).
    #[must_use]
    pub fn pending_rules(&self) -> Vec<(PathBuf, Vec<String>)> {
        let loader = self
            .loader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loader
            .state
            .deferred
            .iter()
            .map(|rule| (rule.path.clone(), rule.globs.clone()))
            .collect()
    }
}

/// The text the model reads for files delivered mid-session (Claude Code's
/// nested-memory attachment wording).
#[must_use]
pub fn render_delivered(files: &[InstructionFile]) -> String {
    let mut budget = RenderBudget::default();
    files
        .iter()
        .map(|file| {
            let path = file.path.display().to_string();
            let content = budget.take(&file.content, &path);
            format!(
                "Contents of {path} ({}):\n\n{content}",
                file.kind.description(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn first_existing(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

/// A text file's contents, capped; `None` for unreadable or binary files.
fn read_instruction_text(path: &Path) -> Option<String> {
    use std::fmt::Write as _;
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_INSTRUCTION_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let truncated = bytes.len() > MAX_INSTRUCTION_FILE_BYTES;
    bytes.truncate(MAX_INSTRUCTION_FILE_BYTES);
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return None;
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        let _ = write!(
            text,
            "\n\n{TRUNCATION_NOTE_PREFIX} larger than {MAX_INSTRUCTION_FILE_BYTES} bytes]"
        );
    }
    Some(text)
}

fn content_hash(content: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    content.trim().hash(&mut hasher);
    hasher.finish()
}

fn absolute(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// The canonical path when it resolves, else the lexically normalized one
/// (a deleted or not-yet-created file still compares).
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| lexical(path))
}

/// `path` with `.` and `..` components folded away (no filesystem access).
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_under_budget_is_untouched() {
        let mut budget = RenderBudget::default();
        assert!(matches!(
            budget.take("short", "A.md"),
            Cow::Borrowed("short")
        ));
    }

    #[test]
    fn oversized_file_is_cut_with_a_pointer() {
        let mut budget = RenderBudget::default();
        let big = "é".repeat(MAX_RENDERED_FILE_CHARS + 50);
        let out = budget.take(&big, "A.md");
        assert!(out.starts_with(&"é".repeat(MAX_RENDERED_FILE_CHARS)));
        assert!(out.ends_with("read A.md for the full file]"));
    }

    #[test]
    fn total_budget_is_shared_across_files() {
        let mut budget = RenderBudget::default();
        let file = "x".repeat(MAX_RENDERED_FILE_CHARS);
        assert_eq!(budget.take(&file, "A.md").len(), MAX_RENDERED_FILE_CHARS);
        assert_eq!(budget.take(&file, "B.md").len(), MAX_RENDERED_FILE_CHARS);
        let third = budget.take(&file, "C.md");
        assert!(third.starts_with("[not shown:") && third.ends_with("read C.md]"));
    }
}
