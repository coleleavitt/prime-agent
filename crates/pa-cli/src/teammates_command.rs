//! `prime-agent teammates`: list, inspect and scaffold the persistent named
//! teammates — Claude Code's agent definitions (`.prime/agents`,
//! `.claude/agents`, `<agent dir>/agents`), each spawnable by name with
//! `rlm.spawn(agent=...)` and able to carry its own persistent memory.

use std::path::{Path, PathBuf};

use pa_core::agents::{AgentSearch, discover_agents};

/// The command's exit code.
pub(crate) fn run(args: &[String], agent_dir: &Path, cwd: &Path) -> i32 {
    let args = &args[1..];
    let mut project = false;
    let mut description: Option<String> = None;
    let mut model: Option<String> = None;
    let mut memory: Option<String> = None;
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
            list(agent_dir, cwd, query)
        }
        "show" => match rest.first() {
            Some(name) => show(agent_dir, cwd, name),
            None => usage("show needs an agent name"),
        },
        "create" => match rest.first() {
            Some(name) => create(
                agent_dir,
                cwd,
                name,
                project,
                description.as_deref(),
                model.as_deref(),
                memory.as_deref(),
            ),
            None => usage("create needs an agent name"),
        },
        "help" | "--help" | "-h" => {
            print_help();
            0
        }
        other => usage(&format!("unknown subcommand {other:?}")),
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
    if let Some(isolation) = agent.isolation {
        let _ = isolation;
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
    let mut frontmatter = format!("---\nname: {name}\ndescription: {description}\n");
    if let Some(model) = model {
        let _ = writeln!(frontmatter, "model: {model}");
    }
    if let Some(memory) = memory {
        let _ = writeln!(frontmatter, "memory: {memory}");
    }
    frontmatter.push_str("---\n\n");
    let body = format!(
        "You are {name}, {description}.

You stay the same teammate across sessions: sessions spawn you with
rlm.spawn(agent=\"{name}\", name=...) and follow-ups reach you in the same
context. Do the work you are given and report what you found."
    );
    let file = format!("{frontmatter}{body}");
    if let Err(error) = write_new(&path, &file) {
        eprintln!("could not write {}: {error}", path.display());
        return 1;
    }
    let rel = path
        .strip_prefix(&base)
        .map_or_else(|_| path.clone(), Path::to_path_buf);
    println!("{name} written to {}", rel.display());
    println!("spawn it from a session with rlm.spawn(agent=\"{name}\", name=\"...\")");
    0
}

/// Write a file that must not exist, creating its parent directories.
fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    std::fs::create_dir_all(path.parent().unwrap_or(path))?;
    let mut options = std::fs::OpenOptions::new();
    let mut file = options.write(true).create_new(true).open(path)?;
    file.write_all(text.as_bytes())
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
        "usage: prime-agent teammates <list|show|create> [args]

  list [QUERY]              the teammates this directory's sessions can spawn
  show NAME                 one teammate's definition and instructions
  create NAME               scaffold a teammate definition file
  --project                 create in .prime/agents of this project
  --description TEXT        the listing line (when to use the teammate)
  --model SELECTOR          a model the teammate always runs on
  --memory SCOPE            persistent memory: user, project or local

Definitions are Markdown files with frontmatter (Claude Code's
agents shape): user scope lives in <agent dir>/agents, project scope in
.prime/agents or .claude/agents. A teammate spawned with
rlm.spawn(agent=NAME) runs its instructions and keeps its own memory."
    );
}
