//! The skill registry: per-skill enablement, global or per project, stored
//! as `<agent_dir>/skill-registry.json`. A session's skills are filtered
//! through it ([`filter_skills`), so a disabled skill leaves the inventory
//! without being deleted; `prime-agent skills` manages the entries.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::{Deserialize, Serialize};

use super::Skill;

/// The registry file name inside the agent config directory.
pub const REGISTRY_FILE: &str = "skill-registry.json";

/// The registry: entries keyed by skill name.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SkillRegistry {
    /// Entries for known skills; a skill without an entry is enabled.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub entries: BTreeMap<String, RegistryEntry>,
}

/// One skill's enablement.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RegistryEntry {
    /// Disabled everywhere unless a project overrides it back on.
    #[serde(default)]
    pub disabled: bool,
    /// Why, in the user's words; shown by `prime-agent skills list`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Per-project overrides, keyed by [`project_slug`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub projects: BTreeMap<String, ProjectOverride>,
}

/// A project-scoped override of the skill's global state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProjectOverride {
    /// The override: `true` disables the skill in that project.
    #[serde(default)]
    pub disabled: bool,
}

impl SkillRegistry {
    /// The registry stored in `agent_dir`, empty when there is no file.
    #[must_use]
    pub fn load(agent_dir: &Path) -> Self {
        fs::read_to_string(agent_dir.join(REGISTRY_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Write the registry to `agent_dir`.
    ///
    /// # Errors
    ///
    /// Error when the file cannot be written.
    pub fn save(&self, agent_dir: &Path) -> io::Result<()> {
        let path = agent_dir.join(REGISTRY_FILE);
        if self.entries.is_empty() && !path.exists() {
            return Ok(());
        }
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        atomic_write(&path, &text)
    }

    /// Whether `skill` is disabled for `project`.
    #[must_use]
    pub fn effective_disabled(&self, skill: &str, project: &str) -> bool {
        self.entries
            .get(skill)
            .is_some_and(|entry| match entry.projects.get(project) {
                Some(override_) => override_.disabled,
                None => entry.disabled,
            })
    }

    /// Set the entry for `skill`: globally, or only in `project` when given.
    /// The entry is created when missing, and removed when it turns fully
    /// enabled again.
    pub fn set(&mut self, skill: &str, project: Option<&str>, disabled: bool, note: Option<&str>) {
        let entry = self.entries.entry(skill.to_string()).or_default();
        if let Some(project) = project {
            if entry
                .projects
                .insert(project.to_string(), ProjectOverride { disabled })
                .is_none()
                && entry.disabled == disabled
            {
                // The override repeats the global state: drop it.
                entry.projects.remove(project);
            }
        } else {
            entry.disabled = disabled;
            // A global change makes every same-valued override redundant.
            entry
                .projects
                .retain(|_, override_| override_.disabled != disabled);
        }
        match note {
            Some(note) => entry.note = Some(note.to_string()),
            // A note explains a disable; an enabled skill carries none.
            None if !entry.disabled => entry.note = None,
            None => {}
        }
        if !entry.disabled && entry.projects.is_empty() && entry.note.is_none() {
            self.entries.remove(skill);
        }
    }
}

/// The registry's project key for `path`: the absolute path with `/` turned
/// into `-`, the same key the memory stores use.
#[must_use]
pub fn project_slug(path: &Path) -> String {
    path.display().to_string().replace('/', "-")
}

/// Split `skills` into the ones the session may see for `project` and the
/// names of the ones the registry hides.
#[must_use]
pub fn filter_skills(
    skills: Vec<Skill>,
    registry: &SkillRegistry,
    project: &str,
) -> (Vec<Skill>, Vec<String>) {
    let mut kept = Vec::with_capacity(skills.len());
    let mut hidden = Vec::new();
    for skill in skills {
        if registry.effective_disabled(&skill.name, project) {
            hidden.push(skill.name);
        } else {
            kept.push(skill);
        }
    }
    (kept, hidden)
}

/// Write `text` to `path` via its `.tmp` sibling, so a crash cannot truncate
/// the registry.
fn atomic_write(path: &Path, text: &str) -> io::Result<()> {
    let tmp: PathBuf = path.with_extension("json.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{SkillKind, SourceInfo, SourceOrigin, SourceScope};

    fn skill(name: &str) -> Skill {
        Skill {
            name: name.to_string(),
            description: String::new(),
            file_path: PathBuf::from(format!("/skills/{name}/SKILL.md")),
            base_dir: PathBuf::from("/skills"),
            source_info: SourceInfo {
                path: String::new(),
                source: String::new(),
                scope: SourceScope::User,
                origin: SourceOrigin::TopLevel,
                base_dir: None,
            },
            disable_model_invocation: false,
            kind: SkillKind::Markdown,
            python: None,
            when_to_use: None,
            user_invocable: true,
            claude: None,
        }
    }

    #[test]
    fn a_global_disable_hides_the_skill_and_a_project_override_shows_it() {
        let mut registry = SkillRegistry::default();
        registry.set("camoufox-browser", None, true, None);
        let project = project_slug(Path::new("/home/cole/SiteResearch"));
        assert!(registry.effective_disabled("camoufox-browser", &project));
        assert!(!registry.effective_disabled("another-skill", &project));

        let (kept, hidden) = filter_skills(
            vec![skill("camoufox-browser"), skill("another-skill")],
            &registry,
            &project,
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "another-skill");
        assert_eq!(hidden, ["camoufox-browser"]);

        registry.set("camoufox-browser", Some(&project), false, None);
        assert!(!registry.effective_disabled("camoufox-browser", &project));
        assert!(registry.effective_disabled("camoufox-browser", "another-project"));
        let (kept, hidden) = filter_skills(
            vec![skill("camoufox-browser"), skill("another-skill")],
            &registry,
            &project,
        );
        assert_eq!(kept.len(), 2);
        assert!(hidden.is_empty());
    }

    #[test]
    fn a_fully_enabled_entry_is_removed_and_a_redundant_override_is_dropped() {
        let mut registry = SkillRegistry::default();
        registry.set("rust", None, true, Some("too noisy"));
        registry.set("rust", None, false, None);
        assert!(registry.entries.is_empty(), "a clean entry is removed");

        registry.set("rust", None, true, None);
        let project = "-home";
        registry.set("rust", Some(project), true, None);
        assert!(
            registry.entries["rust"].projects.is_empty(),
            "the override repeats the global state"
        );
    }

    #[test]
    fn the_registry_roundtrips_through_its_file() {
        let dir = std::env::temp_dir().join("skill-registry-test");
        fs::create_dir_all(&dir).ok();
        let mut registry = SkillRegistry::default();
        registry.set("camoufox-browser", None, true, Some("not here"));
        registry.set("rust", Some("-tmp"), false, None);
        registry.save(&dir).unwrap();
        let back = SkillRegistry::load(&dir);
        assert_eq!(back, registry);
        fs::remove_dir_all(&dir).ok();
    }
}
