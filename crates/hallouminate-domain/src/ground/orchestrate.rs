use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, Instant};

use futures_util::{StreamExt, TryStreamExt};

use crate::common::{CorpusConfig, CorpusKey, HallouminateError, Result};
use crate::corpus::{ScannedFile, scan};
use crate::footnotes::FootnoteMode;
use crate::indexer::SearchHit;
use crate::search::RootIndex;
use crate::search::phrase::search_phrase_in;
use crate::search::{
    ChunkRetrieval, Crossencoder, FusedSearch, MAX_PHRASE_SCAN_ROWS, RootSignals, fuse_roots,
    gather_signals, lexical_fallback_search, rank_after,
};

use super::bucket::{Rollup, normalize_scores, roll_up};
use super::inventory::{
    IndexedFiles, Inventory, RootInventory, assemble_inventory, list_root_indexes,
};
use super::types::{
    DocChunk, DocFile, GroundGroupBy, GroundMatch, GroundOutput, GroundResponse, RankedFile, Stats,
    Warning,
};
use super::warning_codes;

/// Maximum number of files a counts response lists. Counts output has no
/// `top_files` cap, so this bound keeps the response inside the IPC frame.
pub const MAX_COUNTS_FILES: usize = 2_000;

/// Why one bounded crossencoder attempt kept fusion order.
#[derive(Debug, PartialEq, Eq)]
enum RerankFallback {
    Timeout,
    Unavailable,
}

/// Run reranking on a blocking-pool thread within `timeout`.
/// Construction, admission, and native execution share this deadline.
/// Returns the hits plus `Some(reason)` when fusion order was kept.
async fn rerank_with_timeout(
    mut crossencoder: Box<dyn Crossencoder>,
    query: String,
    hits: Vec<SearchHit>,
    timeout: Duration,
) -> (Vec<SearchHit>, Option<RerankFallback>) {
    let fallback = hits.clone();
    let query_len = query.len();
    let handle = tokio::task::spawn_blocking(move || {
        let mut hits = hits;
        crossencoder.rerank(&query, &mut hits)?;
        Ok::<Vec<SearchHit>, HallouminateError>(hits)
    });
    let reason = match tokio::time::timeout(timeout, handle).await {
        Ok(Ok(Ok(reranked))) => return (reranked, None),
        Ok(Ok(Err(error))) => {
            tracing::warn!(
                error = %error,
                "crossencoder rerank unavailable; falling back to fusion order",
            );
            RerankFallback::Unavailable
        }
        Ok(Err(join_err)) => {
            let cause = if join_err.is_panic() {
                "panicked"
            } else {
                "was cancelled"
            };
            tracing::warn!(
                error = %join_err,
                cause,
                "crossencoder task failed; falling back to fusion order",
            );
            RerankFallback::Unavailable
        }
        Err(_elapsed) => {
            tracing::warn!(
                timeout_ms = timeout.as_millis() as u64,
                query_len,
                "crossencoder rerank timed out; falling back to fusion order"
            );
            RerankFallback::Timeout
        }
    };
    (fallback, Some(reason))
}
/// Strip the first matching corpus root prefix from `abs_path`, returning
/// a corpus-relative path string accepted by `safe_relative_path`.
/// Returns `None` when no root is a prefix (e.g. symlinked or global corpora).
fn relative_path_for(abs_path: &str, corpus_roots: &[String]) -> Option<String> {
    for root in corpus_roots {
        let Ok(relative) = std::path::Path::new(abs_path).strip_prefix(root) else {
            continue;
        };
        if !relative.as_os_str().is_empty() {
            return Some(
                relative
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/"),
            );
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroundOpts {
    pub top_files: usize,
    pub chunks_per_file: usize,
    pub limit: usize,
    /// Bound on the crossencoder rerank step (#139), configurable via
    /// `[search].rerank_timeout_ms`. See `rerank_with_timeout` for why a
    /// real OS-thread boundary (not a bare `tokio::time::timeout`) is
    /// required to preempt the synchronous crossencoder.
    pub rerank_timeout: Duration,
    pub footnote_mode: FootnoteMode,
    /// Retrieval mode. [`GroundMatch::Phrase`] skips fusion and reranking.
    pub match_mode: GroundMatch,
    /// Unit returned within each file. [`GroundGroupBy::Page`] returns one
    /// entry per PDF page, and `chunks_per_file` then caps pages.
    pub group_by: GroundGroupBy,
    /// Response shape. [`GroundOutput::Counts`] ignores `top_files`,
    /// `chunks_per_file`, and `limit`, lists at most [`MAX_COUNTS_FILES`]
    /// files with a `counts-truncated` warning, and needs
    /// [`GroundMatch::Phrase`]. [`GroundOutput::Paths`] ignores
    /// `chunks_per_file` and `group_by` and keeps only the best chunk of
    /// each file in `docs`; the caller then calls [`into_paths`] (after any
    /// stale marking) to build the ranked `files` list.
    pub output: GroundOutput,
}

impl Default for GroundOpts {
    fn default() -> Self {
        Self {
            top_files: 5,
            chunks_per_file: 2,
            limit: 50,
            rerank_timeout: Duration::from_secs(2),
            footnote_mode: FootnoteMode::Include,
            match_mode: GroundMatch::Ranked,
            group_by: GroundGroupBy::Chunk,
            output: GroundOutput::Hits,
        }
    }
}

/// Reason a `ground` request shape is rejected before retrieval.
///
/// # Examples
///
/// ```
/// use hallouminate_domain::ground::{GroundMatch, GroundOutput, GroundShapeError, validate_shape};
/// let error = validate_shape(GroundMatch::Ranked, GroundOutput::Counts).unwrap_err();
/// assert_eq!(error, GroundShapeError::CountsNeedPhrase);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GroundShapeError {
    /// Counts need every match, and only phrase mode retrieves every match.
    #[error(
        "output \"counts\" requires match \"phrase\"; ranked retrieval returns a bounded candidate pool, so its counts are not complete"
    )]
    CountsNeedPhrase,
}

/// Checks that `output` is valid for `match_mode`.
///
/// # Examples
///
/// ```
/// use hallouminate_domain::ground::{GroundMatch, GroundOutput, GroundShapeError, validate_shape};
/// assert_eq!(validate_shape(GroundMatch::Phrase, GroundOutput::Counts), Ok(()));
/// assert_eq!(
///     validate_shape(GroundMatch::Ranked, GroundOutput::Counts),
///     Err(GroundShapeError::CountsNeedPhrase)
/// );
/// ```
///
/// # Errors
///
/// Returns [`GroundShapeError::CountsNeedPhrase`] for counts output in
/// ranked mode.
pub fn validate_shape(
    match_mode: GroundMatch,
    output: GroundOutput,
) -> std::result::Result<(), GroundShapeError> {
    match (match_mode, output) {
        (GroundMatch::Ranked, GroundOutput::Counts) => Err(GroundShapeError::CountsNeedPhrase),
        (GroundMatch::Ranked | GroundMatch::Phrase, GroundOutput::Hits | GroundOutput::Paths)
        | (GroundMatch::Phrase, GroundOutput::Counts) => Ok(()),
    }
}

pub async fn ground(
    query: &str,
    corpus: &CorpusConfig,
    store: &dyn ChunkRetrieval,
    crossencoder: Option<Box<dyn Crossencoder>>,
    opts: GroundOpts,
) -> Result<GroundResponse> {
    ground_union(
        query,
        std::slice::from_ref(corpus),
        store,
        crossencoder,
        opts,
        None,
    )
    .await
}

/// One corpus root's search result: the unfused signal lists plus the
/// lexical fallback hits, which stay out of the rerank pool and rank after
/// every fused hit.
struct CorpusSearch {
    signals: RootSignals,
    fallback: Vec<SearchHit>,
}

/// Lists each root's indexed files once, then scans each corpus once.
///
/// The scan applies the include, exclude, gitignore, and nested-root rules,
/// so the fallback admits only files the indexer would index. A corpus that
/// cannot be scanned adds no eligible files. A corpus whose store cannot
/// list its indexed files is not scanned, because it gets no fallback.
async fn scan_inventory(corpora: &[CorpusConfig], store: &dyn ChunkRetrieval) -> Inventory {
    let mut listed: Vec<(&CorpusConfig, Vec<(CorpusKey, IndexedFiles)>)> =
        Vec::with_capacity(corpora.len());
    for corpus in corpora {
        listed.push((corpus, list_root_indexes(corpus, store).await));
    }
    let mut scans = Vec::new();
    for (corpus, roots) in &listed {
        let mut has_known_root = false;
        for (_, indexed) in roots {
            match indexed {
                IndexedFiles::Known(_) => has_known_root = true,
                IndexedFiles::Unknown | IndexedFiles::ListingFailed(_) => {}
            }
        }
        if !has_known_root {
            continue;
        }
        let corpus = (*corpus).clone();
        scans.push(async move {
            let scanned = tokio::task::spawn_blocking(move || scan(&corpus)).await;
            match scanned {
                Ok(Ok(files)) => files,
                Ok(Err(error)) => {
                    tracing::debug!(err = %error, "lexical fallback skipped: corpus scan failed");
                    Vec::new()
                }
                Err(error) => {
                    tracing::warn!(err = %error, "lexical fallback skipped: corpus scan task failed");
                    Vec::new()
                }
            }
        });
    }
    let scanned: Vec<Vec<ScannedFile>> = futures_util::stream::iter(scans)
        .buffered(MAX_CONCURRENT_CORPUS_SEARCHES)
        .collect()
        .await;
    let mut files = Vec::new();
    for corpus_files in scanned {
        files.extend(corpus_files);
    }
    let mut roots = Vec::new();
    for (_, corpus_roots) in listed {
        roots.extend(corpus_roots);
    }
    let mut inventory = Inventory::new();
    inventory.extend(assemble_inventory(roots, &files));
    inventory
}

/// Searches one root: the signal lists, then the lexical fallback over the
/// root's unindexed files. A failed indexed-file listing degrades to no
/// fallback plus a `lexical-fallback-failed` warning.
async fn search_root_ranked(
    query: &str,
    corpus: &CorpusConfig,
    corpus_key: &CorpusKey,
    store: &dyn ChunkRetrieval,
    limit: usize,
    root: RootInventory,
) -> Result<CorpusSearch> {
    let RootInventory { eligible, indexed } = root;
    let mut listing_warning = None;
    let (indexed, handle) = match &indexed {
        IndexedFiles::Known(RootIndex { files, handle }) => (Some(files.as_ref()), handle.as_ref()),
        IndexedFiles::Unknown => (None, None),
        IndexedFiles::ListingFailed(reason) => {
            tracing::warn!(err = %reason, "lexical fallback skipped: indexed file listing failed");
            listing_warning = Some(Warning {
                code: warning_codes::LEXICAL_FALLBACK_FAILED.to_string(),
                message: format!(
                    "could not list indexed files in corpus root {} ({reason}); skipping the lexical fallback",
                    corpus_key.canonical_root.display()
                ),
            });
            (None, None)
        }
    };
    let mut signals = gather_signals(
        store,
        corpus_key,
        query,
        &corpus.globs,
        limit,
        indexed,
        handle,
    )
    .await?;
    signals.warnings.extend(listing_warning);
    let lexical = lexical_fallback_search(corpus_key, query, &eligible, indexed, limit).await;
    if let Some(unpooled) = &signals.unpooled_files {
        let mut covered = HashSet::new();
        for hit in &lexical.hits {
            covered.insert(hit.file_ref.as_str());
        }
        let mut resolved = true;
        for file in unpooled {
            if !covered.contains(file.as_str()) {
                resolved = false;
            }
        }
        if resolved {
            signals
                .warnings
                .retain(|warning| warning.code != "ripgrep-unresolved");
        }
    }
    signals.warnings.extend(lexical.warnings);
    Ok(CorpusSearch {
        signals,
        fallback: lexical.hits,
    })
}

/// Cap on concurrent per-root searches fanned out by `ground_union`. Each
/// root spawns a real `rg` subprocess (forced single-threaded by
/// `--sort path`) plus a LanceDB scan, so an unbounded fan-out over a large
/// global corpus set launches one `rg` process and one LanceDB scan per
/// root simultaneously (regression from 96a2f23). 6 keeps several roots'
/// worth of subprocess + IO-bound work in flight without saturating the
/// process/file-descriptor budget on a modest host.
const MAX_CONCURRENT_CORPUS_SEARCHES: usize = 6;

/// Ordering for the rollup truncation: score descending, then — when a
/// `priority_corpus` guard is active — files in that corpus before files
/// from any other, then path for full determinism.
fn rollup_order(
    priority_corpus: Option<&str>,
    a: &(String, DocFile),
    b: &(String, DocFile),
) -> std::cmp::Ordering {
    b.1.score
        .partial_cmp(&a.1.score)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| match priority_corpus {
            Some(p) => (b.1.corpus == p).cmp(&(a.1.corpus == p)),
            None => std::cmp::Ordering::Equal,
        })
        .then_with(|| a.0.cmp(&b.0))
}

/// Fans one query across every effective corpus root and ranks the roots'
/// signals as one fusion, so a root's best chunk outranks another root's
/// chunks only on the evidence.
///
/// `priority_corpus`, when `Some`, names the corpus whose docs get ranking
/// priority in the final `top_files` rollup (#425): equal-score ties favor
/// it, and up to `RESERVED_LOCAL_SLOTS` of its docs survive the cut even when
/// their global score falls outside it. Counts output applies the same
/// reserve to its `MAX_COUNTS_FILES` cut and ranks files by matched chunks.
/// `None` (the single-corpus `ground` wrapper, and an above-all-repos union
/// ground) leaves ranking exactly as before.
///
/// # Errors
///
/// Returns an error when the request shape is invalid (see
/// [`validate_shape`]) or when retrieval or rollup fails.
pub async fn ground_union(
    query: &str,
    corpora: &[CorpusConfig],
    store: &dyn ChunkRetrieval,
    crossencoder: Option<Box<dyn Crossencoder>>,
    opts: GroundOpts,
    priority_corpus: Option<&str>,
) -> Result<GroundResponse> {
    let inventory = match opts.match_mode {
        GroundMatch::Ranked => scan_inventory(corpora, store).await,
        GroundMatch::Phrase => Inventory::new(),
    };
    ground_union_inventoried(
        query,
        corpora,
        store,
        crossencoder,
        opts,
        priority_corpus,
        &inventory,
    )
    .await
}

/// [`ground_union`] with each root's eligible and indexed file sets supplied
/// by the caller, so the caller walks and lists each root once per request.
///
/// A root missing from `inventory` gets no lexical fallback.
///
/// # Errors
///
/// Returns an error when the request shape is invalid (see
/// [`validate_shape`]) or when retrieval or rollup fails.
pub async fn ground_union_inventoried(
    query: &str,
    corpora: &[CorpusConfig],
    store: &dyn ChunkRetrieval,
    crossencoder: Option<Box<dyn Crossencoder>>,
    opts: GroundOpts,
    priority_corpus: Option<&str>,
    inventory: &Inventory,
) -> Result<GroundResponse> {
    validate_shape(opts.match_mode, opts.output)
        .map_err(|error| HallouminateError::Search(error.to_string()))?;
    let started = Instant::now();
    let limit = match opts.output {
        GroundOutput::Hits | GroundOutput::Paths => opts.limit,
        GroundOutput::Counts => MAX_PHRASE_SCAN_ROWS,
    };
    let mut corpus_keys: Vec<(CorpusKey, &CorpusConfig)> = Vec::new();
    for corpus in corpora {
        for corpus_key in corpus.corpus_keys() {
            corpus_keys.push((corpus_key, corpus));
        }
    }
    let mut warnings = Vec::new();
    let mut hits: Vec<SearchHit> = Vec::new();
    let mut fallback_hits: Vec<SearchHit> = Vec::new();
    let mut fallback_files: BTreeSet<(CorpusKey, String)> = BTreeSet::new();
    // The futures are collected eagerly because a lazy `Map` stream infers a
    // closure type that is not general enough once the daemon spawns this
    // future. `buffered` keeps per-root order, which warning order relies on.
    match opts.match_mode {
        GroundMatch::Ranked => {
            let search = crate::oplog::stage("search");
            let mut searches = Vec::with_capacity(corpus_keys.len());
            for (corpus_key, corpus) in &corpus_keys {
                let root = inventory.get(corpus_key).cloned().unwrap_or_default();
                searches.push(search_root_ranked(
                    query, corpus, corpus_key, store, limit, root,
                ));
            }
            let searched: Vec<CorpusSearch> = futures_util::stream::iter(searches)
                .buffered(MAX_CONCURRENT_CORPUS_SEARCHES)
                .try_collect()
                .await?;
            let mut roots = Vec::with_capacity(searched.len());
            for CorpusSearch {
                mut signals,
                fallback,
            } in searched
            {
                warnings.append(&mut signals.warnings);
                for hit in &fallback {
                    fallback_files.insert((hit.corpus_key.clone(), hit.file_ref.clone()));
                }
                fallback_hits.extend(fallback);
                roots.push(signals);
            }
            drop(search);
            let fuse = crate::oplog::stage("fuse");
            hits = fuse_roots(roots, query, priority_corpus);
            drop(fuse);
        }
        GroundMatch::Phrase => {
            let _search = crate::oplog::stage("search");
            let mut searches = Vec::with_capacity(corpus_keys.len());
            for (corpus_key, _) in &corpus_keys {
                let handle = inventory.get(corpus_key).and_then(RootInventory::handle);
                searches.push(search_phrase_in(store, corpus_key, query, limit, handle));
            }
            let phrased: Vec<FusedSearch> = futures_util::stream::iter(searches)
                .buffered(MAX_CONCURRENT_CORPUS_SEARCHES)
                .try_collect()
                .await?;
            for fused in phrased {
                hits.extend(fused.hits);
                warnings.extend(fused.warnings);
            }
        }
    }
    let stats = Stats {
        hits: hits.len() + fallback_hits.len(),
    };

    let crossencoder = match opts.match_mode {
        GroundMatch::Ranked => crossencoder,
        GroundMatch::Phrase => None,
    };
    if let Some(rerank) = crossencoder
        && !hits.is_empty()
    {
        let _rerank = crate::oplog::stage("rerank");
        let (reranked, fallback) =
            rerank_with_timeout(rerank, query.to_string(), hits, opts.rerank_timeout).await;
        hits = reranked;
        match fallback {
            None => {
                let z_scores = normalize_scores(&hits);
                for (hit, z_score) in hits.iter_mut().zip(z_scores) {
                    hit.z_score = z_score;
                }
            }
            Some(RerankFallback::Timeout) => warnings.push(Warning {
                code: warning_codes::RERANK_TIMEOUT.to_string(),
                message: format!(
                    "crossencoder rerank timed out after {} ms; falling back to fusion order",
                    opts.rerank_timeout.as_millis()
                ),
            }),
            Some(RerankFallback::Unavailable) => warnings.push(Warning {
                code: warning_codes::CROSSENCODER_UNAVAILABLE.to_string(),
                message: "crossencoder rerank unavailable; falling back to fusion order"
                    .to_string(),
            }),
        }
    }

    let _render = crate::oplog::stage("render");
    rank_after(&mut fallback_hits, &hits);
    hits.extend(fallback_hits);

    let mut by_key: BTreeMap<CorpusKey, Vec<SearchHit>> = BTreeMap::new();
    for hit in hits {
        by_key.entry(hit.corpus_key.clone()).or_default().push(hit);
    }

    let chunks_per_file = match opts.output {
        GroundOutput::Hits | GroundOutput::Counts => opts.chunks_per_file,
        GroundOutput::Paths => 1,
    };
    let rollup = Rollup {
        chunks_per_file,
        footnote_mode: opts.footnote_mode,
        match_mode: opts.match_mode,
        group_by: opts.group_by,
        output: opts.output,
    };
    let mut docs: BTreeMap<String, DocFile> = BTreeMap::new();
    let mut fallback_docs: HashSet<String> = HashSet::new();
    for (corpus_key, corpus_hits) in by_key {
        let mut built = roll_up(&corpus_hits, usize::MAX, rollup)?;
        let root = corpus_key.canonical_root.to_string_lossy().into_owned();
        for (absolute_path, doc) in built.iter_mut() {
            doc.corpus = corpus_key.name.clone();
            doc.path = relative_path_for(absolute_path, std::slice::from_ref(&root));
            for chunk in &mut doc.chunks {
                chunk.provenance.corpus = corpus_key.name.clone();
            }
        }
        for (path, doc) in built {
            let is_fallback = fallback_files.contains(&(corpus_key.clone(), path.clone()));
            let doc_key = if docs.contains_key(&path) {
                format!("{path} [{}]", corpus_key.name)
            } else {
                path
            };
            if is_fallback {
                fallback_docs.insert(doc_key.clone());
            }
            docs.insert(doc_key, doc);
        }
    }

    match opts.output {
        GroundOutput::Hits | GroundOutput::Paths => {
            if docs.len() > opts.top_files {
                docs = cut_with_local_reserve(
                    docs,
                    opts.top_files,
                    priority_corpus,
                    &fallback_docs,
                    |a, b| rollup_order(priority_corpus, a, b),
                );
            }
        }
        GroundOutput::Counts => {
            if docs.len() > MAX_COUNTS_FILES {
                let matched_files = docs.len();
                docs = cut_with_local_reserve(
                    docs,
                    MAX_COUNTS_FILES,
                    priority_corpus,
                    &fallback_docs,
                    |a, b| counts_order(priority_corpus, a, b),
                );
                warnings.push(Warning {
                    code: warning_codes::COUNTS_TRUNCATED.to_string(),
                    message: format!(
                        "counts output lists the first {MAX_COUNTS_FILES} of {matched_files} matched files; narrow the phrase or the corpus to see the rest"
                    ),
                });
            }
        }
    }

    match (opts.match_mode, opts.output) {
        (GroundMatch::Phrase, GroundOutput::Hits) => {
            let mut retained = 0;
            for doc in docs.values() {
                for chunk in &doc.chunks {
                    retained += chunk.chunk_count.unwrap_or(1);
                }
            }
            if retained < stats.hits {
                warnings.push(Warning {
                    code: warning_codes::PHRASE_TRUNCATED.to_string(),
                    message: format!(
                        "phrase rollup retained {retained} of {} matched chunks after chunks_per_file and top_files caps",
                        stats.hits
                    ),
                });
            }
        }
        (GroundMatch::Phrase, GroundOutput::Counts | GroundOutput::Paths)
        | (GroundMatch::Ranked, GroundOutput::Hits | GroundOutput::Counts | GroundOutput::Paths) => {
        }
    }

    Ok(GroundResponse {
        query: query.to_string(),
        took_ms: started.elapsed().as_millis() as u64,
        stats,
        docs,
        files: Vec::new(),
        code: BTreeMap::new(),
        warnings,
    })
}

/// Moves the matched files of `response` from `docs` into the ranked
/// [`GroundResponse::files`] list that [`GroundOutput::Paths`] returns.
///
/// The rank order is file score descending, then files of
/// `priority_corpus` first, then absolute path ascending: the same order
/// that the `top_files` cut uses. Each entry keeps the heading path and
/// line range of the first chunk of its file, which is the best chunk.
/// When two roots of one corpus hold the same relative path, those entries
/// use the absolute path so that each entry stays distinct. A ` [<corpus>]`
/// key suffix is removed only when the file name itself does not end with it.
/// Warnings, stats, and the query stay unchanged.
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap;
/// use hallouminate_domain::ground::{DocFile, GroundResponse, Stats, into_paths};
/// let doc = |score: f64| DocFile {
///     summary: Some("gloss".into()),
///     keywords: vec![],
///     status: None,
///     last_verified: None,
///     score,
///     z_score: None,
///     mtime: String::new(),
///     corpus: "docs".into(),
///     path: None,
///     stale: false,
///     chunks: vec![],
///     coverage: None,
/// };
/// let mut docs = BTreeMap::new();
/// docs.insert("/a.md".to_string(), doc(0.1));
/// docs.insert("/b.md".to_string(), doc(0.9));
/// let response = GroundResponse {
///     query: "q".into(),
///     took_ms: 0,
///     stats: Stats::default(),
///     docs,
///     files: vec![],
///     code: BTreeMap::new(),
///     warnings: vec![],
/// };
/// let response = into_paths(response, None);
/// assert!(response.docs.is_empty());
/// assert_eq!(response.files[0].path, "/b.md");
/// assert_eq!(response.files[1].rank, 2);
/// ```
pub fn into_paths(response: GroundResponse, priority_corpus: Option<&str>) -> GroundResponse {
    let GroundResponse {
        query,
        took_ms,
        stats,
        docs,
        files: _,
        code,
        warnings,
    } = response;
    let mut ranked: Vec<(String, DocFile)> = Vec::with_capacity(docs.len());
    for entry in docs {
        ranked.push(entry);
    }
    ranked.sort_by(|a, b| rollup_order(priority_corpus, a, b));
    let mut path_uses: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    for (_absolute_path, doc) in &ranked {
        let Some(path) = &doc.path else {
            continue;
        };
        *path_uses
            .entry((doc.corpus.as_str(), path.as_str()))
            .or_default() += 1;
    }
    let mut shared: Vec<bool> = Vec::with_capacity(ranked.len());
    for (_absolute_path, doc) in &ranked {
        let uses = match &doc.path {
            Some(path) => path_uses
                .get(&(doc.corpus.as_str(), path.as_str()))
                .copied()
                .unwrap_or_default(),
            None => 0,
        };
        shared.push(uses > 1);
    }
    let mut files = Vec::with_capacity(ranked.len());
    for (index, ((absolute_path, doc), shared)) in ranked.into_iter().zip(shared).enumerate() {
        let DocFile {
            summary: _,
            keywords: _,
            status: _,
            last_verified: _,
            score,
            z_score: _,
            mtime: _,
            corpus,
            path,
            stale,
            chunks,
            coverage: _,
        } = doc;
        let (heading_path, line_range) = match chunks.into_iter().next() {
            Some(DocChunk {
                chunk_id: _,
                heading_path,
                line_range,
                score: _,
                z_score: _,
                snippet: _,
                provenance: _,
                chunk_count: _,
            }) => (heading_path, Some(line_range)),
            None => (Vec::new(), None),
        };
        let path = match (path, shared) {
            (Some(path), false) => path,
            (Some(path), true) if std::path::Path::new(&absolute_path).ends_with(&path) => {
                absolute_path
            }
            (Some(_), true) | (None, false | true) => {
                let suffix = format!(" [{corpus}]");
                match absolute_path.strip_suffix(&suffix) {
                    Some(real) => real.to_string(),
                    None => absolute_path,
                }
            }
        };
        files.push(RankedFile {
            rank: index + 1,
            path,
            corpus,
            score,
            stale,
            heading_path,
            line_range,
        });
    }
    GroundResponse {
        query,
        took_ms,
        stats,
        docs: BTreeMap::new(),
        files,
        code,
        warnings,
    }
}

/// Keeps up to `RESERVED_LOCAL_SLOTS` docs of `priority_corpus` in the final
/// cut even when `order` ranks them outside it, so a few high-ranked
/// neighbor-corpus docs cannot fully crowd out the searcher's own repo (#425).
///
/// Docs named in `fallback_docs` never take part in the reserve and never
/// displace a fused doc. They fill only the slots the fused docs leave.
fn cut_with_local_reserve(
    docs: BTreeMap<String, DocFile>,
    cap: usize,
    priority_corpus: Option<&str>,
    fallback_docs: &HashSet<String>,
    order: impl Fn(&(String, DocFile), &(String, DocFile)) -> std::cmp::Ordering,
) -> BTreeMap<String, DocFile> {
    let mut ranked: Vec<(String, DocFile)> = Vec::new();
    let mut fallback: Vec<(String, DocFile)> = Vec::new();
    for entry in docs {
        if fallback_docs.contains(&entry.0) {
            fallback.push(entry);
        } else {
            ranked.push(entry);
        }
    }
    ranked.sort_by(&order);

    if ranked.len() <= cap {
        fallback.sort_by(&order);
        fallback.truncate(cap - ranked.len());
        ranked.extend(fallback);
        return ranked.into_iter().collect();
    }

    let mut swapped = false;
    if let Some(priority) = priority_corpus {
        let kept_locals = ranked[..cap]
            .iter()
            .filter(|(_, d)| d.corpus == priority)
            .count();
        let missing = RESERVED_LOCAL_SLOTS.saturating_sub(kept_locals);
        if missing > 0 {
            let promote: Vec<usize> = (cap..ranked.len())
                .filter(|&i| ranked[i].1.corpus == priority)
                .take(missing)
                .collect();
            // Evict the lowest-ranked non-priority docs in the kept
            // window; the zip truncates to however many of those exist,
            // so promotion can never over-fill the window.
            let evict: Vec<usize> = (0..cap)
                .rev()
                .filter(|&i| ranked[i].1.corpus != priority)
                .take(promote.len())
                .collect();
            for (&promote_idx, &evict_idx) in promote.iter().zip(&evict) {
                ranked.swap(evict_idx, promote_idx);
                swapped = true;
            }
        }
    }

    ranked.truncate(cap);
    // Truncating a sorted vec leaves it sorted; only actual promotion
    // swaps disturb the order and need the re-sort.
    if swapped {
        ranked.sort_by(&order);
    }
    ranked.into_iter().collect()
}

const RESERVED_LOCAL_SLOTS: usize = 2;

/// Ranks counts-mode files by matched chunks, most first. Occurrence count of
/// the best chunk does not measure coverage.
fn counts_order(
    priority_corpus: Option<&str>,
    a: &(String, DocFile),
    b: &(String, DocFile),
) -> std::cmp::Ordering {
    let chunks_of = |doc: &DocFile| doc.coverage.as_ref().map_or(0, |coverage| coverage.chunks);
    chunks_of(&b.1)
        .cmp(&chunks_of(&a.1))
        .then_with(|| match priority_corpus {
            Some(p) => (b.1.corpus == p).cmp(&(a.1.corpus == p)),
            None => std::cmp::Ordering::Equal,
        })
        .then_with(|| a.0.cmp(&b.0))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;
    use crate::common::FileRef;
    use crate::indexer::SignalLists;

    /// `retrieve_signals` returns a canned, pre-seeded hit list; writes are
    /// no-ops. Keeps these tests off the real Lance/embedder adapter stack
    /// (US-002: embedding is adapter-owned, invisible to domain code).
    #[derive(Default)]
    struct FakeChunkStore {
        hits: Vec<SearchHit>,
    }

    #[async_trait]
    impl ChunkRetrieval for FakeChunkStore {
        async fn retrieve_signals(
            &self,
            corpus_key: &CorpusKey,
            _query: &str,
            limit: usize,
        ) -> Result<SignalLists> {
            let hits: Vec<SearchHit> = self
                .hits
                .iter()
                .filter(|hit| hit.corpus_key == *corpus_key)
                .take(limit)
                .cloned()
                .collect();
            Ok(SignalLists {
                fts: hits.iter().map(|h| h.chunk_id.clone()).collect(),
                vector: Vec::new(),
                fts_scores: std::collections::HashMap::new(),
                vector_distances: std::collections::HashMap::new(),
                hits: hits.into_iter().map(|h| (h.chunk_id.clone(), h)).collect(),
            })
        }

        async fn retrieve_phrase(
            &self,
            corpus_key: &CorpusKey,
            phrase: &str,
            limit: usize,
        ) -> Result<Vec<SearchHit>> {
            let needle = phrase.to_lowercase();
            let mut hits = Vec::new();
            for hit in &self.hits {
                if hit.corpus_key != *corpus_key
                    || !crate::search::collapse_whitespace(&hit.search_text.to_lowercase())
                        .contains(&needle)
                {
                    continue;
                }
                if hits.len() == limit {
                    break;
                }
                hits.push(hit.clone());
            }
            Ok(hits)
        }
    }

    /// An empty directory standing in for a corpus root, shared by every
    /// fixture in this module.
    ///
    /// The root must be a real, *small* directory rather than `/`. `ground`
    /// runs a ripgrep pass over the corpus root, so rooting a fixture at `/`
    /// makes these tests crawl the entire filesystem — fast only while the
    /// literal pass happens to match nothing.
    fn fixture_root() -> &'static std::path::Path {
        static ROOT: std::sync::OnceLock<(tempfile::TempDir, std::path::PathBuf)> =
            std::sync::OnceLock::new();
        let (_dir, canonical) = ROOT.get_or_init(|| {
            let dir = tempfile::tempdir().expect("fixture corpus root");
            let canonical = dir.path().canonicalize().expect("canonical fixture root");
            (dir, canonical)
        });
        canonical
    }

    fn fixture_corpus() -> CorpusConfig {
        CorpusConfig {
            name: "fixtures".into(),
            paths: vec![fixture_root().to_string_lossy().into_owned()],
            globs: vec!["**/*.md".into()],
            exclude: Vec::new(),
            global: false,
        }
    }

    /// OFF mode: with no crossencoder configured, `ground` must take the
    /// lexical-only path and return a well-formed (empty, for an empty
    /// store) response. Decision-4 note: `crossencoder` is `None` here, so
    /// the `if let Some(rerank)` stamp loop in `ground` never fires — this
    /// is the orchestrator-level RRF/OFF path. Docs are empty on an empty
    /// store, so the z_score assertion is vacuous; the structural
    /// enforcement (stamp lexically inside the block) is verified by
    /// `rrf_mode_docs_have_no_z_score` in bucket.rs.
    #[tokio::test]
    async fn ground_off_mode_returns_lexical_response_without_a_crossencoder() {
        let store = FakeChunkStore::default();
        let corpus = fixture_corpus();
        let resp = ground("spice", &corpus, &store, None, GroundOpts::default())
            .await
            .expect("OFF-mode ground must succeed on an empty store");
        assert_eq!(resp.query, "spice");
        assert_eq!(resp.stats.hits, 0, "empty store yields no hits");
        assert!(resp.docs.is_empty());
    }

    // --- efficiency: ground_union fans roots out concurrently ---

    /// A `ChunkStore` double that waits until every root starts retrieval.
    /// Used to prove `ground_union` admits all corpus roots concurrently.
    struct BarrierChunkStore {
        barrier: std::sync::Arc<tokio::sync::Barrier>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ChunkRetrieval for BarrierChunkStore {
        async fn retrieve_signals(
            &self,
            _corpus_key: &CorpusKey,
            _query: &str,
            _limit: usize,
        ) -> Result<SignalLists> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.barrier.wait().await;
            Ok(SignalLists::default())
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
    async fn ground_union_searches_corpus_roots_concurrently() {
        const ROOTS: usize = 5;

        let root_dirs: Vec<tempfile::TempDir> = (0..ROOTS)
            .map(|_| tempfile::tempdir().expect("root dir"))
            .collect();
        let corpus = CorpusConfig {
            name: "concurrency".into(),
            paths: root_dirs
                .iter()
                .map(|dir| dir.path().to_string_lossy().into_owned())
                .collect(),
            globs: vec!["**/*.md".into()],
            exclude: Vec::new(),
            global: false,
        };
        let store = BarrierChunkStore {
            barrier: std::sync::Arc::new(tokio::sync::Barrier::new(ROOTS)),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };

        let resp = tokio::time::timeout(
            Duration::from_secs(1),
            ground_union(
                "spice",
                &[corpus],
                &store,
                None,
                GroundOpts::default(),
                None,
            ),
        )
        .await
        .expect("all roots must be admitted concurrently")
        .expect("concurrent ground_union must succeed");

        assert_eq!(
            store.calls.load(std::sync::atomic::Ordering::SeqCst),
            ROOTS,
            "every corpus root must be searched exactly once"
        );
        assert!(resp.docs.is_empty(), "no-hit store yields no docs");
    }

    // --- #137: relative_path_for ---

    #[test]
    fn relative_path_for_strips_matching_root() {
        let roots = vec!["/corpus/root".to_string()];
        let rel = relative_path_for("/corpus/root/wiki/index.md", &roots);
        assert_eq!(rel.as_deref(), Some("wiki/index.md"));
    }

    #[test]
    fn relative_path_for_accepts_result_in_safe_relative_path() {
        // Regression for #137: the emitted relative path must be accepted by
        // `safe_relative_path`, which is the gate on read_markdown/add_markdown.
        // If this fails the field is useless as a handoff from ground.
        use crate::corpus::safe_relative_path;
        let roots = vec!["/var/hallouminate/wiki".to_string()];
        let rel = relative_path_for("/var/hallouminate/wiki/concepts/design.md", &roots)
            .expect("must produce a relative path");
        safe_relative_path(&rel).expect("relative path must be accepted by safe_relative_path");
    }

    #[test]
    fn relative_path_for_multi_root_uses_first_matching() {
        // #137: multi-root corpora — try each root, use first match.
        let roots = vec!["/other/root".to_string(), "/corpus/root".to_string()];
        let rel = relative_path_for("/corpus/root/sub/file.md", &roots);
        assert_eq!(rel.as_deref(), Some("sub/file.md"));
    }

    #[test]
    fn relative_path_for_returns_none_when_no_root_matches() {
        let roots = vec!["/other/root".to_string()];
        let rel = relative_path_for("/corpus/root/file.md", &roots);
        assert!(rel.is_none(), "no matching root must yield None");
    }

    #[test]
    fn relative_path_for_returns_none_for_empty_roots() {
        let rel = relative_path_for("/any/path/file.md", &[]);
        assert!(rel.is_none());
    }

    #[test]
    fn relative_path_for_returns_none_for_sibling_prefix() {
        // Regression for review finding: "/corpus/root" must NOT match
        // "/corpus/rootext/f.md" just because it's a string prefix.
        let roots = vec!["/corpus/root".to_string()];
        let rel = relative_path_for("/corpus/rootext/f.md", &roots);
        assert!(
            rel.is_none(),
            "/corpus/root must not match /corpus/rootext/f.md: got {rel:?}"
        );
    }

    // --- #139: rerank_with_timeout ---

    fn hit_for_timeout_test(file_ref: &str, score: f32) -> SearchHit {
        SearchHit {
            chunk_id: format!("{file_ref}#0"),
            corpus_key: CorpusKey::from_configured_root(
                "fixtures",
                &fixture_root().to_string_lossy(),
            ),
            file_ref: file_ref.into(),
            heading_path: vec![],
            line_start: 1,
            line_end: 2,
            text: String::new(),
            search_text: String::new(),
            summary: String::new(),
            keywords: vec![],
            status: None,
            last_verified: None,
            score,
            mtime_ms: 0,
            claim_marks: vec![],
            structure: None,
            overlap_bytes: 0,
            z_score: None,
        }
    }

    #[tokio::test]
    async fn rerank_with_timeout_keeps_crossencoder_scores_on_success() {
        struct ReorderingCrossencoder;
        impl Crossencoder for ReorderingCrossencoder {
            fn rerank(&mut self, _query: &str, hits: &mut [SearchHit]) -> Result<()> {
                hits.reverse();
                hits[0].score = 0.9;
                hits[1].score = 0.1;
                Ok(())
            }
        }
        let hits = vec![
            hit_for_timeout_test("/first.md", 0.04),
            hit_for_timeout_test("/second.md", 0.03),
        ];
        let (ranked, fallback) = rerank_with_timeout(
            Box::new(ReorderingCrossencoder),
            "query".into(),
            hits,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(fallback, None);
        assert_eq!(ranked[0].file_ref, "/second.md");
        assert_eq!(ranked[0].score, 0.9);
        assert_eq!(ranked[1].score, 0.1);
    }

    #[tokio::test]
    async fn rerank_with_timeout_returns_fusion_order_when_crossencoder_stalls() {
        struct SleepingCrossencoder;
        impl Crossencoder for SleepingCrossencoder {
            fn rerank(&mut self, _query: &str, hits: &mut [SearchHit]) -> Result<()> {
                std::thread::sleep(std::time::Duration::from_millis(200));
                hits.reverse();
                Ok(())
            }
        }

        let hits = vec![
            hit_for_timeout_test("/a.md", 0.1),
            hit_for_timeout_test("/b.md", 0.9),
        ];
        let fusion_order: Vec<String> = hits.iter().map(|h| h.chunk_id.clone()).collect();

        let (result, reason) = rerank_with_timeout(
            Box::new(SleepingCrossencoder),
            "q".to_string(),
            hits,
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(reason, Some(RerankFallback::Timeout));
        let observed: Vec<String> = result.iter().map(|h| h.chunk_id.clone()).collect();
        assert_eq!(
            observed, fusion_order,
            "timeout fallback must preserve the original fusion order"
        );
    }

    #[tokio::test]
    async fn rerank_with_timeout_applies_the_rerank_on_the_fast_path() {
        struct ReversingCrossencoderStub;
        impl Crossencoder for ReversingCrossencoderStub {
            fn rerank(&mut self, _query: &str, hits: &mut [SearchHit]) -> Result<()> {
                hits.reverse();
                Ok(())
            }
        }

        let hits = vec![
            hit_for_timeout_test("/a.md", 0.1),
            hit_for_timeout_test("/b.md", 0.9),
        ];

        let (result, reason) = rerank_with_timeout(
            Box::new(ReversingCrossencoderStub),
            "q".to_string(),
            hits,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(reason, None, "fast path must apply reranking");
        let observed: Vec<&str> = result.iter().map(|h| h.file_ref.as_str()).collect();
        assert_eq!(
            observed,
            vec!["/b.md", "/a.md"],
            "fast path must apply the crossencoder ordering"
        );
    }

    #[tokio::test]
    async fn ground_preserves_fusion_results_when_crossencoder_panics() {
        struct PanickingCrossencoder;
        impl Crossencoder for PanickingCrossencoder {
            fn rerank(&mut self, _query: &str, hits: &mut [SearchHit]) -> Result<()> {
                hits.reverse();
                for hit in hits {
                    hit.score = 999.0;
                }
                panic!("native reranker failed after modifying hits");
            }
        }

        let store = FakeChunkStore {
            hits: fixture_hits(),
        };
        let corpus = fixture_corpus();
        let baseline = ground("spice", &corpus, &store, None, GroundOpts::default())
            .await
            .expect("fusion search succeeds");
        let response = ground(
            "spice",
            &corpus,
            &store,
            Some(Box::new(PanickingCrossencoder)),
            GroundOpts::default(),
        )
        .await
        .expect("a reranker panic must preserve the search response");

        assert_eq!(response.stats.hits, 5);
        assert_eq!(
            serde_json::to_value(&response.docs).unwrap(),
            serde_json::to_value(&baseline.docs).unwrap()
        );
        let mut warnings = Vec::new();
        for warning in &response.warnings {
            warnings.push(warning.code.as_str());
        }
        assert_eq!(warnings, vec!["crossencoder-unavailable"]);
    }

    // --- #139: GroundOpts.rerank_timeout wiring ---

    /// Five hits with distinct file_refs so `normalize_scores` (MIN_N = 5)
    /// can emit Some z-scores once the crossencoder assigns spread scores.
    /// Fewer hits would make the timeout tests' `z_score.is_none()`
    /// assertions tautological: below MIN_N, normalize_scores returns
    /// all-None unconditionally.
    fn fixture_hits() -> Vec<SearchHit> {
        (0..5)
            .map(|i| {
                let file_ref = fixture_root().join(format!("spice{i}.md"));
                hit_for_timeout_test(&file_ref.to_string_lossy(), i as f32)
            })
            .collect()
    }

    /// Sleeps past the tiny timeouts used below, then assigns distinct
    /// scores. The distinct scores guarantee `normalize_scores` has spread
    /// (sigma > 0), so if this rerank is ever allowed to finish — i.e. the
    /// configured timeout was ignored — z_scores WILL be Some and the
    /// `is_none()` assertions fail loudly.
    struct SleepingCrossencoder;
    impl Crossencoder for SleepingCrossencoder {
        fn rerank(&mut self, _query: &str, hits: &mut [SearchHit]) -> Result<()> {
            std::thread::sleep(std::time::Duration::from_millis(200));
            for (i, hit) in hits.iter_mut().enumerate() {
                hit.score = i as f32;
            }
            Ok(())
        }
    }

    /// Assigns distinct scores immediately (no sleep). Positive control:
    /// proves the fixture + score assignment CAN produce Some z-scores when
    /// the rerank finishes inside the timeout, so the timeout tests'
    /// `is_none()` assertions pass for the right reason.
    struct ScoringCrossencoder;
    impl Crossencoder for ScoringCrossencoder {
        fn rerank(&mut self, _query: &str, hits: &mut [SearchHit]) -> Result<()> {
            for (i, hit) in hits.iter_mut().enumerate() {
                hit.score = i as f32;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn ground_union_applies_z_scores_when_rerank_finishes_in_time() {
        // Positive control for the two timeout tests below: with a generous
        // timeout and a fast crossencoder, z_scores must appear. Guards the
        // fixture against silently shrinking below MIN_N (which would make
        // the is_none() assertions pass unconditionally).
        let store = FakeChunkStore {
            hits: fixture_hits(),
        };

        let opts = GroundOpts {
            rerank_timeout: Duration::from_secs(5),
            ..GroundOpts::default()
        };
        let resp = ground_union(
            "spice",
            &[fixture_corpus()],
            &store,
            Some(Box::new(ScoringCrossencoder)),
            opts,
            None,
        )
        .await
        .expect("fast rerank inside a generous timeout must not error");

        assert!(
            resp.stats.hits >= 5,
            "fixture corpus must yield >= MIN_N (5) hits so normalize_scores can emit \
             Some — got {}; below that the timeout tests are tautological",
            resp.stats.hits
        );
        assert!(
            resp.docs.values().any(|d| d.z_score.is_some()),
            "a completed rerank over >=5 spread-score hits must produce Some z_score; \
             all-None means the assertion channel the timeout tests rely on is dead"
        );
    }

    #[tokio::test]
    async fn phrase_mode_ranks_by_occurrence_count_truncates_and_skips_the_crossencoder() {
        let texts = [
            "Exact Phrase, then exact phrase again",
            "one exact phrase",
            "another exact phrase",
            "exact words, no phrase",
        ];
        let mut hits = Vec::new();
        for (i, text) in texts.iter().enumerate() {
            let file_ref = fixture_root().join(format!("phrase{i}.md"));
            let mut hit = hit_for_timeout_test(&file_ref.to_string_lossy(), 0.0);
            hit.text = (*text).to_string();
            hit.search_text = (*text).to_string();
            hits.push(hit);
        }
        let store = FakeChunkStore { hits };
        let opts = GroundOpts {
            limit: 2,
            rerank_timeout: Duration::from_secs(5),
            match_mode: GroundMatch::Phrase,
            ..GroundOpts::default()
        };

        let resp = ground_union(
            "exact phrase",
            &[fixture_corpus()],
            &store,
            Some(Box::new(ScoringCrossencoder)),
            opts,
            None,
        )
        .await
        .expect("phrase mode must succeed");

        assert_eq!(resp.stats.hits, 2);
        let mut scored = Vec::new();
        for doc in resp.docs.values() {
            assert_eq!(doc.z_score, None, "phrase mode must not rerank");
            scored.push((doc.path.clone(), doc.score));
        }
        assert_eq!(
            scored,
            vec![
                (Some("phrase0.md".to_string()), 2.0),
                (Some("phrase1.md".to_string()), 1.0),
            ]
        );
        let mut codes = Vec::new();
        for warning in &resp.warnings {
            codes.push(warning.code.as_str());
        }
        assert_eq!(codes, vec!["phrase-truncated"]);
        assert!(
            resp.warnings[0].message.contains("matched 3 chunks"),
            "{}",
            resp.warnings[0].message
        );
    }

    #[tokio::test]
    async fn phrase_mode_ignores_a_phrase_that_only_the_file_summary_holds() {
        let path = fixture_root().join("phrase-summary.md");
        let path = path.to_string_lossy();
        let mut summary_only = hit_for_timeout_test(&path, 0.0);
        summary_only.chunk_id = "summary-only".into();
        summary_only.text = "plain body".into();
        summary_only.search_text = "crumb\nexact phrase in summary\nplain body".into();
        let mut in_body = summary_only.clone();
        in_body.chunk_id = "in-body".into();
        in_body.line_start = 20;
        in_body.text = "the exact phrase".into();
        in_body.search_text = "crumb\nexact phrase in summary\nthe exact phrase".into();
        let store = FakeChunkStore {
            hits: vec![summary_only, in_body],
        };
        let opts = GroundOpts {
            match_mode: GroundMatch::Phrase,
            ..GroundOpts::default()
        };
        let resp = ground("exact phrase", &fixture_corpus(), &store, None, opts)
            .await
            .expect("phrase ground");
        assert_eq!(resp.stats.hits, 1);
        let doc = resp.docs.values().next().expect("one file");
        assert_eq!(doc.chunks.len(), 1);
    }

    #[tokio::test]
    async fn counts_output_caps_the_file_count_and_warns() {
        let mut hits = Vec::new();
        for index in 0..=MAX_COUNTS_FILES {
            let path = fixture_root().join(format!("counts-{index:05}.md"));
            let mut hit = hit_for_timeout_test(&path.to_string_lossy(), 0.0);
            hit.text = "exact phrase".into();
            hit.search_text = "exact phrase".into();
            hit.summary = "file summary".into();
            hit.keywords = vec!["keyword".into()];
            hits.push(hit);
        }
        let store = FakeChunkStore { hits };
        let opts = GroundOpts {
            match_mode: GroundMatch::Phrase,
            output: GroundOutput::Counts,
            ..GroundOpts::default()
        };
        let resp = ground("exact phrase", &fixture_corpus(), &store, None, opts)
            .await
            .expect("counts ground");
        assert_eq!(resp.docs.len(), MAX_COUNTS_FILES);
        assert_eq!(resp.stats.hits, MAX_COUNTS_FILES + 1);
        let mut codes = Vec::new();
        for warning in &resp.warnings {
            codes.push(warning.code.as_str());
        }
        assert_eq!(codes, vec!["counts-truncated"]);
        assert!(
            resp.warnings[0]
                .message
                .contains("2000 of 2001 matched files"),
            "{}",
            resp.warnings[0].message
        );
        for doc in resp.docs.values() {
            assert_eq!(doc.summary, None);
            assert!(doc.keywords.is_empty());
            assert!(doc.chunks.is_empty());
        }
    }

    #[tokio::test]
    async fn phrase_rollup_warns_when_chunks_per_file_drops_a_match() {
        let path = fixture_root().join("phrase-chunks.md");
        let path = path.to_string_lossy();
        let mut first = hit_for_timeout_test(&path, 0.0);
        first.chunk_id = "first".into();
        first.line_start = 1;
        first.text = "exact phrase".into();
        first.search_text = "exact phrase".into();
        let mut second = first.clone();
        second.chunk_id = "second".into();
        second.line_start = 20;
        let store = FakeChunkStore {
            hits: vec![first, second],
        };
        let opts = GroundOpts {
            chunks_per_file: 1,
            match_mode: GroundMatch::Phrase,
            ..GroundOpts::default()
        };
        let resp = ground("exact phrase", &fixture_corpus(), &store, None, opts)
            .await
            .expect("phrase ground");
        assert_eq!(resp.stats.hits, 2);
        assert_eq!(resp.docs.values().next().expect("one file").chunks.len(), 1);
        assert_eq!(resp.warnings.len(), 1);
        assert_eq!(resp.warnings[0].code, "phrase-truncated");
    }

    #[tokio::test]
    async fn phrase_rollup_warns_when_top_files_drops_a_match() {
        let mut hits = Vec::new();
        for name in ["phrase-top-a.md", "phrase-top-b.md"] {
            let path = fixture_root().join(name);
            let mut hit = hit_for_timeout_test(&path.to_string_lossy(), 0.0);
            hit.text = "exact phrase".into();
            hit.search_text = "exact phrase".into();
            hits.push(hit);
        }
        let store = FakeChunkStore { hits };
        let opts = GroundOpts {
            top_files: 1,
            match_mode: GroundMatch::Phrase,
            ..GroundOpts::default()
        };
        let resp = ground("exact phrase", &fixture_corpus(), &store, None, opts)
            .await
            .expect("phrase ground");
        assert_eq!(resp.stats.hits, 2);
        assert_eq!(resp.docs.len(), 1);
        assert_eq!(resp.warnings.len(), 1);
        assert_eq!(resp.warnings[0].code, "phrase-truncated");
    }

    #[tokio::test]
    async fn phrase_search_rejects_invalid_queries_before_store_access() {
        struct PanicStore;
        #[async_trait]
        impl ChunkRetrieval for PanicStore {
            async fn retrieve_signals(
                &self,
                _: &CorpusKey,
                _: &str,
                _: usize,
            ) -> Result<SignalLists> {
                panic!("store accessed")
            }
            async fn retrieve_phrase(
                &self,
                _: &CorpusKey,
                _: &str,
                _: usize,
            ) -> Result<Vec<SearchHit>> {
                panic!("store accessed")
            }
        }
        let root = fixture_root().to_string_lossy();
        let key = CorpusKey::from_configured_root("fixtures", &root);
        for phrase in [" ", &"x".repeat(513)] {
            let result = search_phrase_in(&PanicStore, &key, phrase, 1, None).await;
            assert!(result.is_err(), "{phrase:?} must fail before store access");
        }
    }

    #[tokio::test]
    async fn ground_union_honors_opts_rerank_timeout() {
        let store = FakeChunkStore {
            hits: fixture_hits(),
        };

        let opts = GroundOpts {
            rerank_timeout: Duration::from_millis(20),
            ..GroundOpts::default()
        };
        let resp = ground_union(
            "spice",
            &[fixture_corpus()],
            &store,
            Some(Box::new(SleepingCrossencoder)),
            opts,
            None,
        )
        .await
        .expect("tiny rerank_timeout must not error, only fall back to fusion order");

        assert!(
            resp.stats.hits >= 5,
            "fixture corpus must yield >= MIN_N (5) hits so the z_score assertion is              falsifiable, got {}",
            resp.stats.hits
        );
        assert!(
            resp.docs.values().all(|d| d.z_score.is_none()),
            "a 20ms opts.rerank_timeout must time out the 200ms-sleeping crossencoder,              leaving z_score unset (applied == false); a Some z_score means the              configured timeout was ignored"
        );
        assert!(
            resp.warnings
                .iter()
                .any(|warning| warning.code == "rerank-timeout"),
            "timeout fallback must be observable through GroundResponse warnings"
        );
    }

    #[tokio::test]
    async fn ground_honors_opts_rerank_timeout() {
        // Mirrors ground_union_honors_opts_rerank_timeout for the single-
        // corpus `ground()` entry point (#139): a regression that rewires
        // only ground_union to read opts.rerank_timeout while ground() keeps
        // (or reverts to) a hardcoded duration would pass every other test
        // in this file but must fail here.
        let store = FakeChunkStore {
            hits: fixture_hits(),
        };

        let opts = GroundOpts {
            rerank_timeout: Duration::from_millis(20),
            ..GroundOpts::default()
        };
        let corpus = fixture_corpus();
        let resp = ground(
            "spice",
            &corpus,
            &store,
            Some(Box::new(SleepingCrossencoder)),
            opts,
        )
        .await
        .expect("tiny rerank_timeout must not error, only fall back to fusion order");

        assert!(
            resp.stats.hits >= 5,
            "fixture corpus must yield >= MIN_N (5) hits so the z_score assertion is \
             falsifiable, got {}",
            resp.stats.hits
        );
        assert!(
            resp.docs.values().all(|d| d.z_score.is_none()),
            "a 20ms opts.rerank_timeout must time out the 200ms-sleeping crossencoder in ground(), \
             leaving z_score unset (applied == false); a Some z_score means the \
             configured timeout was ignored"
        );
    }
    #[tokio::test]
    async fn same_name_root_identity_survives_union_rerank_and_provenance() {
        struct ReversingCrossencoder;
        impl Crossencoder for ReversingCrossencoder {
            fn rerank(&mut self, _query: &str, hits: &mut [SearchHit]) -> Result<()> {
                hits.reverse();
                Ok(())
            }
        }

        let root_a = tempfile::tempdir().expect("root a");
        let root_b = tempfile::tempdir().expect("root b");
        let key_a = CorpusKey::from_configured_root("docs", &root_a.path().to_string_lossy());
        let key_b = CorpusKey::from_configured_root("docs", &root_b.path().to_string_lossy());
        let file_a = key_a.canonical_root.join("page.md");
        let file_b = key_b.canonical_root.join("page.md");
        let mut hit_a = hit_for_timeout_test(&file_a.to_string_lossy(), 0.1);
        hit_a.corpus_key = key_a.clone();
        let mut hit_b = hit_for_timeout_test(&file_b.to_string_lossy(), 0.2);
        hit_b.corpus_key = key_b.clone();
        let store = FakeChunkStore {
            hits: vec![hit_a, hit_b],
        };
        let corpus = CorpusConfig {
            name: "docs".into(),
            paths: vec![
                root_a.path().to_string_lossy().into_owned(),
                root_b.path().to_string_lossy().into_owned(),
            ],
            globs: vec!["**/*.md".into()],
            exclude: Vec::new(),
            global: false,
        };

        let response = ground(
            "identity",
            &corpus,
            &store,
            Some(Box::new(ReversingCrossencoder)),
            GroundOpts::default(),
        )
        .await
        .expect("ground");

        assert_eq!(response.stats.hits, 2);
        for file in [file_a, file_b] {
            let doc = response
                .docs
                .get(&file.to_string_lossy().into_owned())
                .expect("root-specific doc survives rerank");
            assert_eq!(doc.corpus, "docs");
            assert_eq!(doc.path.as_deref(), Some("page.md"));
            assert!(
                doc.chunks
                    .iter()
                    .all(|chunk| chunk.provenance.corpus == "docs")
            );
        }
    }

    #[tokio::test]
    async fn rerank_with_timeout_zero_duration_falls_back_without_panic() {
        // Boundary (#139): rerank_timeout_ms = 0 must degrade gracefully to
        // fusion order rather than panicking or erroring — a 0ms deadline is
        // already expired the instant the task is spawned.
        struct SleepingCrossencoder;
        impl Crossencoder for SleepingCrossencoder {
            fn rerank(&mut self, _query: &str, hits: &mut [SearchHit]) -> Result<()> {
                std::thread::sleep(std::time::Duration::from_millis(200));
                hits.reverse();
                Ok(())
            }
        }

        let hits = vec![
            hit_for_timeout_test("/a.md", 0.1),
            hit_for_timeout_test("/b.md", 0.9),
        ];
        let fusion_order: Vec<String> = hits.iter().map(|h| h.chunk_id.clone()).collect();

        let (result, reason) = rerank_with_timeout(
            Box::new(SleepingCrossencoder),
            "q".to_string(),
            hits,
            Duration::from_millis(0),
        )
        .await;
        assert_eq!(
            reason,
            Some(RerankFallback::Timeout),
            "zero timeout must fall back to fusion order"
        );
        let observed: Vec<String> = result.iter().map(|h| h.chunk_id.clone()).collect();
        assert_eq!(
            observed, fusion_order,
            "zero-duration timeout fallback must preserve the original fusion order"
        );
    }

    // --- warnings: per-root degradation must survive the fan-out ---

    #[tokio::test]
    async fn ground_union_collects_ripgrep_warnings_from_every_root() {
        // Two roots whose ripgrep pass errors (an unclosed glob class makes
        // rg exit 2), so both must surface a distinct
        // "ripgrep-failed" warning in GroundResponse.warnings. If the
        // fan-out's warnings.extend ever regresses to overwrite-with-last
        // or keep-only-first, this collapses to one warning and fails.
        let dir_a = tempfile::tempdir().expect("tempdir");
        let dir_b = tempfile::tempdir().expect("tempdir");
        let root_a = dir_a.path().canonicalize().expect("canonical root a");
        let root_b = dir_b.path().canonicalize().expect("canonical root b");
        let root_a = root_a.to_str().expect("utf-8 root a");
        let root_b = root_b.to_str().expect("utf-8 root b");
        let key_a = CorpusKey::from_configured_root("warnings", root_a);
        let key_b = CorpusKey::from_configured_root("warnings", root_b);

        let mut hit_a = hit_for_timeout_test("a.md", 0.1);
        hit_a.corpus_key = key_a.clone();
        let mut hit_b = hit_for_timeout_test("b.md", 0.2);
        hit_b.corpus_key = key_b.clone();
        let store = FakeChunkStore {
            hits: vec![hit_a, hit_b],
        };

        let corpus = CorpusConfig {
            name: "warnings".into(),
            paths: vec![root_a.into(), root_b.into()],
            globs: vec!["[".into()],
            exclude: Vec::new(),
            global: false,
        };

        let resp = ground_union(
            "spice",
            &[corpus],
            &store,
            None,
            GroundOpts::default(),
            None,
        )
        .await
        .expect("ground_union must succeed even when every root's ripgrep pass fails");

        let codes: Vec<&str> = resp.warnings.iter().map(|w| w.code.as_str()).collect();
        assert_eq!(
            codes,
            vec!["ripgrep-failed", "ripgrep-failed"],
            "both roots must report ripgrep-failed; a dropped or overwritten root warning \
             would shrink this to one entry: {:?}",
            resp.warnings
        );
        assert!(
            resp.warnings[0].message.contains(root_a),
            "first warning must name its own root: {:?}",
            resp.warnings[0]
        );
        assert!(
            resp.warnings[1].message.contains(root_b),
            "second warning must name its own root, not root_a's message \
             (proves the second root's warning wasn't overwritten by the first): {:?}",
            resp.warnings[1]
        );
    }

    // --- #425: priority_corpus ranking guard ---

    /// Builds a doc-bearing hit whose file lives under `root`, tagged with
    /// `corpus_name`, at the given score. Mirrors `hit_for_timeout_test` but
    /// lets each test give local vs. non-local docs distinct corpus keys.
    fn priority_hit(
        root: &std::path::Path,
        corpus_name: &str,
        file: &str,
        score: f32,
    ) -> SearchHit {
        let file_ref = root.join(file).to_string_lossy().into_owned();
        let mut hit = hit_for_timeout_test(&file_ref, score);
        hit.corpus_key = CorpusKey::from_configured_root(corpus_name, &root.to_string_lossy());
        hit
    }

    fn priority_corpus_config(root: &std::path::Path, name: &str) -> CorpusConfig {
        CorpusConfig {
            name: name.to_string(),
            paths: vec![root.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".into()],
            exclude: Vec::new(),
            global: false,
        }
    }

    /// AC4: with `top_files` small and a neighbor corpus dominating raw
    /// scores, at least `min(RESERVED_LOCAL_SLOTS, top_files, local_count)`
    /// repo-local docs must survive the rollup truncation, even though every
    /// one of them scores below every kept neighbor doc before the guard.
    #[tokio::test]
    async fn ground_union_reserves_local_slots_when_neighbor_corpus_dominates_scores() {
        let local_root = tempfile::tempdir().expect("local root");
        let neighbor_root = tempfile::tempdir().expect("neighbor root");
        let local = priority_corpus_config(local_root.path(), "repo:local:wiki");
        let neighbor = priority_corpus_config(neighbor_root.path(), "neighbor");

        let mut hits = Vec::new();
        for (i, score) in [0.3_f32, 0.2, 0.1].into_iter().enumerate() {
            hits.push(priority_hit(
                local_root.path(),
                "repo:local:wiki",
                &format!("local{i}.md"),
                score,
            ));
        }
        for (i, score) in [0.9_f32, 0.8, 0.7, 0.6, 0.5].into_iter().enumerate() {
            hits.push(priority_hit(
                neighbor_root.path(),
                "neighbor",
                &format!("neighbor{i}.md"),
                score,
            ));
        }
        let store = FakeChunkStore { hits };

        let opts = GroundOpts {
            top_files: 3,
            ..GroundOpts::default()
        };
        let resp = ground_union(
            "spice",
            &[local, neighbor],
            &store,
            None,
            opts,
            Some("repo:local:wiki"),
        )
        .await
        .expect("ground_union with priority_corpus must succeed");

        let local_kept = resp
            .docs
            .values()
            .filter(|d| d.corpus == "repo:local:wiki")
            .count();
        assert_eq!(
            local_kept,
            2,
            "expected exactly min(RESERVED_LOCAL_SLOTS=2, top_files=3, local_count=3) == 2 \
             repo-local docs to survive truncation despite scoring below every neighbor doc, \
             got {local_kept} local docs among: {:?}",
            resp.docs
                .values()
                .map(|d| (&d.corpus, d.score))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            resp.docs
                .values()
                .filter(|d| d.corpus == "neighbor")
                .count(),
            1,
            "the dominating neighbor corpus must keep exactly its top doc in the remaining slot"
        );
    }

    /// AC5: at an equal score, a repo-local doc must win the tie against a
    /// non-local doc. `FakeChunkStore` only populates the `fts` signal list,
    /// so RRF score is `weight / (k + rank)` purely by each hit's position
    /// within its own corpus's list (score field on the fixture hit is not
    /// itself the fused score) — a corpus's sole hit is always rank 0, so
    /// one hit per corpus is the simplest way to force a genuine fused-score
    /// tie between a local and a non-local doc.
    #[tokio::test]
    async fn ground_union_priority_corpus_wins_score_tie_against_non_local() {
        let local_root = tempfile::tempdir().expect("local root");
        let neighbor_root = tempfile::tempdir().expect("neighbor root");
        let local = priority_corpus_config(local_root.path(), "repo:local:wiki");
        let neighbor = priority_corpus_config(neighbor_root.path(), "neighbor");

        let hits = vec![
            // Tie candidates: alphabetically, the neighbor doc's key sorts
            // before the local doc's, so the OLD path-only tie-break would
            // pick the neighbor; the priority guard must pick local instead.
            // Each corpus has exactly one hit, so both land at fts rank 0
            // within their own corpus's list and fuse to an identical score.
            priority_hit(neighbor_root.path(), "neighbor", "a_tied_neighbor.md", 0.5),
            priority_hit(local_root.path(), "repo:local:wiki", "z_tied_local.md", 0.5),
        ];
        let store = FakeChunkStore { hits };

        let opts = GroundOpts {
            top_files: 1,
            ..GroundOpts::default()
        };
        let resp = ground_union(
            "spice",
            &[local, neighbor],
            &store,
            None,
            opts,
            Some("repo:local:wiki"),
        )
        .await
        .expect("ground_union with priority_corpus must succeed");

        assert_eq!(resp.docs.len(), 1, "top_files=1 must keep exactly 1 doc");
        assert_eq!(
            resp.docs.values().next().expect("one doc kept").corpus,
            "repo:local:wiki",
            "the tied repo-local doc must win the tie against the tied neighbor doc: {:?}",
            resp.docs
                .values()
                .map(|d| (&d.corpus, d.score))
                .collect::<Vec<_>>()
        );
    }

    /// Counts output ranks by matched chunks and keeps the reserved local
    /// slots, so a flood of neighbor files cannot drop every local file.
    #[tokio::test]
    async fn counts_cut_keeps_reserved_local_files_below_the_cap() {
        let local_root = tempfile::tempdir().expect("local root");
        let neighbor_root = tempfile::tempdir().expect("neighbor root");
        let local = priority_corpus_config(local_root.path(), "repo:local:wiki");
        let neighbor = priority_corpus_config(neighbor_root.path(), "neighbor");

        let mut hits = Vec::new();
        for index in 0..MAX_COUNTS_FILES {
            for chunk in 0..2 {
                let mut hit = priority_hit(
                    neighbor_root.path(),
                    "neighbor",
                    &format!("n{index:05}.md"),
                    0.0,
                );
                hit.chunk_id = format!("n{index:05}-{chunk}");
                hit.text = "exact phrase".into();
                hit.search_text = "exact phrase".into();
                hits.push(hit);
            }
        }
        for index in 0..2 {
            let mut hit = priority_hit(
                local_root.path(),
                "repo:local:wiki",
                &format!("l{index}.md"),
                0.0,
            );
            hit.chunk_id = format!("l{index}-0");
            hit.text = "exact phrase".into();
            hit.search_text = "exact phrase".into();
            hits.push(hit);
        }
        let store = FakeChunkStore { hits };
        let opts = GroundOpts {
            match_mode: GroundMatch::Phrase,
            output: GroundOutput::Counts,
            ..GroundOpts::default()
        };
        let resp = ground_union(
            "exact phrase",
            &[local, neighbor],
            &store,
            None,
            opts,
            Some("repo:local:wiki"),
        )
        .await
        .expect("counts ground_union");

        assert_eq!(resp.docs.len(), MAX_COUNTS_FILES);
        let mut local_kept = 0;
        for doc in resp.docs.values() {
            if doc.corpus == "repo:local:wiki" {
                local_kept += 1;
            }
        }
        assert_eq!(local_kept, 2, "reserved local slots must survive the cut");
    }

    /// AC3/no-op: `priority_corpus = None` must reproduce today's pure-score
    /// ordering — at an equal score, the tie falls back to the path-key
    /// comparator, with no favoritism toward either corpus.
    #[tokio::test]
    async fn ground_union_priority_corpus_none_is_a_no_op_on_ties() {
        // Both corpora share one root so the doc-key tie-break (which compares
        // absolute paths) is decided by the file name, not by two independent
        // random tempdir names — otherwise the assertion below is flaky.
        let root = tempfile::tempdir().expect("shared root");
        let local = priority_corpus_config(root.path(), "repo:local:wiki");
        let neighbor = priority_corpus_config(root.path(), "neighbor");

        let hits = vec![
            priority_hit(root.path(), "neighbor", "a_tied_neighbor.md", 0.5),
            priority_hit(root.path(), "repo:local:wiki", "z_tied_local.md", 0.5),
        ];
        let store = FakeChunkStore { hits };

        let opts = GroundOpts {
            top_files: 1,
            ..GroundOpts::default()
        };
        let resp = ground_union("spice", &[local, neighbor], &store, None, opts, None)
            .await
            .expect("ground_union with priority_corpus=None must succeed");

        assert_eq!(resp.docs.len(), 1);
        assert_eq!(
            resp.docs.values().next().expect("one doc kept").corpus,
            "neighbor",
            "with no priority_corpus, the tie must fall back to the unchanged path-key \
             tie-break (\"a_tied_neighbor.md\" < \"z_tied_local.md\"), not favor either corpus"
        );
    }

    /// Store double with no indexed rows. `indexed` is what the membership
    /// read returns; `fail_listing` makes that read fail.
    struct ColdStore {
        indexed: Option<HashSet<FileRef>>,
        fail_listing: bool,
    }

    #[async_trait]
    impl ChunkRetrieval for ColdStore {
        async fn retrieve_signals(
            &self,
            _corpus_key: &CorpusKey,
            _query: &str,
            _limit: usize,
        ) -> Result<SignalLists> {
            Ok(SignalLists::default())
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
            if self.fail_listing {
                return Err(HallouminateError::Search("membership read failed".into()));
            }
            Ok(self.indexed.clone())
        }
    }

    fn md_corpus(name: &str, dir: &std::path::Path) -> CorpusConfig {
        CorpusConfig {
            name: name.into(),
            paths: vec![dir.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".into()],
            exclude: Vec::new(),
            global: false,
        }
    }

    fn warning_codes(resp: &GroundResponse) -> Vec<&str> {
        resp.warnings.iter().map(|w| w.code.as_str()).collect()
    }

    #[tokio::test]
    async fn a_failed_membership_read_degrades_to_no_fallback_with_a_warning() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("cold.md"), "the quokkaherd is cold\n").expect("cold");
        let store = ColdStore {
            indexed: Some(HashSet::new()),
            fail_listing: true,
        };

        let resp = ground_union(
            "quokkaherd",
            &[md_corpus("docs", dir.path())],
            &store,
            None,
            GroundOpts::default(),
            None,
        )
        .await
        .expect("a membership failure must not fail ground");

        assert!(resp.docs.is_empty());
        assert_eq!(warning_codes(&resp), vec!["lexical-fallback-failed"]);
    }

    fn doc_in(corpus: &str, score: f64) -> DocFile {
        DocFile {
            summary: None,
            keywords: Vec::new(),
            status: None,
            last_verified: None,
            score,
            z_score: None,
            mtime: String::new(),
            corpus: corpus.into(),
            path: None,
            stale: false,
            chunks: Vec::new(),
            coverage: None,
        }
    }

    fn kept_keys(docs: &BTreeMap<String, DocFile>) -> Vec<&str> {
        docs.keys().map(String::as_str).collect()
    }

    #[test]
    fn local_reserve_never_promotes_a_fallback_doc_over_fused_docs() {
        let docs: BTreeMap<String, DocFile> = BTreeMap::from([
            ("a-fused".to_string(), doc_in("other", 0.9)),
            ("b-fused".to_string(), doc_in("other", 0.8)),
            ("c-fallback".to_string(), doc_in("local", 0.001)),
        ]);
        let fallback = HashSet::from(["c-fallback".to_string()]);

        let kept = cut_with_local_reserve(docs, 2, Some("local"), &fallback, |a, b| {
            rollup_order(Some("local"), a, b)
        });

        assert_eq!(kept_keys(&kept), vec!["a-fused", "b-fused"]);
    }

    #[test]
    fn fallback_docs_fill_only_the_slots_fused_docs_leave() {
        let docs: BTreeMap<String, DocFile> = BTreeMap::from([
            ("a-fused".to_string(), doc_in("other", 0.9)),
            ("b-fallback".to_string(), doc_in("local", 0.002)),
            ("c-fallback".to_string(), doc_in("local", 0.001)),
        ]);
        let fallback = HashSet::from(["b-fallback".to_string(), "c-fallback".to_string()]);

        let kept = cut_with_local_reserve(docs, 2, Some("local"), &fallback, |a, b| {
            rollup_order(Some("local"), a, b)
        });

        assert_eq!(kept_keys(&kept), vec!["a-fused", "b-fallback"]);
    }

    /// Fused hits for the warm corpus; every root reports its own indexed
    /// files, so only the warm corpus counts the shared file as indexed.
    struct WarmColdStore {
        warm_hits: FakeChunkStore,
        warm_file: String,
    }

    #[async_trait]
    impl ChunkRetrieval for WarmColdStore {
        async fn retrieve_signals(
            &self,
            corpus_key: &CorpusKey,
            query: &str,
            limit: usize,
        ) -> Result<SignalLists> {
            self.warm_hits
                .retrieve_signals(corpus_key, query, limit)
                .await
        }

        async fn retrieve_phrase(
            &self,
            corpus_key: &CorpusKey,
            phrase: &str,
            limit: usize,
        ) -> Result<Vec<SearchHit>> {
            self.warm_hits
                .retrieve_phrase(corpus_key, phrase, limit)
                .await
        }

        async fn indexed_file_refs(
            &self,
            corpus_key: &CorpusKey,
        ) -> Result<Option<HashSet<FileRef>>> {
            let mut indexed = HashSet::new();
            if corpus_key.name == "a-warm" {
                indexed.insert(FileRef::new(std::path::PathBuf::from(&self.warm_file)));
            }
            Ok(Some(indexed))
        }
    }

    #[tokio::test]
    async fn a_warm_fused_doc_keeps_its_slot_when_a_cold_corpus_falls_back_on_the_same_file() {
        let dir = tempfile::tempdir().expect("shared root");
        std::fs::write(dir.path().join("shared.md"), "the quokkaherd is shared\n").expect("file");
        let warm_hit = priority_hit(dir.path(), "a-warm", "shared.md", 0.5);
        let store = WarmColdStore {
            warm_file: warm_hit.file_ref.clone(),
            warm_hits: FakeChunkStore {
                hits: vec![warm_hit],
            },
        };
        let corpora = [
            priority_corpus_config(dir.path(), "a-warm"),
            priority_corpus_config(dir.path(), "z-cold"),
        ];
        let opts = GroundOpts {
            top_files: 1,
            ..GroundOpts::default()
        };

        let resp = ground_union("quokkaherd", &corpora, &store, None, opts, Some("z-cold"))
            .await
            .expect("ground_union");

        let kept: Vec<&str> = resp.docs.values().map(|doc| doc.corpus.as_str()).collect();
        assert_eq!(kept, vec!["a-warm"]);
    }

    fn file_ref_in(dir: &std::path::Path, name: &str) -> FileRef {
        FileRef::new(dir.canonicalize().expect("canonical dir").join(name))
    }

    fn key_of(corpus: &CorpusConfig) -> CorpusKey {
        corpus.corpus_keys().remove(0)
    }

    /// A supplied inventory replaces the walk and the membership read: the
    /// store would fail the listing and the disk holds an extra matching
    /// file, yet only the inventory's eligible file is searched.
    #[tokio::test]
    async fn a_supplied_inventory_replaces_the_walk_and_the_membership_read() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("cold.md"), "the quokkaherd is cold\n").expect("cold");
        std::fs::write(dir.path().join("other.md"), "the quokkaherd is other\n").expect("other");
        let corpus = md_corpus("docs", dir.path());
        let store = ColdStore {
            indexed: None,
            fail_listing: true,
        };
        let inventory = Inventory::from([(
            key_of(&corpus),
            RootInventory {
                eligible: Arc::new(HashSet::from([file_ref_in(dir.path(), "cold.md")])),
                indexed: IndexedFiles::Known(RootIndex {
                    files: Arc::new(HashSet::new()),
                    handle: None,
                }),
            },
        )]);

        let resp = ground_union_inventoried(
            "quokkaherd",
            &[corpus],
            &store,
            None,
            GroundOpts::default(),
            None,
            &inventory,
        )
        .await
        .expect("ground_union_inventoried");

        let paths: Vec<Option<&str>> = resp.docs.values().map(|doc| doc.path.as_deref()).collect();
        assert_eq!(paths, vec![Some("cold.md")]);
        assert_eq!(warning_codes(&resp), vec!["lexical-fallback"]);
    }

    /// A root whose eligible files all have indexed rows searches no
    /// unindexed file.
    #[tokio::test]
    async fn a_fully_indexed_root_adds_no_fallback_hits() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("cold.md"), "the quokkaherd is cold\n").expect("cold");
        let corpus = md_corpus("docs", dir.path());
        let store = ColdStore {
            indexed: None,
            fail_listing: false,
        };
        let covered = Arc::new(HashSet::from([file_ref_in(dir.path(), "cold.md")]));
        let inventory = Inventory::from([(
            key_of(&corpus),
            RootInventory {
                eligible: Arc::clone(&covered),
                indexed: IndexedFiles::Known(RootIndex {
                    files: covered,
                    handle: None,
                }),
            },
        )]);

        let resp = ground_union_inventoried(
            "quokkaherd",
            &[corpus],
            &store,
            None,
            GroundOpts::default(),
            None,
            &inventory,
        )
        .await
        .expect("ground_union_inventoried");

        assert!(resp.docs.is_empty());
        assert!(resp.warnings.is_empty(), "{:?}", warning_codes(&resp));
    }

    /// Counts retrievals that receive the handle from the one root read.
    #[derive(Default)]
    struct HandleStore {
        inner: FakeChunkStore,
        with_handle: std::sync::atomic::AtomicUsize,
        without_handle: std::sync::atomic::AtomicUsize,
    }

    impl HandleStore {
        fn note(&self, handle: Option<&crate::search::RootHandle>) {
            let counter = match handle {
                Some(_) => &self.with_handle,
                None => &self.without_handle,
            };
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl ChunkRetrieval for HandleStore {
        async fn retrieve_signals(
            &self,
            corpus_key: &CorpusKey,
            query: &str,
            limit: usize,
        ) -> Result<SignalLists> {
            self.inner.retrieve_signals(corpus_key, query, limit).await
        }

        async fn retrieve_phrase(
            &self,
            corpus_key: &CorpusKey,
            phrase: &str,
            limit: usize,
        ) -> Result<Vec<SearchHit>> {
            self.inner.retrieve_phrase(corpus_key, phrase, limit).await
        }

        async fn load_root_index(&self, _corpus_key: &CorpusKey) -> Result<Option<RootIndex>> {
            Ok(Some(RootIndex {
                files: Arc::new(HashSet::new()),
                handle: Some(crate::search::RootHandle::new(7_u8)),
            }))
        }

        async fn retrieve_signals_in(
            &self,
            corpus_key: &CorpusKey,
            query: &str,
            limit: usize,
            handle: Option<&crate::search::RootHandle>,
        ) -> Result<SignalLists> {
            self.note(handle);
            self.inner.retrieve_signals(corpus_key, query, limit).await
        }

        async fn retrieve_phrase_in(
            &self,
            corpus_key: &CorpusKey,
            phrase: &str,
            limit: usize,
            handle: Option<&crate::search::RootHandle>,
        ) -> Result<Vec<SearchHit>> {
            self.note(handle);
            self.inner.retrieve_phrase(corpus_key, phrase, limit).await
        }
    }

    #[tokio::test]
    async fn ground_hands_the_one_root_read_to_ranked_and_phrase_retrieval() {
        let dir = tempfile::tempdir().expect("dir");
        let corpus = md_corpus("docs", dir.path());
        for match_mode in [GroundMatch::Ranked, GroundMatch::Phrase] {
            let store = HandleStore::default();
            let opts = GroundOpts {
                match_mode,
                ..GroundOpts::default()
            };

            let listed = list_root_indexes(&corpus, &store).await;
            let mut inventory = Inventory::new();
            inventory.extend(assemble_inventory(listed, &[]));

            ground_union_inventoried(
                "quokkaherd",
                std::slice::from_ref(&corpus),
                &store,
                None,
                opts,
                None,
                &inventory,
            )
            .await
            .expect("ground_union_inventoried");

            let with = store.with_handle.load(std::sync::atomic::Ordering::SeqCst);
            let without = store
                .without_handle
                .load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!((with, without), (1, 0), "{match_mode:?} reuses the handle");
        }
    }

    fn paths_doc(corpus: &str, relative: &str, score: f64) -> DocFile {
        DocFile {
            summary: None,
            keywords: Vec::new(),
            status: None,
            last_verified: None,
            score,
            z_score: None,
            mtime: String::new(),
            corpus: corpus.into(),
            path: Some(relative.into()),
            stale: false,
            chunks: Vec::new(),
            coverage: None,
        }
    }

    #[test]
    fn into_paths_keeps_absolute_paths_when_roots_share_a_relative_path() {
        let mut docs = BTreeMap::new();
        docs.insert(
            "/a/guide.md".to_string(),
            paths_doc("docs", "guide.md", 0.9),
        );
        docs.insert(
            "/b/guide.md [docs]".to_string(),
            paths_doc("docs", "guide.md", 0.5),
        );
        docs.insert(
            "/a/other.md".to_string(),
            paths_doc("docs", "other.md", 0.4),
        );
        docs.insert(
            "/w/guide.md".to_string(),
            paths_doc("wiki", "guide.md", 0.3),
        );
        let response = GroundResponse {
            query: "q".into(),
            took_ms: 0,
            stats: Stats::default(),
            docs,
            files: Vec::new(),
            code: BTreeMap::new(),
            warnings: Vec::new(),
        };
        let response = into_paths(response, None);
        let mut got = Vec::new();
        for file in &response.files {
            got.push((file.corpus.as_str(), file.path.as_str()));
        }
        assert_eq!(
            got,
            vec![
                ("docs", "/a/guide.md"),
                ("docs", "/b/guide.md"),
                ("docs", "other.md"),
                ("wiki", "guide.md"),
            ]
        );
    }

    #[test]
    fn into_paths_keeps_a_literal_corpus_suffix_in_a_file_name() {
        let mut docs = BTreeMap::new();
        docs.insert(
            "/a/Release notes [docs]".to_string(),
            paths_doc("docs", "Release notes [docs]", 0.9),
        );
        docs.insert(
            "/b/Release notes [docs]".to_string(),
            paths_doc("docs", "Release notes [docs]", 0.8),
        );
        docs.insert(
            "/a/guide.md".to_string(),
            paths_doc("docs", "guide.md", 0.7),
        );
        docs.insert(
            "/b/guide.md [docs]".to_string(),
            paths_doc("docs", "guide.md", 0.6),
        );
        let response = GroundResponse {
            query: "q".into(),
            took_ms: 0,
            stats: Stats::default(),
            docs,
            files: Vec::new(),
            code: BTreeMap::new(),
            warnings: Vec::new(),
        };
        let response = into_paths(response, None);
        let mut got = Vec::new();
        for file in &response.files {
            got.push(file.path.as_str());
        }
        assert_eq!(
            got,
            vec![
                "/a/Release notes [docs]",
                "/b/Release notes [docs]",
                "/a/guide.md",
                "/b/guide.md",
            ]
        );
    }
}
