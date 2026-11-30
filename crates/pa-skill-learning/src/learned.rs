//! The `learned-skill` refinement kind: validation, storage and the
//! refiner's guidance.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use pa_core::refinement::extension::{ExtensionContext, ExtensionEdit, RefinementExtension};
use pa_core::skills::claude_skills::{
    CLAUDE_SKILLS_DIR,
    ClaudeSkillRoots,
    SKILL_FILE,
    load_claude_skills,
    project_claude_dirs,
};
use pa_core::skills::frontmatter::parse_frontmatter;
use pa_core::skills::{LoadSkillsOptions, MAX_DESCRIPTION_LENGTH, MAX_NAME_LENGTH, load_skills};
use serde_json::Value;

/// The edit kind.
pub const LEARNED_SKILL_KIND: &str = "learned-skill";

/// The `created_by` frontmatter value that marks a skill this crate wrote.
const CREATED_BY_AGENT: &str = "agent";

/// A skill body past this is a document, not a procedure.
const MAX_BODY_BYTES: usize = 24_000;

/// At most this many existing learned skills are listed to the refiner.
const MAX_LISTED: usize = 40;

/// A listed skill's description is cut to this many characters.
const LISTED_DESCRIPTION_CHARS: usize = 160;

const GUIDANCE: &str = "a reusable PROCEDURE or standing rule for a class of task, written as a Markdown skill the \
agent can load in later sessions. Propose one when the trajectory shows work that took trial and error, a \
non-trivial workflow worth repeating, or the user correcting HOW a recurring kind of task should be done or \
stating a preference about it. When an existing learned skill covers the topic, update it by reusing its `id`: \
keep what still holds, strengthen or extend its rules instead of repeating them. Do NOT record environment or tool \
failures, a narrative of this one task, facts a memory or AGENTS.md already holds, or anything cheaply re-derivable \
from the code. `id` is the skill name (lowercase letters, digits and single hyphens, at most 64 characters); \
`title` is the skill's description, ONE line that says when to load it (\"Use when ...\"); `content` is the skill body \
in Markdown with NO frontmatter: numbered steps or rules, the user's stated preferences in their own terms, and a \
short why when it is not obvious. Only skills created by this kind can be updated; a hand-written skill, a pinned \
one, or a name another skill already uses is refused. A new or changed skill loads in new sessions.";

/// What the automatic review gate is told, so a skill-worthy turn reaches
/// the refiner instead of being scored as one-off.
const REVIEW_HINT: &str = "a reusable procedure becomes a learned skill. Skill evidence: work that took trial and \
error before it succeeded, a multi-step workflow the agent will meet again, or the user correcting HOW a recurring \
kind of task should be done or stating a standing preference about it. Be active: such evidence clears the bar on its \
own, even when the rest of the trajectory is one-off, so return shouldRefine=true and say in `instructions` which \
procedure or correction to capture as a `learned-skill` edit (and which existing learned skill to update, when one \
covers it). Environment or tool failures, a narrative of the task, and plain facts are not skill evidence.";

/// The `learned-skill` refinement kind.
#[derive(Debug, Default, Clone, Copy)]
pub struct LearnedSkills;

impl LearnedSkills {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

fn agent_dir(context: &ExtensionContext) -> Result<&Path, String> {
    context
        .agent_dir
        .as_deref()
        .ok_or_else(|| "the session has no agent directory to store skills in".to_string())
}

/// `<agent dir>/skills/<name>`; `name` must be a skill name, so no path
/// component can leave the skills directory.
fn skill_dir(agent_dir: &Path, name: &str) -> Result<PathBuf, String> {
    let valid = name.len() <= MAX_NAME_LENGTH
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        });
    if valid {
        // pa: allow-rule pa-unvalidated-name-path-join -- `valid` above is the skill-name charset check
        Ok(agent_dir.join("skills").join(name))
    } else {
        Err(format!(
            "`{name}` is not a skill name: lowercase letters, digits and single hyphens, at most {MAX_NAME_LENGTH} characters"
        ))
    }
}

/// The frontmatter of the `SKILL.md` at `path`; `None` when there is no such file.
fn read_frontmatter(path: &Path) -> Result<Option<Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(parse_frontmatter(&text).0)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

/// Whether this crate may change the skill: it wrote it and nobody pinned it.
fn is_agent_owned(frontmatter: &Value) -> bool {
    frontmatter.get("created_by").and_then(Value::as_str) == Some(CREATED_BY_AGENT)
        && frontmatter.get("pinned").and_then(Value::as_bool) != Some(true)
}

/// Whether a skill of this name is loaded from anywhere the session reads
/// skills (the agent directory, the project, Claude's user and project
/// skill directories).
fn name_in_use(name: &str, agent_dir: &Path, context: &ExtensionContext) -> bool {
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
    loaded
        .skills
        .iter()
        .chain(&claude.skills)
        .any(|skill| skill.name == name)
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
        let mut text = GUIDANCE.to_string();
        if learned.is_empty() {
            text.push_str(" No learned skills exist yet.");
        } else {
            text.push_str(" Existing learned skills (reuse an `id` to update that skill):");
            for (name, description) in &learned {
                let _ = write!(text, "\n  - {name}: {description}");
            }
        }
        text
    }

    fn validate(&self, edit: &ExtensionEdit, context: &ExtensionContext) -> Result<(), String> {
        let agent_dir = agent_dir(context)?;
        let name = edit.id.as_deref().unwrap_or_default();
        let dir = skill_dir(agent_dir, name)?;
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
        match read_frontmatter(&dir.join(SKILL_FILE))? {
            Some(existing) if is_agent_owned(&existing) => Ok(()),
            Some(_) => Err(format!(
                "skill `{name}` was not created by a refinement or is pinned: only learned skills are changed"
            )),
            None if name_in_use(name, agent_dir, context) => {
                Err(format!("a skill named `{name}` already exists"))
            }
            None => Ok(()),
        }
    }

    fn apply(&self, edit: &ExtensionEdit, context: &ExtensionContext) -> Result<String, String> {
        let agent_dir = agent_dir(context)?;
        let name = edit.id.as_deref().unwrap_or_default();
        let dir = skill_dir(agent_dir, name)?;
        let file = dir.join(SKILL_FILE);
        let now = pa_core::session::manager::format_iso_now();
        let created_at = read_frontmatter(&file)?
            .as_ref()
            .and_then(|existing| existing.get("created_at"))
            .and_then(Value::as_str)
            .map_or_else(|| now.clone(), str::to_string);
        let quoted = |text: &str| Value::String(text.to_string());
        let text = format!(
            "---\nname: {name}\ndescription: {}\ncreated_by: {CREATED_BY_AGENT}\ncreated_at: {}\nupdated_at: {}\nrefinement: {}\n---\n\n{}\n",
            quoted(edit.title.as_deref().unwrap_or_default().trim()),
            quoted(&created_at),
            quoted(&now),
            quoted(&context.proposal_id),
            edit.content.trim(),
        );
        let io = |error: std::io::Error| format!("{}: {error}", file.display());
        std::fs::create_dir_all(&dir).map_err(io)?;
        if file.exists() {
            std::fs::copy(&file, dir.join(format!("{SKILL_FILE}.prev"))).map_err(io)?;
        }
        let staged = dir.join(format!("{SKILL_FILE}.tmp"));
        std::fs::write(&staged, text).map_err(io)?;
        std::fs::rename(&staged, &file).map_err(io)?;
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
        }
    }

    fn skill_edit(id: &str, description: &str, body: &str) -> ExtensionEdit {
        ExtensionEdit {
            kind: LEARNED_SKILL_KIND.to_string(),
            id: Some(id.to_string()),
            title: Some(description.to_string()),
            content: body.to_string(),
            reason: None,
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
    fn an_update_keeps_created_at_and_backs_up_the_previous_text() {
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
        let backup = path.with_file_name(format!("{SKILL_FILE}.prev"));
        assert_eq!(std::fs::read_to_string(backup).expect("backup"), before);
    }

    #[test]
    fn hand_written_and_pinned_skills_are_never_changed() {
        let env = env();
        let skills = env.agent_dir.join("skills");
        write_skill(&skills, "hand-written", "description: Mine\n");
        write_skill(
            &skills,
            "pinned",
            "description: Kept\ncreated_by: agent\npinned: true\n",
        );
        for name in ["hand-written", "pinned"] {
            let refused = store(&env, &skill_edit(name, "Use when x", "Body"));
            assert!(refused.is_err(), "{name} must be refused");
        }
        let kept =
            std::fs::read_to_string(skills.join("hand-written").join(SKILL_FILE)).expect("file");
        assert!(kept.contains("description: Mine"));
    }

    #[test]
    fn a_name_another_skill_already_uses_is_refused() {
        let env = env();
        write_skill(
            &env.cwd.join(".claude").join("skills"),
            "taken",
            "description: Project skill\n",
        );
        let refused = store(&env, &skill_edit("taken", "Use when x", "Body")).expect_err("refused");
        assert!(refused.contains("already exists"), "{refused}");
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
    fn the_refiner_is_told_about_learned_skills_only() {
        let env = env();
        let skills = env.agent_dir.join("skills");
        assert!(
            LearnedSkills
                .guidance_in(Some(&env.agent_dir))
                .ends_with("No learned skills exist yet.")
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
