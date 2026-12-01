//! The resolution index (TS `distill/resolution-index.ts`): joins a failure
//! fingerprint observed in a Python cell to the cell that subsequently
//! stopped it happening, so that when the same fingerprint recurs the
//! `ipython` result carries the fix instead of leaving the model to
//! rediscover it.
//!
//! It reuses the failure ledger's fingerprinting unchanged, so an id here is
//! the same id there. Live records are mirrored to a per-repo store (see
//! [`FileResolutionStore`]) consulted when this session has not seen the
//! failure; every store failure degrades to the session-only index.

use std::collections::HashSet;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::fingerprint::{
    FailureFingerprint,
    FailureKind,
    failure_opponent_id,
    fingerprint_failure,
    parse_python_traceback,
    tool_error_text,
};
use crate::js::{js_len, js_prefix, js_trim};

/// Fingerprint source, matching the tool name the failure ledger records.
pub const DEFAULT_RESOLUTION_SOURCE: &str = "ipython";
/// How many cells later a clean cell may still count as the fix.
pub const DEFAULT_RESOLUTION_WINDOW: u64 = 6;
/// Cap on retained resolutions; the least recently recorded is evicted first.
pub const DEFAULT_MAX_RESOLUTIONS: usize = 64;
/// Cell source is clipped to this many UTF-16 units before it is retained.
pub const DEFAULT_MAX_CELL_CHARS: usize = 1200;

/// One executed cell: its source, the text the model sees back (before any
/// annotation), and whether it errored or was aborted.
#[derive(Debug, Clone, Copy)]
pub struct ResolutionCell<'a> {
    pub code: &'a str,
    pub output: &'a str,
    pub is_error: bool,
}

/// A recorded fix. Field order is the TS object's; keys this crate does
/// not model ride along in `extra` when another writer's record is rewritten.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolutionRecord {
    pub fingerprint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception_class: Option<String>,
    /// The names the raw exception message quoted (`re` of `name 're' is
    /// not defined`), which the fingerprint folds away; a hint needs them
    /// to match, so one `NameError`'s fix is not offered for another's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Source of the cell that ran clean after the failure.
    pub fix: String,
    /// Source of the cell that produced the failure.
    pub failed: String,
    pub failed_at_cell: Number,
    pub fixed_at_cell: Number,
    /// Epoch ms the resolution was recorded; orders eviction in the store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<Number>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ResolutionRecord {
    /// Read a stored record the way TS `isResolutionRecord` accepts one.
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        let raw = value.as_object()?;
        let number = |key: &str| match raw.get(key) {
            Some(Value::Number(number)) => Some(number.clone()),
            _ => None,
        };
        let string = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
        let known = [
            "fingerprintId",
            "exceptionClass",
            "detail",
            "fix",
            "failed",
            "failedAtCell",
            "fixedAtCell",
            "recordedAt",
        ];
        Some(Self {
            fingerprint_id: string("fingerprintId")?,
            exception_class: string("exceptionClass"),
            detail: string("detail"),
            fix: string("fix")?,
            failed: string("failed")?,
            failed_at_cell: number("failedAtCell")?,
            fixed_at_cell: number("fixedAtCell")?,
            recorded_at: number("recordedAt"),
            extra: raw
                .iter()
                .filter(|(key, _)| !known.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        })
    }

    fn recorded_at_ms(&self) -> f64 {
        self.recorded_at
            .as_ref()
            .and_then(Number::as_f64)
            .unwrap_or(0.0)
    }
}

/// Whether a hint came from this session's own history or from the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionOrigin {
    Session,
    Store,
}

impl ResolutionOrigin {
    /// `session` or `store`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Store => "store",
        }
    }
}

/// The block appended to a tool result whose failure was fixed before.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolutionHint {
    pub fingerprint_id: String,
    pub record: ResolutionRecord,
    pub origin: ResolutionOrigin,
    pub text: String,
}

/// The durable half of the index: the resolutions one repo accumulated.
pub trait ResolutionStore: Send + Sync {
    /// Records held for this repo, oldest first; empty when unreadable.
    fn load(&self) -> Vec<ResolutionRecord>;
    /// Merge one record, replacing any earlier record of its fingerprint.
    fn save(&self, record: &ResolutionRecord);
    /// Drop a record whose fix has stopped working.
    fn forget(&self, fingerprint_id: &str);
}

/// Tunables of a [`ResolutionIndex`].
pub struct ResolutionIndexOptions {
    pub source: String,
    pub window: u64,
    pub max_records: usize,
    pub max_cell_chars: usize,
    pub store: Option<Box<dyn ResolutionStore>>,
}

impl Default for ResolutionIndexOptions {
    fn default() -> Self {
        Self {
            source: DEFAULT_RESOLUTION_SOURCE.to_string(),
            window: DEFAULT_RESOLUTION_WINDOW,
            max_records: DEFAULT_MAX_RESOLUTIONS,
            max_cell_chars: DEFAULT_MAX_CELL_CHARS,
            store: None,
        }
    }
}

struct PendingFailure {
    fingerprint: FailureFingerprint,
    detail: Option<String>,
    code: String,
    tokens: HashSet<String>,
    cell: u64,
}

/// One session's resolution index.
pub struct ResolutionIndex {
    pending: IndexMap<String, PendingFailure>,
    resolutions: IndexMap<String, ResolutionRecord>,
    source: String,
    window: u64,
    max_records: usize,
    max_cell_chars: usize,
    store: Option<Box<dyn ResolutionStore>>,
    cells: u64,
}

static IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("[A-Za-z_][A-Za-z0-9_]*")
        .unwrap_or_else(|error| panic!("identifier pattern: {error}"))
});

static QUOTED_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"'([^'\s]{1,80})'|"([^"\s]{1,80})""#)
        .unwrap_or_else(|error| panic!("quoted-name pattern: {error}"))
});

/// The names an exception message quotes (`re` of `name 're' is not
/// defined`), at most three, comma-joined; `None` when it quotes none.
fn quoted_detail(message: &str) -> Option<String> {
    let names: Vec<&str> = QUOTED_NAME
        .captures_iter(message)
        .filter_map(|captures| captures.get(1).or_else(|| captures.get(2)))
        .map(|name| name.as_str())
        .take(3)
        .collect();
    (!names.is_empty()).then(|| names.join(","))
}

/// Python keywords plus the builtins common enough that sharing one says
/// nothing about two cells being about the same thing.
const COMMON_TOKENS: &str = "abs all and any as assert async await bool break bytes callable class cls continue def del dict dir elif else
 enumerate except false filter finally float for format from getattr global hasattr id if import in input int is
 isinstance iter lambda len list map max min next none nonlocal not object open or pass print raise range repr
 return round self set setattr sorted str sum super true try tuple type vars while with yield zip";

static COMMON: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| COMMON_TOKENS.split_whitespace().collect());

fn significant_tokens(code: &str) -> HashSet<String> {
    IDENTIFIER
        .find_iter(code)
        .map(|found| found.as_str())
        .filter(|token| token.len() >= 2 && !COMMON.contains(token.to_lowercase().as_str()))
        .map(str::to_string)
        .collect()
}

/// `text.trim()` clipped to `max` UTF-16 units with a truncation marker.
#[must_use]
pub(crate) fn clip_cell(text: &str, max: usize) -> String {
    let trimmed = js_trim(text);
    if js_len(trimmed) > max {
        format!("{}\n# ... truncated", js_prefix(trimmed, max))
    } else {
        trimmed.to_string()
    }
}

impl Default for ResolutionIndex {
    fn default() -> Self {
        Self::new(ResolutionIndexOptions::default())
    }
}

impl ResolutionIndex {
    /// A fresh index.
    #[must_use]
    pub fn new(options: ResolutionIndexOptions) -> Self {
        Self {
            pending: IndexMap::new(),
            resolutions: IndexMap::new(),
            source: options.source,
            window: options.window.max(1),
            max_records: options.max_records.max(1),
            max_cell_chars: options.max_cell_chars.max(1),
            store: options.store,
            cells: 0,
        }
    }

    /// The resolution recorded for a fingerprint, by this session or an earlier one.
    #[must_use]
    pub fn lookup(&self, fingerprint_id: &str) -> Option<ResolutionRecord> {
        self.resolutions
            .get(fingerprint_id)
            .cloned()
            .or_else(|| self.stored(fingerprint_id))
    }

    /// Every resolution this session recorded, least recently recorded first.
    #[must_use]
    pub fn records(&self) -> Vec<ResolutionRecord> {
        self.resolutions.values().cloned().collect()
    }

    /// Every resolution the store holds for this repo, oldest first.
    #[must_use]
    pub fn durable_records(&self) -> Vec<ResolutionRecord> {
        self.store
            .as_ref()
            .map(|store| store.load())
            .unwrap_or_default()
    }

    /// Fingerprints seen failing that no later cell has resolved yet.
    #[must_use]
    pub fn unresolved(&self) -> Vec<String> {
        self.pending.keys().cloned().collect()
    }

    /// Record one executed cell and return the hint to append to its result
    /// when it reproduced a fingerprint resolved before.
    pub fn observe(&mut self, cell: ResolutionCell<'_>) -> Option<ResolutionHint> {
        let index = self.cells;
        self.cells += 1;
        let failure = self.fingerprint_of(cell);
        let hint = failure.as_ref().and_then(|(fingerprint, detail)| {
            self.hint_for(fingerprint, detail.as_deref(), cell.code)
        });
        self.settle_pending(cell, index, failure.as_ref().map(|(fp, _)| fp.id.as_str()));
        if let Some((fingerprint, detail)) = failure {
            let id = fingerprint.id.clone();
            self.pending.insert(
                id,
                PendingFailure {
                    detail,
                    code: clip_cell(cell.code, self.max_cell_chars),
                    tokens: significant_tokens(cell.code),
                    cell: index,
                    fingerprint,
                },
            );
        }
        hint
    }

    fn hint_for(
        &mut self,
        fingerprint: &FailureFingerprint,
        detail: Option<&str>,
        code: &str,
    ) -> Option<ResolutionHint> {
        let session = self.resolutions.get(&fingerprint.id).cloned();
        let origin = if session.is_some() {
            ResolutionOrigin::Session
        } else {
            ResolutionOrigin::Store
        };
        let record = session.or_else(|| self.stored(&fingerprint.id))?;
        if record.detail.as_deref() != detail {
            return None;
        }
        // The recorded fix is the cell that just failed, so it never was one;
        // a stale durable fix goes too, or every later session repeats it.
        if record.fix == clip_cell(code, self.max_cell_chars) {
            self.resolutions.shift_remove(&fingerprint.id);
            if let Some(store) = &self.store {
                store.forget(&fingerprint.id);
            }
            return None;
        }
        Some(ResolutionHint {
            fingerprint_id: fingerprint.id.clone(),
            text: format_resolution_hint(&record, origin),
            record,
            origin,
        })
    }

    fn stored(&self, fingerprint_id: &str) -> Option<ResolutionRecord> {
        self.store
            .as_ref()?
            .load()
            .into_iter()
            .find(|record| record.fingerprint_id == fingerprint_id)
    }

    /// A pending failure is resolved by the next clean cell inside the
    /// window that does not reproduce it and shares an identifier with the
    /// cell that failed.
    fn settle_pending(&mut self, cell: ResolutionCell<'_>, index: u64, reproduced: Option<&str>) {
        let tokens = (!cell.is_error).then(|| significant_tokens(cell.code));
        let ids: Vec<String> = self.pending.keys().cloned().collect();
        for id in ids {
            if Some(id.as_str()) == reproduced {
                continue;
            }
            let Some(failure) = self.pending.get(&id) else {
                continue;
            };
            if index - failure.cell > self.window {
                self.pending.shift_remove(&id);
                continue;
            }
            let Some(tokens) = &tokens else {
                continue;
            };
            if failure.tokens.is_disjoint(tokens) {
                continue;
            }
            let Some(failure) = self.pending.shift_remove(&id) else {
                continue;
            };
            let fix = clip_cell(cell.code, self.max_cell_chars);
            // Re-running the same cell clean resolves the failure but teaches nothing.
            if fix == failure.code {
                continue;
            }
            self.record(ResolutionRecord {
                fingerprint_id: id,
                exception_class: failure.fingerprint.exception_class,
                detail: failure.detail,
                fix,
                failed: failure.code,
                failed_at_cell: Number::from(failure.cell),
                fixed_at_cell: Number::from(index),
                recorded_at: None,
                extra: Map::new(),
            });
        }
    }

    fn record(&mut self, mut record: ResolutionRecord) {
        if record.recorded_at.is_none() {
            record.recorded_at = Some(Number::from(crate::js::now_millis()));
        }
        self.resolutions.shift_remove(&record.fingerprint_id);
        self.resolutions
            .insert(record.fingerprint_id.clone(), record.clone());
        while self.resolutions.len() > self.max_records {
            self.resolutions.shift_remove_index(0);
        }
        if let Some(store) = &self.store {
            store.save(&record);
        }
    }

    /// Same shape as the failure ledger's tool-result observation, so the
    /// ids match, with the exception message's quoted names beside it.
    fn fingerprint_of(
        &self,
        cell: ResolutionCell<'_>,
    ) -> Option<(FailureFingerprint, Option<String>)> {
        if let Some(traceback) = parse_python_traceback(cell.output) {
            let fingerprint = fingerprint_failure(
                FailureKind::PythonException,
                Some(traceback.skill_name.as_deref().unwrap_or(&self.source)),
                Some(&traceback.exception_class),
                &traceback.message,
            );
            return Some((fingerprint, quoted_detail(&traceback.message)));
        }
        cell.is_error.then(|| {
            let fingerprint = fingerprint_failure(
                FailureKind::ToolError,
                Some(&self.source),
                None,
                tool_error_text(cell.output),
            );
            (fingerprint, None)
        })
    }
}

/// `${n + 1}` for a stored JSON number.
fn plus_one(number: &Number) -> String {
    if let Some(int) = number.as_u64() {
        return (u128::from(int) + 1).to_string();
    }
    if let Some(int) = number.as_i64() {
        return (i128::from(int) + 1).to_string();
    }
    let next = number.as_f64().unwrap_or(0.0) + 1.0;
    if next.fract() == 0.0 && next.abs() < 1e21 {
        format!("{next:.0}")
    } else {
        next.to_string()
    }
}

/// The `<ipython_resolution_hint>` block (TS `formatResolutionHint`).
#[must_use]
pub fn format_resolution_hint(record: &ResolutionRecord, origin: ResolutionOrigin) -> String {
    let opponent = failure_opponent_id(&record.fingerprint_id);
    let label = match record
        .exception_class
        .as_deref()
        .filter(|class| !class.is_empty())
    {
        Some(class) => format!("{opponent}, {class}"),
        None => opponent,
    };
    let place = match origin {
        ResolutionOrigin::Store => "an earlier session",
        ResolutionOrigin::Session => "this session",
    };
    [
        "<ipython_resolution_hint>".to_string(),
        "You hit this before; this fixed it:".to_string(),
        "```python".to_string(),
        record.fix.clone(),
        "```".to_string(),
        format!(
            "({label}; first hit at cell {}, fixed at cell {} of {place})",
            plus_one(&record.failed_at_cell),
            plus_one(&record.fixed_at_cell)
        ),
        "</ipython_resolution_hint>".to_string(),
    ]
    .join("\n")
}

/// The `<error_resolution_hint>` block for a key that failed before: the
/// earlier episode's fix (its edits, or the command or cell that ran clean).
#[must_use]
pub fn format_episode_hint(episode: &crate::episode::Episode, origin: ResolutionOrigin) -> String {
    use crate::episode::{CELL_FIX_PATH, COMMAND_FIX_PATH};
    let place = match origin {
        ResolutionOrigin::Store => "an earlier session",
        ResolutionOrigin::Session => "this session",
    };
    let runs = if episode.failed_runs == 1 {
        "1 failed run".to_string()
    } else {
        format!("{} failed runs", episode.failed_runs)
    };
    let mut lines = vec![
        "<error_resolution_hint>".to_string(),
        format!(
            "You hit `{}` before ({runs}, in {place}); this fixed it:",
            episode.key
        ),
    ];
    for hunk in &episode.fix {
        match hunk.path.as_str() {
            COMMAND_FIX_PATH => {
                lines.push("the command that then ran clean:".to_string());
                lines.push("```sh".to_string());
            }
            CELL_FIX_PATH => {
                lines.push("the cell that then ran clean:".to_string());
                lines.push("```python".to_string());
            }
            path => {
                lines.push(format!("{path}:"));
                lines.push("```diff".to_string());
            }
        }
        lines.push(hunk.diff.trim_end().to_string());
        lines.push("```".to_string());
    }
    lines.push("</error_resolution_hint>".to_string());
    lines.join("\n")
}

/// Keep a store bounded whatever the writer's own limits were: the newest
/// [`DEFAULT_MAX_RESOLUTIONS`] records, cells clipped.
pub(crate) fn bound_records(records: Vec<ResolutionRecord>) -> Vec<ResolutionRecord> {
    let mut records = records;
    records.sort_by(|a, b| {
        a.recorded_at_ms()
            .partial_cmp(&b.recorded_at_ms())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let skip = records.len().saturating_sub(DEFAULT_MAX_RESOLUTIONS);
    records
        .into_iter()
        .skip(skip)
        .map(|record| ResolutionRecord {
            fix: clip_cell(&record.fix, DEFAULT_MAX_CELL_CHARS),
            failed: clip_cell(&record.failed, DEFAULT_MAX_CELL_CHARS),
            ..record
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_error(name: &str) -> String {
        format!(
            "Traceback (most recent call last):\n  File \"<cell-1>\", line 1, in <module>\nNameError: name '{name}' is not defined"
        )
    }

    fn cell<'a>(code: &'a str, output: &'a str, is_error: bool) -> ResolutionCell<'a> {
        ResolutionCell {
            code,
            output,
            is_error,
        }
    }

    #[test]
    fn a_hint_needs_the_same_quoted_name() {
        let mut index = ResolutionIndex::default();
        let missing_re = name_error("re");
        assert!(
            index
                .observe(cell("re.match(p, s)", &missing_re, true))
                .is_none()
        );
        assert!(
            index
                .observe(cell("import re\nre.match(p, s)", "", false))
                .is_none()
        );
        // Same fingerprint (the name is folded), another name: no hint.
        let missing_os = name_error("os");
        assert!(
            index
                .observe(cell("os.listdir(d)", &missing_os, true))
                .is_none()
        );
        let hint = index
            .observe(cell("re.search(p, s)", &missing_re, true))
            .expect("the same name is hinted");
        assert!(hint.text.contains("import re"));
        assert_eq!(hint.record.detail.as_deref(), Some("re"));
    }

    #[test]
    fn the_episode_hint_shows_each_kind_of_fix() {
        let episode = crate::episode::Episode {
            key: "cli:unlace:unknown-flag:--raw-image".to_string(),
            kind: "exec:unlace".to_string(),
            excerpt: "error: unexpected argument '--raw-image' found".to_string(),
            fix: vec![crate::episode::FixHunk {
                path: crate::episode::COMMAND_FIX_PATH.to_string(),
                diff: "unlace disassemble --raw fw.bin".to_string(),
            }],
            failed_runs: 3,
            session: "s1".to_string(),
            project: "/repo".to_string(),
            build: crate::episode::BuildId::default(),
            at: "t".to_string(),
            command: None,
        };
        let text = format_episode_hint(&episode, ResolutionOrigin::Store);
        assert_eq!(
            text,
            "<error_resolution_hint>\nYou hit `cli:unlace:unknown-flag:--raw-image` before (3 failed runs, in an earlier session); this fixed it:\nthe command that then ran clean:\n```sh\nunlace disassemble --raw fw.bin\n```\n</error_resolution_hint>"
        );
    }
}
