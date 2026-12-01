//! Skill packs: sharing skills between machines. `prime-agent skills export`
//! writes one skill as a tarball; `skills install` reads skills from a
//! tarball, a git URL, or a local directory into `<agent_dir>/skills`
//! (user scope), refusing to replace an existing skill unless forced.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{fs, io};

use super::Skill;
use super::discovery::load_skills_from_dir;
use crate::definitions::{DefinitionKind, history, scan};

/// One skill an install placed, and where.
#[derive(Debug, Clone, PartialEq)]
pub struct InstalledSkill {
    pub name: String,
    /// The installed skill directory.
    pub dir: PathBuf,
    /// What the skill can do beyond instructions, for the user to judge
    /// ([`trust_labels`]).
    pub trust: Vec<String>,
}

/// What a skill directory can do beyond being read: code that runs, tools
/// it pre-approves. Empty for an instructions-only skill.
#[must_use]
pub fn trust_labels(dir: &Path) -> Vec<String> {
    let mut labels = Vec::new();
    let text = fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default();
    let (frontmatter, _) = crate::skills::frontmatter::parse_frontmatter(&text);
    if let Some(tools) = frontmatter.get("allowed-tools") {
        let tools = tools
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| tools.to_string());
        labels.push(format!(
            "Can run code without asking (pre-approves: {tools})"
        ));
    }
    if dir.join("pyproject.toml").is_file() || dir.join("src").is_dir() {
        labels.push("Runs its own Python code in your session's kernel".to_string());
    }
    let mut scripts = Vec::new();
    collect_scripts(dir, dir, &mut scripts);
    if !scripts.is_empty() {
        scripts.sort();
        scripts.truncate(5);
        labels.push(format!("Ships scripts: {}", scripts.join(", ")));
    }
    if text.contains("http://") || text.contains("https://") {
        labels.push("Mentions web addresses (may fetch from the internet)".to_string());
    }
    labels
}

fn collect_scripts(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_scripts(root, &path, out);
            continue;
        }
        let script = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| matches!(ext, "sh" | "bash" | "py" | "js" | "ts" | "rb" | "pl"));
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt as _;
            entry
                .metadata()
                .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
        };
        #[cfg(not(unix))]
        let executable = false;
        if script || executable {
            out.push(
                path.strip_prefix(root)
                    .unwrap_or(&path)
                    .display()
                    .to_string(),
            );
        }
    }
}

/// Where `skills install` reads skills from.
#[derive(Debug, Clone, PartialEq)]
pub enum PackSource {
    /// A `.tgz`/`.tar.gz` written by `skills export`.
    Tarball(PathBuf),
    /// A local directory: a skill root or a collection of them.
    Directory(PathBuf),
    /// A git URL, shallow-cloned.
    Git(String),
}

/// Classify an install source: URLs clone, tarball extensions unpack,
/// anything else is a directory (resolved against `cwd`).
#[must_use]
pub fn pack_source(input: &str, cwd: &Path) -> PackSource {
    if input.starts_with("git@")
        || ["https://", "http://", "ssh://", "git://", "file://"]
            .iter()
            .any(|scheme| input.starts_with(scheme))
    {
        return PackSource::Git(input.to_string());
    }
    let path = PathBuf::from(input);
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    let is_tarball = Path::new(input)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tgz"))
        || input.to_lowercase().ends_with(".tar.gz");
    if is_tarball {
        PackSource::Tarball(path)
    } else {
        PackSource::Directory(path)
    }
}

/// Write `skill` as a tarball: every file under its directory, archived
/// under `<name>/` so an install lands at `skills/<name>`.
///
/// # Errors
///
/// The archive cannot be created or written.
pub fn export_skill(skill: &Skill, out: &Path) -> io::Result<()> {
    let file = fs::File::create(out)?;
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut archive = tar::Builder::new(encoder);
    archive.append_dir_all(&skill.name, &skill.base_dir)?;
    archive
        .into_inner()
        .and_then(flate2::write::GzEncoder::finish)?;
    Ok(())
}

/// Read the skills `source` holds and copy them into
/// `<agent_dir>/skills/<name>`, replacing existing skills only when
/// `force` is set. Returns the skills placed, in discovery order.
///
/// # Errors
///
/// The source cannot be read or cloned, holds no skill, or a target
/// exists without `force`.
pub fn install(
    source: &PackSource,
    agent_dir: &Path,
    force: bool,
) -> io::Result<Vec<InstalledSkill>> {
    match source {
        PackSource::Directory(path) => install_from(path, agent_dir, force),
        PackSource::Tarball(path) => {
            let scratch = temp_dir()?;
            let result =
                unpack(path, &scratch).and_then(|()| install_from(&scratch, agent_dir, force));
            let _ = fs::remove_dir_all(&scratch);
            result
        }
        PackSource::Git(url) => {
            let scratch = temp_dir()?;
            let repo = scratch.join("repo");
            let result = clone(url, &repo).and_then(|()| install_from(&repo, agent_dir, force));
            let _ = fs::remove_dir_all(&scratch);
            result
        }
    }
}

fn unpack(path: &Path, into: &Path) -> io::Result<()> {
    let file = fs::File::open(path)
        .map_err(|error| io::Error::other(format!("open {}: {error}", path.display())))?;
    tar::Archive::new(flate2::read::GzDecoder::new(file))
        .unpack(into)
        .map_err(|error| io::Error::other(format!("unpack {}: {error}", path.display())))
}

fn clone(url: &str, into: &Path) -> io::Result<()> {
    let output = Command::new("git")
        .arg("clone")
        .arg("--depth")
        .arg("1")
        .arg(url)
        .arg(into)
        .output()
        .map_err(|error| io::Error::other(format!("run git clone: {error}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "git clone {url} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Install every skill under `root`. Collisions are checked before anything
/// is copied, so a refused install leaves the skills directory unchanged.
fn install_from(root: &Path, agent_dir: &Path, force: bool) -> io::Result<Vec<InstalledSkill>> {
    let found = load_skills_from_dir(root, "user");
    if found.skills.is_empty() {
        return Err(io::Error::other(format!(
            "no SKILL.md found under {}",
            root.display()
        )));
    }
    let target_root = agent_dir.join("skills");
    if !force
        && let Some(skill) = found
            .skills
            .iter()
            .find(|skill| target_root.join(&skill.name).exists())
    {
        return Err(io::Error::other(format!(
            "skill \"{}\" already exists at {} (use --force to replace it)",
            skill.name,
            target_root.join(&skill.name).display()
        )));
    }
    for skill in &found.skills {
        let text = fs::read_to_string(&skill.file_path)?;
        let blocking: Vec<String> = scan::scan(&text)
            .into_iter()
            .filter(|finding| finding.severity == scan::Severity::Block)
            .map(|finding| format!("  {}: {finding}", skill.name))
            .collect();
        if !blocking.is_empty() {
            return Err(io::Error::other(format!(
                "the safety scan refused the pack:\n{}",
                blocking.join("\n")
            )));
        }
    }
    fs::create_dir_all(&target_root)?;
    let mut installed = Vec::new();
    for skill in &found.skills {
        let target = target_root.join(&skill.name);
        let file = target.join(super::claude_skills::SKILL_FILE);
        if target.exists() {
            if history::versions(agent_dir, DefinitionKind::Skill, &skill.name).is_empty()
                && let Ok(current) = fs::read_to_string(&file)
            {
                history::append(
                    agent_dir,
                    DefinitionKind::Skill,
                    &skill.name,
                    &file,
                    &current,
                    "original",
                    None,
                )?;
            }
            replace_dir(&skill.base_dir, &target)?;
        } else {
            copy_dir(&skill.base_dir, &target)?;
        }
        if let Ok(text) = fs::read_to_string(&file) {
            history::append(
                agent_dir,
                DefinitionKind::Skill,
                &skill.name,
                &file,
                &text,
                "install",
                None,
            )?;
        }
        installed.push(InstalledSkill {
            name: skill.name.clone(),
            trust: trust_labels(&target),
            dir: target,
        });
    }
    Ok(installed)
}

/// A private scratch directory for one install.
fn temp_dir() -> io::Result<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let dir = std::env::temp_dir().join(format!("pa-skills-install-{stamp}"));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Copy `source` into the not-yet-existing `target`, then swap it in over
/// the existing skill directory.
fn replace_dir(source: &Path, target: &Path) -> io::Result<()> {
    let staged = target.with_extension("replacing");
    if staged.exists() {
        fs::remove_dir_all(&staged)?;
    }
    copy_dir(source, &staged)?;
    fs::remove_dir_all(target)?;
    fs::rename(&staged, target)
}

/// Recursively copy a directory, preserving file modes. Symlinks are
/// skipped (a shared pack must not pull in files it points at), and so is
/// a `.git` directory (a cloned repository whose root is the skill).
fn copy_dir(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        if kind.is_symlink() || entry.file_name() == ".git" {
            continue;
        }
        if kind.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::skills::{SkillKind, SourceInfo, SourceOrigin, SourceScope};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    fn scratch(name: &str) -> PathBuf {
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pa-pack-test-{name}-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(dir: &Path, name: &str) {
        fs::create_dir_all(dir.join(name)).unwrap();
        fs::write(
            dir.join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: A packed test skill\n---\nBody.\n"),
        )
        .unwrap();
        fs::write(dir.join(name).join("helper.sh"), "echo hi\n").unwrap();
    }

    fn skill_at(dir: &Path, name: &str) -> Skill {
        let base_dir = dir.join(name);
        Skill {
            name: name.to_string(),
            description: "A packed test skill".to_string(),
            file_path: base_dir.join("SKILL.md"),
            base_dir,
            source_info: SourceInfo {
                path: String::new(),
                source: "user".to_string(),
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
    fn export_then_install_roundtrips_and_refuses_replacement() {
        let source = scratch("source");
        write_skill(&source, "roundtrip-skill");
        let out = source.join("roundtrip-skill.skill.tgz");
        export_skill(&skill_at(&source, "roundtrip-skill"), &out).unwrap();

        let agent = scratch("agent");
        let installed = install(&PackSource::Tarball(out.clone()), &agent, false).unwrap();
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].name, "roundtrip-skill");
        let target = agent.join("skills").join("roundtrip-skill");
        assert!(target.join("SKILL.md").is_file());
        assert!(target.join("helper.sh").is_file());

        let again = install(&PackSource::Tarball(out), &agent, false);
        assert!(again.is_err());
        let forced = install(
            &PackSource::Tarball(source.join("roundtrip-skill.skill.tgz")),
            &agent,
            true,
        );
        assert!(forced.is_ok());

        fs::remove_dir_all(&source).ok();
        fs::remove_dir_all(&agent).ok();
    }

    #[test]
    fn a_directory_source_installs_its_skills() {
        let source = scratch("dir-source");
        write_skill(&source, "dir-skill-one");
        write_skill(&source, "dir-skill-two");

        let agent = scratch("agent-dir");
        let installed = install(&PackSource::Directory(source.clone()), &agent, false).unwrap();
        assert_eq!(installed.len(), 2);
        assert!(
            agent
                .join("skills")
                .join("dir-skill-one")
                .join("SKILL.md")
                .is_file()
        );
        assert!(
            agent
                .join("skills")
                .join("dir-skill-two")
                .join("SKILL.md")
                .is_file()
        );

        fs::remove_dir_all(&source).ok();
        fs::remove_dir_all(&agent).ok();
    }

    #[test]
    fn a_refused_install_copies_nothing() {
        let source = scratch("partial");
        write_skill(&source, "partial-a");
        write_skill(&source, "partial-b");
        let agent = scratch("agent-partial");
        write_skill(&agent.join("skills"), "partial-b");

        let result = install(&PackSource::Directory(source.clone()), &agent, false);
        assert!(result.is_err());
        assert!(!agent.join("skills").join("partial-a").exists());

        fs::remove_dir_all(&source).ok();
        fs::remove_dir_all(&agent).ok();
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_in_a_pack_are_not_followed() {
        let source = scratch("links");
        write_skill(&source, "linked-skill");
        let outside = source.join("outside-secret.txt");
        fs::write(&outside, "secret\n").unwrap();
        std::os::unix::fs::symlink(&outside, source.join("linked-skill").join("leak.txt")).unwrap();

        let agent = scratch("agent-links");
        install(&PackSource::Directory(source.clone()), &agent, false).unwrap();
        let target = agent.join("skills").join("linked-skill");
        assert!(target.join("SKILL.md").is_file());
        assert!(!target.join("leak.txt").exists());

        fs::remove_dir_all(&source).ok();
        fs::remove_dir_all(&agent).ok();
    }

    #[test]
    fn installs_report_what_a_skill_can_do() {
        let source = scratch("trust");
        write_skill(&source, "plain-skill");
        fs::remove_file(source.join("plain-skill").join("helper.sh")).unwrap();
        write_skill(&source, "tool-skill");
        let tool = source.join("tool-skill");
        let text = fs::read_to_string(tool.join("SKILL.md")).unwrap().replacen(
            "---\n",
            "---\nallowed-tools: Bash\n",
            1,
        );
        fs::write(tool.join("SKILL.md"), text).unwrap();
        fs::write(tool.join("run.sh"), "echo hi\n").unwrap();
        let agent = scratch("agent-trust");
        let installed = install(&PackSource::Directory(source.clone()), &agent, false).unwrap();
        let labels = |name: &str| {
            installed
                .iter()
                .find(|skill| skill.name == name)
                .unwrap()
                .trust
                .clone()
        };
        assert!(labels("plain-skill").is_empty());
        let tool_labels = labels("tool-skill");
        assert!(
            tool_labels
                .iter()
                .any(|label| label.starts_with("Can run code without asking (pre-approves: Bash)")),
            "{tool_labels:?}"
        );
        assert!(
            tool_labels
                .iter()
                .any(|label| label == "Ships scripts: helper.sh, run.sh"),
            "{tool_labels:?}"
        );
        fs::remove_dir_all(&source).ok();
        fs::remove_dir_all(&agent).ok();
    }

    #[test]
    fn a_pack_carrying_a_secret_is_refused() {
        let source = scratch("secret");
        write_skill(&source, "leaky-skill");
        let file = source.join("leaky-skill").join("SKILL.md");
        let text = fs::read_to_string(&file).unwrap() + &format!("token ghp_{}\n", "a".repeat(36));
        fs::write(&file, text).unwrap();
        let agent = scratch("agent-secret");
        let refused = install(&PackSource::Directory(source.clone()), &agent, false);
        assert!(refused.unwrap_err().to_string().contains("safety scan"));
        assert!(!agent.join("skills").join("leaky-skill").exists());
        fs::remove_dir_all(&source).ok();
        fs::remove_dir_all(&agent).ok();
    }

    #[test]
    fn a_source_without_skills_is_rejected() {
        let source = scratch("empty");
        let agent = scratch("agent-empty");
        let result = install(&PackSource::Directory(source.clone()), &agent, false);
        assert!(result.is_err());
        fs::remove_dir_all(&source).ok();
        fs::remove_dir_all(&agent).ok();
    }

    #[test]
    fn urls_clone_and_paths_stay_local() {
        assert!(matches!(
            pack_source("https://example.com/skills.git", Path::new("/x")),
            PackSource::Git(_)
        ));
        assert!(matches!(
            pack_source("git@github.com:cole/skills.git", Path::new("/x")),
            PackSource::Git(_)
        ));
        assert!(matches!(
            pack_source("pack.tgz", Path::new("/x")),
            PackSource::Tarball(path) if path == Path::new("/x/pack.tgz")
        ));
        assert!(matches!(
            pack_source("/abs/skills", Path::new("/x")),
            PackSource::Directory(path) if path == Path::new("/abs/skills")
        ));
    }
}
