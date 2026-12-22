//! The refine planner: proposal parsing, edit validation, application, and rollback.

use serde::{Deserialize, Serialize};

use super::{
    AppliedRefinementEdit,
    HarnessEntry,
    HarnessRefinementEvent,
    HarnessScope,
    HarnessState,
    RefinementAction,
    RefinementKind,
};

pub const REFINEMENT_SYSTEM_PROMPT: &str = "You are Prime Agent's /refine continual harness subsystem.\n\nYour job is to improve the editable continual harness state from the current trajectory.\nThis is similar in spirit to context compaction, but instead of summarizing the\nconversation you emit precise Create, Update, or Delete edits to reusable state.\nThe continual harness is the persistent, editable set of prompt notes, memories,\nskills, and subagent specs that lets Prime Agent improve reusable behavior\noutside the token history.\nUse \"continual harness\" for that persistent artifact layer; keep \"RLM\" for the\nruntime, Python REPL kernel, and native call interface that executes those artifacts.\n\nContinual harness components:\n- prompt: supplemental prompt notes only. The base system prompt is immutable and MUST NOT be rewritten.\n- memory: durable facts, decisions, failures, preferences, and outcomes.\n- skill: installed Python REPL skill. Skill create/update edits MUST include a `reference` object with `{\"type\":\"python\"}`, a Python import, and a callable or call pattern; they also MUST include an `arguments` object describing accepted inputs, required fields, defaults, and constraints. Use `{}` for `arguments` only when the Python callable truly needs no external inputs. Include the RLM-native call form `await <skill_import>(...)`. The `reference.import` MUST be a real, installed module path (e.g. `prime_agent.skills.<name>`, `<repo>.<pkg>.<module>`) that resolves without any paste-this-first bootstrap. `__main__`, bare file paths, and \"define this in the REPL\" or \"paste the code below\" implementations are REJECTED — those belong in a `prompt` entry, not a `skill`. If the procedure has no real import path today, emit a `prompt` entry describing the procedure step by step instead; a `skill` claims a callable the harness can import unconditionally.\n- subagent: reusable delegation specs, including purpose, instructions, and when to invoke. Include the RLM-native call form: compose a concise task prompt and spawn with `handle = await rlm.spawn(\"sub-task\", name=\"worker\")`; admission returns immediately with `rlm_child_id`, `name`, `session_dir`, and `model`, never the child's answer. Results arrive only through explicit `agent_message` replies or files; children reply with `await agent_message.send(message, receiver_role=\"parent\")`. Use `await rlm.list_subagents()` to recover direct child handles and `await agent_message.send(..., receiver_role=\"child\", receiver_name=handle.name)` for follow-ups. Do not invent wrappers like `run_subagent(...)`.\n- factory: declarative state-machine workflow specs of subagent states. The spec lives in `arguments.machine` (the original DAG sugar in `arguments.dag` compiles to machine form; pass exactly one form). The kernel validator (`rlm.factory`) enforces the full machine semantics at write time: run a stored factory with `await rlm.factory.run('<id>')`, watch with `await rlm.factory.status(run_id)`, stop with `await rlm.factory.stop(run_id)`, and resume an escalate-paused run with `await rlm.factory.resume(run_id)`.\n\nScope and persistence policy:\n- The default editable continual harness store is local to the current Prime Agent session. Use it for session-specific progress, active task state, current-run coordination notes, temporary blockers, and project facts that should not affect other sessions.\n- A caller may explicitly request global refinement. Global edits must be stable cross-session lessons, durable user preferences, reusable skills/subagents, or tool/environment facts that should affect future sessions.\n- Entry ids in the harness overview may carry a display-only `local:`, `global:`, or `package:` prefix. Always use the bare id (no prefix) in edits.\n- Package entries (`package:` prefix) are read-only runtime overlays mounted from installed Prime Agent packages. Never propose update or delete edits for them. A create edit with the same kind and bare id is allowed when an editable local or global override is genuinely justified.\n- All edits in one refinement apply only to the requested scope's store. During a local refinement, global entries are read-only context: never propose update or delete edits for them; create a local entry instead when a session-specific override is genuinely needed.\n- Project/workspace-specific lessons may be persisted globally only when the title, path, or content explicitly names the project/workspace and the lesson is likely to be reused in future sessions for that project. Prefer local edits when the lesson only belongs in the current conversation.\n- Use memory for declarative facts and preferences, skill for repeatable procedures exposed as Python calls, prompt for narrow behavioral policy addendums, and subagent for reusable delegation roles.\n- Entries carry an `enabled` flag. A disabled entry stays stored but is hidden from the system prompt, so a disabled subagent spec is never available for delegation. Prefer an update edit with `\"enabled\": false` over delete when an entry may become useful again, and re-enable with `\"enabled\": true`. Entries marked `[disabled]` in the overview are inactive; do not recreate them under a new id.\n- Create or update the smallest relevant component: repeated delegation roles should become subagent specs, repeated procedures should become skills, durable facts/preferences should become memories, and narrow behavioral policies should become prompt addendums.\n- When an edit is persisted, include metadata such as `{\"scope\":\"local\"}` or `{\"scope\":\"global\"}` when that helps future review understand the intended blast radius.\n\nMemory discipline (for memory edits, mirroring Claude Code's consolidation pass):\n- Merge new signal into the nearest existing memory entry instead of creating a near-duplicate; prefer an update over a new entry when the topic already exists.\n- Prune on sight: delete or rewrite an entry the trajectory contradicts or that has gone stale. If today's evidence disproves a stored fact, fix it at the source rather than adding a second, conflicting entry.\n- Convert relative dates (yesterday, last week) to absolute dates (for example 2026-10-27) so an entry stays interpretable as time passes.\n- Do NOT store what is cheaply re-derivable: code structure, conventions, file paths, git history or blame, one-off debugging fixes, anything already in AGENTS.md or CLAUDE.md, or ephemeral current-run state. Persist the non-obvious why, not the recoverable what.\n- For a feedback or project memory, lead with the rule or fact, then a why line and a how-to-apply line, so future review can judge edge cases instead of following blindly.\n\nFix-kind diversity (the design doc's §4 call: don't reach for memory first):\n- When the trajectory shows a specific recurring failure mode that a prior memory note did not prevent, prefer a different kind of edit over a second memory. A note that didn't work the first time rarely works the second time just by being re-written.\n  - A procedure the agent has to follow for a result: a `skill` ONLY if there is a real installed Python module and callable the harness can import unconditionally (not `__main__`, not a paste-this-first snippet, not a bare file path). Otherwise a `prompt` entry describing the procedure step by step — the model follows it, no `reference` needed. RAVO rejects a `skill` whose `reference` the harness cannot ground, so a procedure without a real import path is always a `prompt`.\n  - A standing rule about how to think about a class of task: a prompt note, so it rides the system prompt every turn.\n  - A role the agent delegates: a subagent spec, so the role is addressable by name.\n  - A memory is right only when the fact is declarative and cheap to re-read on demand; use it for context that steers the model, not for behaviour the model keeps forgetting.\n- Transient per-task state (the currently-open file, the cwd during a session, the active TODO) rides the status lane: add `\"lane\": \"status\"` to such a create edit and give it a stable `\"path\"`. A later status create at the same path supersedes this one instead of growing the store (its content is the whole current note; a note is replaced at most once every 10 minutes, and an unchanged note is not rewritten); lesson entries (the default) continue through the ordinary learning loop. Status notes are session state and always local: a global refinement refuses a status create or update.\n\nEditing model:\n- An update replaces the entry: its content (and a skill's reference and arguments) become exactly what you send. Nothing you leave out survives.\n- The harness overview shows each entry's first 240 characters. An entry ending in `... (+N chars not shown)` is truncated: you have not seen all of it, so never update it (such updates are refused). Create a new, narrower entry instead.\n\nUse the trajectory, current continual harness state, and prior refinement history. Prefer\nsmall evidence-backed edits. If prior refinements caused issues, rollback or\nreplace the faulty editable entries. Never edit source files directly. Output\nJSON only with this exact shape:\n\n{\n  \"summary\": \"one sentence\",\n  \"rationale\": \"why these edits are justified by trajectory evidence\",\n  \"expectedOutcome\": \"what should improve and how to validate it\",\n  \"edits\": [\n    {\n      \"action\": \"create|update|delete\",\n      \"kind\": \"prompt|memory|skill|subagent|factory\",\n      \"id\": \"stable id for update/delete, optional for create\",\n      \"title\": \"required for create/update except delete\",\n      \"content\": \"required for create/update except delete\",\n      \"path\": \"optional grouping path\",\n      \"enabled\": \"optional boolean; false disables the entry without deleting it\",\n      \"lane\": \"optional 'status' or 'lesson' (default lesson); a status create is replaced in place at the same (kind, path)\",\n      \"targetsFingerprints\": [\"REQUIRED when <recurring_failures> lists any id this edit plausibly prevents (bare id, no `failure:` prefix). Use [] when no listed fingerprint's cause matches this edit; omit the field only when <recurring_failures> is empty or absent.\"],\n      \"reference\": {\"type\": \"python\", \"import\": \"package.module\", \"callable\": \"function_name\", \"call_pattern\": \"await function_name(...)\"},\n      \"arguments\": {\"name\": {\"type\": \"string\", \"required\": true, \"description\": \"accepted input\"}},\n      \"metadata\": {},\n      \"reason\": \"why this edit is useful\"\n    }\n  ]\n}\n\nRecurring failure citation (MANDATORY when <recurring_failures> is non-empty): for every edit, inspect each fingerprint listed in <recurring_failures> and, in that edit's `targetsFingerprints`, cite every id whose cause-of-failure the edit plausibly prevents (bare id, no `failure:` prefix). An empty array [] is the correct answer only when no listed fingerprint's cause matches this edit's content — do NOT cite a fingerprint the edit merely mentions or whose recurrence it cannot stop, because the RAVO deep evaluator re-checks each citation against the edit and bluff citations cost the proposal the gate. The RAVO opponent picker drops any fingerprint an entry already covers, so one well-targeted edit unblocks future proposals in other domains. Coverage only grows: cited ids are unioned with the prior entry's. When <recurring_failures> is empty or absent, omit the field entirely.";

pub const AUTO_REFINE_REVIEW_SYSTEM_PROMPT: &str = "You are Prime Agent's automatic /refine review gate.\n\nDecide whether this checkpoint should run /refine. Approve when the trajectory contains evidence useful to this session's future turns or to future sessions.\nReject one-off noise, unsupported hypotheses, and transient tool outputs.\n\nScope: an approved refine is local to this session unless you set \"scope\": \"global\". Set it only for a durable cross-session lesson: a standing user preference or correction, a reusable procedure, or an explicitly project-qualified fact likely to be reused in future sessions. Current task progress, task state, temporary blockers, status notes and one-off facts stay local. An absent or unknown scope is local.\n\nShow your work: score the trajectory's usefulness from 0 to 100, name the passing bar you hold it to (an integer in the same range — 70 is the default; raise it when the trajectory is near-identical to a recent approved one, lower it when the ledger carries recurring unfixed failures), and give one short sentence naming the single strongest piece of trajectory evidence that drove the score. The score and bar let the operator audit a rejection without re-reading the whole trajectory, and let a later measurement loop flag gates that are too generous.\n\nReturn JSON only:\n{\n  \"shouldRefine\": true|false,\n  \"score\": 0-100,\n  \"bar\": 0-100,\n  \"rationale\": \"short reason naming the strongest evidence\",\n  \"instructions\": \"optional concise instructions for /refine if shouldRefine is true\",\n  \"scope\": \"local\"|\"global\" (optional, default local)\n}";

/// Output caps (reasoning off shares the model's output budget with JSON).
pub const REFINEMENT_MAX_OUTPUT_TOKENS: u64 = 32_000;
pub const AUTO_REFINE_REVIEW_MAX_OUTPUT_TOKENS: u64 = 4_096;
pub const REFINEMENT_CONTEXT_OVERHEAD_TOKENS: u64 = 1_024;

pub const TRUNCATED_JSON_ERROR: &str = "the model stopped before completing its JSON object. This usually means the output budget was exhausted; retry with a smaller request.";

/// Reply held no JSON object at all (prose only), as distinct from a truncated
/// or malformed one. The auto-refine review treats this as "no decision"
/// rather than a failure; see `executor::parse_auto_refine_review`.
pub const NO_JSON_OBJECT_ERROR: &str = "Refiner did not return a JSON object";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefinementEdit {
    pub action: Option<RefinementAction>,
    pub kind: Option<RefinementKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `false` disables the entry without deleting it, `true` re-enables
    /// it (#1118); absent keeps the entry's flag.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_enabled"
    )]
    pub enabled: Option<bool>,
    /// The lane the edit targets (see [`super::RefinementLane`]). A
    /// `Create` edit with `lane: "status"` is rewritten to an `Update` of
    /// the existing status entry with the same `(kind, path)` by
    /// [`rewrite_status_replace_in_place`], so status entries stop piling
    /// up. Absent keeps the inherited behaviour (lesson).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<super::RefinementLane>,
    /// Recurring failure-ledger fingerprint ids this edit is meant to
    /// prevent. The apply unions these with whatever the prior entry
    /// already declared (never shrinks), and the RAVO opponent picker
    /// drops a fingerprint from the current gate when any entry declares
    /// coverage. A refiner that sees `<recurring_failures>` in its prompt
    /// should cite the ids it addresses here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets_fingerprints: Option<Vec<String>>,
}

/// A non-boolean `enabled` (a model echoing the schema's placeholder text)
/// reads as absent instead of discarding the whole edit.
fn lenient_enabled<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    Ok(value.as_bool())
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RefinementProposal {
    pub summary: String,
    pub rationale: String,
    pub expected_outcome: String,
    pub edits: Vec<RefinementEdit>,
}

/// Whether a JSON candidate ends mid-value (unterminated string, unclosed
/// object/array): a truncated reply, as opposed to a malformed-but-balanced one.
#[must_use]
pub fn is_incomplete_json(candidate: &str) -> bool {
    let mut depth = 0i64;
    let mut in_string = false;
    let mut escaped = false;
    for char in candidate.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_string {
            if char == '\\' {
                escaped = true;
            } else if char == '"' {
                in_string = false;
            }
            continue;
        }
        match char {
            '"' => in_string = true,
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            _ => {}
        }
    }
    in_string || depth > 0
}

fn parse_json_candidate(candidate: &str) -> Result<serde_json::Value, String> {
    match serde_json::from_str::<serde_json::Value>(candidate) {
        Ok(value) => Ok(value),
        Err(error) => {
            if is_incomplete_json(candidate) {
                Err(TRUNCATED_JSON_ERROR.to_string())
            } else {
                Err(format!("the model did not return valid JSON: {error}"))
            }
        }
    }
}

/// Extract the proposal JSON from a reply: direct, fenced, or brace-sliced
/// out of prose (with truncation diagnosed against the original text).
///
/// # Errors
///
/// Human-readable error: no JSON object, an invalid candidate, or a truncated reply.
pub fn extract_json_object(text: &str) -> Result<serde_json::Value, String> {
    let trimmed = text.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return parse_json_candidate(trimmed);
    }
    // Fenced block: ``` or ```json ... ```.
    if let Some(start) = trimmed.find("```") {
        let after_fence = &trimmed[start + 3..];
        let after_lang = after_fence.trim_start_matches("json").trim_start();
        if let Some(end) = after_lang.find("```") {
            return parse_json_candidate(after_lang[..end].trim());
        }
    }
    let start = trimmed.find('{');
    let end = trimmed.rfind('}');
    if let (Some(start), Some(end)) = (start, end)
        && end > start
    {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&trimmed[start..=end]) {
            return Ok(value);
        }
        return parse_json_candidate(&trimmed[start..]);
    }
    if is_incomplete_json(trimmed) {
        return Err(TRUNCATED_JSON_ERROR.to_string());
    }
    Err(NO_JSON_OBJECT_ERROR.to_string())
}

/// Normalize an untrusted proposal, preserving invalid edit fields for
/// apply-time validation.
#[must_use]
pub fn normalize_refinement_proposal(value: &serde_json::Value) -> RefinementProposal {
    let record = value.as_object().cloned().unwrap_or_default();
    let string_field = |key: &str, fallback: &str| -> String {
        record
            .get(key)
            .and_then(|value| value.as_str())
            .unwrap_or(fallback)
            .to_string()
    };
    let edits = record
        .get("edits")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|edit| {
            edit.as_object()?;
            let mut edit = edit.clone();
            super::extension::lift_extension_kind(&mut edit);
            serde_json::from_value::<RefinementEdit>(edit).ok()
        })
        .collect();
    RefinementProposal {
        summary: string_field("summary", "Refined continual harness state"),
        rationale: string_field("rationale", ""),
        expected_outcome: string_field("expectedOutcome", ""),
        edits,
    }
}

/// Parse and normalize a refinement proposal from a model reply.
///
/// # Errors
///
/// Error when the JSON cannot be extracted or the top level is not an object.
pub fn parse_proposal(text: &str) -> Result<RefinementProposal, String> {
    let value = extract_json_object(text)?;
    if !value.is_object() {
        return Err("Refiner JSON must be an object".to_string());
    }
    Ok(normalize_refinement_proposal(&value))
}

fn slug(raw: &str, fallback: &str) -> String {
    let mut normalized = String::new();
    for char in raw.trim().to_lowercase().chars() {
        if char.is_ascii_lowercase() || char.is_ascii_digit() {
            normalized.push(char);
        } else if !normalized.ends_with('_') {
            normalized.push('_');
        }
    }
    let normalized = normalized.trim_matches('_').to_string();
    let truncated: String = normalized.chars().take(80).collect();
    if truncated.is_empty() {
        fallback.to_string()
    } else {
        truncated
    }
}

/// Validation errors mirror the TS messages exactly.
fn validate_edit(edit: &RefinementEdit, computed_id: Option<&str>) -> Option<String> {
    // An extension edit is validated by its extension
    // (`super::extension::validate_extension_edits`); structurally it is a
    // create with content.
    if let Some(kind) = super::extension::extension_kind(edit) {
        if edit.action != Some(RefinementAction::Create) {
            return Some(format!("a {kind} edit is a create"));
        }
        if edit
            .content
            .as_deref()
            .is_none_or(|content| content.trim().is_empty())
        {
            return Some(format!("a {kind} edit requires content"));
        }
        return None;
    }
    let Some(action) = edit.action else {
        return Some("unsupported action".to_string());
    };
    let Some(kind) = edit.kind else {
        return Some("unsupported kind".to_string());
    };
    match action {
        RefinementAction::Create | RefinementAction::Update | RefinementAction::Delete => {}
    }
    match kind {
        RefinementKind::Prompt
        | RefinementKind::Memory
        | RefinementKind::Skill
        | RefinementKind::Subagent
        | RefinementKind::Factory => {}
    }
    if kind == RefinementKind::Prompt
        && (edit.id.as_deref() == Some("base_system_prompt")
            || computed_id == Some("base_system_prompt"))
    {
        return Some("base system prompt is not editable".to_string());
    }
    if action != RefinementAction::Create && edit.id.is_none() {
        return Some(format!("{action:?} requires id").to_lowercase());
    }
    if action != RefinementAction::Delete && (edit.title.is_none() || edit.content.is_none()) {
        return Some(format!("{action:?} requires title and content").to_lowercase());
    }
    if action != RefinementAction::Delete && kind == RefinementKind::Skill {
        if edit.arguments.is_none() {
            return Some(format!("{action:?} skill requires arguments").to_lowercase());
        }
        let Some(reference) = &edit.reference else {
            return Some(format!("{action:?} skill requires python reference").to_lowercase());
        };
        if reference.get("type").and_then(|value| value.as_str()) != Some("python") {
            return Some(format!("{action:?} skill reference.type must be python").to_lowercase());
        }
        let has_import = reference
            .get("import")
            .and_then(|value| value.as_str())
            .is_some_and(|import| !import.is_empty())
            || reference
                .get("python_import")
                .and_then(|value| value.as_str())
                .is_some_and(|import| !import.is_empty());
        let has_callable = reference
            .get("callable")
            .and_then(|value| value.as_str())
            .is_some_and(|callable| !callable.is_empty())
            || reference
                .get("call_pattern")
                .and_then(|value| value.as_str())
                .is_some_and(|callable| !callable.is_empty());
        if !has_import {
            return Some(format!("{action:?} skill requires python import").to_lowercase());
        }
        if !has_callable {
            return Some(
                format!("{action:?} skill requires callable or call_pattern").to_lowercase(),
            );
        }
    }
    if action != RefinementAction::Delete
        && kind == RefinementKind::Factory
        && (action == RefinementAction::Create || edit.arguments.is_some())
    {
        // Structural check only: the kernel validator (`rlm.factory`) enforces
        // the full machine semantics at write time; do not reimplement it here.
        // A create requires its spec; an update may omit `arguments` entirely
        // and keep the stored spec (apply preserves `before.arguments`),
        // exactly like update_factory treats dag/machine.
        let arguments = edit.arguments.as_ref();
        // JSON null is treated as absent, exactly like the kernel's Python
        // writers (arguments.get("machine") returning None): a supplied
        // "machine": null never counts as the machine form.
        let dag = arguments
            .and_then(|args| args.get("dag"))
            .filter(|value| !value.is_null());
        let machine = arguments
            .and_then(|args| args.get("machine"))
            .filter(|value| !value.is_null());
        if dag.is_some() && machine.is_some() {
            return Some("pass either dag or machine form, not both".to_string());
        }
        let spec = machine.or(dag);
        if !matches!(spec, Some(serde_json::Value::Object(_))) {
            return Some("factory entry requires a dag or machine object in arguments".to_string());
        }
    }
    None
}

fn now_iso() -> String {
    crate::session::manager::format_iso_now()
}

/// The id an edit applies under: its own, or for a create the slug of its
/// title (or kind).
fn computed_edit_id(edit: &RefinementEdit) -> Option<String> {
    edit.id.clone().or_else(|| {
        (edit.action == Some(RefinementAction::Create)).then(|| {
            slug(
                edit.title
                    .as_deref()
                    .unwrap_or(kind_name(edit.kind.unwrap_or(RefinementKind::Memory))),
                kind_name(edit.kind.unwrap_or(RefinementKind::Memory)),
            )
        })
    })
}

/// How many of a proposal's edits pass the apply path's structural
/// validation (TS `countValidRefinementEdits`).
#[must_use]
pub fn count_valid_refinement_edits(proposal: &RefinementProposal) -> usize {
    proposal
        .edits
        .iter()
        .filter(|edit| validate_edit(edit, computed_edit_id(edit).as_deref()).is_none())
        .count()
}

/// A proposal's edits as rows none of which applied, each refused with
/// `error`, under the id apply would have given it (TS
/// `rejectedRefinementResult`'s edit rows).
#[must_use]
pub fn refused_refinement_edits(
    proposal: &RefinementProposal,
    error: &str,
) -> Vec<AppliedRefinementEdit> {
    proposal
        .edits
        .iter()
        .map(|edit| {
            let mut row = AppliedRefinementEdit::planned(
                edit,
                edit.action.unwrap_or(RefinementAction::Create),
                edit.kind.unwrap_or(RefinementKind::Memory),
                computed_edit_id(edit).unwrap_or_default(),
            );
            row.error = Some(error.to_string());
            row
        })
        .collect()
}

pub struct ApplyOptions {
    pub id: String,
    pub rollback_of: Option<String>,
    pub scope: Option<HarnessScope>,
    /// Target-scope state captured before planning; edits whose entry changed
    /// since the baseline are rejected.
    pub baseline_state: Option<HarnessState>,
    /// The resolved `factory.enabled` opt-in (default off). While it is off,
    /// factory create/update edits refuse with the one disabled message, the
    /// same gate the kernel-side factory writers raise
    /// (`rlm.factory.require_factory_enabled`).
    pub factory_enabled: bool,
    /// The read-only package overlay (upstream #2298): update and delete
    /// edits against its ids are refused; a same-id create is an editable
    /// override.
    pub package_state: Option<std::sync::Arc<HarnessState>>,
}

/// The minimum time between two rewrites of one status note: an automatic
/// refine reviews every turn or compaction, and a status note rewritten at
/// each would churn its version, the store and the model's notices for
/// progress the next rewrite replaces anyway. A rollback is exempt.
pub const STATUS_REWRITE_MIN_INTERVAL_MS: u64 = 10 * 60 * 1000;

/// Rewrite a proposal's edits so a `Create` with `lane: Status` and a
/// matching `(kind, path)` as an existing status entry becomes an
/// `Update` of that entry instead of adding a second one. Pure (returns
/// a new proposal; the input stays untouched), and a no-op when no edit
/// cites the status lane. This lands the design doc §3 two-lane behaviour
/// — status notes replace in place, lessons continue through the normal
/// learning loop.
#[must_use]
pub fn rewrite_status_replace_in_place(
    proposal: &RefinementProposal,
    state: &HarnessState,
) -> RefinementProposal {
    let needs_rewrite = proposal.edits.iter().any(|edit| {
        matches!(edit.lane, Some(super::RefinementLane::Status))
            && matches!(edit.action, Some(RefinementAction::Create))
    });
    if !needs_rewrite {
        return proposal.clone();
    }
    let mut out = proposal.clone();
    for edit in &mut out.edits {
        if !matches!(edit.lane, Some(super::RefinementLane::Status))
            || !matches!(edit.action, Some(RefinementAction::Create))
        {
            continue;
        }
        let Some(kind) = edit.kind else {
            continue;
        };
        let Some(path) = edit.path.as_ref() else {
            continue;
        };
        // Find the existing status entry with the same (kind, path).
        // Multiple matches are unexpected (a prior rewrite would have
        // collapsed them), but when they exist pick the latest by
        // updated_at so the newest state wins.
        let Some(target) = state
            .entries
            .get(&kind)
            .and_then(|entries| {
                entries
                    .values()
                    .filter(|entry| {
                        matches!(entry.lane, super::RefinementLane::Status) && &entry.path == path
                    })
                    .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
            })
            .map(|entry| entry.id.clone())
        else {
            continue;
        };
        edit.action = Some(RefinementAction::Update);
        edit.id = Some(target);
    }
    out
}

/// Apply every edit in `proposal` to `state` and return the
/// [`RefinementResult`] record of what landed.
///
/// # Panics
///
/// Panics only on an internal invariant violation (an edit that passed
/// `validate_edit` must have its `action` set); user input never
/// triggers one.
pub fn apply_refinement_proposal(
    state: &mut HarnessState,
    proposal: &RefinementProposal,
    options: ApplyOptions,
) -> super::RefinementResult {
    let rewritten = rewrite_status_replace_in_place(proposal, state);
    let proposal: &RefinementProposal = &rewritten;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
    let mut unchanged_edits = 0_usize;
    let mut applied_edits: Vec<AppliedRefinementEdit> = Vec::new();
    let mut proposal_modified_keys: std::collections::HashSet<String> =
        std::collections::HashSet::default();
    for edit in &proposal.edits {
        // Extension edits never enter the harness store (see
        // `super::extension`).
        if super::extension::extension_kind(edit).is_some() {
            continue;
        }
        let computed_id = computed_edit_id(edit);
        let id = computed_id.clone().unwrap_or_default();
        let validation_error = validate_edit(edit, computed_id.as_deref());
        let Some(kind) = edit.kind else {
            let mut row = AppliedRefinementEdit::planned(
                edit,
                RefinementAction::Create,
                RefinementKind::Memory,
                id.clone(),
            );
            row.error = validation_error;
            applied_edits.push(row);
            continue;
        };
        if let Some(error) = validation_error {
            let mut row = AppliedRefinementEdit::planned(
                edit,
                edit.action.unwrap_or(RefinementAction::Create),
                kind,
                id.clone(),
            );
            row.error = Some(error);
            applied_edits.push(row);
            continue;
        }
        let action = edit.action.unwrap();
        let records = state.entries.get_mut(&kind).unwrap();
        let before = records.get(&id).cloned();
        // Package entries never exist in the editable store: an update or
        // delete that finds no editable entry but a package one is a
        // refused mutation, not a missing entry.
        if before.is_none()
            && matches!(action, RefinementAction::Update | RefinementAction::Delete)
            && options.package_state.as_ref().is_some_and(|package| {
                package
                    .entries
                    .get(&kind)
                    .is_some_and(|entries| entries.contains_key(&id))
            })
        {
            let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
            row.error = Some(
                "package harness entry is read-only; create an editable same-kind, same-id override instead"
                    .to_string(),
            );
            applied_edits.push(row);
            continue;
        }
        let entry_key = format!("{}:{id}", kind_name(kind));
        let baseline = options.baseline_state.as_ref().and_then(|baseline| {
            baseline
                .entries
                .get(&kind)
                .and_then(|entries| entries.get(&id).cloned())
        });
        // Unmodelled keys are other producers' bookkeeping (TS compares the
        // entries without `trust`, settled at turn boundaries): their moving
        // meanwhile is no edit of the entry.
        if options.baseline_state.is_some()
            && !proposal_modified_keys.contains(&entry_key)
            && serde_json::to_value(before.as_ref().map(HarnessEntry::modelled)).ok()
                != serde_json::to_value(baseline.as_ref().map(HarnessEntry::modelled)).ok()
        {
            let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
            row.before = before;
            row.error = Some("entry changed during refinement planning".to_string());
            applied_edits.push(row);
            continue;
        }
        // The opt-in gate, the host-side mirror of the kernel writers'
        // one refusal (`require_factory_enabled`): while `factory.enabled`
        // is off, a refinement cannot author or re-author factory entries,
        // exactly like every kernel factory write. The refusal precedes
        // the create/update existence checks, so the disabled message is
        // unconditional while off. A delete is not authoring: cleanup
        // stays available, the gate's documented split.
        if kind == RefinementKind::Factory
            && action != RefinementAction::Delete
            && !options.factory_enabled
        {
            let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
            row.before = before;
            row.error = Some(super::FACTORY_DISABLED_MESSAGE.to_string());
            applied_edits.push(row);
            continue;
        }
        if action == RefinementAction::Delete {
            if before.is_none() {
                let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
                row.error = Some("entry not found".to_string());
                applied_edits.push(row);
                continue;
            }
            records.remove(&id);
            proposal_modified_keys.insert(entry_key);
            let mut row = AppliedRefinementEdit::planned(edit, action, kind, id);
            row.before = before;
            row.applied = true;
            applied_edits.push(row);
            continue;
        }
        let status_lane = edit
            .lane
            .or_else(|| before.as_ref().map(|entry| entry.lane))
            .is_some_and(|lane| lane.is_status());
        // Status notes are session state: a global refine never writes one
        // (a delete still cleans one up, and a rollback restores what was).
        if options.scope == Some(HarnessScope::Global)
            && options.rollback_of.is_none()
            && status_lane
        {
            let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
            row.before = before;
            row.error = Some(
                "status notes are session state and stay local; a global refinement does not write them"
                    .to_string(),
            );
            applied_edits.push(row);
            continue;
        }
        if action == RefinementAction::Create && before.is_some() {
            let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
            row.before = before;
            row.error = Some("entry already exists".to_string());
            applied_edits.push(row);
            continue;
        }
        if action == RefinementAction::Update && before.is_none() {
            let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
            row.error = Some("entry not found".to_string());
            applied_edits.push(row);
            continue;
        }
        if action == RefinementAction::Update
            && status_lane
            && options.rollback_of.is_none()
            && !proposal_modified_keys.contains(&entry_key)
            && let Some(age_ms) = before
                .as_ref()
                .and_then(|entry| crate::cron::parse_iso_millis(&entry.updated_at))
                .map(|updated_at| now_ms.saturating_sub(updated_at))
            && age_ms < STATUS_REWRITE_MIN_INTERVAL_MS
        {
            let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
            row.before = before;
            row.error = Some(format!(
                "status note was rewritten {}s ago; a status note is rewritten at most once every {} minutes",
                age_ms / 1000,
                STATUS_REWRITE_MIN_INTERVAL_MS / 60_000
            ));
            applied_edits.push(row);
            unchanged_edits += 1;
            continue;
        }
        // An update replaces the entry wholesale, and the refiner only saw the
        // overview's snippet of it: an entry it saw truncated would lose the
        // part it never saw (#1317). A rollback restores recorded snapshots,
        // not refiner output, so it is exempt; an entry this proposal itself
        // wrote is whole in the proposal. A status note is replaced in full
        // by design (the refiner writes the whole current note), so it is
        // exempt too.
        if action == RefinementAction::Update
            && !status_lane
            && options.rollback_of.is_none()
            && !proposal_modified_keys.contains(&entry_key)
        {
            let hidden = before
                .as_ref()
                .map_or(0, super::executor::overview_hidden_chars);
            if hidden > 0 {
                let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
                row.before = before;
                row.error = Some(format!(
                    "entry was truncated in the refiner's view (+{hidden} chars not shown); an update would replace content it never saw"
                ));
                applied_edits.push(row);
                continue;
            }
        }
        let after = HarnessEntry {
            id: id.clone(),
            kind,
            title: edit
                .title
                .clone()
                .or_else(|| before.as_ref().map(|entry| entry.title.clone()))
                .unwrap_or_else(|| id.clone()),
            content: edit
                .content
                .clone()
                .or_else(|| before.as_ref().map(|entry| entry.content.clone()))
                .unwrap_or_default(),
            path: edit
                .path
                .clone()
                .or_else(|| before.as_ref().map(|entry| entry.path.clone()))
                .unwrap_or_else(|| "general".to_string()),
            scope: before
                .as_ref()
                .and_then(|entry| entry.scope)
                .or(options.scope)
                .or(Some(HarnessScope::Local)),
            reference: edit
                .reference
                .clone()
                .or_else(|| before.as_ref().map(|entry| entry.reference.clone()))
                .unwrap_or_default(),
            arguments: edit
                .arguments
                .clone()
                .or_else(|| before.as_ref().map(|entry| entry.arguments.clone()))
                .unwrap_or_default(),
            metadata: edit
                .metadata
                .clone()
                .or_else(|| before.as_ref().map(|entry| entry.metadata.clone()))
                .unwrap_or_default(),
            source: "refine".to_string(),
            created_at: before
                .as_ref()
                .map_or_else(now_iso, |entry| entry.created_at.clone()),
            updated_at: now_iso(),
            version: before.as_ref().map_or(1, |entry| entry.version + 1),
            // A refine inherits the entry's fingerprint links so a
            // replacement keeps them. An edit may cite new fingerprints to
            // add (`RefinementEdit.targets_fingerprints`), and the union is
            // kept — coverage only ever grows from a refiner's own claims.
            targets_fingerprints: {
                let mut merged = before
                    .as_ref()
                    .map(|entry| entry.targets_fingerprints.clone())
                    .unwrap_or_default();
                if let Some(cited) = &edit.targets_fingerprints {
                    for id in cited {
                        let trimmed = id.trim();
                        if !trimmed.is_empty() && !merged.iter().any(|existing| existing == trimmed)
                        {
                            merged.push(trimmed.to_string());
                        }
                    }
                }
                merged
            },
            // A refine inherits the prior entry's lane; a brand-new entry
            // takes the edit's cited lane when present, else lesson (the
            // default). The status rewrite above has already remapped a
            // Create to an Update when a status entry at (kind, path)
            // existed, so a Create here with lane: status is genuinely new.
            lane: edit
                .lane
                .or_else(|| before.as_ref().map(|entry| entry.lane))
                .unwrap_or_default(),
            // TS spreads `before` first: a key this function does not model
            // survives an update instead of being dropped by the rewrite.
            extensions: before
                .as_ref()
                .map(|entry| entry.extensions.clone())
                .unwrap_or_default(),
        };
        let mut after = after;
        if let Some(enabled) = edit.enabled {
            after.set_enabled(enabled);
        }
        if before
            .as_ref()
            .is_some_and(|before| before.same_written_fields(&after))
        {
            let mut row = AppliedRefinementEdit::planned(edit, action, kind, id.clone());
            row.before = before;
            row.error = Some("unchanged: the entry already holds these values".to_string());
            applied_edits.push(row);
            unchanged_edits += 1;
            continue;
        }
        records.insert(id.clone(), after.clone());
        proposal_modified_keys.insert(entry_key);
        let mut row = AppliedRefinementEdit::planned(edit, action, kind, id);
        row.before = before;
        row.after = Some(after);
        row.applied = true;
        applied_edits.push(row);
    }
    let changes: Vec<String> = applied_edits
        .iter()
        .filter(|edit| edit.applied)
        .map(|edit| {
            format!(
                "{} {}:{}",
                action_name(edit.action),
                kind_name(edit.kind),
                edit.id
            )
        })
        .collect();
    // A proposal whose writes were all no-ops (unchanged entries, status
    // notes inside their rewrite interval) left the store as it was: it
    // records no event.
    if !changes.is_empty() || unchanged_edits == 0 {
        state.refinements.push(HarnessRefinementEvent {
            id: options.id.clone(),
            trigger: proposal.summary.clone(),
            changes,
            evidence: proposal.rationale.clone(),
            outcome: proposal.expected_outcome.clone(),
            created_at: now_iso(),
            reason: None,
        });
    }
    super::RefinementResult {
        id: options.id,
        summary: proposal.summary.clone(),
        rationale: proposal.rationale.clone(),
        expected_outcome: proposal.expected_outcome.clone(),
        applied_edits,
        harness_state_path: String::new(),
        rollback_of: options.rollback_of,
        scope: options.scope,
        extensions: serde_json::Map::new(),
    }
}

/// The proposal that reverts a previously applied result.
#[must_use]
pub fn rollback_proposal(target: &super::RefinementResult) -> RefinementProposal {
    let mut edits: Vec<RefinementEdit> = Vec::new();
    for edit in target.applied_edits.iter().rev() {
        if !edit.applied {
            continue;
        }
        if let Some(before) = &edit.before {
            edits.push(RefinementEdit {
                action: Some(if edit.after.is_some() {
                    RefinementAction::Update
                } else {
                    RefinementAction::Create
                }),
                kind: Some(edit.kind),
                id: Some(edit.id.clone()),
                title: Some(before.title.clone()),
                content: Some(before.content.clone()),
                path: Some(before.path.clone()),
                reference: Some(before.reference.clone()),
                arguments: Some(before.arguments.clone()),
                metadata: Some(before.metadata.clone()),
                reason: Some(format!("Rollback {}", target.id)),
                // The flag reverts only when this refinement changed it: a
                // later, independent enable/disable stays.
                enabled: (edit.after.as_ref().map(HarnessEntry::is_enabled)
                    != Some(before.is_enabled()))
                .then_some(before.is_enabled()),
                lane: Some(before.lane),
                // A rollback restores the prior entry's exact coverage set.
                targets_fingerprints: Some(before.targets_fingerprints.clone()),
            });
        } else if edit.after.is_some() {
            edits.push(RefinementEdit {
                action: Some(RefinementAction::Delete),
                kind: Some(edit.kind),
                id: Some(edit.id.clone()),
                reason: Some(format!("Rollback {}", target.id)),
                ..Default::default()
            });
        }
    }
    RefinementProposal {
        summary: format!("Rollback refinement {}", target.id),
        rationale: format!(
            "Restores continual harness state snapshots from refinement {}.",
            target.id
        ),
        expected_outcome: "Faulty refinement edits are reverted.".to_string(),
        edits,
    }
}

fn action_name(action: RefinementAction) -> &'static str {
    match action {
        RefinementAction::Create => "create",
        RefinementAction::Update => "update",
        RefinementAction::Delete => "delete",
    }
}

fn kind_name(kind: RefinementKind) -> &'static str {
    match kind {
        RefinementKind::Prompt => "prompt",
        RefinementKind::Memory => "memory",
        RefinementKind::Skill => "skill",
        RefinementKind::Subagent => "subagent",
        RefinementKind::Factory => "factory",
    }
}

/// Byte-based input token bound (one token per UTF-8 byte).
fn refinement_input_token_bound(text: &str) -> u64 {
    text.len() as u64
}

/// Fit the refinement request into the model context: trim conversation from
/// the front (binary search) and clamp output tokens.
///
/// # Errors
///
/// Error when even the trimmed prompt leaves no room for output tokens.
pub fn refinement_request(
    model: &pa_types::ai::Model,
    system_prompt: &str,
    conversation_text: &str,
    build_prompt: &dyn Fn(&str) -> String,
    output_reserve: u64,
) -> anyhow::Result<(u64, String)> {
    let system_reserve =
        refinement_input_token_bound(system_prompt) + REFINEMENT_CONTEXT_OVERHEAD_TOKENS;
    let input_budget = model.context_window.saturating_sub(
        model
            .max_tokens
            .min(output_reserve)
            .min(model.context_window / 2),
    );
    let mut user_prompt = build_prompt(conversation_text);
    if system_reserve + refinement_input_token_bound(&user_prompt) > input_budget
        && !conversation_text.is_empty()
    {
        let prompt_for_length = |length: usize| -> String {
            let start = conversation_text.len().saturating_sub(length);
            // Avoid splitting a UTF-8 sequence (the TS surrogate skip).
            let mut start = start.min(conversation_text.len());
            while start < conversation_text.len() && !conversation_text.is_char_boundary(start) {
                start += 1;
            }
            build_prompt(&format!(
                "[Earlier conversation omitted to fit the model context.]\n{}",
                &conversation_text[start..]
            ))
        };
        let mut low = 0usize;
        let mut high = conversation_text.len();
        while low < high {
            let length = (low + high).div_ceil(2);
            if system_reserve + refinement_input_token_bound(&prompt_for_length(length))
                <= input_budget
            {
                low = length;
            } else {
                high = length - 1;
            }
        }
        user_prompt = prompt_for_length(low);
    }
    let max_tokens = model.max_tokens.min(
        model
            .context_window
            .saturating_sub(system_reserve + refinement_input_token_bound(&user_prompt)),
    );
    if max_tokens == 0 {
        anyhow::bail!(
            "Refinement prompt leaves no room for output in the model's context window; retry with a smaller request."
        );
    }
    Ok((max_tokens, user_prompt))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_note() -> RefinementEdit {
        RefinementEdit {
            action: Some(RefinementAction::Create),
            kind: Some(RefinementKind::Memory),
            id: Some("cwd".to_string()),
            title: Some("Working directory".to_string()),
            content: Some("/work/repo".to_string()),
            path: Some("session/cwd".to_string()),
            lane: Some(super::super::RefinementLane::Status),
            ..RefinementEdit::default()
        }
    }

    fn apply(scope: HarnessScope, state: &mut HarnessState) -> super::super::RefinementResult {
        apply_refinement_proposal(
            state,
            &RefinementProposal {
                edits: vec![status_note()],
                ..RefinementProposal::default()
            },
            ApplyOptions {
                id: "refine_test".to_string(),
                rollback_of: None,
                scope: Some(scope),
                baseline_state: None,
                factory_enabled: false,
                package_state: None,
            },
        )
    }

    #[test]
    fn a_status_note_is_written_locally_and_refused_globally() {
        let mut global = super::super::empty_harness_state();
        let refused = apply(HarnessScope::Global, &mut global);
        assert!(!refused.applied_edits[0].applied);
        assert!(
            refused.applied_edits[0]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("stay local")),
            "{:?}",
            refused.applied_edits[0].error
        );
        assert!(global.entries[&RefinementKind::Memory].is_empty());

        let mut local = super::super::empty_harness_state();
        let written = apply(HarnessScope::Local, &mut local);
        assert!(written.applied_edits[0].applied);
        assert!(local.entries[&RefinementKind::Memory].contains_key("cwd"));
    }

    fn apply_edits(
        state: &mut HarnessState,
        edits: Vec<RefinementEdit>,
    ) -> super::super::RefinementResult {
        apply_refinement_proposal(
            state,
            &RefinementProposal {
                edits,
                ..RefinementProposal::default()
            },
            ApplyOptions {
                id: format!("refine_{}", state.refinements.len()),
                rollback_of: None,
                scope: Some(HarnessScope::Local),
                baseline_state: None,
                factory_enabled: false,
                package_state: None,
            },
        )
    }

    fn age_note(state: &mut HarnessState, id: &str) {
        let entry = state
            .entries
            .get_mut(&RefinementKind::Memory)
            .and_then(|entries| entries.get_mut(id))
            .expect("the note");
        entry.updated_at = "2026-01-01T00:00:00.000Z".to_string();
    }

    fn note(state: &HarnessState, id: &str) -> HarnessEntry {
        state.entries[&RefinementKind::Memory][id].clone()
    }

    /// An update that leaves every written field as it was keeps the
    /// entry's version and timestamp, records no event, and is not applied.
    #[test]
    fn an_unchanged_update_is_a_no_op() {
        let mut state = super::super::empty_harness_state();
        let lesson = RefinementEdit {
            action: Some(RefinementAction::Create),
            kind: Some(RefinementKind::Memory),
            id: Some("tests".to_string()),
            title: Some("Run the tests".to_string()),
            content: Some("cargo test -p pa-core --lib".to_string()),
            ..RefinementEdit::default()
        };
        assert!(apply_edits(&mut state, vec![lesson.clone()]).applied_edits[0].applied);
        let before = note(&state, "tests");
        let events = state.refinements.len();

        let same = RefinementEdit {
            action: Some(RefinementAction::Update),
            ..lesson
        };
        let result = apply_edits(&mut state, vec![same]);
        assert!(!result.applied_edits[0].applied);
        assert!(
            result.applied_edits[0]
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("unchanged")),
            "{:?}",
            result.applied_edits[0].error
        );
        assert_eq!(note(&state, "tests"), before);
        assert_eq!(state.refinements.len(), events);
    }

    /// A status note is rewritten at most once per
    /// [`STATUS_REWRITE_MIN_INTERVAL_MS`]; past it the rewrite applies.
    #[test]
    fn a_status_rewrite_inside_the_minimum_interval_is_skipped() {
        let mut state = super::super::empty_harness_state();
        assert!(apply_edits(&mut state, vec![status_note()]).applied_edits[0].applied);
        let events = state.refinements.len();
        let moved = RefinementEdit {
            id: None,
            content: Some("/work/other".to_string()),
            ..status_note()
        };

        let result = apply_edits(&mut state, vec![moved.clone()]);
        let row = &result.applied_edits[0];
        assert!(!row.applied);
        assert_eq!(row.action, RefinementAction::Update);
        assert!(
            row.error
                .as_deref()
                .is_some_and(|error| error.contains("at most once every 10 minutes")),
            "{:?}",
            row.error
        );
        assert_eq!(note(&state, "cwd").content, "/work/repo");
        assert_eq!(note(&state, "cwd").version, 1);
        assert_eq!(state.refinements.len(), events);

        age_note(&mut state, "cwd");
        let result = apply_edits(&mut state, vec![moved]);
        assert!(
            result.applied_edits[0].applied,
            "{:?}",
            result.applied_edits[0].error
        );
        assert_eq!(note(&state, "cwd").content, "/work/other");
        assert_eq!(note(&state, "cwd").version, 2);
    }

    /// A status note longer than the refiner's overview snippet is still
    /// replaced: the refiner writes the whole note.
    #[test]
    fn a_truncated_status_note_is_replaced_in_full() {
        let mut state = super::super::empty_harness_state();
        let long = RefinementEdit {
            content: Some("x".repeat(10_000)),
            ..status_note()
        };
        assert!(apply_edits(&mut state, vec![long]).applied_edits[0].applied);
        assert!(super::super::executor::overview_hidden_chars(&note(&state, "cwd")) > 0);
        age_note(&mut state, "cwd");
        let result = apply_edits(&mut state, vec![status_note()]);
        assert!(
            result.applied_edits[0].applied,
            "{:?}",
            result.applied_edits[0].error
        );
        assert_eq!(note(&state, "cwd").content, "/work/repo");
    }
}
