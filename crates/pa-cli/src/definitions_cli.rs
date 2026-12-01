//! What `prime-agent skills` and `prime-agent teammates` share for editing
//! definitions: open a text in the editor, save through the scan and the
//! version history, list and restore versions, and move a removed
//! definition into the history's trash.

use std::path::{Path, PathBuf};

use pa_core::definitions::{self, DefinitionKind, SaveError, Severity, diff, history};

/// The text to save for `path`: `--file`'s contents, or the file after
/// the user edits a copy in `$VISUAL`/`$EDITOR`. `Ok(None)` when the edit
/// changed nothing.
pub(crate) fn edited_text(path: &Path, file: Option<&Path>) -> Result<Option<String>, String> {
    let current = std::fs::read_to_string(path).unwrap_or_default();
    let text = if let Some(file) = file {
        std::fs::read_to_string(file)
            .map_err(|error| format!("read {}: {error}", file.display()))?
    } else {
        let copy = std::env::temp_dir().join(format!(
            "pa-edit-{}-{}",
            std::process::id(),
            path.file_name()
                .map_or_else(|| "definition.md".into(), |name| name.to_string_lossy())
        ));
        std::fs::write(&copy, &current)
            .map_err(|error| format!("write {}: {error}", copy.display()))?;
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "vi".to_string());
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("sh")
            .arg(&copy)
            .status()
            .map_err(|error| format!("run {editor}: {error}"))?;
        if !status.success() {
            return Err(format!(
                "{editor} exited with {status}; your copy is at {}",
                copy.display()
            ));
        }
        let text = std::fs::read_to_string(&copy)
            .map_err(|error| format!("read {}: {error}", copy.display()))?;
        let _ = std::fs::remove_file(&copy);
        text
    };
    Ok((text != current).then_some(text))
}

/// Save `text` and report it; the exit code.
pub(crate) fn save_and_report(
    agent_dir: &Path,
    kind: DefinitionKind,
    name: &str,
    path: &Path,
    text: &str,
    source: &str,
    reason: Option<&str>,
) -> i32 {
    match definitions::save(agent_dir, kind, name, path, text, source, reason) {
        Ok(saved) => {
            println!(
                "{name} saved as version {} ({})",
                saved.version,
                path.display()
            );
            for warning in saved
                .warnings
                .iter()
                .filter(|finding| finding.severity == Severity::Warn)
            {
                println!("  warning: {warning}");
            }
            0
        }
        Err(error @ SaveError::Blocked(_)) => {
            eprintln!("{name} was not saved: {error}");
            1
        }
        Err(SaveError::Io(message)) => {
            eprintln!("{name} was not saved: {message}");
            1
        }
    }
}

/// `history NAME [--show N]`: the versions, or one version's text.
pub(crate) fn print_history(
    agent_dir: &Path,
    kind: DefinitionKind,
    name: &str,
    show: Option<u32>,
) -> i32 {
    let versions = history::versions(agent_dir, kind, name);
    if versions.is_empty() {
        println!("{name} has no recorded versions yet (one is recorded on its first save)");
        return 0;
    }
    if let Some(number) = show {
        let Some(version) = versions.iter().find(|version| version.version == number) else {
            eprintln!("{name} has no version {number}");
            return 1;
        };
        print!("{}", version.text);
        return 0;
    }
    let last = versions.last().map(|version| version.version);
    for version in &versions {
        let current = if Some(version.version) == last {
            "  (latest)"
        } else {
            ""
        };
        let reason = version.reason.as_deref().map_or(String::new(), |reason| {
            format!(" — {}", one_line(reason, 80))
        });
        println!(
            "v{:<4} {}  {:<14}{reason}{current}",
            version.version, version.at, version.source
        );
    }
    0
}

/// `rollback NAME [VERSION]`: save an earlier version's text again (the
/// version before the latest by default), to `path` or, for a removed
/// definition, to where that version was saved.
pub(crate) fn rollback(
    agent_dir: &Path,
    kind: DefinitionKind,
    name: &str,
    path: Option<&Path>,
    version: Option<u32>,
) -> i32 {
    let versions = history::versions(agent_dir, kind, name);
    let target = match version {
        Some(number) => versions.iter().find(|row| row.version == number),
        None => versions.iter().rev().nth(1),
    };
    let Some(target) = target else {
        eprintln!(
            "{name} has no {} to roll back to; `history {name}` lists its versions",
            version.map_or_else(
                || "earlier version".to_string(),
                |number| format!("version {number}")
            ),
        );
        return 1;
    };
    let path = path.map_or_else(|| PathBuf::from(&target.path), Path::to_path_buf);
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    let changes = diff::unified(&current, &target.text, 2);
    if changes.is_empty() {
        println!("{name} already holds version {}", target.version);
        return 0;
    }
    print!("{changes}");
    let reason = format!("rolled back to v{}", target.version);
    save_and_report(
        agent_dir,
        kind,
        name,
        &path,
        &target.text,
        "rollback",
        Some(&reason),
    )
}

/// Move a definition (`path`: its file or skill directory; `file`: the
/// definition file inside it) into the history's trash.
pub(crate) fn remove(
    agent_dir: &Path,
    kind: DefinitionKind,
    name: &str,
    path: &Path,
    file: &Path,
) -> i32 {
    match history::trash(agent_dir, kind, name, path, file) {
        Ok(moved) => {
            println!(
                "{name} removed; kept at {} (prime-agent {} rollback {name} restores its text)",
                moved.display(),
                match kind {
                    DefinitionKind::Skill => "skills",
                    DefinitionKind::Teammate => "teammates",
                    DefinitionKind::Rule => "user-rules",
                }
            );
            0
        }
        Err(error) => {
            eprintln!("could not remove {name}: {error}");
            1
        }
    }
}

/// A footer for `list` when proposals wait for review.
pub(crate) fn print_pending_footer(agent_dir: &Path) {
    let pending = pa_core::definitions::proposals::list(agent_dir).len();
    if pending > 0 {
        println!(
            "\n{pending} proposed change{} to your skills, teammates or rules wait{} for review: prime-agent proposals",
            if pending == 1 { "" } else { "s" },
            if pending == 1 { "s" } else { "" }
        );
    }
}

pub(crate) fn one_line(text: &str, limit: usize) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let mut out: String = line.chars().take(limit).collect();
    if line.chars().count() > limit {
        out.push('…');
    }
    out
}
