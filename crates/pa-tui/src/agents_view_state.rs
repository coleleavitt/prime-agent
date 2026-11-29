//! The agents-view data layer: one reconcile of the daemon's live roster and the saved-session
//! catalog into unified records, then section grouping, search, and the row/layout shapes the
//! view renders. Pure functions on JSON summaries; the view module owns input and painting.

use std::collections::HashMap;

use pa_types::daemon::agent_roster::AgentRosterStatus;
use serde_json::Value;

use crate::agents_view_forest::session_title;
use crate::agents_view_search::score_search;
use crate::width::str_width;

/// One of the sections every unified record sorts into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Running,
    Idle,
    Inactive,
    /// Another agent product's sessions (the daemon's `list_external_sessions`
    /// rows): listed last, opened by importing them.
    External,
}

#[must_use]
pub fn section_title(section: Section) -> &'static str {
    match section {
        Section::Running => "Running",
        Section::Idle => "Idle",
        Section::Inactive => "Inactive",
        // The rows' own `sourceLabel` names the section when they carry one.
        Section::External => "Other agents",
    }
}

pub(crate) fn section_rank(section: Section) -> u8 {
    match section {
        Section::Running => 0,
        Section::Idle => 1,
        Section::Inactive => 2,
        Section::External => 3,
    }
}

/// An external-session catalog row (it names its `source`).
pub(crate) fn is_external_row(row: &Value) -> bool {
    get_str(row, "source").is_some_and(|source| !source.is_empty())
}

fn section_from_status(status: AgentRosterStatus) -> Section {
    match status {
        AgentRosterStatus::Running => Section::Running,
        AgentRosterStatus::Idle => Section::Idle,
        AgentRosterStatus::Inactive => Section::Inactive,
    }
}

/// One merged row source: the live roster summary, the saved catalog row, or both. Daemon data
/// stays authoritative; saved data only enriches the durable/search fields.
#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedRecord {
    /// The slim session summary of a roster entry (`summary` field).
    pub daemon: Option<Value>,
    /// One saved-session catalog row (`session_list_item.session`).
    pub saved: Option<Value>,
    pub status: Option<AgentRosterStatus>,
    /// The stable UI key (first alias).
    pub identity: String,
    /// Every key this record is reachable by (selection survival).
    pub aliases: Vec<String>,
    pub section: Section,
    /// The query-relevance score behind the ranked list (lower is better);
    /// `None` for retained ancestors and unqueried rosters.
    pub search_score: Option<f64>,
}

fn get_str<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// The stable key form of a session-file path. The daemon publishes the
/// SAME file in two string forms on Windows (the operator's 2026-10-08
/// grouped-sessions report): live worker summaries and the saved-catalog
/// scan serve the raw `C:\...` form, while the spawn ledger's seeded
/// roster rows and passive saved rows serve `Path::canonicalize`'s
/// verbatim `\\?\C:\...` form - and Windows paths compare
/// case-insensitively on the filesystem. The join keys must converge the
/// same two forms the daemon's own `same_session_file` converges, or
/// ledger-derived children detach and each family re-groups under one
/// wrong root.
pub(crate) fn normalize_session_file_path(path: &str) -> String {
    let trimmed = path
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| path.strip_prefix(r"\\?\").map(str::to_string))
        .unwrap_or_else(|| path.to_string());
    if cfg!(windows) {
        trimmed.to_lowercase()
    } else {
        trimmed
    }
}

/// The canonical file identity: the normalized path under the `file:` key
/// prefix (the saved catalog already serves absolute paths, so lexical
/// normalization is enough; TS canonicalizes).
pub(crate) fn file_identity(path: &str) -> String {
    format!("file:{}", normalize_session_file_path(path))
}

/// The aliases of one roster entry summary, in TS order. A remote row's
/// id aliases carry its host scope (TS #2516 `summaryIdentityAliases`'s
/// review fix): a peer publishes its own session ids, so an unscoped
/// alias would let a local saved session with the same ids join the
/// remote row's record (absorbing its file) - and remote rows block
/// attach, so the local copy would become unopenable while the remote
/// one renders.
fn daemon_aliases(summary: &Value) -> Vec<String> {
    let mut aliases = Vec::new();
    if get_str(summary, "runtimeKind") == Some("subagent") && summary.get("rlmChildId").is_some() {
        // The roster entry's agentId is the parent-qualified child id (TS computes it client-side;
        // pa-types owns the one formula).
        let agent_id = pa_types::daemon::agent_roster::roster_agent_id_for_summary(summary);
        aliases.push(format!("agent:{agent_id}"));
    }
    if let Some(file) = get_str(summary, "sessionFile") {
        aliases.push(file_identity(file));
    }
    let scope = crate::agents_view_forest::identity_scope(summary);
    if let Some(id) = get_str(summary, "sessionId") {
        aliases.push(format!("{scope}session:{id}"));
    }
    if let Some(active) = get_str(summary, "activeSessionId") {
        aliases.push(format!("{scope}active:{active}"));
    }
    if let Some(id) = get_str(summary, "id") {
        aliases.push(format!("{scope}active:{id}"));
    }
    aliases
}

fn saved_aliases(saved: &Value) -> Vec<String> {
    let mut aliases = Vec::new();
    if let Some(path) = get_str(saved, "path") {
        aliases.push(file_identity(path));
    }
    if let Some(id) = get_str(saved, "id") {
        aliases.push(format!("session:{id}"));
    }
    aliases
}

/// The SESSION column's width cap (TS `Math.min(28, ...)`, which `build_layout` mirrors): the
/// widest the name column ever renders.
const SESSION_NAME_COLUMN_MAX_CELLS: usize = 28;

/// The widest title the SESSION column renders: the column cap minus the two cells every agent
/// row spends on its icon and gap.
const SESSION_TITLE_MAX_CELLS: usize = SESSION_NAME_COLUMN_MAX_CELLS - 2;

/// The picker's name target: the SESSION column's own title, clipped at the column's own cap.
/// The fork's transcript corpus is searched in its own lower tier, not in this name target.
fn session_search_name(summary: &Value) -> String {
    truncate_text(&session_title(summary), SESSION_TITLE_MAX_CELLS)
}

/// The saved row's prepared transcript corpus: [`prepare_saved_search_text`] moves
/// `allMessagesText` here, normalized once instead of per keystroke.
const SAVED_SEARCH_TEXT_FIELD: &str = "searchText";

/// The first message's search target cap: a pasted wall of text searches by its opening.
const FIRST_MESSAGE_SEARCH_MAX_CHARS: usize = 4096;

/// Prepare one saved catalog row for search on arrival: its transcript corpus
/// (`allMessagesText`, up to 64 KiB) is normalized the way the search normalizes a needle
/// (lowercase, whitespace runs collapsed) and kept as `searchText`; the raw corpus is dropped
/// (nothing else reads it). Idempotent: a carried row keeps its prepared text.
pub(crate) fn prepare_saved_search_text(row: &mut Value) {
    let Some(object) = row.as_object_mut() else {
        return;
    };
    if let Some(Value::String(text)) = object.remove("allMessagesText") {
        object.insert(
            SAVED_SEARCH_TEXT_FIELD.to_string(),
            Value::String(crate::agents_view_search::normalize_search_text(&text)),
        );
    }
}

/// The pull-request search target (Claude Code's `pr #<n> <repo>`), empty without a link.
fn pr_search_text(summary: &Value) -> String {
    summary
        .get("prNumber")
        .and_then(Value::as_u64)
        .map(|number| {
            let repository = get_str(summary, "prRepository").unwrap_or_default();
            format!("pr #{number} {repository}").trim_end().to_string()
        })
        .unwrap_or_default()
}

/// The picker targets of one unified record: the SESSION column's own title as the name target,
/// the durable session id, the cwd, the git branch, the first message, and the saved transcript
/// corpus. Daemon data wins; a saved row fills the gaps.
pub(crate) fn record_search_text(record: &UnifiedRecord) -> SessionSearchText<'_> {
    let summary = summary_for_record(record);
    let pick = |daemon: Option<&str>, saved: Option<&str>| {
        daemon
            .filter(|value| !value.is_empty())
            .or(saved)
            .unwrap_or_default()
            .to_string()
    };
    SessionSearchText {
        name: session_search_name(&summary),
        id: pick(
            record
                .daemon
                .as_ref()
                .and_then(|daemon| get_str(daemon, "sessionId")),
            record.saved.as_ref().and_then(|row| get_str(row, "id")),
        ),
        cwd: pick(
            record
                .daemon
                .as_ref()
                .and_then(|daemon| get_str(daemon, "cwd")),
            record.saved.as_ref().and_then(|row| get_str(row, "cwd")),
        ),
        branch: get_str(&summary, "gitBranch")
            .unwrap_or_default()
            .to_string(),
        pr: pr_search_text(&summary),
        first_message: get_str(&summary, "firstMessage")
            .filter(|text| *text != "(no messages)")
            .map(|text| text.chars().take(FIRST_MESSAGE_SEARCH_MAX_CHARS).collect())
            .unwrap_or_default(),
        transcript: record
            .saved
            .as_ref()
            .and_then(|row| get_str(row, SAVED_SEARCH_TEXT_FIELD))
            .unwrap_or_default(),
        // A remote row is findable by its MagicDNS hostname and its
        // display model id (TS #2516's review fix: filtering by the
        // tailnet host must surface every remote agent on that machine).
        host: [
            get_str(&summary, "remoteHost").map(str::to_string),
            summary
                .get("remoteModel")
                .and_then(|model| model.get("modelId"))
                .and_then(Value::as_str)
                .map(|id| {
                    let provider = model_provider_or_default(&summary);
                    format!("{provider}/{id}")
                }),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string(),
    }
}

/// The remote model display string's provider half ("provider/modelId"),
/// with a bare-id fallback.
fn model_provider_or_default(summary: &Value) -> String {
    summary
        .get("remoteModel")
        .and_then(|model| model.get("provider"))
        .and_then(Value::as_str)
        .unwrap_or("remote")
        .to_string()
}

/// Merge the live roster entries and the saved catalog rows into unified records without
/// inventing runtime ancestry: roster data wins, saved rows only join through a shared alias.
/// `scope_root_session` names a scoped view's root: the view resolves its subtree through the
/// root's record but never lists the root, so that record stays whatever its lifecycle.
pub fn reconcile_unified_sessions(
    roster: &[Value],
    saved: &[Value],
    scope_root_session: Option<&str>,
) -> Vec<UnifiedRecord> {
    let mut records: Vec<UnifiedRecord> = Vec::new();
    let mut by_alias: HashMap<String, usize> = HashMap::new();

    for entry in roster {
        let summary = entry.get("summary").cloned().unwrap_or(Value::Null);
        // Only live rows render (TS `shouldShowAgentsViewSession`): a message-less draft never
        // surfaces a roster row; subagent workers are live before their first message.
        let scope_root =
            scope_root_session.is_some_and(|root| get_str(&summary, "sessionId") == Some(root));
        if get_str(&summary, "lifecycle") != Some("live") && !scope_root {
            continue;
        }
        let status = entry
            .get("status")
            .and_then(Value::as_str)
            .and_then(parse_status);
        let aliases = daemon_aliases(&summary);
        let Some(identity) = aliases.first().cloned() else {
            continue;
        };
        let section = status.map_or(Section::Idle, section_from_status);
        let index = records.len();
        for alias in &aliases {
            by_alias.insert(alias.clone(), index);
        }
        let record = UnifiedRecord {
            daemon: Some(summary),
            saved: None,
            status,
            identity,
            aliases,
            section,
            search_score: None,
        };
        records.push(record);
    }

    for row in saved {
        let aliases = saved_aliases(row);
        let Some(identity) = aliases.first().cloned() else {
            continue;
        };
        let joined = aliases
            .iter()
            .find_map(|alias| by_alias.get(alias))
            .copied();
        if let Some(index) = joined {
            // Saved data enriches the live record's durable fields.
            let record = &mut records[index];
            record.saved = Some(row.clone());
            for alias in &aliases {
                if !record.aliases.contains(alias) {
                    record.aliases.push(alias.clone());
                }
                by_alias.insert(alias.clone(), index);
            }
            continue;
        }
        let index = records.len();
        for alias in &aliases {
            by_alias.insert(alias.clone(), index);
        }
        let record = UnifiedRecord {
            daemon: None,
            saved: Some(row.clone()),
            status: None,
            identity,
            aliases,
            section: if is_external_row(row) {
                Section::External
            } else {
                Section::Inactive
            },
            search_score: None,
        };
        records.push(record);
    }
    records
}

fn parse_status(status: &str) -> Option<AgentRosterStatus> {
    match status {
        "running" => Some(AgentRosterStatus::Running),
        "idle" => Some(AgentRosterStatus::Idle),
        "inactive" => Some(AgentRosterStatus::Inactive),
        _ => None,
    }
}

/// The merged summary a row renders and acts on (TS `summaryForUnifiedRecord`): the live summary
/// when one exists, saved fields fill the gaps; saved-only records synthesize the archived shape.
pub fn summary_for_record(record: &UnifiedRecord) -> Value {
    let saved = record.saved.as_ref();
    if let Some(daemon) = &record.daemon {
        let mut merged = daemon.clone();
        if let Some(saved) = saved {
            // Saved fields only fill gaps; live data stays authoritative.
            let enrich = |merged: &mut Value, field: &str, saved: &Value| {
                if merged.get(field).is_none_or(Value::is_null)
                    && let Some(value) = saved.get(field).filter(|v| !v.is_null())
                {
                    merged[field] = value.clone();
                }
            };
            enrich(
                &mut merged,
                "sessionName",
                &serde_json::json!({ "sessionName": saved.get("name") }),
            );
            enrich(&mut merged, "firstMessage", saved);
            enrich(&mut merged, "usage", saved);
            enrich(&mut merged, "sessionFile", saved);
            enrich(&mut merged, "parentSessionPath", saved);
            enrich(&mut merged, "created", saved);
            enrich(&mut merged, "modified", saved);
            enrich(
                &mut merged,
                "lastActivityAt",
                &serde_json::json!({ "lastActivityAt": saved.get("modified") }),
            );
            if merged.get("model").is_none_or(Value::is_null)
                && let Some(model) = saved.get("model")
            {
                merged["model"] = json_model(model);
            }
            // The saved catalog row carries the persisted thinking level: it fills the same gap
            // the model does, so a row that lost its level keeps rendering "model:level".
            enrich(&mut merged, "thinkingLevel", saved);
            enrich(&mut merged, "gitBranch", saved);
            // The pull request the session linked (Claude Code's PR tag): durable, saved-only.
            enrich(&mut merged, "prNumber", saved);
            enrich(&mut merged, "prRepository", saved);
        }
        merged
    } else {
        let saved = saved.cloned().unwrap_or(Value::Null);
        let id = get_str(&saved, "id").unwrap_or_default().to_string();
        let modified = get_str(&saved, "modified").unwrap_or_default().to_string();
        let created = get_str(&saved, "created").unwrap_or_default().to_string();
        let mut summary = serde_json::json!({
            "id": id,
            "sessionId": id,
            "lifecycle": "archived",
            "activity": "idle",
            "isSessionActive": false,
            // TS synthesizes the runtime kind from the saved depth (a saved
            // child with a parent path but no depth is depth 1).
            "runtimeKind": if saved.get("rlmDepth").and_then(Value::as_u64)
                .unwrap_or(u64::from(saved.get("parentSessionPath").is_some()))
                > 0 { "subagent" } else { "top-level" },
            "cwd": saved.get("cwd").cloned().unwrap_or(Value::Null),
            "sessionFile": saved.get("path").cloned().unwrap_or(Value::Null),
            "parentSessionPath": saved.get("parentSessionPath").cloned().unwrap_or(Value::Null),
            "rlmDepth": saved.get("rlmDepth").cloned().unwrap_or(Value::Null),
            "sessionName": saved.get("name").cloned().unwrap_or(Value::Null),
            "isStreaming": false,
            "isCompacting": false,
            "attachedClients": 0,
            "messageCount": saved.get("messageCount").cloned().unwrap_or(Value::Null),
            "created": created,
            "modified": modified,
            "lastActivityAt": modified,
            "firstMessage": saved.get("firstMessage").cloned().unwrap_or(Value::Null),
            "model": json_model(saved.get("model").unwrap_or(&Value::Null)),
            "thinkingLevel": saved.get("thinkingLevel").cloned().unwrap_or(Value::Null),
            "gitBranch": saved.get("gitBranch").cloned().unwrap_or(Value::Null),
            "prNumber": saved.get("prNumber").cloned().unwrap_or(Value::Null),
            "prRepository": saved.get("prRepository").cloned().unwrap_or(Value::Null),
        });
        // A saved row without a persisted level (or branch, or pull request) stays key-absent,
        // like the daemon's saved-session summary rows.
        if let Some(object) = summary.as_object_mut() {
            for key in ["thinkingLevel", "gitBranch", "prNumber", "prRepository"] {
                if object.get(key).is_some_and(Value::is_null) {
                    object.remove(key);
                }
            }
            // An external row's file is another product's transcript: it is never a
            // session file to resume, so the open imports it by its source and id.
            if is_external_row(&saved) {
                object.insert("sessionFile".to_string(), Value::Null);
                for (key, field) in [
                    ("externalSource", "source"),
                    ("externalId", "externalId"),
                    ("sourceLabel", "sourceLabel"),
                    ("externalPath", "path"),
                ] {
                    object.insert(
                        key.to_string(),
                        saved.get(field).cloned().unwrap_or(Value::Null),
                    );
                }
            }
        }
        summary
    }
}

fn json_model(model: &Value) -> Value {
    let model_id = model.get("modelId").cloned().unwrap_or(Value::Null);
    let provider = model.get("provider").cloned().unwrap_or(Value::Null);
    serde_json::json!({ "id": model_id, "provider": provider })
}

/// A session with no messages and no name. A name makes an empty session intentional: it lists
/// and ranks like any other session, while an unnamed one hides once inactive and sinks in its
/// section.
pub(crate) fn is_unnamed_empty(summary: &Value) -> bool {
    summary
        .get("messageCount")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        == 0
        && get_str(summary, "sessionName").is_none()
}

/// Hide abandoned empty catalog rows (TS `filterEmptyAgentsViewSessions`): an inactive row with
/// no messages, name, usage, or transcript stays out unless it is the view's anchor.
pub fn filter_empty_sessions(records: &[UnifiedRecord], preserved: &[&str]) -> Vec<UnifiedRecord> {
    // Ancestors of every kept row stay visible: nesting must never orphan a child whose parent
    // record looks empty.
    let by_alias: HashMap<&str, usize> = records
        .iter()
        .enumerate()
        .flat_map(|(index, record)| {
            record
                .aliases
                .iter()
                .map(move |alias| (alias.as_str(), index))
        })
        .collect();
    let mut retained = vec![false; records.len()];
    let keep = |index: usize, retained: &mut Vec<bool>| {
        let mut current = Some(index);
        while let Some(position) = current {
            if retained[position] {
                break;
            }
            retained[position] = true;
            current = parent_keys(&records[position])
                .iter()
                .find_map(|key| by_alias.get(key.as_str()))
                .copied();
        }
    };
    for (index, record) in records.iter().enumerate() {
        let summary = summary_for_record(record);
        let keep_row = record.section != Section::Inactive
            || get_str(&summary, "activeSessionId").is_some()
            || summary.get("isSessionActive") == Some(&Value::Bool(true))
            || summary
                .get("attachedClients")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
            || !is_unnamed_empty(&summary)
            || get_str(&summary, "firstMessage")
                .is_some_and(|text| !text.trim().is_empty() && text.trim() != "(no messages)")
            || summary
                .get("usage")
                .and_then(|usage| usage.get("cost"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                > 0.0
            || crate::subagents::is_subagent_summary(&summary)
            || get_str(&summary, "sessionId").is_some_and(|id| preserved.contains(&id));
        if keep_row {
            keep(index, &mut retained);
        }
    }
    records
        .iter()
        .enumerate()
        .filter(|(index, _)| retained[*index])
        .map(|(_, record)| record.clone())
        .collect()
}

pub use crate::agents_view_search::{ParsedSearchQuery, SessionSearchText, parse_search_query};

/// The keys by which a record's parent is referenced.
fn parent_keys(record: &UnifiedRecord) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(daemon) = &record.daemon {
        for field in ["parentActiveSessionId", "parentSessionId"] {
            if let Some(id) = get_str(daemon, field) {
                let prefix = if field == "parentActiveSessionId" {
                    "active"
                } else {
                    "session"
                };
                keys.push(format!("{prefix}:{id}"));
            }
        }
        if let Some(path) = get_str(daemon, "parentSessionPath") {
            keys.push(file_identity(path));
        }
    }
    if let Some(parent) = record
        .saved
        .as_ref()
        .and_then(|saved| get_str(saved, "parentSessionPath"))
    {
        keys.push(file_identity(parent));
    }
    keys
}
/// Keep the matching records plus every ancestor, so the hierarchy leading to a match stays
/// reachable. Hits carry `search_score` (lower is better); retained ancestors keep `None`.
#[must_use]
pub fn filter_unified_sessions(
    records: &[UnifiedRecord],
    query: &ParsedSearchQuery,
) -> Vec<UnifiedRecord> {
    let by_alias: HashMap<&str, usize> = records
        .iter()
        .enumerate()
        .flat_map(|(index, record)| {
            record
                .aliases
                .iter()
                .map(move |alias| (alias.as_str(), index))
        })
        .collect();
    let mut retained = vec![false; records.len()];
    let mut scores = vec![None; records.len()];
    for index in 0..records.len() {
        // Every directly matching record carries its score, even one
        // already retained as an ancestor of an earlier hit.
        let Some(score) = score_search(&record_search_text(&records[index]), query) else {
            continue;
        };
        scores[index] = Some(score);
        if retained[index] {
            continue;
        }
        let mut current = Some(index);
        while let Some(i) = current {
            if retained[i] {
                break;
            }
            retained[i] = true;
            current = parent_keys(&records[i])
                .iter()
                .find_map(|key| by_alias.get(key.as_str()))
                .copied();
        }
    }
    records
        .iter()
        .enumerate()
        .filter(|(index, _)| retained[*index])
        .map(|(index, record)| {
            let mut record = record.clone();
            record.search_score = scores[index];
            record
        })
        .collect()
}

/// Epoch milliseconds from an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS.sssZ`).
pub(crate) fn iso_to_unix_ms(iso: &str) -> Option<i64> {
    let bytes = iso.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = iso.get(0..4)?.parse().ok()?;
    let month: i64 = iso.get(5..7)?.parse().ok()?;
    let day: i64 = iso.get(8..10)?.parse().ok()?;
    let hour: i64 = iso.get(11..13)?.parse().ok()?;
    let minute: i64 = iso.get(14..16)?.parse().ok()?;
    let second: i64 = iso.get(17..19)?.parse().ok()?;
    let mut millis: i64 = 0;
    if bytes.len() > 20 && bytes[19] == b'.' {
        let digits: String = iso[20..].chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            let fraction: f64 = format!("0.{digits}").parse().ok()?;
            millis = (fraction * 1000.0) as i64;
        }
    }
    // Days from civil (Howard Hinnant's algorithm, as in pa-daemon's util).
    let years = if month <= 2 { year - 1 } else { year };
    let era = years.div_euclid(400);
    let year_of_era = years.rem_euclid(400);
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(((days * 86_400 + hour * 3_600 + minute * 60 + second) * 1000) + millis)
}

pub(crate) fn timestamp_ms(value: Option<&str>) -> i64 {
    value.and_then(iso_to_unix_ms).unwrap_or(0)
}

/// Relative age (`s`/`m`/`h`/`d`, TS `formatAgentsViewRelativeTime`).
pub fn relative_age(value: Option<&str>, now_ms: u64) -> String {
    let Some(ms) = value.and_then(iso_to_unix_ms) else {
        return String::new();
    };
    let seconds = ((now_ms as i64 - ms) / 1000).max(0) as u64;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h");
    }
    format!("{}d", hours / 24)
}

/// The column layout of the list.
pub struct RowLayout {
    pub legend: String,
    pub name_width: usize,
    pub model_width: usize,
    /// The host column's width; `0` means no host column renders (a
    /// purely local table keeps its layout byte-for-byte, TS #2516's
    /// conditional host column).
    pub host_width: usize,
    pub details: HashMap<String, String>,
    /// The Cwd column's width; `0` when the column is hidden (upstream #2526).
    pub cwd_width: usize,
    /// Each row's Cwd cell, by row identity.
    pub cwd_cells: HashMap<String, String>,
    /// The Branch column's width; `0` when no row has a branch or the pane is too narrow.
    pub branch_width: usize,
    /// Each row's Branch cell, by row identity.
    pub branch_cells: HashMap<String, String>,
    /// The PR column's width (Claude Code's `#<n>` pull-request tag); `0` when no row links a
    /// pull request or the pane is too narrow.
    pub pr_width: usize,
    /// Each row's PR cell, by row identity.
    pub pr_cells: HashMap<String, String>,
}

fn table_cell(value: &str, width: usize) -> String {
    let truncated = truncate_text(value, width);
    format!(
        "{truncated}{}",
        " ".repeat(width.saturating_sub(str_width(&truncated)))
    )
}

/// Hard-truncate to a display width (no ellipsis, TS `truncateToWidth(_, "")`).
pub(crate) fn truncate_text(value: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in value.chars() {
        let ch_width = crate::width::char_width(ch);
        if used + ch_width > width {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn pad_start(value: &str, width: usize) -> String {
    format!(
        "{}{value}",
        " ".repeat(width.saturating_sub(str_width(value)))
    )
}

/// The optional columns (upstream #2526), in the order a narrow terminal drops them: the token
/// pair first, then PR, Branch, Context, then Cwd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionalColumn {
    Tokens,
    Pr,
    Branch,
    Context,
    Cwd,
}

const OPTIONAL_COLUMN_DROP_ORDER: [OptionalColumn; 5] = [
    OptionalColumn::Tokens,
    OptionalColumn::Pr,
    OptionalColumn::Branch,
    OptionalColumn::Context,
    OptionalColumn::Cwd,
];

/// The Branch cell's cap: a long branch name keeps its start.
const BRANCH_MAX_CELLS: usize = 20;

/// The Cwd cell's cap: the home-abbreviated path, middle-truncated.
const CWD_MAX_CELLS: usize = 20;

/// One row's optional and detail cells.
struct RowCells {
    cwd: String,
    branch: String,
    pr: String,
    input: String,
    output: String,
    context: String,
    cost: String,
}

/// Compute the compact column layout for the rows at `width`. Columns: Session, Model, the
/// remote Host (only with a mesh row), Cwd, Input, Output, Context, Cost, Age. Input and Output
/// roll every descendant's tokens up like Cost; Context is the context-window fill (`-` when
/// unknown). Divergence from TS #2526: this view has no Activity column (removed by operator
/// directive, #2813), so the optional columns drop — tokens, then Context, then Cwd — while
/// Session and Model cannot keep their full widths, instead of when Activity falls below 20.
#[must_use]
pub fn build_layout(rows: &[crate::agents_view_forest::AgentsViewRow], width: usize) -> RowLayout {
    use crate::agents_view_forest::RowKind;
    // The program's code rows contribute no columns and read no detail cell (TS
    // `buildCompactAgentsViewLayout` excludes them).
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| row.kind != RowKind::Code)
        .collect();
    let home = pa_types::platform::home_dir().map(|home| home.to_string_lossy().to_string());
    let cells: Vec<RowCells> = rows
        .iter()
        .map(|row| {
            // The subagents line reuses its parent's summary: it bills the descendant tokens
            // and cost, but owns no cwd or context window.
            let session_row = row.kind != RowKind::SubagentSummary;
            let cwd = row
                .summary
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|cwd| session_row && !cwd.is_empty())
                .map(|cwd| {
                    crate::chrome::truncate_path_middle(
                        &crate::chrome::format_splash_cwd(cwd, home.as_deref()),
                        CWD_MAX_CELLS,
                    )
                })
                .unwrap_or_default();
            let context = if session_row {
                row.summary
                    .get("contextPercent")
                    .and_then(Value::as_f64)
                    .filter(|percent| percent.is_finite())
                    .map_or_else(|| "-".to_string(), |percent| format!("{percent:.0}%"))
            } else {
                String::new()
            };
            let branch = row
                .summary
                .get("gitBranch")
                .and_then(Value::as_str)
                .filter(|_| session_row)
                .map(|branch| truncate_with_ellipsis(branch, BRANCH_MAX_CELLS))
                .unwrap_or_default();
            let pr = row
                .summary
                .get("prNumber")
                .and_then(Value::as_u64)
                .filter(|_| session_row)
                .map(|number| format!("#{number}"))
                .unwrap_or_default();
            RowCells {
                cwd,
                branch,
                pr,
                // A persistent-shell row is not an agent: its token and context
                // columns render blank (dropped from the line) and its cost is
                // "-", like upstream's shell layout.
                input: if row.kind == RowKind::PersistentShell {
                    String::new()
                } else {
                    crate::chrome::format_token_count(row.tokens.input)
                },
                output: if row.kind == RowKind::PersistentShell {
                    String::new()
                } else {
                    crate::chrome::format_token_count(row.tokens.output)
                },
                context: if row.kind == RowKind::PersistentShell {
                    String::new()
                } else {
                    context
                },
                cost: if row.kind == RowKind::PersistentShell {
                    "-".to_string()
                } else {
                    format!("${:.2}", row.cost)
                },
            }
        })
        .collect();
    let column_width = |heading: &str, cell: fn(&RowCells) -> &str| {
        cells
            .iter()
            .map(|cells| str_width(cell(cells)))
            .max()
            .unwrap_or(0)
            .max(str_width(heading))
    };
    let cwd_width = column_width("Cwd", |cells| &cells.cwd);
    // The Branch column renders only when some row has a branch (a table without git sessions
    // keeps its layout).
    let branch_width = if cells.iter().any(|cells| !cells.branch.is_empty()) {
        column_width("Branch", |cells| &cells.branch)
    } else {
        0
    };
    let pr_width = if cells.iter().any(|cells| !cells.pr.is_empty()) {
        column_width("PR", |cells| &cells.pr)
    } else {
        0
    };
    let input_width = column_width("Input", |cells| &cells.input);
    let output_width = column_width("Output", |cells| &cells.output);
    let context_width = column_width("Context", |cells| &cells.context);
    let cost_width = column_width("Cost", |cells| &cells.cost);
    let age_width = rows
        .iter()
        .map(|row| str_width(&row.age))
        .max()
        .unwrap_or(0)
        .max(3);
    let desired_model = rows
        .iter()
        .map(|row| str_width(&row.model))
        .max()
        .unwrap_or(0)
        .max(12);
    // The host column appears only when a remote mesh row is present (TS
    // #2516's conditional host column: a purely local table keeps its
    // long-standing column layout byte-for-byte), and it is sized to its
    // content so the machine label is never truncated away (the TS
    // review round: the 28-cell name column cannot hold a MagicDNS
    // hostname).
    let host_width = rows
        .iter()
        .filter_map(|row| row.host_label.as_deref())
        .map(str_width)
        .max()
        .unwrap_or(0);
    let mut shown: Vec<OptionalColumn> = OPTIONAL_COLUMN_DROP_ORDER.to_vec();
    let available_with = |shown: &[OptionalColumn]| {
        let optional: usize = shown
            .iter()
            .map(|column| match column {
                OptionalColumn::Tokens => input_width + 2 + output_width + 2,
                OptionalColumn::Branch if branch_width > 0 => branch_width + 2,
                OptionalColumn::Pr if pr_width > 0 => pr_width + 2,
                OptionalColumn::Branch | OptionalColumn::Pr => 0,
                OptionalColumn::Context => context_width + 2,
                OptionalColumn::Cwd => cwd_width + 2,
            })
            .sum();
        width.saturating_sub(cost_width + 2 + age_width + optional + 4)
    };
    let full_width = desired_model.min(32) + SESSION_NAME_COLUMN_MAX_CELLS;
    for column in OPTIONAL_COLUMN_DROP_ORDER {
        if available_with(&shown) >= full_width {
            break;
        }
        shown.retain(|kept| *kept != column);
    }
    let available = available_with(&shown);
    let model_width = desired_model.min(
        available
            .saturating_sub(SESSION_NAME_COLUMN_MAX_CELLS)
            .max(available / 2),
    );
    let name_width = (available.saturating_sub(model_width)).min(SESSION_NAME_COLUMN_MAX_CELLS);
    let show_tokens = shown.contains(&OptionalColumn::Tokens);
    let show_context = shown.contains(&OptionalColumn::Context);
    let cwd_width = if shown.contains(&OptionalColumn::Cwd) {
        cwd_width
    } else {
        0
    };
    let branch_width = if shown.contains(&OptionalColumn::Branch) {
        branch_width
    } else {
        0
    };
    let pr_width = if shown.contains(&OptionalColumn::Pr) {
        pr_width
    } else {
        0
    };
    let detail_line = |input: &str, output: &str, context: &str, cost: &str, age: &str| {
        let mut cells = Vec::new();
        if show_tokens {
            cells.push(pad_start(input, input_width));
            cells.push(pad_start(output, output_width));
        }
        if show_context {
            cells.push(pad_start(context, context_width));
        }
        cells.push(pad_start(cost, cost_width));
        cells.push(pad_start(age, age_width));
        cells.join("  ")
    };
    let mut headings = vec![
        table_cell("Session", name_width),
        table_cell("Model", model_width),
    ];
    if host_width > 0 {
        headings.push(table_cell("Host", host_width));
    }
    if cwd_width > 0 {
        headings.push(table_cell("Cwd", cwd_width));
    }
    if branch_width > 0 {
        headings.push(table_cell("Branch", branch_width));
    }
    if pr_width > 0 {
        headings.push(table_cell("PR", pr_width));
    }
    headings.push(detail_line("Input", "Output", "Context", "Cost", "Age"));
    let details = rows
        .iter()
        .zip(&cells)
        .map(|(row, cells)| {
            (
                row.identity.clone(),
                detail_line(
                    &cells.input,
                    &cells.output,
                    &cells.context,
                    &cells.cost,
                    &row.age,
                ),
            )
        })
        .collect();
    let mut cwd_cells = HashMap::new();
    let mut branch_cells = HashMap::new();
    let mut pr_cells = HashMap::new();
    for (row, cells) in rows.iter().zip(cells) {
        cwd_cells.insert(row.identity.clone(), cells.cwd);
        branch_cells.insert(row.identity.clone(), cells.branch);
        pr_cells.insert(row.identity.clone(), cells.pr);
    }
    RowLayout {
        legend: table_cell(&headings.join("  "), width),
        name_width,
        model_width,
        host_width,
        details,
        cwd_width,
        cwd_cells,
        branch_width,
        branch_cells,
        pr_width,
        pr_cells,
    }
}

/// Clip to a display width, marking the cut with an ellipsis.
fn truncate_with_ellipsis(value: &str, width: usize) -> String {
    if str_width(value) <= width {
        return value.to_string();
    }
    format!("{}\u{2026}", truncate_text(value, width.saturating_sub(1)))
}
