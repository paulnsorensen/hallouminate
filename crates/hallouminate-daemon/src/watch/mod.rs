//! Filesystem watcher that incrementally re-indexes registered corpus roots.
//!
//! Wires the otherwise-dead `[watch] debounce_ms` knob: `notify` +
//! `notify-debouncer-full` watch every root the `WatchRegistry` (`registry`
//! submodule) knows about, and on a debounced change the daemon reindexes
//! just the affected markdown files (one commit for each group of up to
//! `MAX_COMMIT_FILES`) or prunes their rows on delete. The debounce window is
//! `cfg.watch.debounce_ms`.
//!
//! Live registration: `spawn_corpus_watcher` seeds the boot baseline's
//! `[[corpus]]`/`[[repository]]` roots into `state.watch_registry()`, then
//! the pump task reconciles against that registry every loop iteration —
//! new registrations get `debouncer.watch()`'d when available, or are marked
//! degraded, and get catch-up'd without a watcher restart.
//! `register_runtime_corpora` (called from `dispatch::handle_ground`) registers
//! request-resolved repo-layer corpora, and `reload_repo_layer` (driven by the
//! reconcile tick) re-resolves and replaces a repo-layer source's registrations
//! as its config changes.
//!
//! Concurrency (spec Risk): every reindex takes the same per-corpus lock +
//! global write-lane that `handle_index` / `handle_add_markdown` take, so a
//! watch-triggered reindex never races the daemon's own writes. Catch-up scans
//! without a wait and refuses to write while debt is Hard; the pump uses
//! `backpressure::acquire_or_defer`, because its one task must keep
//! reconciling the roots while debt is Hard.

mod native;
pub(crate) mod registry;
mod triage;

pub(crate) use registry::{ConfigSource, WatchRegistry};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

#[cfg(test)]
use notify::UpdatePathsError;
use notify::{PathOp, RecursiveMode};
use notify_debouncer_full::{
    Config as DebouncerConfig, DebounceEventResult, NoCache, new_debouncer_opt,
};

use hallouminate_adapters::LanceStore;
use hallouminate_domain::common::{
    CorpusConfig, CorpusKey, canonicalize_or_passthrough, expand_tilde,
};
use hallouminate_domain::corpus::ensure_corpus_allows_relative;

use super::directory_identity::{DirectoryIdentity, directory_metadata};
use super::dispatch::{ChangedFile, index_changed_files, index_single_file_with_content};
use super::state::{DaemonState, IdleClock, WorkClass, corpus_lock_keys, path_lock_keys};
use registry::{DetachedRootObservation, RegistrationId};
use tokio_util::task::TaskTracker;

use native::{NativeWatcher, RESCAN_INFO};

type NativeDebouncer = notify_debouncer_full::Debouncer<NativeWatcher, NoCache>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootResolution {
    Resolved,
    Unresolved,
    Missing,
}

/// One watched location: the directory handed to `notify`, the corpus that
/// owns it, and — for a **file-path** corpus root — the exact declared file.
/// A file-path corpus root (e.g. `~/.claude/CLAUDE.md`) is watched at its
/// parent dir, and membership then requires an exact match against the declared
/// file so the watcher never reindexes sibling `.md` the corpus does not own,
/// matching `walker::scan`'s single-file semantics.
///
/// `notify` reports filesystem events with **canonical** paths (symlinked
/// ancestors resolved — e.g. macOS `/var` → `/private/var`), so membership and
/// prune-key construction match against the canonical forms resolved once at
/// setup *while the root exists*:
///
/// - `canonical_watched` — the resolved watched dir; `owning_corpus` prefixes
///   event paths against it, and the delete-prune path rebuilds the absent
///   file's `file_ref` as `canonical_watched.join(rel)`.
/// - `canonical_file_root` — the resolved declared file for a file-path root;
///   the exact-match membership test compares against it (`None` for dir roots).
///
/// `watched` (non-canonical) is retained only to hand to `debouncer.watch()`.
/// Canonicalizing the deleted path directly fails and would diverge from the
/// key the indexer wrote against the resolved ancestor, silently no-op'ing the
/// prune — the divergence the spec flagged as an open question.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WatchRoot {
    watched: PathBuf,
    canonical_watched: PathBuf,
    corpus: CorpusConfig,
    canonical_file_root: Option<PathBuf>,
    configured_file_root: Option<PathBuf>,
    resolution: RootResolution,
    /// Recursion mode handed to `notify`. A directory root watches its whole
    /// subtree (`Recursive`); a file-path root watches only its parent dir's
    /// direct entries (`NonRecursive`) — enough to catch edits and the
    /// write-temp-then-rename atomic-save dance editors do on the file, but
    /// without flooding `owning_corpus` with events for an unrelated subtree
    /// it would only discard.
    mode: RecursiveMode,
}

impl WatchRoot {
    /// Whether the watch reports an edit of each file of this root. The watch
    /// of a file root covers the directory of the declared path, so it misses
    /// the edits of a file that a declared symlink names elsewhere.
    fn watch_covers_files(&self) -> bool {
        match &self.canonical_file_root {
            Some(file) => file.parent() == Some(self.canonical_watched.as_path()),
            None => true,
        }
    }
}

const MAX_FAILURE_SIGNATURES: usize = 256;

// Keys on the full `anyhow::Error` display string (see the `e.to_string()`
// call site in `commit_group`) because `index_single_file_with_content`
// returns an opaque `anyhow::Result` with no stable error variant to key on
// instead. Two known tradeoffs from this: (1) volatile error text (offsets,
// transient ids) yields a distinct signature per occurrence, defeating
// suppression for errors that vary slightly between reindex attempts; (2) the
// last window's suppressed count is never flushed once failures for a
// signature stop, so a trailing `suppressed: N` reminder can be lost.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FailureSignature {
    path: PathBuf,
    error: String,
}

struct FailureState {
    last_reported: Instant,
    last_seen: Instant,
    suppressed: u64,
}

struct FailureCoalescer {
    reminder: Duration,
    max_signatures: usize,
    states: HashMap<FailureSignature, FailureState>,
}

#[derive(Debug, PartialEq, Eq)]
enum FailureDecision {
    First,
    Suppress,
    Reminder { suppressed: u64 },
}

impl FailureCoalescer {
    fn new(reminder: Duration, max_signatures: usize) -> Self {
        Self {
            reminder,
            max_signatures,
            states: HashMap::new(),
        }
    }

    fn record(&mut self, path: &Path, error: &str, now: Instant) -> FailureDecision {
        if self.reminder.is_zero() {
            return FailureDecision::First;
        }

        let signature = FailureSignature {
            path: path.to_path_buf(),
            error: error.to_string(),
        };
        if let Some(state) = self.states.get_mut(&signature) {
            state.last_seen = now;
            if now.saturating_duration_since(state.last_reported) < self.reminder {
                state.suppressed = state.suppressed.saturating_add(1);
                return FailureDecision::Suppress;
            }
            let suppressed = state.suppressed;
            state.last_reported = now;
            state.suppressed = 0;
            return FailureDecision::Reminder { suppressed };
        }

        if self.states.len() >= self.max_signatures {
            self.evict_oldest();
        }
        self.states.insert(
            signature,
            FailureState {
                last_reported: now,
                last_seen: now,
                suppressed: 0,
            },
        );
        FailureDecision::First
    }

    fn evict_oldest(&mut self) {
        let mut oldest = None;
        for (signature, state) in &self.states {
            let replace = match &oldest {
                None => true,
                Some((_signature, last_seen)) => state.last_seen < *last_seen,
            };
            if replace {
                oldest = Some((signature.clone(), state.last_seen));
            }
        }
        if let Some((signature, _last_seen)) = oldest {
            self.states.remove(&signature);
        }
    }
}

/// Coalesces `reload_repo_layer` failures per repo-layer config path: an
/// identical error logs once at `warn` and stays at `debug` on repeat, a
/// changed error logs `warn` again, and a success after a recorded failure
/// clears the entry so the caller can log a recovery transition. Path
/// warnings follow the same rule: an unchanged set stays at `debug`.
struct ReloadFailureMemo {
    failures: HashMap<PathBuf, String>,
    path_warnings: HashMap<PathBuf, Vec<String>>,
}

impl ReloadFailureMemo {
    fn new() -> Self {
        Self {
            failures: HashMap::new(),
            path_warnings: HashMap::new(),
        }
    }

    /// Records the `config-path-outside-repo` warnings last seen for `path`.
    /// Returns `true` when the set differs from the previous reload, meaning
    /// it should log at `warn`.
    fn record_path_warnings(&mut self, path: &Path, warnings: &[String]) -> bool {
        if warnings.is_empty() {
            self.path_warnings.remove(path);
            return false;
        }
        if self.path_warnings.get(path).map(Vec::as_slice) == Some(warnings) {
            return false;
        }
        self.path_warnings
            .insert(path.to_path_buf(), warnings.to_vec());
        true
    }

    /// Records `path` failing with `error`. Returns `true` when this is a
    /// new failure (first occurrence or changed message) that should log at
    /// `warn`, `false` for a repeat that should stay at `debug`.
    fn record_failure(&mut self, path: &Path, error: &str) -> bool {
        if self.failures.get(path).map(String::as_str) == Some(error) {
            return false;
        }
        self.failures.insert(path.to_path_buf(), error.to_string());
        true
    }

    /// Clears `path`'s failure record. Returns `true` when it had one,
    /// meaning this success is a recovery worth logging.
    fn record_success(&mut self, path: &Path) -> bool {
        self.failures.remove(path).is_some()
    }

    /// Drops failure and warning records for paths that are no longer
    /// repo-layer sources, so retired paths neither accumulate nor silence a
    /// re-registered path that fails with the same error.
    fn retain_sources(&mut self, sources: &[PathBuf]) {
        self.failures.retain(|path, _error| sources.contains(path));
        self.path_warnings
            .retain(|path, _warnings| sources.contains(path));
    }
}

/// Owns the background debouncer and event-pump task.
///
/// Call [`WatcherHandle::abort`] or [`WatcherHandle::join`] to stop the watcher
/// and release its physical `notify` watches. Dropping the handle alone detaches
/// the task and does not stop it.
pub(crate) struct WatcherHandle {
    task: tokio::task::JoinHandle<()>,
    tracker: TaskTracker,
}

impl WatcherHandle {
    /// Await the pump task; used by the supervisor factory so a watcher
    /// restart rebuilds the whole debouncer + pump pair.
    pub(crate) async fn join(self) {
        let result = self.task.await;
        self.tracker.close();
        self.tracker.wait().await;
        if let Err(join_err) = result {
            tracing::error!(target: "hallouminate::daemon", error = %join_err, "watcher: pump task ended abnormally");
            if join_err.is_panic() {
                std::panic::resume_unwind(join_err.into_panic());
            }
        }
    }

    /// Abort and await the watcher task so its debouncer releases every watch.
    pub(crate) async fn abort(self) {
        self.task.abort();
        let _ = self.task.await;
        self.tracker.close();
        self.tracker.wait().await;
    }

    /// Whether the pump task has already finished (aborted or panicked).
    #[cfg(test)]
    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

fn reload_repo_layer(
    state: &DaemonState,
    path: &Path,
    tracker: &TaskTracker,
    failures: &mut ReloadFailureMemo,
) {
    macro_rules! report_failure {
        ($error:expr, $message:literal) => {{
            let error = $error.to_string();
            if failures.record_failure(path, &error) {
                tracing::warn!(target: "hallouminate::daemon", path = %path.display(), error = %error, $message);
            } else {
                tracing::debug!(target: "hallouminate::daemon", path = %path.display(), error = %error, $message);
            }
        }};
    }
    let allowed_outside = &state.baseline().security.allow_repo_paths_outside_root;
    let repo = match hallouminate_config::load_repo_layer(path, allowed_outside) {
        Ok((config, path_warnings)) => {
            let changed = failures.record_path_warnings(path, &path_warnings);
            for warning in path_warnings {
                if changed {
                    tracing::warn!(target: "hallouminate::daemon", path = %path.display(), code = "config-path-outside-repo", "{warning}");
                } else {
                    tracing::debug!(target: "hallouminate::daemon", path = %path.display(), code = "config-path-outside-repo", "{warning}");
                }
            }
            config
        }
        Err(error) => {
            report_failure!(
                error,
                "watcher: repo-layer reload failed; retaining registrations for retry"
            );
            if confirmed_absent(path) {
                state.watch_registry().forget_retry_source(path);
            }
            return;
        }
    };
    let effective = match hallouminate_config::merge_layers(state.baseline(), &repo) {
        Ok(config) => config,
        Err(error) => {
            report_failure!(
                error,
                "watcher: repo-layer validation failed; retaining registrations for retry"
            );
            return;
        }
    };
    let corpora = match effective.effective_corpora() {
        Ok(corpora) => corpora,
        Err(error) => {
            report_failure!(
                error,
                "watcher: repo-layer corpus validation failed; retaining registrations for retry"
            );
            return;
        }
    };
    let source = registry::ConfigSource::RepoLayer(path.to_path_buf());
    let result = state.watch_registry().replace_source(
        source,
        corpora,
        std::sync::Arc::new(effective),
        watch_roots_for,
    );
    match result {
        Ok(retired) => {
            if failures.record_success(path) {
                tracing::info!(target: "hallouminate::daemon", path = %path.display(), "watcher: repo-layer reload recovered");
            }
            for registration in retired {
                spawn_retired_cleanup(state, tracker, registration);
            }
        }
        Err(error) => {
            report_failure!(
                error,
                "watcher: repo-layer reload could not replace registrations; retaining registrations for retry"
            );
        }
    }
}

/// Consecutive reconcile ticks that a retirable registration's root must
/// stay absent before `retire_missing_registrations` retires it.
const MISSING_ROOT_RETIRE_TICKS: u32 = 3;

/// Runs the periodic reconcile tick: retires registrations whose root has
/// been absent for `MISSING_ROOT_RETIRE_TICKS`, reloads every repo-layer
/// source, queues each registration that needs a full walk, and reconciles
/// the debouncer.
fn run_reconcile_tick(
    state: &DaemonState,
    pump: &mut PumpState,
    tracker: &TaskTracker,
    reload_failures: &mut ReloadFailureMemo,
) {
    let sources = state.watch_registry().repo_layer_sources();
    reload_failures.retain_sources(&sources);
    for path in sources {
        reload_repo_layer(state, &path, tracker, reload_failures);
    }
    retire_missing_registrations(state, tracker);
    for registration in state.watch_registry().take_pending_cleanups() {
        spawn_retired_cleanup(state, tracker, registration);
    }
    pump.recheck_installed_watches(state.watch_registry());
    let watch = &state.baseline().watch;
    let tick = Duration::from_secs(watch.effective_reconcile_interval_secs());
    let full_scan = Duration::from_secs(watch.effective_full_scan_interval_secs());
    // A walk starts shortly after its tick. Half a tick of slack keeps the
    // next one due at the intended tick instead of the one after.
    state
        .watch_registry()
        .mark_walks_due(full_scan.saturating_sub(tick / 2));
    pump.reconcile(state, tracker, WatchRetry::ReconcileTick);
}

/// Counts one tick of root absence for every retirable registration and
/// retires each one that reached `MISSING_ROOT_RETIRE_TICKS`.
///
/// A registration is retirable only when nothing will declare it again:
/// a repo-layer registration whose config file is gone, or a baseline
/// registration that the baseline config does not declare. A declared
/// baseline root stays registered while absent, so a later directory
/// creation still installs its watch. A root that exists, or whose
/// existence check fails, never counts as absent.
fn collect_root_observations(
    state: &DaemonState,
) -> HashMap<registry::RegistrationId, registry::RootObservation> {
    let registry = state.watch_registry();
    let declared = state.baseline().effective_corpora().ok();
    let mut observations = HashMap::new();
    for probe in registry.root_probes() {
        let retirable = match &probe.id.source {
            ConfigSource::RepoLayer(config_path) => confirmed_absent(config_path),
            ConfigSource::Baseline => match &declared {
                Some(declared) => !declared.iter().any(|corpus| {
                    corpus.name == probe.corpus.name && corpus.paths == probe.corpus.paths
                }),
                None => false,
            },
        };
        let mut roots = Vec::new();
        for raw in &probe.corpus.paths {
            roots.push(expand_tilde(raw));
        }
        if roots.is_empty() {
            roots.push(probe.id.corpus_key.canonical_root.clone());
        }
        let presence = if retirable
            && roots.iter().all(|root| confirmed_absent(root))
            && probe.saved_roots.iter().all(|root| confirmed_absent(root))
        {
            registry::RootPresence::Absent
        } else if retirable
            && checkout_confirmed_absent(&probe.id.source)
            && roots.iter().all(|root| confirmed_absent(root))
        {
            registry::RootPresence::CheckoutAbsent
        } else {
            registry::RootPresence::Present
        };
        observations.insert(
            probe.id.clone(),
            registry::RootObservation { probe, presence },
        );
    }
    observations
}

fn retire_missing_registrations(state: &DaemonState, tracker: &TaskTracker) {
    let registry = state.watch_registry();
    let observations = collect_root_observations(state);
    for registration in registry.record_absent_roots(&observations, MISSING_ROOT_RETIRE_TICKS) {
        spawn_retired_cleanup(state, tracker, registration);
    }
    let detached = registry.detached_probes();
    let mut observations = Vec::new();
    for (binding, roots) in detached {
        let mut absences = Vec::new();
        for root in roots {
            absences.push((root.clone(), confirmed_absent(&root)));
        }
        observations.push(DetachedRootObservation { binding, absences });
    }
    registry.record_detached_absence(&observations, MISSING_ROOT_RETIRE_TICKS);
}

fn checkout_confirmed_absent(source: &ConfigSource) -> bool {
    let ConfigSource::RepoLayer(config_path) = source else {
        return false;
    };
    let Some(repo) = hallouminate_config::repo_root_of_config_path(config_path) else {
        return false;
    };
    confirmed_absent(repo)
}

/// Whether `path` is confirmed absent. A failed existence check is not
/// absence, so a permission error never retires a live root.
fn confirmed_absent(path: &Path) -> bool {
    match path.try_exists() {
        Ok(exists) => !exists,
        Err(_error) => false,
    }
}

fn spawn_retired_cleanup(
    state: &DaemonState,
    tracker: &TaskTracker,
    mut registration: registry::RetiredRegistration,
) {
    if registration.log_missing_root {
        tracing::info!(
            target: "hallouminate::daemon",
            corpus = %registration.corpus,
            root = %registration.root.display(),
            absent_ticks = MISSING_ROOT_RETIRE_TICKS,
            "watcher: retired registration; watch root is missing",
        );
        registration.log_missing_root = false;
    }
    let state = state.clone();
    tracker.spawn(async move {
        let _conn = state.enter_connection(WorkClass::Internal);
        if let Some(failed) = cleanup_retired_registration(&state, registration).await {
            state.watch_registry().park_failed_cleanup(failed);
        }
        state.touch_activity(WorkClass::Internal, IdleClock::Keep);
    });
}

/// Deletes rows for retired roots that remain absent after resource setup.
/// Returns tracked cleanup until all sibling roots settle.
async fn cleanup_retired_registration(
    state: &DaemonState,
    mut registration: registry::RetiredRegistration,
) -> Option<registry::RetiredRegistration> {
    let loud = registration.warns_on_failure();
    if registration
        .ordinary_owner
        .as_ref()
        .is_some_and(|token| !token.load(std::sync::atomic::Ordering::SeqCst))
    {
        return None;
    }
    let resources = match state.resources_for(&registration.cfg).await {
        Ok(resources) => resources,
        Err(error) => {
            if loud {
                tracing::warn!(target: "hallouminate::daemon", corpus = %registration.corpus, error = %error, "watcher: retired-root storage access failed; will retry on next reconcile");
            } else {
                tracing::debug!(target: "hallouminate::daemon", corpus = %registration.corpus, error = %error, "watcher: retired-root storage access failed; will retry on next reconcile");
            }
            return Some(registry::RetiredRegistration {
                failed_attempts: registration.failed_attempts.saturating_add(1),
                ..registration
            });
        }
    };
    let shutdown = state.shutdown_token().clone();
    let _guard = tokio::select! {
        biased;
        () = shutdown.cancelled() => return Some(registration),
        guard = state.acquire_mutation_guard(&registration.lock_keys) => match guard {
            Ok(guard) => guard,
            Err(crate::backpressure::RETRYABLE_HARD_DEBT) => return Some(registration),
            Err(error) => {
                tracing::warn!(target: "hallouminate::daemon", corpus = %registration.corpus, error = %error, "watcher: retired-root cleanup could not take the write lane; will retry on next reconcile");
                return Some(registration);
            }
        },
    };
    let mut failed = Vec::new();
    for retired in &registration.roots {
        let path = retired;
        let probe = path.clone();
        let checked = tokio::task::spawn_blocking(move || {
            hallouminate_domain::common::RetiredRoot::probe(&probe)
        })
        .await;
        let root = match checked {
            Ok(Ok(Some(root))) => root,
            Ok(Ok(None)) => {
                if registration.detached.is_some() || registration.ordinary_owner.is_some() {
                    registration.waiting_roots.push(retired.clone());
                }
                continue;
            }
            Ok(Err(error)) => {
                if loud {
                    tracing::warn!(target: "hallouminate::daemon", root = %path.display(), error = %error, "watcher: retired-root check failed; will retry on next reconcile");
                } else {
                    tracing::debug!(target: "hallouminate::daemon", root = %path.display(), error = %error, "watcher: retired-root check failed; will retry on next reconcile");
                }
                failed.push(retired.clone());
                continue;
            }
            Err(error) => {
                if loud {
                    tracing::warn!(target: "hallouminate::daemon", root = %path.display(), error = %error, "watcher: retired-root check failed; will retry on next reconcile");
                } else {
                    tracing::debug!(target: "hallouminate::daemon", root = %path.display(), error = %error, "watcher: retired-root check failed; will retry on next reconcile");
                }
                failed.push(retired.clone());
                continue;
            }
        };
        if registration
            .detached
            .as_ref()
            .is_some_and(|token| !token.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Some(registration);
        }
        if registration
            .ordinary_owner
            .as_ref()
            .is_some_and(|token| !token.load(std::sync::atomic::Ordering::SeqCst))
        {
            return None;
        }
        if (registration.detached.is_some() || registration.ordinary_owner.is_some())
            && state
                .watch_registry()
                .live_claims_retired_root(&registration.cfg, path)
        {
            registration.waiting_roots.push(retired.clone());
            continue;
        }
        match resources.store.delete_root(&root).await {
            Ok(_) => {
                tracing::info!(target: "hallouminate::daemon", root = %path.display(), ground_dir = %registration.cfg.storage.ground_dir, "watcher: retired root rows deleted");
            }
            Err(error) => {
                if loud {
                    tracing::warn!(target: "hallouminate::daemon", root = %path.display(), error = %error, "watcher: retired-root cleanup failed; will retry on next reconcile");
                } else {
                    tracing::debug!(target: "hallouminate::daemon", root = %path.display(), error = %error, "watcher: retired-root cleanup failed; will retry on next reconcile");
                }
                failed.push(retired.clone());
            }
        }
    }
    if failed.is_empty() && registration.detached.is_none() && registration.ordinary_owner.is_none()
    {
        return None;
    }
    let failed_attempts = if failed.is_empty() {
        registration.failed_attempts
    } else {
        registration.failed_attempts.saturating_add(1)
    };
    Some(registry::RetiredRegistration {
        roots: failed,
        failed_attempts,
        ..registration
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchRetry {
    RegistryChange,
    ReconcileTick,
}

/// One `notify::PathOp` batched into a single `update_paths` call, carrying
/// the registry bookkeeping a `Watch` op needs once its outcome is known.
enum ReconcileOp {
    Watch {
        path: PathBuf,
        mode: RecursiveMode,
        ids: Vec<registry::RegistrationId>,
        was_degraded: bool,
    },
    Unwatch {
        path: PathBuf,
        desired_mode: Option<RecursiveMode>,
    },
}

impl ReconcileOp {
    fn as_path_op(&self) -> PathOp {
        match self {
            ReconcileOp::Watch {
                path,
                mode,
                ids: _,
                was_degraded: _,
            } => match mode {
                RecursiveMode::Recursive => PathOp::watch_recursive(path.clone()),
                RecursiveMode::NonRecursive => PathOp::watch_non_recursive(path.clone()),
            },
            ReconcileOp::Unwatch {
                path,
                desired_mode: _,
            } => PathOp::unwatch(path.clone()),
        }
    }
}

/// Whether one `ReconcileOp` from a batch was applied by `update_paths` or
/// failed: either as the batch's `origin`, or as part of an `origin: None`
/// batch whose paths applied but whose native stream failed to (re)start.
enum OpOutcome<'a> {
    Applied,
    Failed(&'a notify::Error),
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
enum RecordedOp {
    Watch(PathBuf, RecursiveMode),
    Unwatch(PathBuf),
}

#[cfg(test)]
impl RecordedOp {
    fn path(&self) -> &Path {
        match self {
            RecordedOp::Watch(path, _) => path,
            RecordedOp::Unwatch(path) => path,
        }
    }
}

#[cfg(test)]
impl From<&PathOp> for RecordedOp {
    fn from(op: &PathOp) -> Self {
        match op {
            PathOp::Watch(path, config) => RecordedOp::Watch(path.clone(), config.recursive_mode()),
            PathOp::Unwatch(path) => RecordedOp::Unwatch(path.clone()),
            unknown => panic!("unexpected native watch operation: {unknown:?}"),
        }
    }
}

#[cfg(test)]
fn apply_native_effects(registered: &mut HashMap<PathBuf, RecursiveMode>, ops: &[RecordedOp]) {
    for op in ops {
        match op {
            RecordedOp::Watch(path, mode) => {
                registered.insert(path.clone(), *mode);
            }
            RecordedOp::Unwatch(path) => {
                registered.remove(path);
            }
        }
    }
}

#[cfg(test)]
struct NativeWatchHook {
    attempts: HashMap<PathBuf, usize>,
    failures: HashSet<PathBuf>,
    native_restarts: usize,
    batches: Vec<Vec<RecordedOp>>,
    registered: HashMap<PathBuf, RecursiveMode>,
    /// One-shot: the next call applies every path but reports `origin:
    /// None`, simulating a path update that succeeded while the FSEvents
    /// stream itself failed to (re)start.
    restart_failure: bool,
}

/// Test seam for the single `Debouncer::update_paths` call site: counts
/// `native_restarts`, records each batch's `PathOp`s, and injects an
/// `UpdatePathsError` for a configured path or a stream-restart failure.
#[cfg(test)]
fn native_update_paths(
    debouncer: &mut NativeDebouncer,
    ops: Vec<PathOp>,
    hook: &mut Option<std::sync::Arc<std::sync::Mutex<NativeWatchHook>>>,
) -> Result<(), Box<UpdatePathsError>> {
    let Some(hook) = hook else {
        return debouncer.update_paths(ops).map_err(Box::new);
    };
    let mut guard = hook.lock().expect("native watch hook mutex");
    guard.native_restarts += 1;
    let mut recorded = Vec::new();
    for op in &ops {
        recorded.push(RecordedOp::from(op));
        *guard
            .attempts
            .entry(op.as_path().to_path_buf())
            .or_default() += 1;
    }
    guard.batches.push(recorded.clone());
    if guard.restart_failure {
        drop(guard);
        let result = debouncer.update_paths(ops);
        let Err(error) = result else {
            let mut guard = hook.lock().expect("native watch hook mutex");
            guard.restart_failure = false;
            apply_native_effects(&mut guard.registered, &recorded);
            drop(guard);
            return Err(Box::new(UpdatePathsError::new(
                notify::Error::generic("injected native stream restart failure"),
                None,
                Vec::new(),
            )));
        };
        return Err(Box::new(error));
    }
    let failed_index = ops
        .iter()
        .position(|op| guard.failures.contains(op.as_path()));
    let Some(index) = failed_index else {
        drop(guard);
        let result = debouncer.update_paths(ops);
        if result.is_ok() {
            let mut guard = hook.lock().expect("native watch hook mutex");
            apply_native_effects(&mut guard.registered, &recorded);
        }
        return result.map_err(Box::new);
    };
    let failed_path = ops[index].as_path().to_path_buf();
    let keep_failure_for_following_watch = match (&recorded[index], recorded.get(index + 1)) {
        (RecordedOp::Unwatch(path), Some(RecordedOp::Watch(next, _))) => path == next,
        (RecordedOp::Unwatch(_), Some(RecordedOp::Unwatch(_))) => false,
        (RecordedOp::Watch(_, _), _) | (RecordedOp::Unwatch(_), None) => false,
    };
    drop(guard);
    let mut applied = ops;
    let tail = applied.split_off(index);
    if !applied.is_empty() {
        debouncer.update_paths(applied)?;
    }
    let mut guard = hook.lock().expect("native watch hook mutex");
    if !keep_failure_for_following_watch {
        guard.failures.remove(&failed_path);
    }
    apply_native_effects(&mut guard.registered, &recorded[..index]);
    drop(guard);
    let mut tail = tail.into_iter();
    let origin = tail.next();
    let remaining: Vec<_> = tail.collect();
    Err(Box::new(UpdatePathsError::new(
        notify::Error::generic("injected native watch failure"),
        origin,
        remaining,
    )))
}

/// Tells the directory of an installed watch from another one that later takes
/// the same path. Unix can reuse an inode number, and Windows gives a directory
/// that is created again within seconds its old creation time, so neither value
/// is enough alone.
#[derive(Debug, PartialEq, Eq)]
struct WatchedDirectory {
    identity: DirectoryIdentity,
    created: Option<std::time::SystemTime>,
}

impl WatchedDirectory {
    /// Resolves a symlink at `path` first, because the native watch does too.
    fn of(path: &Path) -> Option<Self> {
        let target = path.canonicalize().ok()?;
        let (metadata, identity) = directory_metadata(&target).ok()?;
        Some(Self {
            identity,
            created: metadata.created().ok(),
        })
    }
}
/// Bundles the watcher pump's live-reconcile state: the optional
/// debouncer, the set of paths currently `debouncer.watch()`'d, and the
/// flattened current root list used by `process_change_batch`.
struct PumpState {
    debouncer: Option<NativeDebouncer>,
    installed: HashMap<PathBuf, RecursiveMode>,
    roots: Vec<WatchRoot>,
    /// Registrations already marked `Degraded` because the native backend
    /// is unavailable, so a later reconcile pass can skip the registry
    /// lock for them entirely instead of rewriting an identical
    /// observation every tick. Pruned to the current snapshot each pass.
    degraded_backend: HashSet<registry::RegistrationId>,
    watch_retries: HashMap<PathBuf, RecursiveMode>,
    /// Obsolete native removals that failed, keyed by their desired intent.
    unwatch_retries: HashMap<PathBuf, Option<RecursiveMode>>,
    /// The directory that each installed watch was put on. A watch without an
    /// entry is installed again at the next reconcile tick.
    watched_directories: HashMap<PathBuf, WatchedDirectory>,
    /// Desired watch paths that are confirmed absent. A path enters once,
    /// so its log line and its one walk do not repeat at every tick.
    missing: HashSet<PathBuf>,
    #[cfg(test)]
    native_watch_hook: Option<std::sync::Arc<std::sync::Mutex<NativeWatchHook>>>,
}

impl PumpState {
    /// Reconcile the live debouncer against the registry's current
    /// registrations: the whole delta (installs, removals, and retries)
    /// is built into one `Vec<ReconcileOp>` and applied through at most a
    /// handful of `update_paths` calls, and `self.roots` is refreshed to
    /// the flattened current root list for the caller's subsequent
    /// `process_change_batch` call.
    fn reconcile(&mut self, state: &DaemonState, tracker: &TaskTracker, retry: WatchRetry) {
        let registry = state.watch_registry();
        registry.refresh_roots(watch_roots_for);
        let snapshot = registry.snapshot_roots();
        let desired = Self::desired_watches(&snapshot);
        self.roots.clear();
        for (_, root) in &snapshot {
            if let (Some(configured), Some(canonical)) =
                (&root.configured_file_root, &root.canonical_file_root)
                && confirmed_absent(configured)
                && let Ok(true) = canonical.try_exists()
            {
                continue;
            }
            if root.canonical_file_root.is_some()
                || root.watched == root.canonical_watched
                || !confirmed_absent(&root.watched)
            {
                self.roots.push(root.clone());
            }
        }
        let ops = self.build_reconcile_ops(registry, &snapshot, &desired, retry);
        self.apply_reconcile_ops(registry, &snapshot, ops);
        Self::admit_next_catch_up(registry, state, tracker);
    }

    /// Union of every distinct watched path across `snapshot`, recursive if
    /// any registration sharing that path wants recursion.
    fn desired_watches(
        snapshot: &[(registry::RegistrationId, WatchRoot)],
    ) -> HashMap<PathBuf, RecursiveMode> {
        let mut desired = HashMap::new();
        for (_, root) in snapshot {
            desired
                .entry(root.watched.clone())
                .and_modify(|mode| {
                    if root.mode == RecursiveMode::Recursive {
                        *mode = RecursiveMode::Recursive;
                    }
                })
                .or_insert(root.mode);
        }
        desired
    }

    /// Builds one batch of unwatch-then-watch operations for this reconcile
    /// pass: unwatch ops for installed paths no longer desired, then watch
    /// ops for desired paths not yet installed. Keeps every non-native
    /// filter from before batching: a missing root or an unavailable
    /// backend gets no operation and its registrations are marked
    /// directly, and failed native removals wait for a reconcile tick.
    /// A missing root is optional, so it never degrades a registration.
    fn build_reconcile_ops(
        &mut self,
        registry: &registry::WatchRegistry,
        snapshot: &[(registry::RegistrationId, WatchRoot)],
        desired: &HashMap<PathBuf, RecursiveMode>,
        retry: WatchRetry,
    ) -> Vec<ReconcileOp> {
        let mut ops = Vec::new();
        self.unwatch_retries
            .retain(|path, intent| desired.get(path).copied() == *intent);

        let mut obsolete: Vec<PathBuf> = self
            .installed
            .iter()
            .filter(|(path, mode)| desired.get(*path) != Some(mode))
            .map(|(path, _)| path.clone())
            .collect();
        obsolete.sort();
        for path in obsolete {
            let desired_mode = desired.get(&path).copied();
            let retry_pending = self.unwatch_retries.get(&path) == Some(&desired_mode);
            if self.debouncer.is_some() && (retry == WatchRetry::ReconcileTick || !retry_pending) {
                ops.push(ReconcileOp::Unwatch { path, desired_mode });
            } else if self.debouncer.is_none() {
                self.installed.remove(&path);
                self.unwatch_retries.remove(&path);
            }
        }

        let live: HashSet<&registry::RegistrationId> = snapshot.iter().map(|(id, _)| id).collect();
        self.degraded_backend.retain(|id| live.contains(id));
        self.retain_watch_retries(desired);
        self.missing.retain(|path| desired.contains_key(path));
        let mut wanted: Vec<(&PathBuf, &RecursiveMode)> = desired.iter().collect();
        wanted.sort();
        for (path, mode) in wanted {
            let path = path.clone();
            let mode = *mode;
            let retry_pending = self.watch_retries.get(&path) == Some(&mode);
            if self.installed.get(&path) == Some(&mode) && !retry_pending {
                continue;
            }
            let ids: Vec<registry::RegistrationId> = snapshot
                .iter()
                .filter(|(_, root)| root.watched == path)
                .map(|(id, _)| id.clone())
                .collect();
            if !path.is_dir() {
                self.note_watch_retry(path.clone(), mode);
                for id in &ids {
                    self.degraded_backend.remove(id);
                }
                if confirmed_absent(&path) {
                    self.note_missing(registry, snapshot, path, &ids);
                } else {
                    for id in &ids {
                        registry.mark_degraded(id, "watch root is not a directory".to_owned());
                    }
                }
                continue;
            }
            if self.missing.remove(&path) {
                tracing::info!(
                    target: "hallouminate::daemon",
                    root = %path.display(),
                    "watcher: missing watch root now exists",
                );
                registry.queue_full_walks(ids.iter().cloned());
            }
            if !self.should_attempt_watch(&path, mode, retry) {
                let mut shared_status = None;
                for id in &ids {
                    let Some(registry::Observation::Degraded { error, retrying }) =
                        registry.observation(id)
                    else {
                        continue;
                    };
                    shared_status = Some((error, retrying));
                    break;
                }
                for id in &ids {
                    match registry.observation(id) {
                        Some(registry::Observation::Degraded { .. }) => {}
                        Some(registry::Observation::Watched) | None => {
                            match shared_status.as_ref() {
                                Some((_, false)) => registry.mark_backend_unavailable(id),
                                Some((error, true)) => registry.mark_degraded(id, error.clone()),
                                None => registry
                                    .mark_degraded(id, "watch install retry pending".to_owned()),
                            }
                        }
                    }
                }
                continue;
            }
            if self.debouncer.is_none() {
                for id in &ids {
                    if self.degraded_backend.insert(id.clone()) {
                        registry.mark_backend_unavailable(id);
                        tracing::warn!(
                            target: "hallouminate::daemon",
                            root = %path.display(),
                            "watcher: native backend unavailable; root observed by periodic reconciliation only",
                        );
                    }
                }
                continue;
            }
            let was_degraded = ids.iter().any(|id| match registry.observation(id) {
                Some(registry::Observation::Degraded { .. }) => true,
                Some(registry::Observation::Watched) | None => false,
            });
            ops.push(ReconcileOp::Watch {
                path,
                mode,
                ids,
                was_degraded,
            });
        }

        ops
    }

    /// Applies `ops` through `update_paths`, one native call per attempt.
    /// A failed operation is recorded and its remainder resubmitted in a
    /// following call. An `origin: None` failure means every path update
    /// applied but the native stream failed to (re)start, so no root is
    /// observed: the batch and every installed root are degraded and
    /// re-issued on the next reconcile tick.
    fn apply_reconcile_ops(
        &mut self,
        registry: &registry::WatchRegistry,
        snapshot: &[(registry::RegistrationId, WatchRoot)],
        ops: Vec<ReconcileOp>,
    ) {
        let mut pending = ops;
        while !pending.is_empty() {
            let path_ops: Vec<PathOp> = pending.iter().map(ReconcileOp::as_path_op).collect();
            let Some(debouncer) = self.debouncer.as_mut() else {
                return;
            };
            #[cfg(test)]
            let result = native_update_paths(debouncer, path_ops, &mut self.native_watch_hook)
                .map_err(|error| *error);
            #[cfg(not(test))]
            let result = debouncer.update_paths(path_ops);
            let Err(error) = result else {
                for op in pending {
                    self.apply_op(registry, op, OpOutcome::Applied);
                }
                return;
            };
            let applied_len = match error.origin {
                Some(_) => pending.len().checked_sub(error.remaining.len() + 1),
                None => None,
            };
            let Some(applied_len) = applied_len else {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    error = %error.source,
                    "watcher: native stream restart failed; retrying every root next tick",
                );
                for op in pending {
                    self.apply_op(registry, op, OpOutcome::Applied);
                }
                self.degrade_installed(registry, snapshot, &error.source);
                return;
            };
            let mut rest = pending.split_off(applied_len);
            for op in pending {
                self.apply_op(registry, op, OpOutcome::Applied);
            }
            let failed = rest.remove(0);
            self.apply_op(registry, failed, OpOutcome::Failed(&error.source));
            pending = rest;
        }
    }

    fn apply_op(
        &mut self,
        registry: &registry::WatchRegistry,
        op: ReconcileOp,
        outcome: OpOutcome,
    ) {
        match op {
            ReconcileOp::Watch {
                path,
                mode,
                ids,
                was_degraded,
            } => match outcome {
                OpOutcome::Applied => {
                    self.watch_retries.remove(&path);
                    self.installed.insert(path.clone(), mode);
                    match WatchedDirectory::of(&path) {
                        Some(directory) => {
                            self.watched_directories.insert(path.clone(), directory);
                        }
                        None => {
                            self.watched_directories.remove(&path);
                        }
                    }
                    for id in &ids {
                        registry.mark_watched(id);
                    }
                    if was_degraded {
                        tracing::info!(target: "hallouminate::daemon", root = %path.display(), "watcher: watch install recovered");
                    }
                }
                OpOutcome::Failed(error) => {
                    self.note_watch_retry(path.clone(), mode);
                    if !was_degraded {
                        tracing::warn!(target: "hallouminate::daemon", root = %path.display(), error = %error, "watcher: watch install failed; reconciliation continues");
                    }
                    for id in &ids {
                        registry.mark_degraded(id, error.to_string());
                    }
                }
            },
            ReconcileOp::Unwatch { path, desired_mode } => match outcome {
                OpOutcome::Applied => {
                    self.installed.remove(&path);
                    self.watched_directories.remove(&path);
                    self.unwatch_retries.remove(&path);
                }
                OpOutcome::Failed(error) => {
                    tracing::debug!(target: "hallouminate::daemon", path = %path.display(), error = %error, "watcher: obsolete watch removal failed");
                    self.unwatch_retries.insert(path, desired_mode);
                }
            },
        }
    }

    /// Marks installed watches degraded after the native stream failed to
    /// start, so the next reconcile tick re-issues all surviving roots.
    fn degrade_installed(
        &mut self,
        registry: &registry::WatchRegistry,
        snapshot: &[(registry::RegistrationId, WatchRoot)],
        error: &notify::Error,
    ) {
        let mut installed = Vec::new();
        for (path, mode) in &self.installed {
            installed.push((path.clone(), *mode));
        }
        for (path, mode) in installed {
            for (id, root) in snapshot {
                if root.watched == path {
                    registry.mark_degraded(id, error.to_string());
                }
            }
            self.note_watch_retry(path, mode);
        }
    }

    /// Marks each installed watch that needs a new installation, so the coming
    /// reconcile tick does it: its directory is gone or is now another one, or
    /// the backend reported that the watch lost coverage. A native watch may
    /// still follow the old directory and report nothing.
    fn recheck_installed_watches(&mut self, registry: &registry::WatchRegistry) {
        let snapshot = registry.snapshot_roots();
        let mut degraded = HashSet::new();
        for (id, root) in &snapshot {
            if let Some(registry::Observation::Degraded { .. }) = registry.observation(id) {
                degraded.insert(root.watched.clone());
            }
        }
        let mut retries = Vec::new();
        for (path, mode) in &self.installed {
            let current = WatchedDirectory::of(path);
            if current.is_some() && current.as_ref() == self.watched_directories.get(path) {
                if degraded.contains(path) {
                    retries.push((path.clone(), *mode));
                }
                continue;
            }
            if current.is_none() && confirmed_absent(path) {
                retries.push((path.clone(), *mode));
                continue;
            }
            for (id, root) in &snapshot {
                if root.watched == *path {
                    registry.mark_degraded(id, "watch root was replaced".to_owned());
                }
            }
            retries.push((path.clone(), *mode));
        }
        for (path, mode) in retries {
            self.note_watch_retry(path, mode);
        }
    }

    /// Records an absent watch path. A registration whose roots are all
    /// absent has nothing to watch, so it counts as not degraded. The first
    /// sighting schedules a cleanup walk. Periodic full scans still run.
    fn note_missing(
        &mut self,
        registry: &registry::WatchRegistry,
        snapshot: &[(registry::RegistrationId, WatchRoot)],
        path: PathBuf,
        ids: &[registry::RegistrationId],
    ) {
        for id in ids {
            let mut all_absent = true;
            for (owner, root) in snapshot {
                if owner == id && !confirmed_absent(&root.watched) {
                    all_absent = false;
                    break;
                }
            }
            if all_absent {
                registry.mark_watched(id);
            }
        }
        if self.missing.contains(&path) {
            return;
        }
        tracing::info!(
            target: "hallouminate::daemon",
            root = %path.display(),
            "watcher: watch root does not exist; it is watched once created",
        );
        registry.expire_walks(ids.iter().cloned());
        self.missing.insert(path);
    }

    fn note_watch_retry(&mut self, path: PathBuf, mode: RecursiveMode) {
        self.watch_retries.insert(path, mode);
    }

    fn retain_watch_retries(&mut self, desired: &HashMap<PathBuf, RecursiveMode>) {
        self.watch_retries
            .retain(|path, mode| desired.get(path) == Some(mode));
    }

    fn should_attempt_watch(&self, path: &Path, mode: RecursiveMode, retry: WatchRetry) -> bool {
        match retry {
            WatchRetry::RegistryChange => self.watch_retries.get(path) != Some(&mode),
            WatchRetry::ReconcileTick => true,
        }
    }

    #[cfg(test)]
    fn test_default() -> Self {
        Self {
            debouncer: None,
            installed: HashMap::new(),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            #[cfg(test)]
            native_watch_hook: None,
        }
    }

    /// Admits the next queued catch-up pass, if the registry has one ready.
    fn admit_next_catch_up(
        registry: &registry::WatchRegistry,
        state: &DaemonState,
        tracker: &TaskTracker,
    ) {
        let limit = state.baseline().watch.effective_catch_up_concurrency();
        while let Some(id) = registry.begin_next_catch_up(limit) {
            spawn_registration_catch_up(state.clone(), id, tracker);
        }
    }
}

/// How one catch-up pass ended.
enum PassEnd {
    /// The plan was empty.
    Current,
    Applied(hallouminate_domain::indexer::ApplyStats),
    /// `Hard` debt refused the writes of a non-empty plan.
    Deferred,
}

/// Where the time of one catch-up pass went.
#[derive(Default)]
struct PassTiming {
    queued: Duration,
    debt_delay: Duration,
    corpus_lock: Duration,
    resources: Duration,
    plan: Duration,
    lane_wait: Duration,
    apply: Duration,
}

impl PassTiming {
    /// Logs the pass at `info` when it took at least 1 s, else at `debug`.
    fn log(&self, corpus: &str, outcome: &str, run: Duration) {
        macro_rules! pass_line {
            ($level:ident) => {
                tracing::$level!(
                    target: "hallouminate::daemon",
                    corpus = %corpus,
                    outcome = %outcome,
                    queued_ms = millis(self.queued),
                    debt_delay_ms = millis(self.debt_delay),
                    corpus_lock_ms = millis(self.corpus_lock),
                    resources_ms = millis(self.resources),
                    plan_ms = millis(self.plan),
                    lane_wait_ms = millis(self.lane_wait),
                    apply_ms = millis(self.apply),
                    "watcher: catch-up pass finished",
                )
            };
        }
        if self.queued + run >= Duration::from_secs(1) {
            pass_line!(info);
        } else {
            pass_line!(debug);
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Runs one registration's catch-up pass and records the outcome;
/// `finish_catch_up` re-queues the registration when events arrived
/// mid-flight. A pass that `Hard` debt refused ends in `defer_catch_up`, and
/// the pump makes it due again.
fn spawn_registration_catch_up(state: DaemonState, id: RegistrationId, tracker: &TaskTracker) {
    tracker.spawn(async move {
        let _conn = state.enter_connection(WorkClass::Internal);
        let mut timing = PassTiming {
            queued: state.watch_registry().queued_for(&id),
            ..PassTiming::default()
        };
        let Some((corpus, cfg)) = state.watch_registry().config_for(&id) else {
            state.watch_registry().finish_catch_up(
                &id,
                Err("registration vanished before catch-up could start".into()),
            );
            state.touch_activity(WorkClass::Internal, IdleClock::Keep);
            return;
        };
        let started = Instant::now();
        let pass = run_catch_up_pass(&state, &corpus, &cfg, &mut timing).await;
        let run = started.elapsed();
        let mut idle_clock = IdleClock::Keep;
        let (label, outcome) = match pass {
            Ok(PassEnd::Current) => ("current", Ok(())),
            Ok(PassEnd::Applied(stats)) => {
                if stats.embeddings_inserted > 0 {
                    idle_clock = IdleClock::Restart;
                }
                ("applied", Ok(()))
            }
            Ok(PassEnd::Deferred) => {
                timing.log(&corpus.name, "deferred", run);
                state.watch_registry().defer_catch_up(&id);
                state.touch_activity(WorkClass::Internal, idle_clock);
                return;
            }
            Err(e) => {
                report_reconcile_failure(&state, &id, &corpus.name, &e.to_string());
                ("failed", Err(e.to_string()))
            }
        };
        state.touch_activity(WorkClass::Internal, idle_clock);
        let recovered = outcome.is_ok() && state.watch_registry().has_error(&id);
        timing.log(&corpus.name, label, run);
        state.watch_registry().finish_catch_up(&id, outcome);
        if recovered {
            tracing::info!(
                target: "hallouminate::daemon",
                corpus = %corpus.name,
                source = ?id.source,
                "watcher: reconcile pass recovered",
            );
        }
    });
}

/// Makes the catch-up passes that `Hard` debt refused due again.
fn release_deferred_passes(registry: &registry::WatchRegistry) {
    let blocked = registry.release_deferred();
    let Some(longest) = blocked.iter().max() else {
        return;
    };
    tracing::info!(
        target: "hallouminate::daemon",
        registrations = blocked.len(),
        blocked_ms = millis(*longest),
        "watcher: catch-up passes resume after storage maintenance",
    );
}

/// Scans, plans and applies one corpus. Holds the per-corpus lock for the
/// whole scan-through-apply span so no other writer to this corpus
/// interleaves; the write-lane permit is acquired only for a non-empty plan.
async fn run_catch_up_pass(
    state: &DaemonState,
    corpus: &CorpusConfig,
    cfg: &hallouminate_config::Config,
    timing: &mut PassTiming,
) -> anyhow::Result<PassEnd> {
    let mark = Instant::now();
    super::backpressure::charge_scan(state).await;
    timing.debt_delay = mark.elapsed();
    let keys = blocking_watch_io(|| corpus_lock_keys(corpus));
    let mark = Instant::now();
    let _guard = state.lock_corpus(&keys).await;
    timing.corpus_lock = mark.elapsed();
    let mark = Instant::now();
    let res = state.resources_for(cfg).await;
    timing.resources = mark.elapsed();
    let res = res?;
    let mark = Instant::now();
    let plan = super::dispatch::plan_catch_up(&res, corpus).await;
    timing.plan = mark.elapsed();
    let Some(plan) = plan? else {
        return Ok(PassEnd::Current);
    };
    // Before apply, which can embed before it takes the write lane.
    if super::backpressure::defers_writes(state).await {
        return Ok(PassEnd::Deferred);
    }
    let registry = state.make_registry();
    let lane_wait_micros = std::sync::Arc::new(AtomicU64::new(0));
    let lane_wait_total = lane_wait_micros.clone();
    let lane_state = state.clone();
    let shutdown = state.shutdown_token().clone();
    let mark = Instant::now();
    // Race the lane wait against shutdown so a catch-up parked behind another
    // writer's permit bails out as soon as shutdown is requested, instead of
    // holding the corpus lock (and thus this task) open indefinitely.
    let stats = super::dispatch::apply_catch_up(&res, &registry, corpus, plan, move || {
        let lane_state = lane_state.clone();
        let shutdown = shutdown.clone();
        let lane_wait_total = lane_wait_total.clone();
        async move {
            let mark = Instant::now();
            let permit = tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    Err("daemon shutting down; catch-up cancelled before taking the write lane")
                }
                permit = lane_state.acquire_write_lane() => permit,
            };
            let micros = u64::try_from(mark.elapsed().as_micros()).unwrap_or(u64::MAX);
            lane_wait_total.fetch_add(micros, Ordering::Relaxed);
            permit
        }
    })
    .await;
    timing.lane_wait = Duration::from_micros(lane_wait_micros.load(Ordering::Relaxed));
    timing.apply = mark.elapsed().saturating_sub(timing.lane_wait);
    Ok(PassEnd::Applied(stats?))
}

/// Logs a failed catch-up pass at `warn`, or at `debug` when the pass
/// failed with the same error as the registration's previous pass.
fn report_reconcile_failure(state: &DaemonState, id: &RegistrationId, corpus: &str, error: &str) {
    if state.watch_registry().repeats_last_error(id, error) {
        tracing::debug!(
            target: "hallouminate::daemon",
            corpus = %corpus,
            source = ?id.source,
            error = %error,
            "watcher: reconcile pass failed; will retry on the next reconcile tick",
        );
    } else {
        tracing::warn!(
            target: "hallouminate::daemon",
            corpus = %corpus,
            source = ?id.source,
            error = %error,
            "watcher: reconcile pass failed; will retry on the next reconcile tick",
        );
    }
}

/// What one `register_runtime_corpora` call did.
pub(crate) struct RuntimeRegistration {
    pub(crate) source: registry::ConfigSource,
    /// True when the watcher registration limit left a corpus unwatched.
    pub(crate) limit_reached: bool,
    /// Corpora whose registration this call newly queued for a catch-up.
    /// Corpora that were already registered unchanged are not listed.
    pub(crate) queued: Vec<String>,
    /// Missing paths observed while resolving this request's watch roots.
    pub(crate) missing_by_corpus: HashMap<String, Vec<PathBuf>>,
}

/// Lets Tokio serve IPC during root probes without detaching work from the
/// ordered pump or the request's admission permit. The daemon requires a
/// multithread runtime; paused current-thread tests must run inline.
pub(super) fn blocking_watch_io<T>(work: impl FnOnce() -> T) -> T {
    if let Ok(handle) = tokio::runtime::Handle::try_current()
        && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    {
        return tokio::task::block_in_place(work);
    }
    work()
}

/// Derives this call's `ConfigSource` from `repo_path` (`None` means the
/// boot baseline) and registers request-resolved corpora with the live
/// watcher under that source.
pub(crate) fn register_runtime_corpora(
    state: &DaemonState,
    repo_path: Option<&std::path::Path>,
    corpora: &[CorpusConfig],
    cfg: &hallouminate_config::Config,
) -> Result<RuntimeRegistration, String> {
    let source = repo_path
        .map(|path| registry::ConfigSource::RepoLayer(path.to_path_buf()))
        .unwrap_or(registry::ConfigSource::Baseline);
    let cfg = std::sync::Arc::new(cfg.clone());
    let mut limit_reached = false;
    let mut queued = Vec::new();
    let mut missing_by_corpus = HashMap::new();
    for corpus in corpora {
        let roots = watch_roots_for(corpus);
        let missing = missing_paths(&roots);
        if !missing.is_empty() {
            missing_by_corpus.insert(corpus.name.clone(), missing);
        }
        if state
            .watch_registry()
            .is_registered_unchanged(&source, corpus, &cfg, &roots)
        {
            continue;
        }
        match state
            .watch_registry()
            .register(source.clone(), corpus.clone(), cfg.clone(), roots)
        {
            registry::RegisterOutcome::Conflict(message) => return Err(message),
            registry::RegisterOutcome::LimitReached => limit_reached = true,
            registry::RegisterOutcome::New => queued.push(corpus.name.clone()),
            registry::RegisterOutcome::AlreadyRegistered => {}
        }
    }
    if limit_reached {
        tracing::warn!(
            target: "hallouminate::daemon",
            source = ?source,
            "watcher: registration limit reached; one or more corpora are not watched",
        );
    }
    Ok(RuntimeRegistration {
        source,
        limit_reached,
        queued,
        missing_by_corpus,
    })
}

/// Builds the notify debouncer that reindexes changed markdown files: each
/// debounced batch is folded into `pending` and `wake` is notified so the
/// pump loop picks it up on its next iteration. Returns `None` when the
/// watcher backend fails to initialize; reconciliation continues without it.
fn build_debouncer(
    cfg: &hallouminate_config::Config,
    state: &DaemonState,
    wake: std::sync::Arc<tokio::sync::Notify>,
    pending: std::sync::Arc<std::sync::Mutex<PendingPaths>>,
) -> Option<NativeDebouncer> {
    let debounce = Duration::from_millis(cfg.watch.debounce_ms);
    // unbounded channel: a write burst that outpaces the serial async
    // consumer used to retain every debounced batch in daemon memory
    // indefinitely. `pending` accumulates distinct paths; `wake` only signals
    // "something is pending" and is bounded to capacity 1 — the consumer
    // always drains the *whole* `pending` set on wake, so a second wake
    // queued while one is outstanding would be redundant. `try_send`
    // returning `Full` is that explicit overflow behavior: a no-op, never a
    // block or a panic, because the paths it would have carried are already
    // sitting in `pending`.
    // Disable notify-debouncer-full's recursive file-ID map; large dependency trees can exhaust
    // memory.
    let state_for_debouncer = state.clone();
    let pending_for_debouncer = pending;
    let wake_for_debouncer = wake;
    // Without access events: they start no work, but on Linux enough of them
    // fill the event queue, and an overflow costs a scan of every root.
    let notify_config = notify::Config::default().with_event_kinds(notify::EventKindMask::CORE);
    let config = DebouncerConfig::default()
        .with_timeout(debounce)
        .with_notify_config(notify_config);
    match new_debouncer_opt(
        config,
        move |res: DebounceEventResult| {
            // The debouncer worker thread calls this on each debounced batch.
            match res {
                Ok(events) => {
                    record_pending(&pending_for_debouncer, &events);
                    state_for_debouncer.record_watcher_events(events.len() as u64);
                    // `Notify::notify_one()` carries a wake permit even when
                    // nothing is currently `.await`ing it, so a batch that lands
                    // between pump iterations is never lost the way a
                    // `try_send` on a full bounded channel would be.
                    wake_for_debouncer.notify_one();
                }
                Err(errors) => {
                    report_watch_errors(state_for_debouncer.watch_registry(), &errors);
                }
            }
        },
        NoCache,
    ) {
        Ok(d) => Some(d),
        Err(e) => {
            tracing::warn!(
                target: "hallouminate::daemon",
                error = %e,
                "watcher: failed to create debouncer; reconciliation continues in degraded mode",
            );
            None
        }
    }
}

/// Logs the errors of the native backend and lets the next reconcile tick
/// repair what they cost.
fn report_watch_errors(registry: &registry::WatchRegistry, errors: &[notify::Error]) {
    for error in errors {
        tracing::warn!(
            target: "hallouminate::daemon",
            error = %error,
            "watcher: notify backend error",
        );
        if let notify::ErrorKind::MaxFilesWatch = error.kind {
            registry.mark_watches_lost(&error.paths, &error.to_string());
        }
    }
    // The backend does not say which changes it lost.
    registry.expire_all_walks();
}

/// Timing knobs for `run_pump`.
struct PumpConfig {
    reconcile_interval: Duration,
    failure_reminder: Duration,
}
/// Runs the watcher pump loop: reconciles `pump` against the registry on
/// every registry-changed signal and on each reconcile tick, reloads
/// repo-layer config on tick, and drains `pending` into
/// `process_change_batch` after each iteration. While `Hard` debt blocks
/// writes, changed paths stay in `pending`, refused catch-up passes stay
/// deferred in the registry, and one timer retries them all.
/// Runs until `state`'s shutdown token is cancelled.
async fn run_pump(
    state: DaemonState,
    mut pump: PumpState,
    wake: std::sync::Arc<tokio::sync::Notify>,
    pending: std::sync::Arc<std::sync::Mutex<PendingPaths>>,
    tracker: TaskTracker,
    config: PumpConfig,
    mut last_reconciled: u64,
) {
    let shutdown = state.shutdown_token().clone();

    let mut failures = FailureCoalescer::new(config.failure_reminder, MAX_FAILURE_SIGNATURES);
    let mut reload_failures = ReloadFailureMemo::new();
    let mut reconcile_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + config.reconcile_interval,
        config.reconcile_interval,
    );
    reconcile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let retry_interval = super::backpressure::poll_interval(&state.baseline().daemon);
    let mut retry_at: Option<tokio::time::Instant> = None;
    loop {
        if retry_at.is_none() && state.watch_registry().has_deferred() {
            retry_at = Some(tokio::time::Instant::now() + retry_interval);
        }
        tokio::select! {
            _ = shutdown.cancelled() => break,
            // The registry has exactly one consumer of `changed()`: this
            // select loop. `WatchRegistry::signal_changed` uses
            // `notify_one()`, which carries a permit, so a signal fired
            // while this arm isn't being polled (this task not yet
            // scheduled, or busy in `pump.reconcile` / a batch below) is
            // still observed the next time this `select!` runs it, not
            // lost. The generation-gated reconcile below remains a
            // correctness backstop independent of that delivery, bounding
            // staleness to `watch.reconcile_interval_secs` even if this
            // arm were somehow never polled.
            () = state.watch_registry().changed().notified() => {
                blocking_watch_io(|| pump.reconcile(&state, &tracker, WatchRetry::RegistryChange));
                last_reconciled = state.watch_registry().generation();
                continue;
            }
            _ = reconcile_tick.tick() => {
                // Taken here and not on each wake, so a long event storm costs
                // at most one walk of each root per tick.
                let rescan = std::mem::take(
                    &mut pending.lock().expect("watch pending-paths mutex").rescan,
                );
                queue_rescans(state.watch_registry(), &rescan);
                blocking_watch_io(|| {
                    run_reconcile_tick(&state, &mut pump, &tracker, &mut reload_failures);
                });
                last_reconciled = state.watch_registry().generation();
                continue;
            }
            // `notify_one()` carries a permit, so this is cancel-safe:
            // a wake that lands while this arm isn't being polled is
            // still observed the next time this select! runs it. Disabled
            // while work waits out Hard debt, so an event storm cannot turn
            // into a probe storm.
            () = wake.notified(), if retry_at.is_none() => {}
            () = tokio::time::sleep_until(retry_at.unwrap_or_else(tokio::time::Instant::now)),
                if retry_at.is_some() =>
            {
                retry_at = None;
            }
        }
        // Correctness backstop (see the `Notify` arm above): reconciling
        // here on every `reconcile_tick` bounds how stale a missed
        // registry-changed signal can get to
        // `watch.reconcile_interval_secs`, independent of whether that
        // signal was ever observed. Skipped when the registry's
        // generation hasn't moved since the last pass -- nothing
        // changed, so refresh_roots + snapshot_roots would just repeat
        // prior work.
        let current_generation = state.watch_registry().generation();
        if current_generation != last_reconciled {
            blocking_watch_io(|| pump.reconcile(&state, &tracker, WatchRetry::RegistryChange));
            last_reconciled = state.watch_registry().generation();
        }
        // Probe before the drain: paths left in `pending` keep coalescing with
        // new events.
        let has_pending = !pending
            .lock()
            .expect("watch pending-paths mutex")
            .is_empty();
        let has_deferred = state.watch_registry().has_deferred();
        if !has_pending && !has_deferred {
            continue;
        }
        if super::backpressure::defers_writes(&state).await {
            retry_at = Some(tokio::time::Instant::now() + retry_interval);
            continue;
        }
        release_deferred_passes(state.watch_registry());
        let (paths, moved) = pending
            .lock()
            .expect("watch pending-paths mutex")
            .start_batch();
        if paths.is_empty() {
            continue;
        }
        let paths = triage::paths_to_reindex(&state, &pump.roots, paths, moved).await;
        let deferred = process_change_batch(&state, &pump.roots, paths, &mut failures).await;
        if !deferred.is_empty() {
            retry_at = Some(tokio::time::Instant::now() + retry_interval);
        }
        pending
            .lock()
            .expect("watch pending-paths mutex")
            .finish_batch(deferred);
    }
}

/// Watch every corpus root the `WatchRegistry` knows about and spawn a task
/// that reindexes changed markdown files when a debouncer is available.
/// Reconciliation still catches up newly-registered roots when the watcher
/// backend cannot initialize. Seeds the boot baseline's corpora into
/// `state.watch_registry()`. Returns `None` only when baseline corpus
/// enumeration fails; then no pump exists and no degraded reconciliation
/// runs. A native backend failure still returns a handle, in degraded mode.
pub(crate) fn spawn_corpus_watcher(state: &DaemonState) -> Option<WatcherHandle> {
    blocking_watch_io(|| spawn_corpus_watcher_with(state, build_debouncer))
}

/// Seam for tests: swaps in a `debouncer_factory` other than [`build_debouncer`]
/// (e.g. one that always returns `None`) so a degraded pump can be exercised
/// without depending on the host's real notify backend.
fn spawn_corpus_watcher_with(
    state: &DaemonState,
    debouncer_factory: impl FnOnce(
        &hallouminate_config::Config,
        &DaemonState,
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<std::sync::Mutex<PendingPaths>>,
    ) -> Option<NativeDebouncer>,
) -> Option<WatcherHandle> {
    let cfg = state.baseline();
    let failure_reminder = Duration::from_secs(cfg.watch.failure_reminder_secs);
    let corpora = match cfg.effective_corpora() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                target: "hallouminate::daemon",
                error = %e,
                "watcher: could not enumerate baseline corpora; auto-reindex disabled",
            );
            return None;
        }
    };

    // Seed every existing baseline corpus root into the registry; one
    // shared Arc<Config> across all baseline corpora (clone the Arc, not
    // the Config, per corpus).
    let baseline_cfg = std::sync::Arc::new(cfg.clone());
    for corpus in &corpora {
        let corpus_roots = watch_roots_for(corpus);
        state
            .watch_registry()
            .seed_baseline(corpus.clone(), baseline_cfg.clone(), corpus_roots);
    }

    // A restarted pump takes over the paths that the old one left.
    let pending = std::sync::Arc::clone(state.watch_queue());
    let wake = std::sync::Arc::new(tokio::sync::Notify::new());
    wake.notify_one();
    let debouncer = debouncer_factory(cfg, state, wake.clone(), pending.clone());
    let tracker = TaskTracker::new();

    // Reconciled once here (installing the baseline watches just seeded
    // above) before the pump task takes ownership of `pump`.
    let mut pump = PumpState {
        debouncer,
        installed: HashMap::new(),
        roots: Vec::new(),
        degraded_backend: HashSet::new(),
        watch_retries: HashMap::new(),
        unwatch_retries: HashMap::new(),
        watched_directories: HashMap::new(),
        missing: HashSet::new(),
        #[cfg(test)]
        native_watch_hook: None,
    };
    // Changes from before the watches exist have no event, so a walk that
    // already ran does not count.
    state.watch_registry().expire_all_walks();
    pump.reconcile(state, &tracker, WatchRetry::ReconcileTick);
    let last_reconciled = state.watch_registry().generation();
    let pump_config = PumpConfig {
        reconcile_interval: Duration::from_secs(cfg.watch.effective_reconcile_interval_secs()),
        failure_reminder,
    };
    let state = state.clone();
    let tracker_for_task = tracker.clone();
    let task = tokio::spawn(run_pump(
        state,
        pump,
        wake,
        pending,
        tracker_for_task,
        pump_config,
        last_reconciled,
    ));

    Some(WatcherHandle { task, tracker })
}

/// Upper bound on distinct pending paths tracked between catch-up drains,
/// before `record_pending` asks for a rescan of the changed directory instead.
const MAX_PENDING_PATHS: usize = 4096;

/// Changed paths that wait for the pump. Each path is in it once: a newer
/// change of a file replaces the older one, because the pump reads the file
/// only when it indexes it.
#[derive(Default)]
pub(crate) struct PendingPaths {
    paths: std::collections::HashSet<PathBuf>,
    /// The members of `paths` whose event can move a whole directory.
    moved: std::collections::HashSet<PathBuf>,
    rescan: RescanRequest,
    /// Paths that the pump took and has not finished.
    in_batch: std::collections::HashSet<PathBuf>,
    /// When the first waiting path came in. `None` while no path waits.
    since: Option<Instant>,
}

impl PendingPaths {
    /// Adds `path`, or asks for a rescan of its directory when the set is full.
    /// For a watched directory itself that also covers the roots next to it,
    /// at the cost of one extra walk each.
    fn insert_bounded(&mut self, path: PathBuf) {
        if self.paths.len() < MAX_PENDING_PATHS || self.paths.contains(&path) {
            self.since.get_or_insert_with(Instant::now);
            self.paths.insert(path);
        } else {
            self.rescan
                .add(path.parent().unwrap_or(&path).to_path_buf());
        }
    }

    /// Takes every path, and the ones that can be moved directories. `rescan`
    /// stays: only the reconcile tick takes it.
    fn start_batch(&mut self) -> (Vec<PathBuf>, HashSet<PathBuf>) {
        self.in_batch = std::mem::take(&mut self.paths);
        if self.in_batch.is_empty() {
            self.since = None;
        }
        let paths = self.in_batch.iter().cloned().collect();
        (paths, std::mem::take(&mut self.moved))
    }

    /// Ends the batch and takes back the paths that it could not commit.
    fn finish_batch(&mut self, deferred: Vec<PathBuf>) {
        self.in_batch.clear();
        for path in deferred {
            self.insert_bounded(path);
        }
        if self.paths.is_empty() {
            self.since = None;
        }
    }

    /// Number of unfinished paths, and the time since there was none.
    pub(crate) fn waiting(&self) -> (usize, Option<Duration>) {
        (
            self.paths.union(&self.in_batch).count(),
            self.since.map(|since| since.elapsed()),
        )
    }
}

/// The places where changes were lost, so only a directory walk finds them.
#[derive(Debug, Default, PartialEq, Eq)]
enum RescanRequest {
    #[default]
    Nothing,
    Below(HashSet<PathBuf>),
    Everything,
}

impl RescanRequest {
    /// Adds one directory, or widens to `Everything` when the set is full.
    fn add(&mut self, directory: PathBuf) {
        match self {
            RescanRequest::Everything => {}
            RescanRequest::Nothing => *self = RescanRequest::Below(HashSet::from([directory])),
            RescanRequest::Below(directories) => {
                directories.insert(directory);
                if directories.len() > MAX_PENDING_PATHS {
                    *self = RescanRequest::Everything;
                }
            }
        }
    }
}

/// Queues one walk for each registration that `rescan` affects, and returns
/// whether there was any.
fn queue_rescans(registry: &registry::WatchRegistry, rescan: &RescanRequest) -> bool {
    let mut affected = HashSet::new();
    for (id, root) in registry.snapshot_roots() {
        let is_affected = match rescan {
            RescanRequest::Nothing => false,
            RescanRequest::Everything => true,
            RescanRequest::Below(directories) => directories
                .iter()
                .any(|directory| rescan_affects(&root, directory)),
        };
        if is_affected {
            affected.insert(id);
        }
    }
    if affected.is_empty() {
        return false;
    }
    tracing::info!(
        target: "hallouminate::daemon",
        roots = affected.len(),
        "watcher: change events were lost; scanning the affected roots",
    );
    registry.queue_full_walks(affected);
    true
}

/// Whether files of `root` can be below `directory`, or the other way round.
/// The operating system reports the watched form of a path, and an ancestor of
/// the watched directory when it lost events there.
fn rescan_affects(root: &WatchRoot, directory: &Path) -> bool {
    let (watched, canonical) = match (&root.configured_file_root, &root.canonical_file_root) {
        (Some(configured), Some(canonical)) => (configured, canonical),
        (Some(_) | None, None) | (None, Some(_)) => (&root.watched, &root.canonical_watched),
    };
    for form in [watched, canonical] {
        if form.starts_with(directory) || directory.starts_with(form) {
            return true;
        }
    }
    false
}

impl std::ops::Deref for PendingPaths {
    type Target = std::collections::HashSet<PathBuf>;

    fn deref(&self) -> &Self::Target {
        &self.paths
    }
}

impl std::ops::DerefMut for PendingPaths {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.paths
    }
}

/// Insert every changed path from one debounced batch into the shared
/// pending set, coalescing duplicates within *and across* batches — a burst
/// that touches one file many times (or arrives in several batches before the
/// consumer next drains) still reindexes it once per drain. A path whose event
/// can move a whole directory also goes into `moved`.
///
/// Filters by event *kind* first, as the watcher's own mask does: a read of
/// a corpus file can surface as `EventKind::Access(_)`, and the reads that
/// reindexing itself performs would then make the watcher feed itself — boot
/// catch-up reads every corpus file, each read emits an Access event, each
/// Access event schedules a reindex, forever.
/// Only actual mutations schedule reindexing: `Create`, `Modify` (data,
/// metadata, or a rename's `Name(RenameMode::_)`), and `Remove`. The
/// catch-all `EventKind::Any` (used in tests and by backends that can't
/// distinguish, e.g. `PollWatcher`) is admitted too — dropping it risks
/// discarding a real mutation the backend just couldn't classify, and a
/// spurious reindex is cheap.
///
/// A rescan request means that the operating system dropped events. It
/// becomes a [`RescanRequest`]: for the directories that it names, or for
/// every root when it names none.
fn record_pending(
    pending: &std::sync::Mutex<PendingPaths>,
    events: &[notify_debouncer_full::DebouncedEvent],
) {
    let mut pending = pending.lock().expect("watch pending-paths mutex");
    for event in events {
        if event.need_rescan() {
            pending.rescan = RescanRequest::Everything;
            continue;
        }
        if event.info() == Some(RESCAN_INFO) {
            for path in event.paths.iter().skip(1) {
                pending.rescan.add(path.clone());
            }
            continue;
        }
        if matches!(event.kind, notify::EventKind::Access(_)) {
            continue;
        }
        let moves_directories = can_move_directories(event.kind);
        for path in &event.paths {
            pending.insert_bounded(path.clone());
            if moves_directories && pending.paths.contains(path) {
                pending.moved.insert(path.clone());
            }
        }
    }
}

/// Whether an event of this kind can bring, take away, or rename a whole
/// directory without an event for each file in it. A new directory counts:
/// Linux reports no file that was written into it before its watch existed.
fn can_move_directories(kind: notify::EventKind) -> bool {
    use notify::EventKind;
    use notify::event::{CreateKind, ModifyKind, RemoveKind};
    match kind {
        EventKind::Any
        | EventKind::Other
        | EventKind::Create(CreateKind::Any | CreateKind::Folder | CreateKind::Other)
        | EventKind::Modify(ModifyKind::Name(_))
        | EventKind::Remove(RemoveKind::Any | RemoveKind::Folder | RemoveKind::Other) => true,
        EventKind::Access(_)
        | EventKind::Create(CreateKind::File)
        | EventKind::Modify(
            ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Other,
        )
        | EventKind::Remove(RemoveKind::File) => false,
    }
}

/// Build a `WatchRoot` for one declared corpus path, probing the filesystem to
/// decide what `notify` watches and how deeply:
///
/// - **Directory root** (exists, is a dir): watched at itself, `Recursive` —
///   any descendant the corpus globs accept is a member.
/// - **File-path root** (exists, is a file, e.g. `~/.claude/CLAUDE.md`): watched
///   at its parent dir, `NonRecursive` — only the parent's direct entries fire
///   events, which still catches edits and the editor write-temp-then-rename
///   atomic save on the file, without flooding `owning_corpus` with events for
///   an unrelated subtree it would discard.
///
/// Retains a not-yet-created root so recovery can install it when it appears.
fn build_watch_root(corpus: &CorpusConfig, raw: &str) -> Option<WatchRoot> {
    let root = expand_tilde(raw);
    #[cfg(test)]
    tests::pause_root_probe(&root);
    let (canonical_root, resolution) = match root.canonicalize() {
        Ok(canonical) => (canonical, RootResolution::Resolved),
        Err(_) => (root.clone(), RootResolution::Unresolved),
    };
    let metadata = root.metadata();
    if metadata.as_ref().is_ok_and(|meta| meta.is_file()) {
        let parent = root.parent()?.to_path_buf();
        let canonical_watched = canonicalize_or_passthrough(&parent).into_path_buf();
        Some(WatchRoot {
            watched: parent,
            canonical_watched,
            corpus: corpus.clone(),
            canonical_file_root: Some(canonical_root),
            configured_file_root: Some(root),
            resolution,
            mode: RecursiveMode::NonRecursive,
        })
    } else {
        let resolution = match metadata {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => RootResolution::Missing,
            Err(_error) => RootResolution::Unresolved,
            Ok(_metadata) => resolution,
        };
        Some(WatchRoot {
            canonical_watched: canonical_root,
            watched: root,
            corpus: corpus.clone(),
            canonical_file_root: None,
            configured_file_root: None,
            resolution,
            mode: RecursiveMode::Recursive,
        })
    }
}

fn watch_roots_for(corpus: &CorpusConfig) -> Vec<WatchRoot> {
    corpus
        .paths
        .iter()
        .filter_map(|raw| build_watch_root(corpus, raw))
        .collect()
}

fn missing_paths(roots: &[WatchRoot]) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    for root in roots {
        if root.resolution == RootResolution::Missing {
            missing.push(root.watched.clone());
        }
    }
    missing
}

/// Resolve the configuration a changed path is indexed under: the retained
/// configuration of the first of `ids`, the registrations that share the
/// owner's `WatchRoot`. An unregistered owner, or a registration removed
/// between the snapshot and this lookup, falls back to the boot baseline.
fn resolve_registration_config(
    state: &DaemonState,
    owner: &WatchRoot,
    ids: &[RegistrationId],
) -> (CorpusConfig, std::sync::Arc<hallouminate_config::Config>) {
    let first = ids.iter().min_by(|a, b| {
        a.source.cmp(&b.source).then_with(|| {
            a.corpus_key
                .canonical_root
                .cmp(&b.corpus_key.canonical_root)
        })
    });
    first
        .and_then(|id| state.watch_registry().config_for(id))
        .unwrap_or_else(|| (owner.corpus.clone(), state.baseline_arc()))
}

/// Most files that one watcher commit holds. Matches the batch size of
/// `apply`, so a larger group would split into several commits anyway.
const MAX_COMMIT_FILES: usize = hallouminate_domain::indexer::DEFAULT_BATCH_SIZE;

/// Most file bytes that one watcher commit holds, unless a single file is
/// larger. A group holds the write lane while it embeds, so this bounds how
/// long other writes wait.
const MAX_COMMIT_BYTES: u64 = 512 * 1024;

/// What one group of changed paths needs from the pump afterwards.
enum GroupOutcome {
    /// The attempt ended; a walk retries any failed work.
    Handled(IdleClock),
    /// Maintenance blocks writes. Nothing was written, so retry the paths.
    Deferred,
}

/// A changed path that passed the mtime gate and waits for a commit.
struct PendingChange<'r> {
    /// The path as the event reported it, so a deferral returns it unchanged.
    event: PathBuf,
    path: PathBuf,
    owner: &'r WatchRoot,
    ids: Vec<RegistrationId>,
    corpus: CorpusConfig,
    store: std::sync::Arc<LanceStore>,
    lock_keys: Vec<CorpusKey>,
    bytes: u64,
}

impl PendingChange<'_> {
    /// Whether both changes can share one lock and one commit.
    fn commits_with(&self, other: &PendingChange<'_>) -> bool {
        std::sync::Arc::ptr_eq(&self.store, &other.store)
            && self.lock_keys == other.lock_keys
            && self.corpus == other.corpus
    }
}

/// Reindex/prune every distinct path in one debounced batch. Holds a
/// connection guard for the whole batch and stamps the activity clock
/// afterward, mirroring `catch_up_index` (dispatch.rs) and
/// `handle_connection` (server.rs): without it, a watcher-triggered write
/// (in particular the delete/prune branch of `commit_group`, which
/// touches neither an embedder nor the clock) can run while idle-exit tears
/// the process down mid-write, releasing the single-instance flock under a
/// live LanceDB writer (ADR-003).
///
/// Files of one corpus share a commit, because each commit adds index
/// versions that maintenance must delete later.
///
/// Stops at the first group that maintenance refuses and returns it with the
/// rest of the batch: the gate is daemon-wide, so the others would wait too.
async fn process_change_batch(
    state: &DaemonState,
    roots: &[WatchRoot],
    mut paths: Vec<PathBuf>,
    failures: &mut FailureCoalescer,
) -> Vec<PathBuf> {
    let _conn = state.enter_connection(WorkClass::Internal);
    let mut idle_clock = IdleClock::Keep;
    let mut deferred = Vec::new();
    // Sorted paths put the files of one corpus next to each other.
    paths.sort_unstable();
    let mut events = paths.into_iter();
    let mut carry = None;
    loop {
        let group = next_commit_group(state, roots, &mut events, &mut carry).await;
        if group.is_empty() {
            break;
        }
        match commit_group(state, &group, failures).await {
            GroupOutcome::Handled(IdleClock::Restart) => idle_clock = IdleClock::Restart,
            GroupOutcome::Handled(IdleClock::Keep) => {}
            GroupOutcome::Deferred => {
                for change in group.into_iter().chain(carry) {
                    deferred.push(change.event);
                }
                deferred.extend(events);
                break;
            }
        }
    }
    state.touch_activity(WorkClass::Internal, idle_clock);
    deferred
}

/// Takes events until the next change cannot join the group, and leaves that
/// change in `carry` for the next call. An empty group means no event is left.
async fn next_commit_group<'r>(
    state: &DaemonState,
    roots: &'r [WatchRoot],
    events: &mut std::vec::IntoIter<PathBuf>,
    carry: &mut Option<PendingChange<'r>>,
) -> Vec<PendingChange<'r>> {
    let mut group: Vec<PendingChange<'r>> = Vec::new();
    let mut group_bytes: u64 = 0;
    loop {
        let change = match carry.take() {
            Some(change) => change,
            None => {
                let Some(event) = events.next() else {
                    return group;
                };
                let Some(change) = pending_change(state, roots, event).await else {
                    continue;
                };
                change
            }
        };
        if let Some(first) = group.first()
            && (group.len() >= MAX_COMMIT_FILES
                || group_bytes.saturating_add(change.bytes) > MAX_COMMIT_BYTES
                || !first.commits_with(&change))
        {
            *carry = Some(change);
            return group;
        }
        group_bytes = group_bytes.saturating_add(change.bytes);
        group.push(change);
    }
}

/// Queues a full walk of each registration in `ids`, because the direct
/// reindex or prune of `path` failed.
fn retry_with_walk(state: &DaemonState, ids: &[RegistrationId], path: &Path) {
    for id in ids {
        state
            .watch_registry()
            .record_pending(id, [path.to_path_buf()]);
    }
}

/// Resolves the owning registration(s) of one event path once, or returns
/// `None` when the path needs no write. More than one registration can share
/// the same `WatchRoot` (e.g. a repo-layer registration overlapping the
/// baseline's root). They index the same corpus into the same store, so one
/// reindex or prune covers them all.
async fn pending_change<'r>(
    state: &DaemonState,
    roots: &'r [WatchRoot],
    event: PathBuf,
) -> Option<PendingChange<'r>> {
    let path = canonical_event_path(roots, &event);
    let owner = owning_corpus(roots, &path)?;
    let ids = state.watch_registry().registrations_for_root(owner);
    let (corpus, cfg) = resolve_registration_config(state, owner, &ids);
    let resources = match state.resources_for(&cfg).await {
        Ok(resources) => resources,
        Err(error) => {
            tracing::warn!(target: "hallouminate::daemon", error = %error, "watcher: resources unavailable");
            retry_with_walk(state, &ids, &path);
            return None;
        }
    };
    let store = resources.store.clone();
    // Stage 1 of the change gate (ADR daemon-rework-003, "git's algorithm,
    // not git's state"): compare the on-disk mtime against the last-indexed
    // snapshot before taking any lock or reading any bytes. Equal means the
    // event is a no-op (e.g. the access-event feedback loop that burned 200%
    // CPU) and is shed for the price of one stat + one snapshot row read.
    if mtime_matches_last_index(&store, &corpus, &path).await {
        tracing::debug!(
            target: "hallouminate::daemon",
            corpus = %corpus.name,
            path = %path.display(),
            "watcher: skipped event, mtime matches last-indexed snapshot",
        );
        return None;
    }
    let lock_keys = path_lock_keys(&corpus, &path);
    // A path that cannot be measured is deleted or unreadable: it adds no
    // bytes to the commit.
    let bytes = path.symlink_metadata().map_or(0, |meta| meta.len());
    Some(PendingChange {
        event,
        path,
        owner,
        ids,
        corpus,
        store,
        lock_keys,
        bytes,
    })
}

/// Reindexes the present files of one group in one commit and prunes the
/// deleted ones. When the commit fails, tries each file alone, so one bad
/// file cannot keep the others out of the index.
async fn commit_group(
    state: &DaemonState,
    group: &[PendingChange<'_>],
    failures: &mut FailureCoalescer,
) -> GroupOutcome {
    let Some(PendingChange {
        store,
        corpus,
        lock_keys,
        ..
    }) = group.first()
    else {
        return GroupOutcome::Handled(IdleClock::Keep);
    };
    let _guard = match super::backpressure::acquire_or_defer(state, lock_keys).await {
        Ok(Some(guard)) => guard,
        Ok(None) => return GroupOutcome::Deferred,
        Err(e) => {
            tracing::warn!(target: "hallouminate::daemon", error = %e, "watcher: lock failed");
            for change in group {
                retry_with_walk(state, &change.ids, &change.path);
            }
            return GroupOutcome::Handled(IdleClock::Keep);
        }
    };
    let mut files: Vec<ChangedFile> = Vec::with_capacity(group.len());
    let mut present: Vec<&PendingChange<'_>> = Vec::with_capacity(group.len());
    for change in group {
        if !change.path.is_file() {
            if let Err(e) = prune_deleted_path(change).await {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    path = %change.path.display(),
                    error = %e,
                    "watcher: prune failed",
                );
                retry_with_walk(state, &change.ids, &change.path);
            }
            continue;
        }
        match read_changed_file(change) {
            Ok(file) => {
                files.push(file);
                present.push(change);
            }
            Err(e) => {
                report_path_failure(
                    failures,
                    &change.path,
                    &format!("{e:?}"),
                    "watcher: skipping reindex, no-follow read failed",
                );
                retry_with_walk(state, &change.ids, &change.path);
            }
        }
    }
    if files.is_empty() {
        return GroupOutcome::Handled(IdleClock::Keep);
    }

    let registry = state.make_registry();
    let mut embeddings_inserted = 0;
    match index_changed_files(store, &registry, corpus, &files).await {
        Ok(stats) => {
            embeddings_inserted = stats.embeddings_inserted;
            record_reindexed(state, corpus, &files, stats.files_upserted);
        }
        Err(e) if files.len() == 1 => {
            report_path_failure(
                failures,
                &files[0].path,
                &e.to_string(),
                "watcher: reindex failed",
            );
            retry_with_walk(state, &present[0].ids, &present[0].path);
        }
        Err(e) => {
            tracing::debug!(
                target: "hallouminate::daemon",
                corpus = %corpus.name,
                files = files.len(),
                error = %e,
                "watcher: group reindex failed, trying each file alone",
            );
            for (change, file) in present.iter().zip(&files) {
                let ChangedFile { path, bytes, mtime } = file;
                match index_single_file_with_content(store, &registry, corpus, path, bytes, *mtime)
                    .await
                {
                    Ok(stats) => {
                        embeddings_inserted += stats.embeddings_inserted;
                        record_reindexed(
                            state,
                            corpus,
                            std::slice::from_ref(file),
                            stats.files_upserted,
                        );
                    }
                    Err(e) => {
                        report_path_failure(
                            failures,
                            path,
                            &e.to_string(),
                            "watcher: reindex failed",
                        );
                        retry_with_walk(state, &change.ids, &change.path);
                    }
                }
            }
        }
    }
    GroupOutcome::Handled(if embeddings_inserted > 0 {
        IdleClock::Restart
    } else {
        IdleClock::Keep
    })
}

/// Reads a present file for indexing.
///
/// The caller's `path.is_file()` follows symlinks, so a symlinked leaf whose
/// target is a regular file elsewhere still reaches here. This single
/// no-follow read both rejects the symlink and supplies the content, closing
/// the TOCTOU gap a separate check-then-read would leave open to a symlink
/// swapped in between the two calls.
fn read_changed_file(
    change: &PendingChange<'_>,
) -> Result<ChangedFile, hallouminate_domain::corpus::WriteError> {
    let root = &change.owner.canonical_watched;
    let relative = change
        .path
        .strip_prefix(root)
        .expect("owning_corpus guarantees path starts_with canonical_watched");
    let (bytes, mtime) = hallouminate_domain::corpus::read_no_follow_with_mtime(root, relative)?;
    Ok(ChangedFile {
        path: change.path.clone(),
        bytes,
        mtime,
    })
}

/// Prunes the LanceDB rows of a deleted (or moved away) path, keyed on the
/// same canonical file_ref the indexer wrote. The path no longer exists, so
/// canonicalizing it directly fails and falls through to the raw path — which
/// diverges from the stored key when the corpus root is reached through a
/// symlinked ancestor (the indexer canonicalized a live path, resolving the
/// symlink). Rebuild the key from the root we canonicalized at setup
/// (`canonical_watched`) joined with the path's tail under the watched dir, so
/// the prune matches regardless of symlinked ancestors.
///
/// The caller holds the corpus lock, so a scan cannot add the row between
/// the lookup and the delete.
async fn prune_deleted_path(change: &PendingChange<'_>) -> hallouminate_domain::common::Result<()> {
    let PendingChange {
        path,
        owner,
        corpus,
        store,
        ..
    } = change;
    let canonical_root = match &owner.canonical_file_root {
        Some(file_root) => file_root,
        None => &owner.canonical_watched,
    };
    let corpus_key = CorpusKey {
        name: corpus.name.clone(),
        canonical_root: canonical_root.clone(),
    };
    let file_ref = delete_file_ref(owner, path);
    let Some(file_ref) = file_ref.as_path().to_str() else {
        return Ok(());
    };
    // A delete writes a new table version even when it matches no row.
    if store
        .get_file_snapshot(&corpus_key, file_ref)
        .await?
        .is_none()
    {
        return Ok(());
    }
    store.delete_file(&corpus_key, file_ref).await?;
    Ok(())
}

/// Counts one successful commit in the watcher counters.
fn record_reindexed(
    state: &DaemonState,
    corpus: &CorpusConfig,
    files: &[ChangedFile],
    upserted: usize,
) {
    if let Some(file) = files.first() {
        state.record_watcher_reindexes(files.len() as u64, upserted as u64, &file.path);
    }
    for file in files {
        tracing::debug!(
            target: "hallouminate::daemon",
            corpus = %corpus.name,
            path = %file.path.display(),
            commit_files = files.len(),
            commit_upserted = upserted,
            "watcher: reindexed changed file",
        );
    }
}

/// Logs a per-path watcher failure through `failures`: `warn` on the first
/// occurrence and on each reminder, nothing while the signature is
/// suppressed.
fn report_path_failure(
    failures: &mut FailureCoalescer,
    path: &Path,
    error: &str,
    message: &'static str,
) {
    match failures.record(path, error, Instant::now()) {
        FailureDecision::First => tracing::warn!(
            target: "hallouminate::daemon",
            path = %path.display(),
            error = %error,
            "{message}",
        ),
        FailureDecision::Suppress => {}
        FailureDecision::Reminder { suppressed } => tracing::warn!(
            target: "hallouminate::daemon",
            path = %path.display(),
            error = %error,
            suppressed,
            "{message}",
        ),
    }
}

/// Stage-1 change gate (ADR daemon-rework-003): does `path`'s on-disk mtime
/// equal the stored `FileSnapshot.mtime_ms` from the last index?
///
/// Stat-only — never reads content. The stat is no-follow
/// (`symlink_metadata`) and gates only regular files, so a symlinked leaf
/// never matches here and falls through to the no-follow read, which rejects
/// it. Millisecond truncation mirrors `mtime_ms_from_duration` (dispatch.rs),
/// which produced the stored value. Every failure — stat error, pre-epoch or
/// overflowing mtime, non-UTF-8 path, missing snapshot, store error — answers
/// `false`: the gate only skips work it can prove redundant; anything
/// unprovable proceeds to the full read-and-index path, which owns the loud
/// error handling.
async fn mtime_matches_last_index(store: &LanceStore, corpus: &CorpusConfig, path: &Path) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(since_epoch) = modified.duration_since(UNIX_EPOCH) else {
        return false;
    };
    let Ok(mtime_ms) = i64::try_from(since_epoch.as_millis()) else {
        return false;
    };
    let file_ref = canonicalize_or_passthrough(path);
    let Some(file_ref) = file_ref.as_path().to_str() else {
        return false;
    };
    let Some(corpus_key) = corpus
        .corpus_key_for_path(path)
        .or_else(|| corpus.primary_corpus_key())
    else {
        return false;
    };
    match store.get_file_snapshot(&corpus_key, file_ref).await {
        Ok(Some(snap)) => snap.mtime_ms == mtime_ms,
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(
                target: "hallouminate::daemon",
                path = %path.display(),
                error = %e,
                "watcher: snapshot lookup failed; proceeding to reindex",
            );
            false
        }
    }
}

/// Re-roots an event path reported in its watched form under that root's
/// `canonical_watched`. notify 9 reports FSEvents paths in the form the path
/// was watched with (e.g. `/var/...`), while ownership and stored file refs
/// use the canonical form (e.g. `/private/var/...`). A path already under a
/// canonical root, or under no root, passes through unchanged.
fn canonical_event_path(roots: &[WatchRoot], path: &Path) -> PathBuf {
    let mut best: Option<(usize, PathBuf)> = None;
    for root in roots {
        let candidate = match path.strip_prefix(&root.canonical_watched) {
            Ok(_) => Some((
                root.canonical_watched.components().count(),
                path.to_path_buf(),
            )),
            Err(_) => match path.strip_prefix(&root.watched) {
                Ok(relative) => Some((
                    root.watched.components().count(),
                    root.canonical_watched.join(relative),
                )),
                Err(_) => None,
            },
        };
        let Some((depth, rerooted)) = candidate else {
            continue;
        };
        if best.as_ref().is_none_or(|(current, _)| depth > *current) {
            best = Some((depth, rerooted));
        }
    }
    let Some((_, path)) = best else {
        return path.to_path_buf();
    };
    path
}

/// Find the baseline corpus that owns `path`: the deepest configured root that
/// is a prefix of `path` and whose membership rule accepts it. Deepest-first so
/// a nested file or directory corpus root wins over its watched parent root.
///
/// Membership mirrors `walker::scan`: a directory root accepts any descendant
/// the corpus' globs/exclude allow, while a **file-path** root (watched at its
/// parent) accepts only the exact declared file — never a sibling `.md` under
/// the same parent, which `scan` would never index.
fn owning_corpus<'r>(roots: &'r [WatchRoot], path: &Path) -> Option<&'r WatchRoot> {
    let root = deepest_root(roots, path)?;
    let relative = path.strip_prefix(&root.canonical_watched).ok()?;
    ensure_corpus_allows_relative(&root.corpus, relative).ok()?;
    Some(root)
}

/// The deepest root that contains `path`, whatever its patterns say. A nested
/// root that rejects the path must not fall back to a broader root that would
/// claim the same event.
fn deepest_root<'r>(roots: &'r [WatchRoot], path: &Path) -> Option<&'r WatchRoot> {
    let mut deepest: Option<(usize, &WatchRoot)> = None;
    for root in roots {
        if !path.starts_with(&root.canonical_watched) {
            continue;
        }
        // A file-path root watches its parent, but owns only its declared file.
        if root
            .canonical_file_root
            .as_ref()
            .is_some_and(|file| file != path)
        {
            continue;
        }
        let configured_root = root
            .canonical_file_root
            .as_ref()
            .unwrap_or(&root.canonical_watched);
        let depth = configured_root.components().count();
        if deepest.as_ref().is_none_or(|(current, _)| depth > *current) {
            deepest = Some((depth, root));
        }
    }
    let (_, root) = deepest?;
    Some(root)
}

/// Canonical `file_ref` to prune for a now-deleted `path`, matching the key the
/// indexer wrote. `path` is notify's canonical event path; strip the canonical
/// watched prefix and re-root under `canonical_watched` (resolved at setup while
/// the root existed). Canonicalizing the now-absent path directly fails and
/// would fall through to the raw path, diverging from the stored key under a
/// symlinked-ancestor root and silently no-op'ing the prune. Falls back to
/// `canonicalize_or_passthrough(path)` if the path is somehow not under the
/// watched root (shouldn't happen: `owning_corpus` already required the prefix).
fn delete_file_ref(owner: &WatchRoot, path: &Path) -> hallouminate_domain::common::FileRef {
    match path.strip_prefix(&owner.canonical_watched) {
        Ok(rel) => hallouminate_domain::common::FileRef::new(owner.canonical_watched.join(rel)),
        Err(_) => canonicalize_or_passthrough(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallouminate_domain::indexer::ChunkStore;

    #[test]
    fn path_warning_memo_warns_on_change_only() {
        let mut memo = ReloadFailureMemo::new();
        let path = Path::new("/repo/.hallouminate/config.toml");
        let first = vec!["outside a".to_string()];
        let second = vec!["outside a".to_string(), "outside b".to_string()];

        assert!(memo.record_path_warnings(path, &first));
        assert!(!memo.record_path_warnings(path, &first));
        assert!(memo.record_path_warnings(path, &second));
        assert!(!memo.record_path_warnings(path, &[]));
        assert!(memo.record_path_warnings(path, &second));
    }

    fn corpus(name: &str, root: &str, globs: &[&str]) -> CorpusConfig {
        CorpusConfig {
            name: name.into(),
            paths: vec![root.into()],
            globs: globs.iter().map(|g| g.to_string()).collect(),
            exclude: vec![],
            global: false,
        }
    }

    /// Test-only `WatchRoot` builder: canonical fields mirror their non-canonical
    /// inputs (no symlink), matching the common non-symlinked-root case. Pass the
    /// already-canonical paths here since `owning_corpus` matches notify's
    /// canonical event paths against the canonical fields.
    fn watch_root(watched: &str, corpus: CorpusConfig, file_root: Option<&str>) -> WatchRoot {
        let mode = if file_root.is_some() {
            RecursiveMode::NonRecursive
        } else {
            RecursiveMode::Recursive
        };
        WatchRoot {
            watched: PathBuf::from(watched),
            canonical_watched: PathBuf::from(watched),
            corpus,
            canonical_file_root: file_root.map(PathBuf::from),
            configured_file_root: file_root.map(PathBuf::from),
            resolution: RootResolution::Resolved,
            mode,
        }
    }

    fn name_of(owner: Option<&WatchRoot>) -> Option<String> {
        owner.map(|r| r.corpus.name.clone())
    }

    fn disabled_coalescer() -> FailureCoalescer {
        FailureCoalescer::new(Duration::ZERO, MAX_FAILURE_SIGNATURES)
    }

    /// Runs one drain that holds a single changed path.
    async fn handle_changed_path(
        state: &DaemonState,
        roots: &[WatchRoot],
        path: &Path,
        failures: &mut FailureCoalescer,
    ) {
        let deferred = process_change_batch(state, roots, vec![path.to_path_buf()], failures).await;
        assert_eq!(deferred, Vec::<PathBuf>::new(), "no debt gate is closed");
    }

    /// Set `path`'s modified time exactly (nanosecond precision), for tests
    /// that pin the stage-1 mtime gate's compare against the stored snapshot.
    fn set_mtime(path: &Path, to: std::time::SystemTime) {
        let file = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open for set_times");
        file.set_times(std::fs::FileTimes::new().set_modified(to))
            .expect("set mtime");
    }

    /// A file-path corpus root is watched at its parent dir, but only the exact
    /// declared file is a member. A sibling `.md` under the same parent — which
    /// `walker::scan` would never index for a single-file root — must NOT be
    /// attributed to the corpus, even though the corpus glob (`**/*.md`) would
    /// otherwise match it. This is the watch.rs ownership-divergence fix.
    #[test]
    fn file_root_rejects_sibling_md_under_watched_parent() {
        let cfg = corpus("claude-config", "/home/u/.claude/CLAUDE.md", &["**/*.md"]);
        let roots = vec![watch_root(
            "/home/u/.claude",
            cfg.clone(),
            Some("/home/u/.claude/CLAUDE.md"),
        )];

        // The declared file is owned.
        assert_eq!(
            name_of(owning_corpus(
                &roots,
                Path::new("/home/u/.claude/CLAUDE.md")
            ))
            .as_deref(),
            Some("claude-config"),
            "the declared file must be a member"
        );
        // A sibling `.md` under the same parent is NOT owned, despite matching
        // the glob — scan would never index it for a single-file root.
        assert!(
            owning_corpus(&roots, Path::new("/home/u/.claude/RTK.md")).is_none(),
            "a sibling .md must not be attributed to a file-path corpus"
        );
    }

    #[test]
    fn rejected_deepest_root_does_not_fall_back_to_broader_root() {
        let outer = corpus("outer", "/home/u/wiki", &["**/*.md"]);
        let inner = corpus("inner", "/home/u/wiki/private", &["**/*.txt"]);
        let roots = vec![
            watch_root("/home/u/wiki", outer, None),
            watch_root("/home/u/wiki/private", inner, None),
        ];

        assert!(
            owning_corpus(&roots, Path::new("/home/u/wiki/private/notes.md")).is_none(),
            "a rejected deepest root must not fall back to the outer root"
        );
    }

    #[test]
    fn file_root_applies_include_and_exclude_rules() {
        let cfg = corpus("config", "/home/u/.claude/CLAUDE.md", &["**/*.md"]);
        let mut cfg = cfg;
        cfg.exclude = vec!["CLAUDE.md".to_string()];
        let roots = vec![watch_root(
            "/home/u/.claude",
            cfg,
            Some("/home/u/.claude/CLAUDE.md"),
        )];

        assert!(
            owning_corpus(&roots, Path::new("/home/u/.claude/CLAUDE.md")).is_none(),
            "a file root must reject an event rejected by its selection rules"
        );
    }

    #[test]
    fn file_root_does_not_hide_directory_root_for_siblings() {
        let directory = corpus("directory", "/home/u/wiki", &["**/*.md"]);
        let file = corpus("file", "/home/u/wiki/CLAUDE.md", &["**/*.md"]);
        let roots = vec![
            watch_root("/home/u/wiki", directory, None),
            watch_root("/home/u/wiki", file, Some("/home/u/wiki/CLAUDE.md")),
        ];

        assert_eq!(
            name_of(owning_corpus(&roots, Path::new("/home/u/wiki/notes.md"))).as_deref(),
            Some("directory"),
            "a file root must not geometrically claim sibling events"
        );
    }

    /// The delete case (path no longer on disk) still resolves the owning
    /// corpus, since membership is a path compare, not a filesystem probe.
    #[test]
    fn file_root_owns_declared_file_even_when_absent() {
        let cfg = corpus("claude-config", "/home/u/.claude/CLAUDE.md", &["**/*.md"]);
        let roots = vec![watch_root(
            "/home/u/.claude",
            cfg,
            Some("/home/u/.claude/CLAUDE.md"),
        )];
        assert_eq!(
            name_of(owning_corpus(
                &roots,
                Path::new("/home/u/.claude/CLAUDE.md")
            ))
            .as_deref(),
            Some("claude-config"),
            "a deleted owned file must still resolve so its rows can be pruned"
        );
    }

    /// A directory root keeps glob-based membership: any descendant the corpus
    /// globs accept is owned. Guards against the fix over-restricting dir roots.
    #[test]
    fn dir_root_accepts_glob_matched_descendant() {
        let cfg = corpus("wiki", "/srv/wiki", &["**/*.md"]);
        let roots = vec![watch_root("/srv/wiki", cfg, None)];
        assert_eq!(
            name_of(owning_corpus(
                &roots,
                Path::new("/srv/wiki/topics/spice.md")
            ))
            .as_deref(),
            Some("wiki"),
            "a dir root must own any glob-matched descendant"
        );
        assert!(
            owning_corpus(&roots, Path::new("/srv/wiki/notes.txt")).is_none(),
            "a non-glob-matched file under a dir root is not owned"
        );
    }

    /// A root-anchored include pattern (`docs/**/*.md`, not `**/docs/**/*.md`)
    /// must match relative to the corpus root: it admits `<root>/docs/a.md` but
    /// rejects `<root>/libs/docs/a.md`, even though the old absolute-path match
    /// would have accepted both (`**` in a leading position swallows any prefix,
    /// including `libs/`). Regresses the AC-6 relativization fix in
    /// `ensure_corpus_allows_file`.
    #[test]
    fn dir_root_honors_root_anchored_include_pattern() {
        let cfg = corpus("wiki", "/srv/wiki", &["docs/**/*.md"]);
        let roots = vec![watch_root("/srv/wiki", cfg, None)];
        assert_eq!(
            name_of(owning_corpus(&roots, Path::new("/srv/wiki/docs/a.md"))).as_deref(),
            Some("wiki"),
            "a root-anchored pattern must admit <root>/docs/a.md"
        );
        assert!(
            owning_corpus(&roots, Path::new("/srv/wiki/libs/docs/a.md")).is_none(),
            "a root-anchored pattern must reject <root>/libs/docs/a.md"
        );
    }

    /// The delete-prune key must be rebuilt under the *canonical* watched root,
    /// not by canonicalizing the now-absent path (which fails and falls through
    /// to the raw path). notify emits the canonical event path; the indexer wrote
    /// its file_ref against the resolved ancestor too, so re-rooting the canonical
    /// tail under `canonical_watched` yields a key that matches. This pins the
    /// resolved-root behavior the spec flagged as the symlink open question.
    #[test]
    fn delete_file_ref_rebuilds_under_canonical_root() {
        // `watched` is the symlinked path the user configured; `canonical_watched`
        // is its resolved target. notify reports the deleted file under the
        // resolved root, matching what the indexer canonicalized while it existed.
        let owner = WatchRoot {
            watched: PathBuf::from("/link/wiki"),
            canonical_watched: PathBuf::from("/real/wiki"),
            corpus: corpus("wiki", "/link/wiki", &["**/*.md"]),
            canonical_file_root: None,
            configured_file_root: None,
            resolution: RootResolution::Resolved,
            mode: RecursiveMode::Recursive,
        };
        let deleted = Path::new("/real/wiki/topics/spice.md");
        assert_eq!(
            delete_file_ref(&owner, deleted).as_path(),
            Path::new("/real/wiki/topics/spice.md"),
            "prune key must re-root the canonical tail under the canonical (resolved) root, \
             matching the key the indexer wrote against the resolved ancestor"
        );
    }

    /// `owning_corpus` must resolve an event under a symlinked-ancestor root:
    /// notify reports `/real/wiki/...` while the configured `watched` is the
    /// symlinked `/link/wiki`. Matching against the non-canonical `watched`
    /// would miss the event entirely (the create/modify reindex never fires),
    /// which is the macOS `/var → /private/var` breakage this fix closes.
    #[test]
    fn canonical_event_path_reroots_watched_form_under_canonical_root() {
        let root = WatchRoot {
            watched: PathBuf::from("/var/tmp/wiki"),
            canonical_watched: PathBuf::from("/private/var/tmp/wiki"),
            corpus: corpus("wiki", "/var/tmp/wiki", &["**/*.md"]),
            canonical_file_root: None,
            configured_file_root: None,
            resolution: RootResolution::Resolved,
            mode: RecursiveMode::Recursive,
        };
        let roots = [root];
        assert_eq!(
            canonical_event_path(&roots, Path::new("/var/tmp/wiki/a/note.md")),
            PathBuf::from("/private/var/tmp/wiki/a/note.md")
        );
        assert_eq!(
            canonical_event_path(&roots, Path::new("/private/var/tmp/wiki/note.md")),
            PathBuf::from("/private/var/tmp/wiki/note.md")
        );
        assert_eq!(
            canonical_event_path(&roots, Path::new("/elsewhere/note.md")),
            PathBuf::from("/elsewhere/note.md")
        );

        let plain = WatchRoot {
            watched: PathBuf::from("/a"),
            canonical_watched: PathBuf::from("/a"),
            corpus: corpus("plain", "/a", &["**/*.md"]),
            canonical_file_root: None,
            configured_file_root: None,
            resolution: RootResolution::Resolved,
            mode: RecursiveMode::Recursive,
        };
        let linked = WatchRoot {
            watched: PathBuf::from("/a/link"),
            canonical_watched: PathBuf::from("/b/real"),
            corpus: corpus("linked", "/a/link", &["**/*.md"]),
            canonical_file_root: None,
            configured_file_root: None,
            resolution: RootResolution::Resolved,
            mode: RecursiveMode::Recursive,
        };
        assert_eq!(
            canonical_event_path(&[plain, linked], Path::new("/a/link/x.md")),
            PathBuf::from("/b/real/x.md"),
            "a deeper symlinked root's watched form must win over a shallower canonical match"
        );
    }

    #[test]
    fn owning_corpus_matches_canonical_event_path_under_symlinked_root() {
        let owner = WatchRoot {
            watched: PathBuf::from("/link/wiki"),
            canonical_watched: PathBuf::from("/real/wiki"),
            corpus: corpus("wiki", "/link/wiki", &["**/*.md"]),
            canonical_file_root: None,
            configured_file_root: None,
            resolution: RootResolution::Resolved,
            mode: RecursiveMode::Recursive,
        };
        let roots = vec![owner];
        assert_eq!(
            name_of(owning_corpus(
                &roots,
                Path::new("/real/wiki/topics/spice.md")
            ))
            .as_deref(),
            Some("wiki"),
            "a canonical event path under a symlinked root must resolve to its corpus"
        );
    }

    /// A directory corpus root is watched recursively (whole subtree), while a
    /// file-path corpus root is watched at its parent dir non-recursively — only
    /// the parent's direct entries, enough to catch edits + atomic-rename saves
    /// on the file without flooding the event pump with an unrelated subtree.
    #[test]
    fn recursion_mode_is_recursive_for_dir_root_nonrecursive_for_file_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir_root = tmp.path().join("wiki");
        std::fs::create_dir(&dir_root).expect("mkdir");
        let file_root = tmp.path().join("CLAUDE.md");
        std::fs::write(&file_root, "# config\n").expect("write file root");

        let dir_corpus = corpus("wiki", dir_root.to_str().unwrap(), &["**/*.md"]);
        let dir_wr =
            build_watch_root(&dir_corpus, dir_root.to_str().unwrap()).expect("dir root must build");
        assert_eq!(
            dir_wr.mode,
            RecursiveMode::Recursive,
            "a directory corpus root must be watched recursively"
        );
        assert_eq!(dir_wr.watched, dir_root, "a dir root is watched at itself");
        assert!(
            dir_wr.canonical_file_root.is_none(),
            "a dir root has no file-membership constraint"
        );

        let file_corpus = corpus("claude-config", file_root.to_str().unwrap(), &["**/*.md"]);
        let file_wr = build_watch_root(&file_corpus, file_root.to_str().unwrap())
            .expect("file root must build");
        assert_eq!(
            file_wr.mode,
            RecursiveMode::NonRecursive,
            "a file-path corpus root must be watched non-recursively at its parent"
        );
        assert_eq!(
            file_wr.watched,
            tmp.path(),
            "a file-path root is watched at its parent dir"
        );
        assert!(
            file_wr.canonical_file_root.is_some(),
            "a file-path root pins the exact declared file for membership"
        );
    }

    /// A not-yet-created root remains registered for recovery.
    #[test]
    fn build_watch_root_retains_absent_root_for_recovery() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let absent = tmp.path().join("not-there");
        let cfg = corpus("ghost", absent.to_str().unwrap(), &["**/*.md"]);
        assert!(
            build_watch_root(&cfg, absent.to_str().unwrap()).is_some(),
            "an absent root remains registered for recovery"
        );
    }

    #[tokio::test]
    async fn missing_root_replaces_backend_unavailable_status_before_recovery() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).expect("create root");
        register_runtime_corpora(
            &state,
            None,
            &[corpus("root", root.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register");
        let mut id = None;
        for (candidate_id, watch_root) in state.watch_registry().snapshot_roots() {
            if watch_root.watched == root {
                id = Some(candidate_id);
                break;
            }
        }
        let id = id.expect("registration");
        let snapshot = state.watch_registry().snapshot_roots();
        let desired = PumpState::desired_watches(&snapshot);
        let mut pump = PumpState::test_default();
        let mut apply = |retry| {
            let ops = pump.build_reconcile_ops(state.watch_registry(), &snapshot, &desired, retry);
            pump.apply_reconcile_ops(state.watch_registry(), &snapshot, ops);
        };
        apply(WatchRetry::RegistryChange);
        assert_eq!(
            state.watch_registry().observation(&id),
            Some(registry::Observation::Degraded {
                error: "notify debouncer unavailable".to_owned(),
                retrying: false,
            })
        );

        std::fs::remove_dir(&root).expect("remove root");
        apply(WatchRetry::RegistryChange);
        assert_eq!(
            state.watch_registry().observation(&id),
            Some(registry::Observation::Watched),
            "a missing root is not degraded"
        );

        std::fs::create_dir(&root).expect("recreate root");
        apply(WatchRetry::ReconcileTick);
        assert_eq!(
            state.watch_registry().observation(&id),
            Some(registry::Observation::Degraded {
                error: "notify debouncer unavailable".to_owned(),
                retrying: false,
            })
        );
        apply(WatchRetry::RegistryChange);
        assert_eq!(
            state.watch_registry().observation(&id),
            Some(registry::Observation::Degraded {
                error: "notify debouncer unavailable".to_owned(),
                retrying: false,
            })
        );
    }

    struct RootProbePause {
        path: PathBuf,
        entered: tokio::sync::oneshot::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    }

    static ROOT_PROBE_PAUSE: std::sync::Mutex<Option<RootProbePause>> = std::sync::Mutex::new(None);

    pub(super) fn pause_root_probe(root: &Path) {
        let pause = ROOT_PROBE_PAUSE
            .lock()
            .expect("probe lock")
            .take_if(|pause| pause.path == root);
        if let Some(RootProbePause {
            entered, resume, ..
        }) = pause
        {
            entered.send(()).expect("signal held probe");
            let _ = resume.recv_timeout(Duration::from_secs(3));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn status_ipc_during_watcher_refresh_and_ground_registration() {
        use crate::{DaemonRequest, DaemonRequestPayload, ExtendedStatusReport, GroundResult};

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let optional = base.join("optional");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = base.join("ground").display().to_string();
        cfg.search.cold_wait_ms = 0;
        cfg.watch.reconcile_interval_secs = Some(3600);
        cfg.corpora
            .push(corpus("optional", optional.to_str().unwrap(), &["**/*.md"]));
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let socket = tmp.path().join("daemon.sock");
        let server = tokio::spawn({
            let state = state.clone();
            let socket = socket.clone();
            async move { crate::serve(&state, &socket).await }
        });
        let client = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(client) = crate::connect_at(&socket).await {
                    return client;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("daemon listener");

        let hold_probe = |path| {
            let (entered, started) = tokio::sync::oneshot::channel();
            let (release, resume) = std::sync::mpsc::channel();
            *ROOT_PROBE_PAUSE.lock().expect("probe lock") = Some(RootProbePause {
                path,
                entered,
                resume,
            });
            let client = &client;
            let optional = &optional;
            let status = DaemonRequest::new(&base, DaemonRequestPayload::Status);
            async move {
                tokio::time::timeout(Duration::from_secs(5), started)
                    .await
                    .expect("probe must start")
                    .expect("held probe");
                let report: ExtendedStatusReport =
                    tokio::time::timeout(Duration::from_secs(5), client.call(status))
                        .await
                        .expect("Status timeout")
                        .expect("Status IPC");
                let answered_while_held = release.send(()).is_ok();
                assert_eq!(
                    report.missing_folders[0].path,
                    optional.display().to_string()
                );
                answered_while_held
            }
        };

        let slow = base.join("slow");
        std::fs::create_dir(&slow).expect("create slow root");
        let watched = corpus("slow", slow.to_str().unwrap(), &["**/*.md"]);
        let roots = watch_roots_for(&watched);
        let status = hold_probe(slow);
        state
            .watch_registry()
            .seed_baseline(watched, std::sync::Arc::new(cfg), roots);
        let refresh = status.await;

        std::fs::create_dir(base.join(".hallouminate")).expect("config dir");
        std::fs::write(
            base.join(".hallouminate/config.toml"),
            "[[corpus]]\nname = \"local\"\npaths = [\"local\"]\n",
        )
        .expect("repo layer");
        std::fs::create_dir(base.join("local")).expect("create local root");
        let status = hold_probe(base.join("local"));
        let ground = DaemonRequest::new(
            &base,
            DaemonRequestPayload::Ground(
                serde_json::from_value(serde_json::json!({"query": "q", "corpus": "optional"}))
                    .expect("ground request"),
            ),
        );
        let (registration, result) = tokio::join!(status, client.call::<GroundResult>(ground));
        result.expect("Ground IPC");
        state.shutdown_token().cancel();
        server.await.expect("server task").expect("serve");
        assert!(
            refresh && registration,
            "Status must answer while probes are held: refresh={refresh}, registration={registration}"
        );
    }

    #[tokio::test]
    async fn status_serves_the_previous_snapshot_during_a_slow_root_refresh() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let folder = tmp.path().join("optional");
        let slow = tmp.path().join("slow");
        std::fs::create_dir(&slow).expect("mkdir slow");
        let corpora = [
            corpus("optional", folder.to_str().unwrap(), &["**/*.md"]),
            corpus("slow", slow.to_str().unwrap(), &["**/*.md"]),
        ];
        register_runtime_corpora(&state, None, &corpora, &cfg).expect("register");
        let registry = state.watch_registry();
        registry.refresh_roots(watch_roots_for);
        std::fs::create_dir(&folder).expect("mkdir optional");

        std::thread::scope(|scope| {
            let (entered, started) = std::sync::mpsc::channel();
            let (release, resume) = std::sync::mpsc::channel();
            scope.spawn(move || {
                registry.refresh_roots(|corpus| {
                    if corpus.name == "slow" {
                        entered.send(()).unwrap();
                        resume.recv().unwrap();
                    }
                    watch_roots_for(corpus)
                });
            });
            started.recv().unwrap();
            let (send, receive) = std::sync::mpsc::channel();
            let state = &state;
            scope.spawn(move || send.send(crate::status::report(state)).unwrap());
            let report = receive.recv_timeout(Duration::from_secs(2));
            release.send(()).unwrap();
            let report = report.expect("status must not wait for another root");
            assert_eq!(
                report.missing_folders,
                [crate::MissingFolder {
                    path: folder.display().to_string(),
                    corpora: vec!["optional".to_owned()],
                }]
            );
        });
        assert!(crate::status::report(&state).missing_folders.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_root_keeps_its_snapshot_and_periodic_full_walk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let root = tmp.path().join("absent");
        register_runtime_corpora(
            &state,
            None,
            &[corpus("absent", root.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register");
        let registry = state.watch_registry();
        let mut pump = PumpState::test_default();
        let mut tick = || {
            registry.mark_walks_due(Duration::from_secs(3600));
            registry.refresh_roots(watch_roots_for);
            let snapshot = registry.snapshot_roots();
            let desired = PumpState::desired_watches(&snapshot);
            let ops =
                pump.build_reconcile_ops(registry, &snapshot, &desired, WatchRetry::ReconcileTick);
            pump.apply_reconcile_ops(registry, &snapshot, ops);
            let mut walks = 0;
            while let Some(id) = registry.begin_next_catch_up(1) {
                registry.finish_catch_up(&id, Ok(()));
                walks += 1;
            }
            walks
        };

        assert_eq!(tick(), 1, "the first walk of the registration");
        assert_eq!([tick(), tick(), tick()], [0, 0, 0]);
        tokio::time::advance(Duration::from_secs(3600)).await;
        assert_eq!(tick(), 1, "the periodic safety scan still runs");
        assert_eq!(tick(), 0);

        std::fs::create_dir(&root).expect("create root");
        let report = crate::status::report(&state);
        assert_eq!(
            report.missing_folders,
            [crate::MissingFolder {
                path: root.display().to_string(),
                corpora: vec!["absent".to_owned()],
            }],
            "status must use the last reconcile, not probe the folder"
        );
        assert_eq!(tick(), 1, "the folder appeared");
        assert!(crate::status::report(&state).missing_folders.is_empty());

        for (id, _) in registry.snapshot_roots() {
            registry.mark_watched(&id);
        }
        std::fs::remove_dir(&root).expect("remove root");
        assert!(crate::status::report(&state).missing_folders.is_empty());
        assert_eq!(
            [tick(), tick()],
            [0, 1],
            "one walk prunes the deleted folder at the next tick"
        );
        assert_eq!([tick(), tick(), tick()], [0, 0, 0]);
        assert_eq!(crate::status::report(&state).missing_folders.len(), 1);
        registry
            .replace_source(
                ConfigSource::Baseline,
                Vec::new(),
                std::sync::Arc::new(cfg),
                watch_roots_for,
            )
            .expect("remove the registration");
        assert!(crate::status::report(&state).missing_folders.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn native_watch_install_waits_for_tick_after_missing_root_appears() {
        async fn wait_for(mut ready: impl FnMut() -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !ready() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "watcher test condition did not become ready"
                );
                tokio::task::yield_now().await;
            }
        }
        // `wait_for` spins without advancing the paused clock, so an ambient
        // non-`Ok` debt reading parks catch-up in its debt-gate sleep forever.
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.watch.reconcile_interval_secs = Some(1);
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let root = tmp.path().join("missing-root");
        let hook = std::sync::Arc::new(std::sync::Mutex::new(NativeWatchHook {
            attempts: HashMap::new(),
            failures: HashSet::from([root.clone()]),
            native_restarts: 0,
            batches: Vec::new(),
            registered: HashMap::new(),
            restart_failure: false,
        }));
        let corpus_cfg = corpus("missing", root.to_str().unwrap(), &["**/*.md"]);
        register_runtime_corpora(&state, None, &[corpus_cfg], &cfg).expect("register");
        let original_id = {
            let mut found = None;
            for (id, watch_root) in state.watch_registry().snapshot_roots() {
                if watch_root.watched == root {
                    found = Some(id);
                    break;
                }
            }
            found.expect("original registration")
        };
        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let debouncer =
            build_debouncer(&cfg, &state, wake.clone(), pending.clone()).expect("debouncer");
        let tracker = TaskTracker::new();
        let mut pump = PumpState {
            debouncer: Some(debouncer),
            installed: HashMap::new(),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            native_watch_hook: Some(hook.clone()),
        };
        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        assert_eq!(hook.lock().expect("hook mutex").attempts.get(&root), None);
        assert!(
            hook.lock()
                .expect("hook mutex")
                .batches
                .iter()
                .all(|batch| batch.iter().all(|op| op.path() != root)),
            "a missing root must never reach a native batch"
        );
        assert_eq!(
            state.watch_registry().observation(&original_id),
            Some(registry::Observation::Watched),
            "a missing root is not degraded"
        );
        let task = tokio::spawn(run_pump(
            state.clone(),
            pump,
            wake.clone(),
            pending.clone(),
            tracker.clone(),
            PumpConfig {
                reconcile_interval: Duration::from_secs(1),
                failure_reminder: Duration::from_secs(60),
            },
            state.watch_registry().generation(),
        ));
        tokio::task::yield_now().await;
        std::fs::create_dir(&root).expect("create root");
        tokio::time::advance(Duration::from_secs(1)).await;
        wait_for(|| hook.lock().expect("hook mutex").attempts.get(&root) == Some(&1)).await;
        assert_eq!(
            hook.lock().expect("hook mutex").attempts.get(&root),
            Some(&1)
        );

        let mut selected_extra_id = None;
        for index in 0..10 {
            let extra = tmp.path().join(format!("extra-{index}"));
            std::fs::create_dir(&extra).expect("create extra root");
            register_runtime_corpora(
                &state,
                None,
                &[corpus(
                    &format!("extra-{index}"),
                    extra.to_str().unwrap(),
                    &["**/*.md"],
                )],
                &cfg,
            )
            .expect("register extra corpus");
            let extra_id = {
                let mut found = None;
                for (id, watch_root) in state.watch_registry().snapshot_roots() {
                    if watch_root.watched == extra {
                        found = Some(id);
                        break;
                    }
                }
                found.expect("extra registration")
            };
            let mut extra_processed = false;
            wait_for(|| {
                let ready = state.watch_registry().catch_up_state(&extra_id)
                    == Some(registry::CatchUpState::Done);
                extra_processed |= ready;
                ready
            })
            .await;
            assert_eq!(
                state.watch_registry().catch_up_state(&extra_id),
                Some(registry::CatchUpState::Done)
            );
            assert!(
                extra_processed,
                "extra registration catch-up was not processed"
            );
            assert_eq!(
                hook.lock().expect("hook mutex").attempts.get(&extra),
                Some(&1)
            );
            selected_extra_id = Some(extra_id);
        }
        let selected_extra_id = selected_extra_id.expect("selected extra registration");

        pending.lock().expect("pending mutex").rescan = RescanRequest::Everything;
        wake.notify_one();
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            pending.lock().expect("pending mutex").rescan,
            RescanRequest::Everything,
            "a rescan request must wait for the reconcile tick"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        let mut overflow_processed = false;
        wait_for(|| {
            let pending_consumed =
                pending.lock().expect("pending mutex").rescan == RescanRequest::Nothing;
            let catch_up_done = state.watch_registry().catch_up_state(&selected_extra_id)
                == Some(registry::CatchUpState::Done);
            let ready = pending_consumed && catch_up_done;
            overflow_processed |= ready;
            ready
        })
        .await;
        assert_eq!(
            pending.lock().expect("pending mutex").rescan,
            RescanRequest::Nothing
        );
        assert!(
            overflow_processed,
            "overflow reconciliation was not processed"
        );
        assert_eq!(
            state.watch_registry().catch_up_state(&selected_extra_id),
            Some(registry::CatchUpState::Done)
        );
        assert_eq!(
            hook.lock().expect("hook mutex").attempts.get(&root),
            Some(&2)
        );
        let recovered_original_id = {
            let mut found = None;
            for (id, watch_root) in state.watch_registry().snapshot_roots() {
                if watch_root.watched == root {
                    found = Some(id);
                    break;
                }
            }
            found.expect("recovered original registration")
        };
        assert_eq!(
            state.watch_registry().observation(&recovered_original_id),
            Some(registry::Observation::Watched)
        );

        let recovered_extra = tmp.path().join("recovered-extra");
        std::fs::create_dir(&recovered_extra).expect("create recovered root");
        register_runtime_corpora(
            &state,
            None,
            &[corpus(
                "recovered-extra",
                recovered_extra.to_str().unwrap(),
                &["**/*.md"],
            )],
            &cfg,
        )
        .expect("register recovered corpus");
        let recovered_id = {
            let mut found = None;
            for (id, watch_root) in state.watch_registry().snapshot_roots() {
                if watch_root.watched == recovered_extra {
                    found = Some(id);
                    break;
                }
            }
            found.expect("recovered registration")
        };
        let mut recovery_processed = false;
        wait_for(|| {
            let ready = state.watch_registry().catch_up_state(&recovered_id)
                == Some(registry::CatchUpState::Done);
            recovery_processed |= ready;
            ready
        })
        .await;
        assert_eq!(
            state.watch_registry().catch_up_state(&recovered_id),
            Some(registry::CatchUpState::Done)
        );
        assert!(
            recovery_processed,
            "post-recovery registry change was not processed"
        );
        assert_eq!(
            state.watch_registry().observation(&recovered_original_id),
            Some(registry::Observation::Watched)
        );
        assert_eq!(
            hook.lock().expect("hook mutex").attempts.get(&root),
            Some(&2)
        );

        state.shutdown_token().cancel();
        task.await.expect("pump task");
        tracker.close();
        tracker.wait().await;
    }

    #[test]
    fn watch_retry_tracking_clears_for_removed_or_mode_changed_roots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).expect("create root");
        let mut pump = PumpState::test_default();
        pump.note_watch_retry(root.clone(), RecursiveMode::Recursive);
        let removed = HashMap::new();
        pump.retain_watch_retries(&removed);
        assert!(
            pump.should_attempt_watch(&root, RecursiveMode::Recursive, WatchRetry::RegistryChange),
            "a removed root must not preserve retry suppression"
        );
        pump.note_watch_retry(root.clone(), RecursiveMode::Recursive);

        let mut desired = HashMap::new();
        desired.insert(root.clone(), RecursiveMode::NonRecursive);
        pump.retain_watch_retries(&desired);
        assert!(
            pump.should_attempt_watch(
                &root,
                RecursiveMode::NonRecursive,
                WatchRetry::RegistryChange
            ),
            "a mode change must not preserve retry suppression"
        );
    }

    #[tokio::test]
    async fn reconcile_batches_mixed_delta_into_one_call() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let removed_root = tmp.path().join("removed");
        std::fs::create_dir(&removed_root).expect("create removed root");
        let new_root_a = tmp.path().join("new-a");
        std::fs::create_dir(&new_root_a).expect("create new-a root");
        let new_root_b = tmp.path().join("new-b");
        std::fs::create_dir(&new_root_b).expect("create new-b root");

        register_runtime_corpora(
            &state,
            None,
            &[
                corpus("new-a", new_root_a.to_str().unwrap(), &["**/*.md"]),
                corpus("new-b", new_root_b.to_str().unwrap(), &["**/*.md"]),
            ],
            &cfg,
        )
        .expect("register new corpora");

        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut debouncer =
            build_debouncer(&cfg, &state, wake.clone(), pending.clone()).expect("debouncer");
        debouncer
            .watch(&removed_root, RecursiveMode::Recursive)
            .expect("install removed root natively");
        let hook = std::sync::Arc::new(std::sync::Mutex::new(NativeWatchHook {
            attempts: HashMap::new(),
            failures: HashSet::new(),
            native_restarts: 0,
            batches: Vec::new(),
            registered: HashMap::new(),
            restart_failure: false,
        }));
        let tracker = TaskTracker::new();
        let mut pump = PumpState {
            debouncer: Some(debouncer),
            installed: HashMap::from([(removed_root.clone(), RecursiveMode::Recursive)]),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            native_watch_hook: Some(hook.clone()),
        };
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            hook.lock().expect("hook mutex").native_restarts,
            1,
            "two new roots and one removed root must apply through one native call"
        );
        assert_eq!(
            hook.lock().expect("hook mutex").batches,
            vec![vec![
                RecordedOp::Unwatch(removed_root.clone()),
                RecordedOp::Watch(new_root_a.clone(), RecursiveMode::Recursive),
                RecordedOp::Watch(new_root_b.clone(), RecursiveMode::Recursive),
            ]],
            "unwatch ops must precede watch ops in one batch"
        );
        assert!(!pump.installed.contains_key(&removed_root));
        tracker.close();
        tracker.wait().await;
    }

    #[tokio::test]
    async fn reconcile_without_delta_makes_no_native_call() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let root = tmp.path().join("stable");
        std::fs::create_dir(&root).expect("create stable root");
        register_runtime_corpora(
            &state,
            None,
            &[corpus("stable", root.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register stable corpus");

        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let debouncer =
            build_debouncer(&cfg, &state, wake.clone(), pending.clone()).expect("debouncer");
        let hook = std::sync::Arc::new(std::sync::Mutex::new(NativeWatchHook {
            attempts: HashMap::new(),
            failures: HashSet::new(),
            native_restarts: 0,
            batches: Vec::new(),
            registered: HashMap::new(),
            restart_failure: false,
        }));
        let tracker = TaskTracker::new();
        let mut pump = PumpState {
            debouncer: Some(debouncer),
            installed: HashMap::new(),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            native_watch_hook: Some(hook.clone()),
        };
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(hook.lock().expect("hook mutex").native_restarts, 1);
        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        assert_eq!(
            hook.lock().expect("hook mutex").native_restarts,
            1,
            "an unchanged watch set must make no native call"
        );
        tracker.close();
        tracker.wait().await;
    }

    fn registration_for(state: &DaemonState, watched: &Path) -> registry::RegistrationId {
        for (id, watch_root) in state.watch_registry().snapshot_roots() {
            if watch_root.watched == watched {
                return id;
            }
        }
        panic!("no registration for {}", watched.display());
    }

    #[tokio::test]
    async fn batch_failure_degrades_only_failed_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let root_a = tmp.path().join("root-a");
        let root_b = tmp.path().join("root-b");
        let root_c = tmp.path().join("root-c");
        for root in [&root_a, &root_b, &root_c] {
            std::fs::create_dir(root).expect("create root");
        }
        register_runtime_corpora(
            &state,
            None,
            &[
                corpus("root-a", root_a.to_str().unwrap(), &["**/*.md"]),
                corpus("root-b", root_b.to_str().unwrap(), &["**/*.md"]),
                corpus("root-c", root_c.to_str().unwrap(), &["**/*.md"]),
            ],
            &cfg,
        )
        .expect("register corpora");

        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let debouncer =
            build_debouncer(&cfg, &state, wake.clone(), pending.clone()).expect("debouncer");
        let hook = std::sync::Arc::new(std::sync::Mutex::new(NativeWatchHook {
            attempts: HashMap::new(),
            failures: HashSet::from([root_b.clone()]),
            native_restarts: 0,
            batches: Vec::new(),
            registered: HashMap::new(),
            restart_failure: false,
        }));
        let tracker = TaskTracker::new();
        let mut pump = PumpState {
            debouncer: Some(debouncer),
            installed: HashMap::new(),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            native_watch_hook: Some(hook.clone()),
        };
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        {
            let guard = hook.lock().expect("hook mutex");
            assert_eq!(
                guard.native_restarts, 2,
                "the ops after the failed root must be resubmitted in one more call"
            );
            assert_eq!(
                guard.batches.last().expect("resubmitted batch"),
                &vec![RecordedOp::Watch(root_c.clone(), RecursiveMode::Recursive)]
            );
            assert_eq!(
                guard.registered,
                HashMap::from([
                    (root_a.clone(), RecursiveMode::Recursive),
                    (root_c.clone(), RecursiveMode::Recursive),
                ]),
                "the test seam must mirror applied prefix and successful remainder"
            );
        }
        let registry = state.watch_registry();
        assert_eq!(
            registry.observation(&registration_for(&state, &root_a)),
            Some(registry::Observation::Watched)
        );
        assert_eq!(
            registry.observation(&registration_for(&state, &root_c)),
            Some(registry::Observation::Watched)
        );
        let Some(registry::Observation::Degraded { .. }) =
            registry.observation(&registration_for(&state, &root_b))
        else {
            panic!("the failed root must be degraded");
        };
        assert!(!pump.installed.contains_key(&root_b));

        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            hook.lock().expect("hook mutex").native_restarts,
            2,
            "a failed root must not retry on a registry change"
        );

        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        assert_eq!(hook.lock().expect("hook mutex").native_restarts, 3);
        assert_eq!(
            state
                .watch_registry()
                .observation(&registration_for(&state, &root_b)),
            Some(registry::Observation::Watched)
        );
        tracker.close();
        tracker.wait().await;
    }

    type SharedHook = std::sync::Arc<std::sync::Mutex<NativeWatchHook>>;

    fn hooked_pump(
        cfg: &hallouminate_config::Config,
        state: &DaemonState,
    ) -> (PumpState, SharedHook) {
        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let debouncer = build_debouncer(cfg, state, wake, pending).expect("debouncer");
        let hook = std::sync::Arc::new(std::sync::Mutex::new(NativeWatchHook {
            attempts: HashMap::new(),
            failures: HashSet::new(),
            native_restarts: 0,
            batches: Vec::new(),
            registered: HashMap::new(),
            restart_failure: false,
        }));
        let pump = PumpState {
            debouncer: Some(debouncer),
            installed: HashMap::new(),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            native_watch_hook: Some(hook.clone()),
        };
        (pump, hook)
    }

    fn assert_degraded(state: &DaemonState, id: &registry::RegistrationId, why: &str) {
        let Some(registry::Observation::Degraded { .. }) = state.watch_registry().observation(id)
        else {
            panic!("{why}");
        };
    }

    #[tokio::test]
    async fn batch_stream_restart_failure_retries_every_root_next_tick() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let stable = tmp.path().join("stable");
        let added = tmp.path().join("added");
        for root in [&stable, &added] {
            std::fs::create_dir(root).expect("create root");
        }
        register_runtime_corpora(
            &state,
            None,
            &[corpus("stable", stable.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register stable corpus");
        let (mut pump, hook) = hooked_pump(&cfg, &state);
        let tracker = TaskTracker::new();
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert!(pump.installed.contains_key(&stable));

        register_runtime_corpora(
            &state,
            None,
            &[corpus("added", added.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register added corpus");
        hook.lock().expect("hook mutex").restart_failure = true;
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(hook.lock().expect("hook mutex").native_restarts, 2);
        assert_eq!(
            pump.installed,
            HashMap::from([
                (stable.clone(), RecursiveMode::Recursive),
                (added.clone(), RecursiveMode::Recursive),
            ]),
            "native path updates apply before the stream restart failure"
        );
        assert_eq!(
            hook.lock().expect("hook mutex").registered,
            pump.installed,
            "the test seam must mirror native registrations"
        );
        let stable_id = registration_for(&state, &stable);
        let added_id = registration_for(&state, &added);
        assert_degraded(
            &state,
            &stable_id,
            "a stopped stream must degrade installed roots",
        );
        assert_degraded(&state, &added_id, "a stopped stream must degrade the batch");

        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(hook.lock().expect("hook mutex").native_restarts, 2);

        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        {
            let guard = hook.lock().expect("hook mutex");
            assert_eq!(guard.native_restarts, 3);
            assert_eq!(
                guard.batches.last().expect("retry batch"),
                &vec![
                    RecordedOp::Watch(added.clone(), RecursiveMode::Recursive),
                    RecordedOp::Watch(stable.clone(), RecursiveMode::Recursive),
                ],
                "the tick must re-issue every root in one batch"
            );
        }
        for id in [&stable_id, &added_id] {
            assert_eq!(
                state.watch_registry().observation(id),
                Some(registry::Observation::Watched)
            );
        }
        tracker.close();
        tracker.wait().await;
    }

    #[tokio::test]
    async fn unwatch_only_stream_restart_failure_retries_installed_roots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let stable = tmp.path().join("stable");
        let removed = tmp.path().join("removed");
        for root in [&stable, &removed] {
            std::fs::create_dir(root).expect("create root");
        }
        register_runtime_corpora(
            &state,
            None,
            &[corpus("stable", stable.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register stable corpus");
        let (mut pump, hook) = hooked_pump(&cfg, &state);
        let tracker = TaskTracker::new();
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        pump.debouncer
            .as_mut()
            .expect("debouncer")
            .watch(&removed, RecursiveMode::Recursive)
            .expect("install removed root natively");
        pump.installed
            .insert(removed.clone(), RecursiveMode::Recursive);

        hook.lock().expect("hook mutex").restart_failure = true;
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            hook.lock()
                .expect("hook mutex")
                .batches
                .last()
                .expect("unwatch batch"),
            &vec![RecordedOp::Unwatch(removed.clone())]
        );
        assert_eq!(
            pump.installed,
            HashMap::from([(stable.clone(), RecursiveMode::Recursive)]),
            "the native unwatch applies while surviving registrations remain owned"
        );
        assert_eq!(
            hook.lock().expect("hook mutex").registered,
            pump.installed,
            "the test seam must apply the native unwatch"
        );
        let stable_id = registration_for(&state, &stable);
        assert_degraded(
            &state,
            &stable_id,
            "an unwatch-only batch that stops the stream must degrade installed roots",
        );

        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        assert_eq!(
            hook.lock()
                .expect("hook mutex")
                .batches
                .last()
                .expect("retry batch"),
            &vec![RecordedOp::Watch(stable.clone(), RecursiveMode::Recursive)],
            "the tick must restart the stream by re-issuing installed roots"
        );
        assert_eq!(
            state.watch_registry().observation(&stable_id),
            Some(registry::Observation::Watched)
        );
        tracker.close();
        tracker.wait().await;
    }

    #[tokio::test]
    async fn failed_unwatch_retries_only_on_reconcile_tick() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let stable = tmp.path().join("stable");
        let removed = tmp.path().join("removed");
        for root in [&stable, &removed] {
            std::fs::create_dir(root).expect("create root");
        }
        register_runtime_corpora(
            &state,
            None,
            &[corpus("stable", stable.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register stable corpus");
        let (mut pump, hook) = hooked_pump(&cfg, &state);
        let tracker = TaskTracker::new();
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        pump.debouncer
            .as_mut()
            .expect("debouncer")
            .watch(&removed, RecursiveMode::Recursive)
            .expect("install removed root natively");
        pump.installed
            .insert(removed.clone(), RecursiveMode::Recursive);
        hook.lock()
            .expect("hook mutex")
            .registered
            .insert(removed.clone(), RecursiveMode::Recursive);
        hook.lock()
            .expect("hook mutex")
            .failures
            .insert(removed.clone());

        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            hook.lock().expect("hook mutex").native_restarts,
            2,
            "the first obsolete-root removal must be attempted"
        );
        assert!(
            pump.installed.contains_key(&removed),
            "a failed native unwatch must retain ownership for retry"
        );
        assert!(
            hook.lock()
                .expect("hook mutex")
                .registered
                .contains_key(&removed),
            "the injected failure must leave the native registration in place"
        );

        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            hook.lock().expect("hook mutex").native_restarts,
            2,
            "an unwatch failure must not retry on a registry change"
        );

        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        assert_eq!(hook.lock().expect("hook mutex").native_restarts, 3);
        assert!(!pump.installed.contains_key(&removed));
        assert!(
            !hook
                .lock()
                .expect("hook mutex")
                .registered
                .contains_key(&removed),
            "the tick retry must remove the stale native registration"
        );
        tracker.close();
        tracker.wait().await;
    }

    #[tokio::test]
    async fn mode_change_rewatches_path_in_one_batch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let dir = tmp.path().join("shared");
        std::fs::create_dir(&dir).expect("create shared dir");
        let file = dir.join("CLAUDE.md");
        std::fs::write(&file, "# config\n").expect("write file root");
        register_runtime_corpora(
            &state,
            None,
            &[corpus("file", file.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register file corpus");
        let (mut pump, hook) = hooked_pump(&cfg, &state);
        let tracker = TaskTracker::new();
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(pump.installed.get(&dir), Some(&RecursiveMode::NonRecursive));

        hook.lock()
            .expect("hook mutex")
            .failures
            .insert(dir.clone());
        register_runtime_corpora(
            &state,
            None,
            &[corpus("dir", dir.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register dir corpus");
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        {
            let guard = hook.lock().expect("hook mutex");
            assert_eq!(guard.native_restarts, 3);
            assert_eq!(
                guard.batches.last().expect("failed watch retry"),
                &vec![RecordedOp::Watch(dir.clone(), RecursiveMode::Recursive)]
            );
            assert_eq!(
                guard.registered.get(&dir),
                Some(&RecursiveMode::NonRecursive),
                "both failed operations must preserve the old native mode"
            );
        }
        assert_eq!(pump.installed.get(&dir), Some(&RecursiveMode::NonRecursive));
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(hook.lock().expect("hook mutex").native_restarts, 3);

        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        {
            let guard = hook.lock().expect("hook mutex");
            assert_eq!(guard.native_restarts, 4);
            assert_eq!(
                guard.batches.last().expect("mode retry batch"),
                &vec![
                    RecordedOp::Unwatch(dir.clone()),
                    RecordedOp::Watch(dir.clone(), RecursiveMode::Recursive),
                ]
            );
            assert_eq!(
                guard.registered.get(&dir),
                Some(&RecursiveMode::Recursive),
                "the tick must apply the changed native mode"
            );
        }
        assert_eq!(pump.installed.get(&dir), Some(&RecursiveMode::Recursive));
        tracker.close();
        tracker.wait().await;
    }

    /// Plain (non-symlinked) root: `canonical_watched == watched`, so the key
    /// is the path itself. Guards against the rebuild altering the common case.
    #[test]
    fn delete_file_ref_is_identity_for_plain_root() {
        let owner = watch_root("/srv/wiki", corpus("wiki", "/srv/wiki", &["**/*.md"]), None);
        assert_eq!(
            delete_file_ref(&owner, Path::new("/srv/wiki/topics/spice.md")).as_path(),
            Path::new("/srv/wiki/topics/spice.md"),
            "a non-symlinked root must prune the path unchanged"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn register_runtime_corpora_twice_is_a_no_op_that_does_not_advance_generation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir wiki");
        let corpora = vec![corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.md"])];

        register_runtime_corpora(&state, Some(tmp.path()), &corpora, &cfg).expect("first register");
        let generation_after_first = state.watch_registry().generation();

        register_runtime_corpora(&state, Some(tmp.path()), &corpora, &cfg)
            .expect("second register");

        assert_eq!(
            state.watch_registry().generation(),
            generation_after_first,
            "an unchanged re-registration must short-circuit before touching the registry",
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn file_root_deletion_prunes_the_exact_declared_file_key() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let file = tmp.path().join("CLAUDE.md");
        std::fs::write(&file, "# Config\n\nbody\n").expect("write file root");
        let corpus = corpus("config", file.to_str().unwrap(), &["**/*.md"]);
        let owner = build_watch_root(&corpus, file.to_str().unwrap()).expect("file watch root");
        let event_path = owner
            .canonical_file_root
            .clone()
            .expect("file root keeps the declared file identity");
        let corpus_key = corpus.primary_corpus_key().expect("file corpus key");
        assert_eq!(corpus_key.canonical_root, event_path);
        let roots = vec![owner];
        let mut failures = disabled_coalescer();

        handle_changed_path(&state, &roots, &event_path, &mut failures).await;
        let file_ref = event_path.to_str().expect("UTF-8 file root");
        let indexed = state
            .store()
            .get_file_snapshot(&corpus_key, file_ref)
            .await
            .expect("snapshot query")
            .expect("file root must be indexed under its exact declared key");
        assert_eq!(indexed.corpus_key, corpus_key);

        std::fs::remove_file(&event_path).expect("remove file root");
        handle_changed_path(&state, &roots, &event_path, &mut failures).await;
        assert!(
            state
                .store()
                .get_file_snapshot(&corpus_key, file_ref)
                .await
                .expect("snapshot query after delete")
                .is_none(),
            "file-root deletion must prune the exact declared-file identity",
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overlapping_directory_and_file_roots_choose_and_prune_the_file_root() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let directory = tmp.path().join("config");
        std::fs::create_dir_all(&directory).expect("mkdir config");
        let directory = directory.canonicalize().expect("canonicalize config");
        let file = directory.join("CLAUDE.md");
        std::fs::write(&file, "# Config\n\nbody\n").expect("write file root");

        let directory_corpus = corpus("directory", directory.to_str().unwrap(), &["**/*.md"]);
        let file_corpus = corpus("file", file.to_str().unwrap(), &["**/*.md"]);
        let directory_owner = build_watch_root(&directory_corpus, directory.to_str().unwrap())
            .expect("directory watch root");
        let file_owner =
            build_watch_root(&file_corpus, file.to_str().unwrap()).expect("file watch root");
        let event_path = file_owner
            .canonical_file_root
            .clone()
            .expect("file root keeps the declared file identity");
        let directory_key = directory_corpus
            .primary_corpus_key()
            .expect("directory corpus key");
        let file_key = file_corpus.primary_corpus_key().expect("file corpus key");
        let roots = vec![directory_owner, file_owner];
        let mut failures = disabled_coalescer();

        assert_eq!(
            name_of(owning_corpus(&roots, &event_path)).as_deref(),
            Some("file"),
            "the deepest configured root must win even when its watcher uses the parent directory",
        );
        handle_changed_path(&state, &roots, &event_path, &mut failures).await;
        let file_ref = event_path.to_str().expect("UTF-8 file root");
        let indexed = state
            .store()
            .get_file_snapshot(&file_key, file_ref)
            .await
            .expect("file-root snapshot query")
            .expect("overlapping roots must index under the file-root identity");
        assert_eq!(indexed.corpus_key, file_key);
        assert!(
            state
                .store()
                .get_file_snapshot(&directory_key, file_ref)
                .await
                .expect("directory-root snapshot query")
                .is_none(),
            "configured order must not make the shallower directory own the file",
        );

        std::fs::remove_file(&event_path).expect("remove file root");
        assert_eq!(
            name_of(owning_corpus(&roots, &event_path)).as_deref(),
            Some("file"),
            "the absent file must still resolve to the deepest configured root for pruning",
        );
        handle_changed_path(&state, &roots, &event_path, &mut failures).await;
        assert!(
            state
                .store()
                .get_file_snapshot(&file_key, file_ref)
                .await
                .expect("file-root snapshot query after delete")
                .is_none(),
            "overlapping-root deletion must not leave a stale file-root row",
        );
        assert!(
            state
                .store()
                .get_file_snapshot(&directory_key, file_ref)
                .await
                .expect("directory-root snapshot query after delete")
                .is_none(),
            "overlapping-root deletion must not create or retain a directory-root row",
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn directory_root_deletion_keeps_the_directory_identity() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let root = tmp.path().join("wiki");
        std::fs::create_dir_all(&root).expect("mkdir corpus");
        let root = root.canonicalize().expect("canonicalize corpus");
        let file = root.join("note.md");
        std::fs::write(&file, "# Note\n\nbody\n").expect("write note");
        let corpus = corpus("wiki", root.to_str().unwrap(), &["**/*.md"]);
        let owner =
            build_watch_root(&corpus, root.to_str().unwrap()).expect("directory watch root");
        let corpus_key = corpus.primary_corpus_key().expect("directory corpus key");
        assert_eq!(corpus_key.canonical_root, owner.canonical_watched);
        let roots = vec![owner];
        let mut failures = disabled_coalescer();

        handle_changed_path(&state, &roots, &file, &mut failures).await;
        let file_ref = file.to_str().expect("UTF-8 file");
        assert!(
            state
                .store()
                .get_file_snapshot(&corpus_key, file_ref)
                .await
                .expect("snapshot query")
                .is_some(),
            "directory-root indexing must use the directory identity",
        );

        std::fs::remove_file(&file).expect("remove note");
        handle_changed_path(&state, &roots, &file, &mut failures).await;
        assert!(
            state
                .store()
                .get_file_snapshot(&corpus_key, file_ref)
                .await
                .expect("snapshot query after delete")
                .is_none(),
            "directory-root deletion must keep pruning by directory identity",
        );
    }

    /// ADR-004 regression: delete-only watcher work must keep the idle window
    /// unchanged while the batch guard protects the in-flight prune. Batch
    /// processing still stamps the Internal clock for maintenance-defer.
    #[tokio::test]
    async fn process_change_batch_keeps_idle_after_delete_only_work() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        // Sentinel no stamp can produce: the activity clock stores monotonic
        // seconds since process start, so a fresh stamp is always small.
        state.set_last_activity_secs_for_test(u64::MAX);

        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir corpus");
        let roots = vec![watch_root(
            corpus_dir.to_str().unwrap(),
            corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.md"]),
            None,
        )];
        // Never created on disk: the delete/prune branch does not run
        // inference and must not reset the idle-exit window.
        let deleted = corpus_dir.join("gone.md");

        let mut failures = disabled_coalescer();
        process_change_batch(&state, &roots, vec![deleted], &mut failures).await;
        assert_eq!(
            state.last_activity_secs(),
            u64::MAX,
            "delete-only watcher work must not reset the idle-exit window",
        );
    }

    /// Opens a daemon whose mutation gate always reads `Hard`, with automatic
    /// maintenance enabled so the gate does not downgrade the level.
    async fn open_with_lasting_hard_debt(tmp: &tempfile::TempDir) -> DaemonState {
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        cfg.daemon.debt_cache_ttl_secs = 1;
        cfg.daemon.idle_exit_secs = 0;
        let state = DaemonState::open(cfg, None).await.expect("open");
        state.force_hard_debt_for_tests();
        state
    }

    fn seeded_wiki(tmp: &tempfile::TempDir, files: usize) -> (WatchRoot, Vec<PathBuf>) {
        let wiki = tmp.path().join("wiki");
        std::fs::create_dir_all(&wiki).expect("mkdir wiki");
        let wiki = wiki.canonicalize().expect("canonicalize wiki");
        let mut paths = Vec::new();
        for index in 0..files {
            let path = wiki.join(format!("note-{index}.md"));
            std::fs::write(&path, format!("# Note {index}\n\nbody {index}\n")).expect("seed");
            paths.push(path);
        }
        let corpus = corpus("wiki", wiki.to_str().unwrap(), &["**/*.md"]);
        let root = build_watch_root(&corpus, wiki.to_str().unwrap()).expect("watch root");
        (root, paths)
    }

    fn spawn_pump_with(
        state: &DaemonState,
        root: WatchRoot,
        paths: &[PathBuf],
    ) -> (
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<PendingPaths>>,
        std::sync::Arc<tokio::sync::Notify>,
    ) {
        let mut waiting = PendingPaths::default();
        waiting.extend(paths.iter().cloned());
        let pending = std::sync::Arc::new(std::sync::Mutex::new(waiting));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        wake.notify_one();
        let mut pump = PumpState::test_default();
        pump.roots = vec![root];
        let task = tokio::spawn(run_pump(
            state.clone(),
            pump,
            wake.clone(),
            pending.clone(),
            TaskTracker::new(),
            PumpConfig {
                reconcile_interval: Duration::from_secs(3600),
                failure_reminder: Duration::ZERO,
            },
            state.watch_registry().generation(),
        ));
        (task, pending, wake)
    }

    /// Covers several retries of the pump at its shortest retry interval.
    const PARKED: Duration = Duration::from_millis(2500);

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lasting_hard_debt_parks_changed_paths() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = open_with_lasting_hard_debt(&tmp).await;
        let (root, paths) = seeded_wiki(&tmp, 13);
        let (task, pending, _) = spawn_pump_with(&state, root, &paths);

        tokio::time::sleep(PARKED).await;

        state.shutdown_token().cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("a parked pump must stop promptly")
            .expect("pump task");
        let waiting = pending.lock().expect("pending mutex");
        assert_eq!(waiting.len(), 13, "parked paths must not be dropped");
        assert_eq!(
            waiting.rescan,
            RescanRequest::Nothing,
            "parking must not force a rescan"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parked_paths_are_indexed_after_hard_debt_clears() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = open_with_lasting_hard_debt(&tmp).await;
        let (root, paths) = seeded_wiki(&tmp, 3);
        let key = root.corpus.primary_corpus_key().expect("corpus key");
        let (task, pending, _) = spawn_pump_with(&state, root, &paths);
        tokio::time::sleep(PARKED).await;
        assert_eq!(pending.lock().expect("pending mutex").len(), 3);
        state.clear_forced_hard_debt();
        wait_until_indexed(&state, &key, &paths).await;

        state.shutdown_token().cancel();
        task.await.expect("pump task");
    }

    async fn wait_until_indexed(state: &DaemonState, key: &CorpusKey, paths: &[PathBuf]) {
        tokio::time::timeout(Duration::from_secs(20), async {
            for path in paths {
                let file_ref = path.to_str().expect("UTF-8 path");
                while state
                    .store()
                    .get_file_snapshot(key, file_ref)
                    .await
                    .expect("snapshot query")
                    .is_none()
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        })
        .await
        .expect("every parked path must be indexed once maintenance allows writes");
    }

    async fn wait_for_pending(pending: &std::sync::Mutex<PendingPaths>, empty: bool) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while pending.lock().expect("pending mutex").is_empty() != empty {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pending set must change");
    }

    /// Debt can turn `Hard` after the pump took the paths out of `pending`.
    /// The first group already waits for its lock; the second is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn paths_refused_in_the_middle_of_a_batch_return_to_pending() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = open_with_lasting_hard_debt(&tmp).await;
        state.clear_forced_hard_debt();
        let (root, paths) = seeded_wiki(&tmp, MAX_COMMIT_FILES + 1);
        let key = root.corpus.primary_corpus_key().expect("corpus key");
        let held = state.lock_corpus(std::slice::from_ref(&key)).await;
        let (task, pending, _) = spawn_pump_with(&state, root, &paths);
        wait_for_pending(&pending, true).await;

        state.force_hard_debt_for_tests();
        drop(held);
        wait_for_pending(&pending, false).await;
        state.clear_forced_hard_debt();
        wait_until_indexed(&state, &key, &paths).await;

        state.shutdown_token().cancel();
        task.await.expect("pump task");
    }

    /// A maintenance pass can hold the write lane for a long time although
    /// debt is not `Hard`. The pump waits, and newer changes of a file that is
    /// already in the queue add nothing to it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changes_coalesce_while_a_long_maintenance_pass_blocks_writes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = open_with_lasting_hard_debt(&tmp).await;
        state.clear_forced_hard_debt();
        let (root, paths) = seeded_wiki(&tmp, 3);
        let key = root.corpus.primary_corpus_key().expect("corpus key");
        let lane = state
            .acquire_maintenance_lane(state.shutdown_token())
            .await
            .expect("maintenance lane");
        let (task, pending, wake) = spawn_pump_with(&state, root, &paths);
        wait_for_pending(&pending, true).await;

        {
            let mut pending = pending.lock().expect("pending mutex");
            for _ in 0..100 {
                pending.insert_bounded(paths[0].clone());
            }
            let (waiting, since) = pending.waiting();
            assert_eq!(waiting, 3, "a file that changes again counts once");
            assert!(since.is_some());
        }
        wake.notify_one();
        drop(lane);
        wait_until_indexed(&state, &key, &paths).await;
        wait_for_pending(&pending, true).await;
        state.shutdown_token().cancel();
        task.await.expect("pump task");
    }

    #[test]
    fn waiting_time_runs_from_the_first_change_until_the_queue_is_empty() {
        let mut pending = PendingPaths::default();
        assert_eq!(pending.waiting(), (0, None));

        pending.insert_bounded(PathBuf::from("/w/a.md"));
        pending.insert_bounded(PathBuf::from("/w/b.md"));
        let first_change = pending.since.expect("files wait");
        let (paths, _) = pending.start_batch();
        assert_eq!(
            pending.waiting().0,
            2,
            "files in the batch are not finished"
        );

        pending.finish_batch(paths);
        assert_eq!(pending.waiting().0, 2);
        assert_eq!(
            pending.since,
            Some(first_change),
            "deferred files still wait"
        );

        pending.start_batch();
        pending.finish_batch(Vec::new());
        assert_eq!(pending.waiting(), (0, None));
    }

    #[tokio::test]
    async fn process_change_batch_returns_every_path_it_could_not_admit() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = open_with_lasting_hard_debt(&tmp).await;
        // More than one group, so the refused group, the change that waits for
        // the next group, and the unread events must all come back.
        let (root, mut paths) = seeded_wiki(&tmp, MAX_COMMIT_FILES + 4);
        paths.sort_unstable();
        let mut failures = disabled_coalescer();

        let deferred = process_change_batch(&state, &[root], paths.clone(), &mut failures).await;

        assert_eq!(deferred, paths);
    }

    /// The daemon lock is free soon after shutdown, so a waiting write must
    /// not start then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_ends_the_wait_for_a_busy_write_lane() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = open_without_embeddings(&tmp, "ground").await;
        let (root, mut paths) = seeded_wiki(&tmp, 2);
        paths.sort_unstable();
        let busy = state.write_lane().acquire_owned().await.expect("lane");
        let mut failures = disabled_coalescer();
        let roots = [root];
        let batch = process_change_batch(&state, &roots, paths.clone(), &mut failures);
        tokio::pin!(batch);
        tokio::time::timeout(Duration::from_millis(500), &mut batch)
            .await
            .expect_err("the batch must wait for the lane");

        state.shutdown_token().cancel();
        drop(busy);

        let deferred = tokio::time::timeout(Duration::from_secs(5), batch)
            .await
            .expect("shutdown must end the wait");
        assert_eq!(deferred, paths);
        assert_eq!(state.watcher_counters_snapshot(), (0, 0, 0));
    }

    /// A group holds the write lane while it embeds, so large files must not
    /// pile up in one group.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_groups_are_split_by_bytes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = open_without_embeddings(&tmp, "ground").await;
        let (root, paths) = seeded_wiki(&tmp, 3);
        for (index, path) in paths.iter().enumerate() {
            let line = format!("line {index} of a large page\n\n");
            let repeats = usize::try_from(MAX_COMMIT_BYTES).expect("fits") / line.len();
            std::fs::write(path, line.repeat(repeats * 3 / 5)).expect("write large page");
        }
        let roots = [root];
        let mut events = paths.into_iter();
        let mut carry = None;
        let mut groups = 0;
        while !next_commit_group(&state, &roots, &mut events, &mut carry)
            .await
            .is_empty()
        {
            groups += 1;
        }

        assert_eq!(groups, 3, "two large pages must not share a commit");
    }

    async fn open_without_embeddings(tmp: &tempfile::TempDir, ground: &str) -> DaemonState {
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join(ground).to_string_lossy().into_owned();
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.daemon.idle_exit_secs = 0;
        DaemonState::open(cfg, None).await.expect("open")
    }

    async fn superseded_versions(state: &DaemonState) -> u64 {
        let hallouminate_adapters::LanceDebt { content, files } =
            state.store().debt(Duration::ZERO).await.expect("debt read");
        content.removable_versions
            + content.protected_versions
            + files.removable_versions
            + files.protected_versions
    }

    async fn indexed_hashes(state: &DaemonState, key: &CorpusKey) -> Vec<(String, String)> {
        let mut indexed = Vec::new();
        for snapshot in state.store().list_files(key).await.expect("list files") {
            indexed.push((snapshot.file_ref, snapshot.content_hash));
        }
        indexed.sort();
        indexed
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_drain_creates_a_quarter_of_the_versions_of_single_file_drains() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let (root, paths) = seeded_wiki(&tmp, 50);
        let key = root.corpus.primary_corpus_key().expect("corpus key");
        let roots = [root];
        let mut failures = disabled_coalescer();

        let single = open_without_embeddings(&tmp, "single").await;
        let before = superseded_versions(&single).await;
        for path in &paths {
            handle_changed_path(&single, &roots, path, &mut failures).await;
        }
        let single_versions = superseded_versions(&single).await - before;

        let burst = open_without_embeddings(&tmp, "burst").await;
        let before = superseded_versions(&burst).await;
        process_change_batch(&burst, &roots, paths, &mut failures).await;
        let burst_versions = superseded_versions(&burst).await - before;

        assert!(
            burst_versions * 4 <= single_versions,
            "one drain made {burst_versions} versions; 50 drains made {single_versions}",
        );
        let indexed = indexed_hashes(&burst, &key).await;
        assert_eq!(indexed.len(), 50);
        assert_eq!(indexed, indexed_hashes(&single, &key).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deleted_file_that_was_never_indexed_writes_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = open_without_embeddings(&tmp, "ground").await;
        let (root, paths) = seeded_wiki(&tmp, 20);
        for path in &paths {
            std::fs::remove_file(path).expect("remove page");
        }
        let before = superseded_versions(&state).await;
        let mut failures = disabled_coalescer();

        process_change_batch(&state, &[root], paths, &mut failures).await;

        assert_eq!(superseded_versions(&state).await, before);
    }

    /// A pump with a native watch on each of its corpora, driven by hand.
    struct TickedPump {
        state: DaemonState,
        pump: PumpState,
        hook: std::sync::Arc<std::sync::Mutex<NativeWatchHook>>,
        tracker: TaskTracker,
    }

    impl TickedPump {
        async fn start(
            tmp: &tempfile::TempDir,
            watch: hallouminate_config::WatchConfig,
            directories: &[&Path],
        ) -> Self {
            let mut cfg = hallouminate_config::Config::default();
            cfg.embeddings.enabled = false;
            cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
            cfg.daemon.maintenance_interval_secs = 0;
            cfg.daemon.idle_exit_secs = 0;
            cfg.watch = watch;
            let state = DaemonState::open(cfg.clone(), None).await.expect("open");
            for directory in directories {
                let name = directory.file_name().expect("name").to_string_lossy();
                let configured = corpus(&name, directory.to_str().unwrap(), &["**/*.md"]);
                state.watch_registry().seed_baseline(
                    configured.clone(),
                    state.baseline_arc(),
                    watch_roots_for(&configured),
                );
            }
            let hook = std::sync::Arc::new(std::sync::Mutex::new(NativeWatchHook {
                attempts: HashMap::new(),
                failures: HashSet::new(),
                native_restarts: 0,
                batches: Vec::new(),
                registered: HashMap::new(),
                restart_failure: false,
            }));
            let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
            let wake = std::sync::Arc::new(tokio::sync::Notify::new());
            let mut pump = PumpState::test_default();
            pump.debouncer = build_debouncer(&cfg, &state, wake, pending);
            pump.native_watch_hook = Some(hook.clone());
            let mut ticked = Self {
                state,
                pump,
                hook,
                tracker: TaskTracker::new(),
            };
            ticked.tick();
            ticked.finish_walks().await;
            ticked
        }

        /// Runs one reconcile tick and returns the directories whose walk
        /// it started. A walk cannot run before the test yields.
        fn tick(&mut self) -> Vec<PathBuf> {
            run_reconcile_tick(
                &self.state,
                &mut self.pump,
                &self.tracker,
                &mut ReloadFailureMemo::new(),
            );
            self.unfinished()
        }

        fn unfinished(&self) -> Vec<PathBuf> {
            let registry = self.state.watch_registry();
            let mut directories = Vec::new();
            for (id, root) in registry.snapshot_roots() {
                if registry.catch_up_state(&id) != Some(registry::CatchUpState::Done) {
                    directories.push(root.watched);
                }
            }
            directories.sort();
            directories
        }

        /// Yields instead of sleeping, so a paused clock does not advance.
        async fn finish_walks(&mut self) {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !self.unfinished().is_empty() {
                assert!(std::time::Instant::now() < deadline, "walks did not finish");
                self.pump
                    .reconcile(&self.state, &self.tracker, WatchRetry::RegistryChange);
                tokio::task::yield_now().await;
            }
        }

        fn watch_attempts(&self, directory: &Path) -> usize {
            let hook = self.hook.lock().expect("hook mutex");
            hook.attempts.get(directory).copied().unwrap_or(0)
        }

        fn observation(&self, directory: &Path) -> registry::Observation {
            let registry = self.state.watch_registry();
            for (id, root) in registry.snapshot_roots() {
                if root.watched == directory {
                    return registry.observation(&id).expect("registered");
                }
            }
            panic!("{} has no registration", directory.display());
        }
    }

    fn corpus_directory(tmp: &tempfile::TempDir, name: &str) -> PathBuf {
        let directory = tmp.path().canonicalize().expect("canonical").join(name);
        std::fs::create_dir(&directory).expect("create root");
        directory
    }

    #[tokio::test(start_paused = true)]
    async fn the_full_scan_setting_decides_which_tick_walks_an_unchanged_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let wiki = corpus_directory(&tmp, "wiki");
        let watch = hallouminate_config::WatchConfig {
            reconcile_interval_secs: Some(60),
            full_scan_interval_secs: Some(300),
            ..Default::default()
        };
        let mut ticked = TickedPump::start(&tmp, watch, &[&wiki]).await;

        for minute in 1..=10 {
            tokio::time::advance(Duration::from_secs(60)).await;
            let expected = if minute % 5 == 0 {
                vec![wiki.clone()]
            } else {
                Vec::new()
            };
            assert_eq!(ticked.tick(), expected, "minute {minute}");
            ticked.finish_walks().await;
        }
    }

    /// inotify follows the directory, not its path, so a watch on a root that
    /// was deleted and created again would stay silent.
    #[tokio::test]
    async fn a_replaced_root_gets_a_new_watch_and_a_walk_at_the_next_tick() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let wiki = corpus_directory(&tmp, "wiki");
        let other = corpus_directory(&tmp, "other");
        let mut ticked = TickedPump::start(&tmp, Default::default(), &[&wiki, &other]).await;
        assert_eq!(ticked.tick(), Vec::<PathBuf>::new());
        assert_eq!(ticked.watch_attempts(&wiki), 1);

        std::fs::rename(&wiki, tmp.path().join("old")).expect("move the root away");
        std::fs::create_dir(&wiki).expect("create the root again");

        assert_eq!(ticked.tick(), std::slice::from_ref(&wiki));
        assert_eq!(ticked.watch_attempts(&wiki), 2);
        assert_eq!(ticked.watch_attempts(&other), 1);
        assert_eq!(ticked.observation(&wiki), registry::Observation::Watched);
        ticked.finish_walks().await;
        assert_eq!(ticked.tick(), Vec::<PathBuf>::new());
        assert_eq!(ticked.watch_attempts(&wiki), 2);

        // The directory was gone when the last installation read it.
        ticked.pump.watched_directories.remove(&wiki);
        assert_eq!(ticked.tick(), std::slice::from_ref(&wiki));
        assert_eq!(ticked.watch_attempts(&wiki), 3);
    }

    /// On Linux a new directory can hit the limit of the system after the
    /// watch on its root was installed.
    #[tokio::test]
    async fn a_root_that_hits_the_watch_limit_is_watched_and_walked_at_each_tick() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let wiki = corpus_directory(&tmp, "wiki");
        let other = corpus_directory(&tmp, "other");
        let mut ticked = TickedPump::start(&tmp, Default::default(), &[&wiki, &other]).await;
        let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
        let watched = registry::Observation::Watched;

        report_watch_errors(
            ticked.state.watch_registry(),
            &[limit.add_path(wiki.join("new"))],
        );
        ticked
            .hook
            .lock()
            .expect("hook mutex")
            .failures
            .insert(wiki.clone());
        assert_ne!(ticked.observation(&wiki), watched);
        assert_eq!(ticked.observation(&other), watched);

        // The error may hide other lost changes, so both roots get a walk.
        assert_eq!(ticked.tick(), [other.clone(), wiki.clone()]);
        assert_eq!(ticked.watch_attempts(&wiki), 2);
        assert_ne!(ticked.observation(&wiki), watched, "the limit still holds");
        ticked.finish_walks().await;

        assert_eq!(ticked.tick(), std::slice::from_ref(&wiki));
        assert_eq!(ticked.watch_attempts(&wiki), 3);
        assert_eq!(ticked.watch_attempts(&other), 1);
        assert_eq!(ticked.observation(&wiki), watched);
        ticked.finish_walks().await;
        assert_eq!(ticked.tick(), Vec::<PathBuf>::new());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_unindexable_file_does_not_block_the_rest_of_its_group() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = open_without_embeddings(&tmp, "ground").await;
        let (root, paths) = seeded_wiki(&tmp, 5);
        let key = root.corpus.primary_corpus_key().expect("corpus key");
        // The indexer rejects a file whose mtime is before 1970.
        set_mtime(&paths[2], UNIX_EPOCH - Duration::from_secs(60));
        let mut failures = disabled_coalescer();

        let deferred = process_change_batch(&state, &[root], paths.clone(), &mut failures).await;

        assert_eq!(deferred, Vec::<PathBuf>::new());
        let mut expected = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            if index != 2 {
                expected.push(path.to_string_lossy().into_owned());
            }
        }
        let mut indexed = Vec::new();
        for (file_ref, _) in indexed_hashes(&state, &key).await {
            indexed.push(file_ref);
        }
        assert_eq!(indexed, expected);
        assert_eq!(state.watcher_counters_snapshot(), (0, 4, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_drain_indexes_and_prunes_files_of_two_corpora() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = open_without_embeddings(&tmp, "ground").await;
        let mut roots = Vec::new();
        let mut keys = Vec::new();
        let mut paths = Vec::new();
        for name in ["alpha", "beta"] {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(&dir).expect("mkdir corpus");
            let dir = dir.canonicalize().expect("canonicalize corpus");
            for file in ["gone.md", "kept.md"] {
                std::fs::write(dir.join(file), format!("# {name} {file}\n\nbody\n")).expect("seed");
                paths.push(dir.join(file));
            }
            let corpus = corpus(name, dir.to_str().unwrap(), &["**/*.md"]);
            keys.push(corpus.primary_corpus_key().expect("corpus key"));
            roots.push(build_watch_root(&corpus, dir.to_str().unwrap()).expect("watch root"));
        }
        let mut failures = disabled_coalescer();
        process_change_batch(&state, &roots, paths.clone(), &mut failures).await;
        for key in &keys {
            assert_eq!(indexed_hashes(&state, key).await.len(), 2);
        }

        for key in &keys {
            std::fs::remove_file(key.canonical_root.join("gone.md")).expect("remove");
            std::fs::write(key.canonical_root.join("kept.md"), "# New\n\nnew body\n")
                .expect("rewrite");
        }
        let before = indexed_hashes(&state, &keys[0]).await;
        process_change_batch(&state, &roots, paths, &mut failures).await;
        for key in &keys {
            let indexed = indexed_hashes(&state, key).await;
            assert_eq!(indexed.len(), 1, "the deleted file must leave the index");
            assert!(indexed[0].0.ends_with("kept.md"));
            assert!(
                !before.contains(&indexed[0]),
                "the new text must be indexed"
            );
        }
    }

    /// `watch.catch_up_concurrency` from config must reach admission: with a
    /// limit of two, one admission pass starts two queued roots together.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admission_pass_honors_configured_catch_up_concurrency() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.daemon.idle_exit_secs = 0;
        cfg.watch.catch_up_concurrency = Some(2);
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let mut corpora = Vec::new();
        for name in ["alpha", "beta", "gamma"] {
            let root = tmp.path().join(name);
            std::fs::create_dir_all(&root).expect("mkdir root");
            // Without work to write, a pass ends without the write lane, and
            // the freed slot can admit the third root.
            std::fs::write(root.join("page.md"), "# Page\n\nbody\n").expect("write page");
            let root = root.canonicalize().expect("canonicalize root");
            corpora.push(corpus(name, root.to_str().unwrap(), &["**/*.md"]));
        }
        register_runtime_corpora(&state, None, &corpora, &cfg).expect("register corpora");

        let tracker = TaskTracker::new();
        let _write_lane = state
            .acquire_write_lane()
            .await
            .expect("hold the write lane so admitted passes stay in flight");
        PumpState::admit_next_catch_up(state.watch_registry(), &state, &tracker);

        let mut in_flight = 0;
        let mut queued = 0;
        for (id, _) in state.watch_registry().snapshot_roots() {
            match state.watch_registry().catch_up_state(&id) {
                Some(registry::CatchUpState::InFlight) => in_flight += 1,
                Some(registry::CatchUpState::Queued) => queued += 1,
                Some(registry::CatchUpState::NotStarted)
                | Some(registry::CatchUpState::Done)
                | None => {}
            }
        }
        assert_eq!(in_flight, 2, "a limit of two admits two roots at once");
        assert_eq!(queued, 1, "the third root waits for a slot");
    }

    /// Drives `pump` twice against `state`, asserting one catch-up pass is
    /// admitted for `id` and a second immediate reconcile does not admit a
    /// duplicate while that pass is still in flight.
    fn assert_admits_one_pass(
        state: &DaemonState,
        pump: &mut PumpState,
        tracker: &TaskTracker,
        id: &RegistrationId,
        message: &str,
    ) {
        pump.reconcile(state, tracker, WatchRetry::RegistryChange);
        assert_eq!(
            state.watch_registry().catch_up_state(id),
            Some(registry::CatchUpState::InFlight),
            "{message}",
        );
        pump.reconcile(state, tracker, WatchRetry::RegistryChange);
        assert_eq!(
            state.watch_registry().catch_up_state(id),
            Some(registry::CatchUpState::InFlight),
            "an immediate reconcile must not admit a duplicate pass",
        );
    }

    /// Regression for the "accepts registrations with zero baseline
    /// corpora" requirement: a `Config` with no `[[corpus]]` and no
    /// `[[repository]]` entries still starts the live watcher service
    /// instead of returning `None`, so runtime-discovered corpora can
    /// register later.
    #[tokio::test]
    async fn spawn_corpus_watcher_starts_with_zero_baseline_corpora() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");

        let handle = spawn_corpus_watcher(&state);

        assert!(
            handle.is_some(),
            "the watcher service must start even with no baseline corpora, \
             so runtime-discovered corpora can register later"
        );
    }

    /// A missing notify debouncer must leave reconciliation available. The
    /// first pass indexes the registration, an immediate second pass does not
    /// admit a duplicate while that pass is active, and a later reconciliation
    /// indexes a changed file as the degraded correctness backstop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconcile_without_debouncer_indexes_without_hot_retry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.daemon.idle_exit_secs = 0;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let root = tmp.path().join("wiki");
        std::fs::create_dir_all(&root).expect("mkdir wiki");
        let root = root.canonicalize().expect("canonicalize wiki");
        let file = root.join("note.md");
        std::fs::write(&file, "# First\n\nbody\n").expect("write initial note");
        let live_corpus = corpus("wiki", root.to_str().unwrap(), &["**/*.md"]);
        let key = live_corpus.primary_corpus_key().expect("corpus key");
        register_runtime_corpora(&state, None, &[live_corpus], &cfg)
            .expect("register runtime corpus");
        let (id, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .next()
            .expect("runtime registration root");

        let tracker = TaskTracker::new();
        let mut pump = PumpState {
            debouncer: None,
            installed: HashMap::new(),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            #[cfg(test)]
            native_watch_hook: None,
        };
        let first_permit = state
            .acquire_write_lane()
            .await
            .expect("acquire sole write-lane permit");
        assert_admits_one_pass(
            &state,
            &mut pump,
            &tracker,
            &id,
            "the unavailable debouncer must still admit one catch-up pass",
        );
        drop(first_permit);
        crate::test_support::wait_until(
            Duration::from_secs(5),
            "initial degraded catch-up must complete",
            || async {
                state.watch_registry().catch_up_state(&id) == Some(registry::CatchUpState::Done)
            },
        )
        .await;
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            state.watch_registry().catch_up_state(&id),
            Some(registry::CatchUpState::Done),
            "an immediate reconcile after completion must not queue a retry",
        );
        let file_ref = file.to_str().unwrap();
        let first_hash = state
            .store()
            .get_file_snapshot(&key, file_ref)
            .await
            .expect("initial snapshot query")
            .expect("degraded reconciliation must index the initial file")
            .content_hash;

        std::fs::write(&file, "# Second\n\nchanged\n").expect("write changed note");
        set_mtime(&file, std::time::SystemTime::now() + Duration::from_secs(1));
        let second_permit = state
            .acquire_write_lane()
            .await
            .expect("reacquire sole write-lane permit");
        state.watch_registry().mark_reconcile_due_all();
        assert_admits_one_pass(
            &state,
            &mut pump,
            &tracker,
            &id,
            "a later reconciliation must admit changed work",
        );
        drop(second_permit);
        crate::test_support::wait_until(
            Duration::from_secs(5),
            "later degraded catch-up must complete",
            || async {
                state.watch_registry().catch_up_state(&id) == Some(registry::CatchUpState::Done)
            },
        )
        .await;
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            state.watch_registry().catch_up_state(&id),
            Some(registry::CatchUpState::Done),
            "an immediate reconcile after completion must not queue a retry",
        );
        let second_snapshot = state
            .store()
            .get_file_snapshot(&key, file_ref)
            .await
            .expect("changed snapshot query")
            .expect("later reconciliation must retain the changed file");
        assert_ne!(
            second_snapshot.content_hash, first_hash,
            "later reconciliation must index changed content without notify",
        );
        assert!(
            matches!(
                state.watch_registry().observation(&id),
                Some(registry::Observation::Degraded { .. })
            ),
            "the registration must retain its degraded observation",
        );

        tracker.close();
        tracker.wait().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn suppressed_watch_retry_degrades_new_shared_root_registration() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.daemon.idle_exit_secs = 0;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let root = tmp.path().join("wiki");
        std::fs::create_dir_all(&root).expect("mkdir wiki");
        let root = root.canonicalize().expect("canonicalize wiki");
        let hook = std::sync::Arc::new(std::sync::Mutex::new(NativeWatchHook {
            attempts: HashMap::new(),
            failures: HashSet::from([root.clone()]),
            native_restarts: 0,
            batches: Vec::new(),
            registered: HashMap::new(),
            restart_failure: false,
        }));
        let live = corpus("live", root.to_str().unwrap(), &["**/*.md"]);
        register_runtime_corpora(&state, None, &[live], &cfg).expect("register live corpus");
        let (id, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .next()
            .expect("live registration root");
        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let debouncer = build_debouncer(&cfg, &state, wake, pending).expect("debouncer");
        let tracker = TaskTracker::new();
        let mut pump = PumpState {
            debouncer: Some(debouncer),
            installed: HashMap::new(),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            native_watch_hook: Some(hook.clone()),
        };
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            hook.lock().expect("hook mutex").attempts.get(&root),
            Some(&1)
        );
        let Some(registry::Observation::Degraded { error, retrying }) =
            state.watch_registry().observation(&id)
        else {
            panic!("failed install must be degraded");
        };
        assert_eq!(error, "injected native watch failure");
        assert!(retrying);

        let shared = corpus("shared", root.to_str().unwrap(), &["**/*.md"]);
        let shared_id = RegistrationId {
            source: registry::ConfigSource::Baseline,
            corpus_key: shared.primary_corpus_key().expect("shared corpus key"),
        };
        register_runtime_corpora(&state, None, &[shared], &cfg).expect("register shared corpus");
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            hook.lock().expect("hook mutex").attempts.get(&root),
            Some(&1),
            "a registry change must not retry a failed native install"
        );
        assert_eq!(
            state.watch_registry().observation(&shared_id),
            Some(registry::Observation::Degraded {
                error: "injected native watch failure".to_owned(),
                retrying: true,
            })
        );

        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        assert_eq!(
            hook.lock().expect("hook mutex").attempts.get(&root),
            Some(&2),
            "a reconcile tick retries the failed native install"
        );
        assert_eq!(
            state.watch_registry().observation(&id),
            Some(registry::Observation::Watched)
        );
        assert_eq!(
            state.watch_registry().observation(&shared_id),
            Some(registry::Observation::Watched)
        );
        tracker.close();
        tracker.wait().await;
    }

    /// Split out of `reconcile_without_debouncer_indexes_without_hot_retry`:
    /// a later corpus registered at the same watch root while degraded must
    /// itself report a degraded observation, not silently inherit the first
    /// registration's status.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconcile_without_debouncer_degrades_a_later_shared_root_registration() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.daemon.idle_exit_secs = 0;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let root = tmp.path().join("wiki");
        std::fs::create_dir_all(&root).expect("mkdir wiki");
        let root = root.canonicalize().expect("canonicalize wiki");
        std::fs::write(root.join("note.md"), "# First\n\nbody\n").expect("write initial note");
        let live_corpus = corpus("wiki", root.to_str().unwrap(), &["**/*.md"]);
        register_runtime_corpora(&state, None, &[live_corpus], &cfg)
            .expect("register runtime corpus");
        let (id, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .next()
            .expect("runtime registration root");

        let tracker = TaskTracker::new();
        let mut pump = PumpState {
            debouncer: None,
            installed: HashMap::new(),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            #[cfg(test)]
            native_watch_hook: None,
        };
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        crate::test_support::wait_until(
            Duration::from_secs(5),
            "initial degraded catch-up must complete",
            || async {
                state.watch_registry().catch_up_state(&id) == Some(registry::CatchUpState::Done)
            },
        )
        .await;

        let shared = corpus("shared", root.to_str().unwrap(), &["**/*.md"]);
        let shared_id = RegistrationId {
            source: registry::ConfigSource::Baseline,
            corpus_key: shared.primary_corpus_key().expect("shared corpus key"),
        };
        register_runtime_corpora(&state, None, &[shared], &cfg)
            .expect("register later corpus at the same root");
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        let Some(registry::Observation::Degraded { .. }) =
            state.watch_registry().observation(&shared_id)
        else {
            panic!("a later shared-root registration must report the unavailable watcher");
        };
        tracker.close();
        tracker.wait().await;
    }

    /// Regression test for finding 1: `spawn_corpus_watcher_with` must return
    /// a live pump even when the debouncer factory fails, and that pump must
    /// still catch up a registration via `reconcile`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_corpus_watcher_with_a_failing_debouncer_still_catches_up_via_reconcile() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.daemon.idle_exit_secs = 0;
        cfg.watch.reconcile_interval_secs = Some(3600);
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let root = tmp.path().join("wiki");
        std::fs::create_dir_all(&root).expect("mkdir wiki");
        let root = root.canonicalize().expect("canonicalize wiki");
        std::fs::write(root.join("note.md"), "# First\n\nbody\n").expect("write initial note");
        let live_corpus = corpus("wiki", root.to_str().unwrap(), &["**/*.md"]);
        let key = live_corpus.primary_corpus_key().expect("corpus key");

        let handle = spawn_corpus_watcher_with(&state, |_, _, _, _| None)
            .expect("degraded watcher must still start a pump");

        register_runtime_corpora(&state, None, &[live_corpus], &cfg)
            .expect("register runtime corpus");
        let (id, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .next()
            .expect("runtime registration root");

        crate::test_support::wait_until(Duration::from_secs(5), "catch-up done", || async {
            state.watch_registry().catch_up_state(&id) == Some(registry::CatchUpState::Done)
        })
        .await;

        let file_ref = root.join("note.md").to_str().unwrap().to_string();
        assert!(
            state
                .store()
                .get_file_snapshot(&key, &file_ref)
                .await
                .expect("snapshot query")
                .is_some(),
            "degraded pump must index the registration through run_pump/reconcile",
        );
        assert!(
            !handle.is_finished(),
            "the degraded pump task must remain alive after indexing"
        );

        handle.abort().await;
    }

    /// Regression test for finding 2: a registration whose resolved config
    /// overrides `storage.ground_dir` must have its catch-up pass write into
    /// the store resolved from *that* config, not the baseline store.
    #[tokio::test]
    async fn catch_up_writes_into_the_registered_config_store_not_the_baseline() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("wiki");
        std::fs::create_dir_all(&root).expect("mkdir wiki");
        std::fs::write(root.join("a.md"), "# A\n\nbody\n").expect("write a.md");
        let baseline_ground = tmp.path().join("baseline-ground");
        let repo_ground = tmp.path().join("repo-ground");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = baseline_ground.to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let mut resolved_cfg = state.baseline().clone();
        resolved_cfg.storage.ground_dir = repo_ground.to_string_lossy().into_owned();

        let live_corpus = corpus("wiki", root.to_str().unwrap(), &["**/*.md"]);
        let key = live_corpus.primary_corpus_key().expect("corpus key");
        register_runtime_corpora(&state, None, &[live_corpus], &resolved_cfg)
            .expect("register runtime corpus with the resolved config");
        let (id, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .next()
            .expect("runtime registration root");

        let tracker = TaskTracker::new();
        let mut pump = PumpState {
            debouncer: None,
            installed: HashMap::new(),
            roots: Vec::new(),
            degraded_backend: HashSet::new(),
            watch_retries: HashMap::new(),
            unwatch_retries: HashMap::new(),
            watched_directories: HashMap::new(),
            missing: HashSet::new(),
            #[cfg(test)]
            native_watch_hook: None,
        };
        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);

        crate::test_support::wait_until(
            Duration::from_secs(5),
            "catch-up into the resolved config's store",
            || async {
                state.watch_registry().catch_up_state(&id) == Some(registry::CatchUpState::Done)
            },
        )
        .await;

        let repo_res = state
            .resources_for(&resolved_cfg)
            .await
            .expect("repo-layer resources");
        let repo_files = repo_res
            .store
            .list_files(&key)
            .await
            .expect("list repo files");
        assert!(
            !repo_files.is_empty(),
            "catch-up must write into the store resolved from the registered config",
        );
        let baseline_files = state
            .store()
            .list_files(&key)
            .await
            .expect("list baseline files");
        assert!(
            baseline_files.is_empty(),
            "catch-up must not write into the baseline store when the registered config overrides storage",
        );

        tracker.close();
        tracker.wait().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handle_changed_path_records_watcher_reindex_counters() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");

        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir corpus");
        let corpus_dir = corpus_dir.canonicalize().expect("canonicalize corpus dir");
        let note = corpus_dir.join("note.md");
        std::fs::write(&note, "# Note\n\nbody\n").expect("write note");

        let roots = vec![watch_root(
            corpus_dir.to_str().unwrap(),
            corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.md"]),
            None,
        )];
        let mut failures = disabled_coalescer();

        handle_changed_path(&state, &roots, &note, &mut failures).await;
        assert_eq!(
            state.watcher_counters_snapshot(),
            (0, 1, 0),
            "first reindex of a new file must count as a real (non-noop) reindex",
        );

        // Same file, unchanged content and mtime: the stage-1 mtime gate
        // (ADR daemon-rework-003) sheds the event before any read — a skip,
        // not a reindex, so no counter moves.
        handle_changed_path(&state, &roots, &note, &mut failures).await;
        assert_eq!(
            state.watcher_counters_snapshot(),
            (0, 1, 0),
            "an event whose mtime matches the stored snapshot must be skipped, \
             not counted as a reindex",
        );

        // mtime moved but content did not: the gate lets it through and the
        // indexer takes the hash fast path, upserting nothing — a noop
        // reindex.
        let bumped = std::fs::metadata(&note)
            .expect("stat note")
            .modified()
            .expect("note mtime")
            + Duration::from_millis(10);
        set_mtime(&note, bumped);
        handle_changed_path(&state, &roots, &note, &mut failures).await;
        assert_eq!(
            state.watcher_counters_snapshot(),
            (0, 2, 1),
            "reindexing unchanged content must count as a noop reindex",
        );
    }

    /// Two registrations can share one `WatchRoot` (e.g. a repo-layer
    /// registration overlapping the baseline's root). One direct reindex
    /// covers both, and a failed one queues a walk of both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_direct_reindex_queues_a_walk_only_when_it_fails() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir corpus");
        let corpus_dir = corpus_dir.canonicalize().expect("canonicalize corpus dir");
        let note = corpus_dir.join("note.md");
        std::fs::write(
            &note,
            "# Note

body
",
        )
        .expect("write note");

        let corpus_cfg = corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.md"]);
        let roots = vec![watch_root(
            corpus_dir.to_str().unwrap(),
            corpus_cfg.clone(),
            None,
        )];
        let shared_cfg = std::sync::Arc::new(cfg);

        state.watch_registry().register(
            registry::ConfigSource::Baseline,
            corpus_cfg.clone(),
            shared_cfg.clone(),
            roots.clone(),
        );
        state.watch_registry().register(
            registry::ConfigSource::RepoLayer(corpus_dir.clone()),
            corpus_cfg,
            shared_cfg,
            roots.clone(),
        );

        let corpus_key = CorpusKey {
            name: "wiki".to_string(),
            canonical_root: corpus_dir.clone(),
        };
        let ids = [
            RegistrationId {
                source: registry::ConfigSource::Baseline,
                corpus_key: corpus_key.clone(),
            },
            RegistrationId {
                source: registry::ConfigSource::RepoLayer(corpus_dir.clone()),
                corpus_key,
            },
        ];

        let mut failures = disabled_coalescer();
        handle_changed_path(&state, &roots, &note, &mut failures).await;
        for id in &ids {
            assert_eq!(
                state.watch_registry().pending(id),
                Some(registry::PendingWork::Idle),
                "the reindex covered {id:?}, so no walk may follow"
            );
        }

        #[cfg(unix)]
        {
            let link = corpus_dir.join("link.md");
            std::os::unix::fs::symlink(&note, &link).expect("create link");
            handle_changed_path(&state, &roots, &link, &mut failures).await;
            for id in &ids {
                assert_eq!(
                    state.watch_registry().pending(id),
                    Some(registry::PendingWork::Paths(HashSet::from([link.clone()]))),
                    "a walk must follow the refused read for {id:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn resolve_registration_config_prefers_baseline_over_arbitrary_hashmap_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");

        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir corpus");
        let corpus_dir = corpus_dir.canonicalize().expect("canonicalize corpus dir");

        let baseline_corpus = corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.md"]);
        let repo_corpus = corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.txt"]);
        let roots = vec![watch_root(
            corpus_dir.to_str().unwrap(),
            baseline_corpus.clone(),
            None,
        )];
        let shared_cfg = std::sync::Arc::new(cfg);

        state.watch_registry().register(
            registry::ConfigSource::Baseline,
            baseline_corpus.clone(),
            shared_cfg.clone(),
            roots.clone(),
        );
        state.watch_registry().register(
            registry::ConfigSource::RepoLayer(corpus_dir.clone()),
            repo_corpus,
            shared_cfg,
            roots.clone(),
        );

        let corpus_key = CorpusKey {
            name: "wiki".to_string(),
            canonical_root: corpus_dir.clone(),
        };
        let baseline_id = RegistrationId {
            source: registry::ConfigSource::Baseline,
            corpus_key: corpus_key.clone(),
        };
        let repo_id = RegistrationId {
            source: registry::ConfigSource::RepoLayer(corpus_dir.clone()),
            corpus_key,
        };

        let (resolved_corpus, _resolved_cfg) =
            resolve_registration_config(&state, &roots[0], &[repo_id, baseline_id]);

        assert_eq!(
            resolved_corpus.globs, baseline_corpus.globs,
            "matches must be sorted deterministically so the Baseline registration wins \
             regardless of HashMap iteration order"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reindexes_without_a_content_change_are_counted_as_noops() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");

        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir corpus");
        let corpus_dir = corpus_dir.canonicalize().expect("canonicalize corpus dir");
        let note = corpus_dir.join("note.md");
        std::fs::write(&note, "# Note\n\nbody\n").expect("write note");

        let roots = vec![watch_root(
            corpus_dir.to_str().unwrap(),
            corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.md"]),
            None,
        )];
        let mut failures = disabled_coalescer();
        // A noop reindex = mtime moved (passes the stage-1 gate) but content
        // unchanged (indexer hash fast path upserts nothing).
        let bump_mtime = |path: &Path| {
            let bumped = std::fs::metadata(path)
                .expect("stat")
                .modified()
                .expect("mtime")
                + Duration::from_millis(10);
            set_mtime(path, bumped);
        };

        handle_changed_path(&state, &roots, &note, &mut failures).await;
        for _ in 0..2 {
            bump_mtime(&note);
            handle_changed_path(&state, &roots, &note, &mut failures).await;
        }
        std::fs::write(&note, "# Note\n\nrewritten body\n").expect("rewrite note");
        bump_mtime(&note);
        handle_changed_path(&state, &roots, &note, &mut failures).await;

        assert_eq!(
            state.watcher_counters_snapshot(),
            (0, 4, 2),
            "2 real + 2 noop reindexes must be counted (events stay 0: driven \
             directly, not through the pump)",
        );
    }

    /// Acceptance (ADR daemon-rework-003 stage 1): WHEN a watched file emits
    /// an event but its mtime equals the stored snapshot, the watcher SHALL
    /// NOT read the file's content. Encoded by rewriting the content *behind*
    /// a restored mtime: only a content read could notice the rewrite, so a
    /// gate regression reaches the indexer's same-mtime hash check, reindexes
    /// the new content, and fails both assertions below.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unchanged_mtime_event_skips_without_reading_content() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");

        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir corpus");
        let corpus_dir = corpus_dir.canonicalize().expect("canonicalize corpus dir");
        let note = corpus_dir.join("note.md");
        std::fs::write(&note, "# Note\n\nbody\n").expect("write note");
        let indexed_mtime = std::fs::metadata(&note)
            .expect("stat note")
            .modified()
            .expect("note mtime");

        let roots = vec![watch_root(
            corpus_dir.to_str().unwrap(),
            corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.md"]),
            None,
        )];
        let corpus_key = roots[0]
            .corpus
            .primary_corpus_key()
            .expect("wiki corpus key");
        let mut failures = disabled_coalescer();
        handle_changed_path(&state, &roots, &note, &mut failures).await;

        let file_ref = canonicalize_or_passthrough(&note)
            .as_path()
            .to_str()
            .unwrap()
            .to_string();
        let indexed = state
            .store()
            .get_file_snapshot(&corpus_key, &file_ref)
            .await
            .expect("snapshot query")
            .expect("initial index must store a snapshot");

        // Rewrite the content, then put the mtime back: from the outside the
        // file looks untouched, and only a content read could tell otherwise.
        std::fs::write(&note, "# Note\n\nrewritten body the gate must not see\n")
            .expect("rewrite note");
        set_mtime(&note, indexed_mtime);

        handle_changed_path(&state, &roots, &note, &mut failures).await;

        assert_eq!(
            state.watcher_counters_snapshot(),
            (0, 1, 0),
            "the skip must not count as a reindex",
        );
        let after = state
            .store()
            .get_file_snapshot(&corpus_key, &file_ref)
            .await
            .expect("snapshot query")
            .expect("snapshot must survive the skip");
        assert_eq!(
            after.content_hash, indexed.content_hash,
            "unchanged mtime must skip without reading content — the stored \
             hash still describes the pre-rewrite content",
        );
    }

    /// Security regression: the watcher must read a changed file's content
    /// through a **no-follow** filesystem resolution, so a corpus contributor
    /// cannot make the daemon index — and later serve back through Ground —
    /// content from **outside** the corpus root by pointing an in-corpus path
    /// at an external file via a symlink.
    ///
    /// The fix collapses validation and content-read into one atomic no-follow
    /// read (`sandbox::read_no_follow_with_mtime`) instead of a symlink *check*
    /// followed by a separate ambient re-read of the same path — the gap a
    /// symlink swapped in between the two could race (TOCTOU). This test guards
    /// the resulting property: a symlinked leaf whose target lives outside the
    /// watched root is rejected, and the outside content never reaches the
    /// store. A regression to an ambient read (which follows symlinks) would
    /// index the secret and fail the final assertion.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_never_indexes_content_through_a_symlink_out_of_root() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");

        // A real in-root corpus with one genuine markdown file. Canonicalize
        // the root so the event path matches `canonical_watched` (tempdirs can
        // symlink an ancestor, e.g. macOS /var → /private/var).
        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir corpus");
        let corpus_dir = corpus_dir.canonicalize().expect("canonicalize corpus dir");
        let note = corpus_dir.join("note.md");
        std::fs::write(&note, "# In-corpus\n\nbenign in-corpus content\n").expect("write note");

        let roots = vec![watch_root(
            corpus_dir.to_str().unwrap(),
            corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.md"]),
            None,
        )];
        let corpus_key = roots[0]
            .corpus
            .primary_corpus_key()
            .expect("wiki corpus key");
        let file_ref = canonicalize_or_passthrough(&note)
            .as_path()
            .to_str()
            .unwrap()
            .to_string();

        // Baseline: the real file indexes and lands a snapshot row.
        let mut failures = disabled_coalescer();
        handle_changed_path(&state, &roots, &note, &mut failures).await;
        let good = state
            .store()
            .get_file_snapshot(&corpus_key, &file_ref)
            .await
            .expect("snapshot query")
            .expect("a real in-root file must be indexed");

        // Attack: replace the leaf with a symlink to a secret file OUTSIDE the
        // watched root, then trigger a reindex of the same in-corpus path.
        let secret_dir = tmp.path().join("outside");
        std::fs::create_dir_all(&secret_dir).expect("mkdir outside");
        let secret = secret_dir.join("secret.md");
        std::fs::write(&secret, "# Secret\n\nSECRET_OUTSIDE_CONTENT\n").expect("write secret");
        std::fs::remove_file(&note).expect("rm note");
        std::os::unix::fs::symlink(&secret, &note).expect("symlink note -> secret");

        handle_changed_path(&state, &roots, &note, &mut failures).await;

        // The reindex through the symlink must have been rejected. Vulnerable
        // code would `canonicalize` the in-corpus path (following the symlink)
        // and index the outside content under the *resolved* key — so assert
        // the secret's own canonical path has no snapshot row anywhere in the
        // corpus. (Checking only the note's key would miss this: the follow
        // indexes under the target's key, not the link's.)
        let secret_ref = canonicalize_or_passthrough(&secret)
            .as_path()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            state
                .store()
                .get_file_snapshot(&corpus_key, &secret_ref)
                .await
                .expect("snapshot query")
                .is_none(),
            "the outside secret file's content must never be indexed — the \
             watcher must not follow an in-corpus symlink to a target outside \
             the watched root",
        );

        // And the in-corpus key must still hold the real file's content,
        // untouched by the rejected reindex.
        let after = state
            .store()
            .get_file_snapshot(&corpus_key, &file_ref)
            .await
            .expect("snapshot query")
            .expect("the snapshot must survive a rejected symlink reindex");
        assert_eq!(
            after.content_hash, good.content_hash,
            "the store must still hold the real in-corpus file's content, never \
             the outside secret's",
        );
    }

    #[test]
    fn record_pending_bounds_unique_paths_and_rescans_the_dropped_directory() {
        let pending: std::sync::Mutex<PendingPaths> =
            std::sync::Mutex::new(PendingPaths::default());
        let events: Vec<_> = (0..=MAX_PENDING_PATHS)
            .map(|index| {
                notify_debouncer_full::DebouncedEvent::new(
                    notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
                        .add_path(PathBuf::from(format!("/srv/wiki/{index}.md"))),
                    std::time::Instant::now(),
                )
            })
            .collect();

        record_pending(&pending, &events);

        {
            let pending = pending.lock().expect("pending mutex");
            assert_eq!(pending.paths.len(), MAX_PENDING_PATHS);
            assert_eq!(
                pending.rescan,
                RescanRequest::Below(HashSet::from([PathBuf::from("/srv/wiki")]))
            );
        }
        let other = std::sync::Mutex::new(PendingPaths::default());
        assert_eq!(
            other.lock().expect("other pending mutex").rescan,
            RescanRequest::Nothing
        );
    }

    /// Every rescan request in one debounce window must reach the pump. The
    /// debouncer alone keeps only the last one, and drops the queued events of
    /// a directory that is removed.
    #[test]
    fn every_rescan_request_survives_the_debouncer() {
        /// Reports two lost directories and the removal of one of them as soon
        /// as it exists.
        struct LossyWatcher;
        impl notify::Watcher for LossyWatcher {
            fn new<F: notify::EventHandler>(
                mut handler: F,
                _config: notify::Config,
            ) -> notify::Result<Self> {
                for directory in ["/srv/a", "/srv/b"] {
                    handler.handle_event(Ok(notify::Event::new(notify::EventKind::Other)
                        .set_flag(notify::event::Flag::Rescan)
                        .add_path(PathBuf::from(directory))));
                }
                handler.handle_event(Ok(notify::Event::new(notify::EventKind::Remove(
                    notify::event::RemoveKind::Folder,
                ))
                .add_path(PathBuf::from("/srv/a"))));
                Ok(Self)
            }
            fn watch(&mut self, _path: &Path, _mode: RecursiveMode) -> notify::Result<()> {
                Ok(())
            }
            fn unwatch(&mut self, _path: &Path) -> notify::Result<()> {
                Ok(())
            }
            fn kind() -> notify::WatcherKind {
                notify::WatcherKind::NullWatcher
            }
        }

        let (sender, receiver) = std::sync::mpsc::channel();
        let _debouncer = new_debouncer_opt::<_, native::NativeWatcher<LossyWatcher>, _>(
            DebouncerConfig::default().with_timeout(Duration::from_millis(20)),
            sender,
            NoCache,
        )
        .expect("build debouncer");
        let pending = std::sync::Mutex::new(PendingPaths::default());
        let expected = RescanRequest::Below(HashSet::from([
            PathBuf::from("/srv/a"),
            PathBuf::from("/srv/b"),
        ]));
        while pending.lock().expect("pending mutex").rescan != expected {
            let events = receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("a rescan request was lost")
                .expect("no backend error");
            record_pending(&pending, &events);
        }
        assert_eq!(
            pending.lock().expect("pending mutex").paths,
            HashSet::from([PathBuf::from("/srv/a")]),
            "only the removal is a changed path"
        );
    }

    #[test]
    fn a_rescan_request_without_a_path_affects_every_root() {
        let pending = std::sync::Mutex::new(PendingPaths::default());
        let request = native::queueable_rescan(
            notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan),
        );
        record_pending(
            &pending,
            &[notify_debouncer_full::DebouncedEvent::new(
                request,
                std::time::Instant::now(),
            )],
        );
        assert_eq!(
            pending.lock().expect("pending mutex").rescan,
            RescanRequest::Everything
        );
    }

    #[test]
    fn a_rescan_walks_each_affected_root_once_and_no_other() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let registry = WatchRegistry::new();
        let cfg = std::sync::Arc::new(hallouminate_config::Config::default());
        for name in ["a", "b"] {
            std::fs::create_dir(base.join(name)).expect("create root");
        }
        std::fs::create_dir(base.join("c")).expect("create file parent");
        std::fs::write(base.join("c/only.md"), "# Only\n").expect("write file root");
        for (name, path) in [("a", "a"), ("b", "b"), ("file", "c/only.md")] {
            let configured = corpus(name, base.join(path).to_str().unwrap(), &["**/*.md"]);
            let roots = watch_roots_for(&configured);
            registry.seed_baseline(configured, cfg.clone(), roots);
        }
        let walks = |directory: &str| {
            let request = RescanRequest::Below(HashSet::from([base.join(directory)]));
            let mut names = Vec::new();
            if queue_rescans(&registry, &request) {
                while let Some(id) = registry.begin_next_catch_up(1) {
                    names.push(id.corpus_key.name.clone());
                    registry.finish_catch_up(&id, Ok(()));
                }
            }
            names.sort();
            names
        };

        assert_eq!(walks("a/sub/dir"), ["a"], "a directory below one root");
        assert_eq!(walks("c"), ["file"], "the parent of a file root");
        assert_eq!(walks(""), ["a", "b", "file"], "an ancestor of every root");
        assert!(walks("elsewhere").is_empty());
    }

    #[test]
    fn a_rescan_during_a_walk_queues_another_walk() {
        let registry = WatchRegistry::new();
        let configured = corpus("wiki", "/srv/wiki", &["**/*.md"]);
        let roots = watch_roots_for(&configured);
        registry.seed_baseline(
            configured,
            std::sync::Arc::new(hallouminate_config::Config::default()),
            roots,
        );
        assert!(queue_rescans(&registry, &RescanRequest::Everything));
        let id = registry.begin_next_catch_up(1).expect("first walk");
        assert!(queue_rescans(&registry, &RescanRequest::Everything));
        registry.finish_catch_up(&id, Ok(()));
        assert_eq!(registry.begin_next_catch_up(1), Some(id.clone()));
        registry.finish_catch_up(&id, Ok(()));
        assert_eq!(registry.begin_next_catch_up(1), None);
    }

    /// `record_pending` coalesces duplicate paths within one batch and across
    /// multiple batches recorded before a drain — the fix for the unbounded
    /// channel: paths accumulate in a bounded shared set instead of every
    /// debounced batch queuing separately. `record_pending` does not filter
    /// by extension at all (only by `EventKind`), so an unsupported `.docx`
    /// path is coalesced and retained the same as any `.md` path.
    #[test]
    fn record_pending_coalesces_across_batches() {
        let pending: std::sync::Mutex<PendingPaths> =
            std::sync::Mutex::new(PendingPaths::default());
        let a = PathBuf::from("/srv/wiki/a.md");
        let b = PathBuf::from("/srv/wiki/b.md");
        let ignored = PathBuf::from("/srv/wiki/notes.docx");

        let batch1 = vec![
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Any).add_path(a.clone()),
                std::time::Instant::now(),
            ),
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Any).add_path(a.clone()),
                std::time::Instant::now(),
            ),
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Any).add_path(ignored.clone()),
                std::time::Instant::now(),
            ),
        ];
        let batch2 = vec![notify_debouncer_full::DebouncedEvent::new(
            notify::Event::new(notify::EventKind::Any).add_path(b.clone()),
            std::time::Instant::now(),
        )];

        record_pending(&pending, &batch1);
        record_pending(&pending, &batch2);

        let drained: std::collections::HashSet<PathBuf> =
            pending.lock().expect("pending mutex").drain().collect();
        assert_eq!(
            drained,
            std::collections::HashSet::from([a, b, ignored]),
            "pending must coalesce the duplicate .md path within a batch and \
             across batches, while retaining every mutation path"
        );
    }

    /// `record_pending` does not filter by file extension at all — that is
    /// the indexer's job via `format_from_extension` during actual reindex.
    /// It filters only by event *kind*, dropping `EventKind::Access` and
    /// admitting everything else. An uppercase `.MD`, a `.csv`, and even a
    /// known-unsupported `.docx` are all retained here.
    #[test]
    fn record_pending_is_extension_agnostic_filters_by_event_kind_only() {
        let pending: std::sync::Mutex<PendingPaths> =
            std::sync::Mutex::new(PendingPaths::default());
        let uppercase_md = PathBuf::from("/srv/wiki/README.MD");
        let csv = PathBuf::from("/srv/wiki/data.csv");
        let unsupported = PathBuf::from("/srv/wiki/notes.docx");

        let batch = vec![
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Any).add_path(uppercase_md.clone()),
                std::time::Instant::now(),
            ),
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Any).add_path(csv.clone()),
                std::time::Instant::now(),
            ),
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Any).add_path(unsupported.clone()),
                std::time::Instant::now(),
            ),
        ];

        record_pending(&pending, &batch);

        let drained: std::collections::HashSet<PathBuf> =
            pending.lock().expect("pending mutex").drain().collect();
        assert_eq!(
            drained,
            std::collections::HashSet::from([uppercase_md, csv, unsupported]),
            "an uppercase .MD and a .csv must be admitted (matching \
             format_from_extension), while retaining every mutation path"
        );
    }

    /// `record_pending` must never schedule a reindex for an `Access` event
    /// — the fix for the self-sustaining watcher loop: `notify` 8.x's inotify
    /// backend subscribes `WatchMask::OPEN`, so a plain read-open (including
    /// the read `handle_changed_path` performs while reindexing) surfaces as
    /// `EventKind::Access(_)`. Admitting Access events would make every
    /// reindex re-trigger itself.
    #[test]
    fn record_pending_drops_access_events() {
        let pending: std::sync::Mutex<PendingPaths> =
            std::sync::Mutex::new(PendingPaths::default());
        let read = PathBuf::from("/srv/wiki/read.md");

        let batch = vec![notify_debouncer_full::DebouncedEvent::new(
            notify::Event::new(notify::EventKind::Access(notify::event::AccessKind::Open(
                notify::event::AccessMode::Any,
            )))
            .add_path(read.clone()),
            std::time::Instant::now(),
        )];

        record_pending(&pending, &batch);

        let drained: std::collections::HashSet<PathBuf> =
            pending.lock().expect("pending mutex").drain().collect();
        assert!(
            drained.is_empty(),
            "an Access(Open) event must never schedule a reindex — it is what \
             drives the watcher's self-feeding loop, not a real change"
        );
    }

    /// Companion to `record_pending_drops_access_events`: every mutation kind
    /// — create, data/metadata modify, a rename's `Name(RenameMode::Both)`,
    /// and remove — must still be admitted, so the Access filter above only
    /// narrows admission and does not regress real change detection.
    #[test]
    fn record_pending_admits_mutation_kinds() {
        let pending: std::sync::Mutex<PendingPaths> =
            std::sync::Mutex::new(PendingPaths::default());
        let created = PathBuf::from("/srv/wiki/created.md");
        let modified = PathBuf::from("/srv/wiki/modified.md");
        let renamed = PathBuf::from("/srv/wiki/renamed.md");
        let removed = PathBuf::from("/srv/wiki/removed.md");

        let batch = vec![
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
                    .add_path(created.clone()),
                std::time::Instant::now(),
            ),
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(modified.clone()),
                std::time::Instant::now(),
            ),
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::Both,
                )))
                .add_path(renamed.clone()),
                std::time::Instant::now(),
            ),
            notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(notify::EventKind::Remove(notify::event::RemoveKind::File))
                    .add_path(removed.clone()),
                std::time::Instant::now(),
            ),
        ];

        record_pending(&pending, &batch);

        let drained: std::collections::HashSet<PathBuf> =
            pending.lock().expect("pending mutex").drain().collect();
        assert_eq!(
            drained,
            std::collections::HashSet::from([created, modified, renamed, removed]),
            "create, modify (data + rename), and remove events must all still \
             schedule a reindex"
        );
    }

    /// The kinds that Linux and macOS report for a directory that arrives,
    /// leaves, or changes its name must reach `moved`; an edit must not.
    #[test]
    fn record_pending_marks_the_paths_that_can_be_moved_directories() {
        use notify::EventKind;
        use notify::event::{
            CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind, RenameMode,
        };
        for (kind, expected) in [
            (EventKind::Any, true),
            (EventKind::Other, true),
            (EventKind::Create(CreateKind::Any), true),
            (EventKind::Create(CreateKind::Folder), true),
            (EventKind::Create(CreateKind::File), false),
            (EventKind::Modify(ModifyKind::Name(RenameMode::Any)), true),
            (EventKind::Modify(ModifyKind::Name(RenameMode::From)), true),
            (EventKind::Modify(ModifyKind::Name(RenameMode::To)), true),
            (
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                false,
            ),
            (
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                false,
            ),
            (EventKind::Modify(ModifyKind::Any), false),
            (EventKind::Remove(RemoveKind::Any), true),
            (EventKind::Remove(RemoveKind::Folder), true),
            (EventKind::Remove(RemoveKind::File), false),
        ] {
            let path = PathBuf::from("/srv/wiki/guide");
            let pending = std::sync::Mutex::new(PendingPaths::default());
            let event = notify_debouncer_full::DebouncedEvent::new(
                notify::Event::new(kind).add_path(path.clone()),
                std::time::Instant::now(),
            );

            record_pending(&pending, &[event]);

            let pending = pending.lock().expect("pending mutex");
            assert_eq!(pending.paths, HashSet::from([path.clone()]), "{kind:?}");
            assert_eq!(pending.moved.contains(&path), expected, "{kind:?}");
        }
    }
    #[test]
    fn failure_coalescer_reports_suppresses_reminds_and_distinguishes() {
        let start = Instant::now();
        let path = Path::new("/srv/wiki/note.md");
        let other_path = Path::new("/srv/wiki/other.md");
        let mut coalescer = FailureCoalescer::new(Duration::from_secs(60), 8);

        assert_eq!(
            coalescer.record(path, "missing fragment", start),
            FailureDecision::First
        );
        assert_eq!(
            coalescer.record(path, "missing fragment", start + Duration::from_secs(10)),
            FailureDecision::Suppress
        );
        assert_eq!(
            coalescer.record(path, "missing fragment", start + Duration::from_secs(20)),
            FailureDecision::Suppress
        );
        assert_eq!(
            coalescer.record(path, "missing fragment", start + Duration::from_secs(60)),
            FailureDecision::Reminder { suppressed: 2 }
        );
        assert_eq!(
            coalescer.record(path, "different error", start + Duration::from_secs(61)),
            FailureDecision::First
        );
        assert_eq!(
            coalescer.record(
                other_path,
                "missing fragment",
                start + Duration::from_secs(61)
            ),
            FailureDecision::First
        );
    }

    #[test]
    fn failure_coalescer_disabled_reports_every_occurrence() {
        let start = Instant::now();
        let path = Path::new("/srv/wiki/note.md");
        let mut coalescer = FailureCoalescer::new(Duration::ZERO, 1);

        assert_eq!(
            coalescer.record(path, "missing fragment", start),
            FailureDecision::First
        );
        assert_eq!(
            coalescer.record(path, "missing fragment", start),
            FailureDecision::First
        );
        assert!(coalescer.states.is_empty());
    }

    #[test]
    fn failure_coalescer_evicts_the_oldest_signature_at_capacity() {
        let start = Instant::now();
        let mut coalescer = FailureCoalescer::new(Duration::from_secs(60), 2);
        assert_eq!(
            coalescer.record(Path::new("/a"), "a", start),
            FailureDecision::First
        );
        assert_eq!(
            coalescer.record(Path::new("/b"), "b", start + Duration::from_secs(1)),
            FailureDecision::First
        );
        assert_eq!(
            coalescer.record(Path::new("/c"), "c", start + Duration::from_secs(2)),
            FailureDecision::First
        );
        assert_eq!(coalescer.states.len(), 2);
        assert_eq!(
            coalescer.record(Path::new("/a"), "a", start + Duration::from_secs(3)),
            FailureDecision::First
        );
    }

    #[test]
    fn first_failure_warns() {
        let mut memo = ReloadFailureMemo::new();
        let path = PathBuf::from("/repo/hallouminate.toml");
        assert!(memo.record_failure(&path, "boom"));
    }

    #[test]
    fn repeat_is_quiet() {
        let mut memo = ReloadFailureMemo::new();
        let path = PathBuf::from("/repo/hallouminate.toml");
        assert!(memo.record_failure(&path, "boom"));
        assert!(!memo.record_failure(&path, "boom"));
        assert!(memo.record_failure(&path, "different"));
    }

    #[test]
    fn recovery_clears() {
        let mut memo = ReloadFailureMemo::new();
        let path = PathBuf::from("/repo/hallouminate.toml");
        memo.record_failure(&path, "boom");
        assert!(memo.record_success(&path));
        assert!(!memo.record_success(&path));
    }
    /// The production construction seam uses `NoCache`, so recursive watches
    /// do not retain a file-ID entry for every path in dependency-like trees.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_debouncer_uses_no_cache_for_recursive_dependency_trees() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let tree = tmp.path().join("dependency-tree");
        std::fs::create_dir_all(tree.join("node_modules/@opentelemetry"))
            .expect("create dependency-like tree");
        let target = tree.join("node_modules/@opentelemetry/package.md");
        std::fs::write(&target, "# dependency\n").expect("write dependency file");
        let link = tmp.path().join("linked-dependency-tree");
        std::os::unix::fs::symlink(&tree, &link).expect("link dependency-like tree");
        std::os::unix::fs::symlink(tree.join("node_modules"), tree.join("linked-node-modules"))
            .expect("link dependency subtree");
        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut debouncer = build_debouncer(&cfg, &state, wake, pending).expect("build watcher");

        debouncer
            .watch(&link, RecursiveMode::Recursive)
            .expect("watch symlink-heavy dependency-like tree");

        fn assert_no_cache<W, C>(_: &notify_debouncer_full::Debouncer<W, C>)
        where
            W: notify::Watcher,
            C: notify_debouncer_full::FileIdCache + 'static,
        {
            assert_eq!(
                std::any::TypeId::of::<C>(),
                std::any::TypeId::of::<NoCache>(),
                "the production watcher must use NoCache"
            );
        }

        assert_no_cache(&debouncer);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_debouncer_forwards_native_file_lifecycle_events() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.watch.debounce_ms = 50;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let root = tmp.path().join("watch-root");
        std::fs::create_dir(&root).expect("create watch root");
        let root = root.canonicalize().expect("canonicalize watch root");
        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
        let pending_for_test = pending.clone();
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut debouncer = build_debouncer(&cfg, &state, wake, pending).expect("build watcher");
        debouncer
            .watch(&root, RecursiveMode::Recursive)
            .expect("watch root");
        async fn wait_for_paths(
            pending: &std::sync::Arc<std::sync::Mutex<PendingPaths>>,
            expected: &[std::path::PathBuf],
        ) -> std::collections::HashSet<std::path::PathBuf> {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut observed = std::collections::HashSet::new();
            loop {
                observed.extend(pending.lock().expect("pending mutex").paths.drain());
                if expected.iter().all(|path| observed.contains(path))
                    || std::time::Instant::now() >= deadline
                {
                    return observed;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let old = root.join("old.md");
        std::fs::write(&old, "one\n").expect("create file");
        assert!(
            wait_for_paths(&pending_for_test, std::slice::from_ref(&old))
                .await
                .contains(&old),
            "native create must reach pending"
        );
        std::fs::write(&old, "two\n").expect("edit file");
        assert!(
            wait_for_paths(&pending_for_test, std::slice::from_ref(&old))
                .await
                .contains(&old),
            "native edit must reach pending"
        );
        let renamed = root.join("renamed.md");
        std::fs::rename(&old, &renamed).expect("rename file");
        let rename_events =
            wait_for_paths(&pending_for_test, &[old.clone(), renamed.clone()]).await;
        assert!(
            rename_events.contains(&old),
            "native rename must report old path"
        );
        assert!(
            rename_events.contains(&renamed),
            "native rename must report new path"
        );
        let temp = root.join("atomic.tmp");
        std::fs::write(&temp, "three\n").expect("write atomic temp");
        std::fs::rename(&temp, &renamed).expect("atomic replace");
        // Only the atomic-replace *target* is a guaranteed observation: the temp
        // file exists for microseconds before it is renamed away, so a native
        // watcher with debouncing (esp. Linux inotify under load) may coalesce
        // its create/rename events and never surface the temp path. Asserting on
        // the transient temp is a flaky over-assertion; reindexing the target is
        // the behaviour that matters.
        let atomic_events = wait_for_paths(&pending_for_test, std::slice::from_ref(&renamed)).await;
        assert!(
            atomic_events.contains(&renamed),
            "atomic save must report target path"
        );
        std::fs::remove_file(&renamed).expect("delete file");
        assert!(
            wait_for_paths(&pending_for_test, std::slice::from_ref(&renamed))
                .await
                .contains(&renamed),
            "native delete must reach pending"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_watcher_indexes_descendant_mutations_before_reconciliation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.watch.debounce_ms = 25;
        cfg.watch.reconcile_interval_secs = Some(3600);
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let root = tmp.path().join("wiki");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).expect("create nested corpus root");
        let file = nested.join("note.md");
        let corpus = corpus("wiki", root.to_str().unwrap(), &["**/*.md"]);
        cfg.corpora.push(corpus.clone());
        let key = corpus.primary_corpus_key().expect("corpus key");
        let state = DaemonState::open(cfg, None)
            .await
            .expect("open daemon state");
        let watcher = spawn_corpus_watcher(&state).expect("production watcher");
        std::fs::write(&file, "# first\n").expect("create descendant after watcher installation");
        // Stored file refs are canonical; macOS tempdirs are not.
        let file = std::fs::canonicalize(&file).expect("canonicalize descendant");

        async fn wait_for_snapshot(state: &DaemonState, key: &CorpusKey, file: &Path) -> String {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let file_ref = file.to_str().expect("UTF-8 test path");
            loop {
                if let Some(snapshot) = state
                    .store()
                    .get_file_snapshot(key, file_ref)
                    .await
                    .expect("snapshot query")
                {
                    return snapshot.content_hash;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "watcher did not index {file_ref}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        let old_hash = wait_for_snapshot(&state, &key, &file).await;
        std::fs::write(&file, "# second\nchanged descendant\n").expect("mutate descendant");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let file_ref = file.to_str().expect("UTF-8 test path");
            let snapshot = state
                .store()
                .get_file_snapshot(&key, file_ref)
                .await
                .expect("changed snapshot query");
            if snapshot
                .as_ref()
                .is_some_and(|s| s.content_hash != old_hash)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "descendant mutation did not reach the index"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_parent_registration_preserves_recursive_descendant_delivery() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.watch.debounce_ms = 25;
        cfg.watch.reconcile_interval_secs = Some(3600);
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let root = tmp.path().join("shared");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).expect("create shared parent");
        let file_root = root.join("CLAUDE.md");
        std::fs::write(&file_root, "# config\n").expect("write file root");
        let descendant = nested.join("note.md");
        let file_corpus = corpus("file-first", file_root.to_str().unwrap(), &["**/*.md"]);
        let directory_corpus = corpus("directory-second", root.to_str().unwrap(), &["**/*.md"]);
        cfg.corpora = vec![file_corpus, directory_corpus.clone()];
        let key = directory_corpus
            .primary_corpus_key()
            .expect("directory key");
        let state = DaemonState::open(cfg, None)
            .await
            .expect("open daemon state");
        let watcher = spawn_corpus_watcher(&state).expect("production watcher");
        std::fs::write(&descendant, "# first\n")
            .expect("create descendant after watcher installation");
        // Stored file refs are canonical; macOS tempdirs are not.
        let descendant = std::fs::canonicalize(&descendant).expect("canonicalize descendant");
        let file_ref = descendant.to_str().expect("UTF-8 descendant path");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if state
                .store()
                .get_file_snapshot(&key, file_ref)
                .await
                .expect("snapshot query")
                .is_some()
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "recursive root did not catch up descendant"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let old_hash = state
            .store()
            .get_file_snapshot(&key, file_ref)
            .await
            .expect("baseline snapshot query")
            .expect("baseline descendant snapshot")
            .content_hash;
        std::fs::write(&descendant, "# second\nshared parent mutation\n")
            .expect("mutate descendant");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = state
                .store()
                .get_file_snapshot(&key, file_ref)
                .await
                .expect("changed snapshot query");
            if snapshot
                .as_ref()
                .is_some_and(|s| s.content_hash != old_hash)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "recursive shared-parent watch missed descendant mutation"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        state.shutdown_token().cancel();
        watcher.join().await;
    }

    /// Regression test for the lost-signal defect: `WatchRegistry` used
    /// `notify_waiters`, which has no permit memory, so a registry change
    /// fired before the pump task was ever polled was dropped instead of
    /// observed on the pump's first iteration. A long `reconcile_interval`
    /// means the generation-gated backstop would not paper over the loss
    /// within this test's timeout.
    #[tokio::test]
    async fn registry_signal_wakes_pump_before_it_is_first_polled() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.watch.reconcile_interval_secs = Some(3600);
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None)
            .await
            .expect("open daemon state");
        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default()));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let debouncer =
            build_debouncer(&cfg, &state, wake.clone(), pending.clone()).expect("build watcher");
        let task = tokio::spawn(run_pump(
            state.clone(),
            PumpState {
                debouncer: Some(debouncer),
                installed: HashMap::new(),
                roots: Vec::new(),
                degraded_backend: HashSet::new(),
                watch_retries: HashMap::new(),
                unwatch_retries: HashMap::new(),
                watched_directories: HashMap::new(),
                missing: HashSet::new(),
                #[cfg(test)]
                native_watch_hook: None,
            },
            wake,
            pending,
            TaskTracker::new(),
            PumpConfig {
                reconcile_interval: Duration::from_secs(3600),
                failure_reminder: Duration::ZERO,
            },
            state.watch_registry().generation(),
        ));

        // No `.await` between the spawn above and the registration below:
        // on the current-thread test runtime the spawned pump task is not
        // polled until this test yields, so this reproduces a registry
        // signal firing while the pump is not yet parked on `changed()`.
        let root = tmp.path().join("runtime-root");
        std::fs::create_dir_all(&root).expect("create runtime root");
        let root = root.canonicalize().expect("canonicalize runtime root");
        std::fs::write(root.join("note.md"), "# note\n").expect("write seed file");
        let runtime_corpus = corpus("runtime", root.to_str().unwrap(), &["**/*.md"]);
        register_runtime_corpora(&state, None, &[runtime_corpus], &cfg)
            .expect("register runtime corpus");

        let id = RegistrationId {
            source: registry::ConfigSource::Baseline,
            corpus_key: CorpusKey {
                name: "runtime".to_string(),
                canonical_root: root,
            },
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if state.watch_registry().catch_up_state(&id) == Some(registry::CatchUpState::Done)
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("registry signal must wake the pump instead of waiting for the reconcile backstop");

        state.shutdown_token().cancel();
        task.await.expect("watcher pump task");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_overflow_triggers_full_registration_reconciliation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let root = tmp.path().join("overflow-root");
        std::fs::create_dir_all(&root).expect("create overflow root");
        let file = root.join("missed.md");
        std::fs::write(&file, "# recovered\n").expect("write missed file");
        let configured = corpus("overflow", root.to_str().unwrap(), &["**/*.md"]);
        let key = configured.primary_corpus_key().expect("corpus key");
        let state = DaemonState::open(cfg.clone(), None)
            .await
            .expect("open daemon state");
        let roots = watch_roots_for(&configured);
        state
            .watch_registry()
            .seed_baseline(configured, std::sync::Arc::new(cfg.clone()), roots);
        let pending = std::sync::Arc::new(std::sync::Mutex::new(PendingPaths {
            rescan: RescanRequest::Everything,
            ..PendingPaths::default()
        }));
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        let debouncer =
            build_debouncer(&cfg, &state, wake.clone(), pending.clone()).expect("build watcher");
        let task = tokio::spawn(run_pump(
            state.clone(),
            PumpState {
                debouncer: Some(debouncer),
                installed: HashMap::new(),
                roots: Vec::new(),
                degraded_backend: HashSet::new(),
                watch_retries: HashMap::new(),
                unwatch_retries: HashMap::new(),
                watched_directories: HashMap::new(),
                missing: HashSet::new(),
                #[cfg(test)]
                native_watch_hook: None,
            },
            wake.clone(),
            pending,
            TaskTracker::new(),
            PumpConfig {
                reconcile_interval: Duration::from_secs(1),
                failure_reminder: Duration::ZERO,
            },
            state.watch_registry().generation(),
        ));
        tokio::task::yield_now().await;
        wake.notify_one();
        // Stored file refs are canonical; macOS tempdirs are not.
        let file = std::fs::canonicalize(&file).expect("canonicalize missed path");
        let file_ref = file.to_str().expect("UTF-8 missed path");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if state
                .store()
                .get_file_snapshot(&key, file_ref)
                .await
                .expect("reconciliation snapshot query")
                .is_some()
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "overflow did not trigger full registration catch-up"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        state.shutdown_token().cancel();
        task.await.expect("watcher pump task");
    }

    /// `WatcherHandle::abort` must stop the old pump before a replacement
    /// starts; otherwise both pumps would schedule reconciliations.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_abort_waits_for_the_pump_before_a_replacement() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.watch.debounce_ms = 25;
        cfg.watch.reconcile_interval_secs = Some(3600);
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let root = tmp.path().join("watch-root");
        std::fs::create_dir_all(&root).expect("create watch root");
        cfg.corpora
            .push(corpus("watch", root.to_str().unwrap(), &["**/*.md"]));
        let state = DaemonState::open(cfg, None)
            .await
            .expect("open daemon state");

        for _ in 0..2 {
            let watcher = spawn_corpus_watcher(&state).expect("watcher");
            let pump = watcher.task.abort_handle();
            assert!(!pump.is_finished(), "the pump must run until the abort");
            watcher.abort().await;
            assert!(pump.is_finished(), "abort must wait for the pump task");
        }
    }

    /// Regression test for finding 1: a catch-up pass parked on the write
    /// lane (held externally) must observe `shutdown_token().cancel()`
    /// instead of hanging until the lane frees up. Mirrors the
    /// select!-wrapped `acquire_lane` closure built inline in
    /// `spawn_registration_catch_up`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catch_up_lane_wait_observes_shutdown_cancellation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("docs");
        std::fs::create_dir_all(&root).expect("mkdir docs");
        std::fs::write(root.join("a.md"), "# A\n\nbody\n").expect("write a.md");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let corpus_cfg = corpus("docs", root.to_str().unwrap(), &["**/*.md"]);
        cfg.corpora.push(corpus_cfg.clone());
        let state = DaemonState::open(cfg, None)
            .await
            .expect("open daemon state");

        // Hold the sole write-lane permit externally so `acquire_write_lane`
        // blocks once the scan/plan phase finds work to apply.
        let held_permit = state
            .write_lane()
            .try_acquire_owned()
            .expect("acquire the sole write-lane permit");

        let res = state
            .resources_for(state.baseline())
            .await
            .expect("resources");
        let registry = state.make_registry();
        let lane_state = state.clone();
        let shutdown = state.shutdown_token().clone();
        let task = tokio::spawn(async move {
            super::super::dispatch::catch_up_corpus(&res, &registry, &corpus_cfg, move || {
                let lane_state = lane_state.clone();
                let shutdown = shutdown.clone();
                async move {
                    tokio::select! {
                        biased;
                        () = shutdown.cancelled() => {
                            Err("daemon shutting down; catch-up cancelled before taking the write lane")
                        }
                        permit = lane_state.acquire_write_lane() => permit,
                    }
                }
            })
            .await
        });

        // Let the scan/plan phase run and reach the lane wait, blocked on
        // the externally-held permit.
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        state.shutdown_token().cancel();

        let outcome = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("cancelled catch-up must not hang on the held write-lane permit")
            .expect("task join");
        assert!(
            outcome.is_err(),
            "cancelled catch-up must return an error instead of applying the plan"
        );
        drop(held_permit);
    }

    type CapturedEvents = Vec<(tracing::Level, HashMap<String, String>)>;

    /// Records every event's level and fields on the thread that installs it.
    #[derive(Clone, Default)]
    struct LogCapture(std::sync::Arc<std::sync::Mutex<CapturedEvents>>);

    impl LogCapture {
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            use tracing_subscriber::layer::SubscriberExt;
            // A permanent permissive global default keeps the callsite
            // interest caches stable while parallel tests swap scoped
            // subscribers.
            static GLOBAL: std::sync::Once = std::sync::Once::new();
            GLOBAL.call_once(|| {
                let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
            });
            tracing::subscriber::set_default(tracing_subscriber::registry().with(self.clone()))
        }

        fn events(&self, level: tracing::Level, message: &str) -> Vec<HashMap<String, String>> {
            let mut matched = Vec::new();
            for (event_level, fields) in self.0.lock().expect("capture lock").iter() {
                if *event_level == level
                    && fields.get("message").map(String::as_str) == Some(message)
                {
                    matched.push(fields.clone());
                }
            }
            matched
        }
    }

    struct FieldMap<'a>(&'a mut HashMap<String, String>);

    impl tracing::field::Visit for FieldMap<'_> {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut fields = HashMap::new();
            event.record(&mut FieldMap(&mut fields));
            self.0
                .lock()
                .expect("capture lock")
                .push((*event.metadata().level(), fields));
        }
    }

    const RETIRED_MESSAGE: &str = "watcher: retired registration; watch root is missing";

    /// Opens a daemon state under `tmp` and registers the repo-layer corpus
    /// `cheese` at `<tmp>/repo/.cheese`, sourced from
    /// `<tmp>/repo/.hallouminate/config.toml`. Returns the state, the repo
    /// directory, and the corpus root.
    async fn repo_layer_fixture(tmp: &Path) -> (DaemonState, PathBuf, PathBuf) {
        let tmp = tmp.canonicalize().expect("canonicalize tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let repo = tmp.join("repo");
        let root = repo.join(".cheese");
        std::fs::create_dir_all(&root).expect("create corpus root");
        std::fs::create_dir_all(repo.join(".hallouminate")).expect("create config dir");
        let config_path = repo.join(".hallouminate").join("config.toml");
        std::fs::write(&config_path, "").expect("write repo config");
        register_runtime_corpora(
            &state,
            Some(&config_path),
            &[corpus("cheese", root.to_str().unwrap(), &["**/*.md"])],
            &cfg,
        )
        .expect("register");
        assert!(registered(&state, "cheese"));
        (state, repo, root)
    }

    fn registered(state: &DaemonState, name: &str) -> bool {
        let mut found = false;
        for (id, _root) in state.watch_registry().snapshot_roots() {
            if id.corpus_key.name == name {
                found = true;
            }
        }
        found
    }

    fn reconcile_ticks(
        state: &DaemonState,
        pump: &mut PumpState,
        tracker: &TaskTracker,
        memo: &mut ReloadFailureMemo,
        count: u32,
    ) {
        for _ in 0..count {
            run_reconcile_tick(state, pump, tracker, memo);
        }
    }
    #[tokio::test]
    async fn pr_786_reconcile_absent_inherited_root_preserves_repo_ground() {
        use crate::ipc::{
            DaemonRequest, DaemonRequestPayload, DaemonResponse, GroundResult, IndexRequest,
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let inherited = base.join("inherited");
        let repo = base.join("repo");
        let wiki = repo.join("wiki");
        std::fs::create_dir_all(&inherited).expect("create inherited root");
        std::fs::create_dir_all(&wiki).expect("create repo corpus");
        std::fs::create_dir(repo.join(".git")).expect("create git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("create repo config dir");
        std::fs::write(wiki.join("note.md"), "# Note\n\npr786retainmarker\n")
            .expect("write searchable note");
        let config_path = repo.join(".hallouminate/config.toml");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"local\"\npaths = [\"wiki\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("write repo corpus config");

        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.search.cold_wait_ms = 0;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let inherited_corpus = corpus("inherited", inherited.to_str().expect("utf8"), &["**/*.md"]);
        cfg.corpora.push(inherited_corpus.clone());
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        state.watch_registry().seed_baseline(
            inherited_corpus.clone(),
            std::sync::Arc::new(cfg.clone()),
            watch_roots_for(&inherited_corpus),
        );
        let index = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("local".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = index else {
            panic!("initial real index must succeed: {index:?}");
        };
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve repo");
        assert_eq!(
            cfg.storage.ground_dir, effective.storage.ground_dir,
            "storage binding"
        );
        assert_eq!(cfg.embeddings, effective.embeddings, "embedding binding");
        assert!(
            watch_roots_for(&inherited_corpus) == watch_roots_for(&effective.corpora[0]),
            "inherited watch binding"
        );
        let ground = || async {
            let response = crate::dispatch::dispatch(
                &state,
                DaemonRequest::new(
                    repo.clone(),
                    DaemonRequestPayload::Ground(
                        serde_json::from_value(serde_json::json!({
                            "query": "pr786retainmarker",
                            "corpus": "local",
                            "match": "phrase",
                        }))
                        .expect("ground request"),
                    ),
                ),
            )
            .await;
            let DaemonResponse::Ok { result } = response else {
                panic!("repo Ground must succeed: {response:?}");
            };
            let result: GroundResult = serde_json::from_value(result).expect("ground result");
            assert_eq!(
                result.response.docs.len(),
                1,
                "repo marker must remain searchable through real Ground: {:?}",
                result.response
            );
            assert!(
                result
                    .response
                    .docs
                    .contains_key(&wiki.join("note.md").to_string_lossy().into_owned()),
                "Ground must return the repo file, not an unrelated hit: {:?}",
                result.response.docs
            );
        };
        ground().await;

        std::fs::remove_dir_all(&inherited).expect("remove ordinary inherited root");
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        reconcile_ticks(
            &state,
            &mut pump,
            &tracker,
            &mut memo,
            MISSING_ROOT_RETIRE_TICKS + 1,
        );
        ground().await;

        let second = repo.join("second");
        std::fs::create_dir(&second).expect("create second repo corpus");
        std::fs::write(second.join("new.md"), "# New\n\npr786newmarker\n")
            .expect("write second marker");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"local\"\npaths = [\"wiki\"]\nglobs = [\"**/*.md\"]\n[[corpus]]\nname = \"second\"\npaths = [\"second\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("edit repo config");
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        assert!(
            registered(&state, "second"),
            "repo-layer reload must register the edited corpus before the next request"
        );
        let response = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("second".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = response else {
            panic!("edited repo corpus must index: {response:?}");
        };
        let response = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Ground(
                    serde_json::from_value(serde_json::json!({
                        "query": "pr786newmarker",
                        "corpus": "second",
                        "match": "phrase",
                    }))
                    .expect("second ground request"),
                ),
            ),
        )
        .await;
        let DaemonResponse::Ok { result } = response else {
            panic!("edited repo Ground must succeed: {response:?}");
        };
        let result: GroundResult = serde_json::from_value(result).expect("second ground result");
        assert!(
            result
                .response
                .docs
                .contains_key(&second.join("new.md").to_string_lossy().into_owned()),
            "edited repo corpus must be searchable: {:?}",
            result.response.docs
        );

        let mut incompatible = cfg.clone();
        incompatible.storage.ground_dir = tmp
            .path()
            .join("other-ground")
            .to_string_lossy()
            .into_owned();
        let error = register_runtime_corpora(
            &state,
            Some(&config_path),
            &[inherited_corpus],
            &incompatible,
        )
        .err()
        .expect("incompatible cross-source binding must fail");
        assert!(
            error.contains("incompatible watcher registration"),
            "the cross-source guard must reject the binding: {error}"
        );
        tracker.close();
        tracker.wait().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn retired_root_clears_native_retry_after_kernel_unwatch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, repo, root) = repo_layer_fixture(tmp.path()).await;
        let mut pump = PumpState::test_default();
        pump.debouncer = Some(
            build_debouncer(
                state.baseline(),
                &state,
                std::sync::Arc::new(tokio::sync::Notify::new()),
                std::sync::Arc::new(std::sync::Mutex::new(PendingPaths::default())),
            )
            .expect("open inotify"),
        );
        let tracker = TaskTracker::new();
        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        assert!(
            pump.installed.contains_key(&root),
            "install the native watch"
        );
        std::fs::remove_dir_all(&repo).expect("delete repo");

        let debouncer = pump.debouncer.as_ref().expect("debouncer");
        crate::test_support::wait_until(Duration::from_secs(5), "inotify root removal", || async {
            debouncer
                .watched_paths()
                .expect("read native watches")
                .iter()
                .all(|watch| watch.path != root)
        })
        .await;

        let mut memo = ReloadFailureMemo::new();
        reconcile_ticks(
            &state,
            &mut pump,
            &tracker,
            &mut memo,
            MISSING_ROOT_RETIRE_TICKS - 1,
        );
        let sibling = repo.parent().expect("repo parent").join("sibling");
        std::fs::create_dir(&sibling).expect("create sibling");
        register_runtime_corpora(
            &state,
            None,
            &[corpus(
                "sibling",
                sibling.to_str().expect("utf8"),
                &["**/*.md"],
            )],
            state.baseline(),
        )
        .expect("register sibling");
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;

        let native_paths = pump
            .debouncer
            .as_ref()
            .expect("debouncer")
            .watched_paths()
            .expect("read native watches");
        assert!(
            native_paths.iter().any(|watch| watch.path == sibling),
            "install the watch that follows the removed root in the reconcile batch"
        );
        assert!(!registered(&state, "cheese"), "retire the missing root");
        assert!(
            !pump.installed.contains_key(&root),
            "forget the removed watch"
        );
        assert!(
            !pump.unwatch_retries.contains_key(&root),
            "clear the obsolete retry"
        );
    }

    #[tokio::test]
    async fn deleted_repo_layer_root_retires_after_consecutive_missing_ticks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, repo, root) = repo_layer_fixture(tmp.path()).await;
        let capture = LogCapture::default();
        let guard = capture.install();
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();

        std::fs::remove_dir_all(&repo).expect("delete repo");
        reconcile_ticks(
            &state,
            &mut pump,
            &tracker,
            &mut memo,
            MISSING_ROOT_RETIRE_TICKS - 1,
        );
        assert!(
            registered(&state, "cheese"),
            "a registration must survive fewer than the threshold of missing ticks"
        );
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        assert!(
            !registered(&state, "cheese"),
            "the registration must retire once its root stays missing for the threshold"
        );
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 2);
        drop(guard);
        tracker.close();
        tracker.wait().await;

        let retired = capture.events(tracing::Level::INFO, RETIRED_MESSAGE);
        assert_eq!(
            retired.len(),
            1,
            "retirement must log exactly one info event"
        );
        assert_eq!(retired[0].get("corpus").map(String::as_str), Some("cheese"));
        assert_eq!(
            retired[0].get("root").map(String::as_str),
            Some(root.to_str().unwrap())
        );
    }

    #[tokio::test]
    async fn repo_layer_root_that_reappears_before_the_threshold_is_not_retired() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, repo, root) = repo_layer_fixture(tmp.path()).await;
        let capture = LogCapture::default();
        let guard = capture.install();
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        let below = MISSING_ROOT_RETIRE_TICKS - 1;

        std::fs::remove_dir_all(&repo).expect("delete repo");
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, below);
        std::fs::create_dir_all(&root).expect("recreate corpus root");
        reconcile_ticks(
            &state,
            &mut pump,
            &tracker,
            &mut memo,
            MISSING_ROOT_RETIRE_TICKS + 1,
        );
        assert!(
            registered(&state, "cheese"),
            "a root that exists must never retire"
        );
        std::fs::remove_dir_all(&repo).expect("delete repo again");
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, below);
        assert!(
            registered(&state, "cheese"),
            "a reappearing root must reset the missing-tick count"
        );
        drop(guard);
        tracker.close();
        tracker.wait().await;

        assert!(
            capture
                .events(tracing::Level::INFO, RETIRED_MESSAGE)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn missing_baseline_root_retires_only_when_the_baseline_does_not_declare_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let declared_root = tmp.path().join("declared");
        let discovered_root = tmp.path().join("discovered");
        let declared = corpus("declared", declared_root.to_str().unwrap(), &["**/*.md"]);
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        cfg.corpora = vec![declared];
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let baseline_cfg = std::sync::Arc::new(state.baseline().clone());
        for corpus in state
            .baseline()
            .effective_corpora()
            .expect("baseline corpora")
        {
            let roots = watch_roots_for(&corpus);
            state
                .watch_registry()
                .seed_baseline(corpus, baseline_cfg.clone(), roots);
        }
        register_runtime_corpora(
            &state,
            None,
            &[corpus(
                "discovered",
                discovered_root.to_str().unwrap(),
                &["**/*.md"],
            )],
            &cfg,
        )
        .expect("register discovered");
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();

        reconcile_ticks(
            &state,
            &mut pump,
            &tracker,
            &mut memo,
            MISSING_ROOT_RETIRE_TICKS + 1,
        );
        tracker.close();
        tracker.wait().await;

        assert!(
            registered(&state, "declared"),
            "a declared baseline root must stay registered while absent"
        );
        assert!(
            !registered(&state, "discovered"),
            "an undeclared baseline root must retire once it stays missing"
        );
    }

    #[tokio::test]
    async fn retiring_a_registration_deletes_rows_under_every_watch_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tmp_path = tmp.path().canonicalize().expect("canonicalize tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp_path.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let repo = tmp_path.join("repo");
        let first = tmp_path.join("first");
        let second = tmp_path.join("second");
        std::fs::create_dir_all(repo.join(".hallouminate")).expect("create config dir");
        for (dir, name) in [(&first, "a.md"), (&second, "b.md")] {
            std::fs::create_dir_all(dir).expect("create root");
            std::fs::write(dir.join(name), "# Note\n\nbody\n").expect("write note");
        }
        let config_path = repo.join(".hallouminate").join("config.toml");
        std::fs::write(&config_path, "").expect("write repo config");
        let mut multi = corpus("multi", first.to_str().unwrap(), &["**/*.md"]);
        multi.paths.push(second.to_string_lossy().into_owned());
        let keys = multi.corpus_keys();
        assert_eq!(keys.len(), 2, "the corpus must span two roots");
        register_runtime_corpora(&state, Some(&config_path), &[multi], &cfg).expect("register");
        let (id, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .next()
            .expect("registration root");
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        pump.reconcile(&state, &tracker, WatchRetry::ReconcileTick);
        crate::test_support::wait_until(Duration::from_secs(5), "initial catch-up", || async {
            state.watch_registry().catch_up_state(&id) == Some(registry::CatchUpState::Done)
        })
        .await;
        let resources = state.resources_for(&cfg).await.expect("resources");
        for key in &keys {
            let files = resources.store.list_files(key).await.expect("list files");
            assert!(!files.is_empty(), "catch-up must index root {key:?}");
        }

        std::fs::remove_dir_all(&repo).expect("delete repo");
        std::fs::remove_dir_all(&first).expect("delete first root");
        std::fs::remove_dir_all(&second).expect("delete second root");
        let mut memo = ReloadFailureMemo::new();
        reconcile_ticks(
            &state,
            &mut pump,
            &tracker,
            &mut memo,
            MISSING_ROOT_RETIRE_TICKS,
        );
        tracker.close();
        tracker.wait().await;

        assert!(!registered(&state, "multi"), "the registration must retire");
        for key in &keys {
            let files = resources.store.list_files(key).await.expect("list files");
            assert!(
                files.is_empty(),
                "retirement must delete the rows stored under {key:?}"
            );
        }
    }

    #[tokio::test]
    async fn retired_root_recreated_during_resource_setup_keeps_all_corpora() {
        use hallouminate_domain::search::ChunkRetrieval;

        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, repo, root) = repo_layer_fixture(tmp.path()).await;
        std::fs::write(root.join("note.md"), "# Note\n\nbody\n").expect("write root file");
        let cfg = state.baseline().clone();
        let resources = state.resources_for(&cfg).await.expect("resources");
        let first = CorpusKey::from_configured_root("cheese", root.to_str().expect("utf8"));
        let second = CorpusKey::from_configured_root("other", root.to_str().expect("utf8"));
        for key in [&first, &second] {
            seed_retired_root_rows(&resources.store, key).await;
            let hits = resources
                .store
                .retrieve_signals(key, "body", 10)
                .await
                .expect("search seed");
            assert_eq!(hits.fts.len(), 1, "seed must be searchable in {key:?}");
            assert_eq!(
                hits.hits[&hits.fts[0]].file_ref,
                root.join("note.md").to_string_lossy()
            );
        }
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let resume = std::sync::Arc::new(tokio::sync::Notify::new());
        state.pause_next_resource_lookup(entered.clone(), resume.clone());
        std::fs::remove_dir_all(&repo).expect("remove repo and root");
        let tracker = TaskTracker::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        assert!(!registered(&state, "cheese"), "registration must retire");
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("retired cleanup did not request resources");
        std::fs::create_dir_all(&root).expect("recreate root");
        std::fs::write(root.join("note.md"), "# Note\n\nbody\n").expect("recreate root file");
        let unrelated_root = tmp.path().join("unrelated");
        let unrelated =
            CorpusKey::from_configured_root("unrelated", unrelated_root.to_str().expect("utf8"));
        let write = tokio::time::timeout(Duration::from_secs(2), async {
            let _guard = state
                .acquire_mutation_guard(std::slice::from_ref(&unrelated))
                .await
                .expect("unrelated mutation admission");
            seed_retired_root_rows(&resources.store, &unrelated).await;
        })
        .await;
        resume.notify_one();
        tracker.close();
        tracker.wait().await;
        for key in [&first, &second] {
            let hits = resources
                .store
                .retrieve_signals(key, "body", 10)
                .await
                .expect("search retained rows");
            assert_eq!(
                hits.fts.len(),
                1,
                "returning root must keep searchable rows in {key:?}"
            );
            assert_eq!(
                hits.hits[&hits.fts[0]].file_ref,
                root.join("note.md").to_string_lossy()
            );
        }
        assert!(
            write.is_ok(),
            "unrelated store write must complete while resources wait"
        );
        let hits = resources
            .store
            .retrieve_signals(&unrelated, "body", 10)
            .await
            .expect("search unrelated write");
        assert!(!hits.fts.is_empty(), "unrelated write must be searchable");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vanished_symlink_ancestor_keeps_the_canonical_retirement_key() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, _repo, _root) = repo_layer_fixture(tmp.path()).await;
        let physical = tmp
            .path()
            .canonicalize()
            .expect("canonical tempdir")
            .join("physical");
        let root = physical.join("watched");
        std::fs::create_dir_all(&root).expect("create physical root");
        std::fs::write(root.join("note.md"), "# Note\n\nbody\n").expect("write watched note");
        let alias_parent = tmp.path().join("alias-parent");
        std::fs::create_dir_all(&alias_parent).expect("create alias parent");
        symlink(&physical, alias_parent.join("linked")).expect("link physical root");
        let alias = alias_parent.join("linked/watched");
        let selected = corpus("alias", alias.to_str().expect("utf8"), &["**/*.md"]);
        let cfg = state.baseline().clone();
        let source = registry::ConfigSource::RepoLayer(tmp.path().join("alias-config.toml"));
        state.watch_registry().register(
            source.clone(),
            selected.clone(),
            std::sync::Arc::new(cfg.clone()),
            watch_roots_for(&selected),
        );
        let (before, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .find(|(id, _)| id.corpus_key.name == "alias")
            .expect("alias registration");
        assert_eq!(before.corpus_key.canonical_root, root);
        let resources = state.resources_for(&cfg).await.expect("resources");
        seed_retired_root_rows(&resources.store, &before.corpus_key).await;

        std::fs::remove_dir_all(&alias_parent).expect("remove symlink ancestor");
        state.watch_registry().refresh_roots(watch_roots_for);
        let (after, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .find(|(id, _)| id.corpus_key.name == "alias")
            .expect("alias registration after refresh");
        assert_eq!(
            after.corpus_key, before.corpus_key,
            "missing alias must not rekey stored rows"
        );
        std::fs::remove_dir_all(&physical).expect("remove physical root");
        let mut retired = state
            .watch_registry()
            .replace_source(source, vec![], std::sync::Arc::new(cfg), watch_roots_for)
            .expect("replace source");
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].roots[0], root);
        assert!(
            cleanup_retired_registration(&state, retired.pop().expect("retired alias"))
                .await
                .is_none()
        );
        let stats = resources
            .store
            .corpus_chunk_stats(&before.corpus_key)
            .await
            .expect("stats");
        assert_eq!(
            stats.total_chunks, 0,
            "retirement must delete rows under the original canonical key"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retargeted_alias_does_not_keep_old_canonical_rows() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, _repo, _root) = repo_layer_fixture(tmp.path()).await;
        let old_physical = tmp
            .path()
            .canonicalize()
            .expect("canonical tempdir")
            .join("old-physical");
        let old_root = old_physical.join("watched");
        let new_physical = tmp.path().join("new-physical");
        std::fs::create_dir_all(&old_root).expect("create old root");
        std::fs::create_dir_all(new_physical.join("watched")).expect("create new root");
        let alias_link = tmp.path().join("linked");
        symlink(&old_physical, &alias_link).expect("link old root");
        let alias = alias_link.join("watched");
        let selected = corpus("alias", alias.to_str().expect("utf8"), &["**/*.md"]);
        let cfg = state.baseline().clone();
        let source = registry::ConfigSource::RepoLayer(tmp.path().join("alias-config.toml"));
        state.watch_registry().register(
            source.clone(),
            selected.clone(),
            std::sync::Arc::new(cfg.clone()),
            watch_roots_for(&selected),
        );
        let (before, _) = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .find(|(id, _)| id.corpus_key.name == "alias")
            .expect("alias registration");
        assert_eq!(before.corpus_key.canonical_root, old_root);
        let resources = state.resources_for(&cfg).await.expect("resources");
        seed_retired_root_rows(&resources.store, &before.corpus_key).await;

        std::fs::remove_file(&alias_link).expect("unlink old alias");
        symlink(&new_physical, &alias_link).expect("retarget alias");
        std::fs::remove_dir_all(&old_physical).expect("remove old root");
        let mut retired = state
            .watch_registry()
            .replace_source(source, vec![], std::sync::Arc::new(cfg), watch_roots_for)
            .expect("replace source");
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].roots[0], old_root);
        assert!(
            cleanup_retired_registration(&state, retired.pop().expect("retired alias"))
                .await
                .is_none()
        );
        let stats = resources
            .store
            .corpus_chunk_stats(&before.corpus_key)
            .await
            .expect("stats");
        assert_eq!(
            stats.total_chunks, 0,
            "retargeted alias must not keep old rows"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn indeterminate_root_stat_retries_config_replacement_cleanup() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, _repo, _root) = repo_layer_fixture(tmp.path()).await;
        let loop_path = tmp.path().join("loop");
        symlink(&loop_path, &loop_path).expect("create symlink loop");
        let root = loop_path.join("child");
        let selected = corpus("loop", root.to_str().expect("utf8"), &["**/*.md"]);
        let cfg = state.baseline().clone();
        let source = registry::ConfigSource::RepoLayer(tmp.path().join("loop-config.toml"));
        state.watch_registry().register(
            source.clone(),
            selected.clone(),
            std::sync::Arc::new(cfg.clone()),
            watch_roots_for(&selected),
        );
        let key = CorpusKey::from_configured_root("loop", root.to_str().expect("utf8"));
        let resources = state.resources_for(&cfg).await.expect("resources");
        seed_retired_root_rows(&resources.store, &key).await;
        let mut retired = state
            .watch_registry()
            .replace_source(source, vec![], std::sync::Arc::new(cfg), watch_roots_for)
            .expect("replace source");
        assert_eq!(retired.len(), 1);
        let pending = cleanup_retired_registration(&state, retired.pop().expect("retired loop"))
            .await
            .expect("indeterminate stat must retry");
        let stats = resources
            .store
            .corpus_chunk_stats(&key)
            .await
            .expect("stats");
        assert_eq!(stats.total_chunks, 1, "indeterminate stat must retain rows");

        std::fs::remove_file(&loop_path).expect("remove symlink loop");
        assert!(
            cleanup_retired_registration(&state, pending)
                .await
                .is_none()
        );
        let stats = resources
            .store
            .corpus_chunk_stats(&key)
            .await
            .expect("stats");
        assert_eq!(
            stats.total_chunks, 0,
            "a later NotFound proof must delete rows"
        );
    }

    #[tokio::test]
    async fn retired_root_cleanup_waits_for_mutation_admission() {
        use crate::debt::{DebtLevel, OBSERVED, OBSERVED_HARD_COORD};

        let _coord = OBSERVED_HARD_COORD.write().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().canonicalize().expect("canonicalize tempdir");
        let root = path.join("gone");
        let key = CorpusKey::from_configured_root("gone", root.to_str().expect("utf8"));
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = path.join("ground").to_string_lossy().into_owned();
        cfg.daemon.maintenance_interval_secs = 3600;
        cfg.daemon.debt_hard_fragments = 1;
        cfg.daemon.debt_cache_ttl_secs = 0;
        cfg.daemon.hard_block_wait_secs = 0;

        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let resources = state.resources_for(&cfg).await.expect("resources");
        seed_retired_root_rows(&resources.store, &key).await;
        let retired = registry::RetiredRegistration {
            corpus: "gone".into(),
            root: root.clone(),
            roots: vec![root.clone()],
            lock_keys: vec![key.clone()],
            cfg: std::sync::Arc::new(cfg),
            failed_attempts: 0,
            detached: None,
            ordinary_owner: None,
            log_missing_root: false,
            waiting_roots: Vec::new(),
            _permit: Some(
                std::sync::Arc::new(tokio::sync::Semaphore::new(1))
                    .try_acquire_owned()
                    .expect("cleanup slot"),
            ),
            _ticket: None,
        };

        let pending = cleanup_retired_registration(&state, retired).await;
        OBSERVED.record(DebtLevel::Ok);
        let stats = resources
            .store
            .corpus_chunk_stats(&key)
            .await
            .expect("stats");
        assert_eq!(
            stats.total_chunks, 1,
            "Hard debt must preserve the indexed row"
        );
        let pending = pending.expect("Hard debt must defer cleanup");
        assert_eq!(pending.roots[0], root);
    }

    async fn seed_retired_root_rows(store: &LanceStore, key: &CorpusKey) {
        store
            .apply_batch(vec![hallouminate_domain::indexer::PreparedFile {
                file_ref: key
                    .canonical_root
                    .join("note.md")
                    .to_string_lossy()
                    .into_owned(),
                corpus_key: key.clone(),
                mtime_ms: 1,
                content_hash: "deadbeef".into(),
                summary: "summary".into(),
                keywords: vec![],
                frontmatter: None,
                indexed_at_ms: 1,
                chunks: vec![hallouminate_domain::indexer::PreparedChunk {
                    ord: 0,
                    heading_path: vec!["H".into()],
                    line_start: 1,
                    line_end: 2,
                    text: "body".into(),
                    search_text: "body".into(),
                    claim_marks: None,
                    structure: None,
                    overlap_bytes: 0,
                }],
            }])
            .await
            .expect("seed retired root rows");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pr_786_reconcile_parked_eloop_cleanups_do_not_starve_real_retirement() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path().canonicalize().expect("canonical tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let resources = state.resources_for(&cfg).await.expect("resources");
        let source = registry::ConfigSource::RepoLayer(base.join("removed-config.toml"));
        let mut blocked = Vec::new();

        for number in 0..64 {
            let parent = base.join(format!("loop-{number}"));
            let root = parent.join("watched");
            std::fs::create_dir_all(&root).expect("create root before retirement");
            let selected = corpus(
                &format!("blocked-{number}"),
                root.to_str().expect("utf8"),
                &["**/*.md"],
            );
            let key = selected.corpus_keys().remove(0);
            assert_eq!(
                state.watch_registry().register(
                    source.clone(),
                    selected.clone(),
                    std::sync::Arc::new(cfg.clone()),
                    watch_roots_for(&selected),
                ),
                registry::RegisterOutcome::New
            );
            seed_retired_root_rows(&resources.store, &key).await;
            blocked.push((parent, root, key));
        }
        let retired = state
            .watch_registry()
            .replace_source(
                source,
                vec![],
                std::sync::Arc::new(cfg.clone()),
                watch_roots_for,
            )
            .expect("remove blocked config entries");
        assert_eq!(
            retired.len(),
            64,
            "fill every cleanup permit through real retirement"
        );
        for (parent, root, _) in &blocked {
            std::fs::remove_dir_all(parent).expect("remove indexed root");
            symlink(parent, parent).expect("replace ancestor with self-symlink");
            assert_eq!(
                std::fs::metadata(root)
                    .expect_err("self-symlink must fail")
                    .raw_os_error(),
                Some(libc::ELOOP),
                "persistent path failure must be ELOOP, not absence"
            );
        }
        for registration in retired {
            let failed = cleanup_retired_registration(&state, registration)
                .await
                .expect("ELOOP must keep cleanup pending");
            state.watch_registry().park_failed_cleanup(failed);
        }

        let good_root = base.join("legitimate");
        std::fs::create_dir(&good_root).expect("create legitimate worktree");
        let good = corpus(
            "legitimate",
            good_root.to_str().expect("utf8"),
            &["**/*.md"],
        );
        let good_key = good.corpus_keys().remove(0);
        std::fs::create_dir(good_root.join(".git")).expect("create legitimate git boundary");
        std::fs::create_dir(good_root.join(".hallouminate")).expect("create legitimate config dir");
        let good_config = good_root.join(".hallouminate/config.toml");
        std::fs::write(
            &good_config,
            "[[corpus]]\nname = \"legitimate\"\npaths = [\".\"]\n",
        )
        .expect("write legitimate repo config");
        let good_source = registry::ConfigSource::RepoLayer(good_config);
        assert_eq!(
            state.watch_registry().register(
                good_source.clone(),
                good.clone(),
                std::sync::Arc::new(cfg.clone()),
                watch_roots_for(&good),
            ),
            registry::RegisterOutcome::New
        );
        seed_retired_root_rows(&resources.store, &good_key).await;
        assert_eq!(
            resources
                .store
                .corpus_chunk_stats(&good_key)
                .await
                .expect("seed stats")
                .total_chunks,
            1,
            "legitimate worktree must have durable rows before removal"
        );
        std::fs::remove_dir_all(&good_root).expect("remove legitimate worktree");
        assert!(
            registered(&state, "legitimate"),
            "missing root must remain registered until reconciliation"
        );

        let mut pump = PumpState::test_default();
        let mut memo = ReloadFailureMemo::new();
        for _ in 0..4 {
            let tracker = TaskTracker::new();
            run_reconcile_tick(&state, &mut pump, &tracker, &mut memo);
            tracker.close();
            tracker.wait().await;
        }
        assert!(
            !registered(&state, "legitimate"),
            "a confirmed-absent worktree must retire while ELOOP failures persist"
        );
        assert_eq!(
            resources
                .store
                .corpus_chunk_stats(&good_key)
                .await
                .expect("good stats")
                .total_chunks,
            0,
            "legitimate worktree's indexed rows must be deleted"
        );

        std::fs::remove_file(&blocked[0].0).expect("unblock one ELOOP ancestor");
        let tracker = TaskTracker::new();
        run_reconcile_tick(&state, &mut pump, &tracker, &mut memo);
        tracker.close();
        tracker.wait().await;
        assert_eq!(
            resources
                .store
                .corpus_chunk_stats(&blocked[0].2)
                .await
                .expect("unblocked stats")
                .total_chunks,
            0,
            "confirmed absence after ELOOP must delete old canonical rows"
        );
        assert_eq!(
            resources
                .store
                .corpus_chunk_stats(&blocked[1].2)
                .await
                .expect("still blocked stats")
                .total_chunks,
            1,
            "other failed roots must keep their indexed rows"
        );
        let pending = state.watch_registry().take_pending_cleanups();
        assert_eq!(
            pending.len(),
            63,
            "failed roots must remain retryable and bounded"
        );
    }

    #[tokio::test]
    async fn failed_retired_cleanup_is_retried_on_the_next_reconcile_tick() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, _repo, _root) = repo_layer_fixture(tmp.path()).await;
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "not a directory").expect("write blocker file");
        let mut broken_cfg = hallouminate_config::Config::default();
        broken_cfg.embeddings.enabled = false;
        broken_cfg.storage.ground_dir = blocker.join("ground").to_string_lossy().into_owned();
        let broken = std::sync::Arc::new(broken_cfg);
        let retired = registry::RetiredRegistration {
            corpus: "gone".into(),
            root: tmp.path().join("gone"),
            roots: vec![tmp.path().join("gone")],
            lock_keys: Vec::new(),
            cfg: std::sync::Arc::clone(&broken),
            failed_attempts: 0,
            detached: None,
            ordinary_owner: None,
            log_missing_root: false,
            waiting_roots: Vec::new(),
            _permit: Some(
                std::sync::Arc::new(tokio::sync::Semaphore::new(1))
                    .try_acquire_owned()
                    .expect("cleanup slot"),
            ),
            _ticket: None,
        };

        let failed = cleanup_retired_registration(&state, retired)
            .await
            .expect("cleanup against unusable storage must report retry work");
        assert_eq!(failed.roots[0], tmp.path().join("gone"));
        state.watch_registry().park_failed_cleanup(failed);

        std::fs::remove_file(&blocker).expect("remove blocker");
        let key = hallouminate_domain::common::CorpusKey::from_configured_root(
            "gone",
            tmp.path().join("gone").to_str().expect("utf8"),
        );
        let resources = state.resources_for(&broken).await.expect("resources");
        seed_retired_root_rows(&resources.store, &key).await;
        let seeded = resources
            .store
            .corpus_chunk_stats(&key)
            .await
            .expect("stats");
        assert_eq!(seeded.total_chunks, 1, "seed must create rows to delete");
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;

        assert!(
            state.watch_registry().take_pending_cleanups().is_empty(),
            "the next tick must retry the parked cleanup and clear it once storage works"
        );
        let after = resources
            .store
            .corpus_chunk_stats(&key)
            .await
            .expect("stats");
        assert_eq!(
            after.total_chunks, 0,
            "the retry must delete the retired root's rows"
        );
    }

    #[test]
    fn reload_failure_memo_forgets_paths_that_are_no_longer_sources() {
        let mut memo = ReloadFailureMemo::new();
        let path = PathBuf::from("/repo/.hallouminate/config.toml");
        assert!(memo.record_failure(&path, "bad"));
        assert!(!memo.record_failure(&path, "bad"));

        memo.retain_sources(&[]);

        assert!(
            memo.record_failure(&path, "bad"),
            "a re-registered path must warn again after its memo was dropped"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repeated_symlink_events_warn_once_per_coalescing_window() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let corpus_dir = tmp.path().join("wiki");
        std::fs::create_dir_all(&corpus_dir).expect("mkdir corpus");
        let corpus_dir = corpus_dir.canonicalize().expect("canonicalize corpus dir");
        let outside = tmp.path().join("outside.md");
        std::fs::write(&outside, "# Outside\n").expect("write outside");
        let note = corpus_dir.join("note.md");
        std::os::unix::fs::symlink(&outside, &note).expect("symlink note -> outside");
        let roots = vec![watch_root(
            corpus_dir.to_str().unwrap(),
            corpus("wiki", corpus_dir.to_str().unwrap(), &["**/*.md"]),
            None,
        )];
        let mut failures = FailureCoalescer::new(Duration::from_secs(60), MAX_FAILURE_SIGNATURES);
        let capture = LogCapture::default();
        let guard = capture.install();

        for _ in 0..5 {
            handle_changed_path(&state, &roots, &note, &mut failures).await;
        }
        drop(guard);

        let warns = capture.events(
            tracing::Level::WARN,
            "watcher: skipping reindex, no-follow read failed",
        );
        assert_eq!(
            warns.len(),
            1,
            "five events on one symlinked file must warn once per window"
        );
    }
    async fn pr_786_followup_index_contains(
        state: &DaemonState,
        corpus: &CorpusConfig,
        marker: &str,
        file: &Path,
    ) -> bool {
        use hallouminate_domain::ground::GroundMatch;
        use hallouminate_domain::ground::{GroundOpts, ground_union};

        let response = ground_union(
            marker,
            std::slice::from_ref(corpus),
            state.store().as_ref(),
            None,
            GroundOpts {
                match_mode: GroundMatch::Phrase,
                ..GroundOpts::default()
            },
            None,
        )
        .await
        .expect("Lance phrase query");
        response
            .docs
            .contains_key(&file.to_string_lossy().into_owned())
    }

    #[tokio::test]
    async fn pr_786_retirement_followup_real_probe_replacement_needs_own_ticks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let old_root = base.join("old");
        let new_root = base.join("new");
        std::fs::create_dir(&old_root).expect("old root");
        std::fs::create_dir(&new_root).expect("new root");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let source = ConfigSource::RepoLayer(base.join("missing-config.toml"));
        let original = corpus("wiki", old_root.to_str().expect("utf8"), &["**/*.md"]);
        assert_eq!(
            state.watch_registry().register(
                source.clone(),
                original.clone(),
                std::sync::Arc::new(cfg.clone()),
                watch_roots_for(&original)
            ),
            registry::RegisterOutcome::New
        );
        let id = state.watch_registry().snapshot_roots()[0].0.clone();
        std::fs::remove_dir(&old_root).expect("remove old root");
        let stale = collect_root_observations(&state);
        let mut replacement = original;
        replacement
            .paths
            .push(new_root.to_string_lossy().into_owned());
        assert_eq!(
            state.watch_registry().register(
                source,
                replacement.clone(),
                std::sync::Arc::new(cfg),
                watch_roots_for(&replacement)
            ),
            registry::RegisterOutcome::New
        );
        assert!(
            state
                .watch_registry()
                .record_absent_roots(&stale, 3)
                .is_empty()
        );
        assert!(
            state.watch_registry().observation(&id).is_some(),
            "old real probe cannot retire replacement"
        );
        std::fs::remove_dir(&new_root).expect("remove new root");
        for _ in 0..2 {
            let current = collect_root_observations(&state);
            assert!(
                state
                    .watch_registry()
                    .record_absent_roots(&current, 3)
                    .is_empty()
            );
            assert!(
                state.watch_registry().observation(&id).is_some(),
                "replacement has fewer than three eligible ticks"
            );
        }
        let current = collect_root_observations(&state);
        let retired = state.watch_registry().record_absent_roots(&current, 3);
        assert_eq!(retired.len(), 1, "third replacement tick retires it");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_retirement_followup_retargeted_alias_survives_third_tick() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let repo = base.join("repo");
        let old_root = repo.join("old");
        let new_root = repo.join("new");
        std::fs::create_dir_all(&repo).expect("repo");
        std::fs::create_dir_all(&old_root).expect("old root");
        std::fs::create_dir_all(&new_root).expect("new root");
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        let alias = repo.join("alias");
        symlink(&old_root, &alias).expect("alias old root");
        let config_path = repo.join(".hallouminate/config.toml");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"alias\"\npaths = [\"alias\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("config");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register");
        assert!(registered(&state, "alias"), "declared alias must register");
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        std::fs::remove_file(&config_path).expect("remove config");
        std::fs::remove_file(&alias).expect("unlink alias");
        std::fs::remove_dir_all(&old_root).expect("remove old root");
        for tick in 0..2 {
            let tracker = TaskTracker::new();
            reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
            tracker.close();
            tracker.wait().await;
            assert!(
                registered(&state, "alias"),
                "registration remains before third tick: {tick}"
            );
        }
        symlink(&new_root, &alias).expect("retarget alias");
        let tracker = TaskTracker::new();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        assert!(
            registered(&state, "alias"),
            "live declared alias resets absence"
        );
        assert!(
            pump.roots
                .iter()
                .any(|root| root.canonical_watched == new_root),
            "pump targets the new physical root"
        );
        let note = new_root.join("retargeted.md");
        std::fs::write(&note, "# Retargeted\n\npr786retargetedalive\n").expect("write new note");
        let mut failures = disabled_coalescer();
        process_change_batch(&state, &pump.roots, vec![note.clone()], &mut failures).await;
        let selected = corpus("alias", alias.to_str().expect("utf8"), &["**/*.md"]);
        assert!(
            pr_786_followup_index_contains(&state, &selected, "pr786retargetedalive", &note).await,
            "retargeted file follows the live event route"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_followup_existing_corpus_updates_at_capacity() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let repo = base.join("repo");
        let docs = repo.join("docs");
        std::fs::create_dir_all(&docs).expect("create docs");
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        let config_path = repo.join(".hallouminate/config.toml");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"existing\"\npaths = [\"docs\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("initial config");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("initial registration");
        for number in 0..255 {
            let selected = corpus(
                &format!("synthetic-{number}"),
                base.join(format!("synthetic-{number}"))
                    .to_str()
                    .expect("utf8"),
                &["**/*.md"],
            );
            assert_eq!(
                state.watch_registry().register(
                    ConfigSource::RepoLayer(base.join(format!("other-{number}.toml"))),
                    selected,
                    std::sync::Arc::new(cfg.clone()),
                    vec![],
                ),
                registry::RegisterOutcome::New
            );
        }
        let added = repo.join("extra");
        std::fs::create_dir(&added).expect("create extra");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"extra\"\npaths = [\"extra\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("temporarily remove existing while over capacity");
        let defer_tracker = TaskTracker::new();
        let mut defer_memo = ReloadFailureMemo::new();
        reload_repo_layer(&state, &config_path, &defer_tracker, &mut defer_memo);
        assert!(
            !registered(&state, "existing"),
            "old binding is deferred for retirement"
        );
        defer_tracker.close();
        defer_tracker.wait().await;
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"existing\"\npaths = [\"docs\"]\nglobs = [\"**/*.md\", \"**/*.txt\"]\n[[corpus]]\nname = \"extra\"\npaths = [\"extra\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("valid edit");
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        let tracker = TaskTracker::new();
        assert!(
            !registered(&state, "extra"),
            "new ID must wait for capacity"
        );
        let note = docs.join("updated.txt");
        std::fs::write(&note, "# Updated\n\npr786followupcapacity\n").expect("write text");
        let mut failures = disabled_coalescer();
        process_change_batch(&state, &pump.roots, vec![note.clone()], &mut failures).await;
        let updated = corpus(
            "existing",
            docs.to_str().expect("utf8"),
            &["**/*.md", "**/*.txt"],
        );
        assert!(
            pr_786_followup_index_contains(&state, &updated, "pr786followupcapacity", &note).await,
            "existing ID must apply its valid glob edit through the live event path"
        );
        let removed = state
            .watch_registry()
            .replace_source(
                ConfigSource::RepoLayer(base.join("other-0.toml")),
                vec![],
                std::sync::Arc::new(cfg.clone()),
                watch_roots_for,
            )
            .expect("retire one synthetic ID");
        assert_eq!(removed.len(), 1, "one runtime slot must retire");
        for registration in removed {
            assert!(
                cleanup_retired_registration(&state, registration)
                    .await
                    .is_none(),
                "the synthetic root has no rows to retain"
            );
        }
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        let tracker = TaskTracker::new();
        assert!(
            registered(&state, "extra"),
            "retry must admit the deferred ID"
        );
        let extra_note = added.join("new.md");
        std::fs::write(&extra_note, "# New\n\npr786followupadmitted\n").expect("write extra note");
        process_change_batch(&state, &pump.roots, vec![extra_note.clone()], &mut failures).await;
        let extra = corpus("extra", added.to_str().expect("utf8"), &["**/*.md"]);
        assert!(
            pr_786_followup_index_contains(&state, &extra, "pr786followupadmitted", &extra_note)
                .await,
            "the admitted ID must receive live events"
        );
        tracker.close();
        tracker.wait().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_retirement_followup_invalid_retry_source_recovers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let repo = base.join("repo");
        let docs = repo.join("docs");
        std::fs::create_dir_all(&docs).expect("docs");
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        let config_path = repo.join(".hallouminate/config.toml");
        let valid =
            "[[corpus]]\nname = \"retry-only\"\npaths = [\"docs\"]\nglobs = [\"**/*.md\"]\n";
        std::fs::write(&config_path, valid).expect("config");
        let note = docs.join("note.md");
        std::fs::write(&note, "# Note\n\npr786retryonlyrecovered\n").expect("note");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        for number in 0..256 {
            let selected = corpus(
                &format!("synthetic-{number}"),
                base.join(format!("synthetic-{number}"))
                    .to_str()
                    .expect("utf8"),
                &["**/*.md"],
            );
            assert_eq!(
                state.watch_registry().register(
                    ConfigSource::RepoLayer(base.join(format!("other-{number}.toml"))),
                    selected,
                    std::sync::Arc::new(cfg.clone()),
                    vec![],
                ),
                registry::RegisterOutcome::New
            );
        }
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        reload_repo_layer(&state, &config_path, &tracker, &mut memo);
        assert!(!registered(&state, "retry-only"));
        assert!(
            state
                .watch_registry()
                .repo_layer_sources()
                .contains(&config_path)
        );
        std::fs::write(&config_path, "[[corpus]\n").expect("invalid config");
        let mut pump = PumpState::test_default();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        assert!(
            state
                .watch_registry()
                .repo_layer_sources()
                .contains(&config_path),
            "invalid config must not lose retry-only source"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            std::fs::remove_file(&config_path).expect("remove malformed config");
            symlink(&config_path, &config_path).expect("create ELOOP config path");
            reload_repo_layer(&state, &config_path, &tracker, &mut memo);
            assert!(
                state
                    .watch_registry()
                    .repo_layer_sources()
                    .contains(&config_path),
                "indeterminate config stat must retain retry-only source"
            );
            std::fs::remove_file(&config_path).expect("remove ELOOP symlink");
        }
        let gone_config = repo.join(".hallouminate/gone.toml");
        let gone_root = base.join("gone");
        let gone = corpus("gone", gone_root.to_str().expect("utf8"), &["**/*.md"]);
        assert!(
            state
                .watch_registry()
                .replace_source(
                    ConfigSource::RepoLayer(gone_config.clone()),
                    vec![gone],
                    std::sync::Arc::new(cfg.clone()),
                    watch_roots_for,
                )
                .is_err(),
            "at-capacity source enters the bounded retry queue"
        );
        assert!(
            state
                .watch_registry()
                .repo_layer_sources()
                .contains(&gone_config)
        );
        reload_repo_layer(&state, &gone_config, &tracker, &mut memo);
        let sources = state.watch_registry().repo_layer_sources();
        assert!(
            !sources.contains(&gone_config),
            "confirmed-deleted config leaves retry queue"
        );
        reload_repo_layer(&state, &gone_config, &tracker, &mut memo);
        assert_eq!(
            state.watch_registry().repo_layer_sources().len(),
            sources.len(),
            "deleted source cannot grow retry queue"
        );
        std::fs::write(&config_path, valid).expect("restore config");
        let retired = state
            .watch_registry()
            .replace_source(
                ConfigSource::RepoLayer(base.join("other-0.toml")),
                vec![],
                std::sync::Arc::new(cfg),
                watch_roots_for,
            )
            .expect("open one slot");
        assert_eq!(retired.len(), 1);
        drop(retired);
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        for _ in 0..4 {
            let tracker = TaskTracker::new();
            reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
            tracker.close();
            tracker.wait().await;
        }
        assert!(
            registered(&state, "retry-only"),
            "periodic reload alone admits retry-only source"
        );
        let selected = corpus("retry-only", docs.to_str().expect("utf8"), &["**/*.md"]);
        assert!(
            pr_786_followup_index_contains(&state, &selected, "pr786retryonlyrecovered", &note)
                .await,
            "periodic catch-up indexes existing note"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_followup_missing_alias_yields_live_events_to_outer_root() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let repo = base.join("repo");
        let docs = repo.join("docs");
        let nested = docs.join("nested");
        std::fs::create_dir_all(&nested).expect("create nested");
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        let alias = repo.join("alias");
        symlink(&nested, &alias).expect("create alias");
        let config_path = repo.join(".hallouminate/config.toml");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"outer\"\npaths = [\"docs\"]\nglobs = [\"**/*.md\"]\n[[corpus]]\nname = \"inner\"\npaths = [\"alias\"]\nglobs = [\"**/*.txt\"]\n",
        )
        .expect("config");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register both roots");
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        let tracker = TaskTracker::new();
        assert!(registered(&state, "inner"));
        std::fs::remove_file(&alias).expect("remove only alias");
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        let tracker = TaskTracker::new();
        assert!(
            registered(&state, "inner"),
            "logical alias registration survives"
        );
        let outer = corpus("outer", docs.to_str().expect("utf8"), &["**/*.md"]);
        let note = nested.join("note.md");
        std::fs::write(&note, "# Note\n\npr786followupouter\n").expect("write note");
        let mut failures = disabled_coalescer();
        process_change_batch(&state, &pump.roots, vec![note.clone()], &mut failures).await;
        assert!(
            pr_786_followup_index_contains(&state, &outer, "pr786followupouter", &note).await,
            "missing alias must not steal the outer root's live event"
        );
        symlink(&nested, &alias).expect("recreate alias");
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        let tracker = TaskTracker::new();
        let second = nested.join("second.md");
        std::fs::write(&second, "# Second\n\npr786followuprejected\n").expect("write second");
        process_change_batch(&state, &pump.roots, vec![second.clone()], &mut failures).await;
        assert!(
            !pr_786_followup_index_contains(&state, &outer, "pr786followuprejected", &second).await,
            "live nested alias must reject Markdown without outer fallback"
        );
        let inner = corpus("inner", alias.to_str().expect("utf8"), &["**/*.txt"]);
        let text = nested.join("owned.txt");
        std::fs::write(&text, "# Owned\n\npr786followupinner\n").expect("write text");
        process_change_batch(&state, &pump.roots, vec![text.clone()], &mut failures).await;
        assert!(
            pr_786_followup_index_contains(&state, &inner, "pr786followupinner", &text).await,
            "live nested alias must own accepted text events"
        );
        tracker.close();
        tracker.wait().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_missing_exact_file_alias_yields_event_to_outer_root() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let repo = base.join("repo");
        let docs = repo.join("docs");
        std::fs::create_dir_all(&docs).expect("docs");
        std::fs::create_dir(repo.join(".git")).expect("git");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        let note = docs.join("note.md");
        std::fs::write(&note, "# Note\n").expect("note");
        let alias = repo.join("alias.md");
        symlink(&note, &alias).expect("alias");
        let config_path = repo.join(".hallouminate/config.toml");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"outer\"\npaths = [\"docs\"]\nglobs = [\"**/*.md\"]\n[[corpus]]\nname = \"inner\"\npaths = [\"alias.md\"]\nglobs = [\"**/*.txt\"]\n",
        )
        .expect("config");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register roots");
        let mut pump = PumpState::test_default();
        let mut memo = ReloadFailureMemo::new();
        let tracker = TaskTracker::new();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        assert!(registered(&state, "inner"));

        std::fs::remove_file(&alias).expect("remove alias only");
        let tracker = TaskTracker::new();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        assert!(
            registered(&state, "inner"),
            "missing alias remains registered"
        );
        std::fs::write(&note, "# Note\n\npr786exactfileouter\n").expect("edit note");
        let outer = corpus("outer", docs.to_str().expect("utf8"), &["**/*.md"]);
        let mut failures = disabled_coalescer();
        process_change_batch(&state, &pump.roots, vec![note.clone()], &mut failures).await;
        assert!(
            pr_786_followup_index_contains(&state, &outer, "pr786exactfileouter", &note).await,
            "missing exact-file alias must yield the event to outer corpus"
        );

        symlink(&note, &alias).expect("restore alias");
        let tracker = TaskTracker::new();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        std::fs::write(&note, "# Note\n\npr786exactfilereject\n").expect("edit note again");
        process_change_batch(&state, &pump.roots, vec![note.clone()], &mut failures).await;
        assert!(
            !pr_786_followup_index_contains(&state, &outer, "pr786exactfilereject", &note).await,
            "live exact-file owner rejects Markdown without outer fallback"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_missing_alias_retains_saved_root_until_target_disappears() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let repo = base.join("repo");
        let target = base.join("target");
        let live = repo.join("live");
        std::fs::create_dir_all(&target).expect("target");
        std::fs::create_dir_all(&live).expect("live");
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        let alias = repo.join("alias");
        symlink(&target, &alias).expect("alias target");
        let config_path = repo.join(".hallouminate/config.toml");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"alias\"\npaths = [\"alias\"]\nglobs = [\"**/*.md\"]\n[[corpus]]\nname = \"live\"\npaths = [\"live\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("config");
        let note = target.join("retired.md");
        let live_note = live.join("retained.md");
        std::fs::write(&note, "# Retired\n\npr786aliasthenphysical\n").expect("target note");
        std::fs::write(&live_note, "# Retained\n\npr786unrelatedlive\n").expect("live note");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.security.allow_repo_paths_outside_root = vec![target.display().to_string()];
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register roots");
        let alias_key = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .find(|(id, _)| id.corpus_key.name == "alias")
            .expect("alias registration")
            .0
            .corpus_key;
        let live_key = state
            .watch_registry()
            .snapshot_roots()
            .into_iter()
            .find(|(id, _)| id.corpus_key.name == "live")
            .expect("live registration")
            .0
            .corpus_key;
        assert_eq!(alias_key.canonical_root, target);
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        tracker.close();
        tracker.wait().await;
        let mut failures = disabled_coalescer();
        process_change_batch(
            &state,
            &pump.roots,
            vec![note.clone(), live_note.clone()],
            &mut failures,
        )
        .await;
        let store = state
            .resources_for(&effective)
            .await
            .expect("resources")
            .store
            .clone();
        assert_eq!(
            store
                .list_files(&alias_key)
                .await
                .expect("alias files")
                .len(),
            1
        );
        assert_eq!(
            store.list_files(&live_key).await.expect("live files").len(),
            1
        );
        assert!(
            pr_786_followup_index_contains(
                &state,
                &effective.corpora[0],
                "pr786aliasthenphysical",
                &note
            )
            .await,
            "target content must have real Lance chunk rows"
        );
        assert!(
            pr_786_followup_index_contains(
                &state,
                &effective.corpora[1],
                "pr786unrelatedlive",
                &live_note
            )
            .await,
            "live content must have real Lance chunk rows"
        );

        std::fs::remove_file(&config_path).expect("remove config");
        std::fs::remove_file(&alias).expect("remove alias");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            let tracker = TaskTracker::new();
            reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
            tracker.close();
            tracker.wait().await;
        }
        assert_eq!(
            store
                .list_files(&alias_key)
                .await
                .expect("live target files")
                .len(),
            1
        );
        assert_eq!(
            store
                .list_files(&live_key)
                .await
                .expect("unrelated files")
                .len(),
            1
        );
        assert!(
            !pump.roots.iter().any(|root| root.corpus.name == "alias"),
            "missing alias must not own event routing"
        );

        std::fs::remove_dir_all(&target).expect("remove saved target");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            let tracker = TaskTracker::new();
            reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
            tracker.close();
            tracker.wait().await;
        }
        assert!(
            store
                .list_files(&alias_key)
                .await
                .expect("retired file map")
                .is_empty()
        );
        assert_eq!(
            store
                .corpus_chunk_stats(&alias_key)
                .await
                .expect("retired chunks")
                .total_chunks,
            0,
            "retirement deletes saved-root chunk rows"
        );
        assert_eq!(
            store
                .list_files(&live_key)
                .await
                .expect("live file map")
                .len(),
            1
        );
        assert!(
            store
                .corpus_chunk_stats(&live_key)
                .await
                .expect("live chunks")
                .total_chunks
                > 0,
            "unrelated live chunk rows remain"
        );
    }
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn pr_786_relocated_repo_replaces_stale_alias_owner() {
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        use crate::ipc::{
            DaemonRequest, DaemonRequestPayload, DaemonResponse, ErrorKind, GroundResult,
            IndexRequest,
        };
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let target = base.join("target");
        let old_repo = base.join("old-repo");
        let control_repo = base.join("control-repo");
        let new_repo = base.join("new-repo");
        std::fs::create_dir(&target).expect("external target");
        let note = target.join("note.md");
        std::fs::write(&note, "# Note\n\npr786relocatedoriginal\n").expect("target note");
        for repo in [&old_repo, &control_repo] {
            std::fs::create_dir(repo).expect("repo");
            std::fs::create_dir(repo.join(".git")).expect("git boundary");
            std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
            symlink(&target, repo.join("alias")).expect("alias");
            std::fs::write(
                repo.join(".hallouminate/config.toml"),
                "[[corpus]]\nname = \"alias\"\npaths = [\"alias\"]\nglobs = [\"**/*.md\"]\n",
            )
            .expect("config");
        }
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.search.cold_wait_ms = 0;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.security.allow_repo_paths_outside_root = vec![target.display().to_string()];
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let index = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                old_repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("alias".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = index else {
            panic!("initial real index must succeed: {index:?}");
        };
        let request = |cwd: PathBuf, query: &'static str| {
            DaemonRequest::new(
                cwd,
                DaemonRequestPayload::Ground(
                    serde_json::from_value(serde_json::json!({
                        "query": query,
                        "corpus": "alias",
                        "match": "phrase",
                    }))
                    .expect("ground request"),
                ),
            )
        };
        let original =
            crate::dispatch::dispatch(&state, request(old_repo.clone(), "pr786relocatedoriginal"))
                .await;
        let DaemonResponse::Ok { result } = original else {
            panic!("old repo must find indexed note: {original:?}");
        };
        let result: GroundResult = serde_json::from_value(result).expect("ground result");
        assert_eq!(result.response.docs.len(), 1, "indexed note only");
        assert!(
            result
                .response
                .docs
                .contains_key(&note.to_string_lossy().into_owned()),
            "old repo Ground must return the external target through Lance: {:?}",
            result.response.docs
        );
        let conflict = crate::dispatch::dispatch(
            &state,
            request(control_repo.clone(), "pr786relocatedoriginal"),
        )
        .await;
        let DaemonResponse::Err { kind, message } = conflict else {
            panic!("two live source bindings must conflict: {conflict:?}");
        };
        assert_eq!(kind, ErrorKind::InvalidParams);
        assert!(
            message.contains("incompatible watcher registration"),
            "live source must fail for the binding conflict: {message}"
        );

        std::fs::rename(&old_repo, &new_repo).expect("move entire repo");
        let old_config = old_repo.join(".hallouminate/config.toml");
        let new_config = new_repo.join(".hallouminate/config.toml");
        assert!(!old_config.exists(), "old config moved with repo");
        assert!(new_config.exists(), "new config moved with repo");
        assert!(target.exists(), "external target remains live");
        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        reconcile_ticks(
            &state,
            &mut pump,
            &tracker,
            &mut memo,
            MISSING_ROOT_RETIRE_TICKS,
        );
        assert!(
            state.watch_registry().snapshot_roots().is_empty(),
            "departed checkout must leave active ownership before new admission"
        );
        assert!(
            pump.roots.is_empty(),
            "departed checkout must leave native desired roots before new admission"
        );

        let relocated =
            crate::dispatch::dispatch(&state, request(new_repo.clone(), "pr786relocatedoriginal"))
                .await;
        let DaemonResponse::Ok { result } = relocated else {
            panic!("relocated repo Ground must reuse live indexed note: {relocated:?}");
        };
        let result: GroundResult = serde_json::from_value(result).expect("relocated ground");
        assert_eq!(result.response.docs.len(), 1, "relocated indexed note only");
        assert!(
            result
                .response
                .docs
                .contains_key(&note.to_string_lossy().into_owned()),
            "relocated Ground must return the indexed external target: {:?}",
            result.response.docs
        );
        let owners = state.watch_registry().snapshot_roots();
        assert_eq!(owners.len(), 1, "relocated source alone owns the target");
        assert_eq!(owners[0].0.source, ConfigSource::RepoLayer(new_config));
        assert_eq!(owners[0].0.corpus_key.canonical_root, target);

        reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
        std::fs::write(&note, "# Note\n\npr786relocatededited\n").expect("edit target note");
        let mut failures = disabled_coalescer();
        process_change_batch(&state, &pump.roots, vec![note.clone()], &mut failures).await;
        let edited =
            crate::dispatch::dispatch(&state, request(new_repo, "pr786relocatededited")).await;
        let DaemonResponse::Ok { result } = edited else {
            panic!("relocated event content must be searchable: {edited:?}");
        };
        let result: GroundResult = serde_json::from_value(result).expect("edited ground");
        assert!(
            result
                .response
                .docs
                .contains_key(&note.to_string_lossy().into_owned()),
            "relocated owner must route the target edit into Lance: {:?}",
            result.response.docs
        );
        tracker.close();
        tracker.wait().await;
    }
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn pr_786_restored_partial_binding_releases_detached_slot_on_root_refresh() {
        use crate::ipc::{
            DaemonRequest, DaemonRequestPayload, DaemonResponse, GroundResult, IndexRequest,
        };
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let target = base.join("target");
        let repo = base.join("repo");
        let moved = base.join("moved");
        std::fs::create_dir(&target).expect("external target");
        std::fs::write(target.join("note.md"), "# Note\n\npr786savedslotmarker\n")
            .expect("target note");
        std::fs::create_dir(&repo).expect("repo");
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config directory");
        std::fs::create_dir(repo.join("generated")).expect("generated root");
        symlink(&target, repo.join("alias")).expect("external alias");
        let config = "[[corpus]]\nname = \"alias\"\npaths = [\"alias\", \"generated\"]\nglobs = [\"**/*.md\"]\n";
        std::fs::write(repo.join(".hallouminate/config.toml"), config).expect("config");

        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.search.cold_wait_ms = 0;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.security.allow_repo_paths_outside_root = vec![target.display().to_string()];
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let request = |payload| DaemonRequest::new(repo.clone(), payload);
        let index = crate::dispatch::dispatch(
            &state,
            request(DaemonRequestPayload::Index(IndexRequest {
                corpus: Some("alias".into()),
                paths_from: None,
                strict: false,
                background: false,
            })),
        )
        .await;
        let DaemonResponse::Ok { .. } = index else {
            panic!("real index must succeed: {index:?}");
        };
        let ground = || {
            request(DaemonRequestPayload::Ground(
                serde_json::from_value(serde_json::json!({
                    "query": "pr786savedslotmarker",
                    "corpus": "alias",
                    "match": "phrase",
                }))
                .expect("ground request"),
            ))
        };
        let initial = crate::dispatch::dispatch(&state, ground()).await;
        let DaemonResponse::Ok { result } = initial else {
            panic!("initial Ground must succeed: {initial:?}");
        };
        let result: GroundResult = serde_json::from_value(result).expect("ground result");
        assert!(
            result
                .response
                .docs
                .contains_key(&target.join("note.md").to_string_lossy().into_owned())
        );

        let mut pump = PumpState::test_default();
        let tracker = TaskTracker::new();
        let mut memo = ReloadFailureMemo::new();
        std::fs::rename(&repo, &moved).expect("move checkout");
        reconcile_ticks(
            &state,
            &mut pump,
            &tracker,
            &mut memo,
            MISSING_ROOT_RETIRE_TICKS,
        );
        assert!(state.watch_registry().snapshot_roots().is_empty());
        assert_eq!(state.watch_registry().detached_probes().len(), 1);
        assert!(target.exists(), "saved target stays live");

        let pressure_cfg = std::sync::Arc::new(cfg.clone());
        for index in 0..254 {
            let name = format!("pressure-{index}");
            let source = registry::ConfigSource::RepoLayer(
                base.join(format!("{name}/.hallouminate/config.toml")),
            );
            let corpus = CorpusConfig {
                name,
                paths: vec![],
                globs: vec![],
                exclude: vec![],
                global: false,
            };
            assert_eq!(
                state
                    .watch_registry()
                    .register(source, corpus, pressure_cfg.clone(), vec![]),
                registry::RegisterOutcome::New
            );
        }
        std::fs::create_dir(&repo).expect("restore checkout path");
        std::fs::create_dir(repo.join(".git")).expect("restore git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("restore config directory");
        symlink(&target, repo.join("alias")).expect("restore alias");
        std::fs::write(repo.join(".hallouminate/config.toml"), config).expect("restore config");
        assert!(
            !repo.join("generated").exists(),
            "generated root remains absent"
        );
        let partial = crate::dispatch::dispatch(&state, ground()).await;
        let DaemonResponse::Ok { result } = partial else {
            panic!("Ground must admit a partial binding with one spare slot: {partial:?}");
        };
        let result: GroundResult = serde_json::from_value(result).expect("partial Ground result");
        assert!(
            result
                .response
                .docs
                .contains_key(&target.join("note.md").to_string_lossy().into_owned())
        );
        assert_eq!(state.watch_registry().detached_probes().len(), 1);
        let source = registry::ConfigSource::RepoLayer(base.join("new/.hallouminate/config.toml"));
        let candidate_root = base.join("candidate-root");
        std::fs::create_dir(&candidate_root).expect("candidate root");
        let candidate = CorpusConfig {
            name: "candidate".into(),
            paths: vec![candidate_root.to_string_lossy().into_owned()],
            globs: vec![],
            exclude: vec![],
            global: false,
        };
        assert_eq!(
            state.watch_registry().register(
                source.clone(),
                candidate.clone(),
                std::sync::Arc::new(cfg.clone()),
                watch_roots_for(&candidate)
            ),
            registry::RegisterOutcome::LimitReached,
            "partial registration and saved-slot debt must fill the cap"
        );

        std::fs::create_dir(repo.join("generated")).expect("restore generated root");
        pump.reconcile(&state, &tracker, WatchRetry::RegistryChange);
        assert_eq!(
            state.watch_registry().register(
                source.clone(),
                candidate.clone(),
                std::sync::Arc::new(cfg.clone()),
                watch_roots_for(&candidate)
            ),
            registry::RegisterOutcome::New,
            "registry-change root refresh must discharge the saved-slot debt"
        );
        assert!(
            state
                .watch_registry()
                .snapshot_roots()
                .iter()
                .any(|(id, root)| {
                    id.source == source && root.canonical_watched == candidate_root
                }),
            "new candidate must own a real watched directory"
        );
        let unchanged = crate::dispatch::dispatch(&state, ground()).await;
        let DaemonResponse::Ok { result } = unchanged else {
            panic!("unchanged Ground must succeed: {unchanged:?}");
        };
        let result: GroundResult = serde_json::from_value(result).expect("unchanged Ground result");
        assert!(
            result
                .response
                .docs
                .contains_key(&target.join("note.md").to_string_lossy().into_owned())
        );
        let next = registry::ConfigSource::RepoLayer(base.join("next/.hallouminate/config.toml"));
        let next_corpus = CorpusConfig {
            name: "next".into(),
            paths: vec![],
            globs: vec![],
            exclude: vec![],
            global: false,
        };
        assert_eq!(
            state
                .watch_registry()
                .register(next, next_corpus, std::sync::Arc::new(cfg), vec![]),
            registry::RegisterOutcome::LimitReached,
            "the real cap still applies after debt is discharged"
        );
        tracker.close();
        tracker.wait().await;
    }
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn pr_786_departed_checkout_keeps_rows_until_saved_target_disappears() {
        use crate::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, IndexRequest};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let target = base.join("target");
        let repo = base.join("repo");
        std::fs::create_dir(&target).expect("target");
        std::fs::create_dir(&repo).expect("repo");
        std::fs::create_dir(repo.join(".git")).expect("git");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        symlink(&target, repo.join("alias")).expect("alias");
        std::fs::write(
            repo.join(".hallouminate/config.toml"),
            "[[corpus]]\nname = \"alias\"\npaths = [\"alias\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("config");
        std::fs::write(target.join("note.md"), "# Note\n\npr786departedcheckout\n").expect("note");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.security.allow_repo_paths_outside_root = vec![target.display().to_string()];
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let result = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("alias".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("index must succeed: {result:?}");
        };
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve repo");
        register_runtime_corpora(
            &state,
            Some(&repo.join(".hallouminate/config.toml")),
            &effective.corpora,
            &effective,
        )
        .expect("register root");
        let key = state.watch_registry().snapshot_roots()[0]
            .0
            .corpus_key
            .clone();
        let store = state
            .resources_for(&effective)
            .await
            .expect("resources")
            .store
            .clone();
        assert_eq!(store.list_files(&key).await.expect("files").len(), 1);

        std::fs::remove_dir_all(&repo).expect("remove checkout");
        let mut pump = PumpState::test_default();
        let mut memo = ReloadFailureMemo::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            let tracker = TaskTracker::new();
            reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
            tracker.close();
            tracker.wait().await;
        }
        assert!(state.watch_registry().snapshot_roots().is_empty());
        assert_eq!(state.watch_registry().detached_probes().len(), 1);
        assert_eq!(
            store.list_files(&key).await.expect("retained files").len(),
            1
        );
        assert!(
            store
                .corpus_chunk_stats(&key)
                .await
                .expect("retained chunks")
                .total_chunks
                > 0
        );

        std::fs::remove_dir_all(&target).expect("remove saved target");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            let tracker = TaskTracker::new();
            reconcile_ticks(&state, &mut pump, &tracker, &mut memo, 1);
            tracker.close();
            tracker.wait().await;
        }
        assert!(state.watch_registry().detached_probes().is_empty());
        assert!(
            store
                .list_files(&key)
                .await
                .expect("cleaned files")
                .is_empty()
        );
        assert_eq!(
            store
                .corpus_chunk_stats(&key)
                .await
                .expect("cleaned chunks")
                .total_chunks,
            0
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_returned_detached_target_rearms_cleanup_after_queued_job() {
        use crate::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, IndexRequest};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let target = base.join("target");
        let sibling = base.join("sibling");
        let live = base.join("live");
        let repo = base.join("repo");
        for dir in [&target, &sibling, &live, &repo] {
            std::fs::create_dir(dir).expect("fixture root");
        }
        std::fs::create_dir(repo.join(".git")).expect("git");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        symlink(&target, repo.join("alias")).expect("alias");
        symlink(&sibling, repo.join("sibling")).expect("sibling alias");
        symlink(&live, repo.join("live")).expect("live alias");
        std::fs::write(
            repo.join(".hallouminate/config.toml"),
            "[[corpus]]\nname = \"alias\"\npaths = [\"alias\", \"sibling\"]\nglobs = [\"**/*.md\"]\n[[corpus]]\nname = \"live\"\npaths = [\"live\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("config");
        std::fs::write(target.join("note.md"), "# Note\n\npr786returnqueue\n").expect("note");
        std::fs::write(sibling.join("sibling.md"), "# Sibling\n\npr786sibling\n")
            .expect("sibling note");
        std::fs::write(live.join("live.md"), "# Live\n\npr786live\n").expect("live note");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.security.allow_repo_paths_outside_root = vec![
            target.display().to_string(),
            sibling.display().to_string(),
            live.display().to_string(),
        ];
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let result = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("alias".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("index must succeed: {result:?}");
        };
        let live_result = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("live".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = live_result else {
            panic!("live index must succeed: {live_result:?}");
        };
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve repo");
        register_runtime_corpora(
            &state,
            Some(&repo.join(".hallouminate/config.toml")),
            &effective.corpora,
            &effective,
        )
        .expect("register root");
        let key = corpus("alias", target.to_str().expect("utf8"), &["**/*.md"])
            .corpus_keys()
            .remove(0);
        let sibling_key = corpus("alias", sibling.to_str().expect("utf8"), &["**/*.md"])
            .corpus_keys()
            .remove(0);
        let live_key = corpus("live", live.to_str().expect("utf8"), &["**/*.md"])
            .corpus_keys()
            .remove(0);
        let store = state
            .resources_for(&effective)
            .await
            .expect("resources")
            .store
            .clone();
        assert_eq!(store.list_files(&key).await.expect("initial rows").len(), 1);
        assert_eq!(
            store
                .list_files(&sibling_key)
                .await
                .expect("initial sibling rows")
                .len(),
            1
        );
        assert_eq!(
            store
                .list_files(&live_key)
                .await
                .expect("initial live rows")
                .len(),
            1
        );
        assert!(
            store
                .corpus_chunk_stats(&key)
                .await
                .expect("initial chunks")
                .total_chunks
                > 0
        );

        std::fs::remove_dir_all(&repo).expect("remove checkout");
        let tracker = TaskTracker::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        std::fs::remove_dir_all(&target).expect("remove target");
        std::fs::remove_dir_all(&sibling).expect("remove sibling");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        std::fs::create_dir(&target).expect("target returns");
        let jobs = state.watch_registry().take_pending_cleanups();
        assert_eq!(jobs.len(), 1, "expired detached cleanup must be queued");
        for job in jobs {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert!(
            store
                .list_files(&sibling_key)
                .await
                .expect("cleaned sibling rows")
                .is_empty()
        );
        assert_eq!(
            store
                .corpus_chunk_stats(&sibling_key)
                .await
                .expect("cleaned sibling chunks")
                .total_chunks,
            0
        );
        assert_eq!(
            store
                .list_files(&live_key)
                .await
                .expect("retained live rows")
                .len(),
            1
        );
        assert!(
            store
                .corpus_chunk_stats(&live_key)
                .await
                .expect("retained live chunks")
                .total_chunks
                > 0
        );
        assert_eq!(
            store.list_files(&key).await.expect("returned rows").len(),
            1
        );
        assert!(
            store
                .corpus_chunk_stats(&key)
                .await
                .expect("returned chunks")
                .total_chunks
                > 0
        );
        std::fs::create_dir(&sibling).expect("fresh sibling");
        std::fs::write(sibling.join("fresh.md"), "# Fresh\n\npr786freshsibling\n")
            .expect("fresh note");
        let fresh_repo = base.join("fresh-repo");
        std::fs::create_dir(&fresh_repo).expect("fresh repo");
        std::fs::create_dir(fresh_repo.join(".git")).expect("fresh git");
        std::fs::create_dir(fresh_repo.join(".hallouminate")).expect("fresh config dir");
        symlink(&sibling, fresh_repo.join("sibling")).expect("fresh alias");
        std::fs::write(
            fresh_repo.join(".hallouminate/config.toml"),
            "[[corpus]]\nname = \"fresh\"\npaths = [\"sibling\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("fresh config");
        let fresh_result = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                fresh_repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("fresh".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = fresh_result else {
            panic!("fresh index must succeed: {fresh_result:?}");
        };
        let fresh_key = corpus("fresh", sibling.to_str().expect("utf8"), &["**/*.md"])
            .corpus_keys()
            .remove(0);
        assert_eq!(
            store
                .list_files(&fresh_key)
                .await
                .expect("fresh rows")
                .len(),
            1
        );
        std::fs::remove_dir_all(&fresh_repo).expect("remove fresh checkout");
        std::fs::remove_dir_all(&sibling).expect("remove fresh sibling");
        std::fs::remove_dir(&target).expect("target disappears again");
        let tracker = TaskTracker::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        for job in state.watch_registry().take_pending_cleanups() {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert!(
            store
                .list_files(&key)
                .await
                .expect("eventual files")
                .is_empty()
        );
        assert_eq!(
            store
                .corpus_chunk_stats(&key)
                .await
                .expect("eventual chunks")
                .total_chunks,
            0
        );
        assert_eq!(
            store
                .list_files(&fresh_key)
                .await
                .expect("surviving fresh rows")
                .len(),
            1
        );
        assert!(
            store
                .corpus_chunk_stats(&fresh_key)
                .await
                .expect("surviving fresh chunks")
                .total_chunks
                > 0
        );
        assert_eq!(
            store
                .list_files(&live_key)
                .await
                .expect("surviving live rows")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn pr_786_config_removal_never_logs_missing_root_retirement() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, repo, _root) = repo_layer_fixture(tmp.path()).await;
        let capture = LogCapture::default();
        let guard = capture.install();
        let retired = state
            .watch_registry()
            .replace_source(
                registry::ConfigSource::RepoLayer(repo.join(".hallouminate/config.toml")),
                vec![],
                std::sync::Arc::new(state.baseline().clone()),
                watch_roots_for,
            )
            .expect("remove config source");
        assert_eq!(retired.len(), 1);
        let tracker = TaskTracker::new();
        for job in retired {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        drop(guard);
        assert!(
            capture
                .events(tracing::Level::INFO, RETIRED_MESSAGE)
                .is_empty(),
            "ConfigRemoval must not claim a missing-root retirement"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pr_786_deferred_missing_root_logs_once_when_admitted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let source = registry::ConfigSource::RepoLayer(base.join("removed-config.toml"));
        let mut occupied = Vec::new();
        for number in 0..64 {
            let root = base.join(format!("occupied-{number}"));
            std::fs::create_dir(&root).expect("occupied root");
            let selected = corpus(
                &format!("occupied-{number}"),
                root.to_str().expect("utf8"),
                &["**/*.md"],
            );
            assert_eq!(
                state.watch_registry().register(
                    source.clone(),
                    selected.clone(),
                    std::sync::Arc::new(cfg.clone()),
                    watch_roots_for(&selected),
                ),
                registry::RegisterOutcome::New,
            );
        }
        occupied.extend(
            state
                .watch_registry()
                .replace_source(
                    source,
                    vec![],
                    std::sync::Arc::new(cfg.clone()),
                    watch_roots_for,
                )
                .expect("occupy cleanup permits"),
        );
        assert_eq!(occupied.len(), 64);
        assert!(
            occupied.iter().all(|job| job._permit.is_some()),
            "all cleanup permits are held"
        );
        let repo = base.join("repo");
        let root = repo.join("wiki");
        std::fs::create_dir_all(&root).expect("wiki");
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        let config_path = repo.join(".hallouminate/config.toml");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"deferred\"\npaths = [\"wiki\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("config");
        let selected = corpus("deferred", root.to_str().expect("utf8"), &["**/*.md"]);
        assert_eq!(
            state.watch_registry().register(
                registry::ConfigSource::RepoLayer(config_path.clone()),
                selected.clone(),
                std::sync::Arc::new(cfg.clone()),
                watch_roots_for(&corpus(
                    "deferred",
                    root.to_str().expect("utf8"),
                    &["**/*.md"]
                )),
            ),
            registry::RegisterOutcome::New,
        );
        let id = state
            .watch_registry()
            .snapshot_roots()
            .iter()
            .find(|(id, _)| id.corpus_key.name == "deferred")
            .expect("deferred id")
            .0
            .clone();
        let key = id.corpus_key.clone();
        let resources = state.resources_for(&cfg).await.expect("resources");
        seed_retired_root_rows(&resources.store, &key).await;
        std::fs::remove_dir_all(&repo).expect("remove repo");
        let capture = LogCapture::default();
        let guard = capture.install();
        let mut pump = PumpState::test_default();
        let mut memo = ReloadFailureMemo::new();
        let tracker = TaskTracker::new();
        let observations = collect_root_observations(&state);
        let observed = observations
            .values()
            .find(|observation| observation.probe.id.corpus_key.name == "deferred")
            .expect("deferred observation");
        match observed.presence {
            registry::RootPresence::Absent => {}
            registry::RootPresence::CheckoutAbsent | registry::RootPresence::Present => {
                panic!("ordinary root must be absent")
            }
        }
        for tick in 0..MISSING_ROOT_RETIRE_TICKS {
            run_reconcile_tick(&state, &mut pump, &tracker, &mut memo);
            assert!(
                state.watch_registry().observation(&id).is_some(),
                "permit cap defers actual retirement at tick {tick}"
            );
        }
        assert!(
            capture
                .events(tracing::Level::INFO, RETIRED_MESSAGE)
                .is_empty(),
            "deferral is not actual retirement"
        );
        drop(occupied);
        run_reconcile_tick(&state, &mut pump, &tracker, &mut memo);
        std::os::unix::fs::symlink(&repo, &repo).expect("ELOOP ancestor");
        assert_eq!(
            std::fs::metadata(&root)
                .expect_err("self-symlink must fail")
                .raw_os_error(),
            Some(libc::ELOOP),
        );
        tracker.close();
        tracker.wait().await;
        assert!(state.watch_registry().observation(&id).is_none());
        assert_eq!(
            resources
                .store
                .corpus_chunk_stats(&key)
                .await
                .expect("rows survive failed attempt")
                .total_chunks,
            1,
        );
        assert_eq!(
            capture.events(tracing::Level::INFO, RETIRED_MESSAGE).len(),
            1,
            "failed cleanup must not repeat the retirement event"
        );
        std::fs::remove_file(&repo).expect("remove ELOOP ancestor");
        let retry = TaskTracker::new();
        run_reconcile_tick(&state, &mut pump, &retry, &mut memo);
        retry.close();
        retry.wait().await;
        drop(guard);
        assert_eq!(
            resources
                .store
                .corpus_chunk_stats(&key)
                .await
                .expect("cleaned chunks")
                .total_chunks,
            0,
        );
        let notices = capture.events(tracing::Level::INFO, RETIRED_MESSAGE);
        assert_eq!(notices.len(), 1, "actual deferred retirement logs once");
        assert_eq!(
            notices[0].get("corpus").map(String::as_str),
            Some("deferred")
        );
        assert_eq!(notices[0].get("root").map(String::as_str), root.to_str());
        assert_eq!(
            notices[0].get("absent_ticks").map(String::as_str),
            Some("3")
        );
    }

    #[cfg(unix)]
    enum Pr786OrdinaryTiming {
        Admitted,
        Parked,
    }

    #[cfg(unix)]
    async fn pr_786_ordinary_successor_survives_old_cleanup(timing: Pr786OrdinaryTiming) {
        use crate::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, IndexRequest};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let repo = base.join("repo");
        let root = repo.join("wiki");
        let note = root.join("note.md");
        let config_path = repo.join(".hallouminate/config.toml");
        let config = "[[corpus]]\nname = \"ordinary\"\npaths = [\"wiki\"]\nglobs = [\"**/*.md\"]\n";
        let create_repo = |marker: &str| {
            std::fs::create_dir_all(&root).expect("wiki");
            std::fs::create_dir(repo.join(".git")).expect("git boundary");
            std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
            std::fs::write(&config_path, config).expect("config");
            std::fs::write(&note, format!("# Note\n\n{marker}\n")).expect("note");
        };
        create_repo("pr786ordinaryold");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let request = || {
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("ordinary".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            )
        };
        let result = crate::dispatch::dispatch(&state, request()).await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("old index must succeed: {result:?}");
        };
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve old repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register old source");
        let key = state.watch_registry().snapshot_roots()[0]
            .0
            .corpus_key
            .clone();
        let store = state
            .resources_for(&effective)
            .await
            .expect("resources")
            .store
            .clone();
        assert_eq!(store.list_files(&key).await.expect("old files").len(), 1);

        let tracker = TaskTracker::new();
        std::fs::remove_dir_all(&repo).expect("remove old repo");
        let mut jobs = Vec::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            let observations = collect_root_observations(&state);
            jobs.extend(
                state
                    .watch_registry()
                    .record_absent_roots(&observations, MISSING_ROOT_RETIRE_TICKS),
            );
        }
        assert!(
            !registered(&state, "ordinary"),
            "third real observation retires old registration"
        );
        assert_eq!(jobs.len(), 1, "ordinary job admitted");
        match timing {
            Pr786OrdinaryTiming::Admitted => {}
            Pr786OrdinaryTiming::Parked => {
                symlink(&repo, &repo).expect("ELOOP ancestor");
                let failed = cleanup_retired_registration(&state, jobs.remove(0))
                    .await
                    .expect("ELOOP must park old job");
                state.watch_registry().park_failed_cleanup(failed);
                std::fs::remove_file(&repo).expect("remove ELOOP ancestor");
            }
        }
        create_repo("pr786ordinarynew");
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve successor");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register exact successor");
        assert_eq!(state.watch_registry().snapshot_roots()[0].0.corpus_key, key);
        let result = crate::dispatch::dispatch(&state, request()).await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("successor index must succeed: {result:?}");
        };
        let query = corpus("ordinary", root.to_str().expect("utf8"), &["**/*.md"]);
        assert!(pr_786_followup_index_contains(&state, &query, "pr786ordinarynew", &note).await);
        std::fs::remove_dir_all(&repo).expect("remove successor repo");
        for _ in 0..2 {
            retire_missing_registrations(&state, &tracker);
        }
        assert!(
            registered(&state, "ordinary"),
            "successor has only two absent observations"
        );
        match timing {
            Pr786OrdinaryTiming::Admitted => {}
            Pr786OrdinaryTiming::Parked => {
                jobs = state.watch_registry().take_pending_cleanups();
            }
        }
        for job in jobs {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert_eq!(
            store.list_files(&key).await.expect("successor files").len(),
            1
        );
        assert!(
            store
                .corpus_chunk_stats(&key)
                .await
                .expect("successor chunks")
                .total_chunks
                > 0
        );
        assert!(
            pr_786_followup_index_contains(&state, &query, "pr786ordinarynew", &note).await,
            "old ordinary cleanup must not delete exact successor rows"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_admitted_ordinary_cleanup_preserves_exact_successor_rows() {
        pr_786_ordinary_successor_survives_old_cleanup(Pr786OrdinaryTiming::Admitted).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_parked_ordinary_cleanup_preserves_exact_successor_rows() {
        pr_786_ordinary_successor_survives_old_cleanup(Pr786OrdinaryTiming::Parked).await;
    }

    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum Pr786OrdinaryPairTiming {
        NoSuccessor,
        Admitted,
        Parked,
        BothReturn,
        ReadyWhileAdmitted,
    }

    #[cfg(unix)]
    async fn pr_786_ordinary_pair_cleanup(timing: Pr786OrdinaryPairTiming) {
        use crate::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, IndexRequest};
        use std::os::unix::fs::symlink;

        let separate_siblings = match timing {
            Pr786OrdinaryPairTiming::BothReturn | Pr786OrdinaryPairTiming::ReadyWhileAdmitted => {
                true
            }
            Pr786OrdinaryPairTiming::NoSuccessor
            | Pr786OrdinaryPairTiming::Admitted
            | Pr786OrdinaryPairTiming::Parked => false,
        };
        let ready_while_admitted = match timing {
            Pr786OrdinaryPairTiming::ReadyWhileAdmitted => true,
            Pr786OrdinaryPairTiming::NoSuccessor
            | Pr786OrdinaryPairTiming::Admitted
            | Pr786OrdinaryPairTiming::Parked
            | Pr786OrdinaryPairTiming::BothReturn => false,
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let a_parent = base.join("a-parent");
        let a = a_parent.join("a");
        let b = base.join("b");
        let c = base.join("c");
        let a_held = base.join("a-held");
        let b_held = base.join("b-held");
        let repo = base.join("repo");
        let repo_held = base.join("repo-held");
        for path in [&a, &b, &repo] {
            std::fs::create_dir_all(path).expect("fixture directory");
        }
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        symlink(&a, repo.join("a")).expect("a alias");
        symlink(&b, repo.join("b")).expect("b alias");
        let config_path = repo.join(".hallouminate/config.toml");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"ordinary_pair\"\npaths = [\"a\", \"b\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("config");
        let a_note = a.join("a.md");
        let b_note = b.join("b.md");
        std::fs::write(&a_note, "# A\n\npr786ordinaryreturna\n").expect("a note");
        std::fs::write(&b_note, "# B\n\npr786ordinaryreturnb\n").expect("b note");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.security.allow_repo_paths_outside_root = vec![
            a.display().to_string(),
            b.display().to_string(),
            c.display().to_string(),
        ];
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let result = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("ordinary_pair".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("initial index must succeed: {result:?}");
        };
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register pair");
        let store = state
            .resources_for(&effective)
            .await
            .expect("resources")
            .store
            .clone();
        let a_query = corpus("ordinary_pair", a.to_str().expect("utf8"), &["**/*.md"]);
        let b_query = corpus("ordinary_pair", b.to_str().expect("utf8"), &["**/*.md"]);
        let a_key = a_query.corpus_keys().remove(0);
        let b_key = b_query.corpus_keys().remove(0);
        assert_eq!(store.list_files(&a_key).await.expect("a rows").len(), 1);
        assert_eq!(store.list_files(&b_key).await.expect("b rows").len(), 1);
        let c_live = if separate_siblings {
            let live_repo = base.join("live-repo");
            std::fs::create_dir(&c).expect("live c root");
            std::fs::create_dir(&live_repo).expect("live repo");
            std::fs::create_dir(live_repo.join(".git")).expect("live git boundary");
            std::fs::create_dir(live_repo.join(".hallouminate")).expect("live config dir");
            symlink(&c, live_repo.join("c")).expect("live c alias");
            let live_config = live_repo.join(".hallouminate/config.toml");
            std::fs::write(
                &live_config,
                "[[corpus]]\nname = \"ordinary_live\"\npaths = [\"c\"]\nglobs = [\"**/*.md\"]\n",
            )
            .expect("live config");
            let c_note = c.join("c.md");
            std::fs::write(&c_note, "# C\n\npr786ordinarylivec\n").expect("live c note");
            let result = crate::dispatch::dispatch(
                &state,
                DaemonRequest::new(
                    live_repo.clone(),
                    DaemonRequestPayload::Index(IndexRequest {
                        corpus: Some("ordinary_live".into()),
                        paths_from: None,
                        strict: false,
                        background: false,
                    }),
                ),
            )
            .await;
            let DaemonResponse::Ok { .. } = result else {
                panic!("live index must succeed: {result:?}");
            };
            let (live_effective, _) = hallouminate_config::resolve_for_cwd(&cfg, &live_repo, None)
                .expect("resolve live repo");
            register_runtime_corpora(
                &state,
                Some(&live_config),
                &live_effective.corpora,
                &live_effective,
            )
            .expect("register live c");
            let c_query = corpus("ordinary_live", c.to_str().expect("utf8"), &["**/*.md"]);
            let c_key = c_query.corpus_keys().remove(0);
            assert_eq!(
                store.list_files(&c_key).await.expect("live c rows").len(),
                1
            );
            Some((c_query, c_key, c_note))
        } else {
            None
        };

        std::fs::rename(&repo, &repo_held).expect("hide checkout");
        std::fs::rename(&a_parent, &a_held).expect("hide a");
        std::fs::rename(&b, &b_held).expect("hide b");
        let tracker = TaskTracker::new();
        let mut jobs = Vec::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            let observations = collect_root_observations(&state);
            jobs.extend(
                state
                    .watch_registry()
                    .record_absent_roots(&observations, MISSING_ROOT_RETIRE_TICKS),
            );
        }
        assert_eq!(
            jobs.len(),
            1,
            "ordinary group admitted after three real misses"
        );
        assert_eq!(jobs[0].roots, vec![a.clone(), b.clone()]);
        match timing {
            Pr786OrdinaryPairTiming::NoSuccessor
            | Pr786OrdinaryPairTiming::BothReturn
            | Pr786OrdinaryPairTiming::ReadyWhileAdmitted
            | Pr786OrdinaryPairTiming::Admitted => {}
            Pr786OrdinaryPairTiming::Parked => {
                symlink(&a_parent, &a_parent).expect("ELOOP at old a ancestor");
                let failed = cleanup_retired_registration(&state, jobs.remove(0))
                    .await
                    .expect("ELOOP must park old ordinary job");
                state.watch_registry().park_failed_cleanup(failed);
                std::fs::remove_file(&a_parent).expect("remove ELOOP");
            }
        }
        match timing {
            Pr786OrdinaryPairTiming::NoSuccessor
            | Pr786OrdinaryPairTiming::BothReturn
            | Pr786OrdinaryPairTiming::ReadyWhileAdmitted => {}
            Pr786OrdinaryPairTiming::Admitted | Pr786OrdinaryPairTiming::Parked => {
                std::fs::rename(&a_held, &a_parent).expect("restore a");
                std::fs::rename(&repo_held, &repo).expect("restore checkout");
                std::fs::create_dir(&c).expect("new c root");
                symlink(&c, repo.join("c")).expect("new c alias");
                let c_note = c.join("c.md");
                std::fs::write(&a_note, "# A\n\npr786ordinarysuccessora\n")
                    .expect("fresh a marker");
                std::fs::write(&c_note, "# C\n\npr786ordinarysuccessorc\n")
                    .expect("fresh c marker");
                std::fs::write(
                    &config_path,
                    "[[corpus]]\nname = \"ordinary_pair\"\npaths = [\"a\", \"c\"]\nglobs = [\"**/*.md\"]\n",
                )
                .expect("partial config");
                reload_repo_layer(
                    &state,
                    &config_path,
                    &tracker,
                    &mut ReloadFailureMemo::new(),
                );
                let (effective, _) = hallouminate_config::resolve_for_cwd(&cfg, &repo, None)
                    .expect("resolve partial repo");
                assert_eq!(effective.corpora.len(), 1);
                assert_eq!(effective.corpora[0].paths.len(), 2);
                let roots = watch_roots_for(&effective.corpora[0]);
                assert!(state.watch_registry().is_registered_unchanged(
                    &registry::ConfigSource::RepoLayer(config_path.clone()),
                    &effective.corpora[0],
                    &std::sync::Arc::new(effective.clone()),
                    &roots,
                ));
                let result = crate::dispatch::dispatch(
                    &state,
                    DaemonRequest::new(
                        repo.clone(),
                        DaemonRequestPayload::Index(IndexRequest {
                            corpus: Some("ordinary_pair".into()),
                            paths_from: None,
                            strict: false,
                            background: false,
                        }),
                    ),
                )
                .await;
                let DaemonResponse::Ok { .. } = result else {
                    panic!("partial index must succeed: {result:?}");
                };
                let c_query = corpus("ordinary_pair", c.to_str().expect("utf8"), &["**/*.md"]);
                let c_key = c_query.corpus_keys().remove(0);
                assert_eq!(
                    store.list_files(&a_key).await.expect("fresh a rows").len(),
                    1
                );
                assert_eq!(
                    store.list_files(&c_key).await.expect("fresh c rows").len(),
                    1
                );
                assert!(
                    pr_786_followup_index_contains(
                        &state,
                        &a_query,
                        "pr786ordinarysuccessora",
                        &a_note
                    )
                    .await
                );
                assert!(
                    pr_786_followup_index_contains(
                        &state,
                        &c_query,
                        "pr786ordinarysuccessorc",
                        &c_note
                    )
                    .await
                );
                std::fs::rename(&a_parent, &a_held).expect("hide fresh a without deleting bytes");
                let jobs = match timing {
                    Pr786OrdinaryPairTiming::NoSuccessor
                    | Pr786OrdinaryPairTiming::BothReturn
                    | Pr786OrdinaryPairTiming::ReadyWhileAdmitted => {
                        panic!("successor branch requires successor")
                    }
                    Pr786OrdinaryPairTiming::Admitted => jobs,
                    Pr786OrdinaryPairTiming::Parked => {
                        state.watch_registry().take_pending_cleanups()
                    }
                };
                for job in jobs {
                    spawn_retired_cleanup(&state, &tracker, job);
                }
                tracker.close();
                tracker.wait().await;
                assert_eq!(
                    store
                        .list_files(&a_key)
                        .await
                        .expect("protected a rows")
                        .len(),
                    1,
                    "old ordinary cleanup must not erase canonical a rows"
                );
                assert!(
                    pr_786_followup_index_contains(
                        &state,
                        &a_query,
                        "pr786ordinarysuccessora",
                        &a_note
                    )
                    .await
                );
                assert_eq!(
                    store
                        .list_files(&b_key)
                        .await
                        .expect("retired b rows")
                        .len(),
                    0
                );
                assert!(
                    !pr_786_followup_index_contains(
                        &state,
                        &b_query,
                        "pr786ordinaryreturnb",
                        &b_note
                    )
                    .await
                );
                assert_eq!(
                    store.list_files(&c_key).await.expect("live c rows").len(),
                    1
                );
                assert!(
                    pr_786_followup_index_contains(
                        &state,
                        &c_query,
                        "pr786ordinarysuccessorc",
                        &c_note
                    )
                    .await
                );
                assert_eq!(
                    std::fs::read_to_string(a_held.join("a/a.md")).expect("a source bytes"),
                    "# A\n\npr786ordinarysuccessora\n"
                );
                return;
            }
        }
        if separate_siblings {
            let Some((c_query, c_key, c_note)) = c_live else {
                panic!("live c fixture is required");
            };
            std::fs::rename(&a_held, &a_parent).expect("a returns before final probe");
            std::fs::rename(&b_held, &b).expect("b returns before final probe");
            for job in jobs {
                spawn_retired_cleanup(&state, &tracker, job);
            }
            tracker.close();
            tracker.wait().await;
            for (key, query, marker, note) in [
                (&a_key, &a_query, "pr786ordinaryreturna", &a_note),
                (&b_key, &b_query, "pr786ordinaryreturnb", &b_note),
            ] {
                assert_eq!(store.list_files(key).await.expect("returned rows").len(), 1);
                assert!(pr_786_followup_index_contains(&state, query, marker, note).await);
            }
            std::fs::rename(&a_parent, &a_held).expect("hide a again");
            let tracker = TaskTracker::new();
            for _ in 0..MISSING_ROOT_RETIRE_TICKS - 1 {
                retire_missing_registrations(&state, &tracker);
                assert_eq!(
                    store
                        .list_files(&a_key)
                        .await
                        .expect("a before threshold")
                        .len(),
                    1
                );
                assert_eq!(
                    store
                        .list_files(&b_key)
                        .await
                        .expect("b before threshold")
                        .len(),
                    1
                );
            }
            retire_missing_registrations(&state, &tracker);
            let jobs = state.watch_registry().take_pending_cleanups();
            assert_eq!(jobs.len(), 1, "third a miss admits one cleanup");
            if ready_while_admitted {
                std::fs::rename(&b, &b_held).expect("hide b while a job is admitted");
                for _ in 0..MISSING_ROOT_RETIRE_TICKS {
                    retire_missing_registrations(&state, &tracker);
                }
                assert_eq!(
                    store.list_files(&b_key).await.expect("b before job").len(),
                    1
                );
            }
            for job in jobs {
                spawn_retired_cleanup(&state, &tracker, job);
            }
            tracker.close();
            tracker.wait().await;
            assert_eq!(
                store
                    .list_files(&a_key)
                    .await
                    .expect("retired a rows")
                    .len(),
                0
            );
            assert!(
                !pr_786_followup_index_contains(&state, &a_query, "pr786ordinaryreturna", &a_note)
                    .await
            );
            assert_eq!(
                store
                    .list_files(&b_key)
                    .await
                    .expect("retained b rows")
                    .len(),
                1
            );
            assert_eq!(
                store.list_files(&c_key).await.expect("live c rows").len(),
                1
            );
            assert!(
                pr_786_followup_index_contains(&state, &c_query, "pr786ordinarylivec", &c_note)
                    .await
            );
            assert!(
                pr_786_followup_index_contains(&state, &b_query, "pr786ordinaryreturnb", &b_note)
                    .await
            );
            let ticket_after_a = state.watch_registry().retired_runtime_count();
            let b_jobs = if !ready_while_admitted {
                std::fs::rename(&b, &b_held).expect("hide b after a cleanup");
                let tracker = TaskTracker::new();
                for _ in 0..MISSING_ROOT_RETIRE_TICKS - 1 {
                    retire_missing_registrations(&state, &tracker);
                    assert_eq!(
                        store
                            .list_files(&b_key)
                            .await
                            .expect("b before threshold")
                            .len(),
                        1
                    );
                    assert!(
                        pr_786_followup_index_contains(
                            &state,
                            &b_query,
                            "pr786ordinaryreturnb",
                            &b_note
                        )
                        .await
                    );
                }
                retire_missing_registrations(&state, &tracker);
                let jobs = state.watch_registry().take_pending_cleanups();
                let count = jobs.len();
                for job in jobs {
                    spawn_retired_cleanup(&state, &tracker, job);
                }
                tracker.close();
                tracker.wait().await;
                count
            } else {
                let tracker = TaskTracker::new();
                let jobs = state.watch_registry().take_pending_cleanups();
                let count = jobs.len();
                for job in jobs {
                    spawn_retired_cleanup(&state, &tracker, job);
                }
                tracker.close();
                tracker.wait().await;
                count
            };
            assert_eq!(
                store
                    .list_files(&b_key)
                    .await
                    .expect("retired b rows")
                    .len(),
                0
            );
            assert!(
                !pr_786_followup_index_contains(&state, &b_query, "pr786ordinaryreturnb", &b_note)
                    .await
            );
            assert_eq!(ticket_after_a, 1, "one ticket remains after A");
            assert_eq!(b_jobs, 1, "B needs one admitted cleanup");
            assert_eq!(state.watch_registry().retired_runtime_count(), 0);
            assert_eq!(
                store.list_files(&c_key).await.expect("live c rows").len(),
                1
            );
            assert!(
                pr_786_followup_index_contains(&state, &c_query, "pr786ordinarylivec", &c_note)
                    .await
            );
            assert_eq!(
                std::fs::read_to_string(&c_note).expect("live c bytes"),
                "# C\n\npr786ordinarylivec\n"
            );
            assert_eq!(
                std::fs::read_to_string(a_held.join("a/a.md")).expect("held a bytes"),
                "# A\n\npr786ordinaryreturna\n"
            );
            assert_eq!(
                std::fs::read_to_string(b_held.join("b.md")).expect("held b bytes"),
                "# B\n\npr786ordinaryreturnb\n"
            );
            return;
        }
        std::fs::rename(&a_held, &a_parent).expect("a returns before final probe");
        for job in jobs {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert_eq!(
            store
                .list_files(&a_key)
                .await
                .expect("returned a rows")
                .len(),
            1
        );
        assert!(
            pr_786_followup_index_contains(&state, &a_query, "pr786ordinaryreturna", &a_note).await
        );
        assert_eq!(
            store
                .list_files(&b_key)
                .await
                .expect("retired b rows")
                .len(),
            0
        );
        assert!(
            !pr_786_followup_index_contains(&state, &b_query, "pr786ordinaryreturnb", &b_note)
                .await
        );
        assert_eq!(
            std::fs::read_to_string(&a_note).expect("returned a bytes"),
            "# A\n\npr786ordinaryreturna\n"
        );

        std::fs::rename(&a_parent, &a_held).expect("a absent again");
        let tracker = TaskTracker::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS - 1 {
            retire_missing_registrations(&state, &tracker);
            assert_eq!(
                store
                    .list_files(&a_key)
                    .await
                    .expect("a before threshold")
                    .len(),
                1
            );
            assert!(
                pr_786_followup_index_contains(&state, &a_query, "pr786ordinaryreturna", &a_note)
                    .await
            );
        }
        retire_missing_registrations(&state, &tracker);
        for job in state.watch_registry().take_pending_cleanups() {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert_eq!(
            store
                .list_files(&a_key)
                .await
                .expect("retired returned a rows")
                .len(),
            0,
            "third fresh absence must delete the returned ordinary root"
        );
        assert!(
            !pr_786_followup_index_contains(&state, &a_query, "pr786ordinaryreturna", &a_note)
                .await
        );
        assert_eq!(
            store
                .list_files(&b_key)
                .await
                .expect("b stays retired")
                .len(),
            0
        );
        assert_eq!(
            std::fs::read_to_string(a_held.join("a/a.md")).expect("held a bytes"),
            "# A\n\npr786ordinaryreturna\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_returned_ordinary_root_retires_after_fresh_absence_sequence() {
        pr_786_ordinary_pair_cleanup(Pr786OrdinaryPairTiming::NoSuccessor).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_admitted_ordinary_partial_successor_preserves_a_rows() {
        pr_786_ordinary_pair_cleanup(Pr786OrdinaryPairTiming::Admitted).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_parked_ordinary_partial_successor_preserves_a_rows() {
        pr_786_ordinary_pair_cleanup(Pr786OrdinaryPairTiming::Parked).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_two_returned_ordinary_siblings_retire_separately() {
        pr_786_ordinary_pair_cleanup(Pr786OrdinaryPairTiming::BothReturn).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_ready_ordinary_sibling_survives_admitted_job() {
        pr_786_ordinary_pair_cleanup(Pr786OrdinaryPairTiming::ReadyWhileAdmitted).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_detached_two_root_group_cleans_only_missing_returned_target() {
        use crate::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, IndexRequest};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let a = base.join("a");
        let b = base.join("b");
        let repo = base.join("repo");
        for path in [&a, &b, &repo] {
            std::fs::create_dir(path).expect("fixture directory");
        }
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        symlink(&a, repo.join("a")).expect("a alias");
        symlink(&b, repo.join("b")).expect("b alias");
        let config_path = repo.join(".hallouminate/config.toml");
        std::fs::write(
            &config_path,
            "[[corpus]]\nname = \"pair\"\npaths = [\"a\", \"b\"]\nglobs = [\"**/*.md\"]\n",
        )
        .expect("config");
        let b_note = b.join("b.md");
        std::fs::write(a.join("a.md"), "# A\n\npr786groupa\n").expect("a note");
        std::fs::write(&b_note, "# B\n\npr786groupb\n").expect("b note");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.security.allow_repo_paths_outside_root =
            vec![a.display().to_string(), b.display().to_string()];
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let result = crate::dispatch::dispatch(
            &state,
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("pair".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            ),
        )
        .await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("real index must succeed: {result:?}");
        };
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register pair");
        let a_key = corpus("pair", a.to_str().expect("utf8"), &["**/*.md"])
            .corpus_keys()
            .remove(0);
        let b_key = corpus("pair", b.to_str().expect("utf8"), &["**/*.md"])
            .corpus_keys()
            .remove(0);
        let store = state
            .resources_for(&effective)
            .await
            .expect("resources")
            .store
            .clone();
        assert_eq!(store.list_files(&a_key).await.expect("a rows").len(), 1);
        assert_eq!(store.list_files(&b_key).await.expect("b rows").len(), 1);

        std::fs::remove_dir_all(&repo).expect("remove checkout");
        let tracker = TaskTracker::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        assert_eq!(state.watch_registry().detached_probes().len(), 1);
        std::fs::remove_dir_all(&a).expect("a absent");
        std::fs::remove_dir_all(&b).expect("b absent");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        assert!(state.watch_registry().detached_probes().is_empty());
        std::fs::create_dir(&a).expect("a returns before cleanup");
        std::fs::create_dir(&b).expect("b returns before cleanup");
        std::fs::write(&b_note, "# B\n\npr786groupb\n").expect("b returns with content");
        let jobs = state.watch_registry().take_pending_cleanups();
        assert_eq!(jobs.len(), 1, "three absent observations queue one group");
        for job in jobs {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        let detached = state.watch_registry().detached_probes();
        assert_eq!(detached.len(), 1, "present roots are rearmed");
        assert_eq!(detached[0].1.len(), 2, "both roots remain in the group");
        assert_eq!(
            store
                .list_files(&a_key)
                .await
                .expect("a rearmed rows")
                .len(),
            1
        );
        assert_eq!(
            store
                .list_files(&b_key)
                .await
                .expect("b rearmed rows")
                .len(),
            1
        );
        std::fs::remove_dir(&a).expect("only a disappears");
        let tracker = TaskTracker::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS - 1 {
            retire_missing_registrations(&state, &tracker);
            assert_eq!(
                store
                    .list_files(&a_key)
                    .await
                    .expect("a rows before threshold")
                    .len(),
                1
            );
            assert!(state.watch_registry().take_pending_cleanups().is_empty());
        }
        retire_missing_registrations(&state, &tracker);
        tracker.close();
        tracker.wait().await;
        assert_eq!(state.watch_registry().detached_probes().len(), 1);
        let jobs = state.watch_registry().take_pending_cleanups();
        assert_eq!(jobs.len(), 1, "only the absent returned root is queued");
        assert_eq!(jobs[0].roots, vec![a.clone()]);
        let tracker = TaskTracker::new();
        for job in jobs {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert!(state.watch_registry().take_pending_cleanups().is_empty());
        assert_eq!(
            store
                .list_files(&a_key)
                .await
                .expect("a deleted rows")
                .len(),
            0
        );
        assert_eq!(
            store
                .list_files(&b_key)
                .await
                .expect("b retained rows")
                .len(),
            1
        );
        assert!(
            !pr_786_followup_index_contains(
                &state,
                &corpus("pair", a.to_str().expect("utf8"), &["**/*.md"]),
                "pr786groupa",
                &a.join("a.md"),
            )
            .await
        );
        assert_eq!(
            std::fs::read_to_string(&b_note).expect("b bytes"),
            "# B\n\npr786groupb\n"
        );
        assert!(
            pr_786_followup_index_contains(
                &state,
                &corpus("pair", b.to_str().expect("utf8"), &["**/*.md"]),
                "pr786groupb",
                &b_note,
            )
            .await,
            "live b content remains indexed"
        );
        let pressure_cfg = std::sync::Arc::new(cfg);
        for number in 0..255 {
            let name = format!("pressure-{number}");
            let candidate = CorpusConfig {
                name: name.clone(),
                paths: vec![],
                globs: vec![],
                exclude: vec![],
                global: false,
            };
            assert_eq!(
                state.watch_registry().register(
                    registry::ConfigSource::RepoLayer(base.join(format!("{name}.toml"))),
                    candidate.clone(),
                    pressure_cfg.clone(),
                    watch_roots_for(&candidate),
                ),
                registry::RegisterOutcome::New,
            );
        }
        let overflow = CorpusConfig {
            name: "overflow".into(),
            paths: vec![],
            globs: vec![],
            exclude: vec![],
            global: false,
        };
        assert_eq!(
            state.watch_registry().register(
                registry::ConfigSource::RepoLayer(base.join("overflow.toml")),
                overflow.clone(),
                pressure_cfg,
                watch_roots_for(&overflow),
            ),
            registry::RegisterOutcome::LimitReached,
            "detached obligation still holds one runtime ticket"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_admitted_group_cleanup_preserves_reordered_successor_rows() {
        use crate::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, IndexRequest};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let a = base.join("a");
        let b = base.join("b");
        let c = base.join("c");
        let repo = base.join("repo");
        for path in [&a, &b, &c, &repo] {
            std::fs::create_dir(path).expect("fixture directory");
        }
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        for (path, name) in [(&a, "a"), (&b, "b"), (&c, "c")] {
            symlink(path, repo.join(name)).expect("alias");
        }
        let config_path = repo.join(".hallouminate/config.toml");
        let old_config =
            "[[corpus]]\nname = \"pair\"\npaths = [\"a\", \"b\", \"c\"]\nglobs = [\"**/*.md\"]\n";
        let new_config =
            "[[corpus]]\nname = \"pair\"\npaths = [\"a\", \"c\", \"b\"]\nglobs = [\"**/*.md\"]\n";
        std::fs::write(&config_path, old_config).expect("old config");
        let note = a.join("a.md");
        std::fs::write(&note, "# A\n\npr786oldgroup\n").expect("old a note");
        std::fs::write(b.join("b.md"), "# B\n\npr786groupb\n").expect("b note");
        std::fs::write(c.join("c.md"), "# C\n\npr786groupc\n").expect("c note");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.security.allow_repo_paths_outside_root = vec![
            a.display().to_string(),
            b.display().to_string(),
            c.display().to_string(),
        ];
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let index = || {
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("pair".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            )
        };
        let result = crate::dispatch::dispatch(&state, index()).await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("old index must succeed: {result:?}");
        };
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve old repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register old roots");
        let query = corpus("pair", a.to_str().expect("utf8"), &["**/*.md"]);
        let key = query.corpus_keys().remove(0);
        let store = state
            .resources_for(&effective)
            .await
            .expect("resources")
            .store
            .clone();
        assert!(pr_786_followup_index_contains(&state, &query, "pr786oldgroup", &note).await);
        let tracker = TaskTracker::new();
        std::fs::remove_dir_all(&repo).expect("remove old checkout");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        assert_eq!(state.watch_registry().detached_probes().len(), 1);
        for path in [&a, &b, &c] {
            std::fs::remove_dir_all(path).expect("remove old root");
        }
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        let admitted = state.watch_registry().take_pending_cleanups();
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].roots.len(), 3);
        let old_token = admitted[0].detached.clone().expect("detached token");

        for path in [&a, &b, &c, &repo] {
            std::fs::create_dir(path).expect("new fixture directory");
        }
        std::fs::create_dir(repo.join(".git")).expect("new git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("new config dir");
        for (path, name) in [(&a, "a"), (&b, "b"), (&c, "c")] {
            symlink(path, repo.join(name)).expect("new alias");
        }
        std::fs::write(&config_path, new_config).expect("new config");
        std::fs::write(&note, "# A\n\npr786newgroup\n").expect("new a note");
        std::fs::write(b.join("b.md"), "# B\n\npr786newgroupb\n").expect("new b note");
        std::fs::write(c.join("c.md"), "# C\n\npr786newgroupc\n").expect("new c note");
        reload_repo_layer(
            &state,
            &config_path,
            &tracker,
            &mut ReloadFailureMemo::new(),
        );
        let (effective, _) = hallouminate_config::resolve_for_cwd(&cfg, &repo, None)
            .expect("resolve reordered repo");
        let roots = watch_roots_for(&effective.corpora[0]);
        assert!(state.watch_registry().is_registered_unchanged(
            &registry::ConfigSource::RepoLayer(config_path.clone()),
            &effective.corpora[0],
            &std::sync::Arc::new(effective.clone()),
            &roots,
        ));
        let result = crate::dispatch::dispatch(&state, index()).await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("successor index must succeed: {result:?}");
        };
        assert!(pr_786_followup_index_contains(&state, &query, "pr786newgroup", &note).await);
        assert_eq!(
            store
                .list_files(&key)
                .await
                .expect("new a rows before cleanup")
                .len(),
            1
        );
        assert!(!old_token.load(std::sync::atomic::Ordering::SeqCst));
        assert!(state.watch_registry().detached_probes().is_empty());
        std::fs::remove_dir_all(&repo).expect("remove new checkout");
        for path in [&a, &b, &c] {
            std::fs::remove_dir_all(path).expect("remove new root");
        }
        for job in admitted {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert_eq!(store.list_files(&key).await.expect("new a rows").len(), 1);
        assert!(
            store
                .corpus_chunk_stats(&key)
                .await
                .expect("new a chunks")
                .total_chunks
                > 0
        );
        assert!(
            pr_786_followup_index_contains(&state, &query, "pr786newgroup", &note).await,
            "an admitted old job cannot delete the reordered successor's new rows"
        );
        for (path, marker) in [(&b, "pr786newgroupb"), (&c, "pr786newgroupc")] {
            let corpus = corpus("pair", path.to_str().expect("utf8"), &["**/*.md"]);
            let key = corpus.corpus_keys().remove(0);
            let file = path.join(format!(
                "{}.md",
                path.file_name().expect("root name").to_string_lossy()
            ));
            assert_eq!(
                store.list_files(&key).await.expect("successor rows").len(),
                1
            );
            assert!(
                store
                    .corpus_chunk_stats(&key)
                    .await
                    .expect("successor chunks")
                    .total_chunks
                    > 0
            );
            assert!(pr_786_followup_index_contains(&state, &corpus, marker, &file).await);
        }
    }

    #[cfg(unix)]
    enum Pr786OldJobTiming {
        Queued,
        Admitted,
    }

    #[cfg(unix)]
    async fn pr_786_exact_successor_survives_old_cleanup(timing: Pr786OldJobTiming) {
        use crate::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, IndexRequest};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let target = base.join("target");
        let repo = base.join("repo");
        std::fs::create_dir(&target).expect("target");
        std::fs::create_dir(&repo).expect("repo");
        std::fs::create_dir(repo.join(".git")).expect("git");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        symlink(&target, repo.join("alias")).expect("alias");
        let config_path = repo.join(".hallouminate/config.toml");
        let config = "[[corpus]]\nname = \"alias\"\npaths = [\"alias\"]\nglobs = [\"**/*.md\"]\n";
        std::fs::write(&config_path, config).expect("config");
        let note = target.join("note.md");
        std::fs::write(&note, "# Note\n\npr786oldindex\n").expect("old note");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.security.allow_repo_paths_outside_root = vec![target.display().to_string()];
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let request = || {
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some("alias".into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            )
        };
        let result = crate::dispatch::dispatch(&state, request()).await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("old index must succeed: {result:?}");
        };
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve old repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register old source");
        let key = state.watch_registry().snapshot_roots()[0]
            .0
            .corpus_key
            .clone();
        let store = state
            .resources_for(&effective)
            .await
            .expect("resources")
            .store
            .clone();
        assert_eq!(store.list_files(&key).await.expect("old files").len(), 1);
        assert!(
            store
                .corpus_chunk_stats(&key)
                .await
                .expect("old chunks")
                .total_chunks
                > 0
        );
        let tracker = TaskTracker::new();
        std::fs::remove_dir_all(&repo).expect("remove old repo");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        assert_eq!(state.watch_registry().detached_probes().len(), 1);
        std::fs::remove_dir_all(&target).expect("remove old target");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        assert!(state.watch_registry().detached_probes().is_empty());
        let mut admitted = Vec::new();
        match timing {
            Pr786OldJobTiming::Queued => {}
            Pr786OldJobTiming::Admitted => {
                admitted = state.watch_registry().take_pending_cleanups();
                assert_eq!(admitted.len(), 1, "old job admitted before successor");
            }
        }

        std::fs::create_dir(&target).expect("new target");
        std::fs::write(&note, "# Note\n\npr786newindex\n").expect("new note");
        std::fs::create_dir(&repo).expect("new repo");
        std::fs::create_dir(repo.join(".git")).expect("new git");
        std::fs::create_dir(repo.join(".hallouminate")).expect("new config dir");
        symlink(&target, repo.join("alias")).expect("new alias");
        std::fs::write(&config_path, config).expect("new config");
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve successor");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register successor");
        assert_eq!(state.watch_registry().snapshot_roots()[0].0.corpus_key, key);
        let result = crate::dispatch::dispatch(&state, request()).await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("successor index must succeed: {result:?}");
        };
        let query = corpus("alias", target.to_str().expect("utf8"), &["**/*.md"]);
        assert!(pr_786_followup_index_contains(&state, &query, "pr786newindex", &note).await);
        std::fs::remove_dir_all(&repo).expect("remove successor repo");
        std::fs::remove_dir_all(&target).expect("remove successor target");
        for _ in 0..2 {
            retire_missing_registrations(&state, &tracker);
        }
        assert_eq!(
            state.watch_registry().snapshot_roots().len(),
            1,
            "successor is not retired"
        );
        match timing {
            Pr786OldJobTiming::Queued => {
                admitted = state.watch_registry().take_pending_cleanups();
            }
            Pr786OldJobTiming::Admitted => {}
        }
        for job in admitted {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert_eq!(
            store.list_files(&key).await.expect("successor files").len(),
            1
        );
        assert!(
            store
                .corpus_chunk_stats(&key)
                .await
                .expect("successor chunks")
                .total_chunks
                > 0
        );
        assert!(
            pr_786_followup_index_contains(&state, &query, "pr786newindex", &note).await,
            "old cleanup must not delete exact successor rows before its own third observation"
        );
    }

    #[cfg(unix)]
    async fn pr_786_partial_successor_survives_old_group_cleanup(timing: Pr786OldJobTiming) {
        use crate::ipc::{DaemonRequest, DaemonRequestPayload, DaemonResponse, IndexRequest};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let external = base.join("external");
        let a = external.join("a");
        let b = external.join("b");
        let a_held = external.join("a-held");
        let b_held = external.join("b-held");
        let repo = base.join("repo");
        for path in [&external, &a, &b, &repo] {
            std::fs::create_dir(path).expect("fixture directory");
        }
        std::fs::create_dir(repo.join(".git")).expect("git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("config dir");
        symlink(&external, repo.join("external")).expect("external alias");
        let config_path = repo.join(".hallouminate/config.toml");
        let old_config = "[[corpus]]\nname = \"pair\"\npaths = [\"external/a\", \"external/b\"]\nglobs = [\"**/*.md\"]\n";
        let successor_name = match timing {
            Pr786OldJobTiming::Queued => "pair",
            Pr786OldJobTiming::Admitted => "replacement",
        };
        let new_config = format!(
            "[[corpus]]\nname = \"{successor_name}\"\npaths = [\"external/a\"]\nglobs = [\"**/*.md\"]\n"
        );
        std::fs::write(&config_path, old_config).expect("old config");
        let a_note = a.join("a.md");
        let b_note = b.join("b.md");
        std::fs::write(&a_note, "# A\n\npr786partialold\n").expect("old a note");
        std::fs::write(&b_note, "# B\n\npr786partialb\n").expect("b note");
        let mut cfg = hallouminate_config::Config::default();
        cfg.embeddings.enabled = false;
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.security.allow_repo_paths_outside_root = vec![external.display().to_string()];
        cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
        let state = DaemonState::open(cfg.clone(), None).await.expect("open");
        let index = |name: &str| {
            DaemonRequest::new(
                repo.clone(),
                DaemonRequestPayload::Index(IndexRequest {
                    corpus: Some(name.into()),
                    paths_from: None,
                    strict: false,
                    background: false,
                }),
            )
        };
        let result = crate::dispatch::dispatch(&state, index("pair")).await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("old index must succeed: {result:?}");
        };
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve old repo");
        register_runtime_corpora(&state, Some(&config_path), &effective.corpora, &effective)
            .expect("register old pair");
        let store = state
            .resources_for(&effective)
            .await
            .expect("resources")
            .store
            .clone();
        let old_a_key = corpus("pair", a.to_str().expect("utf8"), &["**/*.md"])
            .corpus_keys()
            .remove(0);
        let b_key = corpus("pair", b.to_str().expect("utf8"), &["**/*.md"])
            .corpus_keys()
            .remove(0);
        assert_eq!(
            store
                .list_files(&old_a_key)
                .await
                .expect("old a files")
                .len(),
            1
        );
        assert_eq!(
            store.list_files(&b_key).await.expect("old b files").len(),
            1
        );

        let tracker = TaskTracker::new();
        std::fs::remove_dir_all(&repo).expect("remove old checkout");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        assert_eq!(state.watch_registry().detached_probes().len(), 1);
        std::fs::rename(&a, &a_held).expect("hold a bytes");
        std::fs::rename(&b, &b_held).expect("hold b bytes");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        assert!(state.watch_registry().detached_probes().is_empty());
        std::fs::rename(&a_held, &a).expect("restore a bytes");
        std::fs::rename(&b_held, &b).expect("restore b bytes");
        let jobs = state.watch_registry().take_pending_cleanups();
        assert_eq!(jobs.len(), 1, "both absent roots queue one old group");
        for job in jobs {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        let detached = state.watch_registry().detached_probes();
        assert_eq!(detached.len(), 1, "returned old roots rearm");
        assert_eq!(detached[0].1.len(), 2, "both old roots rearm");
        let tracker = TaskTracker::new();
        let mut admitted = Vec::new();
        std::fs::rename(&a, &a_held).expect("hide rearmed a");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        match timing {
            Pr786OldJobTiming::Queued => {}
            Pr786OldJobTiming::Admitted => {
                admitted = state.watch_registry().take_pending_cleanups();
                assert_eq!(admitted.len(), 1, "old a job admitted before partial owner");
                assert_eq!(admitted[0].roots, vec![a.clone()]);
            }
        }
        std::fs::rename(&a_held, &a).expect("restore old a bytes");
        std::fs::create_dir(&repo).expect("restore same checkout");
        std::fs::create_dir(repo.join(".git")).expect("restore git boundary");
        std::fs::create_dir(repo.join(".hallouminate")).expect("restore config dir");
        symlink(&external, repo.join("external")).expect("restore alias");
        std::fs::write(&config_path, &new_config).expect("partial config");
        reload_repo_layer(
            &state,
            &config_path,
            &tracker,
            &mut ReloadFailureMemo::new(),
        );
        let (effective, _) =
            hallouminate_config::resolve_for_cwd(&cfg, &repo, None).expect("resolve partial repo");
        assert_eq!(effective.corpora.len(), 1);
        assert_eq!(effective.corpora[0].paths.len(), 1);
        let roots = watch_roots_for(&effective.corpora[0]);
        assert!(state.watch_registry().is_registered_unchanged(
            &registry::ConfigSource::RepoLayer(config_path.clone()),
            &effective.corpora[0],
            &std::sync::Arc::new(effective.clone()),
            &roots,
        ));
        std::fs::write(&a_note, "# A\n\npr786partialnew\n").expect("new a marker");
        let result = crate::dispatch::dispatch(&state, index(successor_name)).await;
        let DaemonResponse::Ok { .. } = result else {
            panic!("partial index must succeed: {result:?}");
        };
        let query = corpus(successor_name, a.to_str().expect("utf8"), &["**/*.md"]);
        let a_key = query.corpus_keys().remove(0);
        assert_eq!(
            store.list_files(&a_key).await.expect("new a files").len(),
            1
        );
        assert!(
            store
                .corpus_chunk_stats(&a_key)
                .await
                .expect("new a chunks")
                .total_chunks
                > 0
        );
        assert!(pr_786_followup_index_contains(&state, &query, "pr786partialnew", &a_note).await);

        std::fs::rename(&a, &a_held).expect("hide a without deleting bytes");
        for _ in 0..MISSING_ROOT_RETIRE_TICKS - 1 {
            retire_missing_registrations(&state, &tracker);
        }
        assert_eq!(
            state.watch_registry().snapshot_roots().len(),
            1,
            "partial successor has only two missing observations",
        );
        match timing {
            Pr786OldJobTiming::Queued => {
                admitted = state.watch_registry().take_pending_cleanups();
                assert_eq!(admitted.len(), 1, "old a job stayed queued across reload");
                assert_eq!(admitted[0].roots, vec![a.clone()]);
            }
            Pr786OldJobTiming::Admitted => {}
        }
        for job in admitted {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert_eq!(
            store
                .list_files(&a_key)
                .await
                .expect("protected a file map")
                .len(),
            1,
            "old group cannot delete the partial successor's canonical a file map"
        );
        assert!(
            store
                .corpus_chunk_stats(&a_key)
                .await
                .expect("protected a chunks")
                .total_chunks
                > 0
        );
        assert!(
            pr_786_followup_index_contains(&state, &query, "pr786partialnew", &a_note).await,
            "old group cannot erase production-visible partial successor content"
        );
        assert_eq!(
            store
                .list_files(&b_key)
                .await
                .expect("live b file map")
                .len(),
            1
        );
        assert!(
            pr_786_followup_index_contains(
                &state,
                &corpus("pair", b.to_str().expect("utf8"), &["**/*.md"]),
                "pr786partialb",
                &b_note,
            )
            .await
        );
        assert_eq!(
            std::fs::read_to_string(a_held.join("a.md")).expect("a bytes"),
            "# A\n\npr786partialnew\n"
        );
        std::fs::rename(&b, &b_held).expect("hide unowned b bytes");
        let tracker = TaskTracker::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS - 1 {
            retire_missing_registrations(&state, &tracker);
            assert_eq!(
                store
                    .list_files(&b_key)
                    .await
                    .expect("b rows before own threshold")
                    .len(),
                1
            );
        }
        retire_missing_registrations(&state, &tracker);
        let jobs = state.watch_registry().take_pending_cleanups();
        let mut b_job_found = false;
        for job in &jobs {
            if job.roots.contains(&b) {
                b_job_found = true;
            }
        }
        assert!(b_job_found, "unowned b queues after its own third miss");
        for job in jobs {
            spawn_retired_cleanup(&state, &tracker, job);
        }
        tracker.close();
        tracker.wait().await;
        assert_eq!(
            store
                .list_files(&b_key)
                .await
                .expect("retired b file map")
                .len(),
            0
        );
        assert!(
            !pr_786_followup_index_contains(
                &state,
                &corpus("pair", b.to_str().expect("utf8"), &["**/*.md"]),
                "pr786partialb",
                &b_note,
            )
            .await
        );
        assert_eq!(
            std::fs::read_to_string(b_held.join("b.md")).expect("b bytes"),
            "# B\n\npr786partialb\n"
        );

        std::fs::remove_dir_all(&repo).expect("retire partial owner");
        let tracker = TaskTracker::new();
        for _ in 0..MISSING_ROOT_RETIRE_TICKS {
            retire_missing_registrations(&state, &tracker);
        }
        tracker.close();
        tracker.wait().await;
        assert_eq!(
            store
                .list_files(&a_key)
                .await
                .expect("retired a file map")
                .len(),
            0
        );
        assert_eq!(
            store
                .list_files(&old_a_key)
                .await
                .expect("original a file map")
                .len(),
            0
        );
        assert_eq!(
            std::fs::read_to_string(a_held.join("a.md")).expect("a bytes after retirement"),
            "# A\n\npr786partialnew\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_queued_partial_successor_preserves_canonical_a_rows() {
        pr_786_partial_successor_survives_old_group_cleanup(Pr786OldJobTiming::Queued).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_admitted_partial_successor_other_corpus_preserves_canonical_a_rows() {
        pr_786_partial_successor_survives_old_group_cleanup(Pr786OldJobTiming::Admitted).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_queued_old_cleanup_preserves_exact_successor_rows() {
        pr_786_exact_successor_survives_old_cleanup(Pr786OldJobTiming::Queued).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pr_786_admitted_old_cleanup_preserves_exact_successor_rows() {
        pr_786_exact_successor_survives_old_cleanup(Pr786OldJobTiming::Admitted).await;
    }
}
