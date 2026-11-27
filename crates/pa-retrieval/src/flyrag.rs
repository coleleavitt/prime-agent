//! flyrag-backed learning reranker.
//!
//! Wraps a [`::flyrag::FlyRag`] behind the [`crate::Reranker`] trait, mapping
//! prime-agent's stable `memory_id: String` ids to flyrag's `DocId(u32)` and
//! buffering open offers so [`Reranker::feedback`] can credit any id that
//! appeared in an earlier rerank. Composes above [`crate::Bm25Index`]: BM25
//! produces the top-K candidates, flyrag re-orders them by the learned
//! `base + λ · learned` score.
//!
//! # Persistence
//!
//! The whole reranker — BM25 index + flyrag state + id maps + outstanding
//! offers — round-trips through serde. prime-agent's daemon writes it to
//! `~/.prime/agent/harness/retrieval_state.json` once per turn and reloads
//! on startup (see [`FlyRagReranker::save`] / [`FlyRagReranker::load`]).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

use ::flyrag::{self as fly, FlyRag, RagParams};
use serde::{Deserialize, Serialize};

use crate::bm25::Bm25Index;
use crate::{Candidate, OfferId, Outcome, Query, Ranked, RerankResult, Reranker, Result};

/// Base-retriever top-K cap: how many candidates BM25 hands to flyrag
/// before the learning layer picks its own top-N. The flyrag paper's
/// `SciFact` gain is at top-K ≈ 10–100 above the base retriever; `32` is
/// a safe middle at prime-agent's corpus scale.
pub const DEFAULT_BASE_TOP_K: usize = 32;

/// The learning reranker.
///
/// # Threading
///
/// Single-writer. flyrag's hot methods take `&mut self`; the daemon should
/// hold the reranker behind a `Mutex`. Reads (`len`, `is_empty`) are also
/// `&self`.
#[derive(Debug, Serialize, Deserialize)]
pub struct FlyRagReranker {
    /// Base retriever.
    bm25: Bm25Index,
    /// Learning layer.
    rag: FlyRag,
    /// `memory_id -> flyrag DocId` (for ties between the two layers).
    forward: HashMap<String, u32>,
    /// `flyrag DocId -> memory_id` (for feedback lookup).
    reverse: HashMap<u32, String>,
    /// `our OfferId -> (flyrag OfferId, memory_ids in that offer)`.
    offers: HashMap<u64, OfferRec>,
    /// Our offer id generator.
    next_offer: u64,
    /// How many BM25 candidates we hand to flyrag per rerank. `None` =
    /// use [`DEFAULT_BASE_TOP_K`].
    base_top_k: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OfferRec {
    fly_offer: u64,
    memory_ids: Vec<String>,
}

impl FlyRagReranker {
    /// Build an empty reranker with the preregistered flyrag params at
    /// `seed`. Base-retriever top-K defaults to [`DEFAULT_BASE_TOP_K`].
    ///
    /// # Errors
    ///
    /// Returns [`crate::RetrievalError::FlyRag`] if flyrag rejects the
    /// params (the prereg ones are known-valid; this errors only in the
    /// test path with a hand-mutated seed).
    pub fn new(seed: u64) -> Result<Self> {
        Self::with_params(RagParams::prereg(seed))
    }

    /// Build with explicit flyrag params.
    ///
    /// # Errors
    ///
    /// Returns [`crate::RetrievalError::FlyRag`] if flyrag rejects the
    /// params.
    pub fn with_params(params: RagParams) -> Result<Self> {
        Ok(Self {
            bm25: Bm25Index::new(),
            rag: FlyRag::new(params)?,
            forward: HashMap::new(),
            reverse: HashMap::new(),
            offers: HashMap::new(),
            next_offer: 0,
            base_top_k: DEFAULT_BASE_TOP_K,
        })
    }

    /// Override the base-retriever top-`K`.
    #[must_use]
    pub fn with_base_top_k(mut self, k: usize) -> Self {
        self.base_top_k = k.max(1);
        self
    }

    /// Fit flyrag's IDF over `corpus` before any memory is added. Must run
    /// before [`Self::add_memory`]; flyrag codes depend on it. Idempotent
    /// if the index is still empty.
    ///
    /// # Errors
    ///
    /// Returns [`crate::RetrievalError::FlyRag`] if flyrag is non-empty or
    /// the corpus is empty.
    pub fn fit_idf<S: AsRef<str>>(&mut self, corpus: &[S]) -> Result<()> {
        Ok(self.rag.fit_idf(corpus)?)
    }

    /// Serialize the reranker to a JSON writer. Used by the daemon's
    /// per-turn persistence tick.
    ///
    /// # Errors
    ///
    /// Returns [`crate::RetrievalError::Json`] on a write error.
    pub fn save<W: Write>(&self, mut writer: W) -> Result<()> {
        serde_json::to_writer(&mut writer, self)?;
        Ok(())
    }

    /// Load from a JSON reader. The result is identical to a reranker
    /// that saw every `add_memory` + `feedback` the saver did, up to byte
    /// equivalence of the queries that follow.
    ///
    /// # Errors
    ///
    /// Returns [`crate::RetrievalError::Json`] on a malformed file.
    pub fn load<R: Read>(reader: R) -> Result<Self> {
        let mut back: Self = serde_json::from_reader(reader)?;
        // Migrate stale state: a file written before `FlyRag::doc_units`
        // existed deserialises with an empty vec via `#[serde(default)]`.
        // The call is a no-op once the vectors are aligned.
        let added = back.rag.ensure_doc_units();
        if added > 0 {
            tracing::info!(
                target: "pa_retrieval",
                migrated_doc_units = added,
                "FlyRagReranker::load: rebuilt doc_units from the stored index (stale state file migration)"
            );
        }
        Ok(back)
    }

    /// Load from a file path, or return `Ok(None)` when it does not
    /// exist (first boot).
    ///
    /// # Errors
    ///
    /// Returns [`crate::RetrievalError::Io`] on any error other than
    /// `NotFound`, or [`crate::RetrievalError::Json`] on a malformed file.
    pub fn load_from_file(path: &Path) -> Result<Option<Self>> {
        let file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(Some(Self::load(file)?))
    }

    /// Atomically persist to a file: write to a sibling tempfile, then
    /// rename over `path`. Matches pa-core's crash-safe write pattern so
    /// a daemon kill mid-save leaves the old file intact.
    ///
    /// # Errors
    ///
    /// Returns [`crate::RetrievalError::Io`] / [`crate::RetrievalError::Json`]
    /// on a write failure.
    pub fn save_to_file(&self, path: &Path) -> Result<()> {
        let parent = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        // Every session worker keeps its own reranker over the same state
        // file and saves it at each agent stop, so two processes save at
        // once. One shared temp name let the second `File::create`
        // truncate the first writer's temp and the first rename take it
        // away, leaving the second rename with ENOENT (2026-11-22 09:10:56,
        // two workers' agent stops 11 ms apart). A temp of its own per
        // save keeps each write whole; the last rename wins.
        let tmp = unique_temp_path(path);
        let written = std::fs::File::create(&tmp)
            .map_err(crate::RetrievalError::from)
            .and_then(|file| self.save(file))
            .and_then(|()| std::fs::rename(&tmp, path).map_err(crate::RetrievalError::from));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    /// Introspect the learned weights of one memory.
    #[must_use]
    pub fn doc_weights(&self, memory_id: &str) -> Option<::flyrag::DocWeights> {
        let doc = self.forward.get(memory_id)?;
        self.rag.doc_weights(fly::DocId(*doc))
    }

    /// A memory's learned term over its own touched units, in `[-1, 1]`
    /// (flyrag's readout: the mean of `use - skip` over the units, an
    /// untouched bank reading the prior, scaled by `prior - floor`). Reads
    /// the banks only: no offer is allocated, so a search can rank by it
    /// without growing the feedback window. `0.0` for an unknown or
    /// never-feedbacked memory.
    #[must_use]
    pub fn learned_prior(&self, memory_id: &str) -> f32 {
        let Some(weights) = self.doc_weights(memory_id) else {
            return 0.0;
        };
        let readout = self.rag.params().readout;
        learned_from(&weights, readout.prior, readout.floor)
    }

    /// Base retriever (BM25) read access.
    #[must_use]
    pub fn base(&self) -> &Bm25Index {
        &self.bm25
    }

    /// Admission-time novelty score for `text` in `[0, 1]`: 1 =
    /// nothing like it stored, 0 = fully familiar. Pair with the
    /// RAVO cert for an auditable "is this memory new signal" field.
    ///
    /// The underlying flyrag novelty-detection bar on `SciFact` was
    /// 0.743 AUC against a predeclared 0.90 — too soft to GATE
    /// admission, fine as a diagnostic field on the cert. See the
    /// kenyon audit's "preregistered bars that MISSED" section.
    ///
    /// # Errors
    ///
    /// Returns [`crate::RetrievalError::FlyRag`] when flyrag's hash
    /// path errors (dimension mismatch — should not happen for text
    /// input going through the shared encoder).
    pub fn novelty_score(&self, text: &str) -> Result<f64> {
        // Hyperbolic decay from BM25 top-1: `novelty = tau / (tau + top)`.
        // Replaces the old `1 - clamp(top / 20)` which saturated at 0.0
        // for any top >= 20 — a very common state on prime-agent's small
        // corpus where common tokens ("key", "gpg", "import") push BM25
        // top past 20 without the specific topic being covered. The
        // hyperbolic form never saturates: fresh text at top=0 reads
        // 1.0, a half-match at top=tau reads 0.5, and heavy coverage at
        // top=100 reads ~0.05 — monotone decreasing, always in (0, 1].
        //
        // tau=5 sits between a weak term match (BM25 ~= 2-3) and a
        // strong topical match (BM25 ~= 10+) on prime-agent's typical
        // 50-200 memory corpus. Tuning knob stays local to the
        // reranker; the signature is unchanged so callers (the
        // retrieval tick's novelty diary) pick up the new scale
        // automatically.
        const TAU: f64 = 5.0;
        let candidates = self.bm25.top_k(&Query::from_text(text), 16);
        if candidates.is_empty() {
            return Ok(1.0);
        }
        let top = candidates[0].base_score.max(0.0);
        Ok(TAU / (TAU + top))
    }

    /// Reclaim the memory held by tombstoned memories, calling through
    /// to [`flyrag::FlyRag::compact`] and remapping this reranker's
    /// own `forward` / `reverse` id maps and `offers` records with the
    /// returned mapping.
    ///
    /// Returns the number of flyrag slots dropped. `0` means no
    /// tombstones existed and the compact was a no-op.
    ///
    /// Safe to call after any number of `remove_memory` calls. Not a
    /// hot path — meant to run periodically (every N refinements) from
    /// pa-daemon's retrieval tick, not on every settle.
    ///
    /// # Errors
    ///
    /// Infallible today; the signature leaves room to surface a future
    /// flyrag error.
    pub fn compact(&mut self) -> Result<usize> {
        let (mapping, dropped) = self.rag.compact();
        if dropped == 0 {
            return Ok(0);
        }
        // Rebuild forward/reverse so every memory_id now points at the
        // new DocId. Memory ids whose doc was tombstoned drop out of
        // both maps.
        let mut new_forward: std::collections::HashMap<String, u32> =
            std::collections::HashMap::with_capacity(mapping.len());
        let mut new_reverse: std::collections::HashMap<u32, String> =
            std::collections::HashMap::with_capacity(mapping.len());
        for (memory_id, &old_doc) in &self.forward {
            if let Some(&new_doc) = mapping.get(&::flyrag::DocId(old_doc)) {
                new_forward.insert(memory_id.clone(), new_doc.0);
                new_reverse.insert(new_doc.0, memory_id.clone());
            }
        }
        self.forward = new_forward;
        self.reverse = new_reverse;
        // Our own `offers` table holds memory_ids (strings), not
        // DocIds — flyrag already remapped its own offer doc sets.
        // Nothing to do here.
        Ok(dropped)
    }

    /// Bound offer memory: 10× flyrag's own offer window (its default is
    /// `10_000`) is plenty.
    fn prune_offers(&mut self) {
        while self.offers.len() > 10 * self.rag.params().max_offers {
            let Some(oldest) = self.offers.keys().min().copied() else {
                break;
            };
            self.offers.remove(&oldest);
        }
    }
}

impl Reranker for FlyRagReranker {
    fn rerank(
        &mut self,
        query: &Query,
        candidates: &[Candidate],
        k: usize,
    ) -> Result<RerankResult> {
        if k == 0 || candidates.is_empty() {
            let offer = OfferId(self.next_offer);
            self.next_offer = self.next_offer.wrapping_add(1);
            self.offers.insert(
                offer.0,
                OfferRec {
                    fly_offer: 0,
                    memory_ids: Vec::new(),
                },
            );
            // The empty path records an offer too: without the bound a
            // caller that keeps asking for nothing grew the table forever.
            self.prune_offers();
            return Ok(RerankResult {
                offer,
                ranked: Vec::new(),
            });
        }

        // Map candidates → flyrag DocIds. Unknown ids are an error (callers
        // should feed only ids they've already added).
        let mapped: Vec<(fly::DocId, f64)> = candidates
            .iter()
            .map(|c| {
                self.forward
                    .get(&c.id)
                    .copied()
                    .map(|d| (fly::DocId(d), c.base_score))
                    .ok_or_else(|| crate::RetrievalError::UnknownMemory(c.id.clone()))
            })
            .collect::<Result<_>>()?;

        let answer = self.rag.rerank(&query.text, &mapped, k)?;

        let ranked: Vec<Ranked> = answer
            .hits
            .iter()
            .filter_map(|hit| {
                self.reverse.get(&hit.doc.0).map(|id| Ranked {
                    id: id.clone(),
                    learned: hit.learned,
                    score: hit.score,
                })
            })
            .collect();

        let offer = OfferId(self.next_offer);
        self.next_offer = self.next_offer.wrapping_add(1);
        self.offers.insert(
            offer.0,
            OfferRec {
                fly_offer: answer.offer.0,
                memory_ids: ranked.iter().map(|r| r.id.clone()).collect(),
            },
        );
        self.prune_offers();

        Ok(RerankResult { offer, ranked })
    }

    fn feedback(&mut self, offer: OfferId, memory_id: &str, outcome: Outcome) -> Result<bool> {
        let Some(rec) = self.offers.get(&offer.0) else {
            return Ok(false);
        };
        if !rec.memory_ids.iter().any(|m| m == memory_id) {
            return Ok(false);
        }
        let Some(&doc) = self.forward.get(memory_id) else {
            return Ok(false);
        };
        let fly_outcome = match outcome {
            Outcome::Helped => fly::Outcome::Helped,
            Outcome::Misled => fly::Outcome::Misled,
        };
        match self
            .rag
            .feedback(fly::OfferId(rec.fly_offer), fly::DocId(doc), fly_outcome)
        {
            Ok(_) => Ok(true),
            Err(
                ::flyrag::FlyRagError::UnknownOffer(_)
                | ::flyrag::FlyRagError::NotOffered { .. }
                | ::flyrag::FlyRagError::AlreadyAnswered { .. },
            ) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn feedback_detached(&mut self, memory_id: &str, outcome: Outcome) -> Result<bool> {
        let Some(&doc) = self.forward.get(memory_id) else {
            return Ok(false);
        };
        let fly_outcome = match outcome {
            Outcome::Helped => fly::Outcome::Helped,
            Outcome::Misled => fly::Outcome::Misled,
        };
        match self.rag.feedback_detached(fly::DocId(doc), fly_outcome) {
            Ok(_) => Ok(true),
            Err(::flyrag::FlyRagError::UnknownDocument(_)) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn add_memory(&mut self, memory_id: &str, text: &str) -> Result<()> {
        if let Some(&doc) = self.forward.get(memory_id) {
            // Re-add: tombstone the old flyrag slot and drop the forward
            // entry; the new text gets a fresh slot below.
            let _ = self.rag.tombstone(fly::DocId(doc))?;
            self.forward.remove(memory_id);
        }
        self.bm25.upsert(memory_id, text);
        let fly_doc = self.rag.add(text)?;
        self.forward.insert(memory_id.to_string(), fly_doc.0);
        self.reverse.insert(fly_doc.0, memory_id.to_string());
        Ok(())
    }

    fn remove_memory(&mut self, memory_id: &str) -> Result<bool> {
        let bm25_hit = self.bm25.tombstone(memory_id);
        let fly_hit = if let Some(&doc) = self.forward.get(memory_id) {
            self.rag.tombstone(fly::DocId(doc))?
        } else {
            false
        };
        Ok(bm25_hit || fly_hit)
    }

    fn len(&self) -> usize {
        self.bm25.len()
    }
}

/// A sibling temp path for one save of `path`, unique across the processes
/// and threads that save it (`<name>.<pid>.<n>.tmp`).
fn unique_temp_path(path: &Path) -> std::path::PathBuf {
    static SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let save = SAVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path
        .file_name()
        .map_or_else(|| "state".into(), |name| name.to_string_lossy());
    path.with_file_name(format!("{name}.{}.{save}.tmp", std::process::id()))
}

/// flyrag's learned term for the union of a document's touched units
/// (`Banks::learned`, with the doc's own units as the query's).
#[expect(
    clippy::cast_precision_loss,
    reason = "a document touches at most a few hundred units"
)]
fn learned_from(weights: &::flyrag::DocWeights, prior: f32, floor: f32) -> f32 {
    let mut units: std::collections::BTreeMap<u32, (f32, f32)> = std::collections::BTreeMap::new();
    for &(unit, weight) in &weights.use_weights {
        units.entry(unit).or_insert((prior, prior)).0 = weight;
    }
    for &(unit, weight) in &weights.skip_weights {
        units.entry(unit).or_insert((prior, prior)).1 = weight;
    }
    if units.is_empty() || prior <= floor {
        return 0.0;
    }
    let sum: f32 = units.values().map(|(use_w, skip_w)| use_w - skip_w).sum();
    (sum / units.len() as f32 / (prior - floor)).clamp(-1.0, 1.0)
}

/// Run the base retriever and the learning reranker as a single call: the
/// pattern the pa-core digest seam will use. Returns the top-K memories,
/// best first, with an offer id for later feedback.
///
/// # Errors
///
/// Returns [`crate::RetrievalError`] when the base retriever or flyrag
/// errors.
pub fn rerank_full(reranker: &mut FlyRagReranker, query: &Query, k: usize) -> Result<RerankResult> {
    let base_k = reranker.base_top_k;
    let candidates = reranker.bm25.top_k(query, base_k);
    reranker.rerank(query, &candidates, k)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded(seed: u64) -> FlyRagReranker {
        let mut r = FlyRagReranker::new(seed).unwrap();
        r.fit_idf(&[
            "install the dependencies with bun install, not npm install",
            "install the dependencies with npm install and npm ci",
            "the test runner needs a daemon restart to see new code",
            "shutdown --force kills active agents and is destructive",
        ])
        .unwrap();
        for (id, text) in [
            (
                "bun",
                "install the dependencies with bun install, not npm install",
            ),
            (
                "npm",
                "install the dependencies with npm install and npm ci",
            ),
            (
                "daemon",
                "the test runner needs a daemon restart to see new code",
            ),
            (
                "shutdown",
                "shutdown --force kills active agents and is destructive",
            ),
        ] {
            r.add_memory(id, text).unwrap();
        }
        r
    }

    #[test]
    fn end_to_end_feedback_moves_the_learned_signal() {
        // A single `Helped` can't always overcome a large base-score gap
        // (λ·learned is bounded by the readout's prediction-error cap);
        // what MUST happen is the learned component rises off zero for
        // that doc and stays zero for the others.
        let mut r = seeded(7);
        let q = Query::from_text("how do I install the dependencies");
        let first = rerank_full(&mut r, &q, 3).unwrap();
        assert!(!first.ranked.is_empty());
        let target = first.ranked.last().unwrap().id.clone();
        let target_learned_before = first
            .ranked
            .iter()
            .find(|h| h.id == target)
            .map_or(0.0, |h| h.learned);
        assert!(
            target_learned_before.abs() < 1e-6,
            "cold flyrag has learned≈0, got {target_learned_before}"
        );
        assert!(r.feedback(first.offer, &target, Outcome::Helped).unwrap());

        let second = rerank_full(&mut r, &q, 3).unwrap();
        let target_learned_after = second
            .ranked
            .iter()
            .find(|h| h.id == target)
            .map(|h| h.learned)
            .expect("target still ranked");
        assert!(
            target_learned_after > 0.0,
            "Helped moved the learned signal positive: {target_learned_after} ({:?})",
            second.ranked
        );
        // Untouched docs stay at learned=0.
        let other_learned = second
            .ranked
            .iter()
            .filter(|h| h.id != target)
            .map(|h| h.learned)
            .collect::<Vec<_>>();
        assert!(
            other_learned.iter().all(|&l| l.abs() < 1e-6),
            "other docs' learned is still zero: {other_learned:?}"
        );
    }

    #[test]
    fn sustained_helped_can_overtake_a_narrow_base_score_gap() {
        // The base retriever gives two very close candidates on an install
        // query (bun and npm). Feedback should be able to flip them with
        // enough Helped events on the second-place doc. Picking the
        // runner-up rather than the last keeps the base gap within
        // λ·max_learned (0.5·1.0 = 0.5).
        let mut r = seeded(9);
        let q = Query::from_text("how do I install the dependencies");
        let first = rerank_full(&mut r, &q, 3).unwrap();
        assert!(
            first.ranked.len() >= 2,
            "need two close candidates: {:?}",
            first.ranked
        );
        let top_before = first.ranked[0].id.clone();
        let runner_up = first.ranked[1].id.clone();
        let base_gap = first.ranked[0].score - first.ranked[1].score;
        assert!(
            base_gap < 0.5,
            "the test depends on a gap < λ·max_learned (got {base_gap})"
        );
        for _ in 0..30 {
            let offer = rerank_full(&mut r, &q, 3).unwrap();
            if offer.ranked.iter().any(|h| h.id == runner_up) {
                r.feedback(offer.offer, &runner_up, Outcome::Helped)
                    .unwrap();
            }
        }
        let after = rerank_full(&mut r, &q, 3).unwrap();
        assert_eq!(
            after.ranked[0].id, runner_up,
            "sustained Helped promoted {runner_up} over {top_before}: {:?}",
            after.ranked
        );
    }

    #[test]
    fn remove_memory_hides_it_from_future_reranks() {
        let mut r = seeded(11);
        let q = Query::from_text("install dependencies");
        let before = rerank_full(&mut r, &q, 4).unwrap();
        let target = before.ranked[0].id.clone();
        assert!(r.remove_memory(&target).unwrap());
        assert!(!r.remove_memory(&target).unwrap());
        let after = rerank_full(&mut r, &q, 4).unwrap();
        assert!(
            after.ranked.iter().all(|h| h.id != target),
            "removed memory is hidden from rerank: {after:?}"
        );
    }

    #[test]
    fn feedback_for_evicted_or_unknown_offer_is_ok_false() {
        let mut r = seeded(13);
        let unknown_offer = OfferId(99_999);
        assert!(!r.feedback(unknown_offer, "bun", Outcome::Helped).unwrap());
        let q = Query::from_text("install");
        let a = rerank_full(&mut r, &q, 2).unwrap();
        assert!(!r.feedback(a.offer, "nonexistent", Outcome::Helped).unwrap());
    }

    #[test]
    fn novelty_score_falls_with_a_close_match_in_the_index() {
        let r = seeded(3);
        // A near-duplicate of a seeded doc reads LESS novel than fresh text.
        let similar = r
            .novelty_score("install the dependencies with bun install")
            .unwrap();
        let unrelated = r
            .novelty_score("the sky is purple and the clouds sing")
            .unwrap();
        assert!(
            unrelated > similar,
            "unrelated text more novel than a near-duplicate: {unrelated} > {similar}"
        );
        assert!((0.0..=1.0).contains(&similar));
        assert!((0.0..=1.0).contains(&unrelated));
    }

    #[test]
    fn novelty_score_is_one_for_an_empty_index() {
        let r = FlyRagReranker::new(1).unwrap();
        // No memories added → nothing to be similar to.
        let n = r.novelty_score("anything at all").unwrap();
        assert!((n - 1.0).abs() < 1e-9, "empty index reads fully novel: {n}");
    }

    /// Guards the 2026-11-07 formula change: the OLD clamp-at-20
    /// formula collapsed every reasonable BM25 top to 0.0 on this
    /// user's corpus (43/43 live rows measured). The hyperbolic form
    /// must stay strictly in (0, 1] for any non-empty index AND must
    /// still be monotone decreasing in the BM25 top score.
    #[test]
    fn novelty_score_stays_strictly_positive_for_any_match() {
        let r = seeded(7);
        // Even for text that matches the seeded corpus heavily
        // ("install" + "dependencies" are shared tokens), novelty must
        // be strictly positive — the old formula returned 0.0 here
        // once BM25 top crossed 20.
        let highly_similar = r
            .novelty_score("install the dependencies with bun install npm install pnpm install")
            .unwrap();
        assert!(
            highly_similar > 0.0,
            "novelty collapsed to 0.0 (saturation bug): {highly_similar}"
        );
        assert!(highly_similar <= 1.0);
        // Monotonicity: a fresher query reads MORE novel than a
        // similar one. This is the behaviour the diary actually cares
        // about — the relative ordering, not the absolute scale.
        let fresh = r
            .novelty_score("quantum chromodynamics in the muon decay channel")
            .unwrap();
        assert!(
            fresh > highly_similar,
            "fresh {fresh} ≤ similar {highly_similar} (monotonicity broken)"
        );
    }

    #[test]
    fn compact_reclaims_tombstones_and_preserves_live_mappings() {
        let mut r = seeded(19);
        // Retire two memories.
        assert!(r.remove_memory("bun").unwrap());
        assert!(r.remove_memory("npm").unwrap());
        assert_eq!(r.len(), 2, "two live");
        let dropped = r.compact().unwrap();
        assert_eq!(dropped, 2);
        assert_eq!(r.len(), 2, "still two live");
        // Ids for retired memories are gone.
        assert!(r.doc_weights("bun").is_none());
        assert!(r.doc_weights("npm").is_none());
        // Live memories still rank + accept feedback on their new ids.
        let q = rerank_full(&mut r, &Query::from_text("daemon restart"), 2).unwrap();
        assert!(!q.ranked.is_empty());
        let kept = q.ranked[0].id.clone();
        assert!(r.doc_weights(&kept).is_some());
    }

    #[test]
    fn feedback_detached_trains_without_a_live_offer() {
        // The cert-stream path: a supersede or RAVO coverage match emits
        // (memory_id, outcome) with no offer id. feedback_detached routes
        // through flyrag::FlyRag::feedback_detached, which learns on the
        // doc's own units.
        let mut r = seeded(21);
        // Known id trains the readout.
        let before = r
            .doc_weights("bun")
            .map_or(0, |w| w.use_weights.len() + w.skip_weights.len());
        assert_eq!(before, 0, "cold doc has no moved weights");
        assert!(
            r.feedback_detached("bun", Outcome::Misled).unwrap(),
            "detached feedback accepted"
        );
        let after = r.doc_weights("bun").unwrap();
        assert!(
            !after.use_weights.is_empty(),
            "Misled depresses the `use` bank"
        );
        // Unknown id returns Ok(false), not an error.
        assert!(
            !r.feedback_detached("not_a_memory_id", Outcome::Helped)
                .unwrap()
        );
    }

    #[test]
    fn save_load_roundtrips_through_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retrieval.json");
        let mut r = seeded(5);
        let q = Query::from_text("install");
        let answer = rerank_full(&mut r, &q, 3).unwrap();
        r.feedback(answer.offer, &answer.ranked[0].id, Outcome::Helped)
            .unwrap();
        r.save_to_file(&path).unwrap();

        let mut back = FlyRagReranker::load_from_file(&path).unwrap().unwrap();
        let fresh_q = Query::from_text("install");
        let a = rerank_full(&mut r, &fresh_q, 3).unwrap();
        let b = rerank_full(&mut back, &fresh_q, 3).unwrap();
        let ids = |r: &RerankResult| r.ranked.iter().map(|h| h.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(&a),
            ids(&b),
            "the reloaded reranker produces the same order"
        );
        // doc_weights reports the same thing after reload.
        assert_eq!(
            r.doc_weights(&a.ranked[0].id),
            back.doc_weights(&a.ranked[0].id)
        );
    }

    /// Two workers save the shared state file at once (each session worker
    /// holds its own reranker). A save must not write through, or rename
    /// away, a temp file another writer is still filling: with one shared
    /// temp name the other writer's rename failed with ENOENT.
    #[test]
    fn a_save_leaves_another_writers_temp_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retrieval_state.json");
        // Another process's save in flight, at the name every save used.
        let other = path.with_extension("json.tmp");
        std::fs::write(&other, "another writer, mid-save").unwrap();

        seeded(5).save_to_file(&path).unwrap();

        assert_eq!(
            std::fs::read_to_string(&other).unwrap(),
            "another writer, mid-save"
        );
        assert!(FlyRagReranker::load_from_file(&path).unwrap().is_some());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| {
                name.to_string_lossy().ends_with(".tmp") && *name != *"retrieval_state.json.tmp"
            })
            .collect();
        assert_eq!(
            leftovers,
            Vec::<std::ffi::OsString>::new(),
            "a finished save leaves no temp file"
        );
    }

    /// Concurrent saves of one path all succeed and leave a whole file.
    #[test]
    fn concurrent_saves_of_one_path_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retrieval_state.json");
        let reranker = std::sync::Arc::new(seeded(5));
        let savers: Vec<_> = (0..4)
            .map(|_| {
                let (reranker, path) = (std::sync::Arc::clone(&reranker), path.clone());
                std::thread::spawn(move || {
                    (0..25)
                        .map(|_| {
                            reranker
                                .save_to_file(&path)
                                .map_err(|error| error.to_string())
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for saver in savers {
            for outcome in saver.join().unwrap() {
                assert_eq!(outcome, Ok(()));
            }
        }
        assert!(FlyRagReranker::load_from_file(&path).unwrap().is_some());
    }

    #[test]
    fn load_from_file_for_a_missing_path_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("never.json");
        assert!(FlyRagReranker::load_from_file(&path).unwrap().is_none());
    }
}

#[cfg(test)]
mod learned_prior_tests {
    use super::learned_from;

    #[test]
    fn helped_reads_positive_and_misled_negative() {
        let (prior, floor) = (0.5, 0.05);
        let helped = ::flyrag::DocWeights {
            use_weights: Vec::new(),
            skip_weights: vec![(3, floor)],
        };
        assert!((learned_from(&helped, prior, floor) - 1.0).abs() < 1e-6);
        let misled = ::flyrag::DocWeights {
            use_weights: vec![(3, floor), (4, prior)],
            skip_weights: Vec::new(),
        };
        assert!((learned_from(&misled, prior, floor) + 0.5).abs() < 1e-6);
        let untouched = ::flyrag::DocWeights {
            use_weights: Vec::new(),
            skip_weights: Vec::new(),
        };
        assert!(learned_from(&untouched, prior, floor).abs() < f32::EPSILON);
    }
}
