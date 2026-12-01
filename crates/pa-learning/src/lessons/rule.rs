//! A draft bash rule from a tool-misuse episode: the command that failed is
//! the `bad` example, the command that then ran clean the `good` one. Only a
//! CLI's unknown option or subcommand qualifies, where one regex pins the
//! mistake (the program, then the word) and the clean command does not
//! match it; the rule store's own self-test refuses anything else.

use pa_ledger::{COMMAND_FIX_PATH, Episode};

/// The draft rule for a `cli:<program>:unknown-flag|unknown-subcommand:<word>`
/// key: its id and YAML. `None` when the episode lacks either command or the
/// key is of another kind.
#[must_use]
pub fn draft_rule(
    key: &str,
    episode: &Episode,
    sessions: usize,
    date: &str,
) -> Option<(String, String)> {
    let mut parts = key.splitn(4, ':');
    let (Some("cli"), Some(program), Some(kind), Some(word)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let noun = match kind {
        "unknown-flag" => "option",
        "unknown-subcommand" => "subcommand",
        _ => return None,
    };
    let bad = episode.command.as_deref()?;
    let good = &episode
        .fix
        .iter()
        .find(|hunk| hunk.path == COMMAND_FIX_PATH)?
        .diff;
    let slug = |text: &str| {
        text.to_lowercase()
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-")
    };
    let id = format!("lesson-{}-{}", slug(program), slug(word));
    let pattern = format!(
        r"\b{}\b[^;&|\n]*\s{}(?:[\s=]|$)",
        regex::escape(program),
        regex::escape(word)
    );
    let json = |text: &str| serde_json::to_string(text).unwrap_or_default();
    let message = format!(
        "`{program}` has no {noun} `{word}` (fixed in {sessions} sessions). It ran clean as: {good}"
    );
    let note = format!("key {key}, {sessions} sessions");
    let yaml = format!(
        "id: {id}\nscope: bash\nmatch:\n  regex: '{}'\naction: remind\nmessage: {}\ndescription: {}\nbad: [{}]\ngood: [{}]\nprovenance: {{source: lessons, date: '{date}', note: {}}}\n",
        pattern.replace('\'', "''"),
        json(&message),
        json(&format!(
            "A tool misuse that {sessions} sessions made and fixed."
        )),
        json(bad),
        json(good),
        json(&note),
    );
    Some((id, yaml))
}
