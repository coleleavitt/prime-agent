//! Memory files: \`*.md\` in a directory, except its \`MEMORY.md\` index. One
//! file is one record: frontmatter \`name\`, \`description\` and \`type\`, then the
//! body (the description leads the content).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::record::{MemoryRecord, Owner, Source};

/// The memory files of \`dir\` (\`*.md\` except \`MEMORY.md\`), unsorted.
pub(crate) fn markdown_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path.extension().is_some_and(|ext| ext == "md")
                && path.file_name().is_some_and(|name| name != "MEMORY.md")
        })
        .collect()
}

/// The directories directly inside \`dir\`, as (name, path).
pub(crate) fn subdirs(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .collect()
}

/// A file's name without its extension.
pub(crate) fn stem_of(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// One memory file as a mirror record under \`key\`. \`None\` when the file
/// cannot be read.
pub(crate) fn file_record(
    path: &Path,
    origin: &str,
    source: Source,
    key: String,
    slug: Option<String>,
) -> Option<MemoryRecord> {
    let text = std::fs::read_to_string(path).ok()?;
    let stem = stem_of(path);
    let (front, body) = split_frontmatter(&text);
    let field = |name: &str| front.get(name).cloned().filter(|value| !value.is_empty());
    let description = field("description");
    let content = match description {
        Some(description) if !body.trim().is_empty() => {
            format!("{description}\n{}", body.trim())
        }
        Some(description) => description,
        None => body.trim().to_string(),
    };
    Some(MemoryRecord {
        key,
        source,
        owner: Owner::Mirror,
        origin: origin.to_string(),
        memory_id: None,
        session_id: None,
        project: None,
        slug,
        title: field("name").unwrap_or_else(|| stem.clone()),
        content,
        path: path.display().to_string(),
        category: field("type"),
        updated_at: modified_iso(path),
        declared_superseded_by: None,
    })
}

fn modified_iso(path: &Path) -> String {
    let millis = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
    pa_ledger::iso_from_millis(millis)
}

/// A leading \`---\` block's flat \`key: value\` lines, and the rest of the
/// text. Nested keys are folded in by name.
fn split_frontmatter(text: &str) -> (HashMap<String, String>, &str) {
    let mut fields = HashMap::new();
    let Some(rest) = text.strip_prefix("---\n") else {
        return (fields, text);
    };
    let Some(end) = rest.find("\n---") else {
        return (fields, text);
    };
    for line in rest[..end].lines() {
        if let Some((key, value)) = line.trim().split_once(':') {
            fields
                .entry(key.trim().to_string())
                .or_insert_with(|| value.trim().trim_matches('"').to_string());
        }
    }
    let body = rest[end + 4..].trim_start_matches(['-', '\n']);
    (fields, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_is_skipped_and_only_markdown_counts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("MEMORY.md"), "- [x](x.md)\n").unwrap();
        std::fs::write(dir.path().join("note.md"), "body\n").unwrap();
        std::fs::write(dir.path().join("note.txt"), "body\n").unwrap();
        let names: Vec<String> = markdown_files(dir.path())
            .iter()
            .map(|path| stem_of(path))
            .collect();
        assert_eq!(names, ["note"]);
    }

    #[test]
    fn frontmatter_fields_lead_the_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tooling.md");
        std::fs::write(
            &path,
            "---\nname: tooling\ndescription: build with mold\nmetadata:\n  type: project\n---\n\nBody line.\n",
        )
        .unwrap();
        let record = file_record(
            &path,
            "origin",
            Source::ProjectFile,
            "file:-work-repo/tooling".to_string(),
            Some("-work-repo".to_string()),
        )
        .unwrap();
        assert_eq!(record.title, "tooling");
        assert_eq!(record.content, "build with mold\nBody line.");
        assert_eq!(record.category.as_deref(), Some("project"));
        assert_eq!(record.owner, Owner::Mirror);
        assert_eq!(record.origin, "origin");
        assert_eq!(record.slug.as_deref(), Some("-work-repo"));
    }
}