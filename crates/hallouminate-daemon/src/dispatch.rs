//! Daemon request dispatcher.
//!
//! Each handler:
//!   - resolves the target corpus via `effective_corpora` so derived
//!     `repo:{name}:wiki` / `repo:{name}:corpus` corpora are visible;
//!   - for mutating ops, takes the per-corpus mutex AND the global
//!     write-lane permit in that order via
//!     `DaemonState::acquire_mutation_guard` (the shared helper that
//!     replaces the open-coded `lock_corpus + acquire_owned` pattern every
//!     handler used to repeat);
//!   - returns a `DaemonResponse::Err(InvalidParams, ...)` for caller
//!     errors and `DaemonResponse::Err(Internal, ...)` for daemon faults.
//!
//! The corpus-selection / path-traversal / glob-validation / atomic-write
//! helpers live in `hallouminate_domain::corpus` and are shared with the
//! MCP tools transport, closing the maintenance liability of two divergent
//! forks (and the security asymmetry where the daemon was using
//! `tokio::fs::write` while MCP used `atomic_write_no_follow`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use futures_util::StreamExt;
use tokio::sync::OwnedSemaphorePermit;

use crate::report::{CorpusReport, IndexReport, QueuedIndexReport};
use crate::scan_cache::{SCAN_BUDGET, Walk};
use hallouminate_adapters::LanceStore;
use hallouminate_config::{Config, ResolvedLayers, resolve_for_cwd};
use hallouminate_domain::common::{
    CorpusConfig, CorpusKey, FileRef, Mtime, canonicalize_or_passthrough, expand_tilde,
};
#[cfg(test)]
use hallouminate_domain::corpus::FileEntry;
use hallouminate_domain::corpus::{ScannedFile, scan};
use hallouminate_domain::corpus::{
    SlugResolution, blake3_bytes, find_wikilinks, normalize_slug, resolve_slug, selection_warnings,
};
use hallouminate_domain::corpus::{
    WriteError, WriteErrorKind, atomic_write_no_follow, delete_no_follow,
    ensure_corpus_allows_file, first_corpus_root, list_corpus_files, pick_corpus, read_no_follow,
    resolve_read_root, safe_relative_path,
};
use hallouminate_domain::ground::warning_codes;
use hallouminate_domain::ground::{
    Format, GroundMatch, GroundOpts, GroundOutput, IndexedFiles, Inventory, RenderOpts,
    RootInventory, Warning, assemble_inventory, ground_union_inventoried, into_paths,
    list_root_indexes, render, trim_snippets, validate_shape,
};
use hallouminate_domain::indexer::HandlerRegistry;
use hallouminate_domain::indexer::{
    ApplyStats, ChunkStore, DEFAULT_BATCH_SIZE, IndexPlan, LaneError, LaneFuture, LaneGuard,
    MtimeCandidate, apply, apply_with_lane, index_corpus, plan,
};
#[cfg(test)]
use hallouminate_domain::repository::{RepoCorpusKind, repo_corpus_name};
use hallouminate_domain::repository::{RepositoryConfig, default_wiki_for_cwd};
use hallouminate_domain::search::validate_phrase;

use super::failure_log::escape_controls;
use super::ipc::{
    AddMarkdownBatchResult, AddMarkdownItem, AddMarkdownRequest, AddMarkdownResult, BUILD_IDENTITY,
    BacklinksRequest, BacklinksResult, CorpusEntry, CorpusStatsResult, DaemonRequest,
    DaemonRequestPayload, DaemonResponse, DeleteMarkdownRequest, DeleteMarkdownResult, ErrorKind,
    GroundRequest, GroundResult, IndexRequest, LineRange, ListFilesRequest, ListTreeRequest,
    ListTreeResult, PongResult, Position, ReadMarkdownRequest, ReadMarkdownResult,
};
use super::oplog;
use super::state::MAX_CONCURRENT_COVERAGE_CHECKS;
use super::state::{
    DaemonState, IdleClock, RequestResources, WorkClass, corpus_lock_keys, path_lock_keys,
};
use super::status;
use super::watch::{
    ConfigSource, RuntimeRegistration, blocking_watch_io, register_runtime_corpora,
};

pub async fn dispatch(state: &DaemonState, req: DaemonRequest) -> DaemonResponse {
    // Resolve per-request config layering on every request: discover the
    // repo-layer `.hallouminate/config.toml` under `req.cwd` and merge with
    // the boot baseline. Discovery / merge failures surface to the client as
    // `InvalidParams` so a misconfigured workspace produces a clean error
    // instead of a silent fall-back to baseline-only.
    //
    // `state.baseline_xdg_path()` carries the baseline's source path (the
    // XDG path, or the `--config PATH` override) so scalar-conflict
    // messages name the file the user actually has to edit — AC #7.
    // Shutdown, Ping, and Status are config-independent control ops: handle
    // them before `resolve_for_cwd` so a stop request (or a liveness /
    // version / health probe) works even when the client's cwd has no
    // discoverable repo config. Ping reports the daemon binary's build
    // identity (Curd C) so the MCP bootstrap can detect cross-version skew;
    // that probe must succeed regardless of the probing client's cwd, hence
    // the early return. Status reports daemon-wide state, so repository
    // discovery could only delay it or fail it.
    if let DaemonRequestPayload::Shutdown = req.payload {
        let _operation = oplog::stage("operation");
        state.shutdown_token().cancel();
        return DaemonResponse::ok(&"stopping");
    }
    if let DaemonRequestPayload::Ping = req.payload {
        let _operation = oplog::stage("operation");
        return DaemonResponse::ok(&PongResult {
            version: BUILD_IDENTITY.to_string(),
        });
    }
    if let DaemonRequestPayload::Status = req.payload {
        let _operation = oplog::stage("operation");
        return DaemonResponse::ok(&status::report(state));
    }
    let layout = stage_layout(&req.payload);
    let resolve = oplog::stage(match layout {
        StageLayout::Ground | StageLayout::Generic => "resolve",
        StageLayout::Mutation => "validate",
    });
    let req_cwd = req.cwd.clone();
    let (effective, layers) =
        match resolve_for_cwd(state.baseline(), &req.cwd, state.baseline_xdg_path()) {
            Ok(resolved) => resolved,
            Err(e) => return DaemonResponse::invalid_params(e.to_string()),
        };
    drop(resolve);
    let _operation = match layout {
        StageLayout::Ground | StageLayout::Mutation => None,
        StageLayout::Generic => Some(oplog::stage("operation")),
    };
    match req.payload {
        DaemonRequestPayload::Ping => {
            // Handled before `resolve_for_cwd` above; unreachable here.
            DaemonResponse::ok(&PongResult {
                version: BUILD_IDENTITY.to_string(),
            })
        }
        DaemonRequestPayload::Ground(req) => {
            handle_ground(state, &effective, &layers, &req_cwd, req).await
        }
        DaemonRequestPayload::Index(req) => handle_index(state, &effective, &layers, req).await,
        DaemonRequestPayload::ListCorpora => handle_list_corpora(&effective),
        DaemonRequestPayload::ListFiles(req) => handle_list_files(&effective, &req_cwd, req).await,
        DaemonRequestPayload::ListTree(req) => {
            handle_list_tree(state, &effective, &layers, &req_cwd, req).await
        }
        DaemonRequestPayload::AddMarkdown(req) => handle_add_markdown(state, &effective, req).await,
        DaemonRequestPayload::AddMarkdownBatch { corpus, items } => {
            handle_add_markdown_batch(state, &effective, corpus, items).await
        }
        DaemonRequestPayload::ReadMarkdown(req) => {
            handle_read_markdown(&effective, &req_cwd, req).await
        }
        DaemonRequestPayload::DeleteMarkdown(req) => {
            handle_delete_markdown(state, &effective, req).await
        }
        DaemonRequestPayload::Backlinks(req) => handle_backlinks(&effective, &req_cwd, req).await,
        DaemonRequestPayload::CorpusStats { corpus } => {
            handle_corpus_stats(state, &effective, &layers, &req_cwd, corpus).await
        }
        DaemonRequestPayload::Status => {
            // Handled before `resolve_for_cwd` above; unreachable here.
            DaemonResponse::ok(&status::report(state))
        }
        DaemonRequestPayload::Shutdown => {
            // Handled before `resolve_for_cwd` above; unreachable here.
            DaemonResponse::ok(&"stopping")
        }
    }
}

/// Stage spans of one operation in its `daemon_op` row.
enum StageLayout {
    /// `resolve`, then the stages the ground handler opens.
    Ground,
    /// Configuration resolution counts as `validate`; the handler opens the
    /// other stages.
    Mutation,
    /// `resolve`, then one `operation` stage.
    Generic,
}

fn stage_layout(payload: &DaemonRequestPayload) -> StageLayout {
    match payload {
        DaemonRequestPayload::Ground(_) => StageLayout::Ground,
        DaemonRequestPayload::AddMarkdown(_) | DaemonRequestPayload::AddMarkdownBatch { .. } => {
            StageLayout::Mutation
        }
        DaemonRequestPayload::Ping
        | DaemonRequestPayload::Index(_)
        | DaemonRequestPayload::ListCorpora
        | DaemonRequestPayload::ListFiles(_)
        | DaemonRequestPayload::ListTree(_)
        | DaemonRequestPayload::ReadMarkdown(_)
        | DaemonRequestPayload::DeleteMarkdown(_)
        | DaemonRequestPayload::Backlinks(_)
        | DaemonRequestPayload::CorpusStats { .. }
        | DaemonRequestPayload::Status
        | DaemonRequestPayload::Shutdown => StageLayout::Generic,
    }
}

fn effective_corpora(cfg: &Config) -> Result<Vec<CorpusConfig>, DaemonResponse> {
    cfg.effective_corpora()
        .map_err(|e| DaemonResponse::internal(e.to_string()))
}

/// Resolve and validate an explicit corpus + relative path for the *mutating*
/// wiki handlers (`add` / `delete`). Runs the shared preamble every one of them
/// repeated verbatim: pick the named corpus, require it be single-root (Curd B
/// — multi-root corpora are read/search-only), sandbox the caller-supplied
/// path, confirm the corpus's filters allow it, and pre-flight the wiki root
/// for symlink swaps. Returns `(corpus, root, relative)` on success, or the
/// exact `DaemonResponse` the handler would have returned at the failing step.
///
/// `read_markdown` uses [`validate_wiki_read_path`] instead — reads walk every
/// configured root so a file under `paths[1..]` stays reachable.
fn validate_wiki_path(
    corpora: &[CorpusConfig],
    corpus_name: &str,
    path: &str,
) -> Result<(CorpusConfig, std::path::PathBuf, std::path::PathBuf), DaemonResponse> {
    let corpus = pick_corpus(corpora, Some(corpus_name))
        .map_err(|e| DaemonResponse::invalid_params(e.into_inner()))?;
    let root = require_single_root(&corpus)?;
    let relative =
        safe_relative_path(path).map_err(|e| DaemonResponse::invalid_params(e.into_inner()))?;
    let dest = root.join(&relative);
    ensure_corpus_allows_file(&corpus, &dest)
        .map_err(|e| DaemonResponse::invalid_params(e.into_inner()))?;
    ensure_wiki_root_safe(&corpus).map_err(DaemonResponse::invalid_params)?;
    Ok((corpus, root, relative))
}

/// Read-side counterpart to [`validate_wiki_path`]. Picks the named corpus,
/// sandboxes the path, then resolves the relative path against *every*
/// configured root (Curd B) — so a file searchable under `paths[1..]` is also
/// readable, closing the split surface where multi-root corpora were
/// searchable-but-unreadable. The glob filter and wiki-root symlink pre-flight
/// run against the resolved root, preserving single-root behaviour exactly.
fn validate_wiki_read_path(
    corpora: &[CorpusConfig],
    corpus_name: &str,
    path: &str,
) -> Result<(CorpusConfig, std::path::PathBuf, std::path::PathBuf), DaemonResponse> {
    let corpus = pick_corpus(corpora, Some(corpus_name))
        .map_err(|e| DaemonResponse::invalid_params(e.into_inner()))?;
    let relative =
        safe_relative_path(path).map_err(|e| DaemonResponse::invalid_params(e.into_inner()))?;
    let root = resolve_read_root(&corpus, &relative)
        .map_err(|WriteError { kind, source }| map_read_error(kind, source, &relative))?;
    let dest = root.join(&relative);
    ensure_corpus_allows_file(&corpus, &dest)
        .map_err(|e| DaemonResponse::invalid_params(e.into_inner()))?;
    ensure_wiki_root_safe(&corpus).map_err(DaemonResponse::invalid_params)?;
    Ok((corpus, root, relative))
}

/// Resolve the single root of a corpus, or refuse loudly when it is multi-root.
///
/// Mutations (`add` / `delete`) target exactly one root; a
/// multi-root corpus has no canonical write destination, so the daemon rejects
/// the mutation at request time with an `InvalidParams` error explaining *why*
/// (the asymmetric "searchable but not writable" contract reads as a bug
/// otherwise). Config validation is intentionally left unchanged — multi-root
/// corpora stay loadable for search and read.
fn require_single_root(corpus: &CorpusConfig) -> Result<std::path::PathBuf, DaemonResponse> {
    if corpus.paths.len() == 1 {
        return first_corpus_root(corpus)
            .map_err(|e| DaemonResponse::invalid_params(e.into_inner()));
    }
    Err(DaemonResponse::invalid_params(format!(
        "corpus {:?} has {} roots; mutations (add/delete) require a \
         single-root corpus — multi-root corpora are read- and search-only",
        corpus.name,
        corpus.paths.len(),
    )))
}

/// Read-side corpus selection with wiki-defaulting.
///
/// When `requested` is `None`, try to default to `repo:{name}:wiki` for the
/// repository whose `path` contains `cwd` — that's the wiki the LLM is
/// actually working in. If no repository matches (or the derived corpus
/// isn't present), fall through to `pick_corpus`'s existing single-corpus /
/// ambiguity behavior. Mutating handlers do NOT use this — they require
/// an explicit corpus to avoid accidental writes to the wrong wiki.
fn pick_corpus_or_default(
    corpora: &[CorpusConfig],
    repositories: &[RepositoryConfig],
    cwd: &Path,
    requested: Option<&str>,
) -> Result<CorpusConfig, hallouminate_domain::corpus::SandboxError> {
    if requested.is_none()
        && let Some(name) = default_wiki_for_cwd(repositories, cwd)
        && let Some(found) = corpora.iter().find(|c| c.name == name).cloned()
    {
        return Ok(found);
    }
    pick_corpus(corpora, requested)
}

fn handle_list_corpora(cfg: &Config) -> DaemonResponse {
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let entries: Vec<CorpusEntry> = corpora
        .into_iter()
        .map(|c| CorpusEntry {
            name: c.name,
            paths: c.paths,
        })
        .collect();
    DaemonResponse::ok(&entries)
}

async fn handle_list_files(cfg: &Config, cwd: &Path, req: ListFilesRequest) -> DaemonResponse {
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let corpus =
        match pick_corpus_or_default(&corpora, &cfg.repositories, cwd, req.corpus.as_deref()) {
            Ok(c) => c,
            Err(e) => return DaemonResponse::invalid_params(e.into_inner()),
        };
    // Ensure wiki dir exists so an unindexed repository wiki doesn't error
    // out the first list call.
    ensure_paths_exist(&corpus).await;
    match list_corpus_files(&corpus) {
        Ok(entries) => DaemonResponse::ok(&entries),
        Err(e) => DaemonResponse::internal(e.to_string()),
    }
}

async fn handle_list_tree(
    state: &DaemonState,
    cfg: &Config,
    layers: &ResolvedLayers,
    cwd: &Path,
    req: ListTreeRequest,
) -> DaemonResponse {
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let corpus =
        match pick_corpus_or_default(&corpora, &cfg.repositories, cwd, req.corpus.as_deref()) {
            Ok(c) => c,
            Err(e) => return DaemonResponse::invalid_params(e.into_inner()),
        };
    let mut warnings: Vec<String> = Vec::new();
    if let Some(warning) = register_for_read(state, layers, &corpora, cfg) {
        warnings.push(warning);
    }
    ensure_paths_exist(&corpus).await;
    let root = match hallouminate_domain::corpus::build_corpus_tree(&corpus) {
        Ok(node) => node,
        Err(e) => return DaemonResponse::internal(e.to_string()),
    };
    DaemonResponse::ok(&ListTreeResult {
        corpus: corpus.name,
        root,
        warnings,
    })
}

async fn handle_corpus_stats(
    state: &DaemonState,
    cfg: &Config,
    layers: &ResolvedLayers,
    cwd: &Path,
    corpus: Option<String>,
) -> DaemonResponse {
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let corpus_cfg =
        match pick_corpus_or_default(&corpora, &cfg.repositories, cwd, corpus.as_deref()) {
            Ok(c) => c,
            Err(e) => return DaemonResponse::invalid_params(e.into_inner()),
        };
    let registration_warning = register_for_read(state, layers, &corpora, cfg);
    let res = match state.resources_for(cfg).await {
        Ok(r) => r,
        Err(e) => return DaemonResponse::internal(e.to_string()),
    };
    let store = &res.store;
    let mut indexed_files = 0;
    let mut total_chunks = 0;
    let mut last_indexed_ms = None;
    for corpus_key in corpus_cfg.corpus_keys() {
        let chunk_stats = match store.corpus_chunk_stats(&corpus_key).await {
            Ok(s) => s,
            Err(e) => return DaemonResponse::internal(e.to_string()),
        };
        indexed_files += chunk_stats.indexed_files;
        total_chunks += chunk_stats.total_chunks;
        last_indexed_ms = last_indexed_ms.max(chunk_stats.last_indexed_ms);
    }
    let (covered, total) = match corpus_coverage(state, store, &corpus_cfg).await {
        Ok(c) => c,
        Err(e) => return DaemonResponse::internal(e.to_string()),
    };
    let unindexed_files = total - covered;
    // The walk is synchronous (ignore::WalkBuilder); keep it off the async
    // worker, mirroring `corpus_coverage` above.
    let warnings_cfg = corpus_cfg.clone();
    let mut warnings: Vec<String> =
        match tokio::task::spawn_blocking(move || selection_warnings(&warnings_cfg)).await {
            Ok(Ok(warnings)) => warnings.iter().map(|w| w.to_string()).collect(),
            Ok(Err(e)) => return DaemonResponse::internal(e.to_string()),
            Err(e) => return DaemonResponse::internal(e.to_string()),
        };
    warnings.extend(registration_warning);
    DaemonResponse::ok(&CorpusStatsResult {
        corpus: corpus_cfg.name,
        indexed_files,
        total_chunks,
        last_indexed_ms,
        unindexed_files,
        warnings,
    })
}

/// Whether a corpus walk hit the scan budget.
enum ScanTimedOut {
    Yes,
    No,
}

/// Whether a walk waits for its result or gives up at the scan budget.
#[derive(Clone, Copy)]
enum WalkBudget {
    Bounded,
    Unbounded,
}

/// Whether an inventory builds the per-root eligible file sets that the
/// lexical fallback reads.
#[derive(Clone, Copy)]
enum EligibleSets {
    Build,
    Skip,
}

/// One corpus's file sets for one request.
struct CorpusInventory {
    /// One entry per root. A root whose walk gave no files, or whose files
    /// the index already covers, has an empty `eligible` set, so it gets no
    /// lexical fallback.
    roots: Vec<(CorpusKey, RootInventory)>,
    /// `(covered, total)`, or the reason the walk or listing gave no count.
    coverage: anyhow::Result<(u64, u64)>,
    scan_timed_out: ScanTimedOut,
}

/// Walks `corpus` once and lists each of its roots once.
///
/// `total` counts the scanned files. `covered` counts the scanned files that
/// have indexed rows under any root of the corpus.
async fn corpus_inventory(
    state: &DaemonState,
    store: &LanceStore,
    corpus_cfg: &CorpusConfig,
    budget: WalkBudget,
    eligible: EligibleSets,
) -> CorpusInventory {
    ensure_paths_exist(corpus_cfg).await;
    let walking = async {
        let cache = state.scan_cache();
        match budget {
            WalkBudget::Bounded => cache.walk(corpus_cfg).await.ok(),
            WalkBudget::Unbounded => Some(cache.walk_to_end(corpus_cfg).await),
        }
    };
    let listing = async {
        #[cfg(test)]
        let coverage_probe = state.coverage_probe();
        #[cfg(test)]
        coverage_probe.note_store_request();
        let _permit = state.coverage_listing_gate().acquire().await;
        #[cfg(test)]
        let _store_phase = coverage_probe.enter_store();
        #[cfg(test)]
        coverage_probe.wait_for_store_release().await;
        list_root_indexes(corpus_cfg, store).await
    };
    let (walked, listed) = tokio::join!(walking, listing);

    let (files, coverage, scan_timed_out) = match walked {
        Some(Walk::Files(files)) => {
            let coverage = count_covered(&files, &listed);
            (Some(files), coverage, ScanTimedOut::No)
        }
        Some(Walk::ScanFailed(reason)) => (
            None,
            Err(anyhow::anyhow!(reason.to_string())),
            ScanTimedOut::No,
        ),
        Some(Walk::TaskFailed) => (
            None,
            Err(anyhow::anyhow!("the corpus walk task failed")),
            ScanTimedOut::No,
        ),
        None => (
            None,
            Err(anyhow::anyhow!("the corpus walk timed out")),
            ScanTimedOut::Yes,
        ),
    };
    let fallback_files: &[ScannedFile] = match (eligible, &files, &coverage) {
        (EligibleSets::Skip, _, _) | (EligibleSets::Build, None, _) => &[],
        (EligibleSets::Build, Some(_), Ok((covered, total))) if covered == total => &[],
        (EligibleSets::Build, Some(files), _) => files.as_slice(),
    };
    CorpusInventory {
        roots: assemble_inventory(listed, fallback_files),
        coverage,
        scan_timed_out,
    }
}

/// Counts the scanned files that have indexed rows under any listed root.
fn count_covered(
    files: &[ScannedFile],
    listed: &[(CorpusKey, IndexedFiles)],
) -> anyhow::Result<(u64, u64)> {
    let mut indexed_sets = Vec::with_capacity(listed.len());
    for (_, indexed) in listed {
        match indexed {
            IndexedFiles::Known(index) => indexed_sets.push(&index.files),
            IndexedFiles::Unknown => {
                return Err(anyhow::anyhow!("the store cannot list its indexed files"));
            }
            IndexedFiles::ListingFailed(reason) => {
                return Err(anyhow::anyhow!("listing indexed files failed: {reason}"));
            }
        }
    }
    let mut covered = 0_u64;
    for scanned in files {
        for set in &indexed_sets {
            if set.contains(&scanned.file) {
                covered += 1;
                break;
            }
        }
    }
    Ok((covered, files.len() as u64))
}

/// On-disk vs. indexed coverage for one corpus, aggregated across its roots.
/// Returns `(covered, total)`: `total` in-scope files present on disk, and
/// `covered` how many of them are embedded in the index.
async fn corpus_coverage(
    state: &DaemonState,
    store: &LanceStore,
    corpus_cfg: &CorpusConfig,
) -> anyhow::Result<(u64, u64)> {
    corpus_inventory(
        state,
        store,
        corpus_cfg,
        WalkBudget::Unbounded,
        EligibleSets::Skip,
    )
    .await
    .coverage
}

/// Ceiling on the candidate pool a single request may ask for.
///
/// `limit` arrives unvalidated from the client and sizes both the candidate
/// pool and the ripgrep hit budget, so an unbounded value lets one request
/// steer how much work the daemon does. 1000 is far above any useful pool --
/// the config default is 50.
const MAX_GROUND_LIMIT: usize = 1000;

/// Resolve per-request ground options, falling back to configured defaults
/// for anything the request leaves unset.
fn ground_opts(cfg: &Config, req: &GroundRequest) -> GroundOpts {
    GroundOpts {
        top_files: req.top_files.unwrap_or(cfg.search.top_files_default),
        chunks_per_file: req
            .chunks_per_file
            .unwrap_or(cfg.search.chunks_per_file_default),
        limit: req
            .limit
            .unwrap_or(cfg.search.limit_default)
            .min(MAX_GROUND_LIMIT),
        rerank_timeout: Duration::from_millis(cfg.search.rerank_timeout_ms),
        footnote_mode: req.footnote_mode,
        match_mode: req.match_mode,
        group_by: req.group_by,
        output: req.output,
    }
}

/// Registers this request's corpora with the live watcher, deriving the
/// `ConfigSource` from the resolved layers.
fn register_for_request(
    state: &DaemonState,
    layers: &ResolvedLayers,
    corpora: &[CorpusConfig],
    cfg: &Config,
) -> Result<RuntimeRegistration, String> {
    blocking_watch_io(|| register_runtime_corpora(state, layers.repo_path.as_deref(), corpora, cfg))
}

/// Registers corpora for a read tool without failing the read. Unlike
/// `ground`, which rejects a conflicting registration, a read tool answers
/// anyway. It logs the conflict and returns it as an
/// `index-registration-conflict` warning for the response.
fn register_for_read(
    state: &DaemonState,
    layers: &ResolvedLayers,
    corpora: &[CorpusConfig],
    cfg: &Config,
) -> Option<String> {
    let Err(error) = register_for_request(state, layers, corpora, cfg) else {
        return None;
    };
    tracing::warn!(
        target: "hallouminate::daemon",
        error = %error,
        "watcher registration skipped for read request",
    );
    Some(format!("index-registration-conflict: {error}"))
}

/// The grounded corpora's file sets for one request, with the warnings
/// that the walks and listings raise.
///
/// Each corpus is walked once and each root is listed once. The coverage
/// counts and the lexical fallback both read these sets.
struct RequestInventory {
    inventory: Inventory,
    scan_warnings: Vec<Warning>,
    coverage_warnings: Vec<Warning>,
}

/// Builds the [`RequestInventory`] for `targets` and renders the
/// "index-coverage" warnings (#427 part 2) for any corpus whose index trails
/// its on-disk listing. Corpora run concurrently, so a union request pays for
/// its slowest corpus, not the sum of every corpus.
async fn request_inventory(
    state: &DaemonState,
    store: &LanceStore,
    targets: &[CorpusConfig],
    eligible: EligibleSets,
) -> RequestInventory {
    let mut pending = Vec::with_capacity(targets.len());
    for corpus in targets {
        pending.push(corpus_inventory(
            state,
            store,
            corpus,
            WalkBudget::Bounded,
            eligible,
        ));
    }
    let corpus_inventories: Vec<CorpusInventory> = futures_util::stream::iter(pending)
        .buffered(MAX_CONCURRENT_COVERAGE_CHECKS)
        .collect()
        .await;
    let mut request = RequestInventory {
        inventory: Inventory::new(),
        scan_warnings: Vec::new(),
        coverage_warnings: Vec::new(),
    };
    for (corpus, corpus_inventory) in targets.iter().zip(corpus_inventories) {
        let CorpusInventory {
            roots,
            coverage,
            scan_timed_out,
        } = corpus_inventory;
        request.inventory.extend(roots);
        match scan_timed_out {
            ScanTimedOut::Yes => request.scan_warnings.push(Warning {
                code: warning_codes::LEXICAL_FALLBACK_SCAN_TIMEOUT.to_string(),
                message: format!(
                    "indexable-file scan of corpus {} timed out after {} ms; skipping its lexical fallback",
                    corpus.name,
                    SCAN_BUDGET.as_millis()
                ),
            }),
            ScanTimedOut::No => {}
        }
        match coverage {
            Ok((covered, total)) if covered < total => {
                let root = first_corpus_root(corpus)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| corpus.name.clone());
                request.coverage_warnings.push(Warning {
                    code: warning_codes::INDEX_COVERAGE.to_string(),
                    message: format!(
                        "index coverage {covered}/{total} files for {} at {root} — run `index` to build",
                        corpus.name
                    ),
                });
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    %error,
                    corpus = %corpus.name,
                    "coverage check failed; omitting coverage warning for this corpus",
                );
            }
        }
    }
    request
}

/// Renders the watch registry's recovery advisories for `source`'s
/// registrations into "index-reconciliation" warnings. A missing folder is
/// optional: only a request pinned to its corpus hears about it, and a corpus
/// with no folder at all has no index work to report.
fn collect_recovery_warnings(
    state: &DaemonState,
    source: &ConfigSource,
    coverage_targets: &[CorpusConfig],
    pinned: Option<&CorpusConfig>,
    missing_by_corpus: &HashMap<String, Vec<PathBuf>>,
) -> Vec<Warning> {
    let mut present = Vec::new();
    for corpus in coverage_targets {
        let missing = missing_by_corpus.get(&corpus.name).map_or(0, Vec::len);
        if missing == 0 || missing < corpus.paths.len() {
            present.push(corpus.clone());
        }
    }
    let mut warnings = Vec::new();
    if let Some(corpus) = pinned
        && let Some(paths) = missing_by_corpus.get(&corpus.name)
    {
        for path in paths {
            warnings.push(Warning {
                code: warning_codes::INDEX_RECONCILIATION.to_string(),
                message: format!("{}: folder does not exist: {}", corpus.name, path.display()),
            });
        }
    }
    for (corpus, message) in state
        .watch_registry()
        .recovery_warnings_for(source, &present)
    {
        warnings.push(Warning {
            code: warning_codes::INDEX_RECONCILIATION.to_string(),
            message: format!("{corpus}: {message}"),
        });
    }
    warnings
}

async fn handle_ground(
    state: &DaemonState,
    cfg: &Config,
    layers: &ResolvedLayers,
    cwd: &Path,
    req: GroundRequest,
) -> DaemonResponse {
    let resolve = oplog::stage("resolve");
    match req.match_mode {
        GroundMatch::Ranked => {}
        GroundMatch::Phrase => {
            if let Err(error) = validate_phrase(&req.query) {
                return DaemonResponse::invalid_params(error.to_string());
            }
        }
    }
    if let Err(error) = validate_shape(req.match_mode, req.output) {
        return DaemonResponse::invalid_params(error.to_string());
    }
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let RuntimeRegistration {
        source,
        limit_reached: registration_limit_reached,
        queued: _,
        missing_by_corpus,
    } = match register_for_request(state, layers, &corpora, cfg) {
        Ok(result) => result,
        Err(error) => return DaemonResponse::invalid_params(error),
    };
    // Union ground (#106, #425): every corpus-less request fans the query
    // across EVERY effective corpus and merges into one re-ranked set, whether
    // cwd sits above all repos or inside one (the repo's own wiki is just one
    // more corpus in that set, ranked first via `priority_corpus` below). Only
    // an explicit `corpus` takes the single-corpus path below.
    let union = req.corpus.is_none();
    let single_corpus = if union {
        None
    } else {
        match pick_corpus_or_default(&corpora, &cfg.repositories, cwd, req.corpus.as_deref()) {
            Ok(c) => Some(c),
            Err(e) => return DaemonResponse::invalid_params(e.into_inner()),
        }
    };
    let grounded: &[CorpusConfig] = match &single_corpus {
        Some(corpus) => std::slice::from_ref(corpus),
        None => &corpora,
    };
    let res = match state.resources_for(cfg).await {
        Ok(r) => r,
        Err(e) => return DaemonResponse::internal(e.to_string()),
    };
    drop(resolve);
    let store = &res.store;
    if cfg.search.cold_wait_ms > 0 {
        let _cold_wait = oplog::stage("cold_wait");
        let wait = Duration::from_millis(cfg.search.cold_wait_ms);
        let waited_from = std::time::Instant::now();
        let completed = state
            .watch_registry()
            .wait_first_reconcile(&source, grounded, wait)
            .await;
        tracing::debug!(
            target: "hallouminate::daemon",
            waited_ms = u64::try_from(waited_from.elapsed().as_millis()).unwrap_or(u64::MAX),
            completed,
            "ground cold wait finished",
        );
    }
    // A retry during the search can clear the warning after we read stale rows.
    let recovery_warnings = collect_recovery_warnings(
        state,
        &source,
        grounded,
        single_corpus.as_ref(),
        &missing_by_corpus,
    );
    let opts = ground_opts(cfg, &req);
    let eligible = match req.match_mode {
        GroundMatch::Ranked => EligibleSets::Build,
        GroundMatch::Phrase => EligibleSets::Skip,
    };
    let inventory_stage = oplog::stage("inventory");
    let RequestInventory {
        inventory,
        scan_warnings,
        coverage_warnings,
    } = request_inventory(state, store, grounded, eligible).await;
    drop(inventory_stage);

    // Crossencoder admission is best-effort. Construction and rerank run
    // inside the ground timeout, and busy or failed slots use fusion fallback.
    // Unconfigured paths return Ok(None) and skip reranking entirely. Phrase
    // mode never reranks, so it skips admission and its unavailable warning.
    let mut crossencoder_unavailable = false;
    let crossencoder = match req.match_mode {
        GroundMatch::Phrase => None,
        GroundMatch::Ranked => match state.crossencoder(cfg.search.crossencoder.as_deref()) {
            Ok(g) => g,
            Err(e) => {
                crossencoder_unavailable = true;
                tracing::warn!(
                    target: "hallouminate::daemon",
                    error = %e,
                    "crossencoder unavailable for this request; falling back to fusion-only ranking",
                );
                None
            }
        },
    };
    // #139: moved (not borrowed) into a `Box<dyn Crossencoder>` so `ground`/
    // `ground_union` can hand it to `spawn_blocking` for the rerank timeout.
    let crossencoder_box: Option<Box<dyn hallouminate_domain::search::Crossencoder>> =
        crossencoder.map(|g| Box::new(g) as Box<dyn hallouminate_domain::search::Crossencoder>);

    let priority_corpus = match &single_corpus {
        Some(_) => None,
        None => default_wiki_for_cwd(&cfg.repositories, cwd),
    };
    let response = ground_union_inventoried(
        &req.query,
        grounded,
        store.as_ref(),
        crossencoder_box,
        opts,
        priority_corpus.as_deref(),
        &inventory,
    )
    .await;
    let mut response = match response {
        Ok(r) => r,
        Err(e) => return ground_failure_response(&e),
    };
    let _render = oplog::stage("render");
    if crossencoder_unavailable {
        response.warnings.push(Warning {
            code: warning_codes::CROSSENCODER_UNAVAILABLE.to_string(),
            message: "crossencoder unavailable; falling back to fusion-only ranking".to_string(),
        });
    }

    // #135: stale-index detection.
    mark_stale(&mut response).await;
    let mut response = match req.output {
        GroundOutput::Paths => into_paths(response, priority_corpus.as_deref()),
        GroundOutput::Hits | GroundOutput::Counts => response,
    };

    // Surface the cross-repo resolution advisories (name-collision shadowing)
    // on the union response so the merge is auditable rather than silent.
    if union {
        for w in &layers.warnings {
            response.warnings.push(Warning {
                code: warning_codes::CROSS_REPO_UNION.to_string(),
                message: w.clone(),
            });
        }
    }

    for w in &layers.path_warnings {
        response.warnings.push(Warning {
            code: warning_codes::CONFIG_PATH_OUTSIDE_REPO.to_string(),
            message: w.clone(),
        });
    }

    response.warnings.extend(scan_warnings);
    response.warnings.extend(coverage_warnings);
    if registration_limit_reached {
        response.warnings.push(Warning {
            code: warning_codes::INDEX_RECONCILIATION.to_string(),
            message: format!(
                "watcher registration limit reached for source {source}; one or more corpora are not watched"
            ),
        });
    }

    response.warnings.extend(recovery_warnings);

    let response = if let Some(limit) = req.snippet_chars {
        trim_snippets(&response, limit)
    } else {
        response
    };
    ground_result(response)
}

fn ground_result(response: hallouminate_domain::ground::GroundResponse) -> DaemonResponse {
    let outline = |response: &hallouminate_domain::ground::GroundResponse| {
        render(response, Format::Outline, &RenderOpts::default())
    };
    let mut result = GroundResult {
        outline: outline(&response),
        response,
    };
    let mut has_dates = false;
    let mut has_statuses = false;
    for doc in result.response.docs.values() {
        has_dates |= doc.last_verified.is_some();
        has_statuses |= doc.status.is_some();
    }

    let reply = DaemonResponse::ok(&result);
    if (!has_dates && !has_statuses) || ground_frame_fits(&reply) {
        return reply;
    }
    drop(reply);
    if has_dates {
        for doc in result.response.docs.values_mut() {
            doc.last_verified = None;
        }
        result.outline = outline(&result.response);
        let reply = DaemonResponse::ok(&result);
        if !has_statuses || ground_frame_fits(&reply) {
            return reply;
        }
    }
    for doc in result.response.docs.values_mut() {
        doc.status = None;
    }
    result.outline = outline(&result.response);
    DaemonResponse::ok(&result)
}

fn ground_frame_fits(reply: &DaemonResponse) -> bool {
    serde_json::to_writer(
        FrameBudget {
            remaining: crate::framing::MAX_IPC_LINE_BYTES - 1,
        },
        reply,
    )
    .is_ok()
}

struct FrameBudget {
    remaining: usize,
}

impl std::io::Write for FrameBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Builds the Ground error response without echoing queries.
fn ground_failure_response(
    error: &hallouminate_domain::common::HallouminateError,
) -> DaemonResponse {
    use hallouminate_domain::common::HallouminateError;
    let (class, echoes_query) = match error {
        HallouminateError::Io(_) => ("io", false),
        HallouminateError::Db(_) => ("db", false),
        HallouminateError::StoreSchemaStale { .. } => ("store schema", false),
        HallouminateError::Embed(_) => ("embed", true),
        HallouminateError::Config(_) => ("config", true),
        HallouminateError::Indexer(_) => ("indexer", true),
        HallouminateError::Search(_) => ("search", true),
    };
    if echoes_query {
        DaemonResponse::internal(format!("ground failed ({class} error)"))
    } else {
        DaemonResponse::internal(format!("ground failed ({class} error): {error}"))
    }
}

/// Map a mutation-guard acquisition failure onto the wire. The Hard-debt
/// bounded-wait expiry is the one retryable case (curd 2's backpressure gate
/// emits exactly `RETRYABLE_HARD_DEBT`); everything else stays `Internal`.
fn mutation_guard_err(msg: impl Into<String>) -> DaemonResponse {
    let msg = msg.into();
    if msg == super::backpressure::RETRYABLE_HARD_DEBT {
        DaemonResponse::retryable(msg)
    } else {
        DaemonResponse::internal(msg)
    }
}

async fn handle_index(
    state: &DaemonState,
    cfg: &Config,
    layers: &ResolvedLayers,
    req: IndexRequest,
) -> DaemonResponse {
    // Reject ad-hoc paths_from unconditionally: the daemon protocol does not
    // accept it yet, and silently ignoring the field when a corpus is also
    // selected would let MCP clients believe the path list landed.
    if req.paths_from.is_some() {
        return DaemonResponse::invalid_params("paths_from is not supported via the daemon yet");
    }
    if req.background && req.strict {
        return DaemonResponse::invalid_params(
            "strict is not supported with background; the queued index cannot fail on a missing root",
        );
    }
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let selected: Vec<CorpusConfig> = if let Some(name) = req.corpus.as_deref() {
        match corpora.iter().find(|c| c.name == name) {
            Some(c) => vec![c.clone()],
            None => {
                return DaemonResponse::invalid_params(format!(
                    "corpus {name:?} not found in config"
                ));
            }
        }
    } else {
        if corpora.is_empty() {
            // Pre-daemon CLI/MCP treated "no corpora configured" as invalid
            // input. Match that shape so a misconfigured daemon doesn't
            // silently report "index ok" with zero work done.
            return DaemonResponse::invalid_params(
                "no corpora configured; add [[corpus]] or [[repository]] to config",
            );
        }
        corpora.clone()
    };

    if req.background {
        // Same registration path as ground, so a conflicting registration
        // fails the request instead of queuing nothing. The watcher pump
        // runs the catch-up; this reply does not wait for it.
        let registration = match register_for_request(state, layers, &selected, cfg) {
            Ok(result) => result,
            Err(error) => return DaemonResponse::invalid_params(error),
        };
        return DaemonResponse::ok(&QueuedIndexReport {
            acknowledged: true,
            queued: registration.queued,
            registration_limit_reached: registration.limit_reached,
        });
    }

    let res = match state.resources_for(cfg).await {
        Ok(r) => r,
        Err(e) => return DaemonResponse::internal(e.to_string()),
    };
    let store = &res.store;
    let registry = state.make_registry();

    let mut report = IndexReport::default();
    for corpus in selected {
        let guard = match state
            .acquire_mutation_guard(&corpus_lock_keys(&corpus))
            .await
        {
            Ok(g) => g,
            Err(msg) => return mutation_guard_err(msg),
        };
        ensure_paths_exist(&corpus).await;
        let missing = hallouminate_domain::corpus::missing_roots(&corpus);
        if !missing.is_empty() {
            let roots = missing
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            if req.strict {
                return DaemonResponse::invalid_params(format!(
                    "corpus {:?}: root {roots} does not exist",
                    corpus.name
                ));
            }
            report.warnings.push(format!(
                "corpus {:?}: root {roots} does not exist; skipped",
                corpus.name
            ));
            continue;
        }
        let stats = match index_corpus(&corpus, store.as_ref(), &registry).await {
            Ok(s) => s,
            Err(e) => return DaemonResponse::internal(e.to_string()),
        };
        drop(guard);
        report
            .corpora
            .push(CorpusReport::from_stats(corpus.name.clone(), stats));
    }
    DaemonResponse::ok(&report)
}

/// Classify the edit mode from the request. Returns an error response if more
/// than one mode selector is set.
enum EditMode {
    WholeFile,
    UnderHeading(String, Position),
    ReplaceLines(LineRange),
    ReplaceMatch(String),
}

fn classify_edit_mode(req: &AddMarkdownRequest) -> Result<EditMode, DaemonResponse> {
    let count = req.under_heading.is_some() as u8
        + req.replace_lines.is_some() as u8
        + req.replace_match.is_some() as u8;
    if count > 1 {
        return Err(DaemonResponse::invalid_params(
            "set at most one of under_heading / replace_lines / replace_match",
        ));
    }
    if let Some(h) = &req.under_heading {
        return Ok(EditMode::UnderHeading(h.clone(), req.position));
    }
    if let Some(r) = req.replace_lines {
        return Ok(EditMode::ReplaceLines(r));
    }
    if let Some(n) = &req.replace_match {
        return Ok(EditMode::ReplaceMatch(n.clone()));
    }
    Ok(EditMode::WholeFile)
}

/// Read an existing file for edit-mode operations, mapping [`WriteErrorKind`]
/// to the appropriate response so each edit-mode arm reduces to a single
/// `read_existing_text(...).await` call with an early-return on error.
///
/// `mode_label` appears in the "requires an existing file" message (e.g.
/// `"under_heading"`) so the caller knows which field triggered the read.
async fn read_existing_text(
    root: std::path::PathBuf,
    rel: std::path::PathBuf,
    mode_label: &str,
) -> Result<String, DaemonResponse> {
    let rel_disp = rel.display().to_string();
    let raw = match tokio::task::spawn_blocking(move || read_no_follow(&root, &rel)).await {
        Ok(Ok(b)) => b,
        Ok(Err(WriteError { kind, source })) => {
            return Err(match kind {
                WriteErrorKind::Io => {
                    if source.kind() == std::io::ErrorKind::NotFound {
                        DaemonResponse::invalid_params(format!(
                            "{mode_label} requires an existing file; {rel_disp} not found"
                        ))
                    } else {
                        DaemonResponse::internal(format!("failed to read {rel_disp}: {source}"))
                    }
                }
                WriteErrorKind::Symlink | WriteErrorKind::InvalidPath => {
                    DaemonResponse::invalid_params(format!("refusing unsafe path {rel_disp}"))
                }
                WriteErrorKind::Exists => DaemonResponse::internal(format!(
                    "unexpected Exists variant on read of {rel_disp}"
                )),
            });
        }
        Err(e) => {
            return Err(DaemonResponse::internal(format!("read task panicked: {e}")));
        }
    };
    String::from_utf8(raw)
        .map_err(|_| DaemonResponse::invalid_params("existing file is not valid UTF-8".to_string()))
}

async fn handle_add_markdown_batch(
    state: &DaemonState,
    cfg: &Config,
    corpus: String,
    items: Vec<AddMarkdownItem>,
) -> DaemonResponse {
    if !(1..=20).contains(&items.len()) {
        return DaemonResponse::invalid_params("items must contain 1–20 entries");
    }
    let mut requests = Vec::with_capacity(items.len());
    for AddMarkdownItem {
        path,
        content,
        overwrite,
        under_heading,
        position,
        replace_lines,
        replace_match,
    } in items
    {
        let request = AddMarkdownRequest {
            corpus: corpus.clone(),
            path,
            content,
            overwrite,
            under_heading,
            position,
            replace_lines,
            replace_match,
        };
        if let Err(response) = classify_edit_mode(&request) {
            return response;
        }
        requests.push(request);
    }
    let mut results = Vec::with_capacity(requests.len());
    for (index, request) in requests.into_iter().enumerate() {
        let path = request.path.clone();
        let response = handle_add_markdown(state, cfg, request).await;
        super::failure_log::log_item_error_response(
            Some("add_markdown_batch"),
            Some(super::failure_log::BatchItem { index, path: &path }),
            &response,
        );
        results.push(response);
    }
    DaemonResponse::ok(&AddMarkdownBatchResult { results })
}

async fn handle_add_markdown(
    state: &DaemonState,
    cfg: &Config,
    mut req: AddMarkdownRequest,
) -> DaemonResponse {
    let validate = oplog::stage("validate");
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (corpus, root, relative) = match validate_wiki_path(&corpora, &req.corpus, &req.path) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    // ── mode dispatch ────────────────────────────────────────────────────────
    let mode = match classify_edit_mode(&req) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    drop(validate);

    // Acquire the per-corpus mutation guard before any read-modify-write so the
    // entire read → compose → write sequence is atomic. Without this ordering
    // two concurrent edit-mode calls (or an edit racing a whole-file overwrite)
    // would both read the same pre-edit snapshot and the second write would
    // clobber the first silently — the classic lost-update bug.
    let lock_keys = path_lock_keys(&corpus, &root.join(&relative));
    let guard = match timed_step(
        "mutation_guard_wait",
        state.acquire_mutation_guard(&lock_keys),
    )
    .await
    {
        Ok(g) => g,
        Err(msg) => return mutation_guard_err(msg),
    };

    let res = match timed_step("resources_for", state.resources_for(cfg)).await {
        Ok(r) => r,
        Err(e) => return DaemonResponse::internal(e.to_string()),
    };

    let force_overwrite = match mode {
        EditMode::WholeFile => {
            // Unchanged whole-file path; `overwrite` governs as before.
            req.overwrite
        }
        EditMode::UnderHeading(heading, position) => {
            let _edit = oplog::stage("edit");
            let existing =
                match read_existing_text(root.clone(), relative.clone(), "under_heading").await {
                    Ok(s) => s,
                    Err(resp) => return resp,
                };
            req.content = match hallouminate_domain::corpus::splice_under_heading(
                &existing,
                &heading,
                position,
                &req.content,
            ) {
                Ok(s) => s,
                Err(hallouminate_domain::corpus::SectionError::NotFound) => {
                    return DaemonResponse::invalid_params(format!(
                        "heading '{heading}' not found in {}",
                        relative.display()
                    ));
                }
                Err(hallouminate_domain::corpus::SectionError::Duplicate) => {
                    return DaemonResponse::invalid_params(format!(
                        "heading '{heading}' is ambiguous in {}",
                        relative.display()
                    ));
                }
            };
            true
        }
        EditMode::ReplaceLines(range) => {
            let _edit = oplog::stage("edit");
            let existing =
                match read_existing_text(root.clone(), relative.clone(), "replace_lines").await {
                    Ok(s) => s,
                    Err(resp) => return resp,
                };
            req.content = match hallouminate_domain::corpus::replace_line_range(
                &existing,
                range,
                &req.content,
            ) {
                Ok(s) => s,
                Err(hallouminate_domain::corpus::RangeError::OutOfRange) => {
                    return DaemonResponse::invalid_params("line range out of range".to_string());
                }
                Err(hallouminate_domain::corpus::RangeError::Inverted) => {
                    return DaemonResponse::invalid_params("start > end".to_string());
                }
            };
            true
        }
        EditMode::ReplaceMatch(needle) => {
            let _edit = oplog::stage("edit");
            let existing =
                match read_existing_text(root.clone(), relative.clone(), "replace_match").await {
                    Ok(s) => s,
                    Err(resp) => return resp,
                };
            req.content = match hallouminate_domain::corpus::replace_unique_match(
                &existing,
                &needle,
                &req.content,
            ) {
                Ok(s) => s,
                Err(hallouminate_domain::corpus::MatchError::NotFound) => {
                    return DaemonResponse::invalid_params("match not found".to_string());
                }
                Err(hallouminate_domain::corpus::MatchError::Ambiguous(n)) => {
                    return DaemonResponse::invalid_params(format!(
                        "match ambiguous \u{2014} {n} occurrences"
                    ));
                }
            };
            true
        }
    };

    // ── shared tail (lint runs on the COMPOSED file) ──────────────────────────
    // Advisory-only lint of the verbatim content. Never blocks or rewrites the
    // write — the messages ride back in the response so the author can fix in
    // a follow-up instead of discovering breakage on a later read.
    let lint = oplog::stage("validate");
    let mut warnings = hallouminate_domain::corpus::lint_markdown(&req.content);
    warnings.extend(hallouminate_domain::corpus::lint_frontmatter(&req.content));
    warnings.extend(hallouminate_domain::corpus::lint_claim_marks(&req.content));
    match hallouminate_domain::corpus::list_corpus_files(&corpus) {
        Ok(entries) => {
            let mut known_paths: Vec<String> = entries.into_iter().map(|e| e.path).collect();
            known_paths.push(req.path.clone());
            warnings.extend(hallouminate_domain::corpus::lint_wikilinks(
                &req.content,
                &known_paths,
            ));
        }
        Err(e) => {
            tracing::warn!(
                target: "hallouminate::daemon",
                error = %e,
                "skipping wikilink lint: failed to list corpus files",
            );
        }
    }
    drop(lint);

    // Symlink-safe atomic write via the shared sandbox helper. Walks every
    // path component with `O_NOFOLLOW | O_DIRECTORY`, so a symlinked
    // intermediate dir bounces with `WriteErrorKind::Symlink` instead of
    // letting the writer punch through to whatever the symlink targets.
    let write_root = root.clone();
    let write_relative = relative.clone();
    let error_relative = relative.clone();
    // Read scalars and the empty-content flag before consuming `req.content`.
    // The write task hands the bytes back, so the page body is never copied.
    let overwrite = force_overwrite;
    let content_is_empty = req.content.trim().is_empty();
    let content_bytes = req.content.into_bytes();
    let write = oplog::stage("write");
    let written = tokio::task::spawn_blocking(move || {
        let result =
            atomic_write_no_follow(&write_root, &write_relative, &content_bytes, overwrite);
        (result, content_bytes)
    })
    .await;
    let (dest, page_bytes) = match written {
        Ok((Ok(p), bytes)) => (p, bytes),
        Ok((Err(WriteError { kind, source }), _)) => {
            let resp = match kind {
                WriteErrorKind::Exists => DaemonResponse::invalid_params(format!(
                    "{} already exists; pass overwrite=true to replace it",
                    error_relative.display()
                )),
                WriteErrorKind::Symlink | WriteErrorKind::InvalidPath => {
                    DaemonResponse::invalid_params(format!(
                        "refusing unsafe path {}: {source}",
                        error_relative.display()
                    ))
                }
                WriteErrorKind::Io => DaemonResponse::internal(source.to_string()),
            };
            return resp;
        }
        Err(join_err) => {
            return DaemonResponse::internal(format!("write task panicked: {join_err}"));
        }
    };
    drop(write);

    // Empty content produces zero chunks; the indexer would just count the
    // file as `files_skipped_empty` and burn an embedder call on a no-op.
    // Short-circuit so tests that exercise just the filesystem-mutation lane
    // don't need the embedding model active. When the request is overwriting
    // a previously-indexed file with empty content, also prune the existing
    // LanceDB rows so searches stop returning the deleted body — the shared
    // `apply`/`EmptyFilePolicy::Evict` path (see `apply.rs`) does this for
    // non-empty content, but the short-circuit below bypasses it.
    let mut stats = hallouminate_domain::indexer::ApplyStats::default();
    if content_is_empty {
        stats.files_skipped_empty = 1;
        if overwrite {
            let _reindex = oplog::stage("reindex");
            let file_ref = canonicalize_or_passthrough(&dest);
            if let Some(file_ref_str) = file_ref.as_path().to_str() {
                let store = &res.store;
                let corpus_key = corpus
                    .corpus_key_for_path(file_ref.as_path())
                    .or_else(|| corpus.primary_corpus_key())
                    .expect("validated corpus has at least one root");
                match store.get_file_snapshot(&corpus_key, file_ref_str).await {
                    Ok(Some(_)) => match store.delete_file(&corpus_key, file_ref_str).await {
                        Ok(()) => stats.files_deleted = 1,
                        Err(e) => return DaemonResponse::internal(e.to_string()),
                    },
                    Ok(None) => {}
                    Err(e) => return DaemonResponse::internal(e.to_string()),
                }
            }
        }
    }

    // Auto-rebuild wiki indexes from the corpus root down to the parent of
    // the just-written file. The write already durably completed, so a
    // refresh failure here is reported as a warning on the successful
    // response instead of an internal error — the caller can see the
    // durable write and retry `index` rather than losing visibility into
    // it entirely.
    let mut ancestors = AncestorIndexWrites::default();
    let mut ancestors_skipped: Vec<String> = Vec::new();
    if is_wiki_corpus(&corpus) {
        let _ancestor_index = oplog::stage("ancestor_index");
        ancestors = timed_step(
            "ancestor_compose_write",
            write_ancestor_indexes(&root, &relative),
        )
        .await;
    }

    // Reindex the page and every rewritten ancestor index.md through ONE
    // `apply` call, so the store performs a fixed number of commits per
    // mutation, independent of directory depth.
    let mut page: Option<(&Path, &[u8])> = None;
    if !content_is_empty {
        page = Some((dest.as_path(), page_bytes.as_slice()));
    }
    if page.is_some() || !ancestors.rewritten.is_empty() {
        let store = &res.store;
        let registry = state.make_registry();
        let reindex = oplog::stage("reindex");
        let indexed = timed_step(
            "batched_reindex",
            index_files_batched(store, &registry, &corpus, page, &ancestors.rewritten),
        )
        .await;
        drop(reindex);
        match indexed {
            Ok(batch) => {
                stats.merge(batch.stats);
                ancestors_skipped = batch.skipped;
            }
            Err(e) => {
                // The write above already durably completed; a model/store
                // failure here must not hide that from the caller behind a
                // bare internal error. Surface it as a warning on the
                // otherwise-successful response and leave the files
                // unindexed for a later `index` call to repair. The page and
                // its rewritten ancestor indexes share one batch, so one
                // failure covers all of them.
                tracing::warn!(
                    target: "hallouminate::daemon",
                    error = %e,
                    path = %dest.display(),
                    "add_markdown: indexing failed after durable write",
                );
                warnings.push(format!(
                    "wrote {} but indexing failed: {e}; run `index` to repair search results",
                    relative.display()
                ));
            }
        }
    }
    let mut ancestor_problems: Vec<String> = ancestors.failure.into_iter().collect();
    ancestor_problems.extend(ancestors_skipped);
    if !ancestor_problems.is_empty() {
        tracing::warn!(
            target: "hallouminate::daemon",
            count = ancestor_problems.len(),
            path = %escape_controls(&dest.to_string_lossy()),
            error = %escape_controls(&ancestor_problems.join("; ")),
            "add_markdown: ancestor index refresh failed after durable write",
        );
        warnings.push(format!(
            "wrote {} but ancestor index refresh failed: {}; run `index` to repair",
            relative.display(),
            ancestor_problems.join("; ")
        ));
    }
    drop(guard);

    let report = IndexReport {
        corpora: vec![CorpusReport::from_stats(corpus.name.clone(), stats)],
        warnings: Vec::new(),
    };
    DaemonResponse::ok(&AddMarkdownResult {
        corpus: corpus.name,
        path: relative.to_string_lossy().into_owned(),
        absolute_path: dest.to_string_lossy().into_owned(),
        indexed: report,
        warnings,
    })
}

async fn handle_read_markdown(
    cfg: &Config,
    cwd: &Path,
    req: ReadMarkdownRequest,
) -> DaemonResponse {
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Resolve, sandbox, and read entirely off the async dispatcher thread.
    // `validate_wiki_read_path` is not just CPU work: `resolve_read_root`
    // walks every configured root with `symlink_metadata`/`open_dir` and
    // `ensure_wiki_root_safe` stats the wiki root, then the symlink-safe
    // `read_no_follow` opens the leaf `O_RDONLY | O_NOFOLLOW`. Running all of
    // it on a blocking task keeps a slow or remote corpus root from stalling a
    // Tokio worker and delaying unrelated daemon requests.
    let corpus_name =
        match pick_corpus_or_default(&corpora, &cfg.repositories, cwd, req.corpus.as_deref()) {
            Ok(c) => c.name,
            Err(e) => return DaemonResponse::invalid_params(e.into_inner()),
        };
    let req_path = req.path;
    let resolved = tokio::task::spawn_blocking(move || {
        let (corpus, root, relative) =
            match validate_wiki_read_path(&corpora, &corpus_name, &req_path) {
                Ok(t) => t,
                Err(resp) => {
                    return Err(enrich_read_not_found(
                        resp,
                        &corpora,
                        &corpus_name,
                        &req_path,
                    ));
                }
            };
        let bytes = match read_no_follow(&root, &relative) {
            Ok(b) => b,
            Err(WriteError { kind, source }) => {
                let resp = map_read_error(kind, source, &relative);
                return Err(enrich_read_not_found(
                    resp,
                    &corpora,
                    &corpus_name,
                    &req_path,
                ));
            }
        };
        Ok::<_, DaemonResponse>((corpus, root, relative, bytes))
    })
    .await;
    let (corpus, root, relative, bytes) = match resolved {
        Ok(Ok(t)) => t,
        Ok(Err(resp)) => return resp,
        Err(join_err) => {
            return DaemonResponse::internal(format!("read task panicked: {join_err}"));
        }
    };
    let dest = root.join(&relative);
    let content = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => {
            return DaemonResponse::invalid_params(format!(
                "{} is not valid UTF-8: {e}",
                relative.display()
            ));
        }
    };
    DaemonResponse::ok(&ReadMarkdownResult {
        corpus: corpus.name,
        path: relative.to_string_lossy().into_owned(),
        absolute_path: dest.to_string_lossy().into_owned(),
        bytes: content.len() as u64,
        content,
    })
}

async fn handle_backlinks(cfg: &Config, cwd: &Path, req: BacklinksRequest) -> DaemonResponse {
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let corpus =
        match pick_corpus_or_default(&corpora, &cfg.repositories, cwd, req.corpus.as_deref()) {
            Ok(c) => c,
            Err(e) => return DaemonResponse::invalid_params(e.into_inner()),
        };
    ensure_paths_exist(&corpus).await;
    let entries = match list_corpus_files(&corpus) {
        Ok(e) => e,
        Err(e) => return DaemonResponse::internal(e.to_string()),
    };
    let full_slug = normalize_slug(&req.path);
    let bare_stem = Path::new(&req.path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .filter(|stem| *stem != full_slug);
    let entry_paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
    let target_slugs: std::collections::HashSet<String> = match &bare_stem {
        Some(stem) => match resolve_slug(stem, &entry_paths) {
            SlugResolution::Ambiguous(_) => std::iter::once(full_slug.clone()).collect(),
            _ => [full_slug.clone(), stem.clone()].into_iter().collect(),
        },
        None => std::iter::once(full_slug.clone()).collect(),
    };
    let corpus_name = corpus.name.clone();
    let req_path = req.path.clone();
    let scanned = tokio::task::spawn_blocking(move || {
        let mut backlinks: Vec<String> = Vec::new();
        let mut failures: Vec<(String, String)> = Vec::new();
        for entry in entries.into_iter().filter(|entry| entry.path != req_path) {
            match std::fs::read_to_string(&entry.absolute_path) {
                Ok(content) => {
                    if find_wikilinks(&content)
                        .iter()
                        .any(|link| target_slugs.contains(&normalize_slug(link)))
                    {
                        backlinks.push(entry.path);
                    }
                }
                Err(e) => failures.push((entry.path, e.to_string())),
            }
        }
        backlinks.sort();
        (backlinks, failures)
    })
    .await;
    let (backlinks, failures) = match scanned {
        Ok(r) => r,
        Err(join_err) => {
            return DaemonResponse::internal(format!("backlinks task panicked: {join_err}"));
        }
    };
    let mut warnings = Vec::new();
    for (path, error) in &failures {
        tracing::warn!(
            target: "hallouminate::daemon",
            corpus = %corpus_name,
            path = %path,
            error = %error,
            "backlinks scan: failed to read file; result is a partial scan",
        );
        warnings.push(format!(
            "could not read {path} in corpus {corpus_name}: {error}; backlinks result is incomplete"
        ));
    }
    DaemonResponse::ok(&BacklinksResult {
        corpus: corpus_name,
        path: req.path,
        backlinks,
        warnings,
    })
}

async fn handle_delete_markdown(
    state: &DaemonState,
    cfg: &Config,
    req: DeleteMarkdownRequest,
) -> DaemonResponse {
    let corpora = match effective_corpora(cfg) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (corpus, root, relative) = match validate_wiki_path(&corpora, &req.corpus, &req.path) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let dest = root.join(&relative);

    let lock_keys = path_lock_keys(&corpus, &dest);
    let guard = match timed_step(
        "mutation_guard_wait",
        state.acquire_mutation_guard(&lock_keys),
    )
    .await
    {
        Ok(g) => g,
        Err(msg) => return mutation_guard_err(msg),
    };

    // Best-effort UX pre-check only: the `symlink_metadata` lookup produces
    // the precise "does not exist" / "refusing to delete symlink" / "not a
    // regular file" messages callers rely on. It is NOT the security boundary
    // — `delete_no_follow` below re-checks each path component and the leaf
    // with the kernel `statat(SYMLINK_NOFOLLOW)`, which is the authoritative
    // gate (and closes the TOCTOU window this stat-then-unlink cannot).
    let meta = match tokio::fs::symlink_metadata(&dest).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return DaemonResponse::invalid_params(format!(
                "{} does not exist",
                relative.display()
            ));
        }
        Err(e) => {
            return DaemonResponse::internal(format!("stat {}: {e}", dest.display()));
        }
    };
    if meta.file_type().is_symlink() {
        return DaemonResponse::invalid_params(format!(
            "refusing to delete symlink {}",
            relative.display()
        ));
    }
    if !meta.file_type().is_file() {
        return DaemonResponse::invalid_params(format!(
            "{} is not a regular file",
            relative.display()
        ));
    }

    // Compute canonical file_ref BEFORE unlinking so the LanceDB row we
    // prune matches what the indexer wrote.
    let file_ref = canonicalize_or_passthrough(&dest);
    let file_ref_str = match file_ref.as_path().to_str() {
        Some(s) => s.to_string(),
        None => {
            return DaemonResponse::internal(format!(
                "non-utf8 path: {}",
                file_ref.as_path().display()
            ));
        }
    };

    // Symlink-safe unlink via the shared sandbox helper: walks every parent
    // component with `O_NOFOLLOW` and refuses if the leaf is a symlink, so a
    // corpus-controlled symlinked directory cannot redirect the unlink
    // outside the corpus root.
    let delete_root = root.clone();
    let delete_relative = relative.clone();
    let error_relative = relative.clone();
    let deleted =
        tokio::task::spawn_blocking(move || delete_no_follow(&delete_root, &delete_relative)).await;
    match deleted {
        Ok(Ok(())) => {}
        Ok(Err(WriteError { kind, source })) => {
            return map_delete_error(kind, source, &error_relative);
        }
        Err(join_err) => {
            return DaemonResponse::internal(format!("unlink task panicked: {join_err}"));
        }
    }
    let res = match timed_step("resources_for", state.resources_for(cfg)).await {
        Ok(r) => r,
        Err(e) => return DaemonResponse::internal(e.to_string()),
    };
    let corpus_key = corpus
        .corpus_key_for_path(Path::new(&file_ref_str))
        .or_else(|| corpus.primary_corpus_key())
        .expect("validated corpus has at least one root");
    if let Err(e) = res.store.delete_file(&corpus_key, &file_ref_str).await {
        return DaemonResponse::internal(e.to_string());
    }

    // Auto-rebuild wiki indexes after the unlink so the parent index no
    // longer links to the deleted file. Same internal-error semantics as
    // the add_markdown path — partial regen would desync the wiki tree. The
    // rewritten ancestors are reindexed in one batch, even after a partial
    // write failure, so the index lags files already on disk only when the
    // reindex itself fails.
    if is_wiki_corpus(&corpus) {
        let ancestors = timed_step(
            "ancestor_compose_write",
            write_ancestor_indexes(&root, &relative),
        )
        .await;
        let registry = state.make_registry();
        let reindexed = timed_step(
            "batched_reindex",
            index_files_batched(&res.store, &registry, &corpus, None, &ancestors.rewritten),
        )
        .await;
        let failure = match (ancestors.failure, reindexed) {
            (Some(msg), Ok(_)) => Some(msg),
            (Some(msg), Err(e)) => {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    error = %e,
                    "delete_markdown: ancestor reindex also failed",
                );
                Some(msg)
            }
            (None, Err(e)) => Some(format!("reindex ancestor indexes: {e}")),
            (None, Ok(batch)) if batch.skipped.is_empty() => None,
            (None, Ok(batch)) => Some(format!(
                "reindex ancestor indexes: {}",
                batch.skipped.join("; ")
            )),
        };
        if let Some(msg) = failure {
            drop(guard);
            return DaemonResponse::internal(msg);
        }
    }
    drop(guard);

    DaemonResponse::ok(&DeleteMarkdownResult {
        corpus: corpus.name,
        path: relative.to_string_lossy().into_owned(),
        absolute_path: dest.to_string_lossy().into_owned(),
        file_ref: file_ref_str,
    })
}

/// Convert a since-epoch duration to a millisecond `i64` mtime, failing
/// cleanly when the value overflows `i64` instead of silently truncating the
/// `u128` (which `as i64` would do). Mtimes near `i64::MAX` ms are absurd in
/// practice, but a corrupt or attacker-controlled timestamp must error rather
/// than wrap into a bogus past/future mtime the indexer would trust.
fn mtime_ms_from_duration(dur: std::time::Duration, file: &Path) -> anyhow::Result<i64> {
    i64::try_from(dur.as_millis())
        .map_err(|_| anyhow::anyhow!("mtime overflows i64 on {}", file.display()))
}

/// Parse an RFC 3339 timestamp string (as stored in [`DocFile::mtime`]) back
/// to milliseconds since the Unix epoch. Returns `i64::MIN` on parse failure
/// so any real disk mtime compares as "newer" (i.e. safe-to-mark-stale) rather
/// than hiding drift behind a silent equal.
fn mtime_ms_from_rfc3339(rfc: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(rfc)
        .ok()
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(i64::MIN)
}

/// Stat each doc in `response` off-thread and mark it stale when the on-disk
/// mtime is newer than the indexed mtime, or the file is missing.
///
/// Detection only — no re-index (that would force the read handler onto the
/// write lane and break lane separation).
async fn mark_stale(response: &mut hallouminate_domain::ground::GroundResponse) {
    let paths: Vec<String> = response.docs.keys().cloned().collect();
    // Clone for the join-error fallback, which needs to mark every doc stale.
    let paths_for_join_err = paths.clone();
    let indexed_mtimes: Vec<i64> = response
        .docs
        .values()
        .map(|doc| mtime_ms_from_rfc3339(&doc.mtime))
        .collect();
    let stale_flags: Vec<(String, bool)> = tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .zip(indexed_mtimes)
            .map(|(path, indexed_ms)| {
                let canonical = canonicalize_or_passthrough(std::path::Path::new(&path));
                let stale = match std::fs::metadata(canonical.as_path()) {
                    Err(_) => true, // missing file counts as stale
                    Ok(meta) => {
                        let disk_s = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            // mtime unreadable (unsupported platform or FS error):
                            // fail toward stale so drift is never silently hidden.
                            .unwrap_or(i64::MAX);
                        // indexed_ms is parsed from RFC3339 with second
                        // precision; compare at the same granularity to
                        // avoid false positives from sub-second truncation.
                        disk_s > indexed_ms / 1000
                    }
                };
                (path, stale)
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_else(|e| {
        // spawn_blocking task panicked or was cancelled: fail toward stale
        // so every doc in this response is marked stale rather than silently
        // hiding drift behind a false-not-stale.
        tracing::warn!(
            target: "hallouminate::daemon",
            error = %e,
            "mark_stale: spawn_blocking task failed; marking all docs stale",
        );
        paths_for_join_err.into_iter().map(|p| (p, true)).collect()
    });
    for (path, stale) in stale_flags {
        if let Some(doc) = response.docs.get_mut(&path) {
            doc.stale = stale;
        }
    }
}

/// Reindex a single file in tests, reading its content and mtime from the
/// ambient path.
///
/// Uses `block_in_place` internally, which panics on a current-thread
/// runtime — callers must run under the `multi_thread` flavor. Production
/// paths read no-follow bytes and call `index_single_file_with_content`
/// directly to avoid a symlink-swap TOCTOU between validation and content
/// read.
#[cfg(test)]
pub(super) async fn index_single_file(
    store: &LanceStore,
    registry: &HandlerRegistry,
    corpus: &CorpusConfig,
    file: &Path,
) -> anyhow::Result<hallouminate_domain::indexer::ApplyStats> {
    let mtime = tokio::fs::metadata(file).await?.modified()?;
    let bytes = tokio::fs::read(file).await?;
    index_single_file_with_content(store, registry, corpus, file, &bytes, mtime).await
}

/// Reindex a single file from already-read content and mtime, so the caller
/// controls how the bytes were obtained. The watcher passes bytes from a
/// no-follow read (`sandbox::read_no_follow_with_mtime`) so a corpus
/// contributor cannot swap a checked component to a symlink between the
/// validation and the content read.
pub(super) async fn index_single_file_with_content(
    store: &LanceStore,
    registry: &HandlerRegistry,
    corpus: &CorpusConfig,
    file: &Path,
    bytes: &[u8],
    mtime: std::time::SystemTime,
) -> anyhow::Result<hallouminate_domain::indexer::ApplyStats> {
    let mut file_plan = IndexPlan::default();
    let file_ref =
        plan_file_with_content(store, corpus, file, bytes, mtime, &mut file_plan).await?;
    if file_plan.upserts.is_empty() && file_plan.mtime_touches.is_empty() {
        return Ok(ApplyStats::default());
    }
    apply_file_plan(file_plan, store, registry, corpus, &[(&file_ref, bytes)]).await
}

/// One file the watcher read without following symlinks, ready to index.
pub(super) struct ChangedFile {
    pub(super) path: PathBuf,
    pub(super) bytes: Vec<u8>,
    pub(super) mtime: std::time::SystemTime,
}

/// Reindex several changed files of one corpus through one `apply` call, so
/// the store commits once for the whole group. Each file keeps the gates of
/// [`index_single_file_with_content`].
///
/// The first failure fails the whole call. `apply` can commit some files
/// before it fails, and a repeated call skips those as unchanged.
pub(super) async fn index_changed_files(
    store: &LanceStore,
    registry: &HandlerRegistry,
    corpus: &CorpusConfig,
    files: &[ChangedFile],
) -> anyhow::Result<ApplyStats> {
    let mut group_plan = IndexPlan::default();
    let mut seen: HashSet<FileRef> = HashSet::with_capacity(files.len());
    let mut planned_files: Vec<(FileRef, &[u8])> = Vec::with_capacity(files.len());
    for ChangedFile { path, bytes, mtime } in files {
        // Two event paths can name one file, for example both names of a
        // case-only rename. The store would insert a row for each.
        if !seen.insert(canonicalize_or_passthrough(path)) {
            continue;
        }
        let file_ref =
            plan_file_with_content(store, corpus, path, bytes, *mtime, &mut group_plan).await?;
        planned_files.push((file_ref, bytes));
    }
    if group_plan.upserts.is_empty() && group_plan.mtime_touches.is_empty() {
        return Ok(ApplyStats::default());
    }
    let mut precomputed: Vec<(&FileRef, &[u8])> = Vec::with_capacity(planned_files.len());
    for (file_ref, bytes) in &planned_files {
        precomputed.push((file_ref, bytes));
    }
    apply_file_plan(group_plan, store, registry, corpus, &precomputed).await
}

/// Reindex several files the daemon controls through ONE `apply` call, so the
/// store commits (and refreshes its search indexes) once per batch instead of
/// once per file. Each file keeps the per-file content-hash gate and mtime
/// touch of [`index_single_file_with_content`].
///
/// `page` carries the bytes of the page the caller just wrote, and each
/// [`WrittenIndex`] carries the bytes of an ancestor `index.md` the caller
/// just wrote. No file content is re-read from disk, so a symlink swapped in
/// after the write cannot change what gets indexed. An ancestor that fails to
/// stat or plan is skipped and named in [`BatchedReindex::skipped`]; the rest
/// of the batch still indexes. A failure on the page, or in `apply`, fails
/// the whole call. When `apply` commits part of the batch before it fails,
/// the call reports the error and zero `indexed`.
pub(super) async fn index_files_batched(
    store: &LanceStore,
    registry: &HandlerRegistry,
    corpus: &CorpusConfig,
    page: Option<(&Path, &[u8])>,
    ancestors: &[WrittenIndex],
) -> anyhow::Result<BatchedReindex> {
    let started = std::time::Instant::now();
    let mut batch_plan = IndexPlan::default();
    let mut planned_files: Vec<(FileRef, &[u8])> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    if let Some((path, bytes)) = page {
        let mtime = file_mtime(path).await?;
        let file_ref =
            plan_file_with_content(store, corpus, path, bytes, mtime, &mut batch_plan).await?;
        planned_files.push((file_ref, bytes));
    }
    for ancestor in ancestors {
        let WrittenIndex { path, bytes } = ancestor;
        let planned = async {
            let mtime = file_mtime(path).await?;
            plan_file_with_content(store, corpus, path, bytes, mtime, &mut batch_plan).await
        }
        .await;
        match planned {
            Ok(file_ref) => planned_files.push((file_ref, bytes.as_slice())),
            Err(e) => {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    error = %e,
                    path = %path.display(),
                    "batched reindex: skipping file that failed to plan",
                );
                skipped.push(format!("skipped {}: {e:#}", path.display()));
            }
        }
    }
    if batch_plan.upserts.is_empty() && batch_plan.mtime_touches.is_empty() {
        return Ok(BatchedReindex {
            stats: ApplyStats::default(),
            skipped,
        });
    }
    let mut precomputed: Vec<(&FileRef, &[u8])> = Vec::with_capacity(planned_files.len());
    for (file_ref, bytes) in &planned_files {
        precomputed.push((file_ref, bytes));
    }
    let planned = batch_plan.upserts.len() + batch_plan.mtime_touches.len();
    let stats = apply_file_plan(batch_plan, store, registry, corpus, &precomputed).await?;
    tracing::debug!(
        target: "hallouminate::daemon",
        files = usize::from(page.is_some()) + ancestors.len(),
        planned,
        elapsed_ms = elapsed_ms(started),
        "batched reindex finished",
    );
    Ok(BatchedReindex { stats, skipped })
}

/// Modification time of a file the daemon just wrote, without following a
/// leaf symlink. A leaf that became a symlink after the write is an error, so
/// the daemon's bytes are never indexed under the symlink target's path.
async fn file_mtime(file: &Path) -> anyhow::Result<std::time::SystemTime> {
    use anyhow::Context as _;

    let meta = tokio::fs::symlink_metadata(file)
        .await
        .with_context(|| format!("reindex {}", file.display()))?;
    if meta.file_type().is_symlink() {
        anyhow::bail!(
            "reindex {}: became a symlink after the write",
            file.display()
        );
    }
    meta.modified()
        .with_context(|| format!("reindex {}", file.display()))
}

/// Outcome of [`index_files_batched`]: the `apply` stats plus one message per
/// file the batch skipped.
pub(super) struct BatchedReindex {
    pub(super) stats: hallouminate_domain::indexer::ApplyStats,
    pub(super) skipped: Vec<String>,
}

/// Milliseconds since `started`, saturating at `u64::MAX`.
fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Await `fut` inside an info span named `step` and log its elapsed time at
/// debug level, so a log shows which step of a mutation dominates.
async fn timed_step<F: std::future::Future>(step: &'static str, fut: F) -> F::Output {
    use tracing::Instrument;

    let started = std::time::Instant::now();
    let output = fut
        .instrument(tracing::info_span!(target: "hallouminate::daemon", "mutation_step", step))
        .await;
    tracing::debug!(
        target: "hallouminate::daemon",
        step,
        elapsed_ms = elapsed_ms(started),
        "mutation step finished",
    );
    output
}

/// Run `apply` for a plan from async context. `apply` embeds and writes, so
/// it must not hold an async worker thread.
async fn apply_file_plan(
    file_plan: IndexPlan,
    store: &LanceStore,
    registry: &HandlerRegistry,
    corpus: &CorpusConfig,
    precomputed: &[(&FileRef, &[u8])],
) -> anyhow::Result<hallouminate_domain::indexer::ApplyStats> {
    let stats = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(apply(
            file_plan,
            store,
            registry,
            corpus,
            DEFAULT_BATCH_SIZE,
            precomputed,
        ))
    })?;
    Ok(stats)
}

/// Add one file's reindex work to `out` and return its canonical `FileRef`.
/// Applies the content-hash gate (ADR daemon-rework-003): a file whose bytes
/// and mtime both match the stored snapshot adds nothing; a file whose bytes
/// match but whose mtime moved adds a touch candidate; everything else adds an
/// upsert or a candidate that `apply` re-indexes in full.
async fn plan_file_with_content(
    store: &LanceStore,
    corpus: &CorpusConfig,
    file: &Path,
    bytes: &[u8],
    mtime: std::time::SystemTime,
    out: &mut IndexPlan,
) -> anyhow::Result<FileRef> {
    let dur = mtime
        .duration_since(UNIX_EPOCH)
        .map_err(|_| anyhow::anyhow!("pre-epoch mtime on {}", file.display()))?;
    let mtime_ms = mtime_ms_from_duration(dur, file)?;
    let file_ref = canonicalize_or_passthrough(file);
    let file_ref_str = file_ref
        .as_path()
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-utf8 path: {}", file_ref.as_path().display()))?
        .to_string();
    let corpus_key = corpus
        .corpus_key_for_path(file_ref.as_path())
        .or_else(|| corpus.primary_corpus_key())
        .expect("validated corpus has at least one root");
    let existing = store.get_file_snapshot(&corpus_key, &file_ref_str).await?;
    // Truncate-to-empty eviction (files_skipped_empty > 0 for a file that HAD
    // a snapshot) is handled inside `apply`'s mtime-fallthrough batch — see
    // `EmptyFilePolicy::Evict` in `src/domain/indexer/apply.rs` — so both this
    // single-file path and bulk `index_corpus` share one eviction rule.
    let Some(snap) = existing else {
        out.upserts.push(hallouminate_domain::indexer::Upsert {
            file: file_ref.clone(),
            mtime: Mtime(mtime_ms),
            corpus_key: None,
        });
        return Ok(file_ref);
    };
    // The bytes are already in hand, so hash them once — inside
    // block_in_place, since blake3 over file bytes is blocking CPU work — and
    // compare against the stored snapshot. Never re-read the file from disk
    // here: the caller's no-follow read is the content of record, and a second
    // read would reopen the symlink-swap TOCTOU this function exists to close.
    let hash = tokio::task::block_in_place(|| blake3_bytes(bytes));
    if hash == snap.content_hash {
        if snap.mtime_ms == mtime_ms {
            tracing::debug!(
                target: "hallouminate::daemon",
                corpus = %corpus.name,
                file = %file_ref_str,
                "reindex skipped: content hash and mtime match stored snapshot"
            );
            return Ok(file_ref);
        }
        tracing::debug!(
            target: "hallouminate::daemon",
            corpus = %corpus.name,
            file = %file_ref_str,
            "reindex skipped: content hash matches stored snapshot; bumping stored mtime"
        );
    }
    // One candidate, hash pre-computed: `apply` touches the stored mtime when
    // the hash matches, and otherwise falls through to a full re-index whose
    // truncate-to-empty case still evicts the prior rows
    // (`EmptyFilePolicy::Evict`).
    out.mtime_touches.push(MtimeCandidate {
        file: file_ref.clone(),
        snap,
        new_mtime: Mtime(mtime_ms),
        known_hash: Some(hash),
    });
    Ok(file_ref)
}

/// Non-blocking, incremental catch-up index over the daemon's watched
/// (baseline) corpora, run once at boot to pick up edits made while the daemon
/// was down (ADR-001 down-window). Per corpus it plans the disk-vs-index diff —
/// stat + snapshot compare, no model — and acquires the embedder only when the
/// plan has content to (re)embed, so an unchanged corpus never triggers an
/// embedding-model load.
pub(super) async fn catch_up_index(state: DaemonState) {
    // Boot reconciliation is in-flight work: hold a connection guard for the
    // whole sweep so idle-exit defers until it finishes instead of tearing a
    // reindex mid-scan under a small `idle_exit_secs` (ADR-003).
    let _conn = state.enter_connection(WorkClass::Internal);
    let _boot_flag = state.watch_registry().boot_catch_up_guard();
    let corpora = match state.baseline().effective_corpora() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(target: "hallouminate::daemon", error = %e,
                "boot catch-up: could not enumerate baseline corpora; skipped");
            state.touch_activity(WorkClass::Internal, IdleClock::Keep);
            return;
        }
    };
    let res = match state.resources_for(state.baseline()).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(target: "hallouminate::daemon", error = %e,
                "boot catch-up: could not resolve baseline resources; skipped");
            state.touch_activity(WorkClass::Internal, IdleClock::Keep);
            return;
        }
    };
    let registry = state.make_registry();
    for corpus in corpora {
        if blocking_watch_io(|| !hallouminate_domain::corpus::missing_roots(&corpus).is_empty()) {
            state.touch_activity(WorkClass::Internal, IdleClock::Keep);
            continue; // absent root; watcher skips it too, later boot picks it up
        }
        if let Err(e) = super::backpressure::await_debt_gate(&state).await {
            tracing::warn!(target: "hallouminate::daemon", corpus = %corpus.name,
                error = %e, "boot catch-up: debt gate blocked reindex; skipped");
            state.touch_activity(WorkClass::Internal, IdleClock::Keep);
            continue;
        }
        let keys = blocking_watch_io(|| corpus_lock_keys(&corpus));
        let _guard = state.lock_corpus(&keys).await;
        match catch_up_corpus(&res, &registry, &corpus, state_write_lane(&state)).await {
            Ok(Some(stats)) => {
                let idle_clock = if stats.embeddings_inserted > 0 {
                    IdleClock::Restart
                } else {
                    IdleClock::Keep
                };
                state.touch_activity(WorkClass::Internal, idle_clock);
                tracing::info!(target: "hallouminate::daemon",
                    corpus = %corpus.name, files_upserted = stats.files_upserted,
                    files_touched = stats.files_touched, files_deleted = stats.files_deleted,
                    "boot catch-up: reindexed corpus changed during down-window");
            }
            Ok(None) => state.touch_activity(WorkClass::Internal, IdleClock::Keep),
            Err(e) => {
                state.touch_activity(WorkClass::Internal, IdleClock::Keep);
                tracing::warn!(target: "hallouminate::daemon", corpus = %corpus.name,
                    error = %e, "boot catch-up: reindex failed; skipped");
            }
        }
    }
}

/// Write-lane acquirer that owns a clone of `state`, so each call returns a
/// `'static` future. `catch_up_corpus` calls it once per write batch.
pub(super) fn state_write_lane(
    state: &DaemonState,
) -> impl Fn() -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<OwnedSemaphorePermit, &'static str>> + Send>,
> + Send
+ Sync
+ 'static {
    let state = state.clone();
    move || {
        let state = state.clone();
        Box::pin(async move { state.acquire_write_lane().await })
    }
}

/// Plan + apply one corpus's down-window diff. Callers hold the locks of
/// `corpus_lock_keys(corpus)` across this whole call (scan through apply) so no other
/// writer to the corpus interleaves. `Ok(None)` = nothing changed (no work, no
/// model load, lane never touched).
pub(super) async fn catch_up_corpus<F, Fut>(
    res: &RequestResources,
    registry: &HandlerRegistry,
    corpus: &CorpusConfig,
    acquire_lane: F,
) -> anyhow::Result<Option<hallouminate_domain::indexer::ApplyStats>>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<OwnedSemaphorePermit, &'static str>> + Send + 'static,
{
    let Some(plan) = plan_catch_up(res, corpus).await? else {
        return Ok(None);
    };
    let stats = apply_catch_up(res, registry, corpus, plan, acquire_lane).await?;
    Ok(Some(stats))
}

/// The scan/plan half of [`catch_up_corpus`]; it writes nothing. `Ok(None)` =
/// the index is current.
pub(super) async fn plan_catch_up(
    res: &RequestResources,
    corpus: &CorpusConfig,
) -> anyhow::Result<Option<IndexPlan>> {
    let mut disk_by_key = HashMap::new();
    let scan_corpus = corpus.clone();
    let scanned_files = tokio::task::spawn_blocking(move || scan(&scan_corpus)).await??;
    for scanned in scanned_files {
        disk_by_key
            .entry(scanned.corpus_key.clone())
            .or_insert_with(Vec::new)
            .push(scanned);
    }

    let mut combined = IndexPlan::default();
    for corpus_key in blocking_watch_io(|| corpus.corpus_keys()) {
        let disk = disk_by_key.remove(&corpus_key).unwrap_or_default();
        let mut db = HashMap::new();
        for snapshot in res.store.list_files(&corpus_key).await? {
            let file = FileRef::new(std::path::PathBuf::from(&snapshot.file_ref));
            db.insert(file, snapshot);
        }
        let mut root_plan = plan(disk, db);
        combined.upserts.append(&mut root_plan.upserts);
        combined.mtime_touches.append(&mut root_plan.mtime_touches);
        combined.deletes.append(&mut root_plan.deletes);
    }
    if combined.upserts.is_empty()
        && combined.mtime_touches.is_empty()
        && combined.deletes.is_empty()
    {
        return Ok(None);
    }
    Ok(Some(combined))
}

/// The write half of [`catch_up_corpus`]. `acquire_lane` is invoked once per
/// write batch: the lane is released between batches so another catch-up can
/// write. This keeps the documented `corpus -> write_lane` order without
/// holding the lane for the scan/list_files/plan work. A lane error aborts
/// the pass.
pub(super) async fn apply_catch_up<F, Fut>(
    res: &RequestResources,
    registry: &HandlerRegistry,
    corpus: &CorpusConfig,
    plan: IndexPlan,
    acquire_lane: F,
) -> anyhow::Result<hallouminate_domain::indexer::ApplyStats>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<OwnedSemaphorePermit, &'static str>> + Send + 'static,
{
    let lane = move || -> LaneFuture {
        let permit = acquire_lane();
        Box::pin(async move {
            let permit = permit.await.map_err(LaneError)?;
            Ok(Box::new(permit) as LaneGuard)
        })
    };
    let stats = apply_with_lane(
        plan,
        res.store.as_ref(),
        registry,
        corpus,
        DEFAULT_BATCH_SIZE,
        &[],
        Some(&lane),
    )
    .await?;
    Ok(stats)
}

/// Best-effort `mkdir -p` on daemon-managed corpus roots so a fresh
/// repository wiki (which only exists logically until the first write)
/// doesn't blow up the first `list_files` / `index` call. Restricted to
/// `repo:*:wiki` corpora so a typo'd `[[corpus]] paths = ...` surfaces as a
/// clear scan error instead of silently creating an empty directory and
/// reporting success.
async fn ensure_paths_exist(corpus: &CorpusConfig) {
    if !is_wiki_corpus(corpus) {
        return;
    }
    let paths: Vec<std::path::PathBuf> = corpus
        .paths
        .iter()
        .map(|raw| hallouminate_domain::common::expand_tilde(raw))
        .collect();
    let _ = tokio::task::spawn_blocking(move || {
        for path in paths {
            let _ = std::fs::create_dir_all(&path);
        }
    })
    .await;
}

/// The `index.md` files [`write_ancestor_indexes`] rewrote, plus the failure
/// that stopped the walk early, if any. The files rewritten before a failure
/// stay on disk, so the caller still reindexes them.
#[derive(Debug, Default)]
struct AncestorIndexWrites {
    rewritten: Vec<WrittenIndex>,
    failure: Option<String>,
}

/// An ancestor `index.md` the daemon wrote, with the exact bytes it wrote.
/// The reindex uses these bytes, not a fresh read of `path`.
#[derive(Debug)]
pub(super) struct WrittenIndex {
    path: PathBuf,
    bytes: Vec<u8>,
}

/// Walk from `root` down to the parent of `file_relative`, rewriting each
/// directory's `index.md` between INDEX-START / INDEX-END markers. This step
/// does file operations only; the caller reindexes the returned paths in one
/// batch. The dir that owns `file_relative` is skipped when the file itself
/// IS that dir's `index.md` — the LLM's verbatim write is the final word for
/// the leaf file, and regenerating would clobber it.
async fn write_ancestor_indexes(root: &Path, file_relative: &Path) -> AncestorIndexWrites {
    use hallouminate_domain::corpus::{ancestor_dirs, is_index_md};

    let written_is_index = is_index_md(file_relative);
    let mut writes = AncestorIndexWrites::default();
    for dir in ancestor_dirs(root, file_relative) {
        // Skip the dir that owns the file we just wrote if that file IS
        // its index.md — the author's verbatim write wins. `Path::parent`
        // returns `Some(Path::new(""))` for a top-level filename, so this
        // covers root-level `index.md` writes too via `root.join("") == root`.
        if written_is_index
            && let Some(parent) = file_relative.parent()
            && dir == root.join(parent)
        {
            continue;
        }
        match write_ancestor_index(root, &dir).await {
            Ok(Some(written)) => writes.rewritten.push(written),
            Ok(None) => {}
            Err(msg) => {
                writes.failure = Some(msg);
                break;
            }
        }
    }
    writes
}

/// Compose `dir`'s `index.md` and write it atomically when the composed text
/// differs. Returns the written path, or `None` when nothing changed.
async fn write_ancestor_index(root: &Path, dir: &Path) -> Result<Option<WrittenIndex>, String> {
    use hallouminate_domain::corpus::{INDEX_FILENAME, compose_index_md};

    let index_path = dir.join(INDEX_FILENAME);
    let Ok(rel) = index_path.strip_prefix(root) else {
        return Err(format!(
            "index path {} not under root",
            index_path.display()
        ));
    };
    let rel = rel.to_path_buf();

    let existing = {
        let owned_root = root.to_path_buf();
        let owned_relative = rel.clone();
        match tokio::task::spawn_blocking(move || read_no_follow(&owned_root, &owned_relative))
            .await
        {
            // Treat a symlinked index.md as invalid (as if absent) so a
            // child directory's index.md symlink can't smuggle content
            // from outside the corpus into the composed ancestor index.
            Ok(Err(WriteError { kind, source })) => match kind {
                WriteErrorKind::Symlink => None,
                WriteErrorKind::Io if source.kind() == std::io::ErrorKind::NotFound => None,
                WriteErrorKind::Io | WriteErrorKind::Exists | WriteErrorKind::InvalidPath => {
                    return Err(format!("read {}: {}", index_path.display(), source));
                }
            },
            Ok(Ok(bytes)) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Err(e) => {
                return Err(format!("read {} join failed: {e}", index_path.display()));
            }
        }
    };

    let is_root = dir == root;
    let (new_content, outcome) = compose_index_md(root, dir, is_root, existing.as_deref())
        .map_err(|e| format!("compose index {}: {e}", dir.display()))?;
    match outcome {
        hallouminate_domain::corpus::RewriteOutcome::NoMarkers
        | hallouminate_domain::corpus::RewriteOutcome::Unchanged => return Ok(None),
        hallouminate_domain::corpus::RewriteOutcome::Created
        | hallouminate_domain::corpus::RewriteOutcome::Updated => {}
    }

    // Use the same atomic-write-no-follow path that AddMarkdown uses so
    // the auto-index inherits its symlink safety.
    let write_root = root.to_path_buf();
    let bytes = new_content.into_bytes();
    let written = tokio::task::spawn_blocking(move || {
        atomic_write_no_follow(&write_root, &rel, &bytes, true)
            .map(|path| WrittenIndex { path, bytes })
    })
    .await
    .map_err(|e| {
        format!(
            "index write task for {} panicked: {e}",
            index_path.display()
        )
    })?;
    match written {
        Ok(written) => Ok(Some(written)),
        Err(WriteError { kind, source }) => Err(format!(
            "writing index {} failed ({:?}): {source}",
            index_path.display(),
            kind,
        )),
    }
}

/// True when `corpus.name` is a derived `repo:{name}:wiki` corpus produced
/// by `effective_corpora()`. The daemon owns those directories (creates
/// them on demand, enforces no-symlink safety), so a few helpers behave
/// differently for them than for user-declared `[[corpus]]` entries.
fn is_wiki_corpus(corpus: &CorpusConfig) -> bool {
    corpus.name.starts_with("repo:") && corpus.name.ends_with(":wiki")
}

/// UX-quality early-exit, NOT the security boundary. Refuses up front on a
/// wiki corpus whose `.hallouminate` parent or `wiki` leaf is already a
/// symlink, producing a clear error instead of a cryptic mid-write failure.
/// The repository's `path` is user-configured (so trusted), but
/// `.hallouminate` and `wiki` are daemon-managed names that a malicious
/// repository payload could swap for symlinks.
///
/// The actual security gate is the `O_NOFOLLOW` component walk inside
/// `atomic_write_no_follow` / `read_no_follow` / `delete_no_follow`: the
/// kernel refuses to traverse a symlinked component there, which holds even
/// for the TOCTOU window this check cannot close (a swap between this stat
/// and the subsequent open). This pre-flight only improves the error message;
/// removing it would not weaken safety. The daemon also serializes wiki
/// mutations behind the per-corpus mutex, so a swap in the narrow window races
/// the daemon's own consistency model.
fn ensure_wiki_root_safe(corpus: &CorpusConfig) -> Result<(), String> {
    if !is_wiki_corpus(corpus) {
        return Ok(());
    }
    let Some(raw) = corpus.paths.first() else {
        return Ok(());
    };
    let root = hallouminate_domain::common::expand_tilde(raw);
    if let Some(parent) = root.parent()
        && let Ok(meta) = std::fs::symlink_metadata(parent)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "wiki corpus {} is unsafe: parent {} is a symlink",
            corpus.name,
            parent.display(),
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(&root)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "wiki corpus {} is unsafe: wiki root is a symlink",
            corpus.name,
        ));
    }
    Ok(())
}

/// Shared error mapping for `read_no_follow` failures — keeps
/// `handle_read_markdown` flat while preserving the distinct
/// NotFound / Symlink / IO shapes callers depend on.
fn map_read_error(kind: WriteErrorKind, source: std::io::Error, relative: &Path) -> DaemonResponse {
    match kind {
        WriteErrorKind::Symlink => DaemonResponse::invalid_params(format!(
            "refusing to read symlink {}: {source}",
            relative.display()
        )),
        WriteErrorKind::InvalidPath => {
            if source.kind() == std::io::ErrorKind::NotFound {
                DaemonResponse::invalid_params(format!("{} does not exist", relative.display()))
            } else {
                DaemonResponse::invalid_params(format!(
                    "refusing unsafe path {}: {source}",
                    relative.display()
                ))
            }
        }
        WriteErrorKind::Io => {
            if source.kind() == std::io::ErrorKind::NotFound {
                DaemonResponse::invalid_params(format!("{} does not exist", relative.display()))
            } else {
                DaemonResponse::internal(format!("read {}: {source}", relative.display()))
            }
        }
        WriteErrorKind::Exists => DaemonResponse::internal(source.to_string()),
    }
}

/// Cap on directory entries shown by a read-miss ancestor listing.
const READ_MISS_LISTING_CAP: usize = 20;
/// Cap on fuzzy filename suggestions appended to a read miss.
const READ_MISS_SUGGESTION_CAP: usize = 3;

fn citation_bare_path(path: &str) -> Option<&str> {
    let (path, suffix) = path.rsplit_once(':')?;
    if !path.ends_with(".md") {
        return None;
    }
    let (start, end) = match suffix.split_once('-') {
        Some((start, end)) => (start, end),
        None => (suffix, suffix),
    };
    let mut lines = [0_u64; 2];
    for (index, value) in [start, end].into_iter().enumerate() {
        if value.is_empty() {
            return None;
        }
        for digit in value.bytes() {
            if !digit.is_ascii_digit() {
                return None;
            }
        }
        lines[index] = value.parse().ok()?;
        if lines[index] == 0 {
            return None;
        }
    }
    if lines[1] < lines[0] {
        return None;
    }
    Some(path)
}

/// Enrich the bare `<path> does not exist` read miss with the nearest
/// existing directory's entries and top fuzzy filename matches so a miss
/// resolves in zero extra round trips. Every other error — symlink,
/// unsafe-path, delete wording — passes through untouched.
fn enrich_read_not_found(
    resp: DaemonResponse,
    corpora: &[CorpusConfig],
    corpus_name: &str,
    req_path: &str,
) -> DaemonResponse {
    let bare = format!("{req_path} does not exist");
    let DaemonResponse::Err {
        kind: ErrorKind::InvalidParams,
        message,
    } = &resp
    else {
        return resp;
    };
    let is_windows_citation = cfg!(windows)
        && message == "path contains a Windows reserved character"
        && citation_bare_path(req_path).is_some_and(|candidate| {
            validate_wiki_read_path(corpora, corpus_name, candidate).is_ok()
        });
    if *message != bare && !is_windows_citation {
        return resp;
    }
    let Some(corpus) = corpora.iter().find(|c| c.name == corpus_name) else {
        return resp;
    };
    let relative = Path::new(req_path);
    let mut msg = bare;
    let mut shown = Vec::new();
    if let Some(candidate) = citation_bare_path(req_path)
        && validate_wiki_read_path(corpora, corpus_name, candidate).is_ok()
    {
        msg.push_str(&format!(
            "; Use path={candidate:?} with line_numbers=true; line ranges belong in citations, not path."
        ));
        shown.push(PathBuf::from(candidate));
    }
    if let Some((listing, listed)) = read_miss_ancestor_listing(corpus, relative, &shown) {
        msg.push_str("; ");
        msg.push_str(&listing);
        shown.extend(listed);
    }
    if let Some(matches) = read_miss_closest_matches(corpus, relative, &shown) {
        msg.push_str("; ");
        msg.push_str(&matches);
    }
    DaemonResponse::invalid_params(msg)
}

/// Nearest existing ancestor listing for a read miss: walk from the missing
/// path's parent toward the corpus root, in configured-root order, and
/// describe the first directory that exists. Returns the message fragment and
/// the corpus-relative paths of the files it showed (for deduping the fuzzy
/// block). None when no root exists or the directory is empty.
fn read_miss_ancestor_listing(
    corpus: &CorpusConfig,
    relative: &Path,
    shown: &[PathBuf],
) -> Option<(String, Vec<PathBuf>)> {
    for raw in &corpus.paths {
        let root = expand_tilde(raw);
        let mut dir = relative.parent();
        while let Some(d) = dir {
            if root.join(d).is_dir() {
                return describe_read_miss_dir(&root.join(d), d, shown);
            }
            dir = d.parent();
        }
    }
    None
}

/// Describe one existing directory for a read miss: markdown files plus
/// subdirectory names (trailing `/`), sorted, capped at
/// [`READ_MISS_LISTING_CAP`] with an `… and N more` tail.
fn describe_read_miss_dir(
    abs: &Path,
    rel_dir: &Path,
    shown: &[PathBuf],
) -> Option<(String, Vec<PathBuf>)> {
    let entries = std::fs::read_dir(abs).ok()?;
    let mut names = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if shown.contains(&rel_dir.join(&name)) {
            continue;
        }
        if file_type.is_dir() {
            names.push(format!("{name}/"));
        } else if file_type.is_file() && name.ends_with(".md") {
            names.push(name);
        }
    }
    if names.is_empty() {
        return None;
    }
    names.sort();
    let extra = names.len().saturating_sub(READ_MISS_LISTING_CAP);
    names.truncate(READ_MISS_LISTING_CAP);
    let label = if rel_dir.as_os_str().is_empty() {
        "corpus root".to_string()
    } else {
        format!("{}/", rel_dir.display())
    };
    let mut fragment = format!("{label} contains: {}", names.join(", "));
    if extra > 0 {
        fragment.push_str(&format!(", … and {extra} more"));
    }
    let mut listed = Vec::new();
    for name in &names {
        if !name.ends_with('/') {
            listed.push(rel_dir.join(name));
        }
    }
    Some((fragment, listed))
}

/// Top fuzzy filename matches for a read miss: rank every corpus markdown
/// file by strsim similarity between its filename stem and the missing
/// path's stem, skipping paths the ancestor listing already showed.
fn read_miss_closest_matches(
    corpus: &CorpusConfig,
    relative: &Path,
    shown: &[PathBuf],
) -> Option<String> {
    let stem = relative.file_stem()?.to_string_lossy();
    let entries = list_corpus_files(corpus).ok()?;
    let mut ranked: Vec<(f64, String)> = Vec::new();
    'candidates: for entry in entries {
        for path in shown {
            if path.as_path() == Path::new(&entry.path) {
                continue 'candidates;
            }
        }
        let Some(candidate_stem) = Path::new(&entry.path).file_stem() else {
            continue;
        };
        let score = strsim::jaro_winkler(&stem, &candidate_stem.to_string_lossy());
        ranked.push((score, entry.path));
    }
    if ranked.is_empty() {
        return None;
    }
    ranked.sort_by(|(sa, a), (sb, b)| {
        sb.partial_cmp(sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(b))
    });
    ranked.truncate(READ_MISS_SUGGESTION_CAP);
    let mut paths = Vec::new();
    for (_, path) in ranked {
        paths.push(path);
    }
    Some(format!("closest matches: {}", paths.join(", ")))
}

/// Shared error mapping for `delete_no_follow` failures — mirrors
/// `map_read_error` so the two handlers share one error vocabulary.
fn map_delete_error(
    kind: WriteErrorKind,
    source: std::io::Error,
    relative: &Path,
) -> DaemonResponse {
    match kind {
        WriteErrorKind::Symlink => DaemonResponse::invalid_params(format!(
            "refusing to delete symlink {}: {source}",
            relative.display()
        )),
        WriteErrorKind::InvalidPath => {
            if source.kind() == std::io::ErrorKind::NotFound {
                DaemonResponse::invalid_params(format!("{} does not exist", relative.display()))
            } else {
                DaemonResponse::invalid_params(format!(
                    "refusing unsafe path {}: {source}",
                    relative.display()
                ))
            }
        }
        WriteErrorKind::Io => {
            if source.kind() == std::io::ErrorKind::NotFound {
                DaemonResponse::invalid_params(format!("{} does not exist", relative.display()))
            } else {
                DaemonResponse::internal(format!("unlink {}: {source}", relative.display()))
            }
        }
        WriteErrorKind::Exists => DaemonResponse::internal(source.to_string()),
    }
}

#[cfg(test)]
use serde_json::Value;

/// Test helper for the corpus-name vocabulary the daemon dispatcher resolves
/// through. Gated behind `#[cfg(test)]` because production handlers reach
/// straight into `effective_corpora()` and never call this name constructor.
#[cfg(test)]
fn derived_corpus_name(repo_name: &str, kind: RepoCorpusKind) -> Result<String, String> {
    repo_corpus_name(repo_name, kind).map_err(|e| e.to_string())
}

/// Canonical `Ping` reply payload — dispatch() encodes a [`PongResult`]
/// carrying the daemon binary's build identity; this helper lets tests match against
/// the same shape without hand-rolling the JSON.
#[cfg(test)]
fn pong_value() -> Value {
    serde_json::json!({ "version": BUILD_IDENTITY })
}

#[cfg(test)]
mod tests {
    //! Dispatch-level tests. The corpus-boundary helpers
    //! (`safe_relative_path`, `pick_corpus`, `ensure_corpus_allows_file`,
    //! `first_corpus_root`, `atomic_write_no_follow`, `list_corpus_files`)
    //! moved to `hallouminate_domain::corpus` and are tested there once,
    //! against a single contract. These tests only cover the daemon-only
    //! helpers (`derived_corpus_name`, `pong_value`).

    use super::*;

    fn counts_result(date: Option<&str>, files: usize, directory: &str) -> DaemonResponse {
        use hallouminate_domain::corpus::LifecycleStatus;
        use hallouminate_domain::ground::{DocFile, FileCoverage, GroundResponse, Stats};

        let mut docs = std::collections::BTreeMap::new();
        for rank in 1..=files {
            let path = format!("wiki/{directory}page-{rank:04}.md");
            docs.insert(
                format!("/{path}"),
                DocFile {
                    summary: None,
                    keywords: Vec::new(),
                    status: Some(LifecycleStatus::Reviewed),
                    last_verified: date.map(str::to_owned),
                    score: 1.0 / (files + 1 - rank) as f64,
                    z_score: None,
                    mtime: "2026-01-01T00:00:00Z".to_string(),
                    corpus: "wiki".to_string(),
                    path: Some(path),
                    stale: false,
                    chunks: Vec::new(),
                    coverage: Some(FileCoverage {
                        chunks: 3,
                        pages: Some(2),
                    }),
                },
            );
        }

        ground_result(GroundResponse {
            query: "phrase".to_string(),
            took_ms: 5,
            stats: Stats { hits: files * 3 },
            docs,
            files: Vec::new(),
            code: std::collections::BTreeMap::new(),
            warnings: Vec::new(),
        })
    }

    #[test]
    fn ground_counts_fit_the_ipc_frame_with_escaped_dates() {
        let response = counts_result(Some(&"\t".repeat(512)), 2_000, "");
        let mut frame = serde_json::to_vec(&response).expect("encode IPC response");
        frame.push(b'\n');
        assert!(
            frame.len() <= crate::framing::MAX_IPC_LINE_BYTES,
            "counts response needs {} IPC bytes",
            frame.len()
        );

        let DaemonResponse::Ok { result } = response else {
            panic!("ground should return counts");
        };
        let GroundResult { outline, response } =
            serde_json::from_value(result).expect("ground result");
        assert_eq!(response.stats.hits, 6_000);
        assert_eq!(response.docs.len(), 2_000);
        for doc in response.docs.values() {
            let coverage = doc.coverage.expect("matched counts");
            assert_eq!(coverage.chunks, 3);
            assert_eq!(coverage.pages, Some(2));
            assert_eq!(
                doc.status,
                Some(hallouminate_domain::corpus::LifecycleStatus::Reviewed)
            );
            assert!(doc.last_verified.is_none());
        }
        assert_eq!(
            outline.matches("3 matched chunks on 2 pages").count(),
            2_000
        );
        assert_eq!(outline.matches("status: reviewed").count(), 2_000);
        assert!(!outline.contains("last_verified:"));
        assert!(outline.find("page-2000.md").unwrap() < outline.find("page-0001.md").unwrap());
    }

    #[test]
    fn ground_counts_keep_labels_when_the_response_fits() {
        let response = counts_result(Some("2026-01-01"), 1, "");
        let DaemonResponse::Ok { result } = response else {
            panic!("ground should return counts");
        };
        assert_eq!(
            result["response"]["docs"]["/wiki/page-0001.md"]["status"],
            "reviewed"
        );
        assert_eq!(
            result["response"]["docs"]["/wiki/page-0001.md"]["last_verified"],
            "2026-01-01"
        );
        let outline = result["outline"].as_str().expect("outline");
        assert!(outline.contains("status: reviewed"));
        assert!(outline.contains("last_verified: 2026-01-01"));
    }

    #[test]
    fn ground_counts_drop_statuses_when_only_unlabeled_counts_fit() {
        let directory = format!("{}data/", "project-".repeat(18)).repeat(4);
        let response = counts_result(None, 2_000, &directory);
        let mut frame = serde_json::to_vec(&response).expect("encode IPC response");
        frame.push(b'\n');
        assert!(
            frame.len() <= crate::framing::MAX_IPC_LINE_BYTES,
            "counts response needs {} IPC bytes",
            frame.len()
        );

        let DaemonResponse::Ok { result } = response else {
            panic!("ground should return counts");
        };
        let GroundResult { outline, response } =
            serde_json::from_value(result).expect("ground result");
        assert_eq!(response.stats.hits, 6_000);
        assert_eq!(response.docs.len(), 2_000);
        for doc in response.docs.values() {
            let coverage = doc.coverage.expect("matched counts");
            assert_eq!(coverage.chunks, 3);
            assert_eq!(coverage.pages, Some(2));
            assert!(doc.status.is_none());
        }
        assert_eq!(
            outline.matches("3 matched chunks on 2 pages").count(),
            2_000
        );
        assert!(!outline.contains("status:"));
        assert!(outline.find("page-2000.md").unwrap() < outline.find("page-0001.md").unwrap());
    }

    #[test]
    fn ground_counts_frame_fit_includes_the_newline() {
        let cap = crate::framing::MAX_IPC_LINE_BYTES;
        let empty = DaemonResponse::invalid_params("");
        let overhead = serde_json::to_vec(&empty)
            .expect("encode IPC response")
            .len()
            + 1;
        for (line_bytes, fits) in [(cap, true), (cap + 1, false)] {
            let reply = DaemonResponse::invalid_params("x".repeat(line_bytes - overhead));
            let mut frame = serde_json::to_vec(&reply).expect("encode IPC response");
            frame.push(b'\n');
            assert_eq!(frame.len(), line_bytes);
            assert_eq!(ground_frame_fits(&reply), fits);
        }
    }

    fn ground_request() -> GroundRequest {
        serde_json::from_value(serde_json::json!({ "query": "q" })).expect("minimal ground request")
    }

    /// The candidate pool must come from configuration, not a hardcoded
    /// constant. A fixed 50 is a large share of a small corpus and a
    /// vanishing share of a large one, which is why it is tunable per
    /// corpus.
    /// `limit` is unvalidated client input and sizes the ripgrep budget as
    /// `limit * terms.len()`, so an outsized request must not steer how
    /// much work the daemon does.
    #[test]
    fn ground_opts_clamps_a_request_limit_above_the_ceiling() {
        let cfg = Config::default();
        let mut req = ground_request();
        req.limit = Some(MAX_GROUND_LIMIT * 100);
        let opts = ground_opts(&cfg, &req);
        assert_eq!(
            opts.limit, MAX_GROUND_LIMIT,
            "an over-large request limit must clamp to the ceiling"
        );
    }

    #[test]
    fn ground_opts_leave_a_request_limit_below_the_ceiling_alone() {
        let cfg = Config::default();
        let mut req = ground_request();
        req.limit = Some(75);
        assert_eq!(
            ground_opts(&cfg, &req).limit,
            75,
            "a reasonable request limit must pass through unchanged"
        );
    }

    #[test]
    fn ground_opts_take_the_candidate_pool_from_config_when_the_request_omits_it() {
        let mut cfg = Config::default();
        cfg.search.limit_default = 200;
        let opts = ground_opts(&cfg, &ground_request());
        assert_eq!(opts.limit, 200, "configured pool must reach GroundOpts");
    }

    #[test]
    fn an_explicit_request_limit_overrides_the_configured_pool() {
        let mut cfg = Config::default();
        cfg.search.limit_default = 200;
        let mut req = ground_request();
        req.limit = Some(7);
        assert_eq!(ground_opts(&cfg, &req).limit, 7);
    }

    #[test]
    fn ground_opts_default_pool_is_fifty() {
        let opts = ground_opts(&Config::default(), &ground_request());
        assert_eq!(
            opts.limit, 50,
            "omitting the config key must preserve the historical pool size"
        );
    }

    #[test]
    fn ground_opts_default_caps_are_five_files_and_two_chunks() {
        let opts = ground_opts(&Config::default(), &ground_request());
        assert_eq!(opts.top_files, 5);
        assert_eq!(opts.chunks_per_file, 2);
        let domain = GroundOpts::default();
        assert_eq!(
            opts.top_files, domain.top_files,
            "config and domain file caps must agree"
        );
        assert_eq!(
            opts.chunks_per_file, domain.chunks_per_file,
            "config and domain chunk caps must agree"
        );
        assert_eq!(
            opts.limit, domain.limit,
            "config and domain candidate pools must agree"
        );
    }

    #[test]
    fn ground_opts_take_file_and_chunk_caps_from_config_when_the_request_omits_them() {
        let mut cfg = Config::default();
        cfg.search.top_files_default = 10;
        cfg.search.chunks_per_file_default = 3;
        let opts = ground_opts(&cfg, &ground_request());
        assert_eq!(opts.top_files, 10);
        assert_eq!(opts.chunks_per_file, 3);
    }

    #[test]
    fn explicit_request_caps_override_the_configured_file_and_chunk_caps() {
        let mut cfg = Config::default();
        cfg.search.top_files_default = 10;
        cfg.search.chunks_per_file_default = 3;
        let mut req = ground_request();
        req.top_files = Some(7);
        req.chunks_per_file = Some(1);
        let opts = ground_opts(&cfg, &req);
        assert_eq!(opts.top_files, 7);
        assert_eq!(opts.chunks_per_file, 1);
    }

    #[test]
    fn derived_corpus_name_emits_canonical_string_for_valid_inputs() {
        let name = derived_corpus_name("tern", RepoCorpusKind::Wiki)
            .expect("valid repo name must succeed");
        assert_eq!(name, "repo:tern:wiki");
    }

    #[test]
    fn derived_corpus_name_surfaces_underlying_error_as_string() {
        let err =
            derived_corpus_name("", RepoCorpusKind::Wiki).expect_err("empty repo name must fail");
        assert!(err.contains("empty"), "got: {err}");
    }

    #[test]
    fn pong_value_carries_the_daemon_binary_version() {
        // Curd C: the Ping reply is a `{ "version": <BUILD_IDENTITY> }`
        // envelope, not the bare `"pong"` string — the MCP bootstrap reads
        // this field to detect cross-build skew.
        assert_eq!(pong_value()["version"], BUILD_IDENTITY);
    }

    /// A normal mtime (well under `i64::MAX` ms) converts to the exact
    /// millisecond count — the happy path the indexer relies on for change
    /// detection.
    #[test]
    fn mtime_ms_from_duration_passes_through_normal_value() {
        let dur = std::time::Duration::from_millis(1_700_000_000_000);
        let got =
            mtime_ms_from_duration(dur, Path::new("/tmp/a.md")).expect("a sane mtime must convert");
        assert_eq!(got, 1_700_000_000_000_i64);
    }

    /// Boundary: exactly `i64::MAX` milliseconds is the largest representable
    /// mtime and must convert, not error. Pins the conversion to `<`-overflow
    /// semantics so a future off-by-one (rejecting the max valid value) is
    /// caught.
    #[test]
    fn mtime_ms_from_duration_accepts_i64_max_milliseconds() {
        let max_ms = u64::try_from(i64::MAX).unwrap();
        let dur = std::time::Duration::from_millis(max_ms);
        let got = mtime_ms_from_duration(dur, Path::new("/tmp/max.md"))
            .expect("i64::MAX ms is representable and must convert");
        assert_eq!(got, i64::MAX);
    }

    /// WHY this matters: the old `.as_millis() as i64` silently truncated the
    /// `u128`, so a duration whose millisecond count exceeds `i64::MAX` would
    /// wrap into a bogus (possibly negative) mtime the indexer would then
    /// trust for change detection — masking edits or forcing needless
    /// re-embeds. `i64::try_from` must reject it loudly instead. Tests the
    /// first value past the boundary (`i64::MAX + 1` ms), so an off-by-one in
    /// the bound would be caught alongside the gross-overflow case.
    #[test]
    fn mtime_ms_from_duration_errors_one_past_i64_max() {
        let overflow_ms = u64::try_from(i64::MAX).unwrap() + 1;
        let dur = std::time::Duration::from_millis(overflow_ms);
        let err = mtime_ms_from_duration(dur, Path::new("/tmp/huge.md"))
            .expect_err("an mtime past i64::MAX ms must error, not truncate");
        let msg = err.to_string();
        assert!(
            msg.contains("overflows i64") && msg.contains("huge.md"),
            "overflow error must name the cause and file: {msg}",
        );
    }

    /// FileEntry is re-exported from the shared sandbox module to keep the
    /// daemon's response struct serializing the same shape as before the
    /// extract — list_files clients depend on the `{ path, absolute_path }`
    /// field names.
    #[test]
    fn file_entry_re_export_keeps_field_names() {
        let entry = FileEntry {
            path: "a.md".to_string(),
            absolute_path: "/r/a.md".to_string(),
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["path"], "a.md");
        assert_eq!(json["absolute_path"], "/r/a.md");
    }

    // ── validate_wiki_path: the shared add/read/delete preamble ──────────
    //
    // Curd B folded the five-step validation that `handle_add_markdown`,
    // `handle_read_markdown`, and `handle_delete_markdown` each repeated
    // verbatim onto `validate_wiki_path`. Its doc promises the handlers'
    // error shapes survive "byte-for-byte" and that every step still fires.
    // The underlying helpers are unit-tested in `sandbox`, but nothing pinned
    // the wiring: that the helper maps each failing step onto `InvalidParams`
    // (not `Internal`) and that no middle step (e.g. the glob check) was
    // dropped in the extraction. These tests lock that seam.

    fn wiki_corpus_at(root: &Path) -> CorpusConfig {
        CorpusConfig {
            name: "repo:tern:wiki".into(),
            paths: vec![root.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".into()],
            exclude: vec![],
            global: false,
        }
    }

    fn assert_invalid_params(resp: DaemonResponse, needle: &str) {
        match resp {
            DaemonResponse::Err { kind, message } => {
                assert_eq!(
                    kind,
                    ErrorKind::InvalidParams,
                    "a validation failure must surface as InvalidParams, not a \
                     server fault: {message}",
                );
                assert!(
                    message.contains(needle),
                    "error must explain the failing step (want {needle:?}): {message}",
                );
            }
            DaemonResponse::Ok { result } => {
                panic!("expected an InvalidParams error, got Ok({result:?})");
            }
        }
    }

    #[test]
    fn validate_wiki_path_returns_corpus_root_and_relative_on_valid_input() {
        // Happy path: a known corpus + a glob-allowed relative file resolves to
        // the tuple the handlers then write/read/delete against. The relative
        // path is returned verbatim (not joined onto root) so the caller keeps
        // building `root.join(relative)` exactly as before the extract.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let corpus = wiki_corpus_at(&root);
        let (got_corpus, got_root, got_relative) = validate_wiki_path(
            std::slice::from_ref(&corpus),
            "repo:tern:wiki",
            "notes/a.md",
        )
        .expect("valid corpus + path must resolve");
        assert_eq!(got_corpus.name, "repo:tern:wiki");
        assert_eq!(got_root, root);
        assert_eq!(got_relative, std::path::PathBuf::from("notes/a.md"));
    }

    #[test]
    fn validate_wiki_path_maps_unknown_corpus_to_invalid_params() {
        // First step (`pick_corpus`): an unknown corpus name is caller error,
        // so it must be InvalidParams — never Internal, which clients retry.
        let tmp = tempfile::tempdir().unwrap();
        let corpus = wiki_corpus_at(tmp.path());
        let resp = validate_wiki_path(std::slice::from_ref(&corpus), "repo:nope:wiki", "a.md")
            .expect_err("unknown corpus must fail validation");
        assert_invalid_params(resp, "not found");
    }

    #[test]
    fn validate_wiki_path_rejects_path_traversal_as_invalid_params() {
        // Third step (`safe_relative_path`): a `..` escape must be refused at
        // the boundary, mapped to InvalidParams. Proves the path-sandbox step
        // is still wired into the shared preamble.
        let tmp = tempfile::tempdir().unwrap();
        let corpus = wiki_corpus_at(tmp.path());
        let resp = validate_wiki_path(
            std::slice::from_ref(&corpus),
            "repo:tern:wiki",
            "../../etc/passwd",
        )
        .expect_err("path traversal must fail validation");
        assert_invalid_params(resp, "normal file components");
    }

    #[test]
    fn validate_wiki_path_enforces_corpus_globs_as_invalid_params() {
        // Fourth step (`ensure_corpus_allows_file`): a glob-allowed path passes
        // the earlier steps but is excluded by the corpus's `**/*.md` include
        // set. This is the middle step most easily dropped in a refactor — a
        // `.txt` path that sails through `safe_relative_path` would silently be
        // accepted if the glob check were lost. Pin that it still fires.
        let tmp = tempfile::tempdir().unwrap();
        let corpus = wiki_corpus_at(tmp.path());
        let resp = validate_wiki_path(
            std::slice::from_ref(&corpus),
            "repo:tern:wiki",
            "notes/a.txt",
        )
        .expect_err("a non-markdown path must be rejected by corpus globs");
        assert_invalid_params(resp, "not included by corpus globs");
    }

    // ── dispatch + resolve_for_cwd integration ──────────────────────────
    //
    // These tests cover AC #2 from .cheese/specs/repo-config-discovery.md:
    // dispatch consumes `req.cwd` via `resolve_for_cwd` on every request,
    // and a discovery / merge failure surfaces to the client as
    // `InvalidParams` (not a silent fall-back to baseline-only).

    use std::path::Path;

    use crate::ErrorKind;

    /// Build a `DaemonState` with a baseline `Config` that points its
    /// ground_dir at a tempdir-local subdir. Embedder load is tolerated
    /// failure on first run (see `DaemonState::open`), so a cold cache
    /// doesn't break tests that don't exercise the embedder.
    async fn state_with_ground(ground_dir: &Path, baseline_toml: &str) -> DaemonState {
        state_with_cold_wait(ground_dir, baseline_toml, 0).await
    }

    /// Like `state_with_ground`, with an explicit `search.cold_wait_ms`. Other
    /// tests run no pump, so they pass 0 and never wait for a queued root.
    async fn state_with_cold_wait(
        ground_dir: &Path,
        baseline_toml: &str,
        cold_wait_ms: u64,
    ) -> DaemonState {
        let toml = format!(
            "{baseline_toml}\n[storage]\nground_dir = {}\n",
            toml::Value::String(ground_dir.display().to_string()),
        );
        let mut cfg: Config = toml::from_str(&toml).expect("baseline toml parses");
        cfg.search.cold_wait_ms = cold_wait_ms;
        DaemonState::open(cfg, None)
            .await
            .expect("open daemon state")
    }

    fn write_repo_layer(repo_root: &Path, body: &str) {
        let cfg_dir = repo_root.join(".hallouminate");
        std::fs::create_dir_all(&cfg_dir).expect("mkdir .hallouminate");
        std::fs::write(cfg_dir.join("config.toml"), body).expect("write repo config");
    }

    #[tokio::test]
    async fn catch_up_indexes_and_deletes_across_multiple_roots_then_skips_no_work() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root_a = tmp.path().join("docs_a");
        let root_b = tmp.path().join("docs_b");
        std::fs::create_dir_all(&root_a).expect("mkdir docs_a");
        std::fs::create_dir_all(&root_b).expect("mkdir docs_b");
        let ground = tmp.path().join("ground");
        let baseline = format!(
            "[[corpus]]\nname = \"docs\"\npaths = [{}, {}]\nglobs = [\"**/*.md\"]\n[embeddings]\nenabled = false\n",
            toml::Value::String(root_a.display().to_string()),
            toml::Value::String(root_b.display().to_string()),
        );
        let state = state_with_ground(&ground, &baseline).await;
        std::fs::write(root_a.join("a.md"), "# Root A\n\nbody a\n").expect("write a.md");
        let secondary = root_b.join("b.md");
        std::fs::write(&secondary, "# Root B\n\nbody b\n").expect("write b.md");

        state.set_last_activity_secs_for_test(u64::MAX);
        catch_up_index(state.clone()).await;
        assert_eq!(
            state.last_activity_secs(),
            u64::MAX,
            "boot catch-up without embeddings must not reset idle-exit",
        );
        let corpus = state
            .baseline()
            .effective_corpora()
            .expect("corpora")
            .into_iter()
            .find(|c| c.name == "docs")
            .expect("docs corpus present");
        let corpus_keys = corpus.corpus_keys();
        assert_eq!(
            corpus_keys.len(),
            2,
            "both configured roots need exact keys"
        );
        let root_a_files = state
            .store()
            .list_files(&corpus_keys[0])
            .await
            .expect("list root a");
        let root_b_files = state
            .store()
            .list_files(&corpus_keys[1])
            .await
            .expect("list root b");
        assert_eq!(root_a_files.len(), 1, "root A must be caught up");
        assert_eq!(root_b_files.len(), 1, "root B must be caught up");
        assert_eq!(root_a_files[0].corpus_key, corpus_keys[0]);
        assert_eq!(root_b_files[0].corpus_key, corpus_keys[1]);

        std::fs::remove_file(&secondary).expect("remove secondary file");
        let res = state
            .resources_for(state.baseline())
            .await
            .expect("resources_for");
        let stats = catch_up_corpus(
            &res,
            &state.make_registry(),
            &corpus,
            state_write_lane(&state),
        )
        .await
        .expect("catch_up_corpus")
        .expect("secondary-root deletion needs work");
        assert_eq!(stats.files_deleted, 1, "secondary root row must be pruned");
        assert_eq!(
            state
                .store()
                .list_files(&corpus_keys[0])
                .await
                .expect("list root a after delete")
                .len(),
            1,
            "root A must survive root B deletion",
        );
        assert!(
            state
                .store()
                .list_files(&corpus_keys[1])
                .await
                .expect("list root b after delete")
                .is_empty(),
            "root B deletion must remove only its exact rows",
        );
        assert!(
            catch_up_corpus(
                &res,
                &state.make_registry(),
                &corpus,
                state_write_lane(&state)
            )
            .await
            .expect("no-work catch_up_corpus")
            .is_none(),
            "an unchanged multi-root corpus must produce Ok(None)",
        );
    }

    #[tokio::test]
    async fn dispatch_ping_is_config_independent_and_reports_version() {
        // Curd C: `Ping` is a config-independent control op handled BEFORE
        // `resolve_for_cwd`, so it returns the versioned pong envelope even
        // when `cwd` has no discoverable repo config — a liveness/version
        // probe must not depend on the probing client's working directory.
        let tmp = tempfile::tempdir().expect("tempdir");
        // Deliberately do NOT seed a repo layer; resolve_for_cwd would fail
        // for a config-dependent op, but Ping must still succeed.
        let cwd = tmp.path().to_path_buf();
        let ground = tmp.path().join("ground");
        let state = state_with_ground(&ground, "").await;

        let req = DaemonRequest::new(cwd, DaemonRequestPayload::Ping);
        let resp = dispatch(&state, req).await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert_eq!(result, pong_value(), "ping must return the versioned pong");
            }
            DaemonResponse::Err { kind, message } => {
                panic!("ping must succeed regardless of cwd; got {kind:?}: {message}");
            }
        }
    }

    #[tokio::test]
    async fn dispatch_status_skips_repository_discovery() {
        // A `.git` boundary without a config layer makes `resolve_for_cwd`
        // fail, so a report from here proves that status never ran it.
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_root = tmp.path().join("unconfigured");
        std::fs::create_dir_all(repo_root.join(".git")).expect("mkdir .git");
        let state = state_with_ground(&tmp.path().join("ground"), "").await;

        let req = DaemonRequest::new(repo_root, DaemonRequestPayload::Status);
        match dispatch(&state, req).await {
            DaemonResponse::Ok { result } => {
                serde_json::from_value::<crate::ipc::StatusReport>(result)
                    .expect("status must return a StatusReport");
            }
            DaemonResponse::Err { kind, message } => {
                panic!("status must succeed regardless of cwd; got {kind:?}: {message}");
            }
        }
    }
    #[tokio::test]
    async fn dispatch_above_all_repos_falls_back_to_baseline_corpora() {
        // Issue #102: a `cwd` whose ancestry contains neither `.hallouminate/`
        // nor `.git` until the filesystem root must NOT hard-error every op.
        // The discovery walk reaches the root with no boundary, so dispatch
        // resolves baseline-only — the baseline-declared corpora stay reachable
        // from a parent-of-repos directory instead of being stranded.
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().to_path_buf();
        let ground = tmp.path().join("ground");
        // Baseline declares a globally-searchable corpus (the XDG analogue of
        // `cheese-global` in the issue repro).
        let state = state_with_ground(
            &ground,
            "[[corpus]]\nname = \"cheese-global\"\npaths = [\"/srv/cheese-global\"]\n",
        )
        .await;

        // ListCorpora is config-dependent (it runs `resolve_for_cwd`); from
        // above all repos it must list the baseline corpus, not error.
        let req = DaemonRequest::new(cwd.clone(), DaemonRequestPayload::ListCorpora);
        let resp = dispatch(&state, req).await;
        match resp {
            DaemonResponse::Ok { result } => {
                let entries = result.as_array().expect("ListCorpora returns an array");
                let names: Vec<&str> = entries
                    .iter()
                    .filter_map(|e| e.get("name").and_then(serde_json::Value::as_str))
                    .collect();
                assert!(
                    names.contains(&"cheese-global"),
                    "baseline corpus must be reachable from above all repos; got {names:?}",
                );
            }
            // Unusual CI sandbox whose tmp tree sits inside a checkout trips a
            // `.git` boundary before the root — that path is still a hard error
            // (covered explicitly below), and acceptable here.
            DaemonResponse::Err { kind, message } => {
                assert_eq!(kind, ErrorKind::InvalidParams, "{message}");
                assert!(message.contains("stopped at repo root"), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn dispatch_inside_repo_without_config_still_hard_errors() {
        // Issue #102 keeps the deliberate in-repo strictness: a `.git` boundary
        // with no `.hallouminate/config.toml` between cwd and the repo root must
        // still fail every config-dependent op rather than silently fall back to
        // baseline-only. Only the no-`.git` parent-dir case soft-falls-back.
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_root = tmp.path().to_path_buf();
        std::fs::create_dir(repo_root.join(".git")).expect("mkdir .git");
        let cwd = repo_root.join("src");
        std::fs::create_dir_all(&cwd).expect("mkdir nested");
        let ground = tmp.path().join("ground");
        let state = state_with_ground(&ground, "").await;

        let req = DaemonRequest::new(cwd, DaemonRequestPayload::ListCorpora);
        let resp = dispatch(&state, req).await;
        match resp {
            DaemonResponse::Err { kind, message } => {
                assert_eq!(
                    kind,
                    ErrorKind::InvalidParams,
                    "discovery failure must map to InvalidParams: {message}",
                );
                assert!(
                    message.contains("stopped at repo root"),
                    "in-repo discovery error must explain the boundary: {message}",
                );
            }
            DaemonResponse::Ok { result } => {
                panic!("must not fall back to baseline-only inside a repo; got Ok({result:?})");
            }
        }
    }

    #[tokio::test]
    async fn dispatch_with_scalar_conflict_returns_config_error() {
        // Baseline explicitly sets `embeddings.cache_dir = "/a"`; repo layer
        // explicitly sets `embeddings.cache_dir = "/b"`. `merge_layers`
        // refuses the conflict, and dispatch must propagate that as
        // `InvalidParams` with the offending field named.
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().to_path_buf();
        write_repo_layer(&cwd, "[embeddings]\ncache_dir = \"/b\"\n");
        let ground = tmp.path().join("ground");
        let state = state_with_ground(&ground, "[embeddings]\ncache_dir = \"/a\"\n").await;

        // ListCorpora runs `resolve_for_cwd`; Ping no longer does (Curd C).
        let req = DaemonRequest::new(cwd, DaemonRequestPayload::ListCorpora);
        let resp = dispatch(&state, req).await;
        match resp {
            DaemonResponse::Err { kind, message } => {
                assert_eq!(
                    kind,
                    ErrorKind::InvalidParams,
                    "merge conflict must map to InvalidParams: {message}",
                );
                assert!(
                    message.contains("embeddings.cache_dir"),
                    "conflict error must name the field: {message}",
                );
                assert!(
                    message.contains("\"/a\"") && message.contains("/b\""),
                    "conflict error must show both values: {message}",
                );
            }
            DaemonResponse::Ok { result } => {
                panic!("scalar conflict must error; got Ok({result:?})");
            }
        }
    }

    /// AC #7 regression: when the daemon was booted with a known baseline
    /// source path (XDG or `--config PATH`), scalar-conflict messages must
    /// name that path so the user knows which file holds the offending
    /// baseline value. Before this curd, dispatch passed `xdg_path: None`
    /// hard-coded and conflict messages said `"(XDG baseline)"` instead.
    #[tokio::test]
    async fn dispatch_scalar_conflict_names_baseline_xdg_path_when_known() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().to_path_buf();
        write_repo_layer(&cwd, "[embeddings]\ncache_dir = \"/b\"\n");
        let ground = tmp.path().join("ground");
        let baseline_path = tmp.path().join("baseline.toml");
        // Construct state with an explicit baseline source path. The path
        // itself doesn't have to be the file the toml came from (the daemon
        // already has the parsed Config in memory by this point); we just
        // need a sentinel string to verify it lands in the diagnostic.
        let baseline_toml = format!(
            "[embeddings]\ncache_dir = \"/a\"\n[storage]\nground_dir = {}\n",
            toml::Value::String(ground.display().to_string()),
        );
        let cfg: Config = toml::from_str(&baseline_toml).expect("baseline parses");
        let state = DaemonState::open(cfg, Some(baseline_path.clone()))
            .await
            .expect("open with xdg_path");

        // ListCorpora runs `resolve_for_cwd`; Ping no longer does (Curd C).
        let req = DaemonRequest::new(cwd, DaemonRequestPayload::ListCorpora);
        let resp = dispatch(&state, req).await;
        let DaemonResponse::Err { message, .. } = resp else {
            panic!("scalar conflict must error");
        };
        assert!(
            message.contains(&baseline_path.display().to_string()),
            "conflict message must name the baseline source path: {message}",
        );
        assert!(
            !message.contains("(XDG baseline)"),
            "must not fall back to the unsourced placeholder: {message}",
        );
    }

    // --- #135: mtime_ms_from_rfc3339 ---

    #[test]
    fn mtime_ms_from_rfc3339_parses_known_timestamp() {
        // 2026-04-30T10:11:23Z in ms since epoch.
        let ms = mtime_ms_from_rfc3339("2026-04-30T10:11:23Z");
        assert_eq!(ms, 1_777_543_883_000_i64);
    }

    #[test]
    fn mtime_ms_from_rfc3339_returns_i64_min_for_invalid_input() {
        // Invalid timestamps must produce i64::MIN so any real disk mtime
        // compares as newer — safe-to-mark-stale rather than hiding drift.
        let ms = mtime_ms_from_rfc3339("not-a-date");
        assert_eq!(ms, i64::MIN);
    }

    // --- #135: stale-detection ---
    // These tests call `mark_stale` directly so they exercise the real
    // production function; deleting the `mark_stale` call from
    // `handle_ground` would leave this wiring untested and require
    // the integration test in tests/daemon.rs to catch it.

    #[tokio::test]
    async fn stale_false_when_file_unchanged_since_index() {
        // Build a GroundResponse whose indexed mtime matches the file's real
        // disk mtime — stale must be false.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("doc.md");
        std::fs::write(&file, "# Title\n\nBody text.\n").expect("write");

        let meta = std::fs::metadata(&file).expect("stat");
        let disk_ms = meta
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let indexed_mtime = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(disk_ms)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        let abs = canonicalize_or_passthrough(&file);
        let abs_str = abs.as_path().to_str().unwrap().to_string();
        let mut docs = std::collections::BTreeMap::new();
        docs.insert(
            abs_str.clone(),
            hallouminate_domain::ground::DocFile {
                summary: None,
                keywords: vec![],
                status: None,
                last_verified: None,
                score: 0.5,
                z_score: None,
                mtime: indexed_mtime,
                corpus: "test".into(),
                path: None,
                stale: false,
                chunks: vec![],
                coverage: None,
            },
        );
        let mut response = hallouminate_domain::ground::GroundResponse {
            query: "test".into(),
            took_ms: 0,
            stats: hallouminate_domain::ground::Stats { hits: 1 },
            docs,
            files: Vec::new(),
            code: std::collections::BTreeMap::new(),
            warnings: vec![],
        };

        mark_stale(&mut response).await;

        assert!(
            !response.docs[&abs_str].stale,
            "file unchanged since index must not be stale"
        );
    }

    #[tokio::test]
    async fn stale_true_when_file_modified_after_index() {
        // Simulate an indexed mtime one second in the past — stale must be true.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("doc.md");
        std::fs::write(&file, "# Title\n\nOriginal.\n").expect("write");

        let meta = std::fs::metadata(&file).expect("stat");
        let disk_ms = meta
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let past_ms = disk_ms - 1_000; // indexed one second earlier
        let indexed_mtime = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(past_ms)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        let abs = canonicalize_or_passthrough(&file);
        let abs_str = abs.as_path().to_str().unwrap().to_string();
        let mut docs = std::collections::BTreeMap::new();
        docs.insert(
            abs_str.clone(),
            hallouminate_domain::ground::DocFile {
                summary: None,
                keywords: vec![],
                status: Some(hallouminate_domain::corpus::LifecycleStatus::Reviewed),
                last_verified: Some("indexed label".into()),
                score: 0.5,
                z_score: None,
                mtime: indexed_mtime,
                corpus: "test".into(),
                path: None,
                stale: false,
                chunks: vec![],
                coverage: None,
            },
        );
        let mut response = hallouminate_domain::ground::GroundResponse {
            query: "test".into(),
            took_ms: 0,
            stats: hallouminate_domain::ground::Stats { hits: 1 },
            docs,
            files: Vec::new(),
            code: std::collections::BTreeMap::new(),
            warnings: vec![],
        };

        mark_stale(&mut response).await;

        assert!(
            response.docs[&abs_str].stale,
            "file modified after index must be stale"
        );
        assert_eq!(
            response.docs[&abs_str].status,
            Some(hallouminate_domain::corpus::LifecycleStatus::Reviewed),
        );
        assert_eq!(
            response.docs[&abs_str].last_verified.as_deref(),
            Some("indexed label"),
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corpus_stats_aggregate_multiple_exact_roots_without_exposing_identity() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root_a = tmp.path().join("wiki-a");
        let root_b = tmp.path().join("wiki-b");
        std::fs::create_dir_all(&root_a).expect("mkdir wiki-a");
        std::fs::create_dir_all(&root_b).expect("mkdir wiki-b");
        let ground = tmp.path().join("ground");
        let corpus = CorpusConfig {
            name: "test".into(),
            paths: vec![
                root_a.to_string_lossy().into_owned(),
                root_a.to_string_lossy().into_owned(),
                root_b.to_string_lossy().into_owned(),
            ],
            globs: vec!["**/*.md".into()],
            exclude: vec![],
            global: false,
        };
        let repo_config = format!(
            "[[corpus]]\nname = \"test\"\npaths = [{}, {}, {}]\nglobs = [\"**/*.md\"]\n",
            toml::Value::String(root_a.display().to_string()),
            toml::Value::String(root_a.display().to_string()),
            toml::Value::String(root_b.display().to_string()),
        );
        write_repo_layer(tmp.path(), &repo_config);
        let state = state_with_ground(&ground, "[embeddings]\nenabled = false\n").await;
        std::fs::write(root_a.join("a.md"), "# Doc A\n\nContent A.\n").expect("write a");
        let root_b_file = root_b.join("b.md");
        std::fs::write(&root_b_file, "# Doc B\n\nContent B.\n").expect("write b");

        let index_resp = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("test".to_string()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        assert!(
            matches!(index_resp, DaemonResponse::Ok { .. }),
            "index must succeed: {index_resp:?}",
        );

        let corpus_keys = corpus.corpus_keys();
        assert_eq!(
            corpus_keys.len(),
            2,
            "identical configured roots must deduplicate",
        );
        let root_a_before = state
            .store()
            .corpus_chunk_stats(&corpus_keys[0])
            .await
            .expect("root a stats before root b reindex");
        tokio::time::sleep(Duration::from_millis(5)).await;
        std::fs::write(&root_b_file, "# Doc B\n\nContent B updated.\n").expect("rewrite b");
        let reindex_resp = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("test".to_string()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        assert!(
            matches!(reindex_resp, DaemonResponse::Ok { .. }),
            "root b reindex must succeed: {reindex_resp:?}",
        );

        let root_a_stats = state
            .store()
            .corpus_chunk_stats(&corpus_keys[0])
            .await
            .expect("root a stats");
        let root_b_stats = state
            .store()
            .corpus_chunk_stats(&corpus_keys[1])
            .await
            .expect("root b stats");
        assert_eq!(root_a_stats.indexed_files, 1);
        assert_eq!(root_b_stats.indexed_files, 1);
        assert_eq!(
            root_a_stats.last_indexed_ms, root_a_before.last_indexed_ms,
            "reindexing root B must not advance root A's timestamp",
        );
        let root_a_last = root_a_stats
            .last_indexed_ms
            .expect("root a has an indexed timestamp");
        let root_b_last = root_b_stats
            .last_indexed_ms
            .expect("root b has an indexed timestamp");
        assert!(
            root_b_last > root_a_last,
            "root B's later reindex must produce a newer timestamp",
        );

        std::fs::write(root_b.join("c.md"), "# Doc C\n\nUnindexed.\n").expect("write c");
        let resp = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::CorpusStats {
                    corpus: Some("test".to_string()),
                },
            ),
        )
        .await;
        let DaemonResponse::Ok { result } = resp else {
            panic!("corpus_stats must succeed: {resp:?}");
        };
        let mut result_keys = result
            .as_object()
            .expect("corpus_stats result must be an object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        result_keys.sort_unstable();
        assert_eq!(
            result_keys,
            vec![
                "corpus",
                "indexed_files",
                "last_indexed_ms",
                "total_chunks",
                "unindexed_files",
                "warnings",
            ],
            "public stats must contain only the stable root-free IPC fields",
        );
        let stats: CorpusStatsResult =
            serde_json::from_value(result).expect("parse CorpusStatsResult");
        assert_eq!(stats.indexed_files, 2, "both roots must be aggregated once");
        assert_eq!(
            stats.total_chunks,
            root_a_stats.total_chunks + root_b_stats.total_chunks,
            "chunk totals must aggregate exact root stats",
        );
        assert_eq!(stats.unindexed_files, 1, "disk comparison spans both roots");
        assert_eq!(
            stats.last_indexed_ms,
            Some(root_b_last),
            "aggregate timestamp must be the genuinely newer exact-root timestamp",
        );
        assert_eq!(stats.corpus, "test");
    }

    /// WHY: files excluded by the corpus `exclude` globs are out of scope and
    /// must not inflate `unindexed_files`. Without this, an excluded file that
    /// happens to match the `globs` include pattern would be counted as missing
    /// from the index, even though the corpus is intentionally ignoring it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corpus_stats_excludes_glob_excluded_files_from_unindexed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir wiki");
        let ground = tmp.path().join("ground");

        // Corpus includes *.md but explicitly excludes "excluded.md".
        let repo_config = format!(
            concat!(
                "[[corpus]]\nname = \"test\"\n",
                "paths = [{}]",
                "\nglobs = [\"**/*.md\"]\nexclude = [\"**/excluded.md\"]\n"
            ),
            toml::Value::String(corpus_dir.display().to_string())
        );
        write_repo_layer(tmp.path(), &repo_config);
        let state = state_with_ground(&ground, "[embeddings]\nenabled = false\n").await;

        // Write and index one normal file.
        std::fs::write(corpus_dir.join("indexed.md"), "# Indexed\n\nContent.\n")
            .expect("write indexed");
        let index_resp = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("test".to_string()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        assert!(
            matches!(index_resp, DaemonResponse::Ok { .. }),
            "index must succeed: {index_resp:?}"
        );

        // Write the excluded file to disk WITHOUT indexing it.
        // It matches the include glob (*.md) but is excluded by name.
        std::fs::write(
            corpus_dir.join("excluded.md"),
            "# Excluded\n\nShould not be counted as unindexed.\n",
        )
        .expect("write excluded");

        let resp = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::CorpusStats { corpus: None },
            ),
        )
        .await;
        let DaemonResponse::Ok { result } = resp else {
            panic!("corpus_stats must succeed: {resp:?}");
        };
        let stats: CorpusStatsResult =
            serde_json::from_value(result).expect("parse CorpusStatsResult");
        assert_eq!(stats.indexed_files, 1, "one file was indexed");
        // excluded.md is out of scope — it must not appear in unindexed_files.
        assert_eq!(
            stats.unindexed_files, 0,
            "excluded file must not count toward unindexed_files"
        );
    }

    /// WHY: a freshly-configured wiki corpus whose directory has never been
    /// created must return zeroed stats (indexed_files=0, unindexed_files=0),
    /// not an internal error. Without `ensure_paths_exist`, `list_corpus_files`
    /// → `scan()` fails fatally on the missing root.
    #[tokio::test]
    async fn corpus_stats_returns_zeroed_result_for_never_created_wiki_corpus() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_root = tmp.path();
        // The wiki dir (.hallouminate/wiki) is intentionally NOT created.
        let ground = tmp.path().join("ground");

        let repo_config = format!(
            "[[repository]]\nname = \"myrepo\"\npath = {}\n",
            toml::Value::String(repo_root.display().to_string()),
        );
        write_repo_layer(repo_root, &repo_config);
        let state = state_with_ground(&ground, "").await;

        let resp = dispatch(
            &state,
            DaemonRequest::new(
                repo_root.to_path_buf(),
                DaemonRequestPayload::CorpusStats {
                    corpus: Some("repo:myrepo:wiki".to_string()),
                },
            ),
        )
        .await;

        let DaemonResponse::Ok { result } = resp else {
            panic!(
                "corpus_stats on a never-created wiki corpus must return Ok, not an error: {resp:?}"
            );
        };
        let stats: CorpusStatsResult =
            serde_json::from_value(result).expect("parse CorpusStatsResult");
        assert_eq!(stats.indexed_files, 0, "no files indexed yet");
        assert_eq!(stats.total_chunks, 0, "no chunks yet");
        assert_eq!(stats.unindexed_files, 0, "empty dir has no unindexed files");
        assert!(
            stats.last_indexed_ms.is_none(),
            "never-indexed corpus must have null timestamp"
        );
        assert_eq!(stats.corpus, "repo:myrepo:wiki");
    }

    /// Shared scaffolding for the #427 coverage-warning tests: one `test`
    /// corpus rooted at `<tmp>/wiki`, embeddings disabled. Returns the corpus
    /// dir and a ready daemon state.
    async fn coverage_state(tmp: &Path) -> (std::path::PathBuf, DaemonState) {
        let corpus_dir = tmp.join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir wiki");
        let repo_config = format!(
            "[[corpus]]\nname = \"test\"\npaths = [{}]\nglobs = [\"**/*.md\"]\n",
            toml::Value::String(corpus_dir.display().to_string()),
        );
        write_repo_layer(tmp, &repo_config);
        let state = state_with_ground(&tmp.join("ground"), "[embeddings]\nenabled = false\n").await;
        (corpus_dir, state)
    }

    /// Index the `test` corpus via dispatch, asserting exactly one file was
    /// embedded — the precondition both coverage tests build on.
    async fn index_coverage_corpus(state: &DaemonState, cwd: &Path) {
        let resp = dispatch(
            state,
            DaemonRequest::new(
                cwd.to_path_buf(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("test".to_string()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { result } = resp else {
            panic!("index must succeed: {resp:?}");
        };
        let report: IndexReport = serde_json::from_value(result).expect("parse IndexReport");
        assert_eq!(report.corpora.len(), 1, "one corpus indexed: {report:?}");
        assert_eq!(
            report.corpora[0].files_upserted, 1,
            "exactly one file indexed: {report:?}"
        );
    }

    /// Ground the `test` corpus via dispatch and parse the result.
    async fn ground_coverage_corpus(state: &DaemonState, cwd: &Path) -> GroundResult {
        ground_named_corpus(state, cwd, "test").await
    }

    /// Ground one named corpus via dispatch and parse the result.
    async fn ground_named_corpus(state: &DaemonState, cwd: &Path, corpus: &str) -> GroundResult {
        let resp = dispatch(
            state,
            DaemonRequest::new(
                cwd.to_path_buf(),
                DaemonRequestPayload::Ground(
                    serde_json::from_value(serde_json::json!({
                        "query": "content",
                        "corpus": corpus,
                    }))
                    .expect("ground request"),
                ),
            ),
        )
        .await;
        let DaemonResponse::Ok { result } = resp else {
            panic!("ground must succeed: {resp:?}");
        };
        serde_json::from_value(result).expect("parse GroundResult")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ground_coverage_caps_real_scans_and_releases_cancelled_walks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("ground")).expect("mkdir ground");
        let mut repo_config = String::new();
        for number in 0..=MAX_CONCURRENT_COVERAGE_CHECKS {
            let corpus_dir = tmp.path().join(format!("wiki{number}"));
            std::fs::create_dir_all(&corpus_dir).expect("mkdir wiki");
            std::fs::write(corpus_dir.join("pending.md"), "# Pending\n\ncontent\n")
                .expect("write pending");
            repo_config.push_str(&format!(
                "[[corpus]]\nname = \"test{number}\"\npaths = [{}]\nglobs = [\"**/*.md\"]\n",
                toml::Value::String(corpus_dir.display().to_string())
            ));
        }
        write_repo_layer(tmp.path(), &repo_config);
        let state = state_with_ground(
            &tmp.path().join("ground"),
            "[embeddings]\nenabled = false\n",
        )
        .await;
        let gate = state.scan_cache().gate();
        let probe = state.coverage_probe();
        probe.block_store();
        probe.block_walk();
        struct WalkReleaseGuard {
            probe: std::sync::Arc<crate::state::CoverageProbe>,
            released: bool,
        }
        impl WalkReleaseGuard {
            fn release(&mut self) {
                if !self.released {
                    self.probe.release_walk();
                    self.probe.release_store();
                    self.released = true;
                }
            }
        }
        impl Drop for WalkReleaseGuard {
            fn drop(&mut self) {
                self.release();
            }
        }
        let mut walk_release = WalkReleaseGuard {
            probe: std::sync::Arc::clone(&probe),
            released: false,
        };
        async fn wait_for_active_walks(
            probe: std::sync::Arc<crate::state::CoverageProbe>,
            expected: usize,
        ) {
            let reached = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::task::spawn_blocking(move || probe.wait_for_active_walks(expected)),
            )
            .await
            .expect("coverage walk admission must make progress")
            .expect("coverage walk wait must not panic");
            assert!(
                reached,
                "coverage walk admission was released before the target"
            );
        }

        let mut requests = Vec::new();
        for expected_active in 1..=MAX_CONCURRENT_COVERAGE_CHECKS {
            let request_state = state.clone();
            let cwd = tmp.path().to_path_buf();
            let corpus = format!("test{}", expected_active - 1);
            requests.push(tokio::spawn(async move {
                ground_named_corpus(&request_state, &cwd, &corpus).await
            }));
            wait_for_active_walks(std::sync::Arc::clone(&probe), expected_active).await;
            assert_eq!(probe.active_walk(), expected_active);
        }

        let request_state = state.clone();
        let cwd = tmp.path().to_path_buf();
        let last_corpus = format!("test{MAX_CONCURRENT_COVERAGE_CHECKS}");
        requests.push(tokio::spawn(async move {
            ground_named_corpus(&request_state, &cwd, &last_corpus).await
        }));
        wait_for_active_walks(
            std::sync::Arc::clone(&probe),
            MAX_CONCURRENT_COVERAGE_CHECKS,
        )
        .await;
        assert_eq!(probe.active_walk(), MAX_CONCURRENT_COVERAGE_CHECKS);
        assert_eq!(probe.max_walk(), MAX_CONCURRENT_COVERAGE_CHECKS);
        for request in &requests {
            assert!(!request.is_finished());
        }
        assert_eq!(gate.available_permits(), 0);
        tokio::time::timeout(Duration::from_secs(5), async {
            while probe.requested_store() <= MAX_CONCURRENT_COVERAGE_CHECKS {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("every request must reach the store listing");
        probe.release_store();

        requests[0].abort();
        let cancelled = requests
            .remove(0)
            .await
            .expect_err("aborted coverage request must cancel");
        assert!(cancelled.is_cancelled());
        assert_eq!(probe.active_walk(), MAX_CONCURRENT_COVERAGE_CHECKS);
        assert_eq!(gate.available_permits(), 0);

        walk_release.release();
        for request in requests {
            let result = request
                .await
                .expect("remaining coverage request must complete");
            assert_eq!(result.response.query, "content");
        }
        assert_eq!(gate.available_permits(), MAX_CONCURRENT_COVERAGE_CHECKS);
        assert!(probe.max_store() > 0);
        assert!(probe.max_store() <= MAX_CONCURRENT_COVERAGE_CHECKS);
    }

    /// WHY (#427 part 2): when a queried corpus's index trails its on-disk
    /// listing, `ground` must say so in-band via a `warnings` entry so an agent
    /// reading an under-provisioned corpus sees the gap instead of concluding
    /// the content does not exist. Enumerable-but-unembedded files are surfaced
    /// where the caller actually looks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ground_warns_when_index_trails_on_disk_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (corpus_dir, state) = coverage_state(tmp.path()).await;

        // Index exactly one file...
        std::fs::write(
            corpus_dir.join("indexed.md"),
            "# Indexed\n\nAlpha content.\n",
        )
        .expect("write indexed");
        index_coverage_corpus(&state, tmp.path()).await;

        // ...then drop a second in-scope file on disk WITHOUT indexing it.
        std::fs::write(
            corpus_dir.join("unindexed.md"),
            "# Unindexed\n\nBeta content.\n",
        )
        .expect("write unindexed");

        let result = ground_coverage_corpus(&state, tmp.path()).await;
        let coverage = result
            .response
            .warnings
            .iter()
            .find(|w| w.code == "index-coverage")
            .expect("ground must emit an index-coverage warning when the index trails disk");
        assert_eq!(
            coverage.message,
            format!(
                "index coverage 1/2 files for test at {} — run `index` to build",
                corpus_dir.display()
            )
        );
    }

    /// WHY (#427 part 2): the coverage warning must not fire when every in-scope
    /// on-disk file is already indexed — otherwise a fully-provisioned corpus
    /// would nag on every query and train callers to ignore the signal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ground_omits_coverage_warning_when_index_is_complete() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (corpus_dir, state) = coverage_state(tmp.path()).await;

        std::fs::write(corpus_dir.join("only.md"), "# Only\n\nGamma content.\n")
            .expect("write only");
        index_coverage_corpus(&state, tmp.path()).await;

        let result = ground_coverage_corpus(&state, tmp.path()).await;
        assert!(
            !result
                .response
                .warnings
                .iter()
                .any(|w| w.code == "index-coverage"),
            "fully-indexed corpus must not emit a coverage warning: {:?}",
            result.response.warnings
        );
    }

    // ── index_single_file eviction policy ────────────────────────────────
    //
    // Regression for the multi-format-ingestion finding: on the single-file
    // (watch / add_markdown) path, a present-but-unreadable re-extraction
    // (corrupt workbook, non-UTF-8 text, unsupported type) must RETAIN the
    // file's last-good rows — matching bulk `index_corpus`, which never
    // deletes a file still on disk. Only a genuine truncate-to-empty re-index
    // evicts. Before the fix both skip kinds routed through
    // `files_skipped_empty`, so a transient parse failure silently dropped the
    // file from search.

    fn spreadsheet_corpus_at(root: &Path) -> CorpusConfig {
        CorpusConfig {
            name: "docs".into(),
            paths: vec![root.to_string_lossy().into_owned()],
            globs: vec!["**/*.csv".into()],
            exclude: vec![],
            global: false,
        }
    }

    /// Open an embeddings-OFF store. The eviction policy is independent of
    /// embeddings, so `None` keeps the test free of the embedding model.
    async fn open_off_store(dir: &Path) -> LanceStore {
        LanceStore::open_or_create(dir, "BAAI/bge-small-en-v1.5", false, false, None)
            .await
            .expect("open store")
    }

    async fn batched_test_store(root: &Path) -> (tempfile::TempDir, LanceStore, CorpusConfig) {
        let store_dir = tempfile::tempdir().unwrap();
        let store = open_off_store(store_dir.path()).await;
        (store_dir, store, wiki_corpus_at(root))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_files_batched_indexes_written_index_bytes_not_disk_bytes() {
        use hallouminate_domain::corpus::blake3_bytes;
        use hallouminate_domain::indexer::ChunkStore as _;
        use text_splitter::Characters;

        let corpus_dir = tempfile::tempdir().unwrap();
        let root = canonicalize_or_passthrough(corpus_dir.path())
            .as_path()
            .to_path_buf();
        let (_store_dir, store, corpus) = batched_test_store(&root).await;
        let corpus_key = corpus.primary_corpus_key().expect("wiki corpus key");
        let registry = HandlerRegistry::new(Characters, 1500);

        // The daemon wrote `written`; the disk now holds other bytes.
        let written = b"# Index\n\nThe daemon composed this ancestor index.\n".to_vec();
        let index = root.join("index.md");
        std::fs::write(&index, "# Index\n\nA later writer changed this file.\n").unwrap();

        let ancestors = [WrittenIndex {
            path: index.clone(),
            bytes: written.clone(),
        }];
        let batch = index_files_batched(&store, &registry, &corpus, None, &ancestors)
            .await
            .expect("batched reindex");
        assert!(batch.skipped.is_empty(), "skipped: {:?}", batch.skipped);

        let snapshots = store.list_files(&corpus_key).await.unwrap();
        assert_eq!(snapshots.len(), 1, "one file indexed: {snapshots:?}");
        assert_eq!(snapshots[0].file_ref, index.to_str().unwrap());
        assert_eq!(
            snapshots[0].content_hash,
            blake3_bytes(&written),
            "the reindex must index the bytes the daemon wrote, not a fresh disk read",
        );
    }

    /// A case-only rename on macOS reports both names, and both resolve to the
    /// new one. The store would insert both rows, because neither is stored yet.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_names_of_one_new_file_index_one_row() {
        use hallouminate_domain::indexer::ChunkStore as _;
        use text_splitter::Characters;

        let corpus_dir = tempfile::tempdir().unwrap();
        let root = canonicalize_or_passthrough(corpus_dir.path())
            .as_path()
            .to_path_buf();
        let (_store_dir, store, corpus) = batched_test_store(&root).await;
        let corpus_key = corpus.primary_corpus_key().expect("wiki corpus key");
        let registry = HandlerRegistry::new(Characters, 1500);
        std::fs::create_dir(root.join("sub")).unwrap();
        let bytes = b"# Note\n\nBody.\n".to_vec();
        std::fs::write(root.join("note.md"), &bytes).unwrap();
        let mtime = std::fs::metadata(root.join("note.md"))
            .unwrap()
            .modified()
            .unwrap();

        let mut files = Vec::new();
        for path in [root.join("note.md"), root.join("sub/../note.md")] {
            files.push(ChangedFile {
                path,
                bytes: bytes.clone(),
                mtime,
            });
        }
        let stats = index_changed_files(&store, &registry, &corpus, &files)
            .await
            .expect("group reindex");
        assert_eq!(stats.files_upserted, 1);
        let snapshots = store.list_files(&corpus_key).await.unwrap();
        assert_eq!(snapshots.len(), 1, "one row for one file: {snapshots:?}");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_files_batched_skips_an_index_swapped_for_a_symlink() {
        use hallouminate_domain::indexer::ChunkStore as _;
        use text_splitter::Characters;

        let corpus_dir = tempfile::tempdir().unwrap();
        let root = canonicalize_or_passthrough(corpus_dir.path())
            .as_path()
            .to_path_buf();
        let (_store_dir, store, corpus) = batched_test_store(&root).await;
        let corpus_key = corpus.primary_corpus_key().expect("wiki corpus key");
        let registry = HandlerRegistry::new(Characters, 1500);

        // The daemon wrote index.md, then a local writer swapped it for a
        // symlink to another corpus file before the reindex ran.
        let target = root.join("target.md");
        std::fs::write(&target, "# Target\n\nSymlink target content.\n").unwrap();
        let index = root.join("index.md");
        std::os::unix::fs::symlink(&target, &index).unwrap();

        let ancestors = [WrittenIndex {
            path: index,
            bytes: b"# Index\n\nThe daemon composed this ancestor index.\n".to_vec(),
        }];
        let batch = index_files_batched(&store, &registry, &corpus, None, &ancestors)
            .await
            .expect("batched reindex");
        assert_eq!(batch.skipped.len(), 1, "skipped: {:?}", batch.skipped);
        assert!(
            batch.skipped[0].contains("became a symlink"),
            "skipped: {:?}",
            batch.skipped
        );

        let snapshots = store.list_files(&corpus_key).await.unwrap();
        assert!(
            snapshots.is_empty(),
            "no row may be written under the symlink target: {snapshots:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_single_file_retains_last_good_rows_when_reindex_is_unreadable() {
        use text_splitter::Characters;

        let store_dir = tempfile::tempdir().unwrap();
        let corpus_dir = tempfile::tempdir().unwrap();
        let file = corpus_dir.path().join("data.csv");
        let corpus = spreadsheet_corpus_at(corpus_dir.path());
        let corpus_key = corpus.primary_corpus_key().expect("docs corpus key");
        let store = open_off_store(store_dir.path()).await;
        let registry = HandlerRegistry::new(Characters, 1500);

        // 1. Index a valid CSV: rows land in the index. Compute `file_ref`
        //    after the write so it canonicalizes the same way `index_single_file`
        //    does (on macOS, tempdirs symlink /var → /private/var, so a
        //    canonicalize of a not-yet-existing path would passthrough uncanonicalized
        //    and mismatch the stored row).
        std::fs::write(&file, "name,note\nbolt,sturdy fastener\n").unwrap();
        let file_ref = canonicalize_or_passthrough(&file)
            .as_path()
            .to_str()
            .unwrap()
            .to_string();
        let s1 = index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("first index of a valid file must succeed");
        assert_eq!(s1.files_upserted, 1, "valid CSV indexes");
        let after_good = store.corpus_chunk_stats(&corpus_key).await.unwrap();
        assert!(
            after_good.total_chunks > 0,
            "the valid CSV must produce indexed rows"
        );

        // 2. Corrupt the file in place, then re-index. The extraction fails →
        //    counted as unreadable, NOT empty; the last-good rows must survive.
        std::fs::write(&file, b"\xff\xfe\x00 not,a valid\x00 spreadsheet").unwrap();
        let s2 = index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("a corrupt re-extraction must not hard-error");
        assert_eq!(
            s2.files_skipped_unreadable, 1,
            "a corrupt re-extraction is an unreadable skip"
        );
        assert_eq!(
            s2.files_skipped_empty, 0,
            "an extraction failure must NOT be counted as truncate-to-empty"
        );
        assert_eq!(
            s2.files_deleted, 0,
            "a present-but-unreadable file must NOT be evicted from the index"
        );
        let after_corrupt = store.corpus_chunk_stats(&corpus_key).await.unwrap();
        assert_eq!(
            after_corrupt.total_chunks, after_good.total_chunks,
            "last-good rows must survive a transient parse failure"
        );
        assert!(
            store
                .get_file_snapshot(&corpus_key, &file_ref)
                .await
                .unwrap()
                .is_some(),
            "the file's snapshot row must still be present after an unreadable re-index"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_single_file_evicts_when_reindex_truncates_to_empty() {
        use text_splitter::Characters;

        let store_dir = tempfile::tempdir().unwrap();
        let corpus_dir = tempfile::tempdir().unwrap();
        // A markdown corpus so a truncate-to-empty re-index produces zero
        // chunks (the genuine empty case the eviction branch was written for).
        let file = corpus_dir.path().join("note.md");
        let corpus = CorpusConfig {
            name: "docs".into(),
            paths: vec![corpus_dir.path().to_string_lossy().into_owned()],
            globs: vec!["**/*.md".into()],
            exclude: vec![],
            global: false,
        };
        let corpus_key = corpus.primary_corpus_key().expect("docs corpus key");
        let store = open_off_store(store_dir.path()).await;
        let registry = HandlerRegistry::new(Characters, 1500);
        let file_ref = canonicalize_or_passthrough(&file)
            .as_path()
            .to_str()
            .unwrap()
            .to_string();

        std::fs::write(&file, "# Note\n\nspice melange harvested on Arrakis\n").unwrap();
        index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("first index must succeed");
        assert!(
            store
                .corpus_chunk_stats(&corpus_key)
                .await
                .unwrap()
                .total_chunks
                > 0,
            "the valid markdown must index rows"
        );

        // Truncate to empty: zero chunks → genuine empty → eviction fires.
        std::fs::write(&file, "").unwrap();
        let s = index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("re-index of a now-empty file must not hard-error");
        assert_eq!(
            s.files_skipped_empty, 1,
            "a truncate-to-empty re-index is the genuine empty case"
        );
        assert_eq!(
            s.files_deleted, 1,
            "the genuine empty case must still evict the prior rows"
        );
        assert_eq!(
            store
                .corpus_chunk_stats(&corpus_key)
                .await
                .unwrap()
                .total_chunks,
            0,
            "the truncated file's rows must be removed from the index"
        );
        assert!(
            store
                .get_file_snapshot(&corpus_key, &file_ref)
                .await
                .unwrap()
                .is_none(),
            "the truncated file's snapshot row must be gone after eviction"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_single_file_evicts_when_reindex_truncates_to_empty_with_unchanged_mtime() {
        use text_splitter::Characters;

        let store_dir = tempfile::tempdir().unwrap();
        let corpus_dir = tempfile::tempdir().unwrap();
        let file = corpus_dir.path().join("note.md");
        let corpus = CorpusConfig {
            name: "docs".into(),
            paths: vec![corpus_dir.path().to_string_lossy().into_owned()],
            globs: vec!["**/*.md".into()],
            exclude: vec![],
            global: false,
        };
        let corpus_key = corpus.primary_corpus_key().expect("docs corpus key");
        let store = open_off_store(store_dir.path()).await;
        let registry = HandlerRegistry::new(Characters, 1500);
        let file_ref = canonicalize_or_passthrough(&file)
            .as_path()
            .to_str()
            .unwrap()
            .to_string();

        std::fs::write(&file, "# Note\n\nspice melange harvested on Arrakis\n").unwrap();
        index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("first index must succeed");
        assert!(
            store
                .corpus_chunk_stats(&corpus_key)
                .await
                .unwrap()
                .total_chunks
                > 0,
            "the valid markdown must index rows"
        );

        // Truncate to empty but pin the mtime back to its pre-truncation value:
        // the regression case is a same-second truncate-to-empty where the
        // filesystem mtime does not advance. It must still be evicted, not
        // silently routed into the upsert path as if it were a brand-new file.
        let indexed_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, "").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(indexed_mtime)
            .unwrap();

        let s = index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("re-index of a now-empty file with unchanged mtime must not hard-error");
        assert_eq!(
            s.files_skipped_empty, 1,
            "a truncate-to-empty re-index is the genuine empty case"
        );
        assert_eq!(
            s.files_deleted, 1,
            "the genuine empty case must still evict prior rows even when mtime did not change"
        );
        assert_eq!(
            store
                .corpus_chunk_stats(&corpus_key)
                .await
                .unwrap()
                .total_chunks,
            0,
            "the truncated file's rows must be removed from the index"
        );
        assert!(
            store
                .get_file_snapshot(&corpus_key, &file_ref)
                .await
                .unwrap()
                .is_none(),
            "the truncated file's snapshot row must be gone after eviction"
        );
    }

    // ADR daemon-rework-003: the single-file reindex gate compares the blake3
    // of the bytes ALREADY READ (the watcher's no-follow read) against the
    // stored snapshot's content_hash. Hash-equal must skip re-chunk/re-embed
    // and report zero upserts; the comparison must never re-read the file
    // from disk, which would reopen the symlink-swap TOCTOU window and judge
    // content the caller never read.

    fn md_corpus_at(root: &Path) -> CorpusConfig {
        CorpusConfig {
            name: "docs".into(),
            paths: vec![root.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".into()],
            exclude: vec![],
            global: false,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_single_file_skips_rechunk_when_content_hash_and_mtime_match_snapshot() {
        use text_splitter::Characters;

        let store_dir = tempfile::tempdir().unwrap();
        let corpus_dir = tempfile::tempdir().unwrap();
        let file = corpus_dir.path().join("note.md");
        let corpus = md_corpus_at(corpus_dir.path());
        let corpus_key = corpus.primary_corpus_key().expect("docs corpus key");
        let store = open_off_store(store_dir.path()).await;
        let registry = HandlerRegistry::new(Characters, 1500);

        let content: &[u8] = b"# Note\n\nthe spice must flow\n";
        std::fs::write(&file, content).unwrap();
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("first index must succeed");
        let baseline = store.corpus_chunk_stats(&corpus_key).await.unwrap();
        assert!(baseline.total_chunks > 0, "first index must produce rows");

        // Swap the DISK content after the (simulated) no-follow read: the
        // gate must judge the bytes in hand, not a second disk read.
        std::fs::write(&file, "# Note\n\nswapped after the read\n").unwrap();

        let stats =
            index_single_file_with_content(&store, &registry, &corpus, &file, content, mtime)
                .await
                .expect("hash-equal reindex must succeed");
        assert_eq!(
            stats.files_upserted, 0,
            "identical content must not be re-chunked or re-embedded"
        );
        assert_eq!(stats.files_touched, 0, "identical mtime needs no touch");
        assert_eq!(
            store
                .corpus_chunk_stats(&corpus_key)
                .await
                .unwrap()
                .total_chunks,
            baseline.total_chunks,
            "chunk rows must be untouched by a noop reindex"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_single_file_touches_mtime_without_rechunk_when_content_hash_matches() {
        use text_splitter::Characters;

        let store_dir = tempfile::tempdir().unwrap();
        let corpus_dir = tempfile::tempdir().unwrap();
        let corpus_dir = corpus_dir.path().canonicalize().unwrap();
        let file = corpus_dir.join("note.md");
        let corpus = md_corpus_at(&corpus_dir);
        let corpus_key = corpus.primary_corpus_key().expect("docs corpus key");
        let store = open_off_store(store_dir.path()).await;
        let registry = HandlerRegistry::new(Characters, 1500);
        let file_ref = canonicalize_or_passthrough(&file)
            .as_path()
            .to_str()
            .unwrap()
            .to_string();

        let content: &[u8] = b"# Note\n\nthe spice must flow\n";
        std::fs::write(&file, content).unwrap();
        // Backdate so the explicit `later` mtime below stays strictly in
        // the past: a mtime at/after indexing time is smudged by the
        // racy-clean guard (`smudge_racy_mtime`), which would fail the
        // exact-mtime assertion here.
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("first index must succeed");
        let baseline = store.corpus_chunk_stats(&corpus_key).await.unwrap();

        // Remove the file from disk entirely: a hash-equal gate that only
        // needs a stored-mtime bump must not read the disk at all.
        std::fs::remove_file(&file).unwrap();

        let later = mtime + Duration::from_secs(2);
        let later_ms = i64::try_from(
            later
                .duration_since(UNIX_EPOCH)
                .expect("post-epoch")
                .as_millis(),
        )
        .expect("mtime fits i64");
        let stats =
            index_single_file_with_content(&store, &registry, &corpus, &file, content, later)
                .await
                .expect("hash-equal reindex with moved mtime must succeed without disk access");
        assert_eq!(
            stats.files_upserted, 0,
            "identical content must not be re-chunked or re-embedded"
        );
        assert_eq!(
            stats.files_touched, 1,
            "moved mtime takes the touch fast path"
        );
        let snap = store
            .get_file_snapshot(&corpus_key, &file_ref)
            .await
            .unwrap()
            .expect("snapshot must survive a touch");
        assert_eq!(
            snap.mtime_ms, later_ms,
            "stored mtime must advance to the new value"
        );
        assert_eq!(
            store
                .corpus_chunk_stats(&corpus_key)
                .await
                .unwrap()
                .total_chunks,
            baseline.total_chunks,
            "chunk rows must be untouched by a mtime-only touch"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_single_file_reindexes_and_stores_fresh_snapshot_when_content_hash_differs() {
        use text_splitter::Characters;

        let store_dir = tempfile::tempdir().unwrap();
        let corpus_dir = tempfile::tempdir().unwrap();
        let corpus_dir = corpus_dir.path().canonicalize().unwrap();
        let file = corpus_dir.join("note.md");
        let corpus = md_corpus_at(&corpus_dir);
        let corpus_key = corpus.primary_corpus_key().expect("docs corpus key");
        let store = open_off_store(store_dir.path()).await;
        let registry = HandlerRegistry::new(Characters, 1500);
        let file_ref = canonicalize_or_passthrough(&file)
            .as_path()
            .to_str()
            .unwrap()
            .to_string();

        std::fs::write(&file, "# Note\n\nthe spice must flow\n").unwrap();
        // Backdate for the same reason as the touch-path test above: keep
        // `later` strictly past so the racy-clean smudge stays out of the
        // exact-mtime assertion.
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("first index must succeed");

        let new_content: &[u8] = b"# Note\n\na completely different harvest\n";
        std::fs::write(&file, new_content).unwrap();
        let later = mtime + Duration::from_secs(2);
        let later_ms = i64::try_from(
            later
                .duration_since(UNIX_EPOCH)
                .expect("post-epoch")
                .as_millis(),
        )
        .expect("mtime fits i64");

        let stats =
            index_single_file_with_content(&store, &registry, &corpus, &file, new_content, later)
                .await
                .expect("hash-unequal reindex must succeed");
        assert_eq!(
            stats.files_upserted, 1,
            "changed content must re-index in full"
        );
        let snap = store
            .get_file_snapshot(&corpus_key, &file_ref)
            .await
            .unwrap()
            .expect("snapshot must exist after re-index");
        assert_eq!(
            snap.content_hash,
            blake3_bytes(new_content),
            "stored snapshot must carry the fresh content hash"
        );
        assert_eq!(
            snap.mtime_ms, later_ms,
            "stored mtime must advance to the new value"
        );
    }

    /// The gate on the ambient-path wrapper (add-markdown / write handlers):
    /// re-running `index_single_file` over an untouched file must be a full
    /// noop — zero upserts (feeding the noop-reindex counter), zero touches,
    /// zero embeddings — not a silent re-chunk/re-embed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_single_file_rerun_on_untouched_file_is_a_full_noop() {
        use text_splitter::Characters;

        let store_dir = tempfile::tempdir().unwrap();
        let corpus_dir = tempfile::tempdir().unwrap();
        let file = corpus_dir.path().join("note.md");
        let corpus = md_corpus_at(corpus_dir.path());
        let corpus_key = corpus.primary_corpus_key().expect("docs corpus key");
        let store = open_off_store(store_dir.path()).await;
        let registry = HandlerRegistry::new(Characters, 1500);

        std::fs::write(&file, "# Note\n\nthe spice must flow\n").unwrap();
        index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("first index must succeed");
        let baseline = store.corpus_chunk_stats(&corpus_key).await.unwrap();

        let stats = index_single_file(&store, &registry, &corpus, &file)
            .await
            .expect("re-index of an untouched file must succeed");
        assert_eq!(
            stats,
            hallouminate_domain::indexer::ApplyStats::default(),
            "an untouched file must produce all-zero stats (noop reindex)"
        );
        assert_eq!(
            store
                .corpus_chunk_stats(&corpus_key)
                .await
                .unwrap()
                .total_chunks,
            baseline.total_chunks,
            "chunk rows must be untouched by a noop reindex"
        );
    }

    /// Ground discovery must schedule one initial catch-up through the live
    /// watcher pump, and a later registry change must schedule another pass.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ground_discovery_runs_initial_and_later_pump_catch_up_passes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir wiki");
        std::fs::write(corpus_dir.join("initial.md"), "# Initial\n\ncontent\n")
            .expect("write initial");
        let repo_config = format!(
            "[[corpus]]\nname = \"docs\"\npaths = [{}]\nglobs = [\"**/*.md\"]\n",
            toml::Value::String(corpus_dir.display().to_string()),
        );
        write_repo_layer(tmp.path(), &repo_config);
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state =
            state_with_ground(&tmp.path().join("ground"), "[embeddings]\nenabled = false").await;
        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");

        let response = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::Ground(
                    serde_json::from_value(serde_json::json!({
                        "query": "content",
                        "corpus": "docs",
                    }))
                    .expect("ground request"),
                ),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = response else {
            panic!("ground must succeed: {response:?}");
        };

        let corpus = CorpusConfig {
            name: "docs".to_string(),
            paths: vec![corpus_dir.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".to_string()],
            exclude: Vec::new(),
            global: false,
        };
        let corpus_key = corpus.corpus_keys().into_iter().next().expect("corpus key");
        crate::test_support::wait_until(
            Duration::from_secs(5),
            "initial runtime catch-up must complete",
            || async {
                !state
                    .store()
                    .list_files(&corpus_key)
                    .await
                    .expect("list initial files")
                    .is_empty()
            },
        )
        .await;
        assert_eq!(
            state
                .store()
                .list_files(&corpus_key)
                .await
                .expect("list initial files")
                .len(),
            1,
            "Ground discovery must index one initial file"
        );

        let (id, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .next()
            .expect("runtime registration root");
        let later = corpus_dir.join("later.md");
        std::fs::write(&later, "# Later\n\ncontent\n").expect("write later");
        state.watch_registry().record_pending(&id, [later]);
        crate::test_support::wait_until(
            Duration::from_secs(5),
            "later registry change must complete a second catch-up",
            || async {
                state
                    .store()
                    .list_files(&corpus_key)
                    .await
                    .expect("list later files")
                    .len()
                    >= 2
            },
        )
        .await;
        assert_eq!(
            state
                .store()
                .list_files(&corpus_key)
                .await
                .expect("list later files")
                .len(),
            2,
            "a later registry change must index the new file"
        );
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    /// Runs `payload` against a fresh daemon state with one unregistered repo
    /// corpus named `docs`, and returns how many watch roots the registry
    /// holds afterwards.
    async fn registered_roots_after(payload: DaemonRequestPayload) -> usize {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus_dir = tmp.path().join("docs");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir docs");
        std::fs::write(corpus_dir.join("a.md"), "# A\n\ncontent\n").expect("write a");
        write_repo_layer(
            tmp.path(),
            &format!(
                "[[corpus]]\nname = \"docs\"\npaths = [{}]\nglobs = [\"**/*.md\"]\n",
                toml::Value::String(corpus_dir.display().to_string())
            ),
        );
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state =
            state_with_ground(&tmp.path().join("ground"), "[embeddings]\nenabled = false").await;
        assert!(
            state.watch_registry().snapshot_roots().is_empty(),
            "no registration exists before the request"
        );

        let started = std::time::Instant::now();
        let response = dispatch(
            &state,
            DaemonRequest::new(tmp.path().to_path_buf(), payload),
        )
        .await;
        let DaemonResponse::Ok { .. } = response else {
            panic!("request must succeed: {response:?}");
        };
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a non-ground request must not run the cold wait (default 10 s, no pump runs here): {:?}",
            started.elapsed()
        );

        let roots = state.watch_registry().snapshot_roots().len();
        state.shutdown_token().cancel();
        roots
    }

    #[tokio::test]
    async fn list_tree_registers_root_for_unregistered_corpus() {
        let roots = registered_roots_after(DaemonRequestPayload::ListTree(
            serde_json::from_value(serde_json::json!({ "corpus": "docs" }))
                .expect("list_tree request"),
        ))
        .await;
        assert_eq!(roots, 1, "list_tree must register the unregistered root");
    }

    #[tokio::test]
    async fn corpus_stats_registers_root_for_unregistered_corpus() {
        let roots = registered_roots_after(DaemonRequestPayload::CorpusStats {
            corpus: Some("docs".to_string()),
        })
        .await;
        assert_eq!(roots, 1, "corpus_stats must register the unregistered root");
    }

    #[tokio::test]
    async fn list_files_does_not_register_a_root() {
        let roots = registered_roots_after(DaemonRequestPayload::ListFiles(ListFilesRequest {
            corpus: Some("docs".to_string()),
        }))
        .await;
        assert_eq!(roots, 0, "list_files must never enqueue catch-up");
    }

    #[tokio::test]
    async fn read_markdown_does_not_register_a_root() {
        let roots =
            registered_roots_after(DaemonRequestPayload::ReadMarkdown(ReadMarkdownRequest {
                corpus: Some("docs".to_string()),
                path: "a.md".to_string(),
            }))
            .await;
        assert_eq!(roots, 0, "read_markdown must never enqueue catch-up");
    }

    /// WHY: `list_tree` is a catch-up trigger, so with a live pump the root's
    /// file ends up indexed without any other request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_tree_enqueues_a_catch_up_that_indexes_the_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus_dir = cold_root(tmp.path());
        std::fs::write(corpus_dir.join("a.md"), "# A\n\nAlpha content.\n").expect("write a");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = state_with_cold_wait(&tmp.path().join("ground"), COLD_BASELINE, 0).await;
        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");

        let response = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::ListTree(
                    serde_json::from_value(serde_json::json!({ "corpus": "test" }))
                        .expect("list_tree request"),
                ),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = response else {
            panic!("list_tree must succeed: {response:?}");
        };

        let key = cold_corpus_key(&corpus_dir);
        let indexed = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if state.store().list_files(&key).await.expect("list").len() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(indexed.is_ok(), "list_tree's catch-up must index the file");
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    const COLD_BASELINE: &str = "[embeddings]\nenabled = false";

    /// Writes a repo-layer corpus named `test` over `tmp/wiki` and returns
    /// the wiki directory.
    fn cold_root(tmp: &Path) -> std::path::PathBuf {
        let corpus_dir = tmp.join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir wiki");
        write_repo_layer(
            tmp,
            &format!(
                "[[corpus]]\nname = \"test\"\npaths = [{}]\nglobs = [\"**/*.md\"]\n",
                toml::Value::String(corpus_dir.display().to_string())
            ),
        );
        corpus_dir
    }

    fn cold_corpus_key(corpus_dir: &Path) -> hallouminate_domain::common::CorpusKey {
        CorpusConfig {
            name: "test".to_string(),
            paths: vec![corpus_dir.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".to_string()],
            exclude: Vec::new(),
            global: false,
        }
        .corpus_keys()
        .into_iter()
        .next()
        .expect("corpus key")
    }

    /// Counts the cold waits that `handle_ground` runs on this thread. Each
    /// wait emits one event, and only that event has a `waited_ms` field.
    #[derive(Clone, Default)]
    struct ColdWaitCapture(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl ColdWaitCapture {
        fn install() -> (Self, tracing::subscriber::DefaultGuard) {
            use tracing_subscriber::layer::SubscriberExt;

            static GLOBAL: std::sync::Once = std::sync::Once::new();
            GLOBAL.call_once(|| {
                let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
            });
            let capture = Self::default();
            let subscriber = tracing_subscriber::Registry::default().with(capture.clone());
            (capture, tracing::subscriber::set_default(subscriber))
        }

        fn waits(&self) -> usize {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ColdWaitCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().fields().field("waited_ms").is_some() {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn logging_ground_failure_response_keeps_private_cause_out_of_log_and_wire() {
        use hallouminate_domain::common::HallouminateError;

        let (capture, _guard) = crate::test_support::EventCapture::install();
        let stale = HallouminateError::StoreSchemaStale {
            found: 1,
            expected: 2,
            ground_dir: std::path::PathBuf::from("/stale/ground"),
        };
        let private_cause = "rg: secret-query-text";
        let redacted = [
            (HallouminateError::Embed(private_cause.to_string()), "embed"),
            (
                HallouminateError::Config(private_cause.to_string()),
                "config",
            ),
            (
                HallouminateError::Indexer(private_cause.to_string()),
                "indexer",
            ),
            (
                HallouminateError::Search(private_cause.to_string()),
                "search",
            ),
        ];

        let stale_message = match ground_failure_response(&stale) {
            DaemonResponse::Err { kind, message } => {
                assert_eq!(kind, ErrorKind::Internal);
                message
            }
            DaemonResponse::Ok { .. } => panic!("ground failure must be an error response"),
        };
        for (error, class) in redacted {
            let message = match ground_failure_response(&error) {
                DaemonResponse::Err { kind, message } => {
                    assert_eq!(kind, ErrorKind::Internal);
                    message
                }
                DaemonResponse::Ok { .. } => panic!("ground failure must be an error response"),
            };
            assert_eq!(message, format!("ground failed ({class} error)"));
            assert!(!message.contains(private_cause), "{message}");
        }

        assert_eq!(
            stale_message,
            format!("ground failed (store schema error): {stale}")
        );
        let events = capture.events_for("hallouminate::daemon");
        for event in &events {
            for value in event.fields.values() {
                assert!(!value.contains(private_cause), "{event:?}");
            }
        }
        assert!(events.is_empty(), "{events:?}");
    }

    #[tokio::test]
    async fn logging_batch_failures_name_each_failing_item_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = state_with_cold_wait(&tmp.path().join("ground"), "", 0).await;
        let cfg = Config::default();
        let mut items = Vec::new();
        for path in ["first.md", "second.md"] {
            items.push(
                serde_json::from_value::<AddMarkdownItem>(serde_json::json!({
                    "path": path,
                    "content": "# Page\n",
                }))
                .expect("item parses"),
            );
        }
        let (capture, _guard) = crate::test_support::EventCapture::install();

        let response =
            handle_add_markdown_batch(&state, &cfg, "missing-corpus".to_string(), items).await;

        let DaemonResponse::Ok { result } = response else {
            panic!("a batch reports item failures inside an ok envelope: {response:?}");
        };
        assert_eq!(
            result["results"].as_array().map(Vec::len),
            Some(2),
            "{result}"
        );
        let events = capture.events_for("hallouminate::daemon");
        let mut logged = Vec::new();
        for event in &events {
            if event.fields.get("op").map(String::as_str) == Some("add_markdown_batch") {
                logged.push((
                    event.fields.get("item_index").cloned(),
                    event.fields.get("item_path").cloned(),
                ));
            }
        }
        assert_eq!(
            logged,
            vec![
                (Some("0".to_string()), Some("first.md".to_string())),
                (Some("1".to_string()), Some("second.md".to_string())),
            ],
            "{events:?}"
        );
    }

    /// WHY (AC-6): a ground call on a never-registered root registers it and
    /// returns only after that root's first reconciliation completes, so the
    /// caller gets indexed hits instead of an empty cold-start answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_wait_returns_after_first_reconciliation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus_dir = cold_root(tmp.path());
        std::fs::write(
            corpus_dir.join("indexed.md"),
            "# Indexed\n\nAlpha content.\n",
        )
        .expect("write indexed");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = state_with_cold_wait(&tmp.path().join("ground"), COLD_BASELINE, 10_000).await;
        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");
        assert!(
            state.watch_registry().snapshot_roots().is_empty(),
            "root is unregistered before the call"
        );

        let started = std::time::Instant::now();
        let result = ground_coverage_corpus(&state, tmp.path()).await;

        assert!(
            started.elapsed() < Duration::from_secs(9),
            "catch-up must finish inside the bound"
        );
        let key = cold_corpus_key(&corpus_dir);
        assert_eq!(
            state.store().list_files(&key).await.expect("list").len(),
            1,
            "the file is indexed by the time ground returns"
        );
        assert_eq!(result.response.docs.len(), 1, "{:?}", result.response.docs);
        assert!(
            !result
                .response
                .warnings
                .iter()
                .any(|w| w.code == "index-coverage"),
            "a reconciled root has full coverage: {:?}",
            result.response.warnings
        );
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    /// WHY (AC-7): when the first reconciliation outlasts `cold_wait_ms`,
    /// ground answers within the bound with the indexed hits plus lexical
    /// hits for unindexed files only, and the coverage warning. No pump runs
    /// here, so the registration stays queued for the whole wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_wait_elapsed_returns_indexed_and_lexical_hits() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus_dir = cold_root(tmp.path());
        std::fs::write(
            corpus_dir.join("indexed.md"),
            "# Indexed\n\nAlpha content.\n",
        )
        .expect("write indexed");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = state_with_cold_wait(&tmp.path().join("ground"), COLD_BASELINE, 300).await;
        index_coverage_corpus(&state, tmp.path()).await;
        std::fs::write(
            corpus_dir.join("unindexed.md"),
            "# Unindexed\n\nBeta content.\n",
        )
        .expect("write unindexed");
        let (capture, _guard) = ColdWaitCapture::install();

        let started = std::time::Instant::now();
        let result = ground_coverage_corpus(&state, tmp.path()).await;
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_millis(250) && elapsed < Duration::from_secs(5),
            "ground waits for the bound, then answers: {elapsed:?}"
        );
        assert_eq!(
            capture.waits(),
            1,
            "a non-zero bound runs one cold wait and reports it"
        );
        let paths: Vec<&String> = result.response.docs.keys().collect();
        let indexed = result
            .response
            .docs
            .iter()
            .find(|(path, _)| path.ends_with("indexed.md") && !path.ends_with("unindexed.md"))
            .map(|(_, doc)| doc)
            .unwrap_or_else(|| panic!("indexed.md missing: {paths:?}"));
        let unindexed = result
            .response
            .docs
            .iter()
            .find(|(path, _)| path.ends_with("unindexed.md"))
            .map(|(_, doc)| doc)
            .unwrap_or_else(|| panic!("lexical fallback must cover unindexed.md: {paths:?}"));
        for chunk in &indexed.chunks {
            assert!(
                !chunk.chunk_id.starts_with("lexical-fallback:"),
                "the indexed file must keep its indexed chunks: {}",
                chunk.chunk_id
            );
        }
        assert!(!unindexed.chunks.is_empty(), "fallback hit has a window");
        for chunk in &unindexed.chunks {
            assert!(
                chunk.chunk_id.starts_with("lexical-fallback:"),
                "the unindexed file is answered by a line window: {}",
                chunk.chunk_id
            );
        }
        assert!(
            result
                .response
                .warnings
                .iter()
                .any(|w| w.code == "index-coverage"),
            "{:?}",
            result.response.warnings
        );
        state.shutdown_token().cancel();
    }

    /// WHY: `cold_wait_ms = 0` means never wait, even with a queued root.
    /// The absent cold-wait event is the proof. Elapsed time of the whole
    /// ground call depends on host load, so it cannot be.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_wait_ms_zero_does_not_wait() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus_dir = cold_root(tmp.path());
        std::fs::write(corpus_dir.join("a.md"), "# A\n\nAlpha content.\n").expect("write a");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = state_with_cold_wait(&tmp.path().join("ground"), COLD_BASELINE, 0).await;
        let (capture, _guard) = ColdWaitCapture::install();

        let result = ground_coverage_corpus(&state, tmp.path()).await;

        assert_eq!(
            capture.waits(),
            0,
            "a zero bound must not enter the cold wait"
        );
        assert_eq!(result.response.docs.len(), 1, "lexical fallback answers");
        assert!(
            result
                .response
                .warnings
                .iter()
                .any(|w| w.code == "lexical-fallback"),
            "the fallback answer carries its warning: {:?}",
            result.response.warnings
        );
        state.shutdown_token().cancel();
    }

    const HARD_BASELINE: &str = "[embeddings]\nenabled = false\n[daemon]\ndebt_cache_ttl_secs = 1";

    /// Writes a repo layer with one corpus per name, each over its own
    /// directory with one file.
    fn hard_debt_corpora(tmp: &Path, names: &[&str]) {
        let mut layer = String::new();
        for name in names {
            let dir = tmp.join(name);
            std::fs::create_dir_all(&dir).expect("mkdir corpus");
            std::fs::write(dir.join("a.md"), "# A\n\nAlpha content.\n").expect("write a");
            layer.push_str(&format!(
                "[[corpus]]\nname = \"{name}\"\npaths = [{}]\nglobs = [\"**/*.md\"]\n",
                toml::Value::String(dir.display().to_string())
            ));
        }
        write_repo_layer(tmp, &layer);
    }

    /// Indexes `corpus` with one daemon state, then returns a fresh state
    /// that reads `Hard` debt and has registered nothing.
    async fn hard_state_with_current_index(tmp: &Path, corpus: &str) -> DaemonState {
        let ground = tmp.join("ground");
        let first = state_with_cold_wait(&ground, HARD_BASELINE, 10_000).await;
        let response = dispatch(
            &first,
            DaemonRequest::new(
                tmp.to_path_buf(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some(corpus.to_string()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = response else {
            panic!("index must succeed: {response:?}");
        };
        first.shutdown_token().cancel();
        drop(first);
        let state = state_with_cold_wait(&ground, HARD_BASELINE, 10_000).await;
        state.force_hard_debt_for_tests();
        state
    }

    fn warning_codes_of(result: &GroundResult) -> Vec<&str> {
        let mut codes = Vec::new();
        for warning in &result.response.warnings {
            codes.push(warning.code.as_str());
        }
        codes
    }

    fn assert_answered_from_index(result: &GroundResult) {
        assert_eq!(result.response.docs.len(), 1, "{:?}", result.response.docs);
        for doc in result.response.docs.values() {
            for chunk in &doc.chunks {
                assert!(
                    !chunk.chunk_id.starts_with("lexical-fallback:"),
                    "the answer must come from the index: {}",
                    chunk.chunk_id
                );
            }
        }
        let codes = warning_codes_of(result);
        assert!(!codes.contains(&"index-coverage"), "{codes:?}");
        assert!(!codes.contains(&"index-reconciliation"), "{codes:?}");
    }

    /// WHY: a first search of a current index needs no write, so `Hard` debt
    /// must not make it wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hard_debt_does_not_delay_first_search_of_current_index() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        hard_debt_corpora(tmp.path(), &["test"]);
        let state = hard_state_with_current_index(tmp.path(), "test").await;
        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");

        let started = std::time::Instant::now();
        let result = ground_coverage_corpus(&state, tmp.path()).await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "ground waited: {elapsed:?}"
        );
        assert_answered_from_index(&result);
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hard_debt_warning_survives_a_retry_during_ground() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        hard_debt_corpora(tmp.path(), &["test"]);
        let state = hard_state_with_current_index(tmp.path(), "test").await;
        std::fs::write(
            tmp.path().join("test/a.md"),
            "# Changed\n\nUpdated content.\n",
        )
        .expect("update");
        let probe = state.coverage_probe();
        probe.block_store();
        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");

        let (result, ()) = tokio::join!(ground_coverage_corpus(&state, tmp.path()), async {
            crate::test_support::wait_until(
                Duration::from_secs(5),
                "inventory after deferral",
                || async { probe.requested_store() > 0 },
            )
            .await;
            let registry = state.watch_registry();
            assert!(registry.has_deferred());
            let (id, _) = registry.snapshot_roots().pop().expect("registered root");
            state.clear_forced_hard_debt();
            crate::test_support::wait_until(
                Duration::from_secs(15),
                "retry before render",
                || async {
                    registry.catch_up_state(&id) == Some(crate::watch::registry::CatchUpState::Done)
                },
            )
            .await;
            probe.release_store();
        });

        assert!(
            result.response.warnings.iter().any(|w| {
                w.code == "index-reconciliation" && w.message.contains("storage maintenance")
            }),
            "{:?}",
            result.response.warnings
        );
        assert_answered_from_index(&ground_coverage_corpus(&state, tmp.path()).await);
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    /// WHY: a pass that cannot write must release the search and the corpus
    /// lock at once, and index by itself when maintenance catches up.
    #[tokio::test]
    async fn hard_debt_releases_first_search_and_indexes_later() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        hard_debt_corpora(tmp.path(), &["test"]);
        let state = state_with_cold_wait(&tmp.path().join("ground"), HARD_BASELINE, 10_000).await;
        state.force_hard_debt_for_tests();
        let (capture, _guard) = crate::test_support::EventCapture::install();
        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");
        let key = cold_corpus_key(&tmp.path().join("test"));

        let started = std::time::Instant::now();
        let result = ground_coverage_corpus(&state, tmp.path()).await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "ground waited: {elapsed:?}"
        );
        assert_eq!(result.response.docs.len(), 1, "lexical fallback answers");
        let codes = warning_codes_of(&result);
        for code in ["lexical-fallback", "index-coverage", "index-reconciliation"] {
            assert!(codes.contains(&code), "{code} missing: {codes:?}");
        }
        assert!(
            result
                .response
                .warnings
                .iter()
                .any(|w| w.message.contains("wait for storage maintenance")),
            "{:?}",
            result.response.warnings
        );
        assert!(
            state
                .store()
                .list_files(&key)
                .await
                .expect("list")
                .is_empty(),
            "no index write while debt is Hard"
        );
        let guard = tokio::time::timeout(
            Duration::from_secs(2),
            state.lock_corpus(std::slice::from_ref(&key)),
        )
        .await
        .expect("a blocked pass must not hold the corpus lock");
        drop(guard);

        state.clear_forced_hard_debt();
        crate::test_support::wait_until(
            Duration::from_secs(15),
            "the file to be indexed before a reconcile tick",
            || async { state.store().list_files(&key).await.expect("list").len() == 1 },
        )
        .await;
        let mut resumed = Vec::new();
        for event in capture.events_for("hallouminate::daemon") {
            if event.fields.contains_key("blocked_ms") {
                resumed.push(event.fields.get("registrations").cloned());
            }
        }
        assert_eq!(resumed, [Some("1".to_string())]);
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    /// WHY: blocked passes must not keep the admission slots, or a current
    /// corpus queued behind them stays queued for the whole `Hard` period.
    #[tokio::test]
    async fn hard_debt_blocked_passes_leave_slots_for_a_current_corpus() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let names = ["b1", "b2", "b3", "b4", "b5", "current"];
        hard_debt_corpora(tmp.path(), &names);
        let state = hard_state_with_current_index(tmp.path(), "current").await;
        assert!(state.baseline().watch.effective_catch_up_concurrency() < names.len() - 1);
        let (capture, _guard) = crate::test_support::EventCapture::install();
        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");

        let started = std::time::Instant::now();
        let result = ground_named_corpus(&state, tmp.path(), "current").await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "ground waited: {elapsed:?}"
        );
        assert_answered_from_index(&result);
        let deferred = || {
            let mut count = 0;
            for event in capture.events_for("hallouminate::daemon") {
                if event.fields.get("outcome").map(String::as_str) == Some("deferred") {
                    count += 1;
                }
            }
            count
        };
        crate::test_support::wait_until(
            Duration::from_secs(5),
            "every other pass to be deferred",
            || async { deferred() == names.len() - 1 },
        )
        .await;
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    /// WHY: a slow first search must be explainable from the daemon log.
    #[tokio::test]
    async fn catch_up_pass_logs_where_its_time_went() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        hard_debt_corpora(tmp.path(), &["test"]);
        let state = state_with_cold_wait(&tmp.path().join("ground"), HARD_BASELINE, 10_000).await;
        let key = cold_corpus_key(&tmp.path().join("test"));
        let held = state.lock_corpus(std::slice::from_ref(&key)).await;
        let (capture, _guard) = crate::test_support::EventCapture::install();
        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");

        tokio::join!(ground_coverage_corpus(&state, tmp.path()), async {
            // The elapsed time is the subject: it puts the pass over 1 s.
            tokio::time::sleep(Duration::from_millis(1100)).await;
            drop(held);
        });

        let mut passes = Vec::new();
        for event in capture.events_for("hallouminate::daemon") {
            if event.fields.contains_key("corpus_lock_ms") {
                passes.push(event);
            }
        }
        assert_eq!(passes.len(), 1, "one line per pass: {passes:?}");
        let pass = &passes[0];
        assert_eq!(pass.level, tracing::Level::INFO, "{pass:?}");
        assert_eq!(pass.fields.get("corpus").map(String::as_str), Some("test"));
        assert_eq!(
            pass.fields.get("outcome").map(String::as_str),
            Some("applied")
        );
        for field in [
            "queued_ms",
            "debt_delay_ms",
            "resources_ms",
            "plan_ms",
            "lane_wait_ms",
            "apply_ms",
        ] {
            assert!(pass.fields.contains_key(field), "{field} missing: {pass:?}");
        }
        let lock_ms: u64 = pass.fields["corpus_lock_ms"].parse().expect("ms");
        assert!(lock_ms >= 900, "{pass:?}");
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    /// WHY: the eligible file sets exist only for the lexical fallback. A
    /// request that skips them still gets the coverage counts from the same walk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corpus_inventory_builds_eligible_sets_only_when_asked() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus_dir = cold_root(tmp.path());
        std::fs::write(corpus_dir.join("a.md"), "# A\n\nAlpha content.\n").expect("write a");
        let state = state_with_cold_wait(&tmp.path().join("ground"), COLD_BASELINE, 0).await;
        let corpus_cfg = CorpusConfig {
            name: "test".to_string(),
            paths: vec![corpus_dir.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".to_string()],
            exclude: Vec::new(),
            global: false,
        };
        let store = state.store();

        let built = corpus_inventory(
            &state,
            &store,
            &corpus_cfg,
            WalkBudget::Unbounded,
            EligibleSets::Build,
        )
        .await;
        let skipped = corpus_inventory(
            &state,
            &store,
            &corpus_cfg,
            WalkBudget::Unbounded,
            EligibleSets::Skip,
        )
        .await;

        let [(_, built_root)] = &built.roots[..] else {
            panic!("one root expected");
        };
        let [(_, skipped_root)] = &skipped.roots[..] else {
            panic!("one root expected");
        };
        assert_eq!(
            built_root.eligible.len(),
            1,
            "the unindexed file is eligible"
        );
        assert!(skipped_root.eligible.is_empty(), "Skip builds no sets");
        let built_coverage = built.coverage.expect("built coverage");
        let skipped_coverage = skipped.coverage.expect("skipped coverage");
        assert_eq!(built_coverage, (0, 1));
        assert_eq!(skipped_coverage, (0, 1));
        state.shutdown_token().cancel();
    }

    /// WHY: a background index replies before the catch-up runs, and `strict`
    /// needs a synchronous run to report a missing root.
    #[tokio::test]
    async fn index_rejects_strict_with_background() {
        let tmp = tempfile::tempdir().expect("tempdir");
        cold_root(tmp.path());
        let state = state_with_cold_wait(&tmp.path().join("ground"), COLD_BASELINE, 0).await;

        let response = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: None,
                    paths_from: None,
                    strict: true,
                    background: true,
                }),
            ),
        )
        .await;

        assert_invalid_params(response, "strict");
        assert!(
            state.watch_registry().snapshot_roots().is_empty(),
            "the rejected request must queue nothing"
        );
        state.shutdown_token().cancel();
    }

    /// WHY: an unknown corpus is a caller error. It must fail before the cold
    /// wait, not after the full bound.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ground_unknown_corpus_fails_without_the_cold_wait() {
        let tmp = tempfile::tempdir().expect("tempdir");
        cold_root(tmp.path());
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = state_with_cold_wait(&tmp.path().join("ground"), COLD_BASELINE, 10_000).await;

        let started = std::time::Instant::now();
        let response = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::Ground(
                    serde_json::from_value(serde_json::json!({
                        "query": "content",
                        "corpus": "no-such-corpus",
                    }))
                    .expect("ground request"),
                ),
            ),
        )
        .await;

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "validation must precede the cold wait: {:?}",
            started.elapsed()
        );
        assert_invalid_params(response, "no-such-corpus");
        state.shutdown_token().cancel();
    }

    /// WHY (AC-8): a background index request registers the cwd's corpora
    /// and replies before the catch-up runs; the pump finishes it later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_background_queues_catch_up_and_returns() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus_dir = cold_root(tmp.path());
        std::fs::write(corpus_dir.join("a.md"), "# A\n\nAlpha content.\n").expect("write a");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = state_with_cold_wait(&tmp.path().join("ground"), COLD_BASELINE, 10_000).await;

        let started = std::time::Instant::now();
        let response = dispatch(
            &state,
            DaemonRequest::new(
                tmp.path().to_path_buf(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: None,
                    paths_from: None,
                    strict: false,
                    background: true,
                }),
            ),
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a background index must not run the cold wait: {:?}",
            started.elapsed()
        );
        let DaemonResponse::Ok { result } = response else {
            panic!("background index must succeed: {response:?}");
        };
        let queued: QueuedIndexReport = serde_json::from_value(result).expect("queued report");
        assert!(queued.acknowledged, "the reply carries the background ack");
        assert_eq!(queued.queued, vec!["test".to_string()]);

        let key = cold_corpus_key(&corpus_dir);
        assert!(
            state
                .store()
                .list_files(&key)
                .await
                .expect("list")
                .is_empty(),
            "the reply precedes the catch-up"
        );
        let (id, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .next()
            .expect("registry holds the registration");
        assert_eq!(
            state.watch_registry().catch_up_state(&id),
            Some(crate::watch::registry::CatchUpState::Queued)
        );

        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");
        crate::test_support::wait_until(
            Duration::from_secs(10),
            "queued catch-up must complete once the pump runs",
            || async {
                !state
                    .store()
                    .list_files(&key)
                    .await
                    .expect("list")
                    .is_empty()
            },
        )
        .await;
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    /// WHY (pinned goal): a fresh worktree whose files match an already
    /// indexed sibling answers its first ground from its own paths, with
    /// indexed chunks and no coverage warning. The daemon test state cannot
    /// inject an embedder, so embedding reuse is pinned by
    /// `fresh_worktree_first_ground_answers_from_own_paths_and_embeds_nothing`
    /// in the `it` suite.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fresh_worktree_first_ground_serves_its_own_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root_a = tmp.path().join("repo-a");
        let root_b = tmp.path().join("repo-b");
        let wiki_a = cold_root(&root_a);
        let wiki_b = cold_root(&root_b);
        for wiki in [&wiki_a, &wiki_b] {
            std::fs::write(wiki.join("alpha.md"), "# Alpha\n\nShared content.\n")
                .expect("write alpha");
        }
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = state_with_cold_wait(&tmp.path().join("ground"), COLD_BASELINE, 10_000).await;
        let watcher = crate::watch::spawn_corpus_watcher(&state).expect("watcher starts");
        index_coverage_corpus(&state, &root_a).await;

        let result = ground_coverage_corpus(&state, &root_b).await;

        let paths: Vec<&String> = result.response.docs.keys().collect();
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert_eq!(
            Path::new(paths[0])
                .canonicalize()
                .expect("canonical hit path"),
            wiki_b
                .join("alpha.md")
                .canonicalize()
                .expect("canonical wiki path"),
            "hits come from the worktree's own paths: {paths:?}"
        );
        for doc in result.response.docs.values() {
            assert!(!doc.chunks.is_empty(), "the hit carries content");
            for chunk in &doc.chunks {
                assert!(
                    !chunk.chunk_id.starts_with("lexical-fallback:"),
                    "the first ground answers from indexed chunks: {}",
                    chunk.chunk_id
                );
            }
        }
        assert!(
            !result
                .response
                .warnings
                .iter()
                .any(|w| w.code == "index-coverage"),
            "{:?}",
            result.response.warnings
        );
        assert_eq!(
            state
                .store()
                .list_files(&cold_corpus_key(&wiki_b))
                .await
                .expect("list")
                .len(),
            1,
            "the worktree's file is indexed under its own key"
        );
        state.shutdown_token().cancel();
        watcher.join().await;
    }
}
