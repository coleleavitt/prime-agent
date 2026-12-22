//! The historian: one side-model call folds a range of old history into
//! compartments with four tiers of detail. The prompt condenses
//! magic-context's compartment agent (`historian-prompt.source.md`: the
//! P1-P4 ladder, importance as a decay rate, anchors verbatim, first person,
//! no invention). A reply is published only whole: every compartment
//! parsed, in order, inside the range.

use std::sync::OnceLock;

use regex::Regex;

use crate::state::Compartment;
use crate::transform::Job;

/// The historian's system prompt.
pub(crate) const HISTORIAN_SYSTEM_PROMPT: &str = r#"You are the historian of a coding agent's session. You receive a contiguous span of the session's older transcript and fold it into compartments: consecutive episodes, each a coherent unit of work (one investigation, one fix, one decision). The agent will later read only your compartments instead of the raw span, so they must carry everything it may need.

Transcript lines: "§N§ U:" a user message with its tag N, "A:" the agent's reply or code cell ("[call python_repl] <code>"), "§N§ T:" a tool output with its tag N (long outputs are cut and end in "[...]").

Output only this XML, nothing before or after it:
<compartments>
<compartment start="N" end="M" title="short title" importance="1-100">
<p1>What happened, in full: every anchor kept verbatim (file paths, functions, commands, flags, error messages, numbers, commit hashes, URLs) and the user's own words quoted when they set direction.</p1>
<p2>The same episode with only its canonical anchors: what was done, what came out, the decision.</p2>
<p3>Outcome and key decision in one or two sentences.</p3>
<p4>One fragment: the single anchor worth remembering.</p4>
</compartment>
</compartments>

Rules:
- start and end are tag numbers from the transcript; compartments are in order, do not overlap, and together cover the whole span from its first tag to its last.
- Write in the first person as the agent ("I traced...", "the user asked me to...").
- importance is how slowly the episode should fade: 80-100 for user preferences, corrections, decisions and facts later work depends on; 40-60 for ordinary progress; 1-30 for dead ends and noise.
- Never invent anything the transcript does not show. Keep commit hashes, paths and numbers exact at every tier that mentions them.
- Never copy secrets, tokens, passwords or keys; write [secret] instead.
- Prefer fewer, larger compartments to many small ones: roughly one per 3-15 user turns."#;

/// The user message of one run.
pub(crate) fn prompt(job: &Job) -> String {
    format!(
        "Fold this span (tags §{}§ to §{}§) into compartments.\n\n<transcript>\n{}</transcript>",
        job.first_tag, job.last_tag, job.transcript
    )
}

fn compartment_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?s)<compartment\s+([^>]*)>(.*?)</compartment>")
            .expect("the compartment pattern is a valid regex")
    })
}

fn attribute(attributes: &str, name: &str) -> Option<String> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(r#"\b(\w+)\s*=\s*"([^"]*)""#)
                .expect("the attribute pattern is a valid regex")
        })
        .captures_iter(attributes)
        .find(|captures| &captures[1] == name)
        .map(|captures| captures[2].trim().to_string())
}

fn tier(body: &str, name: &str) -> String {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    body.find(&open)
        .and_then(|start| {
            let rest = &body[start + open.len()..];
            rest.find(&close).map(|end| rest[..end].trim().to_string())
        })
        .unwrap_or_default()
}

/// The compartments of `reply` for `job`: the first opens the chunk at its
/// start key, the last closes it at its end key.
///
/// The model's ranges are repaired rather than trusted: a reversed range is
/// swapped, ranges are clamped into the span and put in tag order, and a
/// compartment that overlaps its predecessor starts after it (or, when it
/// lies inside it, is merged into it). Interior boundaries only decide which
/// summary stands for which tags, and the first and last are pinned to the
/// span anyway, so a misnumbered reply still folds (the 2026-11-20 logs lost
/// whole folds to `§293§-§278§` and to an overlap).
///
/// # Errors
///
/// When the reply holds no compartment, or one lacks a numeric range or
/// `<p1>`.
pub(crate) fn parse(reply: &str, job: &Job) -> anyhow::Result<Vec<Compartment>> {
    let mut parsed = Vec::new();
    for captures in compartment_pattern().captures_iter(reply) {
        let (attributes, body) = (&captures[1], &captures[2]);
        let range = |name: &str| -> anyhow::Result<u32> {
            attribute(attributes, name)
                .and_then(|value| value.trim_matches('§').parse().ok())
                .ok_or_else(|| anyhow::anyhow!("a compartment has no numeric {name}"))
        };
        let (mut start, mut end) = (range("start")?, range("end")?);
        if start > end {
            std::mem::swap(&mut start, &mut end);
        }
        let start = start.clamp(job.first_tag, job.last_tag);
        let end = end.clamp(job.first_tag, job.last_tag);
        let tiers = [
            tier(body, "p1"),
            tier(body, "p2"),
            tier(body, "p3"),
            tier(body, "p4"),
        ];
        if tiers[0].is_empty() {
            anyhow::bail!("compartment §{start}§-§{end}§ has no <p1>");
        }
        parsed.push(Compartment {
            start_key: None,
            end_key: None,
            start_tag: start,
            end_tag: end,
            title: attribute(attributes, "title").unwrap_or_else(|| format!("§{start}§-§{end}§")),
            importance: attribute(attributes, "importance")
                .and_then(|value| value.parse().ok())
                .unwrap_or(50)
                .clamp(1, 100),
            created_ms: 0,
            tiers,
        });
    }
    parsed.sort_by_key(|compartment| (compartment.start_tag, compartment.end_tag));
    let mut compartments: Vec<Compartment> = Vec::with_capacity(parsed.len());
    for mut compartment in parsed {
        if let Some(previous) = compartments.last_mut()
            && compartment.start_tag <= previous.end_tag
        {
            if compartment.end_tag <= previous.end_tag {
                // Inside its predecessor: one summary for the shared tags.
                for (into, from) in previous.tiers.iter_mut().zip(&compartment.tiers) {
                    if !from.is_empty() {
                        if !into.is_empty() {
                            into.push(' ');
                        }
                        into.push_str(from);
                    }
                }
                continue;
            }
            compartment.start_tag = previous.end_tag + 1;
        }
        if let Some(previous) = compartments.last_mut()
            && compartment.start_tag > previous.end_tag + 1
        {
            // The fold hides everything from the first start to the last end,
            // so an uncovered gap would vanish without a summary.
            previous.end_tag = compartment.start_tag - 1;
        }
        compartments.push(compartment);
    }
    let Some(first) = compartments.first_mut() else {
        anyhow::bail!("the historian returned no compartment");
    };
    first.start_key = Some(job.start_key.clone());
    first.start_tag = job.first_tag;
    if let Some(last) = compartments.last_mut() {
        last.end_key = Some(job.end_key.clone());
        last.end_tag = job.last_tag;
    }
    Ok(compartments)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> Job {
        Job {
            after: None,
            start_key: "k10".into(),
            end_key: "k40".into(),
            first_tag: 10,
            last_tag: 40,
            tokens: 0,
            transcript: String::new(),
        }
    }

    fn compartment(start: &str, end: &str, title: &str) -> String {
        format!(
            r#"<compartment start="{start}" end="{end}" title="{title}" importance="70"><p1>{title} detail</p1><p4>{title}</p4></compartment>"#
        )
    }

    #[test]
    fn gap_between_compartments_is_covered() {
        let reply = format!(
            "<compartments>{}{}</compartments>",
            compartment("10", "20", "a"),
            compartment("30", "40", "b")
        );
        let parsed = parse(&reply, &job()).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!((parsed[0].start_tag, parsed[0].end_tag), (10, 29));
        assert_eq!((parsed[1].start_tag, parsed[1].end_tag), (30, 40));
        assert_eq!(parsed[0].start_key.as_deref(), Some("k10"));
        assert_eq!(parsed[1].end_key.as_deref(), Some("k40"));
    }

    #[test]
    fn attributes_parse_with_section_marks_and_spacing() {
        let reply = r#"<compartments><compartment start = "§12§" end="§40§" title=" Fix build " importance="90"><p1>x</p1></compartment></compartments>"#;
        let parsed = parse(reply, &job()).unwrap();
        assert_eq!(parsed[0].title, "Fix build");
        assert_eq!(parsed[0].importance, 90);
        assert_eq!(parsed[0].start_tag, 10);
    }

    #[test]
    fn missing_p1_is_an_error() {
        let reply = r#"<compartments><compartment start="10" end="40" title="t"><p2>x</p2></compartment></compartments>"#;
        assert!(parse(reply, &job()).is_err());
    }
}
