//! `prime-agent skills`: list, search, show and enable/disable the
//! session skills through the registry (`<agent_dir>/skill-registry.json`);
//! create, edit and remove them with every saved text kept as a version
//! (`history`, `rollback`); export and install them as packs. A disabled
//! skill stays on disk and out of the inventory, and a removed one moves to
//! the history's trash, so nothing is lost.

use std::path::{Path, PathBuf};

use pa_core::definitions::DefinitionKind;
use pa_core::resources::{ResourceLoaderOptions, load_resources};
use pa_core::skills::registry::{self, SkillRegistry};
use pa_core::skills::{MAX_DESCRIPTION_LENGTH, MAX_NAME_LENGTH, Skill, SourceScope, pack};

use crate::definitions_cli;

/// The command's exit code.
pub(crate) fn run(args: &[String], agent_dir: &Path, cwd: &Path) -> i32 {
    let args = &args[1..];
    let mut project: Option<PathBuf> = None;
    let mut note: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut force = false;
    let mut file: Option<PathBuf> = None;
    let mut description: Option<String> = None;
    let mut show_version: Option<u32> = None;
    let mut limit = 20usize;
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
            "--file" => match args.get(index + 1) {
                Some(value) => {
                    file = Some(PathBuf::from(value));
                    index += 2;
                }
                None => return usage("--file needs a path"),
            },
            "--description" => match args.get(index + 1) {
                Some(value) => {
                    description = Some(value.clone());
                    index += 2;
                }
                None => return usage("--description needs text"),
            },
            "--limit" => match args.get(index + 1).and_then(|value| value.parse().ok()) {
                Some(value) => {
                    limit = value;
                    index += 2;
                }
                None => return usage("--limit needs a number"),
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
            let exit = list(&skills, query.as_deref(), &project_dir);
            definitions_cli::print_pending_footer(agent_dir);
            exit
        }
        "learned" => learned(agent_dir, limit),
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
        "new" => match rest.first() {
            Some(name) => new(
                agent_dir,
                &project_dir,
                name,
                project.is_some(),
                description.as_deref(),
                file.as_deref(),
            ),
            None => usage("new needs a skill name"),
        },
        "edit" => match rest.first() {
            Some(name) => edit(agent_dir, &project_dir, name, file.as_deref()),
            None => usage("edit needs a skill name"),
        },
        "rm" | "remove" => match rest.first() {
            Some(name) => remove(agent_dir, &project_dir, name),
            None => usage("rm needs a skill name"),
        },
        "history" => match rest.first() {
            Some(name) => {
                definitions_cli::print_history(agent_dir, DefinitionKind::Skill, name, show_version)
            }
            None => usage("history needs a skill name"),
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
                let current = load_all_skills(agent_dir, &project_dir)
                    .into_iter()
                    .find(|skill| &skill.name == name)
                    .map(|skill| skill.file_path);
                definitions_cli::rollback(
                    agent_dir,
                    DefinitionKind::Skill,
                    name,
                    current.as_deref(),
                    version,
                )
            }
            None => usage("rollback needs a skill name"),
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

/// One learned definition, for `skills learned`.
struct Learned {
    kind: &'static str,
    name: String,
    /// When it was last saved (frontmatter `updated_at`, else the file time).
    at: String,
    /// The refinement that last wrote it, when the frontmatter says.
    refinement: Option<String>,
    versions: usize,
    description: String,
}

/// The frontmatter value of `key`, unquoted.
fn frontmatter_value(text: &str, key: &str) -> Option<String> {
    let body = text.strip_prefix("---\n")?;
    let end = body.find("\n---")?;
    body[..end].lines().find_map(|line| {
        let value = line.strip_prefix(key)?.strip_prefix(':')?.trim();
        let value = value.trim_matches('"');
        (!value.is_empty()).then(|| value.to_string())
    })
}

fn modified_stamp(path: &Path) -> String {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| {
            pa_core::session::manager::format_iso(
                i64::try_from(since.as_millis()).unwrap_or(i64::MAX),
            )
        })
        .unwrap_or_default()
}

fn learned_entry(
    agent_dir: &Path,
    kind: &'static str,
    path: &Path,
    fallback_name: &str,
) -> Option<Learned> {
    let text = std::fs::read_to_string(path).ok()?;
    if frontmatter_value(&text, "created_by").as_deref() != Some("agent") {
        return None;
    }
    let name = frontmatter_value(&text, "name").unwrap_or_else(|| fallback_name.to_string());
    let definition_kind = if kind == "skill" {
        DefinitionKind::Skill
    } else {
        DefinitionKind::Teammate
    };
    Some(Learned {
        kind,
        at: frontmatter_value(&text, "updated_at").unwrap_or_else(|| modified_stamp(path)),
        refinement: frontmatter_value(&text, "refinement"),
        versions: pa_core::definitions::history::versions(agent_dir, definition_kind, &name).len(),
        description: frontmatter_value(&text, "description").unwrap_or_default(),
        name,
    })
}

/// `skills learned`: what refinement learned (skills and teammates it
/// wrote, newest first) and what it proposed for review.
fn learned(agent_dir: &Path, limit: usize) -> i32 {
    let mut found: Vec<Learned> = Vec::new();
    for entry in std::fs::read_dir(agent_dir.join("skills"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(item) = learned_entry(agent_dir, "skill", &entry.path().join("SKILL.md"), &name)
        {
            found.push(item);
        }
    }
    for entry in std::fs::read_dir(agent_dir.join("agents"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "md") {
            let stem = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(item) = learned_entry(agent_dir, "teammate", &path, &stem) {
                found.push(item);
            }
        }
    }
    found.sort_by(|a, b| b.at.cmp(&a.at));
    if found.is_empty() {
        println!(
            "nothing learned yet: refinement writes a skill when a session shows a reusable procedure or a correction"
        );
    } else {
        println!("Learned by refinement (newest first, UTC):");
        for item in found.iter().take(limit) {
            let when: String = item.at.replace('T', " ").chars().take(16).collect();
            let versions = if item.versions > 0 {
                format!(
                    "  {} version{}",
                    item.versions,
                    if item.versions == 1 { "" } else { "s" }
                )
            } else {
                String::new()
            };
            let by = item
                .refinement
                .as_deref()
                .map_or(String::new(), |refinement| format!("  [{refinement}]"));
            println!(
                "  {when:<16}  {:<8}  {:<36}  {}{versions}{by}",
                item.kind,
                item.name,
                one_line(&item.description, 56)
            );
        }
        if found.len() > limit {
            println!("  ... {} more (--limit N)", found.len() - limit);
        }
    }
    let proposals = pa_core::definitions::proposals::list(agent_dir);
    if !proposals.is_empty() {
        println!("\nProposed for your review ({}):", proposals.len());
        for proposal in &proposals {
            println!(
                "  {:<34} {:<9} {:<28} {}",
                proposal.id,
                proposal.kind.as_str(),
                proposal.name,
                proposal.source
            );
        }
        println!("  prime-agent proposals show ID / accept ID / reject ID");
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
    if let Some(dir) = skill.file_path.parent() {
        let labels = pack::trust_labels(dir);
        if labels.is_empty() {
            println!("trust:       instructions only");
        }
        for label in labels {
            println!("trust:       {label}");
        }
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
                if skill.trust.is_empty() {
                    println!("  instructions only: it runs no code of its own");
                } else {
                    for label in &skill.trust {
                        println!("  ! {label}");
                    }
                    println!(
                        "  review it with `prime-agent skills show {}`; `skills disable {}` turns it off",
                        skill.name, skill.name
                    );
                }
            }
            0
        }
        Err(error) => {
            eprintln!("could not install: {error}");
            1
        }
    }
}

/// Whether `name` is a skill name: lowercase letters, digits and single
/// hyphens.
fn valid_skill_name(name: &str) -> bool {
    name.len() <= MAX_NAME_LENGTH
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn new(
    agent_dir: &Path,
    cwd: &Path,
    name: &str,
    in_project: bool,
    description: Option<&str>,
    file: Option<&Path>,
) -> i32 {
    if !valid_skill_name(name) {
        eprintln!(
            "skill names are lowercase letters, digits and single hyphens, at most {MAX_NAME_LENGTH} characters (got {name:?})"
        );
        return 1;
    }
    if load_all_skills(agent_dir, cwd)
        .iter()
        .any(|skill| skill.name == name)
    {
        eprintln!(
            "a skill named {name:?} already exists (prime-agent skills edit {name} changes it)"
        );
        return 1;
    }
    let root = if in_project {
        cwd.join(pa_core::skills::loader::CONFIG_DIR_NAME)
            .join("skills")
    } else {
        agent_dir.join("skills")
    };
    let path = root.join(name).join("SKILL.md");
    let text = match file {
        Some(file) => match std::fs::read_to_string(file) {
            Ok(text) if text.trim_start().starts_with("---") => text,
            Ok(body) => skill_text(name, description.unwrap_or("Use when ..."), body.trim()),
            Err(error) => {
                eprintln!("read {}: {error}", file.display());
                return 1;
            }
        },
        None => skill_text(
            name,
            description.unwrap_or("Use when ..."),
            "1. The first step.\n2. The next step.",
        ),
    };
    if let Some(description) = description
        && description.chars().count() > MAX_DESCRIPTION_LENGTH
    {
        eprintln!("the description is longer than {MAX_DESCRIPTION_LENGTH} characters");
        return 1;
    }
    let exit = definitions_cli::save_and_report(
        agent_dir,
        DefinitionKind::Skill,
        name,
        &path,
        &text,
        "new",
        None,
    );
    if exit == 0 && file.is_none() {
        println!("fill it in with: prime-agent skills edit {name}");
    }
    exit
}

fn skill_text(name: &str, description: &str, body: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: {}\n---\n\n{body}\n",
        serde_json::Value::String(description.to_string())
    )
}

/// The skill named `name` a session here can see, registry ignored; an
/// error message when there is none or it is not editable.
fn editable_skill(agent_dir: &Path, cwd: &Path, name: &str) -> Result<Skill, String> {
    let skill = load_all_skills(agent_dir, cwd)
        .into_iter()
        .find(|skill| skill.name == name)
        .ok_or_else(|| {
            format!("no skill named {name:?} (prime-agent skills list shows the names)")
        })?;
    if skill.file_path.starts_with(agent_dir.join("runtime")) {
        return Err(format!(
            "{name} ships with prime-agent and is replaced on every update; disable it instead"
        ));
    }
    Ok(skill)
}

fn edit(agent_dir: &Path, cwd: &Path, name: &str, file: Option<&Path>) -> i32 {
    let skill = match editable_skill(agent_dir, cwd, name) {
        Ok(skill) => skill,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    match definitions_cli::edited_text(&skill.file_path, file) {
        Ok(Some(text)) => definitions_cli::save_and_report(
            agent_dir,
            DefinitionKind::Skill,
            name,
            &skill.file_path,
            &text,
            "edit",
            None,
        ),
        Ok(None) => {
            println!("{name} unchanged");
            0
        }
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

fn remove(agent_dir: &Path, cwd: &Path, name: &str) -> i32 {
    let skill = match editable_skill(agent_dir, cwd, name) {
        Ok(skill) => skill,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    // A skill directory moves whole; a single-file skill moves alone (its
    // parent holds other skills).
    let target = if skill
        .file_path
        .file_name()
        .is_some_and(|file| file == "SKILL.md")
    {
        skill.base_dir.clone()
    } else {
        skill.file_path.clone()
    };
    definitions_cli::remove(
        agent_dir,
        DefinitionKind::Skill,
        name,
        &target,
        &skill.file_path,
    )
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
    if let Some(help) = crate::command_registry::format_command_help(&["skills"]) {
        println!("{help}");
    }
}

#[cfg(test)]
mod learned_tests {
    use super::{frontmatter_value, learned_entry};

    #[test]
    fn frontmatter_values_are_read_unquoted() {
        let text = "---\nname: deploys\ndescription: \"Use when: deploying\"\ncreated_by: agent\n---\n\nBody: not frontmatter\n";
        assert_eq!(frontmatter_value(text, "name").as_deref(), Some("deploys"));
        assert_eq!(
            frontmatter_value(text, "description").as_deref(),
            Some("Use when: deploying")
        );
        assert_eq!(frontmatter_value(text, "Body"), None);
        assert_eq!(frontmatter_value("no frontmatter", "name"), None);
    }

    #[test]
    fn only_definitions_refinement_wrote_are_learned() {
        let dir = std::env::temp_dir().join(format!("pa-learned-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let learned = dir.join("learned.md");
        std::fs::write(&learned, "---\nname: ci-reader\ndescription: Reads CI\ncreated_by: agent\nupdated_at: \"2026-12-01T01:02:03.000Z\"\nrefinement: \"refine_1\"\n---\n\nX\n").unwrap();
        let mine = dir.join("mine.md");
        std::fs::write(&mine, "---\nname: mine\ndescription: Mine\n---\n\nX\n").unwrap();
        let item = learned_entry(&dir, "teammate", &learned, "fallback").unwrap();
        assert_eq!(
            (item.name.as_str(), item.at.as_str()),
            ("ci-reader", "2026-12-01T01:02:03.000Z")
        );
        assert_eq!(item.refinement.as_deref(), Some("refine_1"));
        assert!(learned_entry(&dir, "teammate", &mine, "mine").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
