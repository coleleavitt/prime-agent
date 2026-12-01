//! Skill and teammate definitions as editable, versioned files.
//!
//! Every save goes through [`save`]: the text is scanned ([`scan`]) and a
//! blocking finding refuses it, the file's previous text and the new one are
//! recorded as versions ([`history`]), and the file is written atomically.
//! A change to something the user owns arrives as a [proposal](proposals)
//! the user accepts or rejects instead of being written directly.

pub mod diff;
pub mod history;
pub mod proposals;
pub mod rules;
pub mod scan;
pub mod templates;

use std::path::Path;

pub use scan::{Finding, Severity};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a definition is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefinitionKind {
    Skill,
    Teammate,
    /// The user's standing rules ([`rules`]).
    Rule,
}

impl DefinitionKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Teammate => "teammate",
            Self::Rule => "rule",
        }
    }
}

/// A save that went through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// The version the new text was recorded as.
    pub version: u32,
    /// Findings that did not block the save.
    pub warnings: Vec<Finding>,
}

/// Why a save did not go through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveError {
    /// The scan found something that must not be saved.
    Blocked(Vec<Finding>),
    Io(String),
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Blocked(findings) => {
                write!(f, "the safety scan refused it:")?;
                for finding in findings
                    .iter()
                    .filter(|finding| finding.severity == Severity::Block)
                {
                    write!(f, "\n  {finding}")?;
                }
                Ok(())
            }
            Self::Io(message) => f.write_str(message),
        }
    }
}

/// Save `text` as `name`'s definition file at `path`: scan it, record the
/// file's current text (when it has no history yet) and the new text as
/// versions, then write the file atomically. `source` says who saved it
/// (`edit`, `proposal`, `refinement:<id>`, `rollback`).
///
/// # Errors
///
/// [`SaveError::Blocked`] when the scan blocks the text; [`SaveError::Io`]
/// when the history or the file cannot be written.
pub fn save(
    agent_dir: &Path,
    kind: DefinitionKind,
    name: &str,
    path: &Path,
    text: &str,
    source: &str,
    reason: Option<&str>,
) -> Result<Saved, SaveError> {
    let findings = scan::scan(text);
    if findings
        .iter()
        .any(|finding| finding.severity == Severity::Block)
    {
        return Err(SaveError::Blocked(findings));
    }
    let io = |error: std::io::Error| SaveError::Io(format!("{}: {error}", path.display()));
    if history::versions(agent_dir, kind, name).is_empty()
        && let Ok(current) = std::fs::read_to_string(path)
    {
        history::append(agent_dir, kind, name, path, &current, "original", None).map_err(io)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    let staged = path.with_extension("saving");
    std::fs::write(&staged, text).map_err(io)?;
    std::fs::rename(&staged, path).map_err(io)?;
    let version = history::append(agent_dir, kind, name, path, text, source, reason).map_err(io)?;
    Ok(Saved {
        version,
        warnings: findings,
    })
}

/// `current` (a definition file) with its frontmatter's `description`
/// replaced (when given) and its body replaced by `body`; every other
/// frontmatter key stays as written.
#[must_use]
pub fn with_body(current: &str, description: Option<&str>, body: &str) -> String {
    let rest = current.trim_start_matches('\u{feff}');
    let frontmatter = rest.strip_prefix("---\n").and_then(|after| {
        let end = after.find("\n---")?;
        Some(&after[..end])
    });
    let Some(frontmatter) = frontmatter else {
        return format!("{}\n", body.trim());
    };
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    let mut in_description = false;
    for line in frontmatter.lines() {
        if in_description && (line.starts_with(' ') || line.starts_with('\t')) {
            continue;
        }
        in_description = false;
        if let Some(description) = description
            && line.starts_with("description:")
        {
            lines.push(format!(
                "description: {}",
                Value::String(description.to_string())
            ));
            replaced = true;
            in_description = true;
            continue;
        }
        lines.push(line.to_string());
    }
    if let Some(description) = description
        && !replaced
    {
        lines.push(format!(
            "description: {}",
            Value::String(description.to_string())
        ));
    }
    format!("---\n{}\n---\n\n{}\n", lines.join("\n"), body.trim())
}

/// A definition name as a file name: characters outside `A-Za-z0-9-_`
/// become `-`, so a name never leaves the directory it is stored in.
#[must_use]
pub fn file_stem(name: &str) -> String {
    let stem: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if stem.is_empty() {
        "-".to_string()
    } else {
        stem
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent = dir.path().join("agent");
        let file = dir.path().join("skills").join("deploys").join("SKILL.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        (dir, agent, file)
    }

    #[test]
    fn a_save_records_the_original_and_the_new_text() {
        let (_dir, agent, file) = setup();
        std::fs::write(&file, "v0\n").unwrap();
        let saved = save(
            &agent,
            DefinitionKind::Skill,
            "deploys",
            &file,
            "v1\n",
            "edit",
            Some("why"),
        )
        .unwrap();
        assert_eq!(saved.version, 2);
        let versions = history::versions(&agent, DefinitionKind::Skill, "deploys");
        assert_eq!(
            versions
                .iter()
                .map(|v| (v.source.as_str(), v.text.as_str()))
                .collect::<Vec<_>>(),
            vec![("original", "v0\n"), ("edit", "v1\n")]
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1\n");
    }

    #[test]
    fn a_blocked_save_changes_nothing() {
        let (_dir, agent, file) = setup();
        std::fs::write(&file, "v0\n").unwrap();
        let text = format!("key AKIA{}\n", "ABCDEFGHIJKLMNOP");
        let refused = save(
            &agent,
            DefinitionKind::Skill,
            "deploys",
            &file,
            &text,
            "edit",
            None,
        );
        assert!(matches!(refused, Err(SaveError::Blocked(_))));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v0\n");
        assert!(history::versions(&agent, DefinitionKind::Skill, "deploys").is_empty());
    }

    #[test]
    fn a_proposal_is_accepted_once_and_refused_when_the_file_moved_on() {
        let (_dir, agent, file) = setup();
        std::fs::write(&file, "mine\n").unwrap();
        let first = proposals::create(
            &agent,
            DefinitionKind::Skill,
            "deploys",
            &file,
            "better\n",
            Some("r"),
            "session:x",
        )
        .unwrap();
        let second = proposals::create(
            &agent,
            DefinitionKind::Skill,
            "deploys",
            &file,
            "other\n",
            None,
            "session:x",
        )
        .unwrap();
        assert_eq!(proposals::list(&agent).len(), 2);

        proposals::accept(&agent, &first.id, false).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "better\n");
        assert!(proposals::get(&agent, &first.id).is_none());

        let stale = proposals::accept(&agent, &second.id, false);
        assert!(
            stale
                .unwrap_err()
                .contains("changed after this was proposed")
        );
        proposals::reject(&agent, &second.id).unwrap();
        assert!(proposals::list(&agent).is_empty());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "better\n");
    }

    #[test]
    fn an_expired_proposal_is_dropped() {
        let (_dir, agent, file) = setup();
        let mut proposal = proposals::create(
            &agent,
            DefinitionKind::Skill,
            "deploys",
            &file,
            "new\n",
            None,
            "session:x",
        )
        .unwrap();
        proposal.expires_at = 1;
        let path = agent
            .join(proposals::PROPOSALS_DIR)
            .join(format!("{}.json", proposal.id));
        std::fs::write(&path, serde_json::to_string(&proposal).unwrap()).unwrap();
        assert!(proposals::list(&agent).is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn a_removed_definition_goes_to_the_trash_with_its_text_recorded() {
        let (_dir, agent, file) = setup();
        std::fs::write(&file, "keep me\n").unwrap();
        let skill_dir = file.parent().unwrap().to_path_buf();
        let moved =
            history::trash(&agent, DefinitionKind::Skill, "deploys", &skill_dir, &file).unwrap();
        assert!(!skill_dir.exists());
        assert_eq!(
            std::fs::read_to_string(moved.join("SKILL.md")).unwrap(),
            "keep me\n"
        );
        let last = history::versions(&agent, DefinitionKind::Skill, "deploys")
            .pop()
            .unwrap();
        assert_eq!(
            (last.source.as_str(), last.text.as_str()),
            ("removed", "keep me\n")
        );
    }
}
