//! `rlm.propose_skill` / `rlm.propose_teammate`: the model proposes a new
//! or changed skill or teammate, and the user sees the whole text (or the
//! change as a diff) on the confirmation surface before anything is saved.
//!
//! The kernel sends `definition.propose` with `{kind, name, content,
//! description?, reason?}`. The host builds the full definition file (an
//! existing definition keeps its frontmatter; only the description and the
//! body change), runs the safety scan, and asks the user through the
//! question panel (`Save` / `Don't save`, the text as the preview). A saved
//! answer goes through [`crate::definitions::save`] (a version is kept);
//! with no one to ask (print mode, a subagent, a timeout) the change waits
//! as a pending proposal for `prime-agent proposals`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::definitions::{self, DefinitionKind, SaveError, Severity, diff, proposals};
use crate::features::{QUESTION_KIND_ASK_USER, QuestionAnswer, ask_question};
use crate::kernel::shared::{HostRequestHandlers, host_handler};
use crate::skills::frontmatter::parse_frontmatter;

/// The host request the kernel sends.
pub const PROPOSE_REQUEST: &str = "definition.propose";

const SAVE: &str = "Save";
const DONT_SAVE: &str = "Don't save";

/// Where the session runs.
#[derive(Debug, Clone)]
pub struct ProposeContext {
    pub session_id: String,
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub rlm_depth: u32,
    pub timeout: Option<Duration>,
}

/// One proposed definition, resolved against what exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub kind: DefinitionKind,
    pub name: String,
    pub path: PathBuf,
    /// The file's text now; `None` for a new definition.
    pub current: Option<String>,
    /// The whole proposed file text.
    pub text: String,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= crate::skills::MAX_NAME_LENGTH
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

/// The file `name` is defined in now, when there is an editable one.
fn existing_path(
    kind: DefinitionKind,
    name: &str,
    cwd: &Path,
    agent_dir: &Path,
) -> Option<PathBuf> {
    match kind {
        DefinitionKind::Skill => {
            let options = crate::resources::ResourceLoaderOptions {
                skip_skill_registry: true,
                ..crate::resources::ResourceLoaderOptions::new(cwd, agent_dir)
            };
            crate::resources::load_resources(options)
                .ok()?
                .skills
                .into_iter()
                .find(|skill| skill.name == name)
                .map(|skill| skill.file_path)
                .filter(|path| !path.starts_with(agent_dir.join("runtime")))
        }
        DefinitionKind::Teammate => {
            let catalog = crate::agents::discover_agents(&crate::agents::AgentSearch::for_session(
                cwd, agent_dir,
            ));
            catalog
                .get(name)
                .filter(|agent| {
                    matches!(
                        agent.source,
                        crate::agents::AgentSource::Project | crate::agents::AgentSource::User
                    )
                })
                .map(|agent| agent.path.clone())
        }
        DefinitionKind::Rule => Some(crate::definitions::rules::path(agent_dir)),
    }
}

/// A proposed standing rule: the rules file with `rule` appended.
///
/// # Errors
///
/// The rule is refused ([`definitions::rules::refusal`]) or already there.
pub fn resolve_rule(rule: &str, agent_dir: &Path) -> anyhow::Result<Resolved> {
    use crate::definitions::rules;
    if let Some(why) = rules::refusal(rule) {
        anyhow::bail!(why);
    }
    let path = rules::path(agent_dir);
    let current = std::fs::read_to_string(&path).ok();
    let mut list = current.as_deref().map(rules::parse).unwrap_or_default();
    if list
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(rule.trim()))
    {
        anyhow::bail!("the user already has that rule");
    }
    list.push(rule.trim().to_string());
    Ok(Resolved {
        kind: DefinitionKind::Rule,
        name: rules::RULES_NAME.to_string(),
        path,
        current,
        text: rules::render(&list),
    })
}

/// Resolve a proposal: validate the name, build the whole file text.
///
/// # Errors
///
/// What the model must fix: a bad name, a missing description for a new
/// definition, or an empty body.
pub fn resolve(
    kind: DefinitionKind,
    name: &str,
    content: &str,
    description: Option<&str>,
    cwd: &Path,
    agent_dir: &Path,
) -> anyhow::Result<Resolved> {
    if kind == DefinitionKind::Rule {
        return resolve_rule(content, agent_dir);
    }
    if !valid_name(name) {
        anyhow::bail!(
            "`{name}` is not a valid name: lowercase letters, digits and single hyphens, at most 64 characters"
        );
    }
    if content.trim().is_empty() {
        anyhow::bail!("content is empty");
    }
    let existing = existing_path(kind, name, cwd, agent_dir);
    let current = existing
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok());
    let path = existing.unwrap_or_else(|| match kind {
        DefinitionKind::Skill => agent_dir.join("skills").join(name).join("SKILL.md"),
        DefinitionKind::Teammate => agent_dir.join("agents").join(format!("{name}.md")),
        DefinitionKind::Rule => crate::definitions::rules::path(agent_dir),
    });
    let text = if content.trim_start().starts_with("---") {
        let (frontmatter, _) = parse_frontmatter(content);
        if frontmatter.get("name").and_then(Value::as_str) != Some(name) {
            anyhow::bail!("the content's frontmatter must name `{name}`");
        }
        format!("{}\n", content.trim_end())
    } else if let Some(current) = &current {
        definitions::with_body(current, description, content)
    } else {
        let Some(description) = description.filter(|text| !text.trim().is_empty()) else {
            anyhow::bail!(
                "a new {} needs a description (when to use it)",
                kind.as_str()
            );
        };
        format!(
            "---\nname: {name}\ndescription: {}\ncreated_by: agent\n---\n\n{}\n",
            Value::String(description.trim().to_string()),
            content.trim()
        )
    };
    Ok(Resolved {
        kind,
        name: name.to_string(),
        path,
        current,
        text,
    })
}

fn question_text(resolved: &Resolved) -> String {
    match (resolved.kind, resolved.current.is_some()) {
        (DefinitionKind::Skill, false) => format!("Save \"{}\" as a new skill?", resolved.name),
        (DefinitionKind::Skill, true) => format!("Update your \"{}\" skill?", resolved.name),
        (DefinitionKind::Teammate, false) => {
            format!("Save \"{}\" as a new teammate?", resolved.name)
        }
        (DefinitionKind::Teammate, true) => format!("Update your \"{}\" teammate?", resolved.name),
        (DefinitionKind::Rule, _) => resolved
            .text
            .lines()
            .rev()
            .find_map(|line| line.split_once(". ").map(|(_, rule)| rule.to_string()))
            .map_or_else(
                || "Add this rule?".to_string(),
                |rule| format!("Add this rule? \"{rule}\""),
            ),
    }
}

fn preview(resolved: &Resolved) -> String {
    match &resolved.current {
        Some(current) => diff::unified(current, &resolved.text, 3),
        None => resolved.text.clone(),
    }
}

fn blocked_message(findings: &[definitions::Finding]) -> String {
    let lines: Vec<String> = findings
        .iter()
        .filter(|finding| finding.severity == Severity::Block)
        .map(|finding| format!("  {finding}"))
        .collect();
    format!(
        "The proposal was not shown to the user: the safety scan refused it.\n{}\nRemove what it found and propose again.",
        lines.join("\n")
    )
}

fn pending(
    resolved: &Resolved,
    context: &ProposeContext,
    reason: Option<&str>,
    why: &str,
) -> anyhow::Result<Value> {
    let source = format!("session:{}", context.session_id);
    let proposal = proposals::create(
        &context.agent_dir,
        resolved.kind,
        &resolved.name,
        &resolved.path,
        &resolved.text,
        reason,
        &source,
    )
    .map_err(|error| match error {
        SaveError::Blocked(findings) => anyhow::anyhow!(blocked_message(&findings)),
        SaveError::Io(message) => anyhow::anyhow!(message),
    })?;
    Ok(json!({
        "status": "pending",
        "id": proposal.id,
        "message": format!(
            "{why} The change waits for the user as proposal {}: they review it with `prime-agent proposals show {}`. Nothing is saved until they accept it.",
            proposal.id, proposal.id
        ),
    }))
}

/// Ask the user about `resolved` and save it when they agree.
///
/// # Errors
///
/// A scan refusal, or a failed write after the user agreed.
pub async fn propose(
    resolved: Resolved,
    reason: Option<&str>,
    context: &ProposeContext,
) -> anyhow::Result<Value> {
    let findings = definitions::scan::scan(&resolved.text);
    if findings
        .iter()
        .any(|finding| finding.severity == Severity::Block)
    {
        anyhow::bail!(blocked_message(&findings));
    }
    if context.rlm_depth > 0 {
        return pending(
            &resolved,
            context,
            reason,
            "A subagent cannot ask the user.",
        );
    }
    let question = question_text(&resolved);
    let payload = json!({
        "questions": [{
            "question": question,
            "header": match resolved.kind {
                DefinitionKind::Skill => "Skill",
                DefinitionKind::Teammate => "Teammate",
                DefinitionKind::Rule => "Rule",
            },
            "options": [
                {
                    "label": SAVE,
                    "description": reason.unwrap_or("Save it; the previous text is kept as a version"),
                    "preview": preview(&resolved),
                },
                { "label": DONT_SAVE, "description": "Nothing changes" },
            ],
            "multiSelect": false,
        }],
    });
    let answer = ask_question(
        &context.session_id,
        QUESTION_KIND_ASK_USER,
        &format!("waiting for your answer: {question}"),
        payload,
        context.timeout,
    )
    .await;
    match answer {
        QuestionAnswer::Answered(answer) => {
            let chosen = answer
                .pointer("/answers")
                .and_then(|answers| answers.get(&question))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if chosen != SAVE {
                let said = if chosen.is_empty() || chosen == DONT_SAVE {
                    String::new()
                } else {
                    format!(" They wrote: {chosen}")
                };
                return Ok(json!({
                    "status": "declined",
                    "message": format!("The user did not save it.{said}"),
                }));
            }
            let source = format!("session:{}", context.session_id);
            let saved = definitions::save(
                &context.agent_dir,
                resolved.kind,
                &resolved.name,
                &resolved.path,
                &resolved.text,
                &source,
                reason,
            )
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            Ok(json!({
                "status": "saved",
                "version": saved.version,
                "path": resolved.path.display().to_string(),
                "message": format!(
                    "The user saved the {} \"{}\" (version {}); new sessions load it.",
                    resolved.kind.as_str(),
                    resolved.name,
                    saved.version
                ),
            }))
        }
        QuestionAnswer::Declined => Ok(json!({
            "status": "declined",
            "message": "The user dismissed the proposal; nothing was saved.",
        })),
        QuestionAnswer::TimedOut(_) => pending(
            &resolved,
            context,
            reason,
            "The user did not answer in time.",
        ),
        QuestionAnswer::Unavailable => pending(
            &resolved,
            context,
            reason,
            "No one can answer questions in this session.",
        ),
    }
}

/// Register `definition.propose`.
pub(crate) fn register_host_handlers(handlers: &mut HostRequestHandlers, context: ProposeContext) {
    handlers.register(
        PROPOSE_REQUEST,
        host_handler(move |payload| {
            let context = context.clone();
            async move {
                let data = &payload.data;
                let kind = match data.get("kind").and_then(Value::as_str) {
                    Some("skill") => DefinitionKind::Skill,
                    Some("teammate") => DefinitionKind::Teammate,
                    Some("rule") => DefinitionKind::Rule,
                    _ => anyhow::bail!("kind must be \"skill\", \"teammate\" or \"rule\""),
                };
                let text = |key: &str| data.get(key).and_then(Value::as_str);
                let name = text("name").unwrap_or_default();
                let body = text("content").unwrap_or_default();
                let resolved = resolve(
                    kind,
                    name,
                    body,
                    text("description"),
                    &context.cwd,
                    &context.agent_dir,
                )?;
                propose(resolved, text("reason"), &context).await
            }
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_keeps_the_frontmatter_and_replaces_description_and_body() {
        let current =
            "---\nname: deploys\ndescription: old\nallowed-tools: Bash\n---\n\nOld body.\n";
        let text = definitions::with_body(current, Some("Use when deploying"), "1. New body.");
        assert_eq!(
            text,
            "---\nname: deploys\ndescription: \"Use when deploying\"\nallowed-tools: Bash\n---\n\n1. New body.\n"
        );
        let kept = definitions::with_body(current, None, "Body only.");
        assert!(kept.contains("description: old") && kept.ends_with("Body only.\n"));
    }

    #[test]
    fn a_new_definition_needs_a_description_and_a_valid_name() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        assert!(
            resolve(
                DefinitionKind::Skill,
                "Bad_Name",
                "x",
                Some("d"),
                &cwd,
                &agent
            )
            .is_err()
        );
        assert!(
            resolve(
                DefinitionKind::Skill,
                "fresh-skill",
                "1. Step.",
                None,
                &cwd,
                &agent
            )
            .is_err()
        );
        let resolved = resolve(
            DefinitionKind::Teammate,
            "fresh-mate",
            "Do the work.",
            Some("Use for x"),
            &cwd,
            &agent,
        )
        .unwrap();
        assert_eq!(resolved.path, agent.join("agents").join("fresh-mate.md"));
        assert!(resolved.current.is_none());
        assert!(resolved.text.contains("created_by: agent"));
    }

    async fn answered_by(session: &str, label: &str) -> String {
        for _ in 0..200 {
            if let Some(question) = crate::features::pending_questions(session)
                .into_iter()
                .next()
            {
                let text = question.payload["questions"][0]["question"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let preview = question.payload["questions"][0]["options"][0]["preview"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let answer = json!({ "answers": { text.clone(): label } });
                assert!(crate::features::answer_pending(
                    session,
                    &question.id,
                    true,
                    false,
                    Some(answer)
                ));
                return format!("{text}\n{preview}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no question was asked");
    }

    fn interactive(session: &str, dir: &Path) -> (ProposeContext, PathBuf, PathBuf) {
        let agent = dir.join("agent");
        let cwd = dir.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let context = ProposeContext {
            session_id: session.to_string(),
            cwd: cwd.clone(),
            agent_dir: agent.clone(),
            rlm_depth: 0,
            timeout: None,
        };
        (context, agent, cwd)
    }

    #[tokio::test]
    async fn a_saved_answer_writes_the_skill_and_keeps_a_version() {
        let dir = tempfile::tempdir().unwrap();
        let session = "propose-save";
        let _surface = crate::features::register_confirmation_surface(session);
        let (context, agent, cwd) = interactive(session, dir.path());
        let resolved = resolve(
            DefinitionKind::Skill,
            "release-steps",
            "1. Tag.",
            Some("Use when releasing"),
            &cwd,
            &agent,
        )
        .unwrap();
        let ask =
            tokio::spawn(async move { propose(resolved, Some("used twice"), &context).await });
        let shown = answered_by(session, SAVE).await;
        assert!(shown.starts_with("Save \"release-steps\" as a new skill?"));
        assert!(shown.contains("1. Tag."));
        let reply = ask.await.unwrap().unwrap();
        assert_eq!(reply["status"], "saved");
        let file = agent.join("skills").join("release-steps").join("SKILL.md");
        assert!(std::fs::read_to_string(&file).unwrap().contains("1. Tag."));
        assert_eq!(
            definitions::history::versions(&agent, DefinitionKind::Skill, "release-steps").len(),
            1
        );
    }

    #[tokio::test]
    async fn a_declined_answer_changes_nothing_and_an_update_shows_a_diff() {
        let dir = tempfile::tempdir().unwrap();
        let session = "propose-decline";
        let _surface = crate::features::register_confirmation_surface(session);
        let (context, agent, cwd) = interactive(session, dir.path());
        let file = agent.join("skills").join("mine").join("SKILL.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            "---\nname: mine\ndescription: My own\n---\n\nOld step.\n",
        )
        .unwrap();
        let resolved = resolve(
            DefinitionKind::Skill,
            "mine",
            "New step.",
            None,
            &cwd,
            &agent,
        )
        .unwrap();
        let ask = tokio::spawn(async move { propose(resolved, None, &context).await });
        let shown = answered_by(session, DONT_SAVE).await;
        assert!(shown.starts_with("Update your \"mine\" skill?"));
        assert!(shown.contains("-Old step.") && shown.contains("+New step."));
        let reply = ask.await.unwrap().unwrap();
        assert_eq!(reply["status"], "declined");
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("Old step.")
        );
    }

    #[tokio::test]
    async fn without_a_surface_the_proposal_waits_for_review() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let context = ProposeContext {
            session_id: "no-surface".to_string(),
            cwd: cwd.clone(),
            agent_dir: agent.clone(),
            rlm_depth: 1,
            timeout: None,
        };
        let resolved = resolve(
            DefinitionKind::Skill,
            "waits",
            "1. Step.",
            Some("Use when waiting"),
            &cwd,
            &agent,
        )
        .unwrap();
        let reply = propose(resolved, Some("seen twice"), &context)
            .await
            .unwrap();
        assert_eq!(reply["status"], "pending");
        assert_eq!(proposals::list(&agent).len(), 1);
        assert!(!agent.join("skills").join("waits").exists());
    }
}
