//! Project context files (AGENTS.md/CLAUDE.md discovery) and the resource
//! loader: skills, prompt templates, agents files, and system-prompt
//! sources, resolved from configured packages, settings, auto-discovery,
//! and bundled skills through the package manager. Theme loading lives in pa-tui.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::skills::diagnostics::ResourceDiagnostic;
use crate::skills::{
    LoadPromptTemplatesOptions,
    LoadSkillsOptions,
    PromptTemplate,
    Skill,
    SkillKind,
    SourceScope,
    load_prompt_templates,
    load_skills,
};

pub mod auto_memory;
pub mod instructions;

#[derive(Debug, Clone, PartialEq)]
pub struct ContextFile {
    pub path: PathBuf,
    pub content: String,
}

/// The session-start instruction files of `cwd` ([`instructions`]) as
/// context files: the user scope first, then the ancestor chain root-first.
#[must_use]
pub fn load_project_context_files(cwd: &Path, agent_dir: &Path) -> Vec<ContextFile> {
    let (files, _) = instructions::load_instructions(instructions::InstructionOptions {
        cwd: cwd.to_path_buf(),
        agent_dir: agent_dir.to_path_buf(),
        home_dir: pa_types::platform::home_dir(),
        claude_user_files: false,
        additional_dirs: Vec::new(),
    });
    files.into_iter().map(context_file).collect()
}

fn context_file(file: instructions::InstructionFile) -> ContextFile {
    ContextFile {
        path: file.path,
        content: file.content,
    }
}

/// Claude Code's opt-in for the additional directories' own context files
/// (`CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD=1`); off by default, as
/// there.
pub(crate) fn additional_directory_context_enabled() -> bool {
    let value = std::env::var("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD").ok();
    pa_bash::is_truthy_env_value(value.as_deref())
}

// Session resource resolution (package-manager `resolve()`) feeds the loader below.
pub(crate) mod resolution;

use anyhow::Result;

use crate::settings::SettingsManager;

#[derive(Debug, Default)]
pub struct LoadedResources {
    pub skills: Vec<Skill>,
    pub skill_diagnostics: Vec<ResourceDiagnostic>,
    pub prompts: Vec<PromptTemplate>,
    pub agents_files: Vec<ContextFile>,
    /// The loaded instruction files with their kinds (`agents_files` is
    /// their path/content view).
    pub instruction_files: Vec<instructions::InstructionFile>,
    /// The instruction files that load later, on first touch of a path
    /// they cover (`None` with `no_context_files`).
    pub nested_instructions: Option<std::sync::Arc<instructions::NestedInstructions>>,
    /// The session's auto memory (`None` when off).
    pub auto_memory: Option<auto_memory::AutoMemory>,
    /// The persistent memory of the agent the session runs as (`None`
    /// without a `memory` scope, or when auto memory is off).
    pub agent_memory: Option<crate::agents::AgentMemory>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
    /// Read-only continual harness overlays mounted from the resolved
    /// packages (upstream #2298); their diagnostics also ride
    /// `skill_diagnostics` for the startup resource report.
    pub package_harness: crate::refinement::package_harness::PackageHarnessLoad,
}

/// Resource loading options (the TS `DefaultResourceLoaderOptions` surface, minus the theme
/// machinery).
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-session switches (CLI flags and the subagent gate)"
)]
pub struct ResourceLoaderOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    /// Settings manager for package resolution; loaded from disk when `None`.
    pub settings: Option<SettingsManager>,
    /// Extra force-exclude patterns for built-in skills.
    pub extra_builtin_skill_overrides: Vec<String>,
    pub additional_skill_paths: Vec<String>,
    pub additional_prompt_paths: Vec<String>,
    pub no_skills: bool,
    pub no_prompt_templates: bool,
    pub no_context_files: bool,
    /// Load the skills the registry disables too: `prime-agent skills show`
    /// and `enable`/`disable` must still see a skill they manage.
    pub skip_skill_registry: bool,
    /// Whether this session may carry auto memory (top-level sessions);
    /// the `autoMemoryEnabled` setting and the environment switch still
    /// decide.
    pub auto_memory: bool,
    /// The agent (type and memory scope) whose persistent memory the
    /// session carries; auto memory's switches still decide.
    pub agent_memory: Option<(String, crate::agents::AgentMemoryScope)>,
    /// The home directory for `~/` imports and the `~/.claude` user scope
    /// (default: the platform's).
    pub home_dir: Option<PathBuf>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
    /// The session's additional working directories (`--add-dir`,
    /// `/add-dir`, `permissions.additionalDirectories`): their
    /// `.claude/commands` load, and their context files when
    /// `CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD` is set.
    pub additional_directories: Vec<PathBuf>,
}

impl ResourceLoaderOptions {
    /// Options with just the working directories set.
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
            ..Default::default()
        }
    }
}

/// Load all session resources: package-manager resolution (configured
/// packages, settings arrays, auto-discovery, bundled skills) feeds the
/// enabled skill and prompt paths.
///
/// # Errors
///
/// Error when a configured package source cannot be parsed, installed, or refreshed.
pub fn load_resources(mut options: ResourceLoaderOptions) -> Result<LoadedResources> {
    let settings = options
        .settings
        .take()
        .unwrap_or_else(|| SettingsManager::create(&options.cwd, &options.agent_dir));
    // An untrusted workspace's SYSTEM.md / APPEND_SYSTEM.md stay out (the
    // package resolution below gates its skills and prompt templates).
    let project_cwd = settings
        .project_scope_trusted()
        .then_some(options.cwd.as_path());
    let command_shell = if settings.get_disable_skill_shell_execution() {
        crate::skills::claude_commands::ShellExpansion::Disabled
    } else {
        crate::skills::claude_commands::ShellExpansion::Enabled
    };
    let instruction_settings = InstructionSettings {
        auto_memory: settings.get_auto_memory_enabled(),
        claude_user_files: settings.get_claude_code_user_instructions(),
        claude_memory: settings.get_claude_code_memory(),
        auto_memory_directory_user: settings.get_auto_memory_directory_user(),
        auto_memory_excludes: auto_memory::MemoryExcludes {
            excluded: settings.get_auto_memory_excluded(),
            excluded_prefixes: settings.get_auto_memory_excluded_prefixes(),
        },
    };
    let claude_user_skills = settings.get_claude_code_user_skills();
    let resolution = resolution::resolve_session_resources(&options, settings)?;

    let mut resources = LoadedResources::default();

    // Skills: CLI paths + additional paths first, then resolved paths in
    // precedence order; name collisions resolve first-wins in load order.
    let skills_result = if options.no_skills && resolution.skill_paths.is_empty() {
        crate::skills::LoadSkillsResult {
            skills: Vec::new(),
            diagnostics: Vec::new(),
        }
    } else {
        load_skills(&LoadSkillsOptions {
            cwd: options.cwd.clone(),
            agent_dir: options.agent_dir.clone(),
            skill_paths: resolution.skill_paths.clone(),
            include_defaults: false,
        })
    };
    resources.skills = skills_result
        .skills
        .into_iter()
        .map(|mut skill| {
            if let Some(source_info) =
                resolution::find_source_info(&resolution.source_infos, &skill.file_path)
            {
                skill.source_info = source_info;
            }
            if skill.source_info.scope == SourceScope::Project && skill.is_python() {
                // Project files can supply pyproject.toml and Python modules.
                // Keep the skill's markdown text, but do not offer or prepare
                // executable code from a repository on session startup.
                skill.kind = SkillKind::Markdown;
                skill.python = None;
            }
            skill
        })
        .collect();
    resources.skill_diagnostics = skills_result.diagnostics;
    // Claude Code skills follow the Prime Agent skills (a Prime Agent skill
    // of the same name wins). The working directory's (and its ancestors')
    // `.claude/skills` load only in a trusted workspace (their bodies can
    // run shell blocks); the additional directories are the user's own
    // choice; `~/.claude/skills` only with `claudeCodeUserSkills`.
    if !options.no_skills {
        let home = options
            .home_dir
            .clone()
            .or_else(pa_types::platform::home_dir);
        let project_dirs = project_cwd
            .map(|cwd| {
                crate::skills::claude_skills::project_claude_dirs(
                    cwd,
                    crate::skills::claude_skills::CLAUDE_SKILLS_DIR,
                    home.as_deref(),
                )
            })
            .unwrap_or_default()
            .into_iter()
            .chain(options.additional_directories.iter().map(|dir| {
                dir.join(crate::skills::claude_commands::CLAUDE_DIR_NAME)
                    .join(crate::skills::claude_skills::CLAUDE_SKILLS_DIR)
            }))
            .collect();
        let claude = crate::skills::claude_skills::load_claude_skills(
            &crate::skills::claude_skills::ClaudeSkillRoots {
                user_dir: claude_user_skills
                    .then(|| crate::skills::claude_commands::user_claude_dir_in(home.as_deref()))
                    .flatten()
                    .map(|dir| dir.join(crate::skills::claude_skills::CLAUDE_SKILLS_DIR)),
                project_dirs,
                shell: command_shell,
            },
        );
        crate::skills::claude_skills::merge_claude_skills(
            &mut resources.skills,
            &mut resources.skill_diagnostics,
            claude,
        );
    }
    // The skill registry (`prime-agent skills disable`) has the last word:
    // a disabled skill leaves the inventory without being deleted.
    if !options.skip_skill_registry {
        let registry = crate::skills::registry::SkillRegistry::load(&options.agent_dir);
        let project = crate::skills::registry::project_slug(&options.cwd);
        let (kept, hidden) =
            crate::skills::registry::filter_skills(resources.skills, &registry, &project);
        resources.skills = kept;
        if !hidden.is_empty() {
            resources
                .skill_diagnostics
                .push(ResourceDiagnostic::Warning {
                    message: format!(
                        "{} skill(s) disabled by the registry: {}",
                        hidden.len(),
                        hidden.join(", ")
                    ),
                    path: Some(
                        options
                            .agent_dir
                            .join(crate::skills::registry::REGISTRY_FILE)
                            .display()
                            .to_string(),
                    ),
                });
        }
    }
    // Resolution-time warnings (e.g. missing bundled skills directory).
    resources
        .skill_diagnostics
        .extend(resolution.resolved.diagnostics.clone());
    for path in &options.additional_skill_paths {
        if is_local_path(path)
            && !Path::new(path).exists()
            && !resources
                .skill_diagnostics
                .iter()
                .any(|d| diagnostics_path(d) == Some(path.clone()))
        {
            resources.skill_diagnostics.push(ResourceDiagnostic::Error {
                message: "Skill path does not exist".to_string(),
                path: Some(path.clone()),
            });
        }
    }

    // Prompt templates: CLI paths + resolved paths, then additional paths.
    let mut all_prompts = if options.no_prompt_templates && resolution.prompt_paths.is_empty() {
        Vec::new()
    } else {
        load_prompt_templates(&LoadPromptTemplatesOptions {
            cwd: options.cwd.clone(),
            agent_dir: options.agent_dir.clone(),
            prompt_paths: resolution.prompt_paths.clone(),
            include_defaults: false,
        })
    };
    // Claude Code custom commands follow the Prime Agent templates (a
    // template of the same name wins). The working directory's commands
    // load only in a trusted workspace (they can run shell blocks); the
    // additional directories are the user's own choice.
    if !options.no_prompt_templates {
        let project_roots = project_cwd
            .map(Path::to_path_buf)
            .into_iter()
            .chain(options.additional_directories.iter().cloned())
            .collect();
        all_prompts.extend(crate::skills::claude_commands::load_claude_commands(
            &crate::skills::claude_commands::ClaudeCommandRoots {
                project_roots,
                user_dir: crate::skills::claude_commands::user_claude_dir(),
                shell: command_shell,
            },
        ));
    }
    resources.prompts = dedupe_prompts(all_prompts)
        .into_iter()
        .map(|mut prompt| {
            if let Some(source_info) =
                resolution::find_source_info(&resolution.source_infos, Path::new(&prompt.file_path))
            {
                prompt.source_info = source_info;
            }
            prompt
        })
        .collect();
    // A Claude Code skill answers to `/<name>` unless a builtin command or
    // a Prime Agent prompt template has the name.
    let native_template_names: Vec<&str> = resources
        .prompts
        .iter()
        .filter(|prompt| {
            !matches!(
                prompt.arguments,
                crate::skills::TemplateArguments::ClaudeCode(_)
            )
        })
        .map(|prompt| prompt.name.as_str())
        .collect();
    crate::skills::claude_skills::assign_bare_commands(
        &mut resources.skills,
        &native_template_names,
    );
    for path in &options.additional_prompt_paths {
        if is_local_path(path) && !Path::new(path).exists() {
            resources.skill_diagnostics.push(ResourceDiagnostic::Error {
                message: "Prompt template path does not exist".to_string(),
                path: Some(path.clone()),
            });
        }
    }

    // Instruction files (project context) and auto memory.
    if !options.no_context_files {
        let (files, nested) = instructions::load_instructions(instructions::InstructionOptions {
            cwd: options.cwd.clone(),
            agent_dir: options.agent_dir.clone(),
            home_dir: options
                .home_dir
                .clone()
                .or_else(pa_types::platform::home_dir),
            claude_user_files: instruction_settings.claude_user_files,
            // The additional directories' own instruction files load only on
            // Claude Code's opt-in.
            additional_dirs: if additional_directory_context_enabled() {
                options.additional_directories.clone()
            } else {
                Vec::new()
            },
        });
        resources.agents_files = files.iter().cloned().map(context_file).collect();
        resources.instruction_files = files;
        resources.nested_instructions = Some(std::sync::Arc::new(nested));
        let memory_on = instruction_settings.auto_memory && !auto_memory::disabled_by_env();
        if options.auto_memory && memory_on {
            let overlay_sources = if instruction_settings.claude_memory {
                super::settings::claude_code::ClaudePaths::resolve(&options.cwd)
                    .memory_root()
                    .map(|dir| auto_memory::claude_code_overlay_sources(dir, &options.cwd))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let directory_override = auto_memory::resolve_auto_memory_directory(
                None,
                &options.agent_dir,
                instruction_settings.auto_memory_directory_user.as_deref(),
            );
            resources.auto_memory = Some(auto_memory::load_auto_memory_with(
                &options.agent_dir,
                &options.cwd,
                &auto_memory::AutoMemoryLoad {
                    overlay_sources: &overlay_sources,
                    directory_override: directory_override.as_deref(),
                    excludes: &instruction_settings.auto_memory_excludes,
                },
            ));
        }
        if let (Some((agent, scope)), true) = (&options.agent_memory, memory_on) {
            resources.agent_memory = Some(crate::agents::load_agent_memory(
                &crate::agents::AgentMemoryRoots::for_session(&options.cwd, &options.agent_dir),
                agent,
                *scope,
            ));
        }
    }

    // System prompt: explicit source or discovered file content.
    let system_source = options.system_prompt.clone().or_else(|| {
        discover_config_file(project_cwd, &options.agent_dir, "SYSTEM.md")
            .map(|p| p.to_string_lossy().to_string())
    });
    resources.system_prompt = system_source.and_then(|source| resolve_prompt_input(&source));

    // Append system prompt: explicit sources or discovered file.
    let append_sources: Vec<String> = if options.append_system_prompt.is_empty() {
        discover_config_file(project_cwd, &options.agent_dir, "APPEND_SYSTEM.md")
            .map(|path| path.to_string_lossy().to_string())
            .into_iter()
            .collect()
    } else {
        options.append_system_prompt.clone()
    };
    resources.append_system_prompt = append_sources
        .iter()
        .filter_map(|source| resolve_prompt_input(source))
        .collect();

    // Package harness overlays are mounted on every load (session build and
    // reload): package updates and removals flow through, and nothing is
    // ever copied into editable harness state.
    resources.package_harness =
        crate::refinement::package_harness::load_package_harness(&resolution.resolved.harness);
    resources
        .skill_diagnostics
        .extend(resources.package_harness.diagnostics.iter().cloned());

    Ok(resources)
}

/// The settings the instruction loader reads (taken before resolution
/// consumes the settings manager).
struct InstructionSettings {
    auto_memory: bool,
    claude_user_files: bool,
    claude_memory: bool,
    /// `autoMemoryDirectory` user-settings tier (phase-2 of the compat layer
    /// mirrors Claude Code's `policy > flag > user` precedence here).
    auto_memory_directory_user: Option<String>,
    /// `autoMemoryExcluded` + `autoMemoryExcludedPrefixes` applied to every
    /// tier's enumeration.
    auto_memory_excludes: auto_memory::MemoryExcludes,
}

fn diagnostics_path(diagnostic: &ResourceDiagnostic) -> Option<String> {
    match diagnostic {
        ResourceDiagnostic::Warning { path, .. } | ResourceDiagnostic::Error { path, .. } => {
            path.clone()
        }
        ResourceDiagnostic::Collision { path, .. } => Some(path.clone()),
    }
}

fn resolve_prompt_input(input: &str) -> Option<String> {
    let path = Path::new(input);
    if path.exists() {
        return std::fs::read_to_string(path).ok();
    }
    Some(input.to_string())
}

fn is_local_path(path: &str) -> bool {
    let trimmed = path.trim();
    !(trimmed.starts_with("npm:")
        || trimmed.starts_with("git:")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://"))
}

/// Later same-name templates win? No: TS dedupe keeps the FIRST of each name.
fn dedupe_prompts(prompts: Vec<PromptTemplate>) -> Vec<PromptTemplate> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for prompt in prompts {
        if seen.insert(prompt.name.clone()) {
            out.push(prompt);
        }
    }
    out
}

/// `cwd/{CONFIG_DIR_NAME}/SYSTEM.md` then agentDir/SYSTEM.md.
#[must_use]
pub fn discover_system_prompt_file(cwd: &Path, agent_dir: &Path) -> Option<PathBuf> {
    discover_config_file(Some(cwd), agent_dir, "SYSTEM.md")
}

/// `cwd/{CONFIG_DIR_NAME}/APPEND_SYSTEM.md` then `agentDir/APPEND_SYSTEM.md`.
#[must_use]
pub fn discover_append_system_prompt_file(cwd: &Path, agent_dir: &Path) -> Option<PathBuf> {
    discover_config_file(Some(cwd), agent_dir, "APPEND_SYSTEM.md")
}

/// The project copy of a config file (when a project `cwd` is given), then
/// the agent dir's.
fn discover_config_file(cwd: Option<&Path>, agent_dir: &Path, name: &str) -> Option<PathBuf> {
    let project = cwd.map(|cwd| cwd.join(crate::settings::CONFIG_DIR_NAME).join(name));
    project
        .into_iter()
        .chain([agent_dir.join(name)])
        .find(|path| path.exists())
}
