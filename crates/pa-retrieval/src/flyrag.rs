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
    /// params (the prereg ones are known-valid).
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
        // Buffered: serde_json reads a bare `File` one byte per `read` syscall, which for the
        // index's embedding vectors was seconds of CPU on every worker start.
        let mut back: Self = serde_json::from_reader(std::io::BufReader::new(reader))?;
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
