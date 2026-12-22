//! Harness relevance ranking and prompt rendering (query terms, scoring,
//! digest formatting).

use std::collections::HashMap;

use sha2::{Digest, Sha256};

use super::{
    DEFAULT_OVERVIEW_CONTENT_LIMIT,
    DEFAULT_OVERVIEW_ENTRY_LIMIT,
    DEFAULT_OVERVIEW_REFINEMENT_LIMIT,
    HarnessEntry,
    HarnessState,
    REFINEMENT_KINDS,
    RefinementKind,
    compact_harness_text,
};

/// Term -> weight, built from task signal (goal, recent messages).
pub type HarnessQueryTerms = HashMap<String, f64>;

fn is_cjk(char: char) -> bool {
    matches!(char as u32,
        0x3040..=0x30ff
        | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff
        | 0xf900..=0xfaff
        | 0xac00..=0xd7af
        | 0x20000..=0x2a6df
        | 0x2a700..=0x2b73f
        | 0x2b740..=0x2b81f
        | 0x2b820..=0x2ceaf
        | 0x2ceb0..=0x2ebef
        | 0x2ebf0..=0x2ee5f
        | 0x2f800..=0x2fa1f
        | 0x30000..=0x3134f
        | 0x31350..=0x323af
        | 0x323b0..=0x3347f)
}

/// Tokenize text into lowercase query terms: word runs of letters/digits/marks
/// (>= 4 chars), CJK runs as overlapping bigrams.
///
/// # Panics
///
/// The `next().unwrap()` cannot fire: the run is checked non-empty first.
#[must_use]
pub fn harness_query_terms(text: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut run = String::new();
    let flush_run = |run: &mut String, terms: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        let mut segment = String::new();
        let mut segment_is_cjk = is_cjk(run.chars().next().unwrap());
        for char in run.chars() {
            if is_cjk(char) == segment_is_cjk {
                segment.push(char);
            } else {
                push_segment(&segment, segment_is_cjk, terms);
                segment.clear();
                segment.push(char);
                segment_is_cjk = !segment_is_cjk;
            }
        }
        push_segment(&segment, segment_is_cjk, terms);
        run.clear();
    };
    for char in text.to_lowercase().chars() {
        if char.is_alphabetic() || char.is_numeric() || char.is_alphanumeric() {
            run.push(char);
        } else {
            flush_run(&mut run, &mut terms);
        }
    }
    flush_run(&mut run, &mut terms);
    // Distinct terms, order preserved.
    let mut seen: Vec<String> = Vec::new();
    terms.retain(|term| {
        if seen.contains(term) {
            false
        } else {
            seen.push(term.clone());
            true
        }
    });
    terms
}

fn push_segment(segment: &str, is_cjk_segment: bool, terms: &mut Vec<String>) {
    if segment.is_empty() {
        return;
    }
    if is_cjk_segment {
        let chars: Vec<char> = segment.chars().collect();
        if chars.len() == 1 {
            terms.push(segment.to_string());
        } else {
            for window in chars.windows(2) {
                terms.push(window.iter().collect());
            }
        }
    } else if segment.chars().count() >= 4 {
        terms.push(segment.to_string());
    }
}

/// Inverse document frequency per query term over the entries being ranked:
/// `ln(1 + documents / matches)` — rare distinctive terms outrank ubiquitous
/// ones; terms matching no entry are absent (they cannot score anything).
#[must_use]
pub fn harness_query_term_idf(
    entries: &[HarnessEntry],
    terms: &HarnessQueryTerms,
) -> HarnessQueryTerms {
    let mut idf = HarnessQueryTerms::new();
    if terms.is_empty() {
        return idf;
    }
    let mut matches: HashMap<&str, usize> = HashMap::new();
    for entry in entries {
        let title = entry.title.to_lowercase();
        let content = entry.content.to_lowercase();
        let identifier = format!("{} {}", entry.path.to_lowercase(), entry.id.to_lowercase());
        for term in terms.keys() {
            if title.contains(term.as_str())
                || content.contains(term.as_str())
                || identifier.contains(term.as_str())
            {
                *matches.entry(term.as_str()).or_insert(0) += 1;
            }
        }
    }
    for (term, document_frequency) in matches {
        idf.insert(
            term.to_string(),
            (1.0 + entries.len() as f64 / document_frequency as f64).ln(),
        );
    }
    idf
}

/// Score one entry against query terms: weighted per-term overlap across
/// title/content/identifier fields (coverage weighted, not repetition),
/// each term discounted by its document frequency in the ranked corpus
/// (`idf`; a missing map weights every term at 1).
#[must_use]
pub fn score_harness_entry_for_query(
    entry: &HarnessEntry,
    terms: &HarnessQueryTerms,
    idf: Option<&HarnessQueryTerms>,
) -> f64 {
    if terms.is_empty() {
        return 0.0;
    }
    let title = entry.title.to_lowercase();
    let content = entry.content.to_lowercase();
    let identifier = format!("{} {}", entry.path.to_lowercase(), entry.id.to_lowercase());
    let mut score = 0.0;
    for (term, weight) in terms {
        let mut fields = 0;
        if title.contains(term.as_str()) {
            fields += 1;
        }
        if content.contains(term.as_str()) {
            fields += 1;
        }
        if identifier.contains(term.as_str()) {
            fields += 1;
        }
        if fields > 0 {
            let term_idf = idf
                .and_then(|map| map.get(term.as_str()).copied())
                .unwrap_or(1.0);
            score += weight * term_idf * (1.0 + f64::from(fields - 1) * 0.5);
        }
    }
    score
}

fn entry_sort_key(entry: &HarnessEntry) -> String {
    format!("{}\0{}\0{}", entry.path, entry.title, entry.id)
}

/// The native digest order: relevance to the query terms when there are
/// any (ties by path, title, id), else path, title, id.
fn native_entry_order(
    a: &HarnessEntry,
    b: &HarnessEntry,
    query_terms: Option<&HarnessQueryTerms>,
    idf: Option<&HarnessQueryTerms>,
) -> std::cmp::Ordering {
    match query_terms {
        Some(terms) if !terms.is_empty() => {
            let by_score = score_harness_entry_for_query(b, terms, idf)
                .partial_cmp(&score_harness_entry_for_query(a, terms, idf))
                .unwrap_or(std::cmp::Ordering::Equal);
            if by_score != std::cmp::Ordering::Equal {
                return by_score;
            }
            entry_sort_key(a).cmp(&entry_sort_key(b))
        }
        _ => entry_sort_key(a).cmp(&entry_sort_key(b)),
    }
}

/// External ranking hook: gets this kind's enabled entries (already in
/// their native TF-IDF order) + the query terms, returns the ids to show
/// in order, best first. Length may be <= input length (a reranker can
/// drop a doc it has learned is unhelpful). Returning `None` falls back
/// to the native TF-IDF sort. A session's hook comes from an installed
/// feature (`crate::features::SessionFeature::harness_rerank_hook`).
pub type HarnessRerankHook = std::sync::Arc<
    dyn Fn(&[HarnessEntry], &HarnessQueryTerms) -> Option<Vec<String>> + Send + Sync,
>;

#[derive(Default)]
pub struct HarnessStatePromptOptions {
    pub max_entries_per_kind: Option<usize>,
    pub max_refinements: Option<usize>,
    pub max_content_length: Option<usize>,
    pub include_ipython_examples: Option<bool>,
    pub include_shell_examples: bool,
    pub include_refine_examples: Option<bool>,
    pub query_terms: Option<HarnessQueryTerms>,
    /// What installed features change about this render
    /// ([`super::prompt_hook`]); `None` (or an empty adjustment) renders the
    /// native digest byte for byte.
    pub adjustment: Option<super::prompt_hook::HarnessPromptAdjustment>,
    /// Pluggable reranker over harness entries (see [`HarnessRerankHook`]).
    /// `None` keeps the native TF-IDF order byte-for-byte.
    pub rerank_hook: Option<HarnessRerankHook>,
    /// When set, the render fills this buffer with the memory-kind entry
    /// IDs it actually included in the digest (post-rerank, post-truncate
    /// to `max_entries_per_kind`). The digest render persists it as a per-turn
    /// `digest_memories.jsonl` sidecar so a feature's feedback taps can
    /// attribute `Misled` signals to the exact memories shown when a
    /// failure or user correction follows.
    pub record_rendered_memory_ids: Option<std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
    /// Soft cap on the rendered digest in bytes. Lower-ranked entries and
    /// older refinement events that would cross it fold into the `+N more`
    /// lines. `None` renders without a cap, byte for byte.
    pub max_bytes: Option<usize>,
}

impl std::fmt::Debug for HarnessStatePromptOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HarnessStatePromptOptions")
            .field("max_entries_per_kind", &self.max_entries_per_kind)
            .field("max_refinements", &self.max_refinements)
            .field("max_content_length", &self.max_content_length)
            .field("include_ipython_examples", &self.include_ipython_examples)
            .field("include_shell_examples", &self.include_shell_examples)
            .field("include_refine_examples", &self.include_refine_examples)
            .field("query_terms", &self.query_terms)
            .field("adjustment", &self.adjustment)
            .field("rerank_hook", &self.rerank_hook.is_some())
            .field(
                "record_rendered_memory_ids",
                &self.record_rendered_memory_ids.is_some(),
            )
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
}

/// Render the harness state as the model-facing digest block. Strings must
/// stay byte-identical with the TS formatter.
#[must_use]
pub fn format_harness_state_for_prompt(
    state: &HarnessState,
    options: &HarnessStatePromptOptions,
) -> String {
    let max_entries_per_kind = options
        .max_entries_per_kind
        .unwrap_or(DEFAULT_OVERVIEW_ENTRY_LIMIT);
    let max_refinements = options
        .max_refinements
        .unwrap_or(DEFAULT_OVERVIEW_REFINEMENT_LIMIT);
    let max_content_length = options
        .max_content_length
        .unwrap_or(DEFAULT_OVERVIEW_CONTENT_LIMIT);
    let include_ipython = options.include_ipython_examples.unwrap_or(true);
    let include_refine = options.include_refine_examples.unwrap_or(include_ipython);

    let mut lines: Vec<String> = vec![
        "# Continual Harness State".to_string(),
        String::new(),
        "Local continual harness entries belong to this Prime Agent session. Global continual harness entries persist across Prime Agent sessions. Package continual harness entries are read-only overlays mounted from installed Prime Agent packages; they update or disappear with the package and are never copied into editable harness state.".to_string(),
        "Never update or delete a package entry with `/refine`; create an editable local or global entry with the same kind and id to override one. Package provenance lists the configured source, install scope, and package-relative file.".to_string(),
        "The continual harness entries below are compact summaries, not full descriptions. Use them as routing/context hints; inspect or refine the underlying continual harness entry only when detail matters.".to_string(),
        "Default to local continual harness refinement for current task progress, temporary blockers, and session coordination. Use global continual harness refinement only for stable cross-session lessons, durable user preferences, reusable skills/subagents, or explicitly project-qualified facts.".to_string(),
        "Use these continual harness prompt notes, memories, skills, and subagent specs when they are relevant. The base system prompt is immutable; prompt entries below are supplemental notes only.".to_string(),
        String::new(),
        if include_refine {
            "When to call `await refine.run()`: after a repeated failure, a reusable tactic emerges, a repeated delegation role should become a subagent spec, a repeated procedure should become a skill, a durable fact/preference should become a memory, a narrow behavioral policy should become a prompt addendum, a user corrects behavior that should persist locally or globally, validation shows a continual harness entry is wrong, or a skill/subagent/memory/prompt note should be created, updated, deleted, or rolled back. Keep `await refine.run()` continual harness edits small and evidence-backed.".to_string()
        } else {
            "When to refine the continual harness: after a repeated failure, a reusable tactic emerges, a repeated delegation role should become a subagent spec, a repeated procedure should become a skill, a durable fact/preference should become a memory, a narrow behavioral policy should become a prompt addendum, a user corrects behavior that should persist locally or globally, validation shows a continual harness entry is wrong, or a skill/subagent/memory/prompt note should be created, updated, deleted, or rolled back. Keep continual harness edits small and evidence-backed.".to_string()
        },
        String::new(),
        if include_ipython {
            "Call contract: read each installed Python skill's SKILL.md and call its documented module function in the Python REPL; do not assume a `.run` entrypoint. Use `<skill_import> ...` in shell when a CLI exists. Continual harness skill entries are Python REPL skills with an explicit Python `reference` and `arguments` contract. Spawn a continual harness subagent spec by composing a concise task prompt and calling `handle = await rlm.spawn('sub-task', name='worker')`; admission returns immediately with `rlm_child_id`, `name`, `session_dir`, and `model`, never the child's answer. Results arrive only through explicit `agent_message` replies or files; children reply with `await agent_message.send(message, receiver_role='parent')`. Use `await rlm.list_subagents()` to recover direct child handles and `await agent_message.send(..., receiver_role='child', receiver_name=handle.name)` for follow-ups. Do not invent wrappers such as `call_skill(...)`, `run_subagent(...)`, or named subagent registries.".to_string()
        } else if options.include_shell_examples {
            "Call contract: use installed skills as shell commands when available (for example `<skill_import> ...`). Continual harness entries are routing/context hints only in sessions without the Python REPL; do not use Python `await`, `asyncio`, or `rlm` examples unless the prompt also documents a Python kernel.".to_string()
        } else {
            "Call contract: continual harness entries are routing/context hints only in sessions without the Python REPL or shell access; do not use Python `await`, `asyncio`, `rlm`, or shell skill commands unless the prompt also documents those interfaces.".to_string()
        },
        String::new(),
    ];

    let query_terms = &options.query_terms;
    let adjustment = options.adjustment.as_ref();
    let mut total_entries = 0usize;
    for kind in REFINEMENT_KINDS {
        let entries = state
            .entries
            .get(&kind_for(kind))
            .cloned()
            .unwrap_or_default();
        // Entries a feature withholds are counted per group, not listed.
        let mut withheld_counts: Vec<usize> =
            vec![0; adjustment.map_or(0, |adjustment| adjustment.withheld.len())];
        let entries: Vec<HarnessEntry> = entries
            .into_iter()
            .filter(|(id, _)| {
                let group =
                    adjustment.and_then(|adjustment| adjustment.withheld_group(kind_for(kind), id));
                if let Some(group) = group {
                    withheld_counts[group] += 1;
                }
                group.is_none()
            })
            .map(|(_, entry)| entry)
            .collect();
        // Disabled entries stay stored but are never advertised (#1118): a
        // disabled subagent spec must not be matched against a task.
        let all_count = entries.len();
        let mut entries: Vec<HarnessEntry> = entries
            .into_iter()
            .filter(HarnessEntry::is_enabled)
            .collect();
        let disabled_suffix = match all_count - entries.len() {
            0 => String::new(),
            disabled => format!(" (+{disabled} disabled, not available)"),
        };
        // The ranked corpus is the kind's own entries: they compete for the
        // same top-k slots, so document frequency discounts terms ubiquitous
        // within the kind rather than across unrelated kinds.
        let ranked_idf = match query_terms.as_ref() {
            Some(terms) if !terms.is_empty() => Some(harness_query_term_idf(&entries, terms)),
            _ => None,
        };
        // A feature's rank leads; the native order breaks its ties.
        let rank =
            |entry: &HarnessEntry| adjustment.map_or(0, |adjustment| adjustment.rank(&entry.id));
        // Package overlays rank after their own-kind editable competition
        // (TS: the package rank leads the sort).
        let package = |entry: &HarnessEntry| super::package_harness::is_package_entry(entry);
        entries.sort_by(|a, b| {
            package(a)
                .cmp(&package(b))
                .then_with(|| rank(a).cmp(&rank(b)))
                .then_with(|| native_entry_order(a, b, query_terms.as_ref(), ranked_idf.as_ref()))
        });
        // Hook: once the native sort has established the baseline, apply
        // an external reranker's ordering over this kind's entries if one
        // is attached. Packages keep their position (they're read-only
        // overlays); only editable entries are reordered among themselves.
        if let (Some(hook), Some(terms)) = (options.rerank_hook.as_ref(), query_terms.as_ref())
            && !entries.is_empty()
            && !terms.is_empty()
        {
            let (packages, editable): (Vec<_>, Vec<_>) = entries.into_iter().partition(package);
            if let Some(ids) = hook(&editable, terms) {
                let by_id: std::collections::HashMap<String, HarnessEntry> =
                    editable.into_iter().map(|e| (e.id.clone(), e)).collect();
                let mut reordered: Vec<HarnessEntry> = Vec::with_capacity(by_id.len());
                for id in &ids {
                    if let Some(entry) = by_id.get(id) {
                        reordered.push(entry.clone());
                    }
                }
                // Any editable entry the hook omitted falls to the end,
                // native-order (so a dropped doc still shows under
                // `+N more`).
                for (_, entry) in by_id {
                    if !reordered.iter().any(|e| e.id == entry.id) {
                        reordered.push(entry);
                    }
                }
                entries = packages;
                entries.extend(reordered);
            } else {
                entries = packages;
                entries.extend(editable);
            }
        }
        total_entries += entries.len();
        let kind_name = kind;
        if kind_name == "subagent" && !entries.is_empty() && include_ipython {
            lines.push(format!("{kind_name}: {}{disabled_suffix} (invoke a spec by turning it into a concise task prompt and spawning with `await rlm.spawn('<task>', name='<worker>')`; admission returns a child handle, never the answer)", entries.len()));
        } else if kind_name == "factory" && !entries.is_empty() && include_ipython {
            lines.push(format!(
                "{kind_name}: {}{disabled_suffix} (state-machine workflow specs; run one with `await rlm.factory.run('<id>')`; watch with `await rlm.factory.status(run_id)`, stop with `await rlm.factory.stop(run_id)`, resume a paused run with `await rlm.factory.resume(run_id)`)",
                entries.len()
            ));
        } else {
            lines.push(format!("{kind_name}: {}{disabled_suffix}", entries.len()));
        }
        if let Some(terms) = query_terms.as_ref()
            && !terms.is_empty()
            && entries.len() > max_entries_per_kind
        {
            lines.push(
                "(entries ranked by relevance to the current task; see harness.search)".to_string(),
            );
        }
        let mut used = options.max_bytes.map(|_| rendered_len(&lines));
        let mut rendered_ids: Vec<String> = Vec::new();
        let mut budget_dropped = false;
        for entry in entries.iter().take(max_entries_per_kind) {
            let arguments_text =
                if entry.kind == RefinementKind::Skill && !entry.arguments.is_empty() {
                    format!(
                        " args={}",
                        compact_harness_text(
                            &serde_json::to_string(&entry.arguments).unwrap_or_default(),
                            max_content_length
                        )
                    )
                } else {
                    String::new()
                };
            let reference_text =
                if entry.kind == RefinementKind::Skill && !entry.reference.is_empty() {
                    format!(
                        " ref={}",
                        compact_harness_text(
                            &serde_json::to_string(&entry.reference).unwrap_or_default(),
                            max_content_length
                        )
                    )
                } else {
                    String::new()
                };
            let line = format!(
                "- [{}] {} ({}, v{}){}{}{}: {}",
                super::package_harness::harness_entry_label(entry),
                compact_harness_text(&entry.title, max_content_length),
                compact_harness_text(&entry.path, max_content_length),
                super::package_harness::harness_version_text(entry.version),
                reference_text,
                arguments_text,
                super::package_harness::package_provenance_text(entry, max_content_length),
                compact_harness_text(
                    &entry.content,
                    if entry.kind == RefinementKind::Prompt {
                        PROMPT_NOTE_CONTENT_LIMIT.max(max_content_length)
                    } else {
                        max_content_length
                    }
                )
            );
            if let (Some(budget), Some(used)) = (options.max_bytes, used.as_mut()) {
                if *used + line.len() + 1 > budget {
                    budget_dropped = true;
                    break;
                }
                *used += line.len() + 1;
            }
            rendered_ids.push(entry.id.clone());
            lines.push(line);
        }
        if kind == "memory"
            && let Some(sink) = options.record_rendered_memory_ids.as_ref()
            && let Ok(mut guard) = sink.lock()
        {
            guard.extend(rendered_ids.iter().cloned());
        }
        let overflow = entries.len().saturating_sub(rendered_ids.len());
        if overflow > 0 {
            if budget_dropped {
                lines.push(format!(
                    "- +{overflow} more {kind_name} entries (digest budget; see harness.search)"
                ));
            } else {
                lines.push(format!("- +{overflow} more {kind_name} entries"));
            }
        }
        if let Some(adjustment) = adjustment {
            for (group, count) in adjustment.withheld.iter().zip(&withheld_counts) {
                if *count > 0 {
                    lines.push(format!(
                        "- +{count} {} {kind_name} entries ({})",
                        group.label, group.note
                    ));
                }
            }
        }
        lines.push(String::new());
    }
    if total_entries == 0 {
        lines.push("No saved harness entries yet.".to_string());
        lines.push(String::new());
    }
    for section in adjustment.map_or(&[][..], |adjustment| adjustment.sections.as_slice()) {
        let section_lines: Vec<String> = section
            .lines
            .iter()
            .map(|line| super::prompt_hook::sanitize_prompt_line(line, max_content_length))
            .filter(|line| !line.is_empty())
            .collect();
        if section_lines.is_empty() {
            continue;
        }
        lines.push(section.heading.clone());
        lines.extend(section_lines.into_iter().map(|line| format!("- {line}")));
        lines.push(String::new());
    }
    lines.push(format!("recent refinements: {}", state.refinements.len()));
    let mut event_lines: Vec<String> = Vec::new();
    for event in state
        .refinements
        .iter()
        .rev()
        .take(max_refinements)
        .collect::<Vec<_>>()
        .iter()
        .rev()
    {
        let changes = if event.changes.is_empty() {
            "no applied edits".to_string()
        } else {
            event.changes.join(", ")
        };
        let outcome = if event.outcome.is_empty() {
            String::new()
        } else {
            format!(
                "; outcome: {}",
                compact_harness_text(&event.outcome, max_content_length)
            )
        };
        event_lines.push(format!(
            "- [{}] {}: {}{}",
            event.id,
            compact_harness_text(&event.trigger, max_content_length),
            changes,
            outcome
        ));
    }
    if let Some(budget) = options.max_bytes {
        let mut used = rendered_len(&lines) + rendered_len(&event_lines);
        let mut skip = 0;
        while used > budget && skip + 1 < event_lines.len() {
            used -= event_lines[skip].len() + 1;
            skip += 1;
        }
        event_lines.drain(..skip);
    }
    let shown = event_lines.len();
    lines.extend(event_lines);
    let refinement_overflow = state.refinements.len().saturating_sub(shown);
    if refinement_overflow > 0 {
        lines.push(format!("- +{refinement_overflow} older refinement events"));
    }
    lines.join("\n").trim().to_string()
}

fn rendered_len(lines: &[String]) -> usize {
    lines.iter().map(|line| line.len() + 1).sum()
}

/// Bump when the fingerprinted material or its canonical serialization
/// changes, so fingerprints minted under different versions never compare
/// equal.
/// A prompt note is a policy the model must read whole; memories and the
/// other kinds stay short summaries (`max_content_length`).
const PROMPT_NOTE_CONTENT_LIMIT: usize = 2_000;

pub const HARNESS_DIGEST_FINGERPRINT_VERSION: u32 = 1;

/// The render flags the digest actually reads: the relevance query terms
/// are excluded — the digest stays frozen per delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessDigestRenderFlags {
    pub include_ipython_examples: bool,
    pub include_shell_examples: bool,
    pub include_refine_examples: bool,
}

fn scope_name(entry: &HarnessEntry) -> &'static str {
    match entry.scope {
        Some(super::HarnessScope::Local) => "local",
        _ => "global",
    }
}

fn refinement_kind_name(kind: RefinementKind) -> &'static str {
    match kind {
        RefinementKind::Prompt => "prompt",
        RefinementKind::Memory => "memory",
        RefinementKind::Skill => "skill",
        RefinementKind::Subagent => "subagent",
        RefinementKind::Factory => "factory",
    }
}

/// [`harness_digest_fingerprint`] of a render a feature adjusted: the
/// native fingerprint when `adjustment` is `None`, else a hash over it and
/// the adjustment, so a changed adjustment re-delivers the digest.
#[must_use]
pub fn adjusted_harness_digest_fingerprint(
    state: &HarnessState,
    render_flags: HarnessDigestRenderFlags,
    adjustment: Option<&super::prompt_hook::HarnessPromptAdjustment>,
) -> String {
    let native = harness_digest_fingerprint(state, render_flags);
    let Some(adjustment) = adjustment else {
        return native;
    };
    let mut hasher = Sha256::new();
    hasher.update(native.as_bytes());
    hasher.update(b"\0");
    hasher.update(
        serde_json::to_string(adjustment)
            .unwrap_or_default()
            .as_bytes(),
    );
    hasher
        .finalize()
        .iter()
        .fold(String::new(), |hex, byte| hex + &format!("{byte:02x}"))
}

/// Stable fingerprint of the harness material a digest renders (TS
/// `harnessDigestFingerprint`): equal states produce equal fingerprints,
/// so cold boundaries skip re-delivery with a state comparison instead of
/// a rendered-text comparison that query-term relevance keeps invalidating.
#[must_use]
pub fn harness_digest_fingerprint(
    state: &HarnessState,
    render_flags: HarnessDigestRenderFlags,
) -> String {
    // The section key is the renderer's grouping: an entry moved between
    // sections renders differently and must invalidate the digest, even
    // when its `kind` field disagrees with its section.
    let mut entries: Vec<(&'static str, &HarnessEntry)> = state
        .entries
        .iter()
        .flat_map(|(kind, records)| {
            records
                .values()
                .map(move |entry| (refinement_kind_name(*kind), entry))
        })
        .collect();
    entries.sort_by(|(a_kind, a), (b_kind, b)| {
        format!("{}\0{}\0{}", scope_name(a), a_kind, a.id).cmp(&format!(
            "{}\0{}\0{}",
            scope_name(b),
            b_kind,
            b.id
        ))
    });
    let entry_material = |kind: &'static str, entry: &HarnessEntry| {
        let mut material = serde_json::Map::new();
        material.insert("scope".to_string(), serde_json::json!(scope_name(entry)));
        material.insert("kind".to_string(), serde_json::json!(kind));
        material.insert("id".to_string(), serde_json::json!(entry.id));
        material.insert("title".to_string(), serde_json::json!(entry.title));
        material.insert("path".to_string(), serde_json::json!(entry.path));
        material.insert("version".to_string(), serde_json::json!(entry.version));
        material.insert("content".to_string(), serde_json::json!(entry.content));
        // The label and provenance line render from a package entry's
        // provenance, so a provenance-only change re-renders the digest.
        if let Some(provenance) = entry
            .extensions
            .get(super::package_harness::PACKAGE_PROVENANCE_KEY)
        {
            material.insert("provenance".to_string(), provenance.clone());
        }
        // Only skills render the kernel call contract, so another kind can
        // change these fields without changing a single digest byte.
        if entry.kind == RefinementKind::Skill {
            material.insert(
                "reference".to_string(),
                serde_json::Value::Object(entry.reference.clone().into_iter().collect()),
            );
            material.insert(
                "arguments".to_string(),
                serde_json::Value::Object(entry.arguments.clone().into_iter().collect()),
            );
        }
        serde_json::Value::Object(material)
    };
    // Refinements keep their stored order: the formatter renders the newest
    // tail, so an order-only change renders differently.
    let refinement_material = state
        .refinements
        .iter()
        .map(|event| {
            let mut material = serde_json::Map::new();
            material.insert("id".to_string(), serde_json::json!(event.id));
            material.insert("trigger".to_string(), serde_json::json!(event.trigger));
            material.insert("changes".to_string(), serde_json::json!(event.changes));
            material.insert("outcome".to_string(), serde_json::json!(event.outcome));
            serde_json::Value::Object(material)
        })
        .collect::<Vec<_>>();
    // The shell call-contract renders only when IPython examples are
    // absent: fingerprint only the flags the render reads.
    let effective_shell_examples = if render_flags.include_ipython_examples {
        false
    } else {
        render_flags.include_shell_examples
    };
    let mut flags_material = serde_json::Map::new();
    flags_material.insert(
        "includeIpythonExamples".to_string(),
        serde_json::json!(render_flags.include_ipython_examples),
    );
    flags_material.insert(
        "includeShellExamples".to_string(),
        serde_json::json!(effective_shell_examples),
    );
    flags_material.insert(
        "includeRefineExamples".to_string(),
        serde_json::json!(render_flags.include_refine_examples),
    );
    let mut material = serde_json::Map::new();
    material.insert(
        "version".to_string(),
        serde_json::json!(HARNESS_DIGEST_FINGERPRINT_VERSION),
    );
    material.insert(
        "renderFlags".to_string(),
        serde_json::Value::Object(flags_material),
    );
    material.insert(
        "entries".to_string(),
        serde_json::Value::Array(
            entries
                .iter()
                .map(|(kind, entry)| entry_material(kind, entry))
                .collect(),
        ),
    );
    material.insert(
        "refinements".to_string(),
        serde_json::Value::Array(refinement_material),
    );
    let serialized =
        serde_json::to_string(&serde_json::Value::Object(material)).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    hasher
        .finalize()
        .iter()
        .fold(String::new(), |hex, byte| hex + &format!("{byte:02x}"))
}

fn kind_for(name: &str) -> RefinementKind {
    match name {
        "prompt" => RefinementKind::Prompt,
        "memory" => RefinementKind::Memory,
        "skill" => RefinementKind::Skill,
        "factory" => RefinementKind::Factory,
        _ => RefinementKind::Subagent,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::refinement::{HarnessRefinementEvent, empty_harness_state};

    fn entry(kind: RefinementKind, id: &str, content: &str) -> HarnessEntry {
        HarnessEntry {
            id: id.to_string(),
            kind,
            title: format!("title {id}"),
            content: content.to_string(),
            path: format!("{id}.md"),
            scope: None,
            reference: serde_json::Map::new(),
            arguments: serde_json::Map::new(),
            metadata: serde_json::Map::new(),
            source: "test".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            version: 1,
            targets_fingerprints: Vec::new(),
            lane: crate::refinement::RefinementLane::default(),
            extensions: serde_json::Map::new(),
        }
    }

    fn state_with_memories(count: usize, refinements: usize) -> HarnessState {
        let mut state = empty_harness_state();
        let memories = state.entries.get_mut(&RefinementKind::Memory).unwrap();
        for i in 0..count {
            let id = format!("mem-{i:02}");
            memories.insert(
                id.clone(),
                entry(RefinementKind::Memory, &id, &"memory detail ".repeat(20)),
            );
        }
        for i in 0..refinements {
            state.refinements.push(HarnessRefinementEvent {
                id: format!("ref-{i:02}"),
                trigger: format!("trigger {i} ").repeat(10),
                changes: vec![format!("changed mem-{i:02}")],
                evidence: String::new(),
                outcome: String::new(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                reason: None,
            });
        }
        state
    }

    fn options(max_bytes: Option<usize>) -> HarnessStatePromptOptions {
        HarnessStatePromptOptions {
            max_entries_per_kind: Some(50),
            max_refinements: Some(50),
            max_bytes,
            ..Default::default()
        }
    }

    #[test]
    fn unbudgeted_render_lists_everything() {
        let state = state_with_memories(20, 10);
        let out = format_harness_state_for_prompt(&state, &options(None));
        assert!(!out.contains("digest budget"));
        assert!(!out.contains("older refinement events"));
        for i in 0..20 {
            assert!(
                out.contains(&format!("[global:mem-{i:02}]")),
                "missing mem-{i:02}"
            );
        }
        for i in 0..10 {
            assert!(out.contains(&format!("[ref-{i:02}]")), "missing ref-{i:02}");
        }
    }

    #[test]
    fn budget_folds_entries_and_old_refinements() {
        let state = state_with_memories(40, 30);
        let unbudgeted = format_harness_state_for_prompt(&state, &options(None));
        let budget = 6_000;
        assert!(unbudgeted.len() > budget);

        let out = format_harness_state_for_prompt(&state, &options(Some(budget)));
        // The `+N more` trailers may sit just past the cap.
        assert!(out.len() <= budget + 200, "len {}", out.len());
        assert!(out.contains("more memory entries (digest budget; see harness.search)"));
        assert!(out.contains("older refinement events"));
        assert!(out.contains("[ref-29]"), "newest refinement should survive");
        assert!(
            !out.contains("[ref-00]"),
            "oldest refinement should drop first"
        );
    }

    #[test]
    fn memory_sink_records_only_rendered_ids() {
        let state = state_with_memories(40, 0);
        let sink = Arc::new(Mutex::new(Vec::new()));
        let opts = HarnessStatePromptOptions {
            record_rendered_memory_ids: Some(sink.clone()),
            ..options(Some(4_500))
        };
        let out = format_harness_state_for_prompt(&state, &opts);
        let ids = sink.lock().unwrap().clone();
        assert!(!ids.is_empty());
        assert!(ids.len() < 40);
        for id in &ids {
            assert!(out.contains(&format!("[global:{id}]")), "{id} not rendered");
        }
    }
}
