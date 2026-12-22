//! The `teammate` refinement kind: named agents (`rlm.spawn(agent=name)`)
//! the refiner creates and improves, stored as Claude Code agent definition
//! files — the same files `prime-agent teammates` manages and every session
//! can spawn by name. It takes over the native `subagent` kind, whose specs
//! were prompt notes nothing could spawn.
//!
//! A teammate this kind created (`created_by: agent`) is saved directly; a
//! teammate the user wrote gets the change as a proposal they review; a
//! pinned or built-in one is never changed.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use pa_core::agents::{AgentSearch, AgentSource, discover_agents};
use pa_core::definitions::{self, DefinitionKind, proposals};
use pa_core::refinement::extension::{
    ExtensionContext,
    ExtensionEdit,
    ExtensionTarget,
    PROPOSED_PREFIX,
    RefinementExtension,
};
use pa_core::skills::MAX_DESCRIPTION_LENGTH;
use serde_json::Value;

use crate::learned::{
    agent_dir,
    created_by_agent,
    pinned,
    read_frontmatter,
    require_global_refinement,
    valid_name,
};

/// The edit kind.
pub const TEAMMATE_KIND: &str = "teammate";

/// Instructions past this are a manual, not a role.
const MAX_BODY_BYTES: usize = 24_000;

/// At most this many teammates are listed to the refiner.
const MAX_LISTED: usize = 40;

const LISTED_DESCRIPTION_CHARS: usize = 140;

const GUIDANCE: &str = "a TEAMMATE: a named agent with standing instructions that any session spawns with \
`rlm.spawn(task, name=..., agent=\"<id>\")`. Propose one when the trajectory shows a delegation role that recurs \
(the same kind of subagent briefed the same way, more than once), and update an existing teammate (reuse its `id`) \
when its runs show its instructions missing something, or the user corrected how it should work. A teammate this \
kind created is updated directly; a teammate the user wrote gets the change as a proposal they review, so send the \
WHOLE new instructions. `id` is the teammate name (lowercase letters, digits and single hyphens); `title` is ONE line \
saying when to use it (it becomes the agent listing line); `content` is the instructions in Markdown with NO \
frontmatter, written to the teammate in the second person: its job, how to work, what to report back. Do not \
propose a teammate for a one-off task.";

const REVIEW_HINT: &str = "a recurring delegation role. Teammate evidence is the same kind of subagent spawned and \
briefed the same way more than once, or the user correcting how a teammate (a named agent) should work. A subagent \
spawned once for a one-off task is not teammate evidence.";

/// The `teammate` refinement kind.
#[derive(Debug, Default, Clone, Copy)]
pub struct LearnedTeammates;

impl LearnedTeammates {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

enum Target {
    New(PathBuf),
    Learned(PathBuf),
    Users(PathBuf),
}

fn target(name: &str, agent_dir: &Path, context: &ExtensionContext) -> Result<Target, String> {
    if !valid_name(name) {
        return Err(format!(
            "`{name}` is not a teammate name: lowercase letters, digits and single hyphens"
        ));
    }
    let catalog = discover_agents(&AgentSearch::for_session(&context.cwd, agent_dir));
    let Some(agent) = catalog.get(name) else {
        // pa: allow-rule pa-unvalidated-name-path-join -- `valid_name` above is the name charset check
        return Ok(Target::New(
            agent_dir.join("agents").join(format!("{name}.md")),
        ));
    };
    match agent.source {
        AgentSource::BuiltIn => {
            return Err(format!(
                "`{name}` is a built-in teammate and is never changed; propose a new name"
            ));
        }
        AgentSource::CliArg => {
            return Err(format!(
                "`{name}` comes from --agents on the command line, not a file"
            ));
        }
        AgentSource::Project | AgentSource::User => {}
    }
    let frontmatter = read_frontmatter(&agent.path)?.unwrap_or(Value::Null);
    if pinned(&frontmatter) {
        return Err(format!("teammate `{name}` is pinned and is never changed"));
    }
    Ok(if created_by_agent(&frontmatter) {
        Target::Learned(agent.path.clone())
    } else {
        Target::Users(agent.path.clone())
    })
}

impl RefinementExtension for LearnedTeammates {
    fn kind(&self) -> &'static str {
        TEAMMATE_KIND
    }

    fn guidance(&self) -> String {
        GUIDANCE.to_string()
    }

    fn review_hint(&self) -> Option<String> {
        Some(REVIEW_HINT.to_string())
    }

    fn replaces_native_kind(&self) -> Option<&'static str> {
        Some("subagent")
    }

    fn guidance_in(&self, agent_dir: Option<&Path>) -> String {
        let mut text = GUIDANCE.to_string();
        let Some(agent_dir) = agent_dir else {
            return text;
        };
        let catalog = discover_agents(&AgentSearch {
            cwd: agent_dir.to_path_buf(),
            agent_dir: agent_dir.to_path_buf(),
            home: pa_types::platform::home_dir(),
        });
        let listed: Vec<String> = catalog
            .agents
            .iter()
            .filter(|agent| matches!(agent.source, AgentSource::Project | AgentSource::User))
            .take(MAX_LISTED)
            .map(|agent| {
                let owner = read_frontmatter(&agent.path).ok().flatten().map_or(
                    "the user's",
                    |frontmatter| {
                        if pinned(&frontmatter) {
                            "pinned"
                        } else if created_by_agent(&frontmatter) {
                            "learned"
                        } else {
                            "the user's"
                        }
                    },
                );
                let description: String = agent
                    .description
                    .chars()
                    .take(LISTED_DESCRIPTION_CHARS)
                    .collect();
                format!("  - {} ({owner}): {description}", agent.name)
            })
            .collect();
        if listed.is_empty() {
            text.push_str(" No teammates exist yet.");
        } else {
            text.push_str(" Existing teammates (reuse an `id` to update one):");
            for line in &listed {
                let _ = write!(text, "\n{line}");
            }
        }
        text
    }

    fn validate(
        &self,
        edit: &ExtensionEdit,
        context: &ExtensionContext,
    ) -> Result<ExtensionTarget, String> {
        require_global_refinement(context, "teammate")?;
        let agent_dir = agent_dir(context)?;
        let name = edit.id.as_deref().unwrap_or_default();
        let description = edit.title.as_deref().unwrap_or_default().trim();
        if description.is_empty() || description.contains('\n') {
            return Err("the title is the teammate's description: one non-empty line".to_string());
        }
        if description.chars().count() > MAX_DESCRIPTION_LENGTH {
            return Err(format!(
                "the description is longer than {MAX_DESCRIPTION_LENGTH} characters"
            ));
        }
        let body = edit.content.trim();
        if body.is_empty() {
            return Err("a teammate needs instructions".to_string());
        }
        if body.len() > MAX_BODY_BYTES {
            return Err(format!(
                "the instructions are longer than {MAX_BODY_BYTES} bytes"
            ));
        }
        if body.starts_with("---") {
            return Err("the instructions hold no frontmatter: the name and description are written for you".to_string());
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
        let (path, text) = match target(name, agent_dir, context)? {
            Target::Users(path) => {
                let current = std::fs::read_to_string(&path)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                let text = definitions::with_body(&current, Some(description), &edit.content);
                let proposal = proposals::create(
                    agent_dir,
                    DefinitionKind::Teammate,
                    name,
                    &path,
                    &text,
                    edit.reason.as_deref(),
                    &source,
                )
                .map_err(|error| error.to_string())?;
                return Ok(format!("{PROPOSED_PREFIX}{}", proposal.id));
            }
            Target::Learned(path) => {
                let current = std::fs::read_to_string(&path)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                let text = definitions::with_body(&current, Some(description), &edit.content);
                (path, text)
            }
            Target::New(path) => {
                let text = format!(
                    "---\nname: {name}\ndescription: {}\ncreated_by: agent\nrefinement: {}\n---\n\n{}\n",
                    Value::String(description.to_string()),
                    Value::String(context.proposal_id.clone()),
                    edit.content.trim()
                );
                (path, text)
            }
        };
        definitions::save(
            agent_dir,
            DefinitionKind::Teammate,
            name,
            &path,
            &text,
            &source,
            edit.reason.as_deref(),
        )
        .map_err(|error| error.to_string())?;
        Ok(path.display().to_string())
    }
}

#[cfg(test)]
mod tests {
    use pa_core::refinement::HarnessScope;
    use pa_core::refinement::extension::{
        apply_extension_edits,
        lift_extension_kind,
        refinement_system_prompt,
        register_refinement_extension,
        take_extension_edits,
        validate_extension_edits,
    };
    use pa_core::refinement::planner::{REFINEMENT_SYSTEM_PROMPT, parse_proposal};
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
        std::fs::create_dir_all(cwd.join(".git")).expect("cwd");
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
            proposal_id: "refine_team".to_string(),
            scope: HarnessScope::Global,
        }
    }

    fn edit(id: &str, description: &str, body: &str) -> ExtensionEdit {
        ExtensionEdit {
            kind: TEAMMATE_KIND.to_string(),
            id: Some(id.to_string()),
            title: Some(description.to_string()),
            content: body.to_string(),
            reason: Some("seen twice".to_string()),
            planned_target: None,
        }
    }

    fn store(env: &Env, edit: &ExtensionEdit) -> Result<String, String> {
        let context = context(env);
        LearnedTeammates.validate(edit, &context)?;
        LearnedTeammates.apply(edit, &context)
    }

    #[test]
    fn a_new_teammate_is_a_spawnable_definition() {
        let env = env();
        let path = store(
            &env,
            &edit(
                "log-triager",
                "Use to triage CI logs",
                "You read CI logs and report the first real error.",
            ),
        )
        .expect("stored");
        assert!(path.ends_with("agents/log-triager.md"));
        let catalog = discover_agents(&AgentSearch {
            cwd: env.cwd.clone(),
            agent_dir: env.agent_dir.clone(),
            home: None,
        });
        let agent = catalog
            .get("log-triager")
            .expect("the session can spawn it");
        assert_eq!(agent.description, "Use to triage CI logs");
        assert!(agent.prompt.contains("first real error"));
    }

    #[test]
    fn a_learned_teammate_updates_and_a_users_teammate_gets_a_proposal() {
        let env = env();
        store(&env, &edit("log-triager", "Use to triage CI logs", "v1")).expect("created");
        store(
            &env,
            &edit("log-triager", "Use to triage CI logs", "v2 instructions"),
        )
        .expect("updated");
        let file = env.agent_dir.join("agents").join("log-triager.md");
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("v2 instructions")
        );
        assert_eq!(
            definitions::history::versions(&env.agent_dir, DefinitionKind::Teammate, "log-triager")
                .len(),
            2
        );

        let mine = env.cwd.join(".claude").join("agents").join("reviewer.md");
        std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
        std::fs::write(
            &mine,
            "---\nname: reviewer\ndescription: Reviews diffs\nmodel: opus\n---\n\nReview it.\n",
        )
        .unwrap();
        let location = store(
            &env,
            &edit(
                "reviewer",
                "Reviews diffs for bugs",
                "Review it; list bugs first.",
            ),
        )
        .expect("proposed");
        let id = location.strip_prefix(PROPOSED_PREFIX).expect("a proposal");
        assert!(
            std::fs::read_to_string(&mine)
                .unwrap()
                .contains("Review it.\n")
        );
        let proposal = proposals::get(&env.agent_dir, id).expect("pending");
        assert!(proposal.text.contains("model: opus") && proposal.text.contains("list bugs first"));
    }

    #[test]
    fn built_in_and_pinned_teammates_are_refused() {
        let env = env();
        assert!(
            store(&env, &edit("general-purpose", "x", "y"))
                .unwrap_err()
                .contains("built-in")
        );
        let pinned = env.agent_dir.join("agents").join("keeper.md");
        std::fs::create_dir_all(pinned.parent().unwrap()).unwrap();
        std::fs::write(
            &pinned,
            "---\nname: keeper\ndescription: Kept\ncreated_by: agent\npinned: true\n---\n\nKeep.\n",
        )
        .unwrap();
        assert!(
            store(&env, &edit("keeper", "x", "y"))
                .unwrap_err()
                .contains("pinned")
        );
    }

    #[test]
    fn the_refiner_is_pointed_from_subagent_to_teammate_and_a_subagent_edit_lands_as_one() {
        register_refinement_extension(std::sync::Arc::new(LearnedTeammates::new()));
        let prompt = refinement_system_prompt(REFINEMENT_SYSTEM_PROMPT);
        assert!(prompt.contains("- subagent: replaced by the `teammate` kind"));
        assert!(!prompt.contains("- subagent: reusable delegation specs"));
        assert!(
            std::ptr::eq(prompt, refinement_system_prompt(REFINEMENT_SYSTEM_PROMPT)),
            "built once"
        );

        let mut raw = serde_json::json!({ "action": "create", "kind": "subagent", "id": "x" });
        lift_extension_kind(&mut raw);
        assert_eq!(raw["metadata"]["extensionKind"], TEAMMATE_KIND);

        let env = env();
        let reply = serde_json::json!({
            "summary": "s", "rationale": "r", "expectedOutcome": "o",
            "edits": [{
                "action": "create",
                "kind": "subagent",
                "id": "release-checker",
                "title": "Use to check a release before tagging",
                "content": "You check the changelog, the version and the tests.",
            }],
        })
        .to_string();
        let mut proposal = parse_proposal(&reply).expect("proposal");
        let context = context(&env);
        assert!(validate_extension_edits(&mut proposal, &context).is_empty());
        let records = apply_extension_edits(&take_extension_edits(&mut proposal), &context);
        assert_eq!(records[0]["applied"], true);
        assert!(
            env.agent_dir
                .join("agents")
                .join("release-checker.md")
                .is_file()
        );
    }
}
