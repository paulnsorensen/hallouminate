//! Ground search ranking.
//!
//! Four retrieval signals — BM25 full-text, dense vector, a ripgrep pass
//! and an FM-Index `contains()` pass — fuse as peer ranked lists through a
//! single weighted RRF stage, at chunk granularity.
//!
//! Fusion lives here rather than in the storage adapter because the
//! `lancedb` 0.31 Rust `Reranker` trait takes exactly two lists, so an
//! N-signal fusion cannot be expressed inside LanceDB. The adapter is a
//! retrieval backend returning per-signal lists unfused; ranking is ours.
//!
//! The two literal signals match per-term rather than against the whole
//! raw query — a twelve-word question never appears verbatim in a
//! document — and rank by how many DISTINCT query terms each chunk
//! matched. That count is the only rankable quantity these signals
//! produce without inventing a score, and it is what lets them join RRF
//! as ranked lists instead of as additive score bonuses. An additive
//! bonus is not commensurate with a rank-derived score, which is the
//! defect this design replaces.
//!
//! The two literal signals rank the candidate pool, not the full corpus.
//! BM25, the vector search and the exact match ([`exact`]) fill that pool.

pub mod crossencoder;
mod exact;
pub mod fuse;
mod lexical_fallback;
pub mod phrase;
pub mod ripgrep;
pub mod terms;

use std::any::Any;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use crate::common::{CorpusKey, FileRef, Result};
use crate::corpus::{is_frontmatter_fence, split_frontmatter};
use crate::ground::{Warning, warning_codes};
use crate::indexer::{Format, SearchHit, SignalLists, format_from_extension};
use async_trait::async_trait;
use exact::{ExactMatch, ExactQuery, retrieve_exact, singular};
use fuse::{RankedList, fuse};
use terms::split_terms;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

pub use crossencoder::Noop as NoopCrossencoder;
pub use crossencoder::{
    Crossencoder, DEFAULT_CROSSENCODER_MODEL, SUPPORTED_CROSSENCODER_MODELS,
    canonical_crossencoder_model,
};
pub use phrase::{
    MAX_PHRASE_CHARS, MAX_PHRASE_SCAN_ROWS, PhraseError, collapse_whitespace, search_phrase,
    validate_phrase,
};
pub use ripgrep::RipgrepHit;

/// RRF dampening constant. 60 matches Cormack et al. (SIGIR 2009) and
/// LanceDB's stock default.
pub const RRF_K: f32 = 60.0;
/// BM25 full-text weight. Biased above the others because BM25 over short
/// markdown chunks beats generic embeddings on distinctive-token queries.
pub const FTS_WEIGHT: f32 = 2.0;
/// Dense-vector weight.
pub const VECTOR_WEIGHT: f32 = 1.0;
/// Ripgrep signal weight. Half the vector weight, not equal to it.
///
/// Ripgrep and the `contains()` pass frequently match the same chunk for
/// the same reason, so at equal weight the lexical family double-counts one
/// piece of evidence. Measured over the 73-query evaluation set: at 1.0
/// each they cost 0.0137 Recall@5 against the pre-fusion baseline; at 0.5
/// each Recall@5 returns to baseline and MRR gains 0.0150.
///
/// Halving them also shrinks the most a single literal hit can move a
/// chunk, from 44% of the fused score range to 28% — against 74% for the
/// additive bonus this design replaces, which is the defect being fixed.
pub const RIPGREP_WEIGHT: f32 = 0.5;
/// FM-Index `contains()` signal weight. See [`RIPGREP_WEIGHT`] — the two
/// literal signals are weighted together and for the same reason.
pub const CONTAINS_WEIGHT: f32 = 0.5;
/// Weight of the chunks that hold an identifier of the query verbatim, or a
/// heading equal to the query's topic. Equal to the vector weight, because
/// either one names the subject of the chunk.
const EXACT_WEIGHT: f32 = 1.0;
/// Weight of each list that holds the strongest exact matches. It exceeds
/// the sum of the weights that are not exact evidence, so such a chunk leads.
const LEADING_WEIGHT: f32 = 6.5;
/// Bound on the ripgrep hits of a pass over the files of one candidate pool.
/// It covers every matching line of ordinary pages.
const POOL_RIPGREP_HITS: usize = 20_000;
/// Weight of the files whose name holds only query terms. Equal to the H1
/// weight, because both name the page.
const FILE_NAME_WEIGHT: f32 = 0.5;
/// Longest query, in terms, that a page name of one word can match.
const MAX_TERMS_FOR_ONE_WORD_NAME: usize = 3;
/// File names that say nothing about the page, in lowercase.
const GENERIC_FILE_NAMES: [&str; 4] = ["index", "readme", "skill", "agents"];

/// An opaque, store-owned view of one root's file map, loaded once per
/// request. The store that made it downcasts it back; no other code reads it.
#[derive(Clone)]
pub struct RootHandle(Arc<dyn Any + Send + Sync>);

impl RootHandle {
    /// Wraps a store-owned value.
    pub fn new<T: Any + Send + Sync>(value: T) -> Self {
        Self(Arc::new(value))
    }

    /// Returns the wrapped value when it has type `T`.
    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }
}

impl std::fmt::Debug for RootHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RootHandle(..)")
    }
}

/// One root's indexed files plus the store's optional handle on the same
/// read.
#[derive(Debug, Clone)]
pub struct RootIndex {
    pub files: Arc<HashSet<FileRef>>,
    pub handle: Option<RootHandle>,
}

/// Storage-agnostic port for chunk retrieval (ranking-time reads).
///
/// Split from `ChunkStore` so the ranking path can depend on retrieval
/// alone and never reach the write path.
#[async_trait]
pub trait ChunkRetrieval: Send + Sync {
    /// Retrieve the FTS and vector ranked lists separately, unfused.
    async fn retrieve_signals(
        &self,
        corpus_key: &CorpusKey,
        query: &str,
        limit: usize,
    ) -> Result<SignalLists>;

    /// Retrieves up to `limit` chunks whose body text can contain `phrase`
    /// as a case-insensitive substring, unranked.
    ///
    /// The store lowercases the chunk text and replaces each run of Unicode
    /// whitespace with one ASCII space, as [`collapse_whitespace`] does.
    /// The result is a superset of the body matches: a chunk that holds the
    /// phrase only in its breadcrumb or file summary is not returned.
    /// The caller passes `phrase` already collapsed. All other characters
    /// match literally: no tokenization, no stopword removal, and no
    /// pattern metacharacters. Returns an empty list when nothing matches.
    async fn retrieve_phrase(
        &self,
        corpus_key: &CorpusKey,
        phrase: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>>;

    /// Lists the `file_ref` of every file that has indexed rows under
    /// `corpus_key`'s root.
    ///
    /// `None` means the store cannot tell. [`lexical_fallback_search`] then
    /// returns no hits, because it cannot know which files the index
    /// already covers.
    async fn indexed_file_refs(&self, _corpus_key: &CorpusKey) -> Result<Option<HashSet<FileRef>>> {
        Ok(None)
    }

    /// Reads the root's file map once: the indexed files plus an optional
    /// handle that [`retrieve_signals_in`] and [`retrieve_phrase_in`] reuse
    /// instead of reading the map again. `None` means the store cannot tell.
    ///
    /// [`retrieve_signals_in`]: ChunkRetrieval::retrieve_signals_in
    /// [`retrieve_phrase_in`]: ChunkRetrieval::retrieve_phrase_in
    async fn load_root_index(&self, corpus_key: &CorpusKey) -> Result<Option<RootIndex>> {
        let Some(files) = self.indexed_file_refs(corpus_key).await? else {
            return Ok(None);
        };
        Ok(Some(RootIndex {
            files: Arc::new(files),
            handle: None,
        }))
    }

    /// [`retrieve_signals`](ChunkRetrieval::retrieve_signals) with the handle
    /// from [`load_root_index`](ChunkRetrieval::load_root_index), when the
    /// caller has one.
    async fn retrieve_signals_in(
        &self,
        corpus_key: &CorpusKey,
        query: &str,
        limit: usize,
        _handle: Option<&RootHandle>,
    ) -> Result<SignalLists> {
        self.retrieve_signals(corpus_key, query, limit).await
    }

    /// [`retrieve_phrase`](ChunkRetrieval::retrieve_phrase) with the handle
    /// from [`load_root_index`](ChunkRetrieval::load_root_index), when the
    /// caller has one.
    async fn retrieve_phrase_in(
        &self,
        corpus_key: &CorpusKey,
        phrase: &str,
        limit: usize,
        _handle: Option<&RootHandle>,
    ) -> Result<Vec<SearchHit>> {
        self.retrieve_phrase(corpus_key, phrase, limit).await
    }

    /// Retrieves up to `limit` chunks below a heading or a title that can
    /// equal `topic`, unranked.
    ///
    /// The caller passes `topic` lowercased and collapsed, as for
    /// [`retrieve_phrase`](ChunkRetrieval::retrieve_phrase), without a plural
    /// `s`. Stores can match different word separators. The caller checks
    /// the parsed heading. The default finds only headings that start with
    /// `#`, and also returns longer headings.
    async fn retrieve_heading_in(
        &self,
        corpus_key: &CorpusKey,
        topic: &str,
        limit: usize,
        handle: Option<&RootHandle>,
    ) -> Result<Vec<SearchHit>> {
        self.retrieve_phrase_in(corpus_key, &format!("# {topic}"), limit, handle)
            .await
    }
}

/// Outcome of [`search_fused`]: the fused hits plus any warnings raised
/// while assembling the four signals (e.g. a degraded ripgrep pass).
///
/// The `ripgrep-unresolved` warning retains the hit count and corpus root.
/// It also reports `dropped_file_not_in_pool`, `dropped_line_out_of_range`,
/// and `truncated` from the same ripgrep resolver pass. Hits that are all in
/// page frontmatter do not raise it.
#[derive(Default)]
pub struct FusedSearch {
    pub hits: Vec<SearchHit>,
    pub warnings: Vec<Warning>,
}

/// Retrieve, rank and return chunk hits for `query`.
///
/// Every returned hit's `score` is the fused RRF score, not the
/// per-signal score the storage layer supplied.
///
/// The ripgrep and FM-Index `contains()` passes only rank the pool that
/// BM25, the vector search and the exact match found, so a chunk outside
/// that pool is invisible to both.
pub async fn search_fused(
    store: &dyn ChunkRetrieval,
    corpus_key: &CorpusKey,
    query: &str,
    globs: &[String],
    limit: usize,
) -> Result<FusedSearch> {
    let root = store.load_root_index(corpus_key).await.ok().flatten();
    let handle = match &root {
        Some(RootIndex { files: _, handle }) => handle.as_ref(),
        None => None,
    };
    let mut signals = gather_signals(store, corpus_key, query, globs, limit, handle).await?;
    let warnings = std::mem::take(&mut signals.warnings);
    Ok(FusedSearch {
        hits: fuse_roots(vec![signals], query, None),
        warnings,
    })
}

/// One chunk of a signal list, with the raw strength the list is ordered by.
struct SignalEntry {
    chunk_id: String,
    /// Higher is better. `None` when the store reported no raw score.
    strength: Option<f32>,
}

/// One root's signal lists before fusion. [`fuse_roots`] fuses the lists of
/// one or more roots as one ranking.
#[derive(Default)]
pub(crate) struct RootSignals {
    /// The corpus name of the root. Empty for a root with no signals.
    corpus: String,
    fts: Vec<SignalEntry>,
    vector: Vec<SignalEntry>,
    rg: Vec<SignalEntry>,
    contains: Vec<SignalEntry>,
    /// The chunks that match the query exactly.
    exact: HashMap<String, ExactMatch>,
    hits: HashMap<String, SearchHit>,
    pub(crate) warnings: Vec<Warning>,
}

/// Orders the entries of equal term count by their full-text relevance.
///
/// A pass over the whole pool matches most of it, so many counts are equal.
/// Path order among them would lift the files that sort first. The strengths
/// stay plain counts, because [`merge_signal`] compares them across roots.
fn settle_ties_by_relevance(entries: &mut [SignalEntry], fts_scores: &HashMap<String, f32>) {
    let relevance = |entry: &SignalEntry| fts_scores.get(&entry.chunk_id).copied().unwrap_or(0.0);
    entries.sort_by(|left, right| {
        let by_count = match (left.strength, right.strength) {
            (Some(left), Some(right)) => right.total_cmp(&left),
            (Some(_), None) | (None, Some(_)) | (None, None) => std::cmp::Ordering::Equal,
        };
        by_count.then_with(|| relevance(right).total_cmp(&relevance(left)))
    });
}

/// Retrieves one root's signal lists, unfused.
///
/// The pool holds the chunks that BM25, the vector search or an exact match
/// found. The ripgrep and FM-Index `contains()` passes below only rank that
/// pool, so a chunk outside it is invisible to both.
pub(crate) async fn gather_signals(
    store: &dyn ChunkRetrieval,
    corpus_key: &CorpusKey,
    query: &str,
    globs: &[String],
    limit: usize,
    handle: Option<&RootHandle>,
) -> Result<RootSignals> {
    let terms = cap_terms(split_terms(query));
    let mut warnings = Vec::new();
    let mut roots = Vec::new();
    // A gitignored root such as `.cheese` is absent from a fresh worktree.
    // It holds nothing to grep, and rg would fail the pass for it.
    if let Ok(true) | Err(_) = corpus_key.canonical_root.try_exists() {
        roots.push(corpus_key.canonical_root.to_string_lossy().into_owned());
    }

    let retrieval = async {
        tokio::try_join!(
            store.retrieve_signals_in(corpus_key, query, limit, handle),
            retrieve_exact(store, corpus_key, ExactQuery::parse(query), limit, handle),
        )
    };
    // `limit` hits are enough for a root whose pool holds most of its files.
    let rg_fut = tokio::time::timeout(RIPGREP_TIMEOUT, ripgrep::run(&roots, &terms, globs, limit));
    tokio::pin!(retrieval);
    tokio::pin!(rg_fut);
    let mut rg_done = None;
    let (mut signals, (exact_query, exact_hits)) = loop {
        tokio::select! {
            retrieved = &mut retrieval => break retrieved?,
            rg_res = &mut rg_fut, if rg_done.is_none() => rg_done = Some(rg_res),
        }
    };
    for hit in exact_hits {
        signals.hits.entry(hit.chunk_id.clone()).or_insert(hit);
    }
    if signals.hits.is_empty() {
        return Ok(RootSignals::default());
    }
    let rg_res = match rg_done {
        Some(rg_res) => rg_res,
        None => rg_fut.await,
    };
    let (mut rg_hits, mut rg_truncated, mut rg_elapsed_ms, mut rg_unparseable) =
        resolve_rg_run(rg_res, RIPGREP_TIMEOUT, corpus_key, &mut warnings);
    let (mut rg_chunk_counts, mut rg_stats) = resolve_rg_hits_to_chunks(&signals.hits, &rg_hits);
    // In a large root the files that sort first can use up the hits of a cut
    // pass, so read the files of the pool instead.
    let mostly_outside_pool = rg_stats.dropped_file_not_in_pool * 2 > rg_hits.len();
    let root_pass_missed = !rg_hits.is_empty()
        && (rg_chunk_counts.is_empty() || (rg_truncated && mostly_outside_pool));
    let mut pool_run = None;
    if root_pass_missed {
        let pool_files = existing_files(&signals.hits);
        let rg_res = tokio::time::timeout(
            RIPGREP_TIMEOUT,
            ripgrep::run(&pool_files, &terms, globs, POOL_RIPGREP_HITS),
        )
        .await;
        pool_run = resolve_pool_run(rg_res, corpus_key, &mut warnings);
    }
    let read_pool = pool_run.is_some();
    let mut root_hits = Vec::new();
    if let Some(run) = pool_run {
        // The pool pass does not see the hits outside the pool.
        root_hits = rg_hits;
        (rg_hits, rg_truncated, rg_elapsed_ms, rg_unparseable) = run;
        (rg_chunk_counts, rg_stats) = resolve_rg_hits_to_chunks(&signals.hits, &rg_hits);
    }
    let resolved_chunks = rg_chunk_counts.len();
    let mut rg = ranked_by_term_count(rg_chunk_counts, &signals.hits, &corpus_key.canonical_root);
    if read_pool {
        settle_ties_by_relevance(&mut rg, &signals.fts_scores);
    }

    tracing::debug!(
        target: "hallouminate::search",
        corpus = %corpus_key.name,
        rg_hits = rg_hits.len(),
        resolved_chunks,
        dropped_file_not_in_pool = rg_stats.dropped_file_not_in_pool,
        dropped_line_out_of_range = rg_stats.dropped_line_out_of_range,
        truncated = rg_truncated,
        unparseable = rg_unparseable,
        elapsed_ms = rg_elapsed_ms,
        "ripgrep signal resolved"
    );
    if !rg_hits.is_empty()
        && resolved_chunks == 0
        && !all_in_frontmatter(root_hits.iter().chain(&rg_hits)).await
    {
        tracing::warn!(
            target: "hallouminate::search",
            corpus = %corpus_key.name,
            rg_hits = rg_hits.len(),
            dropped_file_not_in_pool = rg_stats.dropped_file_not_in_pool,
            dropped_line_out_of_range = rg_stats.dropped_line_out_of_range,
            "ripgrep signal produced hits but resolved to zero chunks"
        );
        warnings.push(Warning {
            code: warning_codes::RIPGREP_UNRESOLVED.to_string(),
            message: format!(
                "ripgrep signal produced {} hits but resolved to zero chunks in corpus root {}; dropped_file_not_in_pool={}, dropped_line_out_of_range={}, truncated={}",
                rg_hits.len(),
                corpus_key.canonical_root.display(),
                rg_stats.dropped_file_not_in_pool,
                rg_stats.dropped_line_out_of_range,
                rg_truncated
            ),
        });
    }

    if rg_unparseable > 0 {
        tracing::warn!(
            target: "hallouminate::search",
            corpus = %corpus_key.name,
            rg_unparseable,
            "ripgrep produced unparseable match events; the rg output schema may have changed"
        );
        warnings.push(Warning {
            code: warning_codes::RIPGREP_UNPARSEABLE.to_string(),
            message: format!(
                "ripgrep produced {} unparseable match events in corpus root {}",
                rg_unparseable,
                corpus_key.canonical_root.display()
            ),
        });
    }

    let contains = ranked_by_term_count(
        contains_term_counts(&signals.hits, &terms),
        &signals.hits,
        &corpus_key.canonical_root,
    );
    let SignalLists {
        fts,
        vector,
        fts_scores,
        vector_distances,
        hits,
    } = signals;
    let fts = raw_entries(fts, &fts_scores, |score| score);
    let vector = raw_entries(vector, &vector_distances, |distance| -distance);
    let mut exact = HashMap::new();
    for (chunk_id, hit) in &hits {
        if let Some(rating) = exact_query.rate(hit) {
            exact.insert(chunk_id.clone(), rating);
        }
    }

    tracing::debug!(
        target: "hallouminate::search",
        fts = %signal_order_log(&fts, &hits),
        vector = %signal_order_log(&vector, &hits),
        rg = %signal_order_log(&rg, &hits),
        fm = %signal_order_log(&contains, &hits),
        exact_matches = exact.len(),
        "pre-fusion signal order"
    );
    Ok(RootSignals {
        corpus: corpus_key.name.clone(),
        fts,
        vector,
        rg,
        contains,
        exact,
        hits,
        warnings,
    })
}

/// The distinct files of `pool` that are still on disk, sorted. A file that
/// left the disk after its last index pass would fail the ripgrep pass.
fn existing_files(pool: &HashMap<String, SearchHit>) -> Vec<String> {
    let mut files = BTreeSet::new();
    for hit in pool.values() {
        files.insert(hit.file_ref.as_str());
    }
    let mut existing = Vec::with_capacity(files.len());
    for file in files {
        if Path::new(file).exists() {
            existing.push(file.to_string());
        }
    }
    existing
}

/// Pairs each chunk_id with its raw store score, mapped so higher is better.
fn raw_entries(
    chunk_ids: Vec<String>,
    raw: &HashMap<String, f32>,
    strength: fn(f32) -> f32,
) -> Vec<SignalEntry> {
    let mut entries = Vec::with_capacity(chunk_ids.len());
    for chunk_id in chunk_ids {
        let strength = raw.get(&chunk_id).copied().map(strength);
        entries.push(SignalEntry { chunk_id, strength });
    }
    entries
}

/// One root's signal entry, keyed for a ranking that spans roots.
struct MergedEntry {
    key: String,
    strength: Option<f32>,
    priority: bool,
    rank: usize,
    root: usize,
}

/// Orders one signal's entries from every root as one list, best first:
/// by raw strength, then the priority corpus on equal strength, then by
/// rank within the root. A chunk that two roots return keeps its best place.
fn merge_signal(mut entries: Vec<MergedEntry>) -> Vec<String> {
    entries.sort_by(|left, right| {
        let by_strength = match (left.strength, right.strength) {
            (Some(left), Some(right)) => right.total_cmp(&left),
            (Some(_), None) | (None, Some(_)) | (None, None) => std::cmp::Ordering::Equal,
        };
        by_strength
            .then_with(|| right.priority.cmp(&left.priority))
            .then_with(|| left.rank.cmp(&right.rank))
            .then_with(|| left.root.cmp(&right.root))
    });
    let mut seen = HashSet::with_capacity(entries.len());
    let mut keys = Vec::with_capacity(entries.len());
    for entry in entries {
        if seen.insert(entry.key.clone()) {
            keys.push(entry.key);
        }
    }
    keys
}

/// Whether every full-text and vector entry of every root carries a raw
/// store score, so ranks can compare across roots.
fn report_raw_scores(roots: &[RootSignals]) -> bool {
    for root in roots {
        for entry in root.fts.iter().chain(&root.vector) {
            if entry.strength.is_none() {
                return false;
            }
        }
    }
    true
}

/// Fuses the signal lists of one or more roots as one weighted RRF ranking.
///
/// Every signal merges its lists across roots before fusion, so each rank is
/// global. A root's best chunk then outranks another root's chunks only on
/// the evidence, not because it led its own root. On equal evidence, chunks
/// of `priority_corpus` rank first. A store that reports no raw scores gives
/// no basis to compare roots, so each root then fuses alone.
///
/// Every returned hit's `score` is the fused RRF score, not the
/// per-signal score the storage layer supplied.
pub(crate) fn fuse_roots(
    roots: Vec<RootSignals>,
    query: &str,
    priority_corpus: Option<&str>,
) -> Vec<SearchHit> {
    let terms = cap_terms(split_terms(query));
    if report_raw_scores(&roots) {
        return fuse_together(roots, &terms, priority_corpus);
    }
    let mut hits = Vec::new();
    for root in roots {
        hits.extend(fuse_together(vec![root], &terms, priority_corpus));
    }
    hits
}

fn fuse_together(
    roots: Vec<RootSignals>,
    terms: &[String],
    priority_corpus: Option<&str>,
) -> Vec<SearchHit> {
    let mut fts = Vec::new();
    let mut vector = Vec::new();
    let mut rg = Vec::new();
    let mut contains = Vec::new();
    let mut exact = HashMap::new();
    let mut hits: HashMap<String, SearchHit> = HashMap::new();
    let mut copies: HashMap<String, Vec<SearchHit>> = HashMap::new();
    for (root, signals) in roots.into_iter().enumerate() {
        let RootSignals {
            corpus,
            fts: root_fts,
            vector: root_vector,
            rg: root_rg,
            contains: root_contains,
            exact: root_exact,
            hits: root_hits,
            warnings: _,
        } = signals;
        let priority = priority_corpus == Some(corpus.as_str());
        // IDs identify a path and ordinal, not a revision. Two roots can
        // index the same file at different times.
        let mut keys = HashMap::new();
        for (chunk_id, hit) in root_hits {
            let mut version = 0;
            loop {
                let key = format!("{version}/{chunk_id}");
                match hits.entry(key.clone()) {
                    Entry::Occupied(first) => {
                        let first = first.get();
                        if first.text != hit.text
                            || first.search_text != hit.search_text
                            || first.structure != hit.structure
                            || first.line_start != hit.line_start
                            || first.line_end != hit.line_end
                        {
                            version += 1;
                            continue;
                        }
                        copies.entry(key.clone()).or_default().push(hit);
                    }
                    Entry::Vacant(free) => {
                        free.insert(hit);
                    }
                }
                keys.insert(chunk_id, key);
                break;
            }
        }
        for (merged, list) in [
            (&mut fts, root_fts),
            (&mut vector, root_vector),
            (&mut rg, root_rg),
            (&mut contains, root_contains),
        ] {
            for (rank, entry) in list.into_iter().enumerate() {
                let SignalEntry { chunk_id, strength } = entry;
                let Some(key) = keys.get(&chunk_id) else {
                    continue;
                };
                merged.push(MergedEntry {
                    key: key.clone(),
                    strength,
                    priority,
                    rank,
                    root,
                });
            }
        }
        for (chunk_id, rating) in root_exact {
            if let Some(key) = keys.remove(&chunk_id) {
                let best = exact.entry(key).or_insert(rating);
                *best = rating.max(*best);
            }
        }
    }
    let mut lists = vec![
        RankedList {
            weight: FTS_WEIGHT,
            chunk_ids: merge_signal(fts),
        },
        RankedList {
            weight: VECTOR_WEIGHT,
            chunk_ids: merge_signal(vector),
        },
        RankedList {
            weight: RIPGREP_WEIGHT,
            chunk_ids: merge_signal(rg),
        },
        RankedList {
            weight: CONTAINS_WEIGHT,
            chunk_ids: merge_signal(contains),
        },
    ];
    let baseline = fuse(&lists, RRF_K);
    lists.extend(structural_lists(&hits, terms, &baseline));
    lists.extend(exact_lists(&exact, &baseline));
    let fused = fuse(&lists, RRF_K);

    let mut ranked = Vec::with_capacity(fused.len());
    for (chunk_id, score) in fused {
        let Some(mut hit) = hits.remove(&chunk_id) else {
            continue;
        };
        hit.score = score;
        ranked.push(hit);
        for mut copy in copies.remove(&chunk_id).unwrap_or_default() {
            copy.score = score;
            ranked.push(copy);
        }
    }
    ranked
}

/// Bound on the rg subprocess. The `max_hits` truncation only fires when
/// matches are plentiful; a sparse-or-empty match still forces rg to walk
/// every path under `--sort path`'s single traversal thread. This deadline
/// caps that worst case instead of letting a rare query stall Ground on
/// however long the corpus takes to walk exhaustively.
const RIPGREP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Bytes read from the start of one page to find the end of its frontmatter.
const MAX_FRONTMATTER_BYTES: u64 = 64 * 1024;

/// Most files one lexical fallback pass hands to ripgrep as explicit paths.
const FALLBACK_MAX_FILES: usize = 1_000;

/// Searches the files that the indexer would index for `corpus_key` but
/// that have no indexed rows, and returns ripgrep line-window hits.
///
/// `eligible` lists the files the indexer scan selects for this corpus key.
/// It carries the include, exclude, and nested-root rules, so this pass
/// never admits a file the indexer would skip. `indexed` lists the files
/// that have indexed rows; the caller reads it once per root. Ripgrep
/// searches only the unindexed files, so indexed files cannot starve them
/// of the hit budget. The hits carry `score` `0.0`; rank them with
/// [`rank_after`].
///
/// `None` for `indexed` means the store cannot list its indexed files, and
/// the pass yields no hits.
pub async fn lexical_fallback_search(
    corpus_key: &CorpusKey,
    query: &str,
    eligible: &HashSet<FileRef>,
    indexed: Option<&HashSet<FileRef>>,
    limit: usize,
) -> FusedSearch {
    let mut warnings = Vec::new();
    let terms = cap_terms(split_terms(query));
    let Some(indexed) = indexed else {
        return FusedSearch::default();
    };
    if eligible.is_empty() || terms.is_empty() {
        return FusedSearch::default();
    }
    let (candidates, dropped) = unindexed_candidates(eligible, indexed);
    if candidates.is_empty() {
        return FusedSearch::default();
    }
    let root = corpus_key.canonical_root.display();
    if dropped > 0 {
        warnings.push(Warning {
            code: warning_codes::LEXICAL_FALLBACK_TRUNCATED.to_string(),
            message: format!(
                "{dropped} unindexed file(s) in corpus root {root} were not searched; the lexical fallback covers {FALLBACK_MAX_FILES} files per query"
            ),
        });
    }
    let budget = limit.saturating_mul(terms.len());
    let mut rg_paths = Vec::with_capacity(candidates.len());
    for candidate in &candidates {
        rg_paths.push(candidate.as_path().to_string_lossy().into_owned());
    }
    let rg_res = tokio::time::timeout(
        RIPGREP_TIMEOUT,
        ripgrep::run(&rg_paths, &terms, &[], budget),
    )
    .await;
    let rg_hits = match rg_res {
        Ok(Ok(run)) => run.hits,
        Ok(Err(error)) => {
            tracing::warn!(target: "hallouminate::search", corpus = %corpus_key.name, err = %error, "lexical fallback ripgrep pass failed");
            warnings.push(Warning {
                code: warning_codes::LEXICAL_FALLBACK_FAILED.to_string(),
                message: format!(
                    "lexical fallback ripgrep pass failed in corpus root {root} ({error}); unindexed files were not searched"
                ),
            });
            Vec::new()
        }
        Err(_elapsed) => {
            tracing::warn!(target: "hallouminate::search", corpus = %corpus_key.name, "lexical fallback ripgrep pass timed out");
            warnings.push(Warning {
                code: warning_codes::LEXICAL_FALLBACK_TIMEOUT.to_string(),
                message: format!(
                    "lexical fallback ripgrep pass timed out after {} ms in corpus root {root}; unindexed files were not searched",
                    RIPGREP_TIMEOUT.as_millis()
                ),
            });
            Vec::new()
        }
    };
    let mut candidate_paths: HashSet<&Path> = HashSet::with_capacity(candidates.len());
    for candidate in &candidates {
        candidate_paths.insert(candidate.as_path());
    }
    let mut scoped_hits = Vec::with_capacity(rg_hits.len());
    for rg_hit in rg_hits {
        if candidate_paths.contains(Path::new(&rg_hit.file_ref)) {
            scoped_hits.push(rg_hit);
        }
    }
    let hits = lexical_fallback::line_window_hits(corpus_key, &scoped_hits, limit).await;
    if !hits.is_empty() {
        warnings.push(Warning {
            code: warning_codes::LEXICAL_FALLBACK.to_string(),
            message: format!(
                "{} file(s) in corpus root {root} have no indexed rows; returning ripgrep line-window hits ranked after indexed hits",
                hits.len()
            ),
        });
    }
    FusedSearch { hits, warnings }
}

/// Eligible files with no indexed rows, sorted and capped at
/// [`FALLBACK_MAX_FILES`], plus the count the cap dropped.
///
/// An empty result means the index covers every eligible file, so the
/// caller skips ripgrep and reads no file.
fn unindexed_candidates(
    eligible: &HashSet<FileRef>,
    indexed: &HashSet<FileRef>,
) -> (Vec<FileRef>, usize) {
    let mut candidates: Vec<FileRef> = Vec::new();
    for file_ref in eligible {
        if !indexed.contains(file_ref) {
            candidates.push(file_ref.clone());
        }
    }
    candidates.sort_by(|a, b| a.as_path().as_os_str().cmp(b.as_path().as_os_str()));
    let dropped = candidates.len().saturating_sub(FALLBACK_MAX_FILES);
    candidates.truncate(FALLBACK_MAX_FILES);
    (candidates, dropped)
}

/// Scores `fallback` hits strictly below every hit in `fused`, in list order.
///
/// Call it after reranking and after the cross-corpus merge, so no
/// fallback hit can outrank a fused hit from any corpus.
pub fn rank_after(fallback: &mut [SearchHit], fused: &[SearchHit]) {
    let mut floor = RIPGREP_WEIGHT / RRF_K;
    for hit in fused {
        floor = floor.min(hit.score);
    }
    for (rank, hit) in fallback.iter_mut().enumerate() {
        let step = (rank + 1) as f32;
        hit.score = if floor > 0.0 {
            floor * 0.5 / step
        } else {
            floor - step
        };
    }
}

/// Ranks the exact matches, strongest first. The four-signal order breaks
/// ties, and chunks that only the exact match found follow by key.
///
/// A whole match is in two leading lists and an equal title in one, so the
/// best whole match ranks before every title, and a title before the rest.
fn exact_lists(exact: &HashMap<String, ExactMatch>, baseline: &[(String, f32)]) -> [RankedList; 3] {
    let mut baseline_ranks = HashMap::with_capacity(baseline.len());
    for (rank, (key, _score)) in baseline.iter().enumerate() {
        baseline_ranks.insert(key.as_str(), rank);
    }
    let mut rated = Vec::with_capacity(exact.len());
    for (key, rating) in exact {
        let rank = baseline_ranks.get(key.as_str()).copied();
        rated.push((*rating, rank.unwrap_or(usize::MAX), key.clone()));
    }
    rated.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    let mut whole = Vec::new();
    let mut titled = Vec::new();
    let mut all = Vec::with_capacity(rated.len());
    for (rating, _, key) in rated {
        match rating {
            ExactMatch::Whole => {
                whole.push(key.clone());
                titled.push(key.clone());
            }
            ExactMatch::Title => titled.push(key.clone()),
            ExactMatch::Partial => {}
        }
        all.push(key);
    }
    [
        RankedList {
            weight: LEADING_WEIGHT,
            chunk_ids: whole,
        },
        RankedList {
            weight: LEADING_WEIGHT,
            chunk_ids: titled,
        },
        RankedList {
            weight: EXACT_WEIGHT,
            chunk_ids: all,
        },
    ]
}

fn heading_overlap(terms: &[String], heading: &str) -> usize {
    let heading_terms = split_terms(heading);
    if heading_terms.is_empty() {
        return 0;
    }
    let mut overlap = 0;
    for term in terms {
        if heading_terms.contains(term) {
            overlap += 1;
        }
    }
    if terms.len() > 1 && overlap < 2 {
        return 0;
    }
    if overlap * 2 < terms.len() || overlap * 2 < heading_terms.len() {
        return 0;
    }
    overlap
}

fn structural_lists(
    hits: &HashMap<String, SearchHit>,
    terms: &[String],
    baseline: &[(String, f32)],
) -> Vec<RankedList> {
    if terms.is_empty() {
        return Vec::new();
    }
    let mut titles = Vec::new();
    let mut sections = Vec::new();
    let mut authored = Vec::new();
    for (rank, (chunk_id, _score)) in baseline.iter().enumerate() {
        let Some(hit) = hits.get(chunk_id) else {
            continue;
        };
        let Some(structure) = &hit.structure else {
            authored.push(chunk_id.clone());
            continue;
        };
        let mut title_overlap = 0;
        for title in structure.titles() {
            title_overlap = title_overlap.max(heading_overlap(terms, title));
        }
        if title_overlap > 0 {
            titles.push((title_overlap, rank, chunk_id.clone()));
        }
        let mut section_overlap = 0;
        for (level, heading) in &structure.headings {
            if *level > 1 {
                section_overlap = section_overlap.max(heading_overlap(terms, heading));
            }
        }
        if section_overlap > title_overlap {
            sections.push((section_overlap, rank, chunk_id.clone()));
        }
        if !structure.generated_navigation {
            authored.push(chunk_id.clone());
        }
    }
    titles.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    sections.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    let mut title_ids = Vec::new();
    for (_, _, chunk_id) in titles {
        title_ids.push(chunk_id);
    }
    let mut section_ids = Vec::new();
    for (_, _, chunk_id) in sections {
        section_ids.push(chunk_id);
    }
    vec![
        RankedList {
            weight: 0.5,
            chunk_ids: title_ids,
        },
        RankedList {
            weight: 0.35,
            chunk_ids: section_ids,
        },
        RankedList {
            weight: 0.35,
            chunk_ids: authored,
        },
        RankedList {
            weight: FILE_NAME_WEIGHT,
            chunk_ids: named_files(hits, terms, baseline),
        },
    ]
}

/// The best chunk of each file whose name holds only query terms, most
/// terms first.
fn named_files(
    hits: &HashMap<String, SearchHit>,
    terms: &[String],
    baseline: &[(String, f32)],
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut named = Vec::new();
    for (chunk_id, _score) in baseline {
        let Some(hit) = hits.get(chunk_id) else {
            continue;
        };
        if !seen.insert(hit.file_ref.as_str()) {
            continue;
        }
        let matched = matched_name_terms(Path::new(&hit.file_ref), terms);
        if matched > 0 {
            named.push((matched, chunk_id.clone()));
        }
    }
    // The sort is stable, so files with equal counts keep the baseline order.
    named.sort_by_key(|(matched, _)| std::cmp::Reverse(*matched));
    let mut chunk_ids = Vec::with_capacity(named.len());
    for (_, chunk_id) in named {
        chunk_ids.push(chunk_id);
    }
    chunk_ids
}

/// Counts the words of the page name of `file`, or returns 0 when one of
/// them is not a query term or when the name says too little about the query.
/// A generic file name takes the name of its directory. Numbers do not
/// count, because they only order files.
fn matched_name_terms(file: &Path, terms: &[String]) -> usize {
    let Some(stem) = file.file_stem().and_then(|stem| stem.to_str()) else {
        return 0;
    };
    let name = if GENERIC_FILE_NAMES.contains(&stem.to_lowercase().as_str()) {
        let directory = file.parent().and_then(Path::file_name);
        match directory.and_then(|name| name.to_str()) {
            Some(name) => name,
            None => return 0,
        }
    } else {
        stem
    };
    let mut matched = 0;
    for word in split_terms(&name.replace(['_', '-', '.'], " ")) {
        if word.chars().all(char::is_numeric) {
            continue;
        }
        let mut found = false;
        for term in terms {
            found |= singular(term) == singular(&word);
        }
        if !found {
            return 0;
        }
        matched += 1;
    }
    // One word names the page of a short query, but a long query holds many
    // words that also name a page about something else.
    if matched == 1 && terms.len() > MAX_TERMS_FOR_ONE_WORD_NAME {
        return 0;
    }
    matched
}

/// Diagnostic-only rendering of a ranked chunk-id list as `file:line`
/// pairs, root-relativized, for the `hallouminate::search` debug log above.
/// Not read by production ranking — a seam for `#[ignore]`d eval
/// diagnostics to recover per-signal rank without a schema change.
fn signal_order_log(list: &[SignalEntry], hits: &HashMap<String, SearchHit>) -> String {
    list.iter()
        .take(20)
        .map(|entry| match hits.get(&entry.chunk_id) {
            Some(hit) => format!("{}:{}", hit.file_ref, hit.line_start),
            None => format!("{}:?", entry.chunk_id),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Ceiling on how many query terms reach the two literal signals.
///
/// Each term becomes an `-e` pattern on the rg command line and a pass
/// over every pooled chunk's `search_text`, so an arbitrarily long query
/// steers both the argument list and the amount of scanning. 32 content
/// terms is well past any real question — the evaluation set's longest
/// query yields 12.
const MAX_QUERY_TERMS: usize = 32;

/// Truncate to [`MAX_QUERY_TERMS`], keeping the **first** terms.
///
/// `split_terms` returns first-occurrence order, so the head of the list
/// is the opening of the query — the part a reader would call the subject.
fn cap_terms(mut terms: Vec<String>) -> Vec<String> {
    terms.truncate(MAX_QUERY_TERMS);
    terms
}

/// Result counters from [`resolve_rg_hits_to_chunks`], split by drop cause.
#[derive(Debug, Clone, Default)]
struct RgResolveStats {
    /// The hit's file was never retrieved by the FTS/vector pool — a known
    /// pool-gating limitation, tracked separately from the cause below.
    dropped_file_not_in_pool: usize,
    /// The hit's line fell outside every retrieved chunk's range — the
    /// silent-match-loss risk ADR-003 flags (footnote or stripped regions
    /// swallowing most of a signal's matches).
    dropped_line_out_of_range: usize,
}

/// Map ripgrep hits onto the chunks whose line range contains them,
/// counting the distinct query terms each chunk matched.
///
/// A hit whose line falls outside every chunk's range is dropped rather
/// than attributed to an adjacent chunk — a neighbouring chunk did not
/// contain the match, and saying otherwise would invent evidence.
///
/// A hit resolving to a chunk outside the retrieved pool is also dropped:
/// there is no `SearchHit` to return for it, so the pool bounds the
/// result set.
///
/// Returns the per-chunk distinct-term counts alongside [`RgResolveStats`],
/// which keeps the two drop causes as separate counters instead of one
/// conflated total.
fn resolve_rg_hits_to_chunks(
    pool: &HashMap<String, SearchHit>,
    rg_hits: &[RipgrepHit],
) -> (HashMap<String, usize>, RgResolveStats) {
    if rg_hits.is_empty() {
        return (HashMap::new(), RgResolveStats::default());
    }
    let mut by_file: HashMap<&str, Vec<&SearchHit>> = HashMap::new();
    for hit in pool.values() {
        by_file.entry(hit.file_ref.as_str()).or_default().push(hit);
    }

    let mut stats = RgResolveStats::default();
    let mut matched: HashMap<String, Vec<String>> = HashMap::new();
    for rg_hit in rg_hits {
        let Some(candidates) = by_file.get(rg_hit.file_ref.as_str()) else {
            stats.dropped_file_not_in_pool += 1;
            continue;
        };
        let mut attributed = false;
        for chunk in candidates {
            let (Ok(start), Ok(end)) = (
                u64::try_from(chunk.line_start),
                u64::try_from(chunk.line_end),
            ) else {
                continue;
            };
            if rg_hit.line < start || rg_hit.line > end {
                continue;
            }
            attributed = true;
            let terms = matched.entry(chunk.chunk_id.clone()).or_default();
            for term in &rg_hit.matched {
                if !terms.contains(term) {
                    terms.push(term.clone());
                }
            }
        }
        if !attributed {
            stats.dropped_line_out_of_range += 1;
        }
    }
    let counts = matched
        .into_iter()
        .map(|(chunk_id, terms)| (chunk_id, terms.len()))
        .collect();
    (counts, stats)
}

/// Whether every hit is on a frontmatter line of a Markdown page.
///
/// Indexing reads the frontmatter as page fields, so no chunk holds its lines
/// and a hit there loses no evidence. Gives `false` when a page cannot be read
/// or the check takes longer than [`RIPGREP_TIMEOUT`].
async fn all_in_frontmatter<'a>(hits: impl Iterator<Item = &'a RipgrepHit>) -> bool {
    let mut last_hit_lines: HashMap<&str, u64> = HashMap::new();
    for hit in hits {
        let last = last_hit_lines.entry(hit.file_ref.as_str()).or_default();
        *last = hit.line.max(*last);
    }
    let check = async {
        for (file, last_hit_line) in last_hit_lines {
            let Ok(frontmatter_lines) = count_frontmatter_lines(file).await else {
                return false;
            };
            if last_hit_line > frontmatter_lines as u64 {
                return false;
            }
        }
        true
    };
    tokio::time::timeout(RIPGREP_TIMEOUT, check)
        .await
        .unwrap_or(false)
}

/// Counts the frontmatter lines of a Markdown page without reading its body.
/// Gives 0 for other formats and when the block does not end within
/// [`MAX_FRONTMATTER_BYTES`].
async fn count_frontmatter_lines(file: &str) -> std::io::Result<usize> {
    if format_from_extension(Path::new(file)) != Some(Some(Format::Markdown)) {
        return Ok(0);
    }
    let page = tokio::fs::File::open(file).await?;
    let mut reader = BufReader::new(page.take(MAX_FRONTMATTER_BYTES));
    let mut header = String::new();
    loop {
        let line_start = header.len();
        if reader.read_line(&mut header).await? == 0 {
            return Ok(0);
        }
        let is_fence = is_frontmatter_fence(&header[line_start..]);
        if line_start == 0 && !is_fence {
            return Ok(0);
        }
        if line_start > 0 && is_fence {
            let (_, _, lines) = split_frontmatter(&header);
            return Ok(lines);
        }
    }
}

/// Count, per chunk, how many distinct query `terms` appear in the
/// chunk's `search_text`.
///
/// Case-insensitive, like the ripgrep signal (`--ignore-case`): `terms`
/// arrive pre-lowercased from [`split_terms`], so each hit's
/// `search_text` is lowercased once before the per-term scan.
///
/// Matches `search_text`, not `text` -- `search_text` is the
/// footnote-stripped derived field; matching `text` would leak footnote
/// content into literal matching.
fn contains_term_counts(
    hits: &HashMap<String, SearchHit>,
    terms: &[String],
) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for (chunk_id, hit) in hits {
        let search_text = hit.search_text.to_lowercase();
        let mut n = 0;
        for term in terms {
            if search_text.contains(term.as_str()) {
                n += 1;
            }
        }
        if n > 0 {
            counts.insert(chunk_id.clone(), n);
        }
    }
    counts
}

/// The hits of one ripgrep pass, whether the pass was cut, its time in
/// milliseconds, and the count of events that did not parse.
type RgRun = (Vec<RipgrepHit>, bool, u64, usize);

/// Resolves the pass over the pool files. A pass that failed or timed out
/// raises its warning and gives `None`, so the caller keeps the root pass.
fn resolve_pool_run(
    rg_res: std::result::Result<Result<ripgrep::RipgrepRun>, tokio::time::error::Elapsed>,
    corpus_key: &CorpusKey,
    warnings: &mut Vec<Warning>,
) -> Option<RgRun> {
    let completed = match &rg_res {
        Ok(Ok(_)) => true,
        Ok(Err(_)) | Err(_) => false,
    };
    let run = resolve_rg_run(rg_res, RIPGREP_TIMEOUT, corpus_key, warnings);
    completed.then_some(run)
}

/// Resolve the timed rg future's outcome into hits plus run stats,
/// pushing a `Warning` on failure or timeout, so no failed pass goes
/// unreported.
fn resolve_rg_run(
    rg_res: std::result::Result<Result<ripgrep::RipgrepRun>, tokio::time::error::Elapsed>,
    timeout: std::time::Duration,
    corpus_key: &CorpusKey,
    warnings: &mut Vec<Warning>,
) -> RgRun {
    let root = &corpus_key.canonical_root;
    match rg_res {
        Ok(Ok(run)) => (run.hits, run.truncated, run.elapsed_ms, run.unparseable),
        Ok(Err(error)) => {
            tracing::warn!(target: "hallouminate::search", corpus = %corpus_key.name, err = %error, "ripgrep pass failed; ranking without its matches");
            warnings.push(Warning {
                code: warning_codes::RIPGREP_FAILED.to_string(),
                message: format!(
                    "ripgrep pass failed in corpus root {} ({error}); ranking without its matches",
                    root.display()
                ),
            });
            (Vec::new(), false, 0, 0)
        }
        Err(_elapsed) => {
            tracing::warn!(
                target: "hallouminate::search",
                corpus = %corpus_key.name,
                timeout_ms = timeout.as_millis() as u64,
                "ripgrep pass timed out; ranking without its matches"
            );
            warnings.push(Warning {
                code: warning_codes::RIPGREP_TIMEOUT.to_string(),
                message: format!(
                    "ripgrep pass timed out after {} ms; ranking without its matches",
                    timeout.as_millis()
                ),
            });
            (Vec::new(), false, timeout.as_millis() as u64, 0)
        }
    }
}

/// Order chunks by how many distinct query terms they matched, best
/// first. Ties settle on the chunk's path relative to `canonical_root`,
/// then `line_start`, then `chunk_id` as a last resort.
///
/// `chunk_id` alone is unsuitable here: it is blake3 of the *absolute*
/// `file_ref` (`chunk_id_for` in hallouminate-adapters), so its byte
/// order -- and therefore which of two near-tied chunks this lexical
/// signal ranks first -- depends on where the corpus happens to be
/// checked out, not on its content. Root-relative path is stable across
/// checkouts of identical content.
fn ranked_by_term_count(
    counts: HashMap<String, usize>,
    hits: &HashMap<String, SearchHit>,
    canonical_root: &Path,
) -> Vec<SignalEntry> {
    let mut decorated: Vec<((String, usize, String), usize, String)> = counts
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(chunk_id, count)| {
            let key = tie_break_key(&chunk_id, hits, canonical_root);
            (key, count, chunk_id)
        })
        .collect();
    decorated.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut entries = Vec::with_capacity(decorated.len());
    for (_, count, chunk_id) in decorated {
        entries.push(SignalEntry {
            chunk_id,
            strength: Some(count as f32),
        });
    }
    entries
}

/// Deterministic, root-relative sort key for a chunk_id tie: the file's
/// path relative to `canonical_root` (falling back to the full
/// `file_ref` when it isn't under `canonical_root`, e.g. a canonicalized
/// mismatch), then `line_start`, then `chunk_id` itself as the final
/// tiebreak when both are identical.
fn tie_break_key(
    chunk_id: &str,
    hits: &HashMap<String, SearchHit>,
    canonical_root: &Path,
) -> (String, usize, String) {
    match hits.get(chunk_id) {
        Some(hit) => hit_tie_break_key(hit, canonical_root),
        None => (chunk_id.to_string(), 0, chunk_id.to_string()),
    }
}

/// The [`tie_break_key`] of one resolved hit.
fn hit_tie_break_key(hit: &SearchHit, canonical_root: &Path) -> (String, usize, String) {
    let rel = Path::new(&hit.file_ref)
        .strip_prefix(canonical_root)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| hit.file_ref.clone());
    (rel, hit.line_start, hit.chunk_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::SignalLists;
    use async_trait::async_trait;
    use std::path::PathBuf;

    fn corpus_key() -> CorpusKey {
        CorpusKey {
            name: "wiki".into(),
            canonical_root: PathBuf::from("/repo/wiki"),
        }
    }

    fn hit(chunk_id: &str, file_ref: &str, line_start: usize, line_end: usize) -> SearchHit {
        SearchHit {
            chunk_id: chunk_id.into(),
            corpus_key: corpus_key(),
            file_ref: file_ref.into(),
            heading_path: vec!["H".into()],
            line_start,
            line_end,
            text: String::new(),
            search_text: String::new(),
            summary: String::new(),
            keywords: Vec::new(),
            status: None,
            last_verified: None,
            score: 0.0,
            mtime_ms: 0,
            claim_marks: Vec::new(),
            structure: None,
            overlap_bytes: 0,
            z_score: None,
        }
    }

    fn hit_with_search_text(chunk_id: &str, search_text: &str) -> SearchHit {
        SearchHit {
            search_text: search_text.into(),
            ..hit(chunk_id, "/repo/wiki/x.md", 1, 10)
        }
    }

    fn rg_hit(file_ref: &str, line: u64, matched: &[&str]) -> RipgrepHit {
        RipgrepHit {
            file_ref: file_ref.into(),
            line,
            matched: matched.iter().map(|t| (*t).to_string()).collect(),
        }
    }

    fn pool(hits: Vec<SearchHit>) -> HashMap<String, SearchHit> {
        hits.into_iter().map(|h| (h.chunk_id.clone(), h)).collect()
    }

    #[test]
    fn structural_evidence_favors_h1_then_h2_without_repeating_title_or_navigation() {
        use crate::indexer::ChunkStructure;
        let mut body = hit("body", "/repo/wiki/body.md", 1, 1);
        body.structure = Some(ChunkStructure {
            title: Some("Generic guide".into()),
            headings: Vec::new(),
            generated_navigation: false,
            frontmatter_title: None,
        });
        let mut section = hit("section", "/repo/wiki/section.md", 1, 1);
        section.structure = Some(ChunkStructure {
            title: None,
            headings: vec![(2, "Lantern cache".into())],
            generated_navigation: false,
            frontmatter_title: None,
        });
        let mut title = hit("title", "/repo/wiki/title.md", 1, 1);
        title.structure = Some(ChunkStructure {
            title: Some("Lantern cache".into()),
            headings: vec![(1, "Lantern cache".into()), (2, "Lantern cache".into())],
            generated_navigation: false,
            frontmatter_title: None,
        });
        let mut navigation = hit("navigation", "/repo/wiki/index.md", 1, 1);
        navigation.structure = Some(ChunkStructure {
            title: None,
            headings: Vec::new(),
            generated_navigation: true,
            frontmatter_title: None,
        });
        let neutral = hit("neutral", "/repo/wiki/record.json", 1, 1);
        let hits = pool(vec![body, section, title, navigation, neutral]);
        let baseline = vec![
            ("body".into(), 1.0),
            ("section".into(), 1.0),
            ("title".into(), 1.0),
            ("navigation".into(), 1.0),
            ("neutral".into(), 1.0),
        ];
        let terms = vec!["lantern".into(), "cache".into()];
        let lists = structural_lists(&hits, &terms, &baseline);
        assert_eq!(lists[0].chunk_ids, ["title"]);
        assert_eq!(lists[1].chunk_ids, ["section"]);
        assert_eq!(lists[2].chunk_ids, ["body", "section", "title", "neutral"]);
        for list in &lists {
            assert!(list.weight >= 0.0);
        }
    }

    #[test]
    fn structural_evidence_counts_either_page_title_once() {
        use crate::indexer::ChunkStructure;
        let titles = [
            ("neither", "Generic guide", "Generic page"),
            ("frontmatter", "Generic guide", "Lantern cache"),
            ("both", "Lantern cache", "Lantern cache"),
        ];
        let mut hits = Vec::new();
        let mut baseline = Vec::new();
        for (chunk_id, heading, frontmatter_title) in titles {
            let mut hit = hit(chunk_id, &format!("/repo/wiki/{chunk_id}.md"), 1, 1);
            hit.structure = Some(ChunkStructure {
                title: Some(heading.into()),
                headings: Vec::new(),
                generated_navigation: false,
                frontmatter_title: Some(frontmatter_title.into()),
            });
            hits.push(hit);
            baseline.push((chunk_id.to_string(), 1.0));
        }
        let terms = vec!["lantern".into(), "cache".into()];
        let lists = structural_lists(&pool(hits), &terms, &baseline);
        assert_eq!(lists[0].chunk_ids, ["frontmatter", "both"]);
    }

    #[test]
    fn strong_body_evidence_outweighs_a_heading_only_match() {
        use crate::indexer::ChunkStructure;
        let mut body = hit("body", "/repo/wiki/body.md", 1, 1);
        body.structure = Some(ChunkStructure {
            title: None,
            headings: Vec::new(),
            generated_navigation: false,
            frontmatter_title: None,
        });
        let mut title = hit("title", "/repo/wiki/title.md", 1, 1);
        title.structure = Some(ChunkStructure {
            title: Some("Lantern cache".into()),
            headings: vec![(1, "Lantern cache".into())],
            generated_navigation: false,
            frontmatter_title: None,
        });
        let hits = pool(vec![body, title]);
        let mut ids = vec!["body".to_string()];
        for index in 0..10 {
            ids.push(format!("filler-{index}"));
        }
        ids.push("title".into());
        let mut lists = vec![
            RankedList {
                weight: FTS_WEIGHT,
                chunk_ids: ids.clone(),
            },
            RankedList {
                weight: VECTOR_WEIGHT,
                chunk_ids: ids.clone(),
            },
            RankedList {
                weight: RIPGREP_WEIGHT,
                chunk_ids: ids.clone(),
            },
            RankedList {
                weight: CONTAINS_WEIGHT,
                chunk_ids: ids,
            },
        ];
        let baseline = fuse(&lists, RRF_K);
        let terms = vec!["lantern".into(), "cache".into()];
        lists.extend(structural_lists(&hits, &terms, &baseline));
        let ranked = fuse(&lists, RRF_K);
        assert_eq!(ranked[0].0, "body");
        let mut body_rank = None;
        let mut title_rank = None;
        for (rank, (id, _)) in ranked.iter().enumerate() {
            if id == "body" {
                body_rank = Some(rank);
            }
            if id == "title" {
                title_rank = Some(rank);
            }
        }
        let (Some(body_rank), Some(title_rank)) = (body_rank, title_rank) else {
            panic!("both body and title must be ranked: {ranked:?}");
        };
        assert!(body_rank < title_rank);
    }

    #[test]
    fn quoted_title_uses_the_same_heading_overlap() {
        let plain = split_terms("lantern cache");
        let quoted = split_terms("\"lantern cache\"");
        assert_eq!(heading_overlap(&plain, "Lantern cache"), 2);
        assert_eq!(heading_overlap(&quoted, "Lantern cache"), 2);
    }

    fn calibration_lists(fts: &[String], others: &[String]) -> Vec<RankedList> {
        vec![
            RankedList {
                weight: FTS_WEIGHT,
                chunk_ids: fts.to_vec(),
            },
            RankedList {
                weight: VECTOR_WEIGHT,
                chunk_ids: others.to_vec(),
            },
            RankedList {
                weight: RIPGREP_WEIGHT,
                chunk_ids: others.to_vec(),
            },
            RankedList {
                weight: CONTAINS_WEIGHT,
                chunk_ids: others.to_vec(),
            },
        ]
    }

    fn calibration_order(
        hits: &HashMap<String, SearchHit>,
        lists: &[RankedList],
        terms: &[String],
        weights: [f32; 3],
    ) -> Vec<String> {
        let baseline = fuse(lists, RRF_K);
        let mut lists = lists.to_vec();
        let mut structural = structural_lists(hits, terms, &baseline);
        for index in 0..3 {
            structural[index].weight = weights[index];
        }
        lists.extend(structural);
        let mut order = Vec::new();
        for (id, _) in fuse(&lists, RRF_K) {
            order.push(id);
        }
        order
    }

    fn before(order: &[String], left: &str, right: &str) -> bool {
        let mut left_rank = None;
        let mut right_rank = None;
        for (rank, id) in order.iter().enumerate() {
            if id == left {
                left_rank = Some(rank);
            }
            if id == right {
                right_rank = Some(rank);
            }
        }
        let (Some(left_rank), Some(right_rank)) = (left_rank, right_rank) else {
            return false;
        };
        left_rank < right_rank
    }

    #[test]
    fn structural_weight_calibration_on_separate_synthetic_controls() {
        use crate::indexer::ChunkStructure;
        let mut h1 = hit("h1", "/repo/wiki/h1.md", 1, 1);
        h1.structure = Some(ChunkStructure {
            title: Some("Lantern cache".into()),
            headings: vec![(1, "Lantern cache".into())],
            generated_navigation: false,
            frontmatter_title: None,
        });
        let mut h2 = hit("h2", "/repo/wiki/h2.md", 1, 1);
        h2.structure = Some(ChunkStructure {
            title: None,
            headings: vec![(2, "Lantern cache".into())],
            generated_navigation: false,
            frontmatter_title: None,
        });
        let mut generic = hit("generic", "/repo/wiki/generic.md", 1, 1);
        generic.structure = Some(ChunkStructure {
            title: Some("Generic guide".into()),
            headings: Vec::new(),
            generated_navigation: false,
            frontmatter_title: None,
        });
        let mut body = hit("body", "/repo/wiki/body.md", 1, 1);
        body.structure = Some(ChunkStructure {
            title: None,
            headings: Vec::new(),
            generated_navigation: false,
            frontmatter_title: None,
        });
        let mut answer = hit("answer", "/repo/wiki/answer.md", 1, 1);
        answer.structure = body.structure.clone();
        let mut navigation = hit("navigation", "/repo/wiki/navigation.md", 1, 1);
        navigation.structure = Some(ChunkStructure {
            title: None,
            headings: Vec::new(),
            generated_navigation: true,
            frontmatter_title: None,
        });
        let hits = pool(vec![h1, h2, generic, body, answer, navigation]);
        let terms = vec!["lantern".into(), "cache".into()];

        let equal_fts = vec!["body".into(), "h2".into(), "h1".into()];
        let equal_other = vec!["h1".into(), "h2".into(), "body".into()];
        let equal = calibration_lists(&equal_fts, &equal_other);
        let mut h1_deficit = vec!["generic".into()];
        for index in 0..5 {
            h1_deficit.push(format!("filler-{index}"));
        }
        h1_deficit.push("h1".into());
        let h1_deficit = calibration_lists(&h1_deficit, &h1_deficit);
        let mut h2_deficit = vec!["generic".into()];
        for index in 0..3 {
            h2_deficit.push(format!("filler-{index}"));
        }
        h2_deficit.push("h2".into());
        let h2_deficit = calibration_lists(&h2_deficit, &h2_deficit);
        let mut strong_body = vec!["body".into(), "generic".into()];
        for index in 0..9 {
            strong_body.push(format!("filler-{index}"));
        }
        strong_body.push("h1".into());
        let strong_body = calibration_lists(&strong_body, &strong_body);
        let mut content_answer = vec!["navigation".into()];
        for index in 0..4 {
            content_answer.push(format!("filler-{index}"));
        }
        content_answer.push("answer".into());
        let content_answer = calibration_lists(&content_answer, &content_answer);

        let candidates = [
            ("low", [0.25, 0.2, 0.25]),
            ("medium", [0.35, 0.25, 0.25]),
            ("bounded", [0.5, 0.35, 0.35]),
            ("high", [0.75, 0.5, 0.5]),
            ("draft", [1.0, 0.75, 0.75]),
        ];
        let mut passing = Vec::new();
        for (name, weights) in candidates {
            let equal_order = calibration_order(&hits, &equal, &terms, weights);
            let h1_order = calibration_order(&hits, &h1_deficit, &terms, weights);
            let h2_order = calibration_order(&hits, &h2_deficit, &terms, weights);
            let body_order = calibration_order(&hits, &strong_body, &terms, weights);
            let answer_order = calibration_order(&hits, &content_answer, &terms, weights);
            let equal_ok = before(&equal_order, "h1", "h2") && before(&equal_order, "h2", "body");
            let h1_ok = before(&h1_order, "h1", "generic");
            let h2_ok = before(&h2_order, "h2", "generic");
            let body_ok =
                before(&body_order, "body", "h1") && before(&body_order, "body", "generic");
            let answer_ok = before(&answer_order, "answer", "navigation")
                && answer_order.contains(&"navigation".to_string());
            println!(
                "{name} {weights:?}: equal={equal_ok} h1={h1_ok} h2={h2_ok} strong_body={body_ok} answer_navigation={answer_ok}"
            );
            if equal_ok && h1_ok && h2_ok && body_ok && answer_ok {
                passing.push(name);
            }
        }
        assert_eq!(passing, ["bounded"]);
        let baseline = fuse(&equal, RRF_K);
        let structural = structural_lists(&hits, &terms, &baseline);
        let actual = [
            structural[0].weight,
            structural[1].weight,
            structural[2].weight,
        ];
        assert_eq!(actual, [0.5, 0.35, 0.35]);
    }

    #[test]
    fn rg_hit_resolves_to_the_chunk_whose_line_range_contains_it() {
        let p = pool(vec![
            hit("a", "/repo/wiki/x.md", 1, 10),
            hit("b", "/repo/wiki/x.md", 11, 20),
        ]);
        let (counts, _stats) =
            resolve_rg_hits_to_chunks(&p, &[rg_hit("/repo/wiki/x.md", 15, &["term"])]);
        assert_eq!(counts.get("b"), Some(&1));
        assert_eq!(
            counts.get("a"),
            None,
            "the non-containing chunk must not match"
        );
    }

    #[test]
    fn rg_hit_outside_every_chunk_range_is_dropped_not_attributed_to_a_neighbour() {
        // Line 42 falls in the gap between chunks — a footnote region or
        // stripped content. It must not be credited to either neighbour.
        let p = pool(vec![
            hit("a", "/repo/wiki/x.md", 1, 10),
            hit("b", "/repo/wiki/x.md", 60, 70),
        ]);
        let (counts, stats) =
            resolve_rg_hits_to_chunks(&p, &[rg_hit("/repo/wiki/x.md", 42, &["term"])]);
        assert!(counts.is_empty(), "hit outside every range must be dropped");
        assert_eq!(
            stats.dropped_line_out_of_range, 1,
            "a gap-between-chunks miss must bump dropped_line_out_of_range, not dropped_file_not_in_pool"
        );
        assert_eq!(stats.dropped_file_not_in_pool, 0);
    }

    #[test]
    fn rg_hit_in_a_file_outside_the_pool_is_dropped() {
        let p = pool(vec![hit("a", "/repo/wiki/x.md", 1, 10)]);
        let (counts, stats) =
            resolve_rg_hits_to_chunks(&p, &[rg_hit("/repo/wiki/other.md", 5, &["term"])]);
        assert!(counts.is_empty());
        assert_eq!(
            stats.dropped_file_not_in_pool, 1,
            "a file the pool never retrieved must bump dropped_file_not_in_pool, not dropped_line_out_of_range"
        );
        assert_eq!(stats.dropped_line_out_of_range, 0);
    }

    #[test]
    fn rg_drop_counts_separate_mixed_causes() {
        let candidates = pool(vec![hit("a", "/repo/wiki/x.md", 10, 20)]);
        let (counts, stats) = resolve_rg_hits_to_chunks(
            &candidates,
            &[
                rg_hit("/repo/wiki/missing.md", 1, &["alpha", "beta"]),
                rg_hit("/repo/wiki/other.md", 1, &["alpha"]),
                rg_hit("/repo/wiki/x.md", 1, &["alpha"]),
                rg_hit("/repo/wiki/x.md", 15, &["alpha"]),
            ],
        );
        assert_eq!(counts, HashMap::from([("a".to_string(), 1)]));
        assert_eq!(stats.dropped_file_not_in_pool, 2);
        assert_eq!(stats.dropped_line_out_of_range, 1);
    }

    /// Term count sizes both the rg argument list and the rg budget, so an
    /// arbitrarily long query must not steer either.
    #[test]
    fn cap_terms_truncates_an_over_long_query_keeping_the_first_terms() {
        let terms: Vec<String> = (0..MAX_QUERY_TERMS + 20).map(|i| format!("t{i}")).collect();
        let capped = cap_terms(terms);
        assert_eq!(capped.len(), MAX_QUERY_TERMS);
        assert_eq!(capped.first().map(String::as_str), Some("t0"));
        assert_eq!(
            capped.last().map(String::as_str),
            Some(format!("t{}", MAX_QUERY_TERMS - 1).as_str()),
            "truncation must keep the head of the query, not an arbitrary slice"
        );
    }

    #[test]
    fn cap_terms_leaves_an_ordinary_query_untouched() {
        let terms = vec!["ranking".to_string(), "fusion".to_string()];
        assert_eq!(cap_terms(terms.clone()), terms);
    }

    #[test]
    fn distinct_terms_are_counted_once_per_chunk_across_several_lines() {
        let p = pool(vec![hit("a", "/repo/wiki/x.md", 1, 20)]);
        let (counts, _stats) = resolve_rg_hits_to_chunks(
            &p,
            &[
                rg_hit("/repo/wiki/x.md", 3, &["alpha"]),
                rg_hit("/repo/wiki/x.md", 9, &["alpha"]),
                rg_hit("/repo/wiki/x.md", 12, &["beta"]),
            ],
        );
        // "alpha" twice is one distinct term, not two.
        assert_eq!(counts.get("a"), Some(&2));
    }

    // --- Finding 2: boundary cases against chunk [10,20]. Line 15 vs
    // [11,20]/[1,10] and line 42 vs [1,10]/[60,70] (the pre-existing cases
    // above) never touch the containment comparison's edges, so mutating
    // `line < start || line > end` to `<=`/`>=` left them green. These four
    // pin the boundary itself.

    #[test]
    fn rg_hit_on_the_chunk_start_line_boundary_matches() {
        let p = pool(vec![hit("a", "/repo/wiki/x.md", 10, 20)]);
        let (counts, stats) =
            resolve_rg_hits_to_chunks(&p, &[rg_hit("/repo/wiki/x.md", 10, &["term"])]);
        assert_eq!(counts.get("a"), Some(&1), "line == start must match");
        assert_eq!(stats.dropped_line_out_of_range, 0);
    }

    #[test]
    fn rg_hit_on_the_chunk_end_line_boundary_matches() {
        let p = pool(vec![hit("a", "/repo/wiki/x.md", 10, 20)]);
        let (counts, stats) =
            resolve_rg_hits_to_chunks(&p, &[rg_hit("/repo/wiki/x.md", 20, &["term"])]);
        assert_eq!(counts.get("a"), Some(&1), "line == end must match");
        assert_eq!(stats.dropped_line_out_of_range, 0);
    }

    #[test]
    fn rg_hit_one_line_before_the_chunk_start_is_dropped() {
        let p = pool(vec![hit("a", "/repo/wiki/x.md", 10, 20)]);
        let (counts, stats) =
            resolve_rg_hits_to_chunks(&p, &[rg_hit("/repo/wiki/x.md", 9, &["term"])]);
        assert!(counts.is_empty(), "line == start - 1 must not match");
        assert_eq!(stats.dropped_line_out_of_range, 1);
    }

    #[test]
    fn rg_hit_one_line_after_the_chunk_end_is_dropped() {
        let p = pool(vec![hit("a", "/repo/wiki/x.md", 10, 20)]);
        let (counts, stats) =
            resolve_rg_hits_to_chunks(&p, &[rg_hit("/repo/wiki/x.md", 21, &["term"])]);
        assert!(counts.is_empty(), "line == end + 1 must not match");
        assert_eq!(stats.dropped_line_out_of_range, 1);
    }

    fn ids(entries: Vec<SignalEntry>) -> Vec<String> {
        let mut ids = Vec::with_capacity(entries.len());
        for entry in entries {
            ids.push(entry.chunk_id);
        }
        ids
    }
    #[test]
    fn chunk_matching_more_distinct_terms_ranks_first() {
        let mut counts = HashMap::new();
        counts.insert("few".to_string(), 1);
        counts.insert("many".to_string(), 3);
        counts.insert("some".to_string(), 2);
        let hits = pool(vec![
            hit("few", "/repo/wiki/few.md", 1, 10),
            hit("many", "/repo/wiki/many.md", 1, 10),
            hit("some", "/repo/wiki/some.md", 1, 10),
        ]);
        assert_eq!(
            ids(ranked_by_term_count(
                counts,
                &hits,
                &corpus_key().canonical_root
            )),
            vec!["many", "some", "few"]
        );
    }

    #[test]
    fn zero_count_chunks_are_excluded_and_ties_settle_on_chunk_id() {
        let mut counts = HashMap::new();
        counts.insert("zzz".to_string(), 2);
        counts.insert("aaa".to_string(), 2);
        counts.insert("none".to_string(), 0);
        // Same root-relative path and line_start: the tie has nothing left
        // to settle on but chunk_id.
        let hits = pool(vec![
            hit("zzz", "/repo/wiki/x.md", 1, 10),
            hit("aaa", "/repo/wiki/x.md", 1, 10),
            hit("none", "/repo/wiki/x.md", 1, 10),
        ]);
        assert_eq!(
            ids(ranked_by_term_count(
                counts,
                &hits,
                &corpus_key().canonical_root
            )),
            vec!["aaa", "zzz"]
        );
    }

    #[test]
    fn ranked_by_term_count_tie_order_is_root_relative_not_absolute_chunk_id() {
        // chunk_id is blake3 of the ABSOLUTE file_ref (`chunk_id_for` in
        // hallouminate-adapters), so identical content checked out under
        // two different roots hashes to a different byte order. Under
        // root_a below, plain chunk_id order happens to agree with
        // root-relative order; under root_b it disagrees -- reproducing
        // the swap measured between corpus-walker.md and
        // sandbox-and-workspace-roots.md
        // (.hallouminate/wiki/eval-harness-gotchas.md:135-147) for content
        // whose root-relative identity never changed.
        let counts_for = |walker_id: &str, sandbox_id: &str| {
            let mut c = HashMap::new();
            c.insert(walker_id.to_string(), 1);
            c.insert(sandbox_id.to_string(), 1);
            c
        };

        let hits_for = |root: &str, walker_id: &str, sandbox_id: &str| {
            pool(vec![
                SearchHit {
                    chunk_id: walker_id.into(),
                    corpus_key: CorpusKey {
                        name: "wiki".into(),
                        canonical_root: PathBuf::from(root),
                    },
                    file_ref: format!("{root}/corpus-walker.md"),
                    ..hit(walker_id, &format!("{root}/corpus-walker.md"), 19, 37)
                },
                SearchHit {
                    chunk_id: sandbox_id.into(),
                    corpus_key: CorpusKey {
                        name: "wiki".into(),
                        canonical_root: PathBuf::from(root),
                    },
                    file_ref: format!("{root}/sandbox-and-workspace-roots.md"),
                    ..hit(
                        sandbox_id,
                        &format!("{root}/sandbox-and-workspace-roots.md"),
                        20,
                        24,
                    )
                },
            ])
        };

        let root_a = PathBuf::from("/a/wiki");
        let root_b = PathBuf::from("/zz/other/wiki");

        // Root A: absolute chunk_id order happens to agree with
        // root-relative order.
        let (walker_a, sandbox_a) = ("aaa111", "bbb222");
        let hits_a = hits_for("/a/wiki", walker_a, sandbox_a);
        // Root B: absolute chunk_id order disagrees with root-relative
        // order -- this is the byte-order flip the defect depends on.
        let (walker_b, sandbox_b) = ("zzz999", "aaa000");
        let hits_b = hits_for("/zz/other/wiki", walker_b, sandbox_b);

        let order_a = ids(ranked_by_term_count(
            counts_for(walker_a, sandbox_a),
            &hits_a,
            &root_a,
        ));
        let order_b = ids(ranked_by_term_count(
            counts_for(walker_b, sandbox_b),
            &hits_b,
            &root_b,
        ));

        assert_eq!(
            order_a,
            vec![walker_a, sandbox_a],
            "root-relative path orders corpus-walker.md before sandbox-and-workspace-roots.md"
        );
        assert_eq!(
            order_a
                .iter()
                .map(|id| hits_a[id].file_ref.as_str().rsplit('/').next().unwrap())
                .collect::<Vec<_>>(),
            order_b
                .iter()
                .map(|id| hits_b[id].file_ref.as_str().rsplit('/').next().unwrap())
                .collect::<Vec<_>>(),
            "identical content's tie order must not depend on the corpus's absolute root"
        );
    }

    #[test]
    fn contains_term_counts_counts_distinct_terms_not_occurrences() {
        let hits = pool(vec![hit_with_search_text(
            "a",
            "alpha alpha alpha alpha alpha",
        )]);
        let terms = vec!["alpha".to_string()];
        let counts = contains_term_counts(&hits, &terms);
        assert_eq!(
            counts.get("a"),
            Some(&1),
            "five occurrences of one term is one distinct match"
        );
    }

    #[test]
    fn contains_term_counts_counts_distinct_terms_matched_not_total_query_terms() {
        let hits = pool(vec![hit_with_search_text("a", "alpha beta")]);
        let terms = vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()];
        let counts = contains_term_counts(&hits, &terms);
        assert_eq!(
            counts.get("a"),
            Some(&2),
            "two of three query terms matched"
        );
    }

    #[test]
    fn contains_term_counts_omits_chunks_matching_no_term() {
        let hits = pool(vec![hit_with_search_text("a", "unrelated text")]);
        let terms = vec!["alpha".to_string()];
        let counts = contains_term_counts(&hits, &terms);
        assert!(
            !counts.contains_key("a"),
            "a chunk matching zero terms must be absent, not present with 0"
        );
    }

    #[test]
    fn contains_term_counts_empty_terms_yields_empty_map() {
        let hits = pool(vec![hit_with_search_text("a", "alpha beta")]);
        let counts = contains_term_counts(&hits, &[]);
        assert!(counts.is_empty());
    }

    #[test]
    fn contains_term_counts_matches_capitalised_occurrences() {
        let hits = pool(vec![hit_with_search_text("a", "Alpha and BETA appear")]);
        let terms = vec!["alpha".to_string(), "beta".to_string()];
        let counts = contains_term_counts(&hits, &terms);
        assert_eq!(
            counts.get("a"),
            Some(&2),
            "terms arrive lowercased; capitalised text must still match like ripgrep --ignore-case"
        );
    }

    #[test]
    fn contains_term_counts_reads_search_text_not_text() {
        let mut h = hit_with_search_text("a", "the term appears here");
        h.text = "footnote-laden text without the query word".to_string();
        let hits = pool(vec![h]);
        let terms = vec!["term".to_string()];
        let counts = contains_term_counts(&hits, &terms);
        assert_eq!(
            counts.get("a"),
            Some(&1),
            "the FM pass must read search_text (footnote-stripped), not text"
        );
    }

    // --- Finding 1: fusion assembly. Pins the weight-to-list pairing in
    // `search_fused`'s `fuse(...)` call. The domain-level test
    // double in ground/orchestrate.rs always returns an empty `vector` and
    // an empty term-count map (three of four lists provably empty), so no
    // existing test can tell four-signal fusion from one-signal fusion.
    // This fake returns disjoint, non-empty `fts`/`vector` lists and seeds
    // `search_text` on one hit so the FM contains() pass (computed
    // in-domain from `signals.hits`) produces a non-empty list too.
    //
    // Limitation: the ripgrep list is not driven non-empty here (no real rg
    // subprocess control from this fake) — the root is an empty tempdir, so
    // `rg_list` stays empty regardless of RIPGREP_WEIGHT's pairing. That
    // means a RIPGREP_WEIGHT<->CONTAINS_WEIGHT swap specifically (both are
    // 0.5) is invisible to this test; every other weight-to-list swap
    // (FTS<->VECTOR, FTS<->RIPGREP, FTS<->CONTAINS, VECTOR<->RIPGREP,
    // VECTOR<->CONTAINS) changes the asserted order below.
    struct FakeFusionStore {
        fts: Vec<String>,
        vector: Vec<String>,
        hits: HashMap<String, SearchHit>,
    }

    #[async_trait]
    impl ChunkRetrieval for FakeFusionStore {
        async fn retrieve_signals(
            &self,
            _corpus_key: &CorpusKey,
            _query: &str,
            _limit: usize,
        ) -> Result<SignalLists> {
            Ok(SignalLists {
                fts: self.fts.clone(),
                vector: self.vector.clone(),
                fts_scores: HashMap::new(),
                vector_distances: HashMap::new(),
                hits: self.hits.clone(),
            })
        }

        async fn retrieve_phrase(
            &self,
            _corpus_key: &CorpusKey,
            _phrase: &str,
            _limit: usize,
        ) -> Result<Vec<SearchHit>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn search_fused_weights_four_signals_against_their_own_lists() {
        let root = tempfile::tempdir().expect("empty ripgrep root");
        let corpus_key = CorpusKey {
            name: "fixtures".into(),
            canonical_root: root.path().to_path_buf(),
        };

        let a = hit_with_search_text("a", "unrelated");
        let b = hit_with_search_text("b", "unrelated");
        let c = hit_with_search_text("c", "unrelated");
        // Only "d" contains the query term, so it is the sole contributor
        // to the FM contains() signal.
        let d = hit_with_search_text("d", "distinctiveterm present");

        let store = FakeFusionStore {
            fts: vec!["a".into(), "b".into()],
            vector: vec!["c".into(), "d".into()],
            hits: pool(vec![a, b, c, d]),
        };

        let ranked = search_fused(&store, &corpus_key, "distinctiveterm", &[], 10)
            .await
            .expect("fusion over a fake store must succeed");
        let order: Vec<&str> = ranked.hits.iter().map(|h| h.chunk_id.as_str()).collect();

        // a: FTS rank 0 only            -> 2.0/60            = 0.033333
        // b: FTS rank 1 only             -> 2.0/61            = 0.032787
        // d: vector rank 1 + contains rank 0 -> 1.0/61 + 0.5/60 = 0.024726
        // c: vector rank 0 only          -> 1.0/60            = 0.016667
        assert_eq!(
            order,
            vec!["a", "b", "d", "c"],
            "fused order must reflect FTS_WEIGHT/VECTOR_WEIGHT/CONTAINS_WEIGHT applied to their own lists, not swapped"
        );
    }

    /// A store whose phrase lookup covers `indexed`, which can hold chunks
    /// that the full-text list does not return.
    struct FakeIndexedStore {
        fts: Vec<String>,
        indexed: Vec<SearchHit>,
    }

    #[async_trait]
    impl ChunkRetrieval for FakeIndexedStore {
        async fn retrieve_signals(
            &self,
            _corpus_key: &CorpusKey,
            _query: &str,
            _limit: usize,
        ) -> Result<SignalLists> {
            let mut hits = HashMap::new();
            for hit in &self.indexed {
                if self.fts.contains(&hit.chunk_id) {
                    hits.insert(hit.chunk_id.clone(), hit.clone());
                }
            }
            Ok(SignalLists {
                fts: self.fts.clone(),
                vector: Vec::new(),
                fts_scores: HashMap::new(),
                vector_distances: HashMap::new(),
                hits,
            })
        }

        async fn retrieve_phrase(
            &self,
            _corpus_key: &CorpusKey,
            phrase: &str,
            limit: usize,
        ) -> Result<Vec<SearchHit>> {
            let mut found = Vec::new();
            for hit in &self.indexed {
                if hit.text.to_lowercase().contains(phrase) && found.len() < limit {
                    found.push(hit.clone());
                }
            }
            Ok(found)
        }

        /// Reads the stored structure, as the LanceDB scan does.
        async fn retrieve_heading_in(
            &self,
            _corpus_key: &CorpusKey,
            topic: &str,
            limit: usize,
            _handle: Option<&RootHandle>,
        ) -> Result<Vec<SearchHit>> {
            let mut found = Vec::new();
            for hit in &self.indexed {
                let structure = serde_json::to_string(&hit.structure).expect("plain data");
                let in_structure = structure.to_lowercase().contains(&format!("\"{topic}"));
                let in_text = hit.text.to_lowercase().contains(&format!("# {topic}"));
                if (in_structure || in_text) && found.len() < limit {
                    found.push(hit.clone());
                }
            }
            Ok(found)
        }
    }

    fn titled_hit(chunk_id: &str, title: &str, text: &str) -> SearchHit {
        SearchHit {
            text: text.into(),
            search_text: text.into(),
            structure: Some(crate::indexer::ChunkStructure {
                title: Some(title.into()),
                headings: vec![(1, title.into())],
                generated_navigation: false,
                frontmatter_title: None,
            }),
            ..hit(chunk_id, &format!("/repo/wiki/{chunk_id}.md"), 1, 10)
        }
    }

    async fn ranked_ids(store: &FakeIndexedStore, query: &str) -> Vec<String> {
        let result = search_fused(store, &corpus_key(), query, &[], 10)
            .await
            .expect("search over a fake store");
        let mut ids = Vec::new();
        for hit in result.hits {
            ids.push(hit.chunk_id);
        }
        ids
    }

    #[tokio::test]
    async fn a_chunk_that_holds_the_queried_identifier_ranks_first_from_outside_the_pool() {
        let store = FakeIndexedStore {
            fts: vec!["queues".into(), "depth".into()],
            indexed: vec![
                titled_hit("queues", "Queue depth", "The queue has a depth."),
                SearchHit {
                    search_text: "Summary: queue-depth\nQueue, depth.".into(),
                    ..titled_hit("depth", "Depth", "Queue, depth.")
                },
                titled_hit("settings", "Settings", "Set `queue-depth` to 4."),
            ],
        };

        assert_eq!(ranked_ids(&store, "queue-depth").await[0], "settings");
    }

    #[tokio::test]
    async fn a_glossary_entry_answers_a_question_about_its_term_first() {
        let store = FakeIndexedStore {
            fts: vec!["lanterns".into(), "usage".into()],
            indexed: vec![
                titled_hit("lanterns", "Lanterns", "# Lanterns\n\nList of lanterns."),
                titled_hit("usage", "Usage", "Hang the lantern."),
                titled_hit(
                    "glossary",
                    "Glossary",
                    "## Hook\n\nHolds things.\n\n## Lantern\n\nA light.",
                ),
            ],
        };

        assert_eq!(
            ranked_ids(&store, "What is a lantern?").await[0],
            "glossary"
        );
    }

    #[tokio::test]
    async fn a_title_equal_to_the_query_beats_a_longer_title_with_better_word_rank() {
        let store = FakeIndexedStore {
            fts: vec!["longer".into(), "equal".into()],
            indexed: vec![
                titled_hit("longer", "Queue drain operations", "queue drain"),
                titled_hit("equal", "Queue drain", "queue drain"),
            ],
        };

        assert_eq!(ranked_ids(&store, "queue drain").await, ["equal", "longer"]);
    }

    #[tokio::test]
    async fn a_page_titled_as_the_query_ranks_first_from_outside_the_pool() {
        let store = FakeIndexedStore {
            fts: vec!["body".into()],
            indexed: vec![
                titled_hit("body", "Operations", "To drain a queue, use queue drain."),
                titled_hit("equal", "Queue drain", "# Queue drain\n\nSteps."),
            ],
        };

        assert_eq!(ranked_ids(&store, "queue drain").await, ["equal", "body"]);
    }

    /// The hit that indexing makes for a page with one chunk.
    fn page_hit(chunk_id: &str, markdown: &str) -> SearchHit {
        use crate::indexer::{Format, HandlerRegistry, PrepareCtx};
        let file_ref = format!("/repo/wiki/{chunk_id}.md");
        let prepared = HandlerRegistry::new(text_splitter::Characters, 10_000)
            .handler(Format::Markdown)
            .prepare(&PrepareCtx {
                corpus_key: &corpus_key(),
                file: &crate::common::FileRef::new(PathBuf::from(&file_ref)),
                mtime: crate::common::Mtime(1),
                bytes: markdown.as_bytes(),
                content_hash: "hash".into(),
                indexed_at_ms: 1,
            })
            .expect("prepare page");
        assert_eq!(prepared.chunks.len(), 1, "{markdown}");
        let chunk = prepared.chunks[0].clone();
        SearchHit {
            text: chunk.text,
            search_text: chunk.search_text,
            structure: chunk.structure,
            ..hit(chunk_id, &file_ref, 1, 10)
        }
    }

    #[tokio::test]
    async fn a_page_leads_for_its_frontmatter_title_and_for_its_h1() {
        let sections = "## Kestrel rotation\n\nSteps.\n\n## Falcon rota\n\nSteps.";
        let store = FakeIndexedStore {
            fts: vec!["sections".into(), "page".into()],
            indexed: vec![
                titled_hit("sections", "Operations", sections),
                page_hit(
                    "page",
                    "---\ntitle: Falcon rota\n---\n# Kestrel rotation\n\nWeekly.\n",
                ),
            ],
        };

        for query in ["falcon rota", "kestrel rotation"] {
            assert_eq!(
                ranked_ids(&store, query).await,
                ["page", "sections"],
                "{query}"
            );
        }
    }

    #[tokio::test]
    async fn a_page_titled_in_frontmatter_ranks_first_from_outside_the_pool() {
        let store = FakeIndexedStore {
            fts: vec!["body".into()],
            indexed: vec![
                titled_hit("body", "Operations", "Read the falcon rota."),
                page_hit("page", "---\ntitle: Falcon rota\n---\nWeekly.\n"),
            ],
        };

        assert_eq!(ranked_ids(&store, "falcon rota").await, ["page", "body"]);
    }

    #[tokio::test]
    async fn a_page_titled_in_frontmatter_takes_one_place_of_the_exact_limit() {
        for body in ["# Falcon rota\n\nWeekly.\n", "Weekly.\n"] {
            let first = page_hit("page", &format!("---\ntitle: Falcon rota\n---\n{body}"));
            let mut indexed = Vec::new();
            for (chunk_id, line_start) in [("later", 11), ("last", 21)] {
                indexed.push(SearchHit {
                    chunk_id: chunk_id.into(),
                    text: "Monthly.".into(),
                    line_start,
                    ..first.clone()
                });
            }
            indexed.insert(1, first);
            let store = FakeIndexedStore {
                fts: Vec::new(),
                indexed,
            };

            let query = ExactQuery::parse("falcon rota");
            let (query, found) = retrieve_exact(&store, &corpus_key(), query, 1, None)
                .await
                .expect("scan over a fake store");
            assert_eq!(found.len(), 1, "{body}");
            assert_eq!(found[0].chunk_id, "page", "{body}");
            assert_eq!(query.rate(&found[0]), Some(ExactMatch::Title), "{body}");
        }
    }

    #[tokio::test]
    async fn the_best_chunk_of_a_page_titled_in_frontmatter_stands_for_the_page() {
        let page = page_hit("page", "---\ntitle: Falcon rota\n---\nWeekly.\n");
        let heading = "## Falcon rota\n\nWeekly.";
        let links = "# Falcon rota\n\n- [Kestrel](kestrel.md)";
        let mut wrong = Vec::new();
        for (case, first, second, expected) in [
            ("two equal headings", (heading, false), (heading, false), 1),
            ("a later heading", ("Weekly.", false), (heading, false), 11),
            (
                "links, then prose",
                ("- [A](a.md)", true),
                ("Weekly.", false),
                11,
            ),
            ("titled links", (links, true), ("Weekly.", false), 11),
        ] {
            let mut indexed = Vec::new();
            for (line_start, (text, generated_navigation)) in [(11, second), (1, first)] {
                let mut chunk = SearchHit {
                    chunk_id: format!("page:{line_start}"),
                    text: text.into(),
                    line_start,
                    ..page.clone()
                };
                let structure = chunk.structure.as_mut().expect("prepared page");
                structure.generated_navigation = generated_navigation;
                indexed.push(chunk);
            }
            let store = FakeIndexedStore {
                fts: Vec::new(),
                indexed,
            };

            let query = ExactQuery::parse("falcon rota");
            let (query, found) = retrieve_exact(&store, &corpus_key(), query, 1, None)
                .await
                .expect("scan over a fake store");
            let mut got = Vec::new();
            for hit in &found {
                got.push((hit.line_start, query.rate(hit)));
            }
            if got != [(expected, Some(ExactMatch::Title))] {
                wrong.push((case, got));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn either_page_title_marks_a_glossary_and_a_navigation_page_never_rates_as_titled() {
        let query = ExactQuery::parse("falcon rota");
        for (h1, frontmatter_title, generated_navigation, expected) in [
            ("Index", "Falcon rota", true, ExactMatch::Partial),
            ("Terms", "Glossary", false, ExactMatch::Whole),
            ("Glossary", "Terms", false, ExactMatch::Whole),
        ] {
            let mut hit = titled_hit("page", h1, "## Falcon rota\n\nWeekly.");
            let structure = hit.structure.as_mut().expect("titled hit");
            structure.frontmatter_title = Some(frontmatter_title.into());
            structure.generated_navigation = generated_navigation;
            assert_eq!(
                query.rate(&hit),
                Some(expected),
                "{h1} / {frontmatter_title}"
            );
        }
    }

    #[test]
    fn a_file_that_two_corpora_return_ranks_once_and_returns_twice() {
        let shared = || hit("shared", "/repo/wiki/shared.md", 1, 1);
        let next = hit("next", "/repo/docs/next.md", 1, 1);
        let roots = vec![
            root_signals("wiki", &[("shared", 9.0)], &[], vec![shared()]),
            root_signals(
                "docs",
                &[("shared", 9.0), ("next", 8.0)],
                &[],
                vec![shared(), next],
            ),
        ];

        let mut got = Vec::new();
        for hit in fuse_roots(roots, "distinctiveterm", None) {
            got.push((hit.chunk_id, hit.score));
        }

        let first = 2.0 / 60.0 + 0.35 / 60.0;
        assert_eq!(
            got,
            [
                ("shared".to_string(), first),
                ("shared".to_string(), first),
                ("next".to_string(), 2.0 / 61.0 + 0.35 / 61.0),
            ]
        );
    }

    #[test]
    fn different_revisions_of_one_chunk_do_not_share_exact_evidence() {
        let old = titled_hit("shared", "Operations", "queue depth");
        let current = titled_hit("shared", "Operations", "queue-depth");
        let stale = root_signals("wiki", &[("shared", 9.0)], &[], vec![old]);
        let mut fresh = root_signals("docs", &[], &[], vec![current]);
        fresh.exact.insert("shared".into(), ExactMatch::Whole);

        let ranked = fuse_roots(vec![stale, fresh], "queue-depth", Some("wiki"));
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].text, "queue-depth");
        assert_eq!(ranked[1].text, "queue depth");
        assert!(ranked[0].score > ranked[1].score);
        assert_eq!(ranked[0].chunk_id, "shared");
        assert_eq!(ranked[1].chunk_id, "shared");
    }

    #[test]
    fn a_page_name_counts_only_when_every_word_is_a_query_term() {
        let terms = split_terms("lantern cache testing");
        for (file, expected) in [
            ("/w/lantern-cache.md", 2),
            ("/w/12-Lantern_Caches.md", 2),
            ("/w/lantern/index.md", 1),
            ("/w/lantern-cache/README.md", 2),
            ("/w/lantern-cache-errors.md", 0),
            ("/w/lantern/notes.md", 0),
            ("/w/2026.md", 0),
        ] {
            assert_eq!(
                matched_name_terms(Path::new(file), &terms),
                expected,
                "{file}"
            );
        }
    }

    #[test]
    fn a_page_name_of_one_word_counts_only_for_a_short_query() {
        let page = Path::new("/w/lantern.md");

        assert_eq!(
            matched_name_terms(page, &split_terms("lantern cache testing")),
            1
        );
        assert_eq!(
            matched_name_terms(page, &split_terms("lantern cache testing errors")),
            0
        );
    }

    #[test]
    fn equal_term_counts_order_by_relevance_and_never_pass_a_higher_count() {
        let mut entries = Vec::new();
        for (chunk_id, count) in [("most", 2.0), ("early", 1.0), ("late", 1.0)] {
            entries.push(SignalEntry {
                chunk_id: chunk_id.to_string(),
                strength: Some(count),
            });
        }
        let scores = HashMap::from([("early".to_string(), 1.0), ("late".to_string(), 90.0)]);

        settle_ties_by_relevance(&mut entries, &scores);

        let mut order = Vec::new();
        for entry in &entries {
            order.push((entry.chunk_id.as_str(), entry.strength));
        }
        assert_eq!(
            order,
            [
                ("most", Some(2.0)),
                ("late", Some(1.0)),
                ("early", Some(1.0))
            ],
            "the count must stay comparable with the counts of other roots"
        );
    }

    #[test]
    fn an_equal_title_leads_without_other_evidence_and_a_whole_match_leads_it() {
        let exact = HashMap::from([
            ("heading".to_string(), ExactMatch::Partial),
            ("title".to_string(), ExactMatch::Title),
        ]);
        // The best score that the lists without exact evidence can give.
        let other = RankedList {
            weight: FTS_WEIGHT
                + VECTOR_WEIGHT
                + RIPGREP_WEIGHT
                + CONTAINS_WEIGHT
                + 0.5
                + 0.35
                + 0.35
                + FILE_NAME_WEIGHT,
            chunk_ids: vec!["body".into()],
        };
        let mut lists = exact_lists(&exact, &[]).to_vec();
        lists.push(other.clone());
        assert_eq!(fuse(&lists, RRF_K)[0].0, "title");

        let exact = HashMap::from([
            ("glossary".to_string(), ExactMatch::Whole),
            ("body".to_string(), ExactMatch::Title),
        ]);
        let mut lists = exact_lists(&exact, &[]).to_vec();
        lists.push(other);
        assert_eq!(fuse(&lists, RRF_K)[0].0, "glossary");
    }

    #[test]
    fn a_file_name_ranks_the_best_chunk_of_the_file_once() {
        let hits = pool(vec![
            hit("other", "/w/other.md", 1, 1),
            hit("one", "/w/lantern.md", 1, 1),
            hit("two", "/w/lantern.md", 2, 2),
            hit("both", "/w/lantern-cache.md", 1, 1),
        ]);
        let baseline = vec![
            ("other".into(), 4.0),
            ("one".into(), 3.0),
            ("two".into(), 2.0),
            ("both".into(), 1.0),
        ];

        assert_eq!(
            named_files(&hits, &split_terms("lantern cache"), &baseline),
            ["both", "one"]
        );
    }

    struct UnresolvedRgFixture {
        _root: tempfile::TempDir,
        corpus_key: CorpusKey,
        store: FakeFusionStore,
    }

    /// Builds `line_drops` pool files whose matching line is outside the
    /// lines of their chunk, as after an edit that the index has not seen.
    fn unresolved_rg_fixture(line_drops: usize) -> UnresolvedRgFixture {
        let root = tempfile::tempdir().expect("ripgrep fixture root");
        let corpus_key = CorpusKey {
            name: "fixtures".into(),
            canonical_root: root.path().canonicalize().expect("canonical fixture root"),
        };
        let mut candidates = vec![
            hit("first", "/outside/first.md", 1, 1),
            hit("second", "/outside/second.md", 1, 1),
        ];
        for index in 0..line_drops {
            let path = corpus_key
                .canonical_root
                .join(format!("match-{index:03}.md"));
            std::fs::write(&path, "distinctiveterm private matched text\n")
                .expect("write real ripgrep match");
            candidates.push(hit(
                &format!("range-{index}"),
                path.to_str().expect("UTF-8 fixture path"),
                2,
                3,
            ));
        }
        let store = FakeFusionStore {
            fts: vec!["first".into(), "second".into()],
            vector: vec!["second".into()],
            hits: pool(candidates),
        };
        UnresolvedRgFixture {
            _root: root,
            corpus_key,
            store,
        }
    }

    #[tokio::test]
    async fn unresolved_warning_reports_the_exact_drop_count() {
        for (line_drops, limit) in [(3, 10), (50, 10)] {
            let UnresolvedRgFixture {
                _root,
                corpus_key,
                store,
            } = unresolved_rg_fixture(line_drops);
            let result = search_fused(&store, &corpus_key, "distinctiveterm", &[], limit)
                .await
                .expect("search with unresolved real ripgrep hits");

            assert_eq!(result.hits.len(), 2);
            assert_eq!(result.hits[0].chunk_id, "second");
            assert_eq!(result.hits[0].score, 2.0 / 61.0 + 1.0 / 60.0 + 0.35 / 60.0);
            assert_eq!(result.hits[1].chunk_id, "first");
            assert_eq!(result.hits[1].score, 2.0 / 60.0 + 0.35 / 61.0);
            assert_eq!(result.warnings.len(), 1);
            assert_eq!(result.warnings[0].code, "ripgrep-unresolved");
            assert_eq!(
                result.warnings[0].message,
                format!(
                    "ripgrep signal produced {line_drops} hits but resolved to zero chunks in corpus root {}; dropped_file_not_in_pool=0, dropped_line_out_of_range={line_drops}, truncated=false",
                    corpus_key.canonical_root.display(),
                ),
            );
        }
    }

    struct CapturedEvent {
        level: tracing::Level,
        fields: std::collections::BTreeMap<String, String>,
    }

    /// Records every `hallouminate::search` event with its level and fields.
    #[derive(Clone)]
    struct SearchTraceCapture(std::sync::Arc<std::sync::Mutex<Vec<CapturedEvent>>>);

    impl SearchTraceCapture {
        /// Creates an empty capture and keeps an idle dispatcher registered for the process.
        ///
        /// With one live dispatcher, `tracing` caches the interest of a new callsite from the
        /// default dispatcher of the thread that registers it. A concurrent test thread without
        /// a subscriber then caches `Interest::never`, and the capture misses the event. The
        /// idle dispatcher keeps two dispatchers live, so `tracing` asks every live dispatcher.
        fn new() -> Self {
            static IDLE_DISPATCH: std::sync::OnceLock<tracing::Dispatch> =
                std::sync::OnceLock::new();
            IDLE_DISPATCH
                .get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new()));
            Self(std::sync::Arc::default())
        }

        fn events_at(
            &self,
            level: tracing::Level,
        ) -> Vec<std::collections::BTreeMap<String, String>> {
            let events = self.0.lock().expect("trace capture lock");
            let mut matching = Vec::new();
            for CapturedEvent {
                level: event_level,
                fields,
            } in events.iter()
            {
                if *event_level == level {
                    matching.push(fields.clone());
                }
            }
            matching
        }
    }

    struct FieldRecorder<'a>(&'a mut std::collections::BTreeMap<String, String>);

    impl tracing::field::Visit for FieldRecorder<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0
                .insert(field.name().to_string(), format!("{value:?}"));
        }
    }

    impl tracing::Subscriber for SearchTraceCapture {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let metadata = event.metadata();
            if metadata.target() != "hallouminate::search" {
                return;
            }
            let mut fields = std::collections::BTreeMap::new();
            event.record(&mut FieldRecorder(&mut fields));
            self.0
                .lock()
                .expect("trace capture lock")
                .push(CapturedEvent {
                    level: *metadata.level(),
                    fields,
                });
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// Files that sort first can use up the hits of the root pass. A pool
    /// file that sorts last must still get its ripgrep evidence.
    #[tokio::test]
    async fn files_outside_the_pool_do_not_take_ripgrep_evidence_from_pool_files() {
        let root = tempfile::tempdir().expect("ripgrep fixture root");
        let corpus_key = CorpusKey {
            name: "fixtures".into(),
            canonical_root: root.path().canonicalize().expect("canonical fixture root"),
        };
        for index in 0..100 {
            let path = corpus_key
                .canonical_root
                .join(format!("early-{index:03}.md"));
            std::fs::write(&path, "distinctiveterm\n").expect("write early file");
        }
        let late = corpus_key.canonical_root.join("zz-late.md");
        std::fs::write(&late, "distinctiveterm\n").expect("write late file");
        let store = FakeFusionStore {
            fts: vec!["late".into()],
            vector: Vec::new(),
            hits: pool(vec![hit(
                "late",
                late.to_str().expect("UTF-8 fixture path"),
                1,
                1,
            )]),
        };

        let result = search_fused(&store, &corpus_key, "distinctiveterm", &[], 10)
            .await
            .expect("search with many matching files outside the pool");

        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert_eq!(result.hits.len(), 1);
        assert_eq!(
            result.hits[0].score,
            2.0 / 60.0 + 0.5 / 60.0 + 0.35 / 60.0,
            "full-text, ripgrep and authored evidence"
        );
    }

    /// A cut root pass that reaches one early pool file still misses the pool
    /// files that sort last.
    #[tokio::test]
    async fn a_cut_root_pass_mostly_outside_the_pool_reads_the_pool_files() {
        let root = tempfile::tempdir().expect("ripgrep fixture root");
        let corpus_key = CorpusKey {
            name: "fixtures".into(),
            canonical_root: root.path().canonicalize().expect("canonical fixture root"),
        };
        for index in 0..100 {
            let path = corpus_key
                .canonical_root
                .join(format!("early-{index:03}.md"));
            std::fs::write(&path, "distinctiveterm\n").expect("write early file");
        }
        let late = corpus_key.canonical_root.join("zz-late.md");
        std::fs::write(&late, "distinctiveterm and otherterm\n").expect("write late file");
        let mut candidates = Vec::new();
        for (chunk_id, path) in [
            ("early", corpus_key.canonical_root.join("early-000.md")),
            ("late", late),
        ] {
            let path = path.to_str().expect("UTF-8 fixture path");
            candidates.push(hit(chunk_id, path, 1, 1));
        }
        let store = FakeFusionStore {
            fts: vec!["early".into(), "late".into()],
            vector: Vec::new(),
            hits: pool(candidates),
        };

        let signals = gather_signals(
            &store,
            &corpus_key,
            "distinctiveterm otherterm",
            &[],
            10,
            None,
        )
        .await
        .expect("signals of a large root");

        let mut ranked = Vec::new();
        for entry in &signals.rg {
            ranked.push(entry.chunk_id.as_str());
        }
        assert_eq!(ranked, ["late", "early"]);
    }

    #[test]
    fn a_failed_pool_pass_warns_and_yields_no_run_to_replace_the_root_pass() {
        let mut warnings = Vec::new();
        let failed = Err(crate::common::HallouminateError::Config(
            "rg exploded".to_string(),
        ));

        assert!(resolve_pool_run(Ok(failed), &corpus_key(), &mut warnings).is_none());
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, warning_codes::RIPGREP_FAILED);

        let completed = Ok(ripgrep::RipgrepRun {
            hits: Vec::new(),
            truncated: false,
            elapsed_ms: 1,
            unparseable: 0,
        });
        assert!(resolve_pool_run(Ok(completed), &corpus_key(), &mut warnings).is_some());
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn failed_ripgrep_pass_warns_with_the_corpus() {
        let UnresolvedRgFixture {
            _root,
            corpus_key,
            store: _store,
        } = unresolved_rg_fixture(0);
        let capture = SearchTraceCapture::new();
        let mut warnings = Vec::new();
        let failure = Err(crate::common::HallouminateError::Config(
            "rg exploded".to_string(),
        ));
        tracing::subscriber::with_default(capture.clone(), || {
            resolve_rg_run(Ok(failure), RIPGREP_TIMEOUT, &corpus_key, &mut warnings)
        });

        let warns = capture.events_at(tracing::Level::WARN);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert_eq!(warns[0].get("corpus").map(String::as_str), Some("fixtures"));
    }

    #[tokio::test]
    async fn timed_out_ripgrep_pass_warns_with_the_corpus() {
        let UnresolvedRgFixture {
            _root,
            corpus_key,
            store: _store,
        } = unresolved_rg_fixture(0);
        let capture = SearchTraceCapture::new();
        let mut warnings = Vec::new();
        let elapsed = tokio::time::timeout(
            std::time::Duration::ZERO,
            std::future::pending::<Result<ripgrep::RipgrepRun>>(),
        )
        .await
        .unwrap_err();
        tracing::subscriber::with_default(capture.clone(), || {
            resolve_rg_run(Err(elapsed), RIPGREP_TIMEOUT, &corpus_key, &mut warnings)
        });

        let warns = capture.events_at(tracing::Level::WARN);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert_eq!(warns[0].get("corpus").map(String::as_str), Some("fixtures"));
    }

    #[tokio::test]
    async fn line_out_of_range_drops_warn_with_the_corpus() {
        use tracing::instrument::WithSubscriber;

        let UnresolvedRgFixture {
            _root,
            corpus_key,
            store,
        } = unresolved_rg_fixture(3);
        let capture = SearchTraceCapture::new();
        search_fused(&store, &corpus_key, "distinctiveterm", &[], 10)
            .with_subscriber(capture.clone())
            .await
            .expect("search with out-of-range ripgrep hits");

        let warns = capture.events_at(tracing::Level::WARN);
        assert_eq!(warns.len(), 1, "{warns:?}");
        let warn = &warns[0];
        assert_eq!(
            warn.get("message").map(String::as_str),
            Some("ripgrep signal produced hits but resolved to zero chunks")
        );
        for (field, expected) in [
            ("corpus", "fixtures"),
            ("rg_hits", "3"),
            ("dropped_file_not_in_pool", "0"),
            ("dropped_line_out_of_range", "3"),
        ] {
            assert_eq!(
                warn.get(field).map(String::as_str),
                Some(expected),
                "{field}"
            );
        }
    }

    #[tokio::test]
    async fn resolved_or_absent_ripgrep_hits_do_not_warn() {
        for (contents, expected_score) in [
            ("distinctiveterm\n", 2.0 / 60.0 + 0.5 / 60.0 + 0.35 / 60.0),
            ("unrelated\n", 2.0 / 60.0 + 0.35 / 60.0),
        ] {
            let root = tempfile::tempdir().expect("ripgrep fixture root");
            let corpus_key = CorpusKey {
                name: "fixtures".into(),
                canonical_root: root.path().canonicalize().expect("canonical fixture root"),
            };
            let path = corpus_key.canonical_root.join("candidate.md");
            std::fs::write(&path, contents).expect("write real ripgrep candidate");
            let store = FakeFusionStore {
                fts: vec!["candidate".into()],
                vector: Vec::new(),
                hits: pool(vec![hit(
                    "candidate",
                    path.to_str().expect("UTF-8 fixture path"),
                    1,
                    1,
                )]),
            };
            let result = search_fused(&store, &corpus_key, "distinctiveterm", &[], 10)
                .await
                .expect("search with resolved or absent real ripgrep hits");

            assert!(result.warnings.is_empty());
            assert_eq!(result.hits.len(), 1);
            assert_eq!(result.hits[0].chunk_id, "candidate");
            assert_eq!(result.hits[0].score, expected_score);
        }
    }

    const TAGGED_PAGE: &str = "---\ntitle: Refunds\ntags: [distinctiveterm]\n---\n# Grain\n";

    /// Searches `files` for `distinctiveterm`. The pool holds one chunk, which
    /// covers only line 5 of the first file.
    async fn search_with_one_pooled_chunk(files: &[(&str, &str)]) -> FusedSearch {
        let root = tempfile::tempdir().expect("ripgrep fixture root");
        let corpus_key = CorpusKey {
            name: "fixtures".into(),
            canonical_root: root.path().canonicalize().expect("canonical fixture root"),
        };
        for (name, contents) in files {
            std::fs::write(corpus_key.canonical_root.join(name), contents).expect("write page");
        }
        let (pooled, _) = files[0];
        let path = corpus_key.canonical_root.join(pooled);
        let store = FakeFusionStore {
            fts: vec!["pooled".into()],
            vector: Vec::new(),
            hits: pool(vec![hit(
                "pooled",
                path.to_str().expect("UTF-8 fixture path"),
                5,
                5,
            )]),
        };
        search_fused(&store, &corpus_key, "distinctiveterm", &[], 10)
            .await
            .expect("search with real ripgrep hits")
    }

    #[tokio::test]
    async fn hits_only_in_frontmatter_do_not_warn() {
        for files in [
            &[("page.md", TAGGED_PAGE)][..],
            &[("page.md", TAGGED_PAGE), ("outside-pool.md", TAGGED_PAGE)],
        ] {
            let FusedSearch { hits, warnings } = search_with_one_pooled_chunk(files).await;

            assert!(warnings.is_empty(), "{files:?}: {warnings:?}");
            assert_eq!(hits.len(), 1);
            assert_eq!(
                hits[0].score,
                2.0 / 60.0 + 0.35 / 60.0,
                "a frontmatter line adds no ripgrep evidence"
            );
        }
    }

    #[tokio::test]
    async fn a_lost_hit_outside_frontmatter_still_warns() {
        for (case, files) in [
            (
                "a body line that no pooled chunk covers",
                &[(
                    "page.md",
                    "---\ntags: [distinctiveterm]\n---\n\n# Grain\n\ndistinctiveterm\n",
                )][..],
            ),
            (
                "a body line of a page outside the pool",
                &[
                    ("page.md", TAGGED_PAGE),
                    ("outside-pool.md", "# Other\n\ndistinctiveterm\n"),
                ],
            ),
            (
                "a fenced header in a format that keeps it as body text",
                &[("page.txt", TAGGED_PAGE)],
            ),
            (
                "a header that does not parse, so it is body text",
                &[("page.md", "---\ntags: [distinctiveterm\n---\n\n# Grain\n")],
            ),
        ] {
            let FusedSearch { hits, warnings } = search_with_one_pooled_chunk(files).await;

            assert_eq!(hits.len(), 1, "{case}");
            assert_eq!(warnings.len(), 1, "{case}: {warnings:?}");
            assert_eq!(warnings[0].code, "ripgrep-unresolved", "{case}");
        }
    }

    #[tokio::test]
    async fn a_header_over_the_read_limit_still_warns() {
        let limit = usize::try_from(MAX_FRONTMATTER_BYTES).expect("read limit");
        let padding = "x".repeat(limit);
        let page = format!("---\ntags: [distinctiveterm]\nnotes: {padding}\n---\n# Grain\n");

        let FusedSearch { hits, warnings } =
            search_with_one_pooled_chunk(&[("page.md", page.as_str())]).await;

        assert_eq!(hits.len(), 1);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].code, "ripgrep-unresolved");
    }

    #[tokio::test]
    async fn a_failed_ripgrep_pass_warns_the_caller_instead_of_ranking_silently() {
        // A Ground response that claims four-signal fusion while actually
        // ranked on fewer is the failure this warning exists to prevent: the
        // degradation is already logged, but logs do not reach the caller.
        // An unclosed glob class makes rg exit 2 on an existing root.
        let root = tempfile::tempdir().expect("tempdir");
        let corpus_key = CorpusKey {
            name: "fixtures".into(),
            canonical_root: root.path().to_path_buf(),
        };
        let path = root.path().join("a.md");
        std::fs::write(&path, "unrelated\n").expect("write candidate");
        let store = FakeFusionStore {
            fts: vec!["a".into()],
            vector: Vec::new(),
            hits: pool(vec![hit(
                "a",
                path.to_str().expect("UTF-8 fixture path"),
                1,
                1,
            )]),
        };

        let result = search_fused(
            &store,
            &corpus_key,
            "distinctiveterm",
            &["[".to_string()],
            10,
        )
        .await
        .expect("a failed ripgrep pass must degrade the ranking, not fail the query");

        assert_eq!(
            result
                .warnings
                .iter()
                .map(|w| w.code.as_str())
                .collect::<Vec<_>>(),
            vec!["ripgrep-failed"],
            "the caller must be told which signal dropped out"
        );
        assert_eq!(
            result.hits.len(),
            1,
            "ranking continues on the signals that did survive"
        );
    }

    #[tokio::test]
    async fn an_empty_pool_does_not_warn_about_an_unused_ripgrep_pass() {
        let root = tempfile::tempdir().expect("tempdir");
        let corpus_key = CorpusKey {
            name: "fixtures".into(),
            canonical_root: root.path().to_path_buf(),
        };
        let store = FakeFusionStore {
            fts: Vec::new(),
            vector: Vec::new(),
            hits: HashMap::new(),
        };

        // An unclosed glob class makes any ripgrep pass fail with a warning.
        let result = search_fused(
            &store,
            &corpus_key,
            "distinctiveterm",
            &["[".to_string()],
            10,
        )
        .await
        .expect("an empty pool must not fail the query");

        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert!(result.hits.is_empty());
    }

    #[tokio::test]
    async fn a_missing_root_skips_ripgrep_without_a_warning() {
        // A gitignored corpus root such as `.cheese` is absent from a fresh
        // worktree. It has nothing to grep, so it must not report a failure.
        let parent = tempfile::tempdir().expect("tempdir");
        let corpus_key = CorpusKey {
            name: "fixtures".into(),
            canonical_root: parent.path().join(".cheese"),
        };
        let store = FakeFusionStore {
            fts: vec!["a".into()],
            vector: Vec::new(),
            hits: pool(vec![hit_with_search_text("a", "unrelated")]),
        };

        let result = search_fused(&store, &corpus_key, "distinctiveterm", &[], 10)
            .await
            .expect("a missing root must not fail the query");

        assert!(
            result.warnings.is_empty(),
            "a missing root has nothing to grep: {:?}",
            result.warnings
        );
        assert_eq!(result.hits.len(), 1);
    }

    fn root_signals(
        corpus: &str,
        fts: &[(&str, f32)],
        vector: &[(&str, f32)],
        hits: Vec<SearchHit>,
    ) -> RootSignals {
        let mut fts_entries = Vec::new();
        for (chunk_id, score) in fts {
            fts_entries.push(SignalEntry {
                chunk_id: (*chunk_id).to_string(),
                strength: Some(*score),
            });
        }
        let mut vector_entries = Vec::new();
        for (chunk_id, distance) in vector {
            vector_entries.push(SignalEntry {
                chunk_id: (*chunk_id).to_string(),
                strength: Some(-distance),
            });
        }
        RootSignals {
            corpus: corpus.to_string(),
            fts: fts_entries,
            vector: vector_entries,
            hits: pool(hits),
            ..RootSignals::default()
        }
    }

    fn fused_ids(hits: &[SearchHit]) -> Vec<&str> {
        let mut ids = Vec::with_capacity(hits.len());
        for hit in hits {
            ids.push(hit.chunk_id.as_str());
        }
        ids
    }

    #[test]
    fn a_weak_root_leader_does_not_outrank_stronger_chunks_of_another_root() {
        // Per-root fusion gave every root's first chunk the top score, so
        // an irrelevant page that led a small foreign corpus outranked the
        // relevant pages of the local corpus.
        let local = root_signals(
            "local",
            &[("local-a", 9.0), ("local-b", 7.0)],
            &[("local-a", 0.20), ("local-b", 0.25)],
            vec![
                hit("local-a", "/repo/wiki/a.md", 1, 5),
                hit("local-b", "/repo/wiki/b.md", 1, 5),
            ],
        );
        let foreign = root_signals(
            "foreign",
            &[("foreign", 0.4)],
            &[("foreign", 0.90)],
            vec![hit("foreign", "/other/wiki/loudness.md", 1, 5)],
        );

        let fused = fuse_roots(vec![foreign, local], "watcher reconciliation", None);

        assert_eq!(fused_ids(&fused), vec!["local-a", "local-b", "foreign"]);
        assert!(fused[1].score > fused[2].score);
    }

    #[test]
    fn equal_evidence_ranks_the_priority_corpus_first() {
        let first = root_signals(
            "neighbor",
            &[("neighbor", 3.0)],
            &[("neighbor", 0.5)],
            vec![hit("neighbor", "/other/wiki/a.md", 1, 5)],
        );
        let second = root_signals(
            "local",
            &[("local", 3.0)],
            &[("local", 0.5)],
            vec![hit("local", "/repo/wiki/a.md", 1, 5)],
        );

        let fused = fuse_roots(vec![first, second], "term", Some("local"));

        assert_eq!(fused_ids(&fused), vec!["local", "neighbor"]);
    }

    #[test]
    fn roots_without_raw_scores_fuse_alone_with_equal_leaders() {
        let mut first = root_signals(
            "first",
            &[],
            &[],
            vec![
                hit("first-a", "/repo/wiki/a.md", 1, 5),
                hit("first-b", "/repo/wiki/b.md", 1, 5),
            ],
        );
        first.fts = vec![
            SignalEntry {
                chunk_id: "first-a".into(),
                strength: None,
            },
            SignalEntry {
                chunk_id: "first-b".into(),
                strength: None,
            },
        ];
        let second = root_signals(
            "second",
            &[("second-a", 100.0)],
            &[],
            vec![hit("second-a", "/other/wiki/a.md", 1, 5)],
        );

        let fused = fuse_roots(vec![first, second], "term", None);

        assert_eq!(fused_ids(&fused), vec!["first-a", "first-b", "second-a"]);
        assert!((fused[0].score - fused[2].score).abs() < 1e-9);
    }

    #[test]
    fn the_same_chunk_id_in_two_roots_stays_two_hits() {
        let first = root_signals(
            "first",
            &[("shared", 2.0)],
            &[],
            vec![hit("shared", "/repo/wiki/a.md", 1, 5)],
        );
        let second = root_signals(
            "second",
            &[("shared", 1.0)],
            &[],
            vec![hit("shared", "/repo/wiki/a.md", 1, 5)],
        );

        let fused = fuse_roots(vec![first, second], "term", None);

        assert_eq!(fused.len(), 2);
    }

    struct FakeMembershipStore {
        indexed: Option<HashSet<FileRef>>,
    }

    fn file_ref(path: &str) -> FileRef {
        FileRef::new(PathBuf::from(path))
    }

    #[async_trait]
    impl ChunkRetrieval for FakeMembershipStore {
        async fn retrieve_signals(
            &self,
            _corpus_key: &CorpusKey,
            _query: &str,
            _limit: usize,
        ) -> Result<SignalLists> {
            Ok(SignalLists {
                fts: Vec::new(),
                vector: Vec::new(),
                fts_scores: HashMap::new(),
                vector_distances: HashMap::new(),
                hits: HashMap::new(),
            })
        }

        async fn retrieve_phrase(
            &self,
            _corpus_key: &CorpusKey,
            _phrase: &str,
            _limit: usize,
        ) -> Result<Vec<SearchHit>> {
            Ok(Vec::new())
        }

        async fn indexed_file_refs(
            &self,
            _corpus_key: &CorpusKey,
        ) -> Result<Option<HashSet<FileRef>>> {
            Ok(self.indexed.clone())
        }
    }

    fn fixture_root() -> (tempfile::TempDir, CorpusKey) {
        let dir = tempfile::tempdir().expect("root");
        let canonical_root = crate::common::canonicalize_or_passthrough(dir.path()).into_path_buf();
        let corpus_key = CorpusKey {
            name: "fixtures".into(),
            canonical_root,
        };
        (dir, corpus_key)
    }

    fn write_lines(path: &Path, lines: &[&str]) -> String {
        std::fs::write(path, lines.join("\n")).expect("write fixture file");
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn search_fused_leaves_unindexed_files_to_the_fallback_pass() {
        let (_dir, corpus_key) = fixture_root();
        write_lines(&corpus_key.canonical_root.join("cold.md"), &["zebrafish"]);
        let store = FakeMembershipStore {
            indexed: Some(HashSet::new()),
        };

        let result = search_fused(&store, &corpus_key, "zebrafish", &[], 10)
            .await
            .expect("search");

        assert!(result.hits.is_empty());
        assert!(result.warnings.is_empty());
    }

    #[tokio::test]
    async fn lexical_fallback_returns_line_window_for_unindexed_file() {
        let (_dir, corpus_key) = fixture_root();
        let file = write_lines(
            &corpus_key.canonical_root.join("cold.md"),
            &[
                "l1",
                "l2",
                "l3",
                "l4",
                "l5",
                "zebrafish here",
                "l7",
                "l8",
                "l9",
                "l10",
                "l11",
            ],
        );
        let store = FakeMembershipStore {
            indexed: Some(HashSet::new()),
        };
        let eligible = HashSet::from([file_ref(&file)]);

        let result = lexical_fallback_search(
            &corpus_key,
            "zebrafish",
            &eligible,
            store.indexed.as_ref(),
            10,
        )
        .await;

        assert_eq!(result.hits.len(), 1);
        let hit = &result.hits[0];
        assert_eq!(hit.file_ref, file);
        assert_eq!((hit.line_start, hit.line_end), (3, 9));
        assert!(hit.text.contains("zebrafish here"));
        assert!(!hit.text.contains("l2") && !hit.text.contains("l10"));
        let codes: Vec<&str> = result.warnings.iter().map(|w| w.code.as_str()).collect();
        assert_eq!(codes, vec!["lexical-fallback"]);
    }

    #[test]
    fn unindexed_candidates_is_empty_when_the_index_covers_every_file() {
        let eligible = HashSet::from([file_ref("a.md"), file_ref("b.md")]);
        let indexed = eligible.clone();

        let (candidates, dropped) = unindexed_candidates(&eligible, &indexed);

        assert!(candidates.is_empty());
        assert_eq!(dropped, 0);
    }

    #[test]
    fn unindexed_candidates_reports_files_past_the_cap() {
        let mut eligible = HashSet::new();
        for index in 0..FALLBACK_MAX_FILES + 5 {
            eligible.insert(file_ref(&format!("f{index:05}.md")));
        }

        let (candidates, dropped) = unindexed_candidates(&eligible, &HashSet::new());

        assert_eq!(candidates.len(), FALLBACK_MAX_FILES);
        assert_eq!(dropped, 5);
        assert_eq!(candidates[0], file_ref("f00000.md"));
    }

    #[tokio::test]
    async fn lexical_fallback_warns_when_the_file_cap_drops_files() {
        let (_dir, corpus_key) = fixture_root();
        let root = &corpus_key.canonical_root;
        let hit_file = write_lines(&root.join("f00000.md"), &["zebrafish here"]);
        let mut eligible = HashSet::from([file_ref(&hit_file)]);
        for index in 1..FALLBACK_MAX_FILES + 3 {
            eligible.insert(FileRef::new(root.join(format!("f{index:05}.md"))));
        }
        let store = FakeMembershipStore {
            indexed: Some(HashSet::new()),
        };

        let result = lexical_fallback_search(
            &corpus_key,
            "zebrafish",
            &eligible,
            store.indexed.as_ref(),
            10,
        )
        .await;

        let codes: Vec<&str> = result.warnings.iter().map(|w| w.code.as_str()).collect();
        assert!(
            codes.contains(&"lexical-fallback-truncated"),
            "codes: {codes:?}"
        );
        let truncated = result
            .warnings
            .iter()
            .find(|w| w.code == "lexical-fallback-truncated")
            .expect("truncated warning");
        assert!(truncated.message.starts_with("3 unindexed file(s)"));
    }

    #[tokio::test]
    async fn lexical_fallback_skips_indexed_and_ineligible_files() {
        let (_dir, corpus_key) = fixture_root();
        let root = &corpus_key.canonical_root;
        let indexed = write_lines(&root.join("indexed.md"), &["zebrafish indexed"]);
        let cold = write_lines(&root.join("cold.md"), &["zebrafish cold"]);
        // On disk and matching, but the indexer scan does not select it
        // (excluded by pattern or owned by a nested root).
        write_lines(&root.join("excluded.md"), &["zebrafish excluded"]);
        let store = FakeMembershipStore {
            indexed: Some(HashSet::from([file_ref(&indexed)])),
        };
        let eligible = HashSet::from([file_ref(&indexed), file_ref(&cold)]);

        let result = lexical_fallback_search(
            &corpus_key,
            "zebrafish",
            &eligible,
            store.indexed.as_ref(),
            10,
        )
        .await;

        let files: Vec<&str> = result.hits.iter().map(|h| h.file_ref.as_str()).collect();
        assert_eq!(files, vec![cold.as_str()]);
    }

    #[tokio::test]
    async fn lexical_fallback_reaches_unindexed_file_behind_many_indexed_matches() {
        let (_dir, corpus_key) = fixture_root();
        let root = &corpus_key.canonical_root;
        let mut eligible = HashSet::new();
        let mut indexed = HashSet::new();
        for number in 0..30 {
            let file = write_lines(
                &root.join(format!("a{number:02}.md")),
                &["zebrafish indexed"],
            );
            indexed.insert(file_ref(&file));
            eligible.insert(file_ref(&file));
        }
        let cold = write_lines(&root.join("zz-cold.md"), &["zebrafish cold"]);
        eligible.insert(file_ref(&cold));
        let store = FakeMembershipStore {
            indexed: Some(indexed),
        };

        let result = lexical_fallback_search(
            &corpus_key,
            "zebrafish",
            &eligible,
            store.indexed.as_ref(),
            3,
        )
        .await;

        let files: Vec<&str> = result.hits.iter().map(|h| h.file_ref.as_str()).collect();
        assert_eq!(files, vec![cold.as_str()]);
    }

    #[tokio::test]
    async fn lexical_fallback_is_off_when_membership_is_unknown() {
        let (_dir, corpus_key) = fixture_root();
        let cold = write_lines(
            &corpus_key.canonical_root.join("cold.md"),
            &["zebrafish cold"],
        );
        let store = FakeMembershipStore { indexed: None };
        let eligible = HashSet::from([file_ref(&cold)]);

        let result = lexical_fallback_search(
            &corpus_key,
            "zebrafish",
            &eligible,
            store.indexed.as_ref(),
            10,
        )
        .await;

        assert!(result.hits.is_empty());
        assert!(result.warnings.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lexical_fallback_drops_a_candidate_swapped_for_an_outside_symlink() {
        let (_dir, corpus_key) = fixture_root();
        let outside = tempfile::tempdir().expect("outside dir");
        let secret = write_lines(&outside.path().join("secret.md"), &["zebrafish secret"]);
        let swapped = corpus_key.canonical_root.join("cold.md");
        std::os::unix::fs::symlink(&secret, &swapped).expect("swap candidate for symlink");
        let eligible = HashSet::from([FileRef::new(swapped)]);
        let indexed = HashSet::new();

        let result =
            lexical_fallback_search(&corpus_key, "zebrafish", &eligible, Some(&indexed), 10).await;

        assert!(
            result.hits.is_empty(),
            "a symlink swapped in after the scan must not leak outside text: {:?}",
            result.hits
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lexical_fallback_drops_a_candidate_whose_parent_dir_became_a_symlink() {
        let (_dir, corpus_key) = fixture_root();
        let outside = tempfile::tempdir().expect("outside dir");
        write_lines(&outside.path().join("secret.md"), &["zebrafish secret"]);
        let swapped_dir = corpus_key.canonical_root.join("docs");
        std::os::unix::fs::symlink(outside.path(), &swapped_dir).expect("swap parent for symlink");
        let eligible = HashSet::from([FileRef::new(swapped_dir.join("secret.md"))]);
        let indexed = HashSet::new();

        let result =
            lexical_fallback_search(&corpus_key, "zebrafish", &eligible, Some(&indexed), 10).await;

        assert!(
            result.hits.is_empty(),
            "a parent symlink must not leak outside text: {:?}",
            result.hits
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lexical_fallback_does_not_create_a_missing_parent_directory() {
        let (_dir, corpus_key) = fixture_root();
        let ghost = corpus_key.canonical_root.join("ghost");
        let eligible = HashSet::from([FileRef::new(ghost.join("cold.md"))]);
        let indexed = HashSet::new();

        let result =
            lexical_fallback_search(&corpus_key, "zebrafish", &eligible, Some(&indexed), 10).await;

        assert!(result.hits.is_empty());
        assert!(!ghost.exists(), "the fallback must not create directories");
    }

    #[test]
    fn rank_after_scores_every_fallback_hit_below_every_fused_hit() {
        let fused = |score: f32| SearchHit {
            score,
            ..hit("f", "/repo/wiki/f.md", 1, 2)
        };
        for fused_scores in [vec![0.04, 0.02], vec![3.5, -1.0], vec![-4.0]] {
            let fused_hits: Vec<SearchHit> = fused_scores.iter().map(|s| fused(*s)).collect();
            let mut fallback = vec![hit("a", "/repo/a.md", 1, 2), hit("b", "/repo/b.md", 1, 2)];

            rank_after(&mut fallback, &fused_hits);

            let lowest = fused_scores.iter().copied().fold(f32::INFINITY, f32::min);
            assert!(fallback[0].score < lowest, "{fused_scores:?}");
            assert!(fallback[1].score < fallback[0].score, "{fused_scores:?}");
        }
    }
}
