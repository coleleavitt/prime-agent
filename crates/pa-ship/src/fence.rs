//! The fence over a watch's unattended turns (Claude Code 2.1.330's
//! `PreToolUse` callback for `/steward`): while a watch is on and the turn
//! was not typed by the user, the kernel's `bash()` runs only plain shell
//! lines, `gh` and `git` only in the listed forms generated for the
//! binding (never a merge of the pull request, never another push than
//! the head branch's own), no other code host's CLI, nothing naming a
//! credential store; `file.edit` never touches the never-edit files; and
//! the tools a pass does not need (web, MCP, other agents, computer use,
//! skills) are refused. A listed `git merge` also passes a pre-merge check
//! over what it would bring in.
//!
//! Python run directly in the kernel is not covered: it reaches `gh`, `git`
//! and the network without `bash()`. The terms say so to the user and the
//! rules forbid it to the model.

use std::path::{Component, Path};

use pa_bash::forge::{LineCommand, forge_call, shell_line};
use pa_bash::{GuardContext, Script};

use crate::watch::Binding;

/// What the fence says about one `bash()` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandVerdict {
    Allow,
    Block(String),
    /// A listed merge: allowed once the pre-merge check over `target`
    /// passes.
    Merge {
        kind: MergeKind,
        target: String,
    },
}

/// Which listed merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeKind {
    /// The base branch into the head (`BASEREMOTE/BASE`).
    Base,
    /// The pull request's own head from its remote (`REMOTE/HEAD`).
    OwnBranch,
}

impl MergeKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            MergeKind::Base => "base",
            MergeKind::OwnBranch => "own_branch",
        }
    }
}

/// The programs a `gh`/`git` line may combine with.
const COMBINABLE: [&str; 15] = [
    "cat", "grep", "head", "tail", "wc", "ls", "find", "echo", "date", "sleep", "test", "[", "jq",
    "sort", "uniq",
];

/// Words that name a credential store or hand out a token.
const CREDENTIAL_WORDS: [&str; 10] = [
    ".git-credentials",
    "hosts.yml",
    ".netrc",
    "credential",
    "gh_token",
    "github_token",
    "gh_enterprise_token",
    ".ssh/",
    "id_rsa",
    "id_ed25519",
];

/// The unattended refusal's tail: what lifts it.
const LIFT: &str =
    "A line the user types lifts these limits for that turn; ask them if this is needed.";

fn not_listed(shown: &str) -> String {
    format!(
        "`{shown}` isn't one of this watch's listed commands, so it is refused while nobody is watching. {LIFT}"
    )
}

/// The path components never edited unattended (Claude Code's `Qa`).
#[must_use]
pub fn never_edit(relative: &Path) -> bool {
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_lowercase()),
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => None,
        })
        .collect();
    let Some(name) = parts.last() else {
        return false;
    };
    let dirs = &parts[..parts.len() - 1];
    let dir_hit = dirs.iter().any(|dir| {
        matches!(
            dir.as_str(),
            ".github" | ".claude" | ".git" | ".githooks" | ".husky" | ".prime" | ".ssh"
        )
    });
    let name_hit = matches!(
        name.as_str(),
        "codeowners"
            | "claude.md"
            | "claude.local.md"
            | "agents.md"
            | ".mcp.json"
            | ".lsp.json"
            | ".gitmodules"
            | ".gitattributes"
            | ".pre-commit-config.yaml"
            | ".npmrc"
            | ".pypirc"
            | ".netrc"
            | ".git-credentials"
            | ".github"
            | ".claude"
            | ".prime"
    ) || name.starts_with(".env")
        || Path::new(name.as_str())
            .extension()
            .is_some_and(|ext| ext == "pem" || ext == "key");
    dir_hit || name_hit
}

/// The value after `flag` in `args`, when present.
fn flag_value<'a>(args: &'a [String], flags: &[&str]) -> Option<&'a str> {
    args.windows(2)
        .find(|pair| flags.contains(&pair[0].as_str()))
        .map(|pair| pair[1].as_str())
}

/// Whether `rest` (the words after a gh subcommand's fixed head) holds
/// only `allowed` flags (`value` ones take the next word) and a `-R/--repo`
/// naming the bound repository.
fn only_flags(binding: &Binding, rest: &[String], flags: &[&str], valued: &[&str]) -> bool {
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        let word = word.as_str();
        if word == "-R" || word == "--repo" {
            if words.next().map(String::as_str) != Some(binding.repo.as_str()) {
                return false;
            }
        } else if valued.contains(&word) {
            if words.next().is_none() {
                return false;
            }
        } else if !flags.contains(&word) {
            return false;
        }
    }
    true
}

/// Whether a `gh api` call is one of the listed reads or writes: a read of
/// this pull request's comments, reviews, commits or checks; a reply to one
/// of its review comments; a GraphQL query, or the thread-resolving
/// mutation. Nothing that names a merge.
fn listed_gh_api(binding: &Binding, args: &[String]) -> bool {
    if args
        .iter()
        .any(|arg| arg.to_ascii_lowercase().contains("merge"))
    {
        return false;
    }
    let method = flag_value(args, &["-X", "--method"]).map_or("GET", |method| method);
    let endpoint = args
        .iter()
        .enumerate()
        .find(|(index, arg)| {
            !arg.starts_with('-') && (*index == 0 || !args[index - 1].starts_with('-'))
        })
        .map(|(_, arg)| arg.trim_start_matches('/'));
    let Some(endpoint) = endpoint else {
        return false;
    };
    if endpoint == "graphql" {
        let query = flag_value(args, &["-f", "-F", "--raw-field", "--field"]).unwrap_or_default();
        let query = query.strip_prefix("query=").unwrap_or(query);
        let lowered = query.to_ascii_lowercase();
        return !lowered.contains("mutation")
            || (lowered.contains("resolvereviewthread")
                && !lowered.contains("delete")
                && !lowered.contains("update"));
    }
    let prefix = format!("repos/{}/", binding.repo);
    let Some(path) = endpoint.strip_prefix(&prefix) else {
        return false;
    };
    let pr = binding.pr;
    let own = [
        format!("pulls/{pr}"),
        format!("issues/{pr}/comments"),
        "commits/".to_string(),
        "check-runs/".to_string(),
        "actions/runs/".to_string(),
        "actions/jobs/".to_string(),
    ];
    let reads = own.iter().any(|start| path.starts_with(start.as_str()));
    match method.to_ascii_uppercase().as_str() {
        "GET" => {
            reads
                && !args
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "-f" | "-F" | "--field" | "--raw-field"))
        }
        "POST" => {
            path.starts_with(&format!("pulls/{pr}/comments/")) && path.ends_with("/replies")
                || path == format!("issues/{pr}/comments")
        }
        _ => false,
    }
}

/// Whether one `gh` invocation is listed for `binding`.
fn listed_gh(binding: &Binding, args: &[String]) -> bool {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let pr = binding.pr.to_string();
    match words.as_slice() {
        ["auth", "status", ..] => only_flags(binding, &args[2..], &[], &["--hostname", "-h"]),
        ["pr", "view" | "checks", number, ..] if *number == pr => only_flags(
            binding,
            &args[3..],
            &["--comments", "--required", "--watch"],
            &[
                "--json",
                "--jq",
                "-q",
                "--template",
                "-t",
                "--interval",
                "-i",
            ],
        ),
        ["pr", "diff", number, ..] if *number == pr => {
            only_flags(binding, &args[3..], &["--name-only", "--patch"], &[])
        }
        ["pr", "comment", number, ..] if *number == pr => only_flags(
            binding,
            &args[3..],
            &[],
            &["--body", "-b", "--body-file", "-F"],
        ),
        ["pr", "edit", number, ..] if *number == pr => {
            only_flags(binding, &args[3..], &[], &["--add-reviewer"])
        }
        ["run", "view", id, ..] if id.chars().all(|ch| ch.is_ascii_digit()) => only_flags(
            binding,
            &args[3..],
            &["--log-failed", "--log", "--verbose", "-v", "--exit-status"],
            &["--job", "-j", "--json", "--jq", "-q", "--attempt", "-a"],
        ),
        ["run", "rerun", id, ..] if id.chars().all(|ch| ch.is_ascii_digit()) => {
            only_flags(binding, &args[3..], &["--failed"], &["--job", "-j"])
        }
        ["run", "list", ..] => only_flags(
            binding,
            &args[2..],
            &[],
            &[
                "--branch",
                "-b",
                "--json",
                "--jq",
                "-q",
                "--limit",
                "-L",
                "--commit",
                "-c",
                "--status",
                "-s",
                "--workflow",
                "-w",
            ],
        ),
        ["api", ..] => listed_gh_api(binding, &args[1..]),
        _ => false,
    }
}

/// Whether one `git` invocation is listed for `binding`, and whether it is
/// a merge the pre-merge check must pass.
fn listed_git(binding: &Binding, args: &[String]) -> Result<Option<(MergeKind, String)>, ()> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let base_ref = format!("{}/{}", binding.base_remote, binding.base);
    let head_ref = format!("{}/{}", binding.remote, binding.head);
    let head_refspec = format!("{0}:{0}", binding.head);
    let writes_output = args
        .iter()
        .any(|arg| arg.starts_with("--output") || arg == "-o" || arg.starts_with("--ext-diff"));
    let listed = match words.as_slice() {
        ["merge", "--no-edit", target] if *target == base_ref => {
            return Ok(Some((MergeKind::Base, base_ref)));
        }
        ["merge", "--no-edit", target] if *target == head_ref => {
            return Ok(Some((MergeKind::OwnBranch, head_ref)));
        }
        ["-c", "core.hooksPath=/dev/null", "push", remote, refspec] => {
            *remote == binding.remote && *refspec == head_refspec
        }
        ["fetch", remote] => *remote == binding.remote || *remote == binding.base_remote,
        ["fetch", remote, branch] => {
            (*remote == binding.remote && *branch == binding.head)
                || (*remote == binding.base_remote && *branch == binding.base)
        }
        ["add", rest @ ..] => {
            !rest.is_empty()
                && rest.iter().all(|word| {
                    *word == "--" || (!word.starts_with('-') && !never_edit(Path::new(word)))
                })
        }
        [
            "status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "blame" | "merge-base"
            | "rev-list" | "shortlog" | "describe" | "cat-file",
            ..,
        ] => !writes_output,
        ["commit", "-m", _]
        | ["commit", "--no-edit"]
        | ["branch"]
        | [
            "branch",
            "--show-current" | "-a" | "-r" | "-v" | "-vv" | "--list",
        ]
        | ["remote", "-v"]
        | ["remote", "get-url", _] => true,
        _ => false,
    };
    if listed { Ok(None) } else { Err(()) }
}

/// The fence's verdict on one `bash()` command of an unattended turn.
#[must_use]
pub fn review_command(binding: &Binding, command: &str, context: &GuardContext) -> CommandVerdict {
    let line = shell_line(&Script::bare(command), context);
    let shown = command.lines().next().unwrap_or_default();
    if let Some(call) = pa_bash::forge::forge_calls(&Script::bare(command), context).first() {
        return CommandVerdict::Block(format!("{}. {LIFT}", call.refusal()));
    }
    if !line.plain {
        return CommandVerdict::Block(format!(
            "`{shown}` is not a plain shell line (it uses variables, substitutions, loops, background jobs, wrappers such as env, xargs or timeout, or nested shell code), and only plain lines run while nobody is watching. {LIFT}"
        ));
    }
    let lowered = command.to_ascii_lowercase();
    if CREDENTIAL_WORDS.iter().any(|word| lowered.contains(word)) {
        return CommandVerdict::Block(format!(
            "`{shown}` names a credential store, which nothing does while nobody is watching. {LIFT}"
        ));
    }
    let forge_word = |command: &LineCommand| {
        let mut words = vec![command.program.as_str()];
        words.extend(command.args.iter().map(String::as_str));
        forge_call(&words).is_some()
    };
    let reaches_host = line
        .commands
        .iter()
        .any(|command| matches!(command.program.as_str(), "gh" | "git") || forge_word(command));
    let mut merge = None;
    for command in &line.commands {
        let rendered = std::iter::once(command.program.as_str())
            .chain(command.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        match command.program.as_str() {
            "gh" => {
                if !listed_gh(binding, &command.args) {
                    return CommandVerdict::Block(not_listed(&rendered));
                }
            }
            "git" => match listed_git(binding, &command.args) {
                Ok(None) => {}
                Ok(Some(found)) => merge = Some(found),
                Err(()) => return CommandVerdict::Block(not_listed(&rendered)),
            },
            program if reaches_host && !COMBINABLE.contains(&program) => {
                return CommandVerdict::Block(format!(
                    "`{shown}` combines gh or git with `{program}`; a gh or git line combines only with {}. {LIFT}",
                    COMBINABLE.join(" ")
                ));
            }
            _ => {}
        }
    }
    match merge {
        Some((kind, target)) => CommandVerdict::Merge { kind, target },
        None => CommandVerdict::Allow,
    }
}

/// The refusal of a command `bash()` started for the background (the
/// launch's `background`, e.g. `monitor`) that runs git: Claude Code's
/// fence keeps git out of Monitor and out of the background, where nobody
/// sees what it does before the pass goes on. `gh` may run there.
#[must_use]
pub fn background_refusal(command: &str, context: &GuardContext) -> Option<String> {
    let line = shell_line(&Script::bare(command), context);
    line.commands
        .iter()
        .any(|command| command.program == "git")
        .then(|| {
            format!(
                "git does not run under rlm.monitor or in the background, nor with & behind it. Run it in an ordinary `await bash(...)` call. {LIFT}"
            )
        })
}

/// The fence's refusal of a whole request type a pass does not need;
/// `None` when the type is not refused outright.
#[must_use]
pub fn refused_request(request_type: &str) -> Option<String> {
    let refused = [
        "web.",
        "mcp.",
        "computer_use.",
        "persistent_shells.",
        "worktree.",
    ]
    .iter()
    .any(|prefix| request_type.starts_with(prefix))
        || matches!(
            request_type,
            "rlm.run"
                | "rlm.spawn"
                | "rlm.send_message"
                | "agent_message.send"
                | "skill.load"
                | "user_message.send"
                | "factory.run"
                | "factory.resume"
                | "rlm.cron.create"
        );
    refused.then(|| {
        format!(
            "`{request_type}` is not something a watch pass needs, so it is refused while nobody is watching. {LIFT}"
        )
    })
}

/// The never-edit refusal of an unattended `file.edit` of `path`, relative
/// to the checkout `cwd`; `None` when the edit may run.
#[must_use]
pub fn refused_edit(cwd: &Path, path: &Path) -> Option<String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    match absolute.strip_prefix(cwd) {
        Ok(relative) if !never_edit(relative) => None,
        Ok(relative) => Some(format!(
            "`{}` is one of the files a watch never edits on its own (workflows, code owners, agent instructions and settings, git hooks, secrets). {LIFT}",
            relative.display()
        )),
        Err(_) => Some(format!(
            "`{}` is outside the checkout, and a watch edits only the checkout. {LIFT}",
            path.display()
        )),
    }
}

/// Why a listed merge of `target` into the checkout at `cwd` is refused
/// (`never_edit`, `symlink`), or `None` when it may run. Reads `git diff
/// --raw HEAD...target` (bounded; a probe that fails refuses as
/// `unread`).
pub async fn merge_refusal(cwd: &Path, target: &str) -> Option<&'static str> {
    let probe = tokio::process::Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "core.quotePath=false",
            "diff",
            "--raw",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            &format!("HEAD...{target}"),
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(std::time::Duration::from_secs(10), probe).await {
        Ok(Ok(output)) if output.status.success() => output,
        Ok(Ok(_) | Err(_)) | Err(_) => return Some("unread"),
    };
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let new_mode = meta.split_whitespace().nth(1).unwrap_or_default();
        if new_mode == "120000" {
            return Some("symlink");
        }
        if never_edit(Path::new(path)) {
            return Some("never_edit");
        }
    }
    None
}

/// Whether `text` is a full commit id (SHA-1 or SHA-256).
fn is_commit_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64)
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Why a merge of the base is refused before anything is read from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseRefusal {
    /// The `ship_merge_refused` reason (`base_unconfirmed`, `other`).
    pub reason: &'static str,
    /// What the model is told.
    pub message: String,
}

/// Claude Code's check before a merge of the base: `target`
/// (`BASEREMOTE/BASE`) must name, in the checkout at `cwd`, the commit
/// GitHub says the base branch stands at now (`gh api
/// repos/REPO/git/ref/heads/BASE`), so the merge brings exactly what has
/// landed there. `gh` resolves through `path_var` when given. `None` when
/// the two agree.
pub async fn base_refusal(
    cwd: &Path,
    binding: &Binding,
    target: &str,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<BaseRefusal> {
    let bounded = |mut command: tokio::process::Command, seconds: u64| async move {
        command
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(std::time::Duration::from_secs(seconds), command.output()).await
        {
            Ok(Ok(output)) if output.status.success() => {
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            }
            Ok(Ok(_) | Err(_)) | Err(_) => String::new(),
        }
    };
    let mut git = tokio::process::Command::new("git");
    git.args([
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &format!("{target}^{{commit}}"),
    ])
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_TERMINAL_PROMPT", "0");
    let mut gh = tokio::process::Command::new("gh");
    gh.args([
        "api",
        "--hostname",
        &binding.host,
        &format!("repos/{}/git/ref/heads/{}", binding.repo, binding.base),
        "--jq",
        ".object.sha",
    ])
    .env("GH_PROMPT_DISABLED", "1")
    .env("GH_NO_UPDATE_NOTIFIER", "1");
    if let Some(path_var) = path_var {
        gh.env("PATH", path_var);
    }
    let (local, remote) = tokio::join!(bounded(git, 10), bounded(gh, 8));
    let base = &binding.base;
    let (reason, why) = if !is_commit_id(&local) {
        (
            "other",
            format!("git can't say which commit {target} is. Fetch it first"),
        )
    } else if !is_commit_id(&remote) {
        (
            "base_unconfirmed",
            format!(
                "GitHub didn't say where {base} stands, so whether what the merge would bring has landed there can't be told. Try again in a moment. If that fails three times, leave this merge to the user"
            ),
        )
    } else if local != remote {
        (
            "base_unconfirmed",
            format!(
                "what {target} names in this checkout isn't where {base} stands on GitHub now. It may have moved since your fetch: fetch it again, and run the merge as your very next call. If that fails three times, leave this merge to the user"
            ),
        )
    } else {
        return None;
    };
    Some(BaseRefusal {
        reason,
        message: format!(
            "Merging `{target}` (the base branch) is refused: {why}. The watch goes on."
        ),
    })
}

/// The refusal the model sees for a merge the pre-merge check refused.
#[must_use]
pub fn merge_refused_message(kind: MergeKind, target: &str, reason: &str) -> String {
    let why = match reason {
        "symlink" => "it would bring in a symbolic link",
        "never_edit" => {
            "it would change a file a watch never edits on its own (workflows, agent settings, .mcp.json, git hooks, secrets)"
        }
        "limit" => "this watch already merged the base twice",
        _ => "what it would bring in could not be read",
    };
    let whose = match kind {
        MergeKind::Base => "the base branch",
        MergeKind::OwnBranch => "the pull request's own branch",
    };
    format!(
        "Merging `{target}` ({whose}) is refused: {why}. That merge is the user's: tell them once, and don't try it again until they have merged it. The watch goes on."
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn binding() -> Binding {
        Binding {
            pr: 12,
            repo: "octo/widgets".to_string(),
            host: "github.com".to_string(),
            login: "octocat".to_string(),
            head: "feature".to_string(),
            base: "main".to_string(),
            remote: "origin".to_string(),
            base_remote: "origin".to_string(),
        }
    }

    #[test]
    fn unattended_commands_run_only_in_their_listed_forms() {
        let context = GuardContext::new(std::env::temp_dir(), BTreeMap::new());
        let verdict = |command: &str| match review_command(&binding(), command, &context) {
            CommandVerdict::Allow => "allow".to_string(),
            CommandVerdict::Block(reason) => {
                let kind = if reason.contains("code host") {
                    "forge"
                } else if reason.contains("plain shell line") {
                    "not plain"
                } else if reason.contains("listed commands") {
                    "not listed"
                } else if reason.contains("credential") {
                    "credential"
                } else if reason.contains("combines") {
                    "combined"
                } else {
                    "other"
                };
                kind.to_string()
            }
            CommandVerdict::Merge { kind, target } => format!("merge {} {target}", kind.as_str()),
        };
        let cases = [
            ("gh pr merge 12", "not listed"),
            ("gh pr merge 12 --squash", "not listed"),
            (
                "gh api -X PUT repos/octo/widgets/pulls/12/merge",
                "not listed",
            ),
            ("gh pr view 12 --json state,headRefOid", "allow"),
            ("gh pr view 13", "not listed"),
            ("gh pr checks 12 --json name,bucket,link", "allow"),
            ("gh run view 99 --log-failed", "allow"),
            ("gh run rerun 99 --failed", "allow"),
            ("gh auth token", "not listed"),
            ("git push --force origin feature", "not listed"),
            ("git push origin main", "not listed"),
            ("git push origin feature:feature", "not listed"),
            (
                "git -c core.hooksPath=/dev/null push origin feature:feature",
                "allow",
            ),
            (
                "git -c core.hooksPath=/dev/null push origin main:main",
                "not listed",
            ),
            ("git status --porcelain --branch", "allow"),
            (
                "git rev-parse HEAD && gh pr view 12 --json state | head -5",
                "allow",
            ),
            ("git merge --no-edit origin/main", "merge base origin/main"),
            (
                "git merge --no-edit origin/feature",
                "merge own_branch origin/feature",
            ),
            ("git merge origin/main", "not listed"),
            ("git add src/lib.rs", "allow"),
            ("git add .github/workflows/ci.yml", "not listed"),
            ("git commit -m 'fix the parser'", "allow"),
            ("git commit --amend -m x", "not listed"),
            ("glab mr merge 3", "forge"),
            ("npx glab mr list", "forge"),
            ("gh pr merge $PR", "not plain"),
            ("for n in 1; do gh pr view 12; done", "not plain"),
            ("cat ~/.git-credentials", "credential"),
            ("git status && cargo test", "combined"),
            ("cargo test -p widgets 2>&1 | tail -20", "allow"),
        ];
        let found: Vec<_> = cases
            .iter()
            .map(|(command, _)| (*command, verdict(command)))
            .collect();
        let expected: Vec<_> = cases
            .iter()
            .map(|(command, want)| (*command, (*want).to_string()))
            .collect();
        assert_eq!(found, expected);
    }

    #[test]
    fn never_edit_files_and_unneeded_tools_are_refused() {
        let cwd = Path::new("/work/repo");
        let refused: Vec<_> = [
            ".github/workflows/ci.yml",
            "CODEOWNERS",
            "docs/CLAUDE.md",
            ".mcp.json",
            ".env.local",
            "/etc/passwd",
            "src/lib.rs",
            "/work/repo/src/main.rs",
        ]
        .iter()
        .map(|path| refused_edit(cwd, Path::new(path)).is_some())
        .collect();
        assert_eq!(
            refused,
            vec![true, true, true, true, true, true, false, false]
        );
        assert!(refused_request("web.fetch").is_some());
        assert!(refused_request("mcp.session.call_tool").is_some());
        assert!(refused_request("bash.run").is_none());
        assert!(refused_request("rlm.schedule_wakeup").is_none());
    }
}
