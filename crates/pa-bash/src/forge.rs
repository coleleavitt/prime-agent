//! The shared classifier of code-host command-line tools other than `gh`,
//! and of plain shell lines: a pull-request watch scoped to `gh` and `git`
//! (the `pa-ship` fence) asks it, so a listed-commands rule cannot be routed
//! around through another forge's CLI or through shell indirection.
//!
//! The forge table is Claude Code 2.1.330's (`ts`, with the finders `pr`,
//! `hn`, `mr`, `gr`): `glab`, `gitlab`, `hub`, `tea`, `fj`, `berg`, `bkt` and
//! `bitbottle` at any use; `bb`, `az`, `aws` and `lab` only with one of
//! their code-host subcommands (a `bb` without one is Babashka, `az vm list`
//! is not a code host). A call is found through the wrappers the command
//! model resolves (`env`, `timeout`, `xargs`, `find -exec`, `sh -c`, a
//! path-qualified program) and through package runners (`npx`, `bunx`,
//! `pnpx`, `uvx`, `pnpm dlx`, `yarn dlx`, `npm exec`, `pipx run`,
//! `python -m`). It is not a force-push rule: `crate::guards` judges
//! `git push` for every session.

use crate::context::GuardContext;
use crate::model::{Arg, Model};
use crate::script::Script;
use crate::syntax::ast::{Command, List, RedirectOp};
use crate::syntax::parse::parse;

/// Code-host CLIs refused at any use.
const ANY_USE: [&str; 8] = [
    "glab",
    "gitlab",
    "hub",
    "tea",
    "fj",
    "berg",
    "bkt",
    "bitbottle",
];

/// Bitbucket's `bb`: its code-host subcommands.
const BB_SUBCOMMANDS: [&str; 7] = [
    "api",
    "auth",
    "pipeline",
    "pipelines",
    "pr",
    "pullrequest",
    "repo",
];

/// Azure's `az`: its DevOps and credential subcommands (`account` only with
/// `get-access-token`).
const AZ_SUBCOMMANDS: [&str; 11] = [
    "artifacts",
    "boards",
    "config",
    "configure",
    "devops",
    "extension",
    "login",
    "logout",
    "pipelines",
    "repos",
    "rest",
];

/// `lab` (the GitLab `hub` look-alike): its code-host subcommands.
const LAB_SUBCOMMANDS: [&str; 11] = [
    "ci",
    "clone",
    "fork",
    "issue",
    "label",
    "milestone",
    "mr",
    "project",
    "push",
    "release",
    "snippet",
];

/// `aws` global options that take a value.
const AWS_VALUE_OPTIONS: [&str; 7] = [
    "--region",
    "--profile",
    "--output",
    "--endpoint-url",
    "--query",
    "--color",
    "--ca-bundle",
];

/// One call of a code-host CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeCall {
    /// The CLI (`glab`, `az`, ...).
    pub cli: String,
    /// Its argument words as far as they are fixed (an unknown word shows
    /// as written).
    pub args: Vec<String>,
}

impl ForgeCall {
    /// Claude Code's refusal for the call.
    #[must_use]
    pub fn refusal(&self) -> String {
        let head = std::iter::once(self.cli.as_str())
            .chain(self.args.iter().take(2).map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "`{head} ...` looks like a call of a code host's command-line tool, which isn't one of this watch's listed commands"
        )
    }
}

/// A program word's name: its basename, lowercased, without a package
/// runner's `@version`.
fn program_name(word: &str) -> String {
    let base = word.rsplit('/').next().unwrap_or(word);
    let base = match base.rfind('@') {
        Some(at) if at > 0 => &base[..at],
        Some(_) | None => base,
    };
    base.to_lowercase()
}

/// The first word of `args` that is not an option (skipping the values of
/// `value_options`).
fn first_operand<'a>(args: &'a [&'a str], value_options: &[&str]) -> Option<&'a str> {
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if value_options.contains(word) {
            words.next();
        } else if !word.starts_with('-') {
            return Some(word);
        }
    }
    None
}

/// The command a package runner (`npx glab ...`, `pnpm dlx glab`,
/// `python -m glab`) runs: its program index in `words`.
fn runner_target(words: &[&str]) -> Option<usize> {
    let program = program_name(words.first()?);
    let (skip, value_options): (usize, &[&str]) = match program.as_str() {
        "npx" | "bunx" | "pnpx" => (1, &["-p", "--package", "-c", "--call"]),
        "uvx" => (1, &["--from", "--with", "--python", "-p"]),
        "pnpm" | "yarn" if words.get(1) == Some(&"dlx") => (2, &["-p", "--package"]),
        "npm" if words.get(1) == Some(&"exec") => (2, &["-p", "--package", "-c", "--call"]),
        "pipx" if words.get(1) == Some(&"run") => (2, &["--spec", "--python"]),
        name if name == "python" || name.starts_with("python3") || name == "python2" => {
            let module = words.iter().position(|word| *word == "-m")?;
            return (module + 1 < words.len()).then_some(module + 1);
        }
        _ => return None,
    };
    let mut index = skip;
    while index < words.len() {
        let word = words[index];
        if word == "--" {
            index += 1;
            continue;
        }
        if value_options.contains(&word) {
            index += 2;
            continue;
        }
        if word.starts_with('-') {
            index += 1;
            continue;
        }
        return Some(index);
    }
    None
}

/// The code-host CLI call one argv makes (`argv[0]` the program, any
/// spelling), seen through package runners; `None` for anything else.
#[must_use]
pub fn forge_call(words: &[&str]) -> Option<ForgeCall> {
    if let Some(target) = runner_target(words) {
        return forge_call(&words[target..]);
    }
    let cli = program_name(words.first()?);
    let args = &words[1..];
    let hit = if ANY_USE.contains(&cli.as_str()) {
        true
    } else {
        match cli.as_str() {
            "bb" => first_operand(args, &[]).is_some_and(|sub| BB_SUBCOMMANDS.contains(&sub)),
            "lab" => first_operand(args, &[]).is_some_and(|sub| LAB_SUBCOMMANDS.contains(&sub)),
            "az" => match first_operand(args, &[]) {
                Some("account") => args.contains(&"get-access-token"),
                Some(sub) => AZ_SUBCOMMANDS.contains(&sub),
                None => false,
            },
            "aws" => first_operand(args, &AWS_VALUE_OPTIONS) == Some("codecommit"),
            _ => false,
        }
    };
    hit.then(|| ForgeCall {
        cli,
        args: args.iter().map(|word| (*word).to_string()).collect(),
    })
}

/// Every code-host CLI call `script` makes in `context`, through the
/// wrappers and nested code the command model resolves.
#[must_use]
pub fn forge_calls(script: &Script<'_>, context: &GuardContext) -> Vec<ForgeCall> {
    let model = Model::build(script, context);
    model
        .invocations
        .iter()
        .filter_map(|invocation| {
            let words: Vec<String> = invocation.argv.iter().map(Arg::shown).collect();
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            forge_call(&words)
        })
        .collect()
}

/// One command of a plain shell line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineCommand {
    /// The program's name (basename, lowercased).
    pub program: String,
    /// Its argument words, verbatim after quote removal.
    pub args: Vec<String>,
}

/// What a shell line runs, read for a listed-commands rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellLine {
    /// The commands, in order (every one of them when `plain`).
    pub commands: Vec<LineCommand>,
    /// The line is plain: simple commands joined by `;`, `&&`, `||` and
    /// `|`, every word fixed text (no variable, substitution, glob or
    /// brace), no assignment, no loop, branch, function, subshell or
    /// group, nothing in the background, no here-document, and no wrapper
    /// or nested code (`env`, `xargs`, `timeout`, `find -exec`, `sh -c`,
    /// `eval`, a script the shell reads).
    pub plain: bool,
}

/// The simple commands of `list` as fixed words, or `None` when the list
/// is not plain.
fn plain_commands(list: &List) -> Option<Vec<Vec<String>>> {
    let mut commands = Vec::new();
    for item in &list.items {
        if item.background {
            return None;
        }
        for pipeline in item.pipelines() {
            for command in &pipeline.commands {
                let Command::Simple(simple) = command else {
                    return None;
                };
                if !simple.assignments.is_empty() || simple.words.is_empty() {
                    return None;
                }
                for redirect in &simple.redirects {
                    if matches!(redirect.op, RedirectOp::HereDoc | RedirectOp::HereString)
                        || redirect.target.as_static().is_none()
                    {
                        return None;
                    }
                }
                let words = simple
                    .words
                    .iter()
                    .map(crate::syntax::ast::Word::as_static)
                    .collect::<Option<Vec<_>>>()?;
                commands.push(words);
            }
        }
    }
    Some(commands)
}

/// Read `script`'s command as a shell line in `context`.
#[must_use]
pub fn shell_line(script: &Script<'_>, context: &GuardContext) -> ShellLine {
    let parsed = parse(script.command);
    let plain_words = (parsed.complete && parsed.dropped.is_none())
        .then(|| plain_commands(&parsed.list))
        .flatten();
    let model = Model::build(&Script::bare(script.command), context);
    let model_plain = model.opaques.is_empty()
        && model.captures.is_empty()
        && model
            .invocations
            .iter()
            .all(|invocation| invocation.layers.is_empty() && invocation.context.is_empty());
    match plain_words {
        Some(words) if model_plain && model.invocations.len() == words.len() => ShellLine {
            commands: words
                .into_iter()
                .map(|mut words| {
                    let program = program_name(&words.remove(0));
                    LineCommand {
                        program,
                        args: words,
                    }
                })
                .collect(),
            plain: true,
        },
        Some(_) | None => ShellLine {
            commands: model
                .invocations
                .iter()
                .filter_map(|invocation| {
                    let program = invocation.program()?.to_string();
                    Some(LineCommand {
                        program,
                        args: invocation.argv.iter().skip(1).map(Arg::shown).collect(),
                    })
                })
                .collect(),
            plain: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn context() -> GuardContext {
        GuardContext::new(std::env::temp_dir(), BTreeMap::new())
    }

    fn calls(command: &str) -> Vec<String> {
        forge_calls(&Script::bare(command), &context())
            .into_iter()
            .map(|call| call.cli)
            .collect()
    }

    #[test]
    fn code_host_clis_are_found_through_wrappers_and_runners() {
        let cases: [(&str, &[&str]); 16] = [
            ("glab mr merge 3", &["glab"]),
            ("npx glab mr list", &["glab"]),
            ("npx -y glab@1.40 mr list", &["glab"]),
            ("printf '3\\n' | xargs -I{} tea pr merge {}", &["tea"]),
            ("ls | xargs -I{} tea pr merge {}", &["tea"]),
            ("./bin/bb pr list", &["bb"]),
            ("az repos pr list", &["az"]),
            ("az account get-access-token", &["az"]),
            (
                "aws --region us-east-1 codecommit merge-pull-request",
                &["aws"],
            ),
            ("find . -name x -exec glab mr list \\;", &["glab"]),
            ("timeout 5 env A=1 hub pull-request", &["hub"]),
            ("bb build", &[]),
            ("az vm list", &[]),
            ("gh pr view 12", &[]),
            ("cat glab.md", &[]),
            ("python3 -m glab mr list", &["glab"]),
        ];
        let found: Vec<_> = cases.iter().map(|(command, _)| calls(command)).collect();
        let expected: Vec<Vec<String>> = cases
            .iter()
            .map(|(_, clis)| clis.iter().map(|cli| (*cli).to_string()).collect())
            .collect();
        assert_eq!(found, expected);
    }

    #[test]
    fn plain_lines_are_simple_fixed_commands() {
        let read = |command: &str| shell_line(&Script::bare(command), &context());
        assert_eq!(
            read("git status --porcelain --branch && gh pr view 12 --json state | head -5"),
            ShellLine {
                commands: vec![
                    LineCommand {
                        program: "git".to_string(),
                        args: vec!["status".into(), "--porcelain".into(), "--branch".into()],
                    },
                    LineCommand {
                        program: "gh".to_string(),
                        args: vec![
                            "pr".into(),
                            "view".into(),
                            "12".into(),
                            "--json".into(),
                            "state".into()
                        ],
                    },
                    LineCommand {
                        program: "head".to_string(),
                        args: vec!["-5".into()],
                    },
                ],
                plain: true,
            }
        );
        let not_plain = [
            "gh pr merge $PR",
            "git push origin \"$(git branch --show-current)\"",
            "for n in 1 2; do gh pr view $n; done",
            "env GH_TOKEN=x gh pr merge 12",
            "A=1 gh pr view 12",
            "bash -c 'gh pr merge 12'",
            "timeout 5 gh pr merge 12",
            "gh pr view 12 &",
            "( gh pr view 12 )",
            "find . -exec gh pr merge 12 \\;",
            "cat <<EOF | sh\ngh pr merge 12\nEOF",
            "ls *.rs",
        ];
        let plain: Vec<_> = not_plain
            .iter()
            .filter(|command| read(command).plain)
            .collect();
        assert!(plain.is_empty(), "read as plain: {plain:?}");
        assert_eq!(
            read("git commit -m 'fix for the build'").commands[0].args,
            vec![
                "commit".to_string(),
                "-m".into(),
                "fix for the build".into()
            ]
        );
    }
}
