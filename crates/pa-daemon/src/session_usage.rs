//! Whole-file own-usage scan: the single source of truth for a session's own
//! token/cost summary — assistant usage keyed by entry id, aggregates
//! replacing raw blocks, child spend subtracted so rollups never double count.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

pub(crate) use pa_core::session::billed_row::{BilledRow, ScanUsage, billed_line};
use pa_core::session_engine::compaction_exec::{add_assistant_usage, subtract_assistant_usage};
use pa_types::JsNumber;
use pa_types::ai::{Usage, UsageCost};
use serde::{Deserialize, Serialize};

/// The token/cost summary the rows publish: `inputTokens` folds cache reads
/// and writes into the input total; `cost` is the provider-billed total.
///
/// `Eq` is manual: `cost` is the f64 under `JsNumber`, and JSON numbers are
/// always finite (a NaN never round-trips `serde_json`), so equality is
/// total.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
}

impl Eq for SessionUsageSummary {}

/// One model's share of a session's own usage, with the cache split the
/// summary folds away (the deleted-child capture's per-model snapshot).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsageSummary {
    pub provider: String,
    pub id: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f64,
}

/// `None` (absent wire field) when the session recorded no billable work at all.
#[must_use]
pub fn session_usage_summary_from(usage: &Usage) -> Option<SessionUsageSummary> {
    let input_tokens = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write);
    if input_tokens == 0 && usage.output == 0 && usage.cost.total.as_f64() == 0.0 {
        return None;
    }
    Some(SessionUsageSummary {
        input_tokens,
        output_tokens: usage.output,
        cost: usage.cost.total.as_f64(),
    })
}

/// The per-assistant usage map: a later write replaces in place and iteration
/// keeps first-insertion order — the summary sums the cost floats in that
/// order (a `HashMap` would reorder the sums; a vec scan is the O(n²) stall).
#[derive(Default, Clone)]
struct AssistantUsageById {
    entries: Vec<(String, Usage)>,
    index: std::collections::HashMap<String, usize>,
}

impl AssistantUsageById {
    fn contains(&self, id: &str) -> bool {
        self.index.contains_key(id)
    }

    /// The retained-entry count: TS `state.acc.assistantUsageById.size`.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    fn set(&mut self, id: &str, usage: Usage) {
        if let Some(at) = self.index.get(id) {
            self.entries[*at].1 = usage;
        } else {
            self.index.insert(id.to_string(), self.entries.len());
            self.entries.push((id.to_string(), usage));
        }
    }
}

/// The persisted sidecar's per-assistant map: the entries vec in its
/// insertion order (the fold's float-sum order — the index rebuilds from
/// it on load, exactly what `set` maintains).
impl Serialize for AssistantUsageById {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.entries
                .iter()
                .map(|(id, usage)| (id.as_str(), PersistedUsage::from(*usage))),
        )
    }
}

impl<'de> Deserialize<'de> for AssistantUsageById {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = Vec::<(String, PersistedUsage)>::deserialize(deserializer)?;
        let mut map = AssistantUsageById::default();
        for (id, usage) in entries {
            map.set(&id, Usage::from(usage));
        }
        Ok(map)
    }
}

/// The fold's two billable totals: `own` subtracts every attributed child
/// block, `total` keeps the child spend (the session-tree spend including settled children).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionUsageTotals {
    pub own: Usage,
    pub total: Usage,
}

/// The persisted form of one usage block (the scan-state sidecar's
/// encoding): token counts unchanged, the five cost floats as
/// `to_bits()` integers. The workspace's `serde_json` runs without
/// `float_roundtrip`, and its decimal parse need not round-trip every
/// shortest-repr float — a one-ulp drift in a persisted block would make
/// a resumed fold's sums differ from a full scan's. The window sidecar
/// encodes its floats the same way (pa-core `window_cache::float_bits`).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedUsage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    total_tokens: u64,
    cost_input: u64,
    cost_output: u64,
    cost_cache_read: u64,
    cost_cache_write: u64,
    cost_total: u64,
}

impl From<Usage> for PersistedUsage {
    fn from(usage: Usage) -> Self {
        Self {
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
            total_tokens: usage.total_tokens,
            cost_input: usage.cost.input.as_f64().to_bits(),
            cost_output: usage.cost.output.as_f64().to_bits(),
            cost_cache_read: usage.cost.cache_read.as_f64().to_bits(),
            cost_cache_write: usage.cost.cache_write.as_f64().to_bits(),
            cost_total: usage.cost.total.as_f64().to_bits(),
        }
    }
}

impl From<PersistedUsage> for Usage {
    fn from(persisted: PersistedUsage) -> Self {
        Usage {
            input: persisted.input,
            output: persisted.output,
            cache_read: persisted.cache_read,
            cache_write: persisted.cache_write,
            total_tokens: persisted.total_tokens,
            cost: UsageCost {
                input: JsNumber(f64::from_bits(persisted.cost_input)),
                output: JsNumber(f64::from_bits(persisted.cost_output)),
                cache_read: JsNumber(f64::from_bits(persisted.cost_cache_read)),
                cache_write: JsNumber(f64::from_bits(persisted.cost_cache_write)),
                total: JsNumber(f64::from_bits(persisted.cost_total)),
            },
        }
    }
}

/// `#[serde(with)]` for every persisted `Usage` field: the bits encoding
/// above, behind the plain `Usage` field type.
mod usage_bits {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{PersistedUsage, Usage};

    pub(super) fn serialize<S: Serializer>(
        value: &Usage,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        PersistedUsage::from(*value).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Usage, D::Error> {
        PersistedUsage::deserialize(deserializer).map(Usage::from)
    }
}

/// The streaming whole-file own-usage accumulator: feed one entry at a
/// time in file order, then read [`summary`](Self::summary). Line order is
/// the fold's authority — an attribution folds only when its target is
/// already in the map (the assistant entry precedes its children's settle
/// in the file). Serialize is the persisted sidecar's form: every cost
/// float rides as `to_bits()` ([`PersistedUsage`]) so a resumed fold sums
/// bit-identical floats to a full scan. Persisted in
/// `<stem>.info-cache.json`: any change to this fold's semantics or fields
/// must bump `info_sidecar::INFO_SIDECAR_VERSION`, or old sessions keep
/// the old build's prefix fold.
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct UsageScan {
    assistant_usage_by_id: AssistantUsageById,
    #[serde(with = "usage_bits")]
    attributed_child_usage: Usage,
    attributed_child_ids: std::collections::HashSet<String>,
    #[serde(with = "usage_bits")]
    billed_row_usage: Usage,
    /// Paid spend of discarded empty-turn attempts (upstream #1896): it
    /// rides an assistant row's `discardedUsage`, outside the per-id map a
    /// child attribution replaces.
    #[serde(with = "usage_bits")]
    discarded_attempt_usage: Usage,
}

impl UsageScan {
    /// The assistant usage records and stable attribution IDs kept resident.
    pub(crate) fn retained_entries(&self) -> usize {
        self.assistant_usage_by_id.len() + self.attributed_child_ids.len()
    }

    /// TS `foldSessionScanLine`: the raw assistant usage keyed by entry id (only an assistant
    /// row with a usage block lands in the map).
    pub(crate) fn fold_message(&mut self, id: &str, role: Option<&str>, usage: Option<Usage>) {
        if role != Some("assistant") {
            return;
        }
        if let Some(usage) = usage {
            self.assistant_usage_by_id.set(id, usage);
        }
    }

    /// An assistant row's discarded empty-turn attempts (`discardedUsage`).
    pub(crate) fn fold_discarded_attempts(&mut self, role: Option<&str>, usages: &[Usage]) {
        if role != Some("assistant") {
            return;
        }
        for usage in usages {
            add_assistant_usage(&mut self.discarded_attempt_usage, usage);
        }
    }

    /// A `child_usage_attributed` entry folds only when its target is already
    /// in the map; a malformed attribution contributes nothing. Stable nonempty
    /// row IDs subtract child spend once; legacy rows without an ID each fold.
    /// Every valid row still replaces the target aggregate in file order.
    pub(crate) fn fold_child_attribution(
        &mut self,
        row_id: &str,
        target_id: Option<&str>,
        child_usage: Option<Usage>,
        aggregate_usage: Option<Usage>,
    ) {
        let (Some(target_id), Some(child_usage), Some(aggregate_usage)) =
            (target_id, child_usage, aggregate_usage)
        else {
            return;
        };
        if self.assistant_usage_by_id.contains(target_id) {
            self.assistant_usage_by_id.set(target_id, aggregate_usage);
            if row_id.is_empty() || self.attributed_child_ids.insert(row_id.to_owned()) {
                add_assistant_usage(&mut self.attributed_child_usage, &child_usage);
            }
        }
    }

    /// A [`BilledRow`]'s usage: a model call made outside the agent loop.
    pub(crate) fn fold_billed_row(&mut self, row: Option<BilledRow>) {
        if let Some(row) = row {
            add_assistant_usage(&mut self.billed_row_usage, &row.usage);
        }
    }

    /// The totals behind [`summary`](Self::summary): `own` subtracts the attributed child spend,
    /// `total` keeps it (the deletion capture reads both from the child's frozen file).
    #[must_use]
    pub fn totals(&self) -> SessionUsageTotals {
        let mut total = Usage::default();
        for (_, usage) in &self.assistant_usage_by_id.entries {
            add_assistant_usage(&mut total, usage);
        }
        add_assistant_usage(&mut total, &self.billed_row_usage);
        add_assistant_usage(&mut total, &self.discarded_attempt_usage);
        let mut own = total;
        subtract_assistant_usage(&mut own, &self.attributed_child_usage);
        SessionUsageTotals { own, total }
    }

    /// The assistant aggregates plus the summarization calls, minus every
    /// attributed child block (clamped at zero to absorb attribution drift).
    #[must_use]
    pub fn summary(&self) -> Option<SessionUsageSummary> {
        session_usage_summary_from(&self.totals().own)
    }
}

/// [`billed_fields`](pa_core::session::billed_row::billed_fields) over an in-memory store entry.
pub(crate) fn billed_store_row(entry: &crate::session_store::SessionEntry) -> Option<BilledRow> {
    pa_core::session::billed_row::billed_fields(&entry.type_, &entry.fields)
}

/// The standalone scanner's minimal entry parse: only the usage fold's fields.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanEntry {
    #[serde(rename = "type", default)]
    type_: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    message: Option<ScanMessage>,
    #[serde(default)]
    target_id: Option<String>,
    #[serde(default)]
    child_usage: Option<ScanUsage>,
    #[serde(default)]
    aggregate_usage: Option<ScanUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanMessage {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    usage: Option<ScanUsage>,
    #[serde(default)]
    discarded_usage: Option<Vec<ScanUsage>>,
}

impl ScanEntry {
    /// Fold this parsed entry into a scan (the same fold the listing scan
    /// drives); `billed` is the entry's [`BilledRow`], if any.
    fn fold_into(&self, scan: &mut UsageScan, billed: Option<BilledRow>) {
        match self.type_.as_str() {
            "message" => {
                let (role, usage) = self.message.as_ref().map_or((None, None), |message| {
                    (message.role.as_deref(), message.usage.map(Usage::from))
                });
                scan.fold_message(&self.id, role, usage);
                if let Some(message) = &self.message {
                    scan.fold_discarded_attempts(
                        role,
                        &discarded_usages(message.discarded_usage.as_deref()),
                    );
                }
            }
            "child_usage_attributed" => scan.fold_child_attribution(
                &self.id,
                self.target_id.as_deref(),
                self.child_usage.map(Usage::from),
                self.aggregate_usage.map(Usage::from),
            ),
            _ => scan.fold_billed_row(billed),
        }
    }
}

/// The scan-side `discardedUsage` blocks, each defaulting its absent fields.
pub(crate) fn discarded_usages(blocks: Option<&[ScanUsage]>) -> Vec<Usage> {
    blocks
        .unwrap_or_default()
        .iter()
        .map(|usage| Usage::from(*usage))
        .collect()
}

/// Whole-file scan over every parsable line; invalid lines contribute nothing.
fn scan_file(path: &Path) -> Option<UsageScan> {
    let file = fs::File::open(path).ok()?;
    let mut scan = UsageScan::default();
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<ScanEntry>(trimmed) else {
            continue;
        };
        let billed = billed_line(&entry.type_, trimmed);
        entry.fold_into(&mut scan, billed);
    }
    Some(scan)
}

/// Whole-file own usage (the saved-row summary) for the one-off readers
/// outside the resumable scan: the saved-delete capture
/// (`saved_session_commands`), which reads the file once while it is
/// still alive. The listing surfaces, the worker's live row, and the
/// spawn ledger's tombstone fallback (`rlm_ledger`) all read the
/// resumable `session_store::read_session_info` instead.
#[must_use]
pub fn read_own_usage_summary(path: &Path) -> Option<SessionUsageSummary> {
    scan_file(path).and_then(|scan| scan.summary())
}

/// Whole-file own + total usage: the deletion capture reads both from the
/// child's frozen file (own row + the parent's attribution spend).
#[must_use]
pub fn read_session_usage(path: &Path) -> Option<SessionUsageTotals> {
    scan_file(path).map(|scan| scan.totals())
}

/// The same fold over a store's in-memory entries (the pathless worker has
/// no file to scan, but its live entries carry the rows a flush would write).
/// An entry that does not parse contributes nothing.
pub(crate) fn own_usage_summary_of(
    entries: &[crate::session_store::SessionEntry],
) -> Option<SessionUsageSummary> {
    let mut scan = UsageScan::default();
    for entry in entries {
        // `type`/`id` live on the envelope (`#[serde(flatten)] fields` keeps only
        // the rest); the usage-bearing fields deserialize borrowed.
        let Ok(mut parsed) = ScanEntry::deserialize(&entry.fields) else {
            continue;
        };
        parsed.type_.clone_from(&entry.type_);
        parsed.id.clone_from(&entry.id);
        parsed.fold_into(&mut scan, billed_store_row(entry));
    }
    scan.summary()
}
