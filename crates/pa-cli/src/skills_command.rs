//! `prime-agent skills`: list, search, show and enable/disable the
//! session skills through the registry (`<agent_dir>/skill-registry.json`).
//! A disabled skill stays on disk and out of the inventory, so the agent
//! stops seeing it without anything being deleted.

use std::path::{Path, PathBuf};

use pa_core::resources::{ResourceLoaderOptions, load_resources};
use pa_core::skills::registry::{self, SkillRegistry};
use pa_core::skills::{Skill, SourceScope, pack};

/// The command's exit code.
pub(crate) fn run(args: &[String], agent_dir: &Path, cwd: &Path) -> i32 {
    let args = &args[1..];
    let mut project: Option<PathBuf> = None;
    let mut note: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut force = false;
    let mut positional: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--project" => match args.get(index + 1) {
                Some(value) => {
                    project = Some(PathBuf::from(value));
                    index += 2;
                }
                None => return usage("--project needs a directory"),
            },
            "--note" => match args.get(index + 1) {
                Some(value) => {
                    note = Some(value.clone());
                    index += 2;
                }
                None => return usage("--note needs text"),
            },
            "--out" => match args.get(index + 1) {
                Some(value) => {
                    out = Some(PathBuf::from(value));
                    index += 2;
                }
                None => return usage("--out needs a file path"),
            },
            "--force" => {
                force = true;
                index += 1;
            }
            other => {
                positional.push(other.to_string());
                index += 1;
            }
        }
    }
    let project_dir = project.clone().unwrap_or_else(|| cwd.to_path_buf());
    let subcommand = positional.first().map(String::as_str).unwrap_or("list");
    let rest = &positional[1..];
    match subcommand {
        "list" | "search" => {
            let skills = load_session_skills(agent_dir, &project_dir);
            let query = if subcommand == "search" {
                rest.first().cloned()
            } else {
                None
            };
            list(&skills, query.as_deref(), &project_dir)
        }
        "show" => match rest.first() {
            Some(name) => show(agent_dir, &project_dir, name),
            None => usage("show needs a skill name"),
        },
        "enable" | "disable" => match rest.first() {
            Some(name) => {
                let project_arg = project.clone();
                set(
                    agent_dir,
                    &project_dir,
                    name,
                    subcommand == "disable",
                    note.as_deref(),
                    project_arg,
                )
            }
            None => usage("enable/disable needs a skill name"),
        },
        "export" => match rest.first() {
            Some(name) => export(agent_dir, &project_dir, name, out.as_deref()),
            None => usage("export needs a skill name"),
        },
        "install" => match rest.first() {
            Some(source) => install(agent_dir, cwd, source, force),
            None => usage("install needs a tarball, git URL, or directory"),
        },
        "help" | "--help" | "-h" => {
            print_help();
            0
        }
        other => usage(&format!("unknown subcommand {other:?}")),
    }
}

/// The skills a session in `cwd` would load, registry applied last.
fn load_session_skills(agent_dir: &Path, cwd: &Path) -> Vec<Skill> {
    let options = ResourceLoaderOptions::new(cwd, agent_dir);
    let resources = load_resources(options).ok();
    resources.map_or_else(Vec::new, |resources| {
        let registry = SkillRegistry::load(agent_dir);
        let project = registry::project_slug(cwd);
        registry::filter_skills(resources.skills, &registry, &project).0
    })
}

fn list(skills: &[Skill], query: Option<&str>, cwd: &Path) -> i32 {
    let mut shown = 0;
    for skill in skills {
        let haystack = format!("{} {}", skill.name, skill.description);
        if let Some(query) = query
            && !haystack.to_lowercase().contains(&query.to_lowercase())
        {
            continue;
        }
        println!(
            "{:<28} {:<8} {:<8} {}",
            skill.name,
            scope_label(skill),
            "enabled",
            one_line(&skill.description, 72),
        );
        shown += 1;
    }
    if shown == 0 {
        println!(
            "no skills{} in {}",
            query.map_or(String::new(), |q| format!(" matching {q:?}")),
            cwd.display()
        );
    }
    0
}

fn show(agent_dir: &Path, cwd: &Path, name: &str) -> i32 {
    let skills = load_all_skills(agent_dir, cwd);
    let Some(skill) = skills.iter().find(|skill| skill.name == name) else {
        eprintln!("no skill named {name:?} (prime-agent skills list shows the names)");
        return 1;
    };
    let registry = SkillRegistry::load(agent_dir);
    let project = registry::project_slug(cwd);
    println!("name:        {}", skill.name);
    println!("state:       {}", state_label(&registry, name, &project));
    println!("scope:       {}", scope_label(skill));
    println!("path:        {}", skill.file_path.display());
    if let Some(note) = registry
        .entries
        .get(name)
        .and_then(|entry| entry.note.as_deref())
    {
        println!("note:        {note}");
    }
    println!("description: {}", one_line(&skill.description, usize::MAX));
    if let Some(when_to_use) = &skill.when_to_use {
        println!("when-to-use: {}", one_line(when_to_use, usize::MAX));
    }
    0
}

fn set(
    agent_dir: &Path,
    cwd: &Path,
    name: &str,
    disabled: bool,
    note: Option<&str>,
    project: Option<PathBuf>,
) -> i32 {
    let skills = load_all_skills(agent_dir, cwd);
    if !skills.iter().any(|skill| skill.name == name) {
        eprintln!("no skill named {name:?} (prime-agent skills list shows the names)");
        return 1;
    }
    let mut registry = SkillRegistry::load(agent_dir);
    registry.set(
        name,
        project.as_deref().map(registry::project_slug).as_deref(),
        disabled,
        note,
    );
    if let Err(error) = registry.save(agent_dir) {
        eprintln!("could not write the registry: {error}");
        return 1;
    }
    let where_ = project.map_or_else(
        || "everywhere".to_string(),
        |path| format!("in {}", path.display()),
    );
    println!(
        "{name} {} {where_}",
        if disabled { "disabled" } else { "enabled" }
    );
    0
}

fn export(agent_dir: &Path, cwd: &Path, name: &str, out: Option<&Path>) -> i32 {
    let skills = load_all_skills(agent_dir, cwd);
    let Some(skill) = skills.iter().find(|skill| skill.name == name) else {
        eprintln!("no skill named {name:?} (prime-agent skills list shows the names)");
        return 1;
    };
    let out = out.map_or_else(
        || cwd.join(format!("{name}.skill.tgz")),
        |out| {
            if out.is_absolute() {
                out.to_path_buf()
            } else {
                cwd.join(out)
            }
        },
    );
    match pack::export_skill(skill, &out) {
        Ok(()) => {
            println!("{} written to {}", skill.name, out.display());
            0
        }
        Err(error) => {
            eprintln!("could not export {name:?}: {error}");
            1
        }
    }
}

fn install(agent_dir: &Path, cwd: &Path, source: &str, force: bool) -> i32 {
    let source = pack::pack_source(source, cwd);
    match pack::install(&source, agent_dir, force) {
        Ok(installed) => {
            for skill in &installed {
                println!("{} installed to {}", skill.name, skill.dir.display());
            }
            0
        }
        Err(error) => {
            eprintln!("could not install: {error}");
            1
        }
    }
}

/// Every skill the session would load, before the registry filters them.
fn load_all_skills(agent_dir: &Path, cwd: &Path) -> Vec<Skill> {
    let options = ResourceLoaderOptions {
        skip_skill_registry: true,
        ..ResourceLoaderOptions::new(cwd, agent_dir)
    };
    load_resources(options).map_or_else(|_| Vec::new(), |resources| resources.skills)
}

fn state_label(registry: &SkillRegistry, name: &str, project: &str) -> String {
    if registry.effective_disabled(name, project) {
        "disabled".to_string()
    } else {
        "enabled".to_string()
    }
}

fn scope_label(skill: &Skill) -> &'static str {
    match skill.source_info.scope {
        SourceScope::User => "user",
        SourceScope::Project => "project",
        SourceScope::Temporary => "session",
    }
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
        "usage: prime-agent skills <list|search|show|enable|disable> [args]

  list [QUERY]              the skills this directory's sessions see
  search QUERY              skills whose name or description match
  show NAME                 one skill's state and file
  enable NAME               show the skill again
  disable NAME              hide the skill from sessions (kept on disk)
  export NAME [--out FILE]  write the skill as a shareable tarball
  install SOURCE [--force]  install skills from a tarball, git URL, or
                            directory into the user skills
  --project DIR             scope enable/disable to one project
  --note TEXT               why, kept with the entry
  --out FILE                where export writes (default NAME.skill.tgz)
  --force                   replace an installed skill that already exists

The registry lives at <agent dir>/skill-registry.json; a disabled skill is
filtered out of the inventory and of `skills list` in that scope."
    );
}
