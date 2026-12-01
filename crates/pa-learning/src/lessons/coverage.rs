//! Whether the user's own skill already says a lesson: a lint name or an
//! error code in its `SKILL.md` or under its `references/`. A line the skill
//! has is not repeated in the companion, and not proposed.

use std::path::{Path, PathBuf};

use regex::Regex;

/// The most the references are read (bytes), so one huge file cannot stall a pass.
const MAX_REFERENCE_BYTES: u64 = 8 * 1024 * 1024;
/// How deep below `references/` the walk goes.
const MAX_DEPTH: usize = 3;

/// A skill's text: its `SKILL.md` and every markdown file below `references/`.
#[derive(Debug, Clone)]
pub struct OwnerSkill {
    skill_file: PathBuf,
    skill_text: String,
    all_text: String,
}

fn collect_markdown(dir: &Path, depth: usize, budget: &mut u64, out: &mut String) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() && depth < MAX_DEPTH {
            collect_markdown(&path, depth + 1, budget, out);
        } else if path.extension().is_some_and(|ext| ext == "md")
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            let size = u64::try_from(text.len()).unwrap_or(u64::MAX);
            if size > *budget {
                return;
            }
            *budget -= size;
            out.push_str(&text);
            out.push('\n');
        }
    }
}

/// A skill directory's name: no path separator or dot can leave the root.
fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
}

impl OwnerSkill {
    /// The skill `name` under the first of `roots` that has a
    /// `<root>/<name>/SKILL.md`.
    #[must_use]
    pub fn find(roots: &[PathBuf], name: &str) -> Option<Self> {
        if !is_valid_skill_name(name) {
            return None;
        }
        roots.iter().find_map(|root| {
            let dir = root.join(name);
            let skill_file = dir.join("SKILL.md");
            let skill_text = std::fs::read_to_string(&skill_file).ok()?;
            let mut all_text = skill_text.clone();
            let mut budget = MAX_REFERENCE_BYTES;
            collect_markdown(&dir.join("references"), 0, &mut budget, &mut all_text);
            Some(Self {
                skill_file,
                skill_text,
                all_text,
            })
        })
    }

    #[must_use]
    pub fn skill_file(&self) -> &Path {
        &self.skill_file
    }

    #[must_use]
    pub fn skill_text(&self) -> &str {
        &self.skill_text
    }

    /// Whether the skill names what `key` is about: the lint of a clippy
    /// key, the code of a rustc key. A key of another tool is never covered.
    #[must_use]
    pub fn covers(&self, key: &str) -> bool {
        let token = match key.split(':').collect::<Vec<_>>()[..] {
            ["clippy", lint, ..] => lint,
            ["rustc", code, ..] => code,
            _ => return false,
        };
        Regex::new(&format!(r"\b{}\b", regex::escape(token)))
            .is_ok_and(|word| word.is_match(&self.all_text))
    }
}
