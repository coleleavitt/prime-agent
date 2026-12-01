//! `prime-agent teammates`: list, inspect, create, edit and remove the
//! persistent named teammates — Claude Code's agent definitions
//! (`.prime/agents`, `.claude/agents`, `<agent dir>/agents`), each spawnable
//! by name with `rlm.spawn(agent=...)` and able to carry its own persistent
//! memory. Every saved definition is kept as a version (`history`,
//! `rollback`); `reset` clears a teammate's own memory.

use std::path::{Path, PathBuf};

use pa_core::agents::{
    AgentDefinition,
    AgentMemoryRoots,
    AgentSearch,
    AgentSource,
    discover_agents,
    memory_request,
};
use pa_core::definitions::{DefinitionKind, templates};

use crate::definitions_cli;

/// The command's exit code.
pub(crate) fn run(args: &[String], agent_dir: &Path, cwd: &Path) -> i32 {
    let args = &args[1..];
    let mut project = false;
    let mut description: Option<String> = None;
    let mut model: Option<String> = None;
    let mut memory: Option<String> = None;
    let mut template: Option<String> = None;
    let mut file: Option<PathBuf> = None;
    let mut show_version: Option<u32> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--project" => {
                project = true;
                index += 1;
            }
            "--description" => match args.get(index + 1) {
                Some(value) => {
                    description = Some(value.clone());
                    index += 2;
                }
                None => return usage("--description needs text"),
            },
            "--model" => match args.get(index + 1) {
                Some(value) => {
                    model = Some(value.clone());
                    index += 2;
                }
                None => return usage("--model needs a model selector"),
            },
            "--memory" => match args.get(index + 1) {
                Some(value) => {
                    memory = Some(value.clone());
                    index += 2;
                }
                None => return usage("--memory needs user, project or local"),
            },
            "--file" => match args.get(index + 1) {
                Some(value) => {
                    file = Some(PathBuf::from(value));
                    index += 2;
                }
                None => return usage("--file needs a path"),
            },
            "--template" => match args.get(index + 1) {
                Some(value) => {
                    template = Some(value.clone());
                    index += 2;
                }
                None => {
                    return usage(
                        "--template needs a template id (prime-agent teammates templates)",
                    );
                }
            },
            "--show" => match args
                .get(index + 1)
                .and_then(|value| value.trim_start_matches('v').parse().ok())
            {
                Some(value) => {
                    show_version = Some(value);
                    index += 2;
                }
                None => return usage("--show needs a version number"),
            },
            other => {
                positional.push(other.to_string());
                index += 1;
            }
        }
    }
    let subcommand = positional.first().map(String::as_str).unwrap_or("list");
    let rest = &positional[1..];
    match subcommand {
        "list" => {
            let query = rest.first().map(String::as_str);
            let exit = list(agent_dir, cwd, query);
            definitions_cli::print_pending_footer(agent_dir);
            exit
        }
        "show" => match rest.first() {
            Some(name) => show(agent_dir, cwd, name),
            None => usage("show needs an agent name"),
        },
        "create" => match rest.first() {
            Some(name) => {
                let template = match template.as_deref().map(|id| (id, templates::find(id))) {
                    Some((id, None)) => {
                        return usage(&format!(
                            "no template {id:?} (prime-agent teammates templates)"
                        ));
                    }
                    Some((_, Some(template))) => Some(template),
                    None => None,
                };
                create(
                    agent_dir,
                    cwd,
                    name,
                    project,
                    description.as_deref().or(template.map(|t| t.description)),
                    model.as_deref(),
                    memory.as_deref().or(template.and_then(|t| t.memory)),
                    template.map(|t| t.instructions),
                )
            }
            None => usage("create needs an agent name"),
        },
        "templates" => {
            for template in templates::TEMPLATES {
                println!("{:<16} {}", template.id, template.description);
            }
            println!("\nprime-agent teammates create NAME --template ID");
            0
        }
        "edit" => match rest.first() {
            Some(name) => edit(agent_dir, cwd, name, file.as_deref()),
            None => usage("edit needs a teammate name"),
        },
        "rm" | "remove" => match rest.first() {
            Some(name) => match editable(agent_dir, cwd, name) {
                Ok(agent) => definitions_cli::remove(
                    agent_dir,
                    DefinitionKind::Teammate,
                    name,
                    &agent.path,
                    &agent.path,
                ),
                Err(message) => fail(&message),
            },
            None => usage("rm needs a teammate name"),
        },
        "history" => match rest.first() {
            Some(name) => definitions_cli::print_history(
                agent_dir,
                DefinitionKind::Teammate,
                name,
                show_version,
            ),
            None => usage("history needs a teammate name"),
        },
        "rollback" => match rest.first() {
            Some(name) => {
                let version = match rest
                    .get(1)
                    .map(|value| value.trim_start_matches('v').parse())
                {
                    Some(Ok(version)) => Some(version),
                    Some(Err(_)) => return usage("rollback's version is a number"),
                    None => None,
                };
                let current = editable(agent_dir, cwd, name).ok().map(|agent| agent.path);
                definitions_cli::rollback(
                    agent_dir,
                    DefinitionKind::Teammate,
                    name,
                    current.as_deref(),
                    version,
                )
            }
            None => usage("rollback needs a teammate name"),
        },
        "reset" => match rest.first() {
            Some(name) => reset(agent_dir, cwd, name),
            None => usage("reset needs a teammate name"),
        },
        "help" | "--help" | "-h" => {
            print_help();
            0
        }
        other => usage(&format!("unknown subcommand {other:?}")),
    }
}

fn fail(message: &str) -> i32 {
    eprintln!("{message}");
    1
}

/// The teammate `name` defined in a file this session can see.
fn editable(agent_dir: &Path, cwd: &Path, name: &str) -> Result<AgentDefinition, String> {
    let catalog = discover_agents(&AgentSearch::for_session(cwd, agent_dir));
    let agent = catalog.get(name).cloned().ok_or_else(|| {
        format!("no teammate named {name:?} (prime-agent teammates list shows the names)")
    })?;
    match agent.source {
        AgentSource::BuiltIn => Err(format!(
            "{name} is built in; create a teammate of the same name to override it (prime-agent teammates create {name})"
        )),
        AgentSource::CliArg => Err(format!(
            "{name} comes from --agents on the command line, not a file"
        )),
        AgentSource::Project | AgentSource::User => Ok(agent),
    }
}

fn edit(agent_dir: &Path, cwd: &Path, name: &str, file: Option<&Path>) -> i32 {
    let agent = match editable(agent_dir, cwd, name) {
        Ok(agent) => agent,
        Err(message) => return fail(&message),
    };
    match definitions_cli::edited_text(&agent.path, file) {
        Ok(Some(text)) => definitions_cli::save_and_report(
            agent_dir,
            DefinitionKind::Teammate,
            name,
            &agent.path,
            &text,
            "edit",
            None,
        ),
        Ok(None) => {
            println!("{name} unchanged");
            0
        }
        Err(message) => fail(&message),
    }
}

/// Clear the teammate's own memory: its Prime Agent memory directory
/// moves into the history's trash. A memory shared with Claude Code
/// (Claude Code's directory) is left alone.
fn reset(agent_dir: &Path, cwd: &Path, name: &str) -> i32 {
    let agent = match editable(agent_dir, cwd, name) {
        Ok(agent) => agent,
        Err(message) => return fail(&message),
    };
    let Some((memory_name, scope)) = memory_request(&agent) else {
        println!(
            "{name} has no persistent memory (no `memory` in its definition); nothing to reset"
        );
        return 0;
    };
    let roots = AgentMemoryRoots::for_session(cwd, agent_dir);
    let own = roots.own_dir(scope, &memory_name);
    if !own.exists() {
        if roots
            .claude_dir(scope, &memory_name)
            .is_some_and(|dir| dir.is_dir())
        {
            println!(
                "{name}'s memory is Claude Code's directory (shared with Claude Code); it was left alone"
            );
        } else {
            println!("{name}'s memory is already empty");
        }
        return 0;
    }
    let index = own.join("MEMORY.md");
    let label = format!("{name}.memory");
    match pa_core::definitions::history::trash(
        agent_dir,
        DefinitionKind::Teammate,
        &label,
        &own,
        &index,
    ) {
        Ok(moved) => {
            println!(
                "{name}'s memory cleared; the old memory is kept at {}",
                moved.display()
            );
            0
        }
        Err(error) => fail(&format!("could not clear {name}'s memory: {error}")),
    }
}

fn list(agent_dir: &Path, cwd: &Path, query: Option<&str>) -> i32 {
    let search = AgentSearch::for_session(cwd, agent_dir);
    let catalog = discover_agents(&search);
    let mut shown = 0;
    for agent in &catalog.agents {
        let haystack = format!("{} {}", agent.name, agent.description);
        if let Some(query) = query
            && !haystack.to_lowercase().contains(&query.to_lowercase())
        {
            continue;
        }
        println!(
            "{:<28} {:<8} {}",
            agent.name,
            agent.source.as_str(),
            one_line(&agent.description, 72)
        );
        shown += 1;
    }
    if shown == 0 {
        println!(
            "no agent definitions{} (prime-agent teammates create NAME adds one)",
            query.map_or(String::new(), |q| format!(" matching {q:?}"))
        );
    }
    for diagnostic in &catalog.diagnostics {
        eprintln!("{diagnostic}");
    }
    0
}

fn show(agent_dir: &Path, cwd: &Path, name: &str) -> i32 {
    let search = AgentSearch::for_session(cwd, agent_dir);
    let catalog = discover_agents(&search);
    let Some(agent) = catalog.get(name) else {
        eprintln!("no agent named {name:?} (prime-agent teammates list shows the names)");
        return 1;
    };
    println!("name:        {}", agent.name);
    println!("description: {}", agent.description);
    println!("scope:       {}", agent.source.as_str());
    println!("path:        {}", agent.path.display());
    if let Some(model) = &agent.model {
        println!("model:       {model}");
    }
    if let Some(effort) = &agent.effort {
        println!("effort:      {effort}");
    }
    if let Some(memory) = &agent.memory {
        println!("memory:      {memory}");
    }
    if agent.isolation.is_some() {
        println!("isolation:   worktree");
    }
    if let Some(mode) = &agent.permission_mode {
        println!("mode:        {mode}");
    }
    if let Some(tools) = &agent.tools {
        println!("tools:       {}", tools.join(", "));
    }
    if !agent.disallowed_tools.is_empty() {
        println!("disallowed:  {}", agent.disallowed_tools.join(", "));
    }
    println!();
    println!("{}", agent.prompt);
    0
}

fn create(
    agent_dir: &Path,
    cwd: &Path,
    name: &str,
    project: bool,
    description: Option<&str>,
    model: Option<&str>,
    memory: Option<&str>,
    instructions: Option<&str>,
) -> i32 {
    use std::fmt::Write as _;
    if !valid_name(name) {
        eprintln!("agent names are lowercase letters, digits and dashes (got {name:?})");
        return 1;
    }
    if let Some(memory) = memory
        && !matches!(memory, "user" | "project" | "local")
    {
        eprintln!("--memory must be user, project or local (got {memory:?})");
        return 1;
    }
    let (path, base): (PathBuf, PathBuf) = if project {
        (
            cwd.join(".prime").join("agents").join(format!("{name}.md")),
            cwd.to_path_buf(),
        )
    } else {
        (
            agent_dir.join("agents").join(format!("{name}.md")),
            agent_dir.to_path_buf(),
        )
    };
    if path.exists() {
        eprintln!(
            "{} already exists (edit it, or remove it first)",
            path.display()
        );
        return 1;
    }
    let description = description.unwrap_or("A persistent teammate; say when to use it");
    let mut frontmatter = format!(
        "---\nname: {name}\ndescription: {}\n",
        serde_json::Value::String(description.to_string())
    );
    if let Some(model) = model {
        let _ = writeln!(frontmatter, "model: {model}");
    }
    if let Some(memory) = memory {
        let _ = writeln!(frontmatter, "memory: {memory}");
    }
    frontmatter.push_str("---\n\n");
    let body = instructions.map_or_else(
        || {
            format!(
                "You are the {name} teammate. Your role: {description}

You stay the same teammate across sessions: sessions spawn you with
rlm.spawn(agent=\"{name}\", name=...) and follow-ups reach you in the same
context. Do the work you are given and report what you found."
            )
        },
        |instructions| format!("{instructions}\n"),
    );
    let file = format!("{frontmatter}{body}");
    let exit = definitions_cli::save_and_report(
        agent_dir,
        DefinitionKind::Teammate,
        name,
        &path,
        &file,
        "new",
        None,
    );
    if exit == 0 {
        let rel = path
            .strip_prefix(&base)
            .map_or_else(|_| path.clone(), Path::to_path_buf);
        println!("{name} written to {}", rel.display());
        println!("spawn it from a session with rlm.spawn(agent=\"{name}\", name=\"...\")");
    }
    exit
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn one_line(text: &str, limit: usize) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let mut out: String = line.chars().take(limit).collect();
    if line.chars().count() > limit {
        out.push('…');
    }
    out
}

fn usage(message: &str) -> i32 {
    eprintln!(
        "{message}
"
    );
    print_help();
    2
}

fn print_help() {
    println!(
        "usage: prime-agent teammates <command> [args]

  list [QUERY]              the teammates this directory's sessions can spawn
  show NAME                 one teammate's definition and instructions
  create NAME               scaffold a teammate definition file
                            (--template ID starts from a template)
  templates                 the templates: researcher, reviewer, triager,
                            writer, chief-of-staff
  edit NAME                 edit a teammate in $EDITOR, or replace it with --file
  rm NAME                   remove a teammate (kept in the history's trash)
  history NAME [--show N]   the teammate's saved versions, or one version's text
  rollback NAME [VERSION]   restore a version (the previous one by default)
  reset NAME                clear the teammate's own memory (kept in the trash)
  --project                 create in .prime/agents of this project
  --description TEXT        the listing line (when to use the teammate)
  --model SELECTOR          a model the teammate always runs on
  --memory SCOPE            persistent memory: user, project or local
  --file PATH               the whole definition file to save

Definitions are Markdown files with frontmatter (Claude Code's
agents shape): user scope lives in <agent dir>/agents, project scope in
.prime/agents or .claude/agents. A teammate spawned with
rlm.spawn(agent=NAME) runs its instructions and keeps its own memory.
Every save is scanned and kept as a version; changes Claude proposes wait
in `prime-agent proposals`."
    );
}
