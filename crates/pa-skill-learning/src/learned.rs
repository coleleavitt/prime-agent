//! The `learned-skill` refinement kind: validation, storage and the
//! refiner's guidance.
//!
//! A skill this kind created (`created_by: agent`) is saved directly; a
//! skill the user wrote gets the change as a proposal they review
//! (`prime-agent proposals`); a pinned or bundled skill is never changed.
//! Every save goes through [`pa_core::definitions::save`], so each text is
//! scanned and kept as a version.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use pa_core::definitions::{self, DefinitionKind, proposals};
use pa_core::refinement::HarnessScope;
use pa_core::refinement::extension::{
    ExtensionContext,
    ExtensionEdit,
    ExtensionTarget,
    PROPOSED_PREFIX,
    RefinementExtension,
};
use pa_core::skills::claude_skills::{
    CLAUDE_SKILLS_DIR,
    ClaudeSkillRoots,
    SKILL_FILE,
    load_claude_skills,
    project_claude_dirs,
};
use pa_core::skills::frontmatter::parse_frontmatter;
use pa_core::skills::{
    LoadSkillsOptions,
    MAX_DESCRIPTION_LENGTH,
    MAX_NAME_LENGTH,
    Skill,
    load_skills,
};
use serde_json::Value;

/// The edit kind.
pub const LEARNED_SKILL_KIND: &str = "learned-skill";

/// The `created_by` frontmatter value that marks a skill this crate wrote.
const CREATED_BY_AGENT: &str = "agent";

/// A skill body past this is a document, not a procedure.
const MAX_BODY_BYTES: usize = 24_000;

/// At most this many existing learned skills are listed to the refiner.
const MAX_LISTED: usize = 40;

/// At most this many of the user's own skills are named to the refiner.
const MAX_USER_LISTED: usize = 80;

/// A listed skill's description is cut to this many characters.
const LISTED_DESCRIPTION_CHARS: usize = 160;

const GUIDANCE: &str = "a reusable PROCEDURE or standing rule for a class of task, written as a Markdown skill the \
agent can load in later sessions. Propose one only for a kind of task likely to come up again: a non-trivial \
workflow that took trial and error to get right and would otherwise be rediscovered, or the user correcting HOW a \
recurring kind of task should be done or stating a preference about it. When an existing skill covers the topic, \
update it by reusing its `id` rather than adding a second skill on the same topic: keep what still holds, \
strengthen or extend its rules instead of repeating them. A learned skill (listed below) is updated \
directly. A skill the user wrote (named below) can be improved too when the trajectory shows it missing something \
or the user corrected it: the change becomes a proposal the user reviews before it is saved, so send the WHOLE new \
body. Do NOT record a task done once, environment or tool failures, a narrative of this one task, generic advice a \
capable model already follows, version pins or commit hashes that will go stale, facts a memory or AGENTS.md \
already holds, or anything cheaply re-derivable from the code. `id` is the skill name (lowercase letters, digits and single \
hyphens, at most 64 characters); `title` is the skill's description, ONE line that says when to load it (\"Use when \
...\"); `content` is the skill body in Markdown with NO frontmatter: numbered steps or rules, the user's stated \
preferences in their own terms, and a short why when it is not obvious. A pinned skill or one that ships with Prime \
Agent is never changed. A new or changed skill loads in new sessions.";

/// What the automatic review gate is told about learned skills.
const REVIEW_HINT: &str = "a reusable procedure. Skill evidence is a multi-step workflow for a kind of task the user \
does repeatedly, which took trial and error to get right and would otherwise be rediscovered, or the user correcting \
HOW a recurring kind of task should be done or stating a standing preference about it (a correction to one of the \
user's own skills becomes a proposal they review). A task done once, environment or tool failures, a narrative of the \
task, generic advice, and plain facts are not skill evidence, and trial and error on a one-off task does not make it \
reusable. When the review approves a skill, its `instructions` can name the procedure or correction and the existing \
skill that covers it, if one does.";

/// The `learned-skill` refinement kind.
#[derive(Debug, Default, Clone, Copy)]
pub struct LearnedSkills;

impl LearnedSkills {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

/// Where an edit lands.
enum Target {
    /// No skill has the name: a new learned skill at this path.
    New(PathBuf),
    /// A skill this crate created: saved directly.
    Learned(PathBuf),
    /// A skill the user wrote: the change becomes a proposal.
    Users(PathBuf),
}

pub(crate) fn agent_dir(context: &ExtensionContext) -> Result<&Path, String> {
    context
        .agent_dir
        .as_deref()
        .ok_or_else(|| "the session has no agent directory to store skills in".to_string())
}

/// Refuses a local refinement: a `noun` lives in the agent directory, where
/// every session reads it.
pub(crate) fn require_global_refinement(
    context: &ExtensionContext,
    noun: &str,
) -> Result<(), String> {
    match context.scope {
        HarnessScope::Global => Ok(()),
        HarnessScope::Local => Err(format!(
            "a {noun} is stored for every session, and this refinement is local to the session; \
             only a global refinement writes one"
        )),
    }
}

/// Whether `name` is a definition name: lowercase letters, digits and
/// single hyphens, at most [`MAX_NAME_LENGTH`] characters.
pub(crate) fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_LENGTH
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

/// `<agent dir>/skills/<name>`; `name` must be a skill name, so no path
/// component can leave the skills directory.
fn skill_dir(agent_dir: &Path, name: &str) -> Result<PathBuf, String> {
    if valid_name(name) {
        // pa: allow-rule pa-unvalidated-name-path-join -- `valid_name` above is the skill-name charset check
        Ok(agent_dir.join("skills").join(name))
    } else {
        Err(format!(
            "`{name}` is not a skill name: lowercase letters, digits and single hyphens, at most {MAX_NAME_LENGTH} characters"
        ))
    }
}

/// The frontmatter of the file at `path`; `None` when there is no such file.
pub(crate) fn read_frontmatter(path: &Path) -> Result<Option<Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(parse_frontmatter(&text).0)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

pub(crate) fn created_by_agent(frontmatter: &Value) -> bool {
    frontmatter.get("created_by").and_then(Value::as_str) == Some(CREATED_BY_AGENT)
}

pub(crate) fn pinned(frontmatter: &Value) -> bool {
    frontmatter.get("pinned").and_then(Value::as_bool) == Some(true)
}

/// Whether this crate may change the skill directly: it wrote it and nobody
/// pinned it.
fn is_agent_owned(frontmatter: &Value) -> bool {
    created_by_agent(frontmatter) && !pinned(frontmatter)
}

/// Every skill the session reads, from anywhere it reads skills (the agent
/// directory, the project, Claude's user and project skill directories).
fn session_skills(agent_dir: &Path, context: &ExtensionContext) -> Vec<Skill> {
    let home = pa_types::platform::home_dir();
    let loaded = load_skills(&LoadSkillsOptions {
        cwd: context.cwd.clone(),
        agent_dir: agent_dir.to_path_buf(),
        skill_paths: Vec::new(),
        include_defaults: true,
    });
    let claude = load_claude_skills(&ClaudeSkillRoots {
        user_dir: home
            .as_ref()
            .map(|home| home.join(".claude").join(CLAUDE_SKILLS_DIR)),
        project_dirs: project_claude_dirs(&context.cwd, CLAUDE_SKILLS_DIR, home.as_deref()),
        ..ClaudeSkillRoots::default()
    });
    loaded.skills.into_iter().chain(claude.skills).collect()
}

/// Where an edit of `name` lands.
fn target(name: &str, agent_dir: &Path, context: &ExtensionContext) -> Result<Target, String> {
    let own = skill_dir(agent_dir, name)?.join(SKILL_FILE);
    let path = if own.exists() {
        own
    } else {
        match session_skills(agent_dir, context)
            .into_iter()
            .find(|skill| skill.name == name)
        {
            Some(skill) => skill.file_path,
            None => return Ok(Target::New(own)),
        }
    };
    if path.starts_with(agent_dir.join("runtime")) {
        return Err(format!(
            "skill `{name}` ships with Prime Agent and is never changed"
        ));
    }
    let frontmatter = read_frontmatter(&path)?.unwrap_or(Value::Null);
    if pinned(&frontmatter) {
        return Err(format!("skill `{name}` is pinned and is never changed"));
    }
    Ok(if created_by_agent(&frontmatter) {
        Target::Learned(path)
    } else {
        Target::Users(path)
    })
}

impl RefinementExtension for LearnedSkills {
    fn kind(&self) -> &'static str {
        LEARNED_SKILL_KIND
    }

    fn guidance(&self) -> String {
        GUIDANCE.to_string()
    }

    fn review_hint(&self) -> Option<String> {
        Some(REVIEW_HINT.to_string())
    }

    fn guidance_in(&self, agent_dir: Option<&Path>) -> String {
        let learned: Vec<(String, String)> = agent_dir.map_or_else(Vec::new, |dir| {
            let mut names: Vec<String> = std::fs::read_dir(dir.join("skills"))
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .collect();
            names.sort();
            names
                .into_iter()
                .filter_map(|name| {
                    let file = skill_dir(dir, &name).ok()?.join(SKILL_FILE);
                    let frontmatter = read_frontmatter(&file).ok()??;
                    let description = frontmatter
                        .get("description")
                        .and_then(Value::as_str)?
                        .chars()
                        .take(LISTED_DESCRIPTION_CHARS)
                        .collect();
                    is_agent_owned(&frontmatter).then_some((name, description))
                })
                .take(MAX_LISTED)
                .collect()
        });
        let users: Vec<String> = agent_dir.map_or_else(Vec::new, |dir| {
            let home = pa_types::platform::home_dir();
            let claude = load_claude_skills(&ClaudeSkillRoots {
                user_dir: home
                    .as_ref()
                    .map(|home| home.join(".claude").join(CLAUDE_SKILLS_DIR)),
                ..ClaudeSkillRoots::default()
            });
            let own = load_skills(&LoadSkillsOptions {
                cwd: dir.to_path_buf(),
                agent_dir: dir.to_path_buf(),
                skill_paths: Vec::new(),
                include_defaults: true,
            });
            let mut names: Vec<String> = own
                .skills
                .into_iter()
                .chain(claude.skills)
                .filter(|skill| !skill.file_path.starts_with(dir.join("runtime")))
                .filter(|skill| {
                    read_frontmatter(&skill.file_path)
                        .ok()
                        .flatten()
                        .is_some_and(|frontmatter| {
                            !created_by_agent(&frontmatter) && !pinned(&frontmatter)
                        })
                })
                .map(|skill| skill.name)
                .collect();
            names.sort();
            names.dedup();
            names.truncate(MAX_USER_LISTED);
            names
        });
        let mut text = GUIDANCE.to_string();
        if learned.is_empty() {
            text.push_str(" No learned skills exist yet.");
        } else {
            text.push_str(" Existing learned skills (reuse an `id` to update that skill):");
            for (name, description) in &learned {
                let _ = write!(text, "\n  - {name}: {description}");
            }
        }
        if !users.is_empty() {
            let _ = write!(
                text,
                "\n  The user's own skills (an update to one is proposed for review): {}",
                users.join(", ")
            );
        }
        text
    }

    fn validate(
        &self,
        edit: &ExtensionEdit,
        context: &ExtensionContext,
    ) -> Result<ExtensionTarget, String> {
        require_global_refinement(context, "learned skill")?;
        let agent_dir = agent_dir(context)?;
        let name = edit.id.as_deref().unwrap_or_default();
        skill_dir(agent_dir, name)?;
        let description = edit.title.as_deref().unwrap_or_default().trim();
        if description.is_empty() || description.contains('\n') {
            return Err("the title is the skill's description: one non-empty line".to_string());
        }
        if description.chars().count() > MAX_DESCRIPTION_LENGTH {
            return Err(format!(
                "the description is longer than {MAX_DESCRIPTION_LENGTH} characters"
            ));
        }
        let body = edit.content.trim();
        if body.is_empty() {
            return Err("a skill needs a body".to_string());
        }
        if body.len() > MAX_BODY_BYTES {
            return Err(format!("the body is longer than {MAX_BODY_BYTES} bytes"));
        }
        if body.starts_with("---") {
            return Err(
                "the body holds no frontmatter: the name and description are written for you"
                    .to_string(),
            );
        }
        target(name, agent_dir, context).map(|target| match target {
            Target::New(_) => ExtensionTarget::New,
            Target::Learned(_) => ExtensionTarget::Owned,
            Target::Users(_) => ExtensionTarget::Foreign,
        })
    }

    fn apply(&self, edit: &ExtensionEdit, context: &ExtensionContext) -> Result<String, String> {
        let agent_dir = agent_dir(context)?;
        let name = edit.id.as_deref().unwrap_or_default();
        let description = edit.title.as_deref().unwrap_or_default().trim();
        let source = format!("refinement:{}", context.proposal_id);
        let file = match target(name, agent_dir, context)? {
            Target::Users(path) => {
                let current = std::fs::read_to_string(&path)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                let text = definitions::with_body(&current, Some(description), &edit.content);
                let proposal = proposals::create(
                    agent_dir,
                    DefinitionKind::Skill,
                    name,
                    &path,
                    &text,
                    edit.reason.as_deref(),
                    &source,
                )
                .map_err(|error| error.to_string())?;
                return Ok(format!("{PROPOSED_PREFIX}{}", proposal.id));
            }
            Target::New(path) | Target::Learned(path) => path,
        };
        let now = pa_core::session::manager::format_iso_now();
        let created_at = read_frontmatter(&file)?
            .as_ref()
            .and_then(|existing| existing.get("created_at"))
            .and_then(Value::as_str)
            .map_or_else(|| now.clone(), str::to_string);
        let quoted = |text: &str| Value::String(text.to_string());
        let text = format!(
            "---\nname: {name}\ndescription: {}\ncreated_by: {CREATED_BY_AGENT}\ncreated_at: {}\nupdated_at: {}\nrefinement: {}\n---\n\n{}\n",
            quoted(description),
            quoted(&created_at),
            quoted(&now),
            quoted(&context.proposal_id),
            edit.content.trim(),
        );
        definitions::save(
            agent_dir,
            DefinitionKind::Skill,
            name,
            &file,
            &text,
            &source,
            edit.reason.as_deref(),
        )
        .map_err(|error| error.to_string())?;
        Ok(file.display().to_string())
    }
}

#[cfg(test)]
mod tests {
    use pa_core::refinement::extension::{
        apply_extension_edits,
        extension_kind,
        register_refinement_extension,
        take_extension_edits,
        validate_extension_edits,
    };
    use pa_core::refinement::planner::parse_proposal;
    use tempfile::TempDir;

    use super::*;

    struct Env {
        _dir: TempDir,
        agent_dir: PathBuf,
        cwd: PathBuf,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().join("agent");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::create_dir_all(&cwd).expect("cwd");
        Env {
            _dir: dir,
            agent_dir,
            cwd,
        }
    }

    fn context(env: &Env) -> ExtensionContext {
        ExtensionContext {
            cwd: env.cwd.clone(),
            agent_dir: Some(env.agent_dir.clone()),
            proposal_id: "refine_test".to_string(),
            scope: HarnessScope::Global,
        }
    }

    fn skill_edit(id: &str, description: &str, body: &str) -> ExtensionEdit {
        ExtensionEdit {
            kind: LEARNED_SKILL_KIND.to_string(),
            id: Some(id.to_string()),
            title: Some(description.to_string()),
            content: body.to_string(),
            reason: None,
            planned_target: None,
        }
    }

    fn write_skill(root: &Path, name: &str, frontmatter: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("skill dir");
        std::fs::write(
            dir.join(SKILL_FILE),
            format!("---\nname: {name}\n{frontmatter}---\n\nBody\n"),
        )
        .expect("skill file");
    }

    fn store(env: &Env, edit: &ExtensionEdit) -> Result<String, String> {
        let context = context(env);
        LearnedSkills.validate(edit, &context)?;
        LearnedSkills.apply(edit, &context)
    }

    #[test]
    fn a_created_skill_is_written_and_loads_as_a_skill() {
        let env = env();
        let edit = skill_edit(
            "shell-one-liners",
            "Use when the user asks for a shell one-liner",
            "1. Reply with one fenced bash block.\n2. Use `fd`, never `find`.",
        );
        let path = store(&env, &edit).expect("stored");
        let text = std::fs::read_to_string(&path).expect("skill file");
        let (frontmatter, body) = parse_frontmatter(&text);
        assert_eq!(frontmatter["name"], "shell-one-liners");
        assert_eq!(frontmatter["created_by"], CREATED_BY_AGENT);
        assert_eq!(frontmatter["refinement"], "refine_test");
        assert!(body.starts_with("1. Reply with one fenced bash block."));

        let loaded = load_skills(&LoadSkillsOptions {
            cwd: env.cwd.clone(),
            agent_dir: env.agent_dir.clone(),
            skill_paths: Vec::new(),
            include_defaults: true,
        });
        let skill = loaded
            .skills
            .iter()
            .find(|skill| skill.name == "shell-one-liners")
            .expect("the session loads the learned skill");
        assert_eq!(
            skill.description,
            "Use when the user asks for a shell one-liner"
        );
    }

    #[test]
    fn an_update_keeps_created_at_and_records_the_previous_text_as_a_version() {
        let env = env();
        let first = skill_edit("deploys", "Use when deploying", "1. Build.");
        let path = PathBuf::from(store(&env, &first).expect("created"));
        let before = std::fs::read_to_string(&path).expect("first text");
        let created_at = parse_frontmatter(&before).0["created_at"].clone();

        let second = skill_edit(
            "deploys",
            "Use when deploying a release",
            "1. Build.\n2. Tag.",
        );
        store(&env, &second).expect("updated");
        let after = std::fs::read_to_string(&path).expect("second text");
        let (frontmatter, body) = parse_frontmatter(&after);
        assert_eq!(frontmatter["created_at"], created_at);
        assert_eq!(frontmatter["description"], "Use when deploying a release");
        assert!(body.ends_with("2. Tag."));
        let versions = pa_core::definitions::history::versions(
            &env.agent_dir,
            DefinitionKind::Skill,
            "deploys",
        );
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].text, before);
        assert!(versions[1].source.starts_with("refinement:"));
    }

    #[test]
    fn a_hand_written_skill_gets_a_proposal_and_a_pinned_one_is_refused() {
        let env = env();
        let skills = env.agent_dir.join("skills");
        write_skill(
            &skills,
            "hand-written",
            "description: Mine\nallowed-tools: Bash\n",
        );
        write_skill(
            &skills,
            "pinned",
            "description: Kept\ncreated_by: agent\npinned: true\n",
        );
        let refused =
            store(&env, &skill_edit("pinned", "Use when x", "Body")).expect_err("refused");
        assert!(refused.contains("pinned"), "{refused}");

        let location = store(
            &env,
            &skill_edit("hand-written", "Use when mine", "1. Better."),
        )
        .expect("proposed");
        let id = location
            .strip_prefix(PROPOSED_PREFIX)
            .expect("a proposal, not a write");
        let kept =
            std::fs::read_to_string(skills.join("hand-written").join(SKILL_FILE)).expect("file");
        assert!(kept.contains("description: Mine") && kept.contains("Body"));
        let proposal = proposals::get(&env.agent_dir, id).expect("pending");
        assert!(
            proposal.text.contains("allowed-tools: Bash"),
            "the user's settings are kept"
        );
        assert!(proposal.text.contains("1. Better."));
        assert!(proposal.source.starts_with("refinement:"));
    }

    #[test]
    fn a_project_skill_of_the_same_name_gets_a_proposal_not_a_duplicate() {
        let env = env();
        let project = env.cwd.join(".claude").join("skills");
        write_skill(&project, "taken", "description: Project skill\n");
        let location =
            store(&env, &skill_edit("taken", "Use when x", "New body")).expect("proposed");
        assert!(location.starts_with(PROPOSED_PREFIX));
        assert!(!env.agent_dir.join("skills").join("taken").exists());
        assert_eq!(
            proposals::list(&env.agent_dir)[0].path,
            project.join("taken").join(SKILL_FILE)
        );
    }

    #[test]
    fn a_local_refinement_refuses_a_learned_skill_with_a_reason() {
        register_refinement_extension(std::sync::Arc::new(LearnedSkills::new()));
        let env = env();
        let context = ExtensionContext {
            scope: HarnessScope::Local,
            ..context(&env)
        };
        let edit = skill_edit("deploys", "Use when deploying", "1. Build.");
        let refused = LearnedSkills
            .validate(&edit, &context)
            .expect_err("a local run writes no learned skill");
        assert!(refused.contains("local"), "{refused}");

        let reply = serde_json::json!({
            "summary": "s", "rationale": "r", "expectedOutcome": "o",
            "edits": [{
                "action": "create",
                "kind": LEARNED_SKILL_KIND,
                "id": "deploys",
                "title": "Use when deploying",
                "content": "1. Build.",
            }],
        })
        .to_string();
        let mut proposal = parse_proposal(&reply).expect("proposal");
        let records = validate_extension_edits(&mut proposal, &context);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["applied"], false);
        assert_eq!(records[0]["error"], refused.as_str());
        assert!(proposal.edits.is_empty());
        assert!(!env.agent_dir.join("skills").exists());
    }

    #[test]
    fn malformed_edits_are_refused_before_anything_is_written() {
        let env = env();
        let long_name = "a".repeat(MAX_NAME_LENGTH + 1);
        let long_description = "d".repeat(MAX_DESCRIPTION_LENGTH + 1);
        let cases = [
            ("../escape", "Use when x", "Body"),
            ("Bad Name", "Use when x", "Body"),
            ("double--hyphen", "Use when x", "Body"),
            ("", "Use when x", "Body"),
            (long_name.as_str(), "Use when x", "Body"),
            ("ok", "", "Body"),
            ("ok", "two\nlines", "Body"),
            ("ok", long_description.as_str(), "Body"),
            ("ok", "Use when x", "   "),
            ("ok", "Use when x", "---\nname: other\n---\nBody"),
        ];
        for (id, description, body) in cases {
            let edit = skill_edit(id, description, body);
            assert!(
                store(&env, &edit).is_err(),
                "{id:?} {description:?} {body:?}"
            );
        }
        assert!(!env.agent_dir.join("skills").exists());
    }

    #[test]
    fn the_refiner_is_told_which_skills_are_learned_and_which_are_the_users() {
        let env = env();
        let skills = env.agent_dir.join("skills");
        assert!(
            LearnedSkills
                .guidance_in(Some(&env.agent_dir))
                .contains("No learned skills exist yet.")
        );
        write_skill(&skills, "hand-written", "description: Not learned\n");
        store(
            &env,
            &skill_edit("learned-one", "Use when learning", "Body"),
        )
        .expect("stored");
        let guidance = LearnedSkills.guidance_in(Some(&env.agent_dir));
        assert!(
            guidance.contains("- learned-one: Use when learning"),
            "{guidance}"
        );
        assert!(!guidance.contains("- hand-written"), "{guidance}");
        let users = guidance
            .split("The user's own skills (an update to one is proposed for review): ")
            .nth(1)
            .expect("the user's skills are named");
        assert!(
            users.split(", ").any(|name| name.trim() == "hand-written"),
            "{guidance}"
        );
        assert_eq!(
            LearnedSkills.guidance_in(None),
            LearnedSkills.guidance_in(None)
        );
    }

    #[test]
    fn a_proposal_edit_travels_the_extension_seam_into_a_skill() {
        register_refinement_extension(std::sync::Arc::new(LearnedSkills::new()));
        let env = env();
        let context = context(&env);
        let reply = serde_json::json!({
            "summary": "s",
            "rationale": "r",
            "expectedOutcome": "o",
            "edits": [{
                "action": "create",
                "kind": LEARNED_SKILL_KIND,
                "id": "release-notes",
                "title": "Use when writing release notes",
                "content": "1. Group by user-facing change.",
            }, {
                "action": "create",
                "kind": LEARNED_SKILL_KIND,
                "id": "Not A Name",
                "title": "Use when x",
                "content": "Body",
            }],
        })
        .to_string();
        let mut proposal = parse_proposal(&reply).expect("proposal");
        assert!(
            proposal
                .edits
                .iter()
                .all(|edit| extension_kind(edit) == Some(LEARNED_SKILL_KIND))
        );

        let refused = validate_extension_edits(&mut proposal, &context);
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0]["applied"], false);

        let edits = take_extension_edits(&mut proposal);
        let records = apply_extension_edits(&edits, &context);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["applied"], true);
        assert!(
            env.agent_dir
                .join("skills")
                .join("release-notes")
                .join(SKILL_FILE)
                .is_file()
        );
    }
}
