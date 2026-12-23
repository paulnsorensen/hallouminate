//! Shared daemon state: baseline configuration, per-request LanceDB resources,
//! mutation locks, the global write lane, and lifecycle accounting.
//!
//! Lock acquisition rule (enforced by every mutating dispatcher):
//!
//!   corpus lock → write_lane permit
//!
//! Never the other way around. The per-corpus mutex serializes everything
//! that touches one corpus's markdown + LanceDB rows so concurrent writes
//! to the same corpus see a coherent ordering. The global write-lane
//! semaphore (one permit) further serializes the actual on-disk mutation +
//! LanceDB commit so we never hit LanceDB's retry-limit warning around
//! many simultaneous writers.
//!
//! `acquire_mutation_guard` still hands out both locks together for
//! read-modify-write handlers (`handle_add_markdown`, `handle_index`) where
//! the whole operation is cheap and atomic. The catch-up scan/plan/apply
//! path (`dispatch::catch_up_corpus`) is different: scanning disk and
//! diffing against the store can be slow and touches nothing shared, so
//! those callers hold only `lock_corpus` across scan + plan and call
//! `acquire_write_lane` themselves just before `apply`, once there is
//! confirmed work to do. The corpus lock is held continuously from scan
//! through apply, so no other *corpus-locked* writer can interleave; only
//! the lane acquisition — the part that actually needs cross-corpus
//! serialization — moves later. The GC sweep in `maintenance::gc_delete` is
//! the deliberate exception: it takes only the write lane, so its row
//! deletions can land between another writer's scan and apply. That is safe
//! because GC only removes rows already proven unreferenced by the scan that
//! produced its candidate list.
//!
//! The maintenance-debt gate (`backpressure::await_debt_gate`) runs before
//! any of this: every catch-up call site clears the gate before calling
//! `lock_corpus`, so a bounded Hard-debt block never holds a corpus lock
//! that would head-of-line-block an unrelated mutation on the same corpus.
//!
//! Stores, tokenizers, and embedders are cached by effective request config.
//! A baseline embedder that fails during startup remains retryable: the next
//! normal request for that resource key initializes and installs it in place.

use std::collections::HashMap;
use std::hash::Hash;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

#[cfg(test)]
use std::sync::Condvar;
#[cfg(test)]
use tokio::sync::Notify;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::pressure::IoPressureProbe;
#[cfg(not(target_os = "linux"))]
use super::pressure::NoPressureSignal;
#[cfg(target_os = "linux")]
use super::pressure::PsiProbe;

use hallouminate_adapters::{
    EmbedBatch, Embedder, FastembedCrossencoder, LanceStore, StoreLockGuard, StoreLockOwner,
};
use hallouminate_config::Config;
use hallouminate_domain::common::{CorpusConfig, CorpusKey, HallouminateError, expand_tilde};
use hallouminate_domain::corpus::{Tokenizer, load_tokenizer, missing_roots};
use hallouminate_domain::indexer::{HandlerRegistry, SearchHit, index_corpus};
use hallouminate_domain::search::{Crossencoder, canonical_crossencoder_model};

use super::ladder::LadderAction;
use super::maintenance::{DeferReason, maintenance_loop};
use super::supervisor::SupervisorAction;

pub(crate) const CHUNK_BUDGET_TOKENS: usize = 384;

/// Maximum number of daemon-wide Ground coverage checks that may run at once.
pub(crate) const MAX_CONCURRENT_COVERAGE_CHECKS: usize = 6;

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct CoverageProbe {
    active_store: Arc<AtomicUsize>,
    max_store: Arc<AtomicUsize>,
    requested_store: Arc<AtomicUsize>,
    store_release: Arc<tokio::sync::watch::Sender<bool>>,
    active_walk: Arc<AtomicUsize>,
    max_walk: Arc<AtomicUsize>,
    walk_release: Arc<(StdMutex<bool>, Condvar)>,
}

#[cfg(test)]
impl Default for CoverageProbe {
    fn default() -> Self {
        Self {
            active_store: Arc::new(AtomicUsize::new(0)),
            max_store: Arc::new(AtomicUsize::new(0)),
            requested_store: Arc::new(AtomicUsize::new(0)),
            store_release: Arc::new(tokio::sync::watch::channel(true).0),
            active_walk: Arc::new(AtomicUsize::new(0)),
            max_walk: Arc::new(AtomicUsize::new(0)),
            walk_release: Arc::new((StdMutex::new(true), Condvar::new())),
        }
    }
}

#[cfg(test)]
pub(crate) struct CoveragePhaseGuard {
    active: Arc<AtomicUsize>,
    activity: Arc<(StdMutex<bool>, Condvar)>,
}

#[cfg(test)]
impl Drop for CoveragePhaseGuard {
    fn drop(&mut self) {
        let (activity, wake) = &*self.activity;
        let _activity = activity.lock().expect("coverage probe lock");
        self.active.fetch_sub(1, Ordering::SeqCst);
        wake.notify_all();
    }
}

#[cfg(test)]
impl CoverageProbe {
    fn enter(
        active: &Arc<AtomicUsize>,
        maximum: &Arc<AtomicUsize>,
        activity: &Arc<(StdMutex<bool>, Condvar)>,
    ) -> CoveragePhaseGuard {
        let (activity_lock, wake) = &**activity;
        let _activity = activity_lock.lock().expect("coverage probe lock");
        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
        maximum.fetch_max(current, Ordering::SeqCst);
        wake.notify_all();
        CoveragePhaseGuard {
            active: Arc::clone(active),
            activity: Arc::clone(activity),
        }
    }

    pub(crate) fn enter_store(&self) -> CoveragePhaseGuard {
        Self::enter(&self.active_store, &self.max_store, &self.walk_release)
    }

    pub(crate) fn enter_walk(&self) -> CoveragePhaseGuard {
        Self::enter(&self.active_walk, &self.max_walk, &self.walk_release)
    }

    pub(crate) fn block_walk(&self) {
        let (release, _) = &*self.walk_release;
        *release.lock().expect("coverage probe lock") = false;
    }

    pub(crate) fn release_walk(&self) {
        let (release, wake) = &*self.walk_release;
        *release.lock().expect("coverage probe lock") = true;
        wake.notify_all();
    }

    pub(crate) fn wait_for_walk_release(&self) {
        let (release, wake) = &*self.walk_release;
        let mut released = release.lock().expect("coverage probe lock");
        while !*released {
            released = wake.wait(released).expect("coverage probe lock");
        }
    }

    pub(crate) fn wait_for_active_walks(&self, expected: usize) -> bool {
        let (activity, wake) = &*self.walk_release;
        let mut activity = activity.lock().expect("coverage probe lock");
        while self.active_walk.load(Ordering::SeqCst) < expected && !*activity {
            activity = wake.wait(activity).expect("coverage probe lock");
        }
        self.active_walk.load(Ordering::SeqCst) >= expected
    }

    pub(crate) fn active_walk(&self) -> usize {
        self.active_walk.load(Ordering::SeqCst)
    }

    pub(crate) fn max_walk(&self) -> usize {
        self.max_walk.load(Ordering::SeqCst)
    }

    pub(crate) fn max_store(&self) -> usize {
        self.max_store.load(Ordering::SeqCst)
    }

    pub(crate) fn note_store_request(&self) {
        self.requested_store.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn requested_store(&self) -> usize {
        self.requested_store.load(Ordering::SeqCst)
    }

    pub(crate) fn block_store(&self) {
        self.store_release.send_replace(false);
    }

    pub(crate) fn release_store(&self) {
        self.store_release.send_replace(true);
    }

    pub(crate) async fn wait_for_store_release(&self) {
        let mut receiver = self.store_release.subscribe();
        let _released = receiver.wait_for(|released| *released).await;
    }
}
/// Backup ground-store directories (`<ground>.bak-v{N}`, left behind by
/// `move_stale_store` on a schema-version rebuild) older than this are
/// pruned at daemon boot; they're recoverable-until-pruned, not permanent.
pub(crate) const STALE_BACKUP_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

/// Monotonic seconds elapsed since process start (`Instant`-based), not
/// wall-clock Unix time — a clock step (NTP correction, manual clock change)
/// can't make idle accounting exit early or postpone exit until the clock
/// catches up.
fn monotonic_secs() -> u64 {
    PROCESS_START.get_or_init(Instant::now).elapsed().as_secs()
}

async fn init_embedder(
    model: &str,
    quantized: bool,
    cache_dir: PathBuf,
) -> anyhow::Result<Box<dyn EmbedBatch>> {
    let model = model.to_owned();
    tokio::task::spawn_blocking(move || Embedder::try_new(&model, quantized, &cache_dir))
        .await
        .map_err(|e| anyhow::anyhow!("embedder initialization task failed: {e}"))?
        .map(|embedder| Box::new(embedder) as Box<dyn EmbedBatch>)
        .map_err(|e| anyhow::anyhow!("init embedder: {e}"))
}

fn is_idle(last_use_secs: u64, now_secs: u64, idle_secs: u64) -> bool {
    now_secs.saturating_sub(last_use_secs) >= idle_secs
}

/// Map of key → per-key async mutex, created on first use. Two callers
/// holding the same key serialize on its mutex; distinct keys never collide.
/// Backs both the per-corpus write lock (keyed by `CorpusKey`) and the
/// per-`ResourceKey` build lock in `resources_for`. For corpus writes, every
/// mutating handler also takes the single-permit global `write_lane` (see
/// `DaemonStateInner.write_lane`), so cross-corpus writes still serialize at
/// the lane while reads through different corpora run freely.
struct KeyedLockMap<K> {
    inner: Mutex<HashMap<K, Arc<Mutex<()>>>>,
}

impl<K> Default for KeyedLockMap<K> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash> KeyedLockMap<K> {
    async fn lock<Q>(&self, key: &Q) -> OwnedMutexGuard<()>
    where
        Q: ToOwned<Owned = K> + ?Sized,
    {
        let mutex = {
            let mut map = self.inner.lock().await;
            map.entry(key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        mutex.lock_owned().await
    }
}

/// Every lock key a whole-corpus operation must hold. A corpus with no
/// configured root still gets one key (empty root) so it keeps mutual
/// exclusion by name.
pub(crate) fn corpus_lock_keys(corpus: &CorpusConfig) -> Vec<CorpusKey> {
    let keys = corpus.corpus_keys();
    if keys.is_empty() {
        return vec![CorpusKey {
            name: corpus.name.clone(),
            canonical_root: PathBuf::new(),
        }];
    }
    keys
}

/// The lock key a single-file operation at `path` must hold: the root that
/// owns `path`, or every key of the corpus when no root owns it.
pub(crate) fn path_lock_keys(corpus: &CorpusConfig, path: &Path) -> Vec<CorpusKey> {
    let Some(key) = corpus.corpus_key_for_path(path) else {
        return corpus_lock_keys(corpus);
    };
    vec![key]
}

/// Key identifying one distinct resource set: a `[storage].ground_dir` +
/// `[embeddings]` combination. Repo-layer config resolved per request
/// selects (or lazily builds) the `RequestResources` entry for its key, so
/// overriding any of these fields takes effect on the very next request
/// with no daemon restart.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ResourceKey {
    ground_dir: PathBuf,
    model: String,
    quantized: bool,
    enabled: bool,
}

impl ResourceKey {
    fn from_config(cfg: &Config) -> Self {
        Self {
            ground_dir: canonical_ground_dir(expand_tilde(&cfg.storage.ground_dir)),
            model: cfg.embeddings.model.clone(),
            quantized: cfg.embeddings.quantized,
            enabled: cfg.embeddings.enabled,
        }
    }
}

/// Resolves symlinks and `..` in the longest existing prefix of `path`, so
/// the resource key, the in-process ground lock, and the store lock agree on
/// store identity even before the directory exists.
fn canonical_ground_dir(path: PathBuf) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path.as_path();
    loop {
        if let Ok(real) = existing.canonicalize() {
            return missing
                .iter()
                .rev()
                .fold(real, |real, part| real.join(part));
        }
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            return path;
        };
        missing.push(name);
        existing = parent;
    }
}

type CrossencoderInitializer =
    Box<dyn Fn() -> hallouminate_domain::common::Result<Box<dyn Crossencoder>> + Send + Sync>;

struct CrossencoderSlot {
    model: Option<Box<dyn Crossencoder>>,
    initialize: CrossencoderInitializer,
}

fn crossencoder_initializer(model_name: String, cache_dir: PathBuf) -> CrossencoderInitializer {
    Box::new(move || {
        FastembedCrossencoder::try_new(&model_name, &cache_dir)
            .map(|model| Box::new(model) as Box<dyn Crossencoder>)
            .map_err(|error| {
                HallouminateError::Embed(format!("init crossencoder ({model_name}): {error}"))
            })
    })
}

/// Resources effective for one repo-layer config, cached by resource key.
pub struct RequestResources {
    pub store: Arc<LanceStore>,
    pub tokenizer: Tokenizer,
    pub embeddings_enabled: bool,
    pub ground_dir: PathBuf,
}

/// Owned daemon state. Cheap to clone (`Arc` inside); one instance lives for
/// the lifetime of the daemon process.
#[derive(Clone)]
pub struct DaemonState {
    inner: Arc<DaemonStateInner>,
}

struct DaemonStateInner {
    /// Boot-time baseline, not the per-request effective config.
    ///
    /// Built once from XDG + `--config PATH` at daemon startup and frozen
    /// for the process lifetime. Per-request handling layers repo-discovery
    /// (`.hallouminate/config.toml` walk from the request's `cwd`) on top of
    /// this via `Config::resolve_for_cwd` in the dispatcher — the baseline
    /// never changes once the daemon is running.
    baseline: Arc<Config>,
    /// Source path of the baseline (the XDG config path or the `--config
    /// PATH` override). Threaded into `resolve_for_cwd` so scalar-conflict
    /// diagnostics name the actual file that owns the baseline value, per
    /// AC #7 of `.cheese/specs/repo-config-discovery.md`. `None` when the
    /// daemon was booted without a known source (e.g. tests that construct
    /// a `Config` programmatically).
    baseline_xdg_path: Option<PathBuf>,
    /// Resources (store/tokenizer/embedder) for the boot baseline's
    /// `ResourceKey`. `watch.rs` and boot-time sweeps key off this instead
    /// of the per-request map since they have no per-request effective
    /// config to resolve.
    baseline_resources: Arc<RequestResources>,
    /// Per-request resource cache, keyed by `(ground_dir, model, quantized,
    /// enabled)`. A repo-layer config that overrides any of these fields
    /// gets its own entry lazily built by `resources_for` on first use, so
    /// the override takes effect on the very next request with no daemon
    /// restart — while requests sharing a key share one `LanceStore`/
    /// embedder/tokenizer set, never opening two store handles on the same
    /// directory.
    resources: Mutex<HashMap<ResourceKey, Arc<RequestResources>>>,
    /// Per-`ResourceKey` build lock. `resources_for` holds the matching key
    /// lock while opening a store so two requests never open the same ground
    /// dir concurrently (the single-open-per-ground-dir invariant), without
    /// holding the `resources` map lock across that async open.
    resource_build_locks: KeyedLockMap<ResourceKey>,
    #[cfg(test)]
    resource_lookup_pause: StdMutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    /// Per-ground-dir lock. Two `ResourceKey`s can name one ground dir, so
    /// the stale-store check, move, and open serialize on the dir itself.
    ground_dir_locks: KeyedLockMap<PathBuf>,
    store_lock_owner: StoreLockOwner,
    corpus_locks: KeyedLockMap<CorpusKey>,
    write_lane: Arc<Semaphore>,
    /// In-flight corpus walks shared by concurrent `ground` requests. Every
    /// walk takes a permit from the daemon-wide coverage gate.
    scan_cache: crate::scan_cache::ScanCache,
    /// Daemon-wide cap on concurrent store listings for coverage checks.
    coverage_listing_gate: Semaphore,
    #[cfg(test)]
    coverage_probe: Arc<CoverageProbe>,
    /// Lazy-loaded crossencoder rerankers, keyed by canonical model name.
    /// Each model has an independent slot, constructed on its first rerank.
    /// The map lock guards only a synchronous entry lookup, never an await.
    crossencoders: StdMutex<HashMap<&'static str, Arc<StdMutex<CrossencoderSlot>>>>,
    /// Monotonic (`Instant`-based) seconds-since-process-start timestamp of
    /// the last inference-bearing work: a completed `IdleClock::Restart`
    /// unit plus crossencoder acquire and guard drop. A timed-out rerank can
    /// drop its blocking task's guard later and stamp the clock after the
    /// request response. Idle-exit (server.rs) fires when this is quiet for
    /// `[daemon].idle_exit_secs` and no connection is active (ADR-003).
    last_activity_secs: Arc<AtomicU64>,
    /// Count of connection handlers in flight. Idle-exit defers while non-zero
    /// so the daemon never exits mid-request (ADR-003).
    active_connections: Arc<AtomicUsize>,
    /// Per-class activity clock (WorkClass::External), stored alongside
    /// `last_activity_secs` (the aggregate). Maintenance-defer eligibility
    /// reads this clock only (ADR daemon-rework-002) so internal housekeeping
    /// cannot starve maintenance; idle-exit keeps reading the aggregate.
    external_last_activity_secs: Arc<AtomicU64>,
    /// Per-class activity clock (WorkClass::Internal). Stamped by the same
    /// `touch_activity` path but read by no predicate today -- kept for
    /// curd 9's status snapshot.
    internal_last_activity_secs: Arc<AtomicU64>,
    /// Per-class in-flight count (WorkClass::External), stored alongside
    /// `active_connections` (the aggregate). Read by maintenance-defer
    /// eligibility (ADR daemon-rework-002); idle-exit reads the aggregate.
    active_external_connections: Arc<AtomicUsize>,
    /// Per-class in-flight count (WorkClass::Internal). Read by no predicate
    /// today -- kept for curd 9's status snapshot.
    active_internal_connections: Arc<AtomicUsize>,
    /// Consecutive-defer streak the maintenance loop is on right now
    /// (relocated from a loop-local in maintenance.rs so curd 9's status
    /// surface and the ladder (curd 1) can read it). Reset once per outer
    /// pass via `reset_defer_count`; the observable WARN-at-11 behaviour is
    /// unchanged, only the storage moved.
    defer_count: AtomicU32,
    /// Whether superseded store versions may still await a prune, so the
    /// maintenance loop must re-read debt. An idle daemon keeps it `false`
    /// and reads nothing.
    debt_unsettled: std::sync::atomic::AtomicBool,
    /// Whether a maintenance pass holds the write lane now. A pass can hold it
    /// for longer than `watchdog_stall_secs` and beats its own heartbeat, so
    /// the watcher pump sets its work aside instead of waiting.
    maintenance_in_lane: std::sync::atomic::AtomicBool,
    /// Watcher activity counters (events admitted, reindex passes
    /// completed, and reindexes that upserted nothing) -- additive storage
    /// for curd 9's status surface.
    watcher_counters: WatcherCounters,
    /// Most recent in-process ladder trip. Supervisor and churn writes may
    /// wait for this lock; watchdog writes are best-effort because abort must
    /// never wait. Durable watchdog history lives in its trip-state file.
    last_ladder_trip: std::sync::Mutex<Option<LadderTrip>>,
    /// Supervisor owning the daemon's five long-lived loops (G5). Holds the
    /// escalation hook below; loops route through `supervisor().spawn(..)`
    /// at their existing spawn sites.
    supervisor: Arc<super::supervisor::Supervisor>,
    /// Per-task heartbeat epochs bumped by the supervised loops and polled
    /// by the watchdog (server.rs); snapshot surface for `daemon status`.
    heartbeat: Arc<super::heartbeat::HeartbeatRegistry>,
    /// Retained so shutdown drains maintenance before releasing the daemon flock.
    maintenance_task: Mutex<Option<JoinHandle<()>>>,
    /// Live-registration ledger backing the watcher pump (baseline +
    /// runtime-discovered corpus roots). See `watch::registry`.
    watch_registry: Arc<super::watch::WatchRegistry>,
    /// Shutdown signal shared by the accept loop, the IPC `Shutdown`
    /// dispatcher, and the SIGINT/SIGTERM handlers. Cancelling it breaks the
    /// `serve_on_listener` select and triggers flock-drop + socket cleanup.
    shutdown: CancellationToken,
    /// Test override for the uid that mutating peers must match.
    #[cfg(unix)]
    authorized_uid: std::sync::OnceLock<u32>,
    /// Test override that makes the mutation gate read `Hard` maintenance debt.
    hard_debt_forced: std::sync::atomic::AtomicBool,
    /// Requests that connection handlers started to dispatch.
    #[cfg(feature = "test-hooks")]
    dispatched: std::sync::atomic::AtomicU64,
}

/// Both guards a mutating handler takes in the documented
/// `corpus keys → write_lane` order. Dropping it releases the write-lane
/// permit first, then the corpus-key locks; that matches the acquisition
/// order's inverse and keeps the per-key serial chain visible to the next
/// waiter.
pub struct MutationGuard {
    // Drop order: `_permit` first, then `_corpus`. The fields are private to
    // make the order an invariant rather than a convention.
    _permit: OwnedSemaphorePermit,
    _corpus: Vec<OwnedMutexGuard<()>>,
}

impl MutationGuard {
    /// Constructs a guard from its held locks. `pub(super)` so only
    /// `backpressure::acquire` (the sole place that assembles a
    /// `MutationGuard`) can build one -- the private fields above stay an
    /// invariant, not a convention, for every other caller in the crate.
    pub(super) fn new(permit: OwnedSemaphorePermit, corpus: Vec<OwnedMutexGuard<()>>) -> Self {
        Self {
            _permit: permit,
            _corpus: corpus,
        }
    }
}

/// Which subsystem is driving a connection/activity stamp (ADR daemon-
/// rework-002): client RPC handlers are `External`; watcher batches,
/// boot catch-up indexing, and the maintenance tick are `Internal`.
/// Maintenance-defer eligibility gates on `External` signals only --
/// housekeeping never defers housekeeping -- while idle-exit gates on both
/// classes via the aggregate counter/clock (ADR daemon-idle-exit-003).
/// Every `enter_connection` caller must name its class explicitly; the
/// `every_enter_connection_call_site_declares_a_work_class` source-pin
/// keeps a defaulted or wrapper call site from sneaking in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkClass {
    External,
    Internal,
}

/// Effect of one completed unit of work on the idle-exit window (ADR
/// daemon-idle-exit-004). Idle-exit exists to reclaim inference memory, so
/// only inference-bearing work restarts the window. Cheap work keeps it;
/// its `ConnectionGuard` still defers exit while the work is in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleClock {
    Restart,
    Keep,
}

/// Decrements the daemon's active-connection count when dropped. Held by a
/// connection handler task for its whole lifetime so idle-exit sees a non-zero
/// count for the duration of every in-flight request (ADR-003).
pub struct ConnectionGuard {
    active: Arc<AtomicUsize>,
    class_active: Arc<AtomicUsize>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
        self.class_active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Watcher activity counters (ADR daemon-rework seed 4): raw notify events
/// admitted per debounced batch, completed reindex passes, and reindexes
/// that upserted no rows (`ApplyStats::files_upserted == 0`).
#[derive(Debug, Default)]
struct WatcherCounters {
    events: AtomicU64,
    reindexes: AtomicU64,
    noop_reindexes: AtomicU64,
}

/// Snapshot of the most recent ladder trip: which escalation action fired
/// and when (monotonic seconds). Written by the churn ladder (`watch.rs`),
/// the supervisor's RestartTask escalation hook (`state.rs`), and the
/// watchdog's stall-triggered WatchdogTrip (`server.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LadderTrip {
    pub(crate) action: LadderAction,
    pub(crate) at_secs: u64,
}

impl DaemonState {
    pub async fn open(cfg: Config, xdg_path: Option<PathBuf>) -> anyhow::Result<Self> {
        Self::open_with_owner(cfg, xdg_path, StoreLockOwner::for_process()).await
    }

    pub(crate) async fn open_with_socket(
        cfg: Config,
        xdg_path: Option<PathBuf>,
        socket: PathBuf,
    ) -> anyhow::Result<Self> {
        Self::open_with_owner(cfg, xdg_path, StoreLockOwner::for_daemon(socket)).await
    }

    async fn open_with_owner(
        cfg: Config,
        xdg_path: Option<PathBuf>,
        store_lock_owner: StoreLockOwner,
    ) -> anyhow::Result<Self> {
        let ground_dir = expand_tilde(&cfg.storage.ground_dir);
        let store_lock = LanceStore::lock(&ground_dir, &store_lock_owner).await?;
        let stale = check_ground_dir(&cfg, &ground_dir).await?;

        // Model construction and ONNX session setup are synchronous and
        // CPU-heavy. Keep them off Tokio's async worker capacity.
        let cache_dir = expand_tilde(&cfg.embeddings.cache_dir);
        let embedder: Option<Box<dyn EmbedBatch>> = if cfg.embeddings.enabled {
            match init_embedder(
                &cfg.embeddings.model,
                cfg.embeddings.quantized,
                cache_dir.clone(),
            )
            .await
            {
                Ok(embedder) => Some(embedder),
                Err(e) => {
                    tracing::warn!(
                        target: "hallouminate::daemon",
                        model = %cfg.embeddings.model,
                        error = %e,
                        "embedder unavailable at startup; the next request will retry initialization",
                    );
                    None
                }
            }
        } else {
            None
        };
        let tokenizer = load_tokenizer(&cfg.embeddings.model)
            .map_err(|e| anyhow::anyhow!("load tokenizer for {}: {e}", cfg.embeddings.model))?;

        // Metadata validation happened before model ownership moved into the
        // store, so stale-schema recovery reuses this single ONNX session.
        // Boot rebuilds a stale store inline, before the watchdog arms.
        let store =
            open_boot_store(&cfg, &ground_dir, stale, embedder, &tokenizer, store_lock).await?;
        prune_stale_backups_logged(&ground_dir).await;
        // Keep model construction lazy. The rerank blocking-pool task owns
        // construction and the per-model slot for the configured deadline.
        let crossencoders = StdMutex::new(HashMap::new());
        let shutdown = CancellationToken::new();
        let last_activity = Arc::new(AtomicU64::new(monotonic_secs()));
        let store = Arc::new(store);
        let write_lane = Arc::new(Semaphore::new(1));
        #[cfg(test)]
        let coverage_probe = Arc::new(CoverageProbe::default());
        let coverage_listing_gate = Semaphore::new(MAX_CONCURRENT_COVERAGE_CHECKS);
        let scan_cache = crate::scan_cache::ScanCache::new(
            crate::scan_cache::SCAN_BUDGET,
            Arc::new(Semaphore::new(MAX_CONCURRENT_COVERAGE_CHECKS)),
            crate::scan_cache::corpus_scanner(
                #[cfg(test)]
                Arc::clone(&coverage_probe),
            ),
        );

        // #161's idle eviction is deleted (ADR-001): dropping the ONNX session
        // released nothing (the CPU BFCArena retains its extents), so each
        // evict->reload cycle stacked a fresh arena. Idle-exit (server.rs)
        // reclaims memory by exiting the whole process instead. The config
        // field still parses; warn when it was set to a non-default value so
        // operators migrate to `[daemon].idle_exit_secs`.
        if cfg.embeddings.idle_evict_secs
            != hallouminate_config::EmbeddingsConfig::default().idle_evict_secs
        {
            tracing::warn!(
                target: "hallouminate::daemon",
                idle_evict_secs = cfg.embeddings.idle_evict_secs,
                "embeddings.idle_evict_secs is deprecated and does nothing; \
                 set [daemon].idle_exit_secs to control idle-exit instead",
            );
        }

        let baseline_key = ResourceKey {
            ground_dir: canonical_ground_dir(ground_dir.clone()),
            model: cfg.embeddings.model.clone(),
            quantized: cfg.embeddings.quantized,
            enabled: cfg.embeddings.enabled,
        };
        let baseline_resources = Arc::new(RequestResources {
            store,
            tokenizer,
            embeddings_enabled: cfg.embeddings.enabled,
            ground_dir,
        });
        let mut resources_map = HashMap::new();
        resources_map.insert(baseline_key, Arc::clone(&baseline_resources));

        let maintenance_interval_secs = cfg.daemon.maintenance_interval_secs;
        let restart_cap = cfg.daemon.restart_intensity_cap;
        let restart_window = Duration::from_secs(cfg.daemon.restart_intensity_window_secs);
        let heartbeat = Arc::new(super::heartbeat::HeartbeatRegistry::default());
        // Invented defaults, no existing analog in debt.rs.
        let ladder = super::ladder::Ladder {
            warn_at: 3,
            act_at: 5,
            action: SupervisorAction::RestartCurrentTask,
        };
        let state = DaemonState {
            // `new_cyclic`: the escalation hook records trips into the very
            // `DaemonStateInner` being constructed (so `daemon status`
            // reports them); a `Weak` breaks the ownership cycle.
            inner: Arc::new_cyclic(|weak: &std::sync::Weak<DaemonStateInner>| {
                let weak = weak.clone();
                let escalate: super::supervisor::EscalationHook = Arc::new(move |task, action| {
                    tracing::error!(
                        target: "hallouminate::daemon",
                        task = ?task,
                        action = ?action,
                        "supervised task exceeded the restart intensity cap",
                    );
                    if let Some(inner) = weak.upgrade() {
                        *inner
                            .last_ladder_trip
                            .lock()
                            .expect("ladder trip mutex poisoned") = Some(LadderTrip {
                            action,
                            at_secs: monotonic_secs(),
                        });
                    }
                });
                DaemonStateInner {
                    baseline: Arc::new(cfg),
                    baseline_xdg_path: xdg_path,
                    baseline_resources,
                    resources: Mutex::new(resources_map),
                    resource_build_locks: KeyedLockMap::default(),
                    #[cfg(test)]
                    resource_lookup_pause: StdMutex::new(None),
                    ground_dir_locks: KeyedLockMap::default(),
                    corpus_locks: KeyedLockMap::default(),
                    store_lock_owner,
                    write_lane,
                    scan_cache,
                    coverage_listing_gate,
                    #[cfg(test)]
                    coverage_probe,
                    crossencoders,
                    last_activity_secs: last_activity,
                    active_connections: Arc::new(AtomicUsize::new(0)),
                    external_last_activity_secs: Arc::new(AtomicU64::new(monotonic_secs())),
                    internal_last_activity_secs: Arc::new(AtomicU64::new(monotonic_secs())),
                    active_external_connections: Arc::new(AtomicUsize::new(0)),
                    active_internal_connections: Arc::new(AtomicUsize::new(0)),
                    defer_count: AtomicU32::new(0),
                    // An earlier run can leave versions to prune.
                    debt_unsettled: std::sync::atomic::AtomicBool::new(true),
                    maintenance_in_lane: std::sync::atomic::AtomicBool::new(false),
                    watcher_counters: WatcherCounters::default(),
                    last_ladder_trip: std::sync::Mutex::new(None),
                    supervisor: Arc::new(super::supervisor::Supervisor::new(
                        restart_cap,
                        restart_window,
                        ladder,
                        escalate,
                        shutdown.clone(),
                    )),
                    heartbeat,
                    maintenance_task: Mutex::new(None),
                    watch_registry: Arc::new(super::watch::WatchRegistry::new()),
                    shutdown,
                    #[cfg(unix)]
                    authorized_uid: std::sync::OnceLock::new(),
                    hard_debt_forced: std::sync::atomic::AtomicBool::new(false),
                    #[cfg(feature = "test-hooks")]
                    dispatched: std::sync::atomic::AtomicU64::new(0),
                }
            }),
        };

        // Low-frequency LanceDB maintenance tick (compaction + version
        // prune, see `LanceStore::maintain`). Runs under the write-lane
        // permit alone -- maintenance spans the whole table, not one
        // corpus, so there is no corpus lock to acquire first; taking only
        // the write lane still preserves the documented `corpus ->
        // write_lane` order (a lock that is never acquired can't be
        // acquired out of order). Deferred while active or under I/O
        // pressure (ADR-003); `maintenance_interval_secs == 0` disables it.
        if maintenance_interval_secs == 0 {
            tracing::info!(
                target: "hallouminate::daemon",
                "automatic maintenance disabled (daemon.maintenance_interval_secs = 0)",
            );
        } else {
            let loop_state = state.clone();
            let cancel = loop_state.shutdown_token().clone();
            let interval = Duration::from_secs(maintenance_interval_secs);
            #[cfg(target_os = "linux")]
            let probe: Arc<dyn IoPressureProbe> = Arc::new(PsiProbe);
            #[cfg(not(target_os = "linux"))]
            let probe: Arc<dyn IoPressureProbe> = Arc::new(NoPressureSignal);
            let maintenance_task =
                state
                    .inner
                    .supervisor
                    .spawn(super::heartbeat::TaskName::Maintenance, move || {
                        maintenance_loop(
                            loop_state.clone(),
                            cancel.clone(),
                            interval,
                            probe.clone(),
                        )
                    });
            *state.inner.maintenance_task.lock().await = Some(maintenance_task);
        }

        Ok(state)
    }

    /// The daemon-wide shutdown token. The accept loop selects on
    /// [`CancellationToken::cancelled`]; the IPC `Shutdown` dispatcher and the
    /// signal handlers call [`CancellationToken::cancel`].
    pub fn shutdown_token(&self) -> &CancellationToken {
        &self.inner.shutdown
    }

    /// Makes mutating requests require peer uid `uid` instead of the daemon's
    /// effective uid. Integration tests use this to reach the unauthorized-peer
    /// rejection. The first call wins.
    #[cfg(all(unix, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn set_authorized_uid_for_tests(&self, uid: u32) {
        let _ = self.inner.authorized_uid.set(uid);
    }

    /// Uid that a peer must have to send a mutating request.
    #[cfg(unix)]
    pub(crate) fn authorized_uid(&self) -> u32 {
        match self.inner.authorized_uid.get() {
            Some(uid) => *uid,
            None => rustix::process::geteuid().as_raw(),
        }
    }

    /// Makes the mutation gate of this daemon read `Hard` maintenance debt.
    /// Tests use this to reach the `Hard` outcomes without a process-wide
    /// debt observation.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn force_hard_debt_for_tests(&self) {
        self.inner
            .hard_debt_forced
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Ends [`Self::force_hard_debt_for_tests`]: the gate reads real debt again.
    #[cfg(test)]
    pub(crate) fn clear_forced_hard_debt(&self) {
        self.inner
            .hard_debt_forced
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// Debt level that a test forced, if any.
    pub(crate) fn forced_debt_level(&self) -> Option<super::debt::DebtLevel> {
        self.inner
            .hard_debt_forced
            .load(std::sync::atomic::Ordering::Acquire)
            .then_some(super::debt::DebtLevel::Hard)
    }

    /// Counts a request that a connection handler starts to dispatch.
    pub(crate) fn note_dispatch(&self) {
        #[cfg(feature = "test-hooks")]
        self.inner
            .dispatched
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Number of requests that connection handlers started to dispatch.
    /// Integration tests poll it to know that a request is in flight.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn dispatched_requests_for_tests(&self) -> u64 {
        self.inner
            .dispatched
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) async fn take_maintenance_task(&self) -> Option<JoinHandle<()>> {
        self.inner.maintenance_task.lock().await.take()
    }

    /// Supervisor owning the daemon's long-lived loops (G5 wiring).
    pub(crate) fn supervisor(&self) -> &Arc<super::supervisor::Supervisor> {
        &self.inner.supervisor
    }

    /// Heartbeat registry the supervised loops bump and the watchdog polls.
    pub(crate) fn heartbeat(&self) -> &Arc<super::heartbeat::HeartbeatRegistry> {
        &self.inner.heartbeat
    }

    /// Live-registration ledger backing the watcher pump.
    pub(crate) fn watch_registry(&self) -> &Arc<super::watch::WatchRegistry> {
        &self.inner.watch_registry
    }

    /// Source path of the baseline config the daemon booted from — the XDG
    /// path when no `--config PATH` was given, or the `--config PATH` value
    /// itself. `None` when the baseline was constructed without a known
    /// source path (tests that build a `Config` programmatically). Threaded
    /// into `resolve_for_cwd` by the dispatcher so scalar-conflict messages
    /// can name the actual file.
    pub fn baseline_xdg_path(&self) -> Option<&Path> {
        self.inner.baseline_xdg_path.as_deref()
    }

    /// Boot-time baseline config (XDG layers + optional `--config PATH`).
    ///
    /// Frozen at `DaemonState::open` time. Per-request handling layers
    /// repo-discovery on top in the dispatcher via
    /// `Config::resolve_for_cwd`; callers that need the *effective* config
    /// for a request should use the resolved value, not this baseline.
    pub fn baseline(&self) -> &Config {
        &self.inner.baseline
    }

    /// `baseline()` behind a cheap `Arc` clone, for call sites that need an
    /// owned handle (e.g. as a fallback `Arc<Config>` in the watcher) without
    /// deep-cloning the whole `Config` on every call.
    pub(crate) fn baseline_arc(&self) -> Arc<Config> {
        Arc::clone(&self.inner.baseline)
    }

    pub fn store(&self) -> Arc<LanceStore> {
        self.inner.baseline_resources.store.clone()
    }

    pub fn ground_dir(&self) -> &std::path::Path {
        &self.inner.baseline_resources.ground_dir
    }

    /// Whether dense embeddings are enabled. Dispatchers branch on this to
    /// pass `Some(embedder)` (hybrid) or `None` (lexical-only) into `ground`
    /// and `index_corpus`. False means the embedder is permanently `None`.
    pub fn embeddings_enabled(&self) -> bool {
        self.inner.baseline_resources.embeddings_enabled
    }

    pub(crate) fn scan_cache(&self) -> &crate::scan_cache::ScanCache {
        &self.inner.scan_cache
    }

    pub(crate) fn coverage_listing_gate(&self) -> &Semaphore {
        &self.inner.coverage_listing_gate
    }

    #[cfg(test)]
    pub(crate) fn coverage_probe(&self) -> Arc<CoverageProbe> {
        Arc::clone(&self.inner.coverage_probe)
    }
    #[cfg(test)]
    pub(crate) fn pause_next_resource_lookup(&self, entered: Arc<Notify>, resume: Arc<Notify>) {
        *self
            .inner
            .resource_lookup_pause
            .lock()
            .expect("resource lookup pause") = Some((entered, resume));
    }

    /// Per-request resource seam (B2+B3): resolve (or lazily build) the
    /// `RequestResources` for the effective config's `(ground_dir, model,
    /// quantized, enabled)` key. A repo-layer override of any of those
    /// fields (`[storage].ground_dir`, `[embeddings].model`,
    /// `[embeddings].enabled`) takes effect on the very next request — no
    /// daemon restart — while requests sharing a key share one
    /// `LanceStore`/embedder/tokenizer set so two `Arc<LanceStore>` handles
    /// never open on the same ground dir. A stale-schema store at a
    /// per-request `ground_dir` moves aside on first use, and a fresh store
    /// opens in its place. The request does not reindex. The watcher's
    /// admitted catch-up refills the fresh store from source.
    pub async fn resources_for(&self, cfg: &Config) -> anyhow::Result<Arc<RequestResources>> {
        #[cfg(test)]
        let pause = self
            .inner
            .resource_lookup_pause
            .lock()
            .expect("resource lookup pause")
            .take();
        #[cfg(test)]
        if let Some((entered, resume)) = pause {
            entered.notify_one();
            resume.notified().await;
        }
        self.resources_for_with_initializer(cfg, |model, quantized, cache_dir| async move {
            init_embedder(&model, quantized, cache_dir).await
        })
        .await
    }

    async fn resources_for_with_initializer<F, Fut>(
        &self,
        cfg: &Config,
        initialize: F,
    ) -> anyhow::Result<Arc<RequestResources>>
    where
        F: FnOnce(String, bool, PathBuf) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<Box<dyn EmbedBatch>>>,
    {
        let key = ResourceKey::from_config(cfg);
        if let Some(existing) = self.inner.resources.lock().await.get(&key)
            && (!cfg.embeddings.enabled || existing.store.embedder_available())
        {
            return Ok(Arc::clone(existing));
        }

        let _build = self.inner.resource_build_locks.lock(&key).await;
        if let Some(existing) = self.inner.resources.lock().await.get(&key).cloned() {
            if cfg.embeddings.enabled && !existing.store.embedder_available() {
                let cache_dir = expand_tilde(&cfg.embeddings.cache_dir);
                let retry = match initialize(
                    cfg.embeddings.model.clone(),
                    cfg.embeddings.quantized,
                    cache_dir,
                )
                .await
                {
                    Ok(embedder) => existing
                        .store
                        .install_embedder(embedder)
                        .map_err(anyhow::Error::from),
                    Err(error) => Err(error),
                };
                if let Err(error) = retry {
                    tracing::warn!(
                        target: "hallouminate::daemon",
                        model = %cfg.embeddings.model,
                        error = %error,
                        "embedder retry failed; serving cached resources without embeddings",
                    );
                }
            }
            return Ok(existing);
        }

        let ground_dir = key.ground_dir.clone();
        let _ground = self.inner.ground_dir_locks.lock(ground_dir.as_path()).await;
        {
            let resources = self.inner.resources.lock().await;
            for active in resources.keys() {
                if active.ground_dir == ground_dir {
                    return Err(anyhow::anyhow!(
                        "embedding store mismatch: store has \
                         (model {:?}, quantized {}, embeddings_enabled {}), requested \
                         (model {:?}, quantized {}, embeddings_enabled {}); \
                         use a different ground dir or matching embedding settings",
                        active.model,
                        active.quantized,
                        active.enabled,
                        key.model,
                        key.quantized,
                        key.enabled,
                    ));
                }
            }
        }
        let store_lock = LanceStore::lock(&ground_dir, &self.inner.store_lock_owner).await?;
        let stale = check_ground_dir(cfg, &ground_dir).await?;
        if path_exists_no_follow(&pending_boot_marker(&ground_dir))? {
            anyhow::bail!(
                "pending boot rebuild at {}; restart the daemon with this ground_dir as its baseline",
                ground_dir.display()
            );
        }
        let cache_dir = expand_tilde(&cfg.embeddings.cache_dir);
        let embedder = if cfg.embeddings.enabled {
            Some(
                initialize(
                    cfg.embeddings.model.clone(),
                    cfg.embeddings.quantized,
                    cache_dir,
                )
                .await?,
            )
        } else {
            None
        };
        let tokenizer = load_tokenizer(&cfg.embeddings.model)
            .map_err(|e| anyhow::anyhow!("load tokenizer for {}: {e}", cfg.embeddings.model))?;
        if let Some(StaleStore { found, expected }) = stale {
            tracing::warn!(
                target: "hallouminate::daemon",
                ground_dir = %ground_dir.display(),
                %found,
                %expected,
                "ground store schema v{found} < expected v{expected}; moving it aside for catch-up",
            );
            move_stale_store(
                &ground_dir,
                found,
                store_lock.clone(),
                MigrationPurpose::Request,
            )
            .await?;
        }
        let store = open_ground_store(cfg, &ground_dir, embedder, store_lock).await?;
        if stale.is_some() {
            self.watch_registry().mark_reconcile_due_all();
        }
        prune_stale_backups_logged(&ground_dir).await;
        let resources = Arc::new(RequestResources {
            store: Arc::new(store),
            tokenizer,
            embeddings_enabled: cfg.embeddings.enabled,
            ground_dir: ground_dir.clone(),
        });
        self.inner
            .resources
            .lock()
            .await
            .insert(key, Arc::clone(&resources));
        Ok(resources)
    }

    /// Admit the crossencoder named by the per-request resolved config. This
    /// operation validates the canonical name without constructing native state.
    /// Pass `None` to skip reranking and receive `Ok(None)`. Unknown model names
    /// return `Err`; initialization failures return from the bounded rerank task.
    /// The model is constructed lazily on the blocking pool and cached by name.
    /// Resolving from per-request `cfg.search.crossencoder` lets repo-layer
    /// `[search].crossencoder` overrides take effect without daemon restart.
    pub fn crossencoder(
        &self,
        model_name: Option<&str>,
    ) -> anyhow::Result<Option<CrossencoderGuard>> {
        let Some(model_name) = model_name else {
            return Ok(None);
        };
        let canonical = canonical_crossencoder_model(model_name)?;
        // The map holds no invariant a poisoned lock could corrupt, and the
        // slot below already recovers from native panics. Keep the map alive.
        let model = self
            .inner
            .crossencoders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(canonical)
            .or_insert_with(|| {
                let cache_dir = expand_tilde(&self.inner.baseline.embeddings.cache_dir);
                let initialize = crossencoder_initializer(canonical.to_owned(), cache_dir);
                Arc::new(StdMutex::new(CrossencoderSlot {
                    model: None,
                    initialize,
                }))
            })
            .clone();
        self.inner
            .last_activity_secs
            .store(monotonic_secs(), Ordering::Relaxed);
        Ok(Some(CrossencoderGuard {
            model,
            last_use_secs: Arc::clone(&self.inner.last_activity_secs),
        }))
    }

    /// Record a completed unit of work. The per-class clock always moves, so
    /// maintenance-defer sees every external request. The aggregate idle-exit
    /// clock moves only for `IdleClock::Restart` (ADR daemon-idle-exit-004).
    pub fn touch_activity(&self, class: WorkClass, idle_clock: IdleClock) {
        let now = monotonic_secs();
        match idle_clock {
            IdleClock::Restart => self.inner.last_activity_secs.store(now, Ordering::Relaxed),
            IdleClock::Keep => {}
        }
        match class {
            WorkClass::External => self
                .inner
                .external_last_activity_secs
                .store(now, Ordering::Relaxed),
            WorkClass::Internal => self
                .inner
                .internal_last_activity_secs
                .store(now, Ordering::Relaxed),
        }
    }

    /// Register an active connection; the returned guard decrements the count
    /// on drop. Held for a connection handler's lifetime so idle-exit never
    /// fires mid-request (ADR-003).
    pub fn enter_connection(&self, class: WorkClass) -> ConnectionGuard {
        self.inner.active_connections.fetch_add(1, Ordering::SeqCst);
        let class_counter = match class {
            WorkClass::External => &self.inner.active_external_connections,
            WorkClass::Internal => &self.inner.active_internal_connections,
        };
        class_counter.fetch_add(1, Ordering::SeqCst);
        ConnectionGuard {
            active: Arc::clone(&self.inner.active_connections),
            class_active: Arc::clone(class_counter),
        }
    }

    /// Current consecutive-defer streak (curd 9's status surface).
    pub(crate) fn defer_count(&self) -> u32 {
        self.inner.defer_count.load(Ordering::Relaxed)
    }

    /// Reset the consecutive-defer streak to zero. Called once per outer
    /// maintenance-loop pass, before the inner defer-recheck loop starts.
    pub(super) fn reset_defer_count(&self) {
        self.inner.defer_count.store(0, Ordering::Relaxed);
    }

    /// Increment the consecutive-defer streak and return the new value.
    pub(super) fn increment_defer_count(&self) -> u32 {
        self.inner.defer_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Makes the maintenance loop re-read debt at its next check.
    pub(super) fn mark_debt_unsettled(&self) {
        self.inner.debt_unsettled.store(true, Ordering::Release);
    }

    /// Clears the re-read request and returns whether one was pending.
    /// Callers clear it before they read debt, so a write during the read
    /// requests another one.
    pub(super) fn take_debt_unsettled(&self) -> bool {
        self.inner.debt_unsettled.swap(false, Ordering::AcqRel)
    }

    pub(super) fn set_maintenance_in_lane(&self, holds_lane: bool) {
        self.inner
            .maintenance_in_lane
            .store(holds_lane, Ordering::Release);
    }

    /// Whether a maintenance pass holds the write lane now.
    pub(super) fn maintenance_in_lane(&self) -> bool {
        self.inner.maintenance_in_lane.load(Ordering::Acquire)
    }

    /// Record `count` raw notify events admitted from one debounced batch.
    pub(crate) fn record_watcher_events(&self, count: u64) {
        self.inner
            .watcher_counters
            .events
            .fetch_add(count, Ordering::Relaxed);
    }

    /// Record one completed reindex pass; `noop` marks a pass that upserted
    /// no rows (`ApplyStats::files_upserted == 0`).
    pub(crate) fn record_watcher_reindex(&self, noop: bool) {
        self.inner
            .watcher_counters
            .reindexes
            .fetch_add(1, Ordering::Relaxed);
        if noop {
            self.inner
                .watcher_counters
                .noop_reindexes
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Snapshot of `(events, reindexes, noop_reindexes)` (curd 9's status
    /// surface).
    pub(crate) fn watcher_counters_snapshot(&self) -> (u64, u64, u64) {
        (
            self.inner.watcher_counters.events.load(Ordering::Relaxed),
            self.inner
                .watcher_counters
                .reindexes
                .load(Ordering::Relaxed),
            self.inner
                .watcher_counters
                .noop_reindexes
                .load(Ordering::Relaxed),
        )
    }

    /// Records a ladder trip, overwriting any prior snapshot.
    pub(crate) fn record_ladder_trip(&self, action: LadderAction) {
        let at_secs = monotonic_secs();
        *self
            .inner
            .last_ladder_trip
            .lock()
            .expect("ladder trip mutex poisoned") = Some(LadderTrip { action, at_secs });
    }

    /// Attempts to record a ladder trip without blocking the caller.
    pub(crate) fn try_record_ladder_trip(&self, action: LadderAction) -> bool {
        let Ok(mut trip) = self.inner.last_ladder_trip.try_lock() else {
            return false;
        };
        *trip = Some(LadderTrip {
            action,
            at_secs: monotonic_secs(),
        });
        true
    }

    /// Holds the ladder-trip slot for contention tests.
    #[cfg(test)]
    pub(super) fn lock_ladder_trip(&self) -> std::sync::MutexGuard<'_, Option<LadderTrip>> {
        self.inner
            .last_ladder_trip
            .lock()
            .expect("ladder trip mutex poisoned")
    }

    /// The most recent ladder trip, if any (curd 9's status surface).
    pub(crate) fn last_ladder_trip(&self) -> Option<LadderTrip> {
        *self
            .inner
            .last_ladder_trip
            .lock()
            .expect("ladder trip mutex poisoned")
    }

    /// Whether a due maintenance pass should defer against the real clock --
    /// see `maintenance_defer_reason_at`.
    pub(super) fn maintenance_defer_reason(
        &self,
        probe: &dyn IoPressureProbe,
    ) -> Option<DeferReason> {
        self.maintenance_defer_reason_at(probe, monotonic_secs())
    }

    /// Injectable-clock variant so tests drive a synthetic `now_secs`. Active
    /// (connection in flight, or activity within 60s) takes priority over
    /// I/O pressure so tests can distinguish the two defer reasons.
    ///
    /// Gates on `WorkClass::External` signals only (ADR daemon-rework-002):
    /// internal housekeeping (watcher batches, boot catch-up, the maintenance
    /// tick itself) never defers maintenance, so a busy watcher can no longer
    /// starve compaction the way the shared aggregate clock did.
    fn maintenance_defer_reason_at(
        &self,
        probe: &dyn IoPressureProbe,
        now_secs: u64,
    ) -> Option<DeferReason> {
        if self
            .inner
            .active_external_connections
            .load(Ordering::SeqCst)
            != 0
        {
            return Some(DeferReason::Active);
        }
        if !is_idle(
            self.inner
                .external_last_activity_secs
                .load(Ordering::Relaxed),
            now_secs,
            60,
        ) {
            return Some(DeferReason::Active);
        }
        if probe.elevated() {
            return Some(DeferReason::IoPressure);
        }
        None
    }

    /// Idle-exit predicate against the real clock: enabled, zero active
    /// connections, activity clock quiet for at least `idle_secs`.
    /// `idle_secs == 0` disables idle-exit.
    ///
    /// Reads the aggregate counter/clock. Every `WorkClass` holds the counter,
    /// so work in flight always defers teardown -- never drop the flock
    /// mid-write (ADR daemon-idle-exit-003). Only `IdleClock::Restart` work
    /// stamps the clock, so cheap RPCs cannot starve idle-exit (ADR
    /// daemon-idle-exit-004).
    pub(crate) fn should_idle_exit(&self, idle_secs: u64) -> bool {
        self.should_idle_exit_at(idle_secs, monotonic_secs())
    }

    /// Injectable-clock variant so tests drive a synthetic `now_secs`.
    fn should_idle_exit_at(&self, idle_secs: u64, now_secs: u64) -> bool {
        if idle_secs == 0 {
            return false;
        }
        if self.inner.active_connections.load(Ordering::SeqCst) != 0 {
            return false;
        }
        is_idle(
            self.inner.last_activity_secs.load(Ordering::Relaxed),
            now_secs,
            idle_secs,
        )
    }

    /// Seconds remaining until the idle-exit deadline (last activity +
    /// `idle_exit_secs`): the full window right after activity, saturating to
    /// zero once the window has elapsed. The idle-exit watcher sleeps this
    /// long instead of polling on a fixed period, so exit lands within one
    /// short interval of the true deadline rather than overshooting by up to a
    /// whole period.
    pub(crate) fn secs_until_idle(&self, idle_exit_secs: u64) -> u64 {
        self.secs_until_idle_at(idle_exit_secs, monotonic_secs())
    }

    /// Injectable-clock variant so tests drive a synthetic `now_secs`.
    fn secs_until_idle_at(&self, idle_exit_secs: u64, now_secs: u64) -> u64 {
        let elapsed =
            now_secs.saturating_sub(self.inner.last_activity_secs.load(Ordering::Relaxed));
        idle_exit_secs.saturating_sub(elapsed)
    }

    /// Monotonic seconds-since-process-start of the most recent activity. Test accessor.
    #[cfg(test)]
    pub(crate) fn last_activity_secs(&self) -> u64 {
        self.inner.last_activity_secs.load(Ordering::Relaxed)
    }

    /// Force every activity clock (aggregate plus both per-class clocks) to
    /// an arbitrary value. Test-only: lets a cross-module test (e.g.
    /// watch.rs's batch-processing regression test) simulate a long-idle
    /// daemon without a real sleep.
    #[cfg(test)]
    pub(crate) fn set_last_activity_secs_for_test(&self, secs: u64) {
        self.inner.last_activity_secs.store(secs, Ordering::Relaxed);
        self.inner
            .external_last_activity_secs
            .store(secs, Ordering::Relaxed);
        self.inner
            .internal_last_activity_secs
            .store(secs, Ordering::Relaxed);
    }

    /// A freshly-constructed format-handler [`HandlerRegistry`] over the
    /// daemon's loaded tokenizer. Construction is cheap (the tokenizer is
    /// `Clone` and each handler is a thin wrapper), so handlers build one per
    /// call instead of reaching into shared state for it.
    pub fn make_registry(&self) -> HandlerRegistry {
        HandlerRegistry::new(
            self.inner.baseline_resources.tokenizer.clone(),
            CHUNK_BUDGET_TOKENS,
        )
    }

    /// Acquire the per-`CorpusKey` async mutexes (name + canonical root).
    /// Call before any operation that reads-modifies-writes the filesystem
    /// or LanceDB rows under those roots. Worktrees of one repo share a
    /// corpus name but not a root, so they lock distinct keys and run in
    /// parallel. Keys are sorted and deduplicated before acquisition, so
    /// every multi-key caller takes them in the same total order and cannot
    /// deadlock against another. Never call while holding the write lane.
    pub async fn lock_corpus(&self, keys: &[CorpusKey]) -> Vec<OwnedMutexGuard<()>> {
        let mut sorted: Vec<&CorpusKey> = keys.iter().collect();
        sorted.sort();
        sorted.dedup();
        let mut guards = Vec::with_capacity(sorted.len());
        for key in sorted {
            guards.push(self.inner.corpus_locks.lock(key).await);
        }
        guards
    }

    /// Acquire the global write-lane permit. ALWAYS call after
    /// `lock_corpus` for the same operation to maintain the documented
    /// `corpus keys → write_lane` order and prevent deadlock.
    pub fn write_lane(&self) -> Arc<Semaphore> {
        self.inner.write_lane.clone()
    }

    /// Acquire the per-key corpus mutexes AND the global write-lane permit in the
    /// documented order. The returned `MutationGuard` releases both in the
    /// inverse order on drop. Replaces the open-coded
    /// `lock_corpus().await; write_lane().acquire_owned().await?` pattern
    /// every mutating handler used to repeat — fewer lines, no chance of
    /// flipping the order by accident.
    pub async fn acquire_mutation_guard(
        &self,
        keys: &[CorpusKey],
    ) -> Result<MutationGuard, &'static str> {
        super::backpressure::acquire(self, keys).await
    }

    /// Acquire only the global write-lane permit, without a corpus lock or
    /// the debt gate. Callers must already hold `lock_corpus` for the
    /// corpus being written and must have already cleared
    /// `backpressure::await_debt_gate` *before* taking that lock (the
    /// catch-up scan/plan/apply split calls this just before `apply`).
    pub async fn acquire_write_lane(&self) -> Result<OwnedSemaphorePermit, &'static str> {
        super::backpressure::acquire_lane(self).await
    }
}

/// A ground store whose schema is older than this build.
#[derive(Clone, Copy)]
struct StaleStore {
    found: u32,
    expected: u32,
}

/// Create the ground dir's parent and validate any existing store metadata.
/// Return the stale store's schema versions, or `None` for a current store.
/// This step moves nothing, so a later model or tokenizer failure leaves
/// the store in place.
async fn check_ground_dir(cfg: &Config, ground_dir: &Path) -> anyhow::Result<Option<StaleStore>> {
    if let Some(parent) = ground_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| anyhow::anyhow!("create ground dir parent: {e}"))?;
    }
    let ground_dir = ground_dir.canonicalize()?;
    recover_interrupted_migration(&ground_dir)?;
    let migration = verify_published_migration(&ground_dir)?;
    let pending_boot = match &migration {
        Some(migration) => migration.marker == pending_boot_marker(&ground_dir),
        None => false,
    };
    if let Some(migration) = &migration
        && !pending_boot
    {
        cleanup_published_migration_logged(migration);
    }
    match LanceStore::validate_existing_metadata(
        &ground_dir,
        &cfg.embeddings.model,
        cfg.embeddings.quantized,
        cfg.embeddings.enabled,
    ) {
        Ok(()) => Ok(None),
        Err(HallouminateError::StoreSchemaStale {
            found: _,
            expected: _,
            ground_dir: _,
        }) if pending_boot => anyhow::bail!(
            "pending boot rebuild conflicts with stale active metadata at {}",
            ground_dir.display()
        ),
        Err(HallouminateError::StoreSchemaStale {
            found,
            expected,
            ground_dir: _,
        }) => Ok(Some(StaleStore { found, expected })),
        Err(e) => Err(anyhow::anyhow!(
            "validate ground dir {}: {e}",
            ground_dir.display()
        )),
    }
}

/// Open the ground store at `ground_dir`.
async fn open_ground_store(
    cfg: &Config,
    ground_dir: &Path,
    embedder: Option<Box<dyn EmbedBatch>>,
    store_lock: StoreLockGuard,
) -> anyhow::Result<LanceStore> {
    LanceStore::open_or_create_locked(
        ground_dir,
        &cfg.embeddings.model,
        cfg.embeddings.quantized,
        cfg.embeddings.enabled,
        embedder,
        store_lock,
    )
    .await
    .map_err(|e| anyhow::anyhow!("open ground dir {}: {e}", ground_dir.display()))
}

/// Open the boot ground store. A stale store moves aside, and every
/// effective corpus of `cfg` reindexes into the fresh store before boot
/// continues. A failed move restores moved data when possible and leaves
/// staging for recovery otherwise. A failed open or rebuild removes the
/// partial store; the backup stays.
async fn open_boot_store(
    cfg: &Config,
    ground_dir: &Path,
    stale: Option<StaleStore>,
    embedder: Option<Box<dyn EmbedBatch>>,
    tokenizer: &Tokenizer,
    store_lock: StoreLockGuard,
) -> anyhow::Result<LanceStore> {
    let pending = verify_published_migration(ground_dir)?;
    let (found, resumed) = match pending {
        Some(migration) if migration.marker == pending_boot_marker(ground_dir) => {
            let proof = migration_proof(&migration.marker)?;
            (proof.version, true)
        }
        Some(_) | None => {
            let Some(StaleStore { found, expected }) = stale else {
                return open_ground_store(cfg, ground_dir, embedder, store_lock).await;
            };
            tracing::warn!(
                target: "hallouminate::daemon",
                ground_dir = %ground_dir.display(),
                %found,
                %expected,
                "ground store schema v{found} < expected v{expected}; rebuilding from source",
            );
            move_stale_store(
                ground_dir,
                found,
                store_lock.clone(),
                MigrationPurpose::Boot,
            )
            .await?;
            (found, false)
        }
    };
    let result = match open_ground_store(cfg, ground_dir, embedder, store_lock.clone()).await {
        Ok(store) => reindex_effective_corpora(cfg, ground_dir, &store, tokenizer)
            .await
            .map(|()| store),
        Err(error) => Err(error),
    };
    match result {
        Ok(store) => {
            acknowledge_boot_rebuild(ground_dir)?;
            Ok(store)
        }
        Err(error) => {
            let cleanup = remove_partial_store(ground_dir, found, &error, store_lock.clone()).await;
            if !resumed
                && cleanup.is_ok()
                && let Err(ack_error) = acknowledge_boot_rebuild(ground_dir)
            {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    ground_dir = %ground_dir.display(),
                    error = %ack_error,
                    "failed to finish original boot rebuild cleanup",
                );
            }
            Err(error)
        }
    }
}

/// Reindex every effective corpus of `cfg` into `store`.
async fn reindex_effective_corpora(
    cfg: &Config,
    ground_dir: &Path,
    store: &LanceStore,
    tokenizer: &Tokenizer,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let registry = HandlerRegistry::new(tokenizer.clone(), CHUNK_BUDGET_TOKENS);
    for corpus in cfg
        .effective_corpora()
        .map_err(|e| anyhow::anyhow!("rebuild: list corpora: {e}"))?
    {
        let missing = missing_roots(&corpus);
        if !missing.is_empty() {
            tracing::warn!(
                target: "hallouminate::daemon",
                ground_dir = %ground_dir.display(),
                corpus = %corpus.name,
                roots = ?missing,
                "rebuild: corpus root missing; skipped",
            );
            continue;
        }
        let stats = index_corpus(&corpus, store, &registry)
            .await
            .map_err(|e| anyhow::anyhow!("rebuild: index {}: {e}", corpus.name))?;
        tracing::info!(
            target: "hallouminate::daemon",
            ground_dir = %ground_dir.display(),
            corpus = %corpus.name,
            files = stats.files_upserted,
            chunks = stats.chunks_inserted,
            "rebuild: reindexed",
        );
    }
    store
        .finalize_nonempty_search_indexes()
        .await
        .map_err(|e| anyhow::anyhow!("rebuild: finalize search indexes: {e}"))?;
    tracing::info!(
        target: "hallouminate::daemon",
        ground_dir = %ground_dir.display(),
        elapsed_ms = started.elapsed().as_millis(),
        "rebuild: complete",
    );
    Ok(())
}

/// Removes failed rebuild data without unlinking the owned lock inodes.
async fn remove_partial_store(
    ground_dir: &Path,
    found: u32,
    error: &anyhow::Error,
    store_lock: StoreLockGuard,
) -> anyhow::Result<()> {
    let path = ground_dir.to_path_buf();
    let cleanup = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        store_lock.validate_path(&path)?;
        for name in LanceStore::managed_entries() {
            let entry = path.join(name);
            let metadata = match std::fs::symlink_metadata(&entry) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if metadata.is_dir() {
                std::fs::remove_dir_all(&entry)?;
            } else {
                std::fs::remove_file(&entry)?;
            }
        }
        Ok(())
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    match &cleanup {
        Ok(()) => tracing::warn!(
            target: "hallouminate::daemon",
            ground_dir = %ground_dir.display(),
            error = %error,
            "rebuild failed; removed partial ground data. Backup preserved at {}",
            resolved_store_paths(ground_dir, found)
                .map(|(_, backup)| backup.display().to_string())
                .unwrap_or_else(|_| "unknown resolved path".to_owned()),
        ),
        Err(remove_error) => tracing::error!(
            target: "hallouminate::daemon",
            ground_dir = %ground_dir.display(),
            error = %error,
            remove_error = %remove_error,
            "rebuild failed; could not remove partial ground data",
        ),
    }
    cleanup
}

/// Prune old backups next to `ground_dir`. A stuck backup dir must never
/// block an open, so this logs a failure and continues; the next open retries.
async fn prune_stale_backups_logged(ground_dir: &Path) {
    if let Err(e) = prune_stale_backups(ground_dir, SystemTime::now(), STALE_BACKUP_MAX_AGE).await {
        tracing::warn!(
            target: "hallouminate::daemon",
            ground_dir = %ground_dir.display(),
            error = %e,
            "failed to prune stale ground store backups",
        );
    }
}

fn resolved_store_paths(ground_dir: &Path, version: u32) -> anyhow::Result<(PathBuf, PathBuf)> {
    let ground_dir = ground_dir.canonicalize()?;
    let mut name = ground_dir
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("ground store cannot be a filesystem root"))?
        .to_os_string();
    name.push(format!(".bak-v{version}"));
    let backup = ground_dir.with_file_name(name);
    Ok((ground_dir, backup))
}

fn migration_stage(ground_dir: &Path) -> PathBuf {
    ground_dir.join(".migration-stage")
}

// Keep proof outside stage until its final rmdir succeeds, including after a restart.
fn migration_marker(ground_dir: &Path) -> PathBuf {
    ground_dir.join(".migration-published")
}

fn pending_boot_marker(ground_dir: &Path) -> PathBuf {
    ground_dir.join(".migration-rebuild")
}

enum MigrationPurpose {
    Boot,
    Request,
}

struct PublishedMigration {
    stage: PathBuf,
    previous: PathBuf,
    marker: PathBuf,
    backup: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryIdentity {
    dev: u64,
    ino: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MigrationProof {
    version: u32,
    stage: DirectoryIdentity,
    next: DirectoryIdentity,
    previous: Option<DirectoryIdentity>,
}

fn directory_identity(path: &Path) -> anyhow::Result<DirectoryIdentity> {
    let (metadata, identity) = directory_metadata(path)
        .map_err(|error| anyhow::anyhow!("read migration path {}: {error}", path.display()))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        anyhow::bail!("migration path is not a real directory: {}", path.display());
    }
    Ok(identity)
}

#[cfg(unix)]
fn directory_metadata(path: &Path) -> std::io::Result<(std::fs::Metadata, DirectoryIdentity)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    let identity = DirectoryIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    };
    Ok((metadata, identity))
}

#[cfg(windows)]
fn directory_metadata(path: &Path) -> std::io::Result<(std::fs::Metadata, DirectoryIdentity)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let information = winapi_util::file::information(&file)?;
    let identity = DirectoryIdentity {
        dev: information.volume_serial_number(),
        ino: information.file_index(),
    };
    Ok((file.metadata()?, identity))
}

fn migration_proof(marker: &Path) -> anyhow::Result<MigrationProof> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(marker)?;
    if !file.metadata()?.is_file() {
        anyhow::bail!("migration proof is not a real file: {}", marker.display());
    }
    let mut contents = Vec::new();
    file.take(513).read_to_end(&mut contents)?;
    if contents.len() > 512 {
        anyhow::bail!("migration proof is too large: {}", marker.display());
    }
    serde_json::from_slice(&contents).map_err(|error| {
        anyhow::anyhow!("malformed migration proof at {}: {error}", marker.display())
    })
}

fn verify_published_migration(ground_dir: &Path) -> anyhow::Result<Option<PublishedMigration>> {
    let stage = migration_stage(ground_dir);
    let cleanup_marker = migration_marker(ground_dir);
    let boot_marker = pending_boot_marker(ground_dir);
    let cleanup_exists = path_exists_no_follow(&cleanup_marker)?;
    let boot_exists = path_exists_no_follow(&boot_marker)?;
    if cleanup_exists && boot_exists {
        anyhow::bail!("ambiguous migration receipts in {}", ground_dir.display());
    }
    if !cleanup_exists && !boot_exists {
        if path_exists_no_follow(&stage)? {
            anyhow::bail!(
                "interrupted store migration at {}; recover it before opening {}",
                stage.display(),
                ground_dir.display()
            );
        }
        return Ok(None);
    }
    let marker = if boot_exists {
        boot_marker
    } else {
        cleanup_marker
    };
    let proof = migration_proof(&marker)?;
    if path_exists_no_follow(&stage.join("next"))? {
        anyhow::bail!(
            "migration still has staged next directory: {}",
            stage.display()
        );
    }
    let (_, backup) = resolved_store_paths(ground_dir, proof.version)?;
    if directory_identity(&backup)? != proof.next {
        anyhow::bail!("migration backup identity changed: {}", backup.display());
    }
    let previous = stage.join("previous");
    if path_exists_no_follow(&stage)? {
        if directory_identity(&stage)? != proof.stage {
            anyhow::bail!("migration stage identity changed: {}", stage.display());
        }
        for entry in std::fs::read_dir(&stage)? {
            let entry = entry?;
            if entry.file_name() != "previous" {
                anyhow::bail!("unknown migration stage entry: {}", entry.path().display());
            }
        }
        if path_exists_no_follow(&previous)?
            && Some(directory_identity(&previous)?) != proof.previous
        {
            anyhow::bail!(
                "migration prior backup identity changed: {}",
                previous.display()
            );
        }
    }
    Ok(Some(PublishedMigration {
        stage,
        previous,
        marker,
        backup,
    }))
}

fn cleanup_published_migration(migration: &PublishedMigration) -> anyhow::Result<()> {
    let ground_dir = migration.stage.parent().expect("stage has parent");
    if migration.marker != migration_marker(ground_dir) {
        anyhow::bail!("boot rebuild is incomplete at {}", ground_dir.display());
    }
    if path_exists_no_follow(&migration.stage)? {
        let cwd = std::env::current_dir()?.canonicalize()?;
        reject_live_directory(&migration.stage, &cwd)?;
        if path_exists_no_follow(&migration.previous)? {
            reject_live_directory(&migration.previous, &cwd)?;
            std::fs::remove_dir_all(&migration.previous)?;
        }
        std::fs::remove_dir(&migration.stage)?;
    }
    std::fs::remove_file(&migration.marker)?;
    Ok(())
}

fn cleanup_published_migration_logged(migration: &PublishedMigration) {
    if let Err(error) = cleanup_published_migration(migration) {
        tracing::warn!(
            target: "hallouminate::daemon",
            ground_dir = %migration.stage.parent().unwrap_or(&migration.stage).display(),
            backup = %migration.backup.display(),
            error = %error,
            "published store backup cleanup deferred",
        );
    }
}

fn sync_dirs(paths: &[&Path]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
        options
            .access_mode(GENERIC_READ | GENERIC_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    for path in paths {
        options.open(path)?.sync_all()?;
    }
    Ok(())
}

fn set_directory_modified(path: &Path, modified: SystemTime) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        options
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    options.open(path)?.set_modified(modified)
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(windows)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

/// Rolls back a migration that stopped before it published the backup. The
/// proof marker is written before any entry moves, so a staged `next`
/// directory means the moves are incomplete and the entries return to the
/// active directory. A marker that does not parse beside an empty `next` and
/// no staged prior backup is a torn write from before the first move, so it is
/// discarded. A published migration, or no stage at all, changes nothing.
fn recover_interrupted_migration(ground_dir: &Path) -> anyhow::Result<()> {
    let stage = migration_stage(ground_dir);
    let cleanup_marker = migration_marker(ground_dir);
    let boot_marker = pending_boot_marker(ground_dir);
    let cleanup_exists = path_exists_no_follow(&cleanup_marker)?;
    let boot_exists = path_exists_no_follow(&boot_marker)?;
    if cleanup_exists && boot_exists {
        anyhow::bail!("ambiguous migration receipts in {}", ground_dir.display());
    }
    if !path_exists_no_follow(&stage)? {
        return Ok(());
    }
    let next = stage.join("next");
    let next_staged = path_exists_no_follow(&next)?;
    let marker = if boot_exists {
        Some(boot_marker)
    } else if cleanup_exists {
        Some(cleanup_marker)
    } else {
        None
    };
    if marker.is_some() && !next_staged {
        return Ok(());
    }
    let previous = stage.join("previous");
    let restored_backup = match &marker {
        Some(marker) => match migration_proof(marker) {
            Ok(proof) => {
                if directory_identity(&stage)? != proof.stage {
                    anyhow::bail!("migration stage identity changed: {}", stage.display());
                }
                if path_exists_no_follow(&previous)? {
                    let (_, backup) = resolved_store_paths(ground_dir, proof.version)?;
                    if path_exists_no_follow(&backup)? {
                        anyhow::bail!(
                            "cannot restore prior backup {}: {} already exists",
                            previous.display(),
                            backup.display()
                        );
                    }
                    std::fs::rename(&previous, &backup)?;
                    Some(backup)
                } else {
                    None
                }
            }
            Err(error) => {
                directory_identity(&next)?;
                if std::fs::read_dir(&next)?.next().is_some() || path_exists_no_follow(&previous)? {
                    return Err(error);
                }
                None
            }
        },
        None => {
            if path_exists_no_follow(&previous)? {
                anyhow::bail!(
                    "interrupted store migration at {} holds a prior backup but no proof; recover it manually",
                    stage.display()
                );
            }
            None
        }
    };
    if next_staged {
        for name in LanceStore::managed_entries() {
            let staged = next.join(&name);
            if !path_exists_no_follow(&staged)? {
                continue;
            }
            let active = ground_dir.join(&name);
            if path_exists_no_follow(&active)? {
                anyhow::bail!(
                    "cannot restore {}: {} already exists",
                    staged.display(),
                    active.display()
                );
            }
            std::fs::rename(&staged, &active)?;
        }
        sync_dirs(&[ground_dir, &next])?;
    }
    if let Some(backup) = &restored_backup {
        sync_dirs(&[&stage])?;
        if let Some(parent) = backup.parent() {
            sync_dirs(&[parent])?;
        }
    }
    if let Some(marker) = &marker {
        std::fs::remove_file(marker)?;
        sync_dirs(&[ground_dir])?;
    }
    if next_staged {
        std::fs::remove_dir(&next).map_err(|error| {
            anyhow::anyhow!("staged next {} is not empty: {error}", next.display())
        })?;
    }
    std::fs::remove_dir(&stage).map_err(|error| {
        anyhow::anyhow!("migration stage {} is not empty: {error}", stage.display())
    })?;
    sync_dirs(&[ground_dir])?;
    tracing::warn!(
        target: "hallouminate::daemon",
        ground_dir = %ground_dir.display(),
        "rolled back an interrupted store migration",
    );
    Ok(())
}

fn acknowledge_boot_rebuild(ground_dir: &Path) -> anyhow::Result<()> {
    let migration = verify_published_migration(ground_dir)?
        .ok_or_else(|| anyhow::anyhow!("pending boot rebuild receipt disappeared"))?;
    if migration.marker != pending_boot_marker(ground_dir) {
        anyhow::bail!(
            "pending boot rebuild receipt changed at {}",
            ground_dir.display()
        );
    }
    std::fs::rename(&migration.marker, migration_marker(ground_dir))?;
    let migration = verify_published_migration(ground_dir)?
        .ok_or_else(|| anyhow::anyhow!("published migration receipt disappeared"))?;
    cleanup_published_migration_logged(&migration);
    Ok(())
}

fn reject_live_directory(path: &Path, cwd: &Path) -> anyhow::Result<()> {
    if cwd.starts_with(path) {
        anyhow::bail!(
            "refusing to move daemon working directory or ancestor {} (cwd {})",
            path.display(),
            cwd.display()
        );
    }
    Ok(())
}

fn path_exists_no_follow(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn rollback_store_moves(moves: &[(PathBuf, PathBuf)]) -> anyhow::Result<()> {
    for (source, destination) in moves.iter().rev() {
        if path_exists_no_follow(source)? {
            anyhow::bail!("rollback destination already exists: {}", source.display());
        }
        std::fs::rename(destination, source).map_err(|error| {
            anyhow::anyhow!(
                "restore {} from {}: {error}",
                source.display(),
                destination.display()
            )
        })?;
    }
    Ok(())
}

/// Move only managed store entries. The active directory and owned lock inodes stay in place.
async fn move_stale_store(
    ground_dir: &Path,
    found_version: u32,
    store_lock: StoreLockGuard,
    purpose: MigrationPurpose,
) -> anyhow::Result<()> {
    let path = ground_dir.to_path_buf();
    let backup = tokio::task::spawn_blocking(move || -> anyhow::Result<PathBuf> {
        let (ground_dir, backup) = resolved_store_paths(&path, found_version)?;
        store_lock.validate_path(&ground_dir)?;
        let stage = migration_stage(&ground_dir);
        let marker = match purpose {
            MigrationPurpose::Boot => pending_boot_marker(&ground_dir),
            MigrationPurpose::Request => migration_marker(&ground_dir),
        };
        let cwd = std::env::current_dir()?.canonicalize()?;
        reject_live_directory(&ground_dir, &cwd)?;
        match std::fs::symlink_metadata(&backup) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    anyhow::bail!("refusing symlink backup {}", backup.display());
                }
                reject_live_directory(&backup.canonicalize()?, &cwd)?;
                if !metadata.is_dir() {
                    anyhow::bail!("backup path is not a directory: {}", backup.display());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if path_exists_no_follow(&stage)?
            || path_exists_no_follow(&migration_marker(&ground_dir))?
            || path_exists_no_follow(&pending_boot_marker(&ground_dir))?
        {
            anyhow::bail!(
                "interrupted store migration at {}; recover it before opening {}",
                stage.display(),
                ground_dir.display()
            );
        }
        create_private_dir(&stage)?;
        let next = stage.join("next");
        let previous = stage.join("previous");
        let mut moves = Vec::new();
        let mut marker_created = false;
        let result = (|| -> anyhow::Result<()> {
            create_private_dir(&next)?;
            let stage_identity = directory_identity(&stage)?;
            let next_identity = directory_identity(&next)?;
            let previous_identity = if path_exists_no_follow(&backup)? {
                Some(directory_identity(&backup)?)
            } else {
                None
            };
            let mut proof_options = std::fs::OpenOptions::new();
            proof_options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                proof_options.mode(0o600);
            }
            let mut proof = proof_options.open(&marker)?;
            marker_created = true;
            serde_json::to_writer(
                &mut proof,
                &MigrationProof {
                    version: found_version,
                    stage: stage_identity,
                    next: next_identity,
                    previous: previous_identity,
                },
            )?;
            proof.sync_all()?;
            sync_dirs(&[&next, &stage, &ground_dir])?;
            for name in LanceStore::managed_entries() {
                let source = ground_dir.join(&name);
                match std::fs::symlink_metadata(&source) {
                    Ok(metadata) => {
                        if metadata.file_type().is_symlink() {
                            anyhow::bail!("refusing symlink store entry {}", source.display());
                        }
                        let destination = next.join(&name);
                        std::fs::rename(&source, &destination)?;
                        moves.push((source, destination));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if name == "meta.toml" {
                            anyhow::bail!("stale store metadata disappeared: {}", source.display());
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            set_directory_modified(&next, SystemTime::now())?;
            sync_dirs(&[&next, &ground_dir])?;
            if previous_identity.is_some() {
                std::fs::rename(&backup, &previous)?;
                moves.push((backup.clone(), previous.clone()));
                sync_dirs(&[&stage])?;
            }
            std::fs::rename(&next, &backup)?;
            moves.push((next.clone(), backup.clone()));
            sync_dirs(&[&stage])?;
            if let Some(parent) = backup.parent() {
                sync_dirs(&[parent])?;
            }
            store_lock.validate_path(&path)?;
            Ok(())
        })();
        if let Err(error) = result {
            match rollback_store_moves(&moves) {
                Ok(()) => {
                    if marker_created {
                        std::fs::remove_file(&marker)?;
                    }
                    if path_exists_no_follow(&next)? {
                        std::fs::remove_dir(&next)?;
                    }
                    std::fs::remove_dir(&stage).map_err(|cleanup| {
                        anyhow::anyhow!(
                            "store move failed: {error}; restored data, but stage {} remains: {cleanup}",
                            stage.display()
                        )
                    })?;
                    return Err(error);
                }
                Err(rollback) => {
                    anyhow::bail!(
                        "store move failed: {error}; rollback failed: {rollback}; recover active {}, backup {}, and stage {}",
                        ground_dir.display(),
                        backup.display(),
                        stage.display()
                    );
                }
            }
        }
        let migration = verify_published_migration(&ground_dir)?
            .ok_or_else(|| anyhow::anyhow!("published migration proof disappeared"))?;
        if let MigrationPurpose::Request = purpose {
            cleanup_published_migration_logged(&migration);
        }
        Ok(backup)
    })
    .await??;
    tracing::info!(
        target: "hallouminate::daemon",
        backup = %backup.display(),
        "moved stale ground store aside; recoverable until pruned",
    );
    Ok(())
}

/// Prune backup ground-store directories (`<ground>.bak-v{N}`) older than
/// `max_age`, as measured from `now`. `now` is threaded in (rather than
/// read internally) so tests can make ages deterministic without a
/// filetime crate. Boot and each per-request store open call it through
/// `prune_stale_backups_logged`, which tolerates failure.
async fn prune_stale_backups(
    ground_dir: &Path,
    now: SystemTime,
    max_age: Duration,
) -> anyhow::Result<()> {
    let ground_dir = ground_dir.canonicalize()?;
    let protected_backup =
        verify_published_migration(&ground_dir)?.map(|migration| migration.backup);
    let parent = ground_dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("ground store has no parent"))?;
    let mut prefix = ground_dir
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("ground store has no name"))?
        .to_os_string();
    prefix.push(".bak-v");
    let cwd = std::env::current_dir()?.canonicalize()?;
    let mut entries = match tokio::fs::read_dir(parent).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let file_name = entry.file_name();
        let Some(suffix) = file_name
            .as_encoded_bytes()
            .strip_prefix(prefix.as_encoded_bytes())
        else {
            continue;
        };
        if suffix.is_empty() || !suffix.iter().all(u8::is_ascii_digit) {
            continue;
        }
        let name = file_name.to_string_lossy();
        let file_type = match entry.file_type().await {
            Ok(file_type) => file_type,
            Err(e) => {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    entry = %name,
                    error = %e,
                    "skipping stale-backup entry: failed to read file type",
                );
                continue;
            }
        };
        if !file_type.is_dir() {
            continue;
        }
        let path = entry.path();
        if protected_backup.as_deref() == Some(path.as_path()) {
            continue;
        }
        if reject_live_directory(&path, &cwd).is_err() {
            continue;
        }
        let metadata = match entry.metadata().await {
            Ok(metadata) => metadata,
            Err(e) => {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    entry = %name,
                    error = %e,
                    "skipping stale-backup entry: failed to read metadata",
                );
                continue;
            }
        };
        if !metadata.is_dir() {
            continue;
        }
        let modified = match metadata.modified() {
            Ok(modified) => modified,
            Err(e) => {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    entry = %name,
                    error = %e,
                    "skipping stale-backup entry: failed to read modified time",
                );
                continue;
            }
        };
        let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
        if age < max_age {
            continue;
        }
        if let Err(e) = tokio::fs::remove_dir_all(&path).await {
            tracing::warn!(
                target: "hallouminate::daemon",
                entry = %name,
                error = %e,
                "failed to remove stale ground store backup",
            );
            continue;
        }
        tracing::info!(
            target: "hallouminate::daemon",
            backup = %path.display(),
            age_days = age.as_secs() / 86_400,
            "pruned stale ground store backup",
        );
    }
    Ok(())
}

/// Handle for a lazily loaded crossencoder keyed by canonical model name.
/// Rerank acquires the per-model slot without waiting. Busy and initialization
/// failures return domain errors, which let ground preserve fusion order. The
/// handle moves into the ground blocking-pool task that enforces its deadline.
pub struct CrossencoderGuard {
    model: Arc<StdMutex<CrossencoderSlot>>,
    last_use_secs: Arc<AtomicU64>,
}

impl Crossencoder for CrossencoderGuard {
    fn rerank(
        &mut self,
        query: &str,
        hits: &mut [SearchHit],
    ) -> hallouminate_domain::common::Result<()> {
        let mut slot = match self.model.try_lock() {
            Ok(slot) => slot,
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(HallouminateError::Embed("crossencoder busy".into()));
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                self.model.clear_poison();
                let mut slot = poisoned.into_inner();
                slot.model = None;
                slot
            }
        };
        if slot.model.is_none() {
            slot.model = Some((slot.initialize)()?);
        }
        slot.model
            .as_mut()
            .expect("crossencoder initialized")
            .rerank(query, hits)
    }
}

impl Drop for CrossencoderGuard {
    fn drop(&mut self) {
        self.last_use_secs
            .store(monotonic_secs(), Ordering::Relaxed);
    }
}
impl std::fmt::Debug for DaemonState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonState")
            .field("ground_dir", &self.inner.baseline_resources.ground_dir)
            .field("model", &self.inner.baseline.embeddings.model)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::super::maintenance::{MaintenanceTick, jittered_sleep_secs};
    use super::*;
    use async_trait::async_trait;
    use hallouminate_adapters::{EMBEDDING_DIM, EmbedRole, MaintenanceStats};
    use hallouminate_domain::common::{CorpusConfig, CorpusKey};
    use hallouminate_domain::ground::{GroundOpts, GroundResponse, ground};
    use hallouminate_domain::indexer::SignalLists;
    use hallouminate_domain::search::{ChunkRetrieval, NoopCrossencoder};
    use std::sync::atomic::AtomicBool;

    use std::fmt;
    use tracing::Subscriber;
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::{Layer, Registry};

    #[derive(Clone, Debug, Default)]
    struct CapturedEvent {
        strings: HashMap<String, String>,
        numbers: HashMap<String, u64>,
    }

    #[derive(Clone, Default)]
    struct EventCapture(Arc<std::sync::Mutex<Vec<CapturedEvent>>>);

    impl EventCapture {
        fn maintenance_events(&self) -> Vec<CapturedEvent> {
            let events = self.0.lock().expect("capture lock");
            let mut maintenance = Vec::new();
            for event in events.iter() {
                if event.strings.contains_key("maintenance_event") {
                    maintenance.push(event.clone());
                }
            }
            maintenance
        }
    }

    impl<S> Layer<S> for EventCapture
    where
        S: Subscriber,
    {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            let mut captured = CapturedEvent::default();
            event.record(&mut captured);
            self.0.lock().expect("capture lock").push(captured);
        }
    }

    impl Visit for CapturedEvent {
        fn record_u64(&mut self, field: &Field, value: u64) {
            self.numbers.insert(field.name().to_owned(), value);
        }

        fn record_i64(&mut self, field: &Field, value: i64) {
            let value = u64::try_from(value).expect("maintenance numeric fields are non-negative");
            self.numbers.insert(field.name().to_owned(), value);
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            self.strings
                .insert(field.name().to_owned(), value.to_owned());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.strings
                .insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    fn event_stages(events: &[CapturedEvent]) -> Vec<&str> {
        let mut stages = Vec::new();
        for event in events {
            stages.push(
                event
                    .strings
                    .get("maintenance_event")
                    .expect("maintenance event stage")
                    .as_str(),
            );
        }
        stages
    }

    fn assert_correlated(events: &[CapturedEvent]) {
        let id = events[0]
            .numbers
            .get("maintenance_id")
            .expect("first maintenance id");
        for event in events {
            assert_eq!(
                event.numbers.get("maintenance_id"),
                Some(id),
                "every lifecycle event must carry the same maintenance id",
            );
        }
    }

    fn assert_terminal_durations(event: &CapturedEvent) {
        for field in ["queue_wait_ms", "maintenance_ms", "total_ms"] {
            assert!(
                event.numbers.contains_key(field),
                "terminal event must carry numeric {field}: {event:?}",
            );
        }
    }

    /// Covers AC #9 (daemon half): the baseline accessor returns the config
    /// that was passed into `open`, unchanged. The dispatcher layers
    /// repo-discovery on top per-request via `resolve_for_cwd`; the
    /// baseline itself is frozen at boot.
    #[tokio::test]
    async fn baseline_returns_the_configured_config() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let expected_model = cfg.embeddings.model.clone();

        let state = DaemonState::open(cfg, None)
            .await
            .expect("open daemon state");

        assert_eq!(state.baseline().embeddings.model, expected_model);
    }

    #[tokio::test]
    async fn should_idle_exit_is_false_when_disabled() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        assert!(
            !state.should_idle_exit_at(0, u64::MAX),
            "idle_secs=0 disables idle-exit; must never fire",
        );
    }

    #[tokio::test]
    async fn should_idle_exit_is_false_when_recently_active() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let last = state.last_activity_secs();
        assert!(
            !state.should_idle_exit_at(300, last + 1),
            "1 s elapsed < 300 s idle; must not exit",
        );
    }

    #[tokio::test]
    async fn should_idle_exit_is_true_when_idle_and_no_connections() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let last = state.last_activity_secs();
        // Inclusive boundary and just past it both fire.
        assert!(
            state.should_idle_exit_at(300, last + 300),
            "elapsed == idle_secs (>= threshold); must exit",
        );
        assert!(
            state.should_idle_exit_at(300, last + 301),
            "elapsed > idle_secs; must exit",
        );
    }

    #[tokio::test]
    async fn should_idle_exit_is_false_one_second_below_threshold() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let last = state.last_activity_secs();
        assert!(
            !state.should_idle_exit_at(300, last + 299),
            "elapsed = idle_secs - 1 (< threshold); must not exit",
        );
    }

    #[tokio::test]
    async fn secs_until_idle_counts_down_to_the_deadline() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let last = state.last_activity_secs();
        // Full window remains the instant activity lands.
        assert_eq!(
            state.secs_until_idle_at(300, last),
            300,
            "no time elapsed since activity; the full window remains",
        );
        // Partway through the window, only the remainder is left.
        assert_eq!(
            state.secs_until_idle_at(300, last + 100),
            200,
            "100 s elapsed of a 300 s window; 200 s remain",
        );
        // Saturates to zero once the window has fully elapsed, and stays there
        // well past it (no underflow).
        assert_eq!(
            state.secs_until_idle_at(300, last + 300),
            0,
            "window exactly elapsed; deadline reached",
        );
        assert_eq!(
            state.secs_until_idle_at(300, last + 10_000),
            0,
            "well past the window; saturates to zero, never underflows",
        );
    }

    #[tokio::test]
    async fn active_connection_defers_idle_exit_even_when_clock_is_idle() {
        // ADR-003: idle-exit must never fire while a connection is in flight,
        // no matter how quiet the activity clock is.
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        let last = state.last_activity_secs();

        let guard = state.enter_connection(WorkClass::External);
        assert!(
            !state.should_idle_exit_at(300, last + 10_000),
            "an active connection must defer idle-exit even when long idle",
        );
        drop(guard);
        assert!(
            state.should_idle_exit_at(300, last + 10_000),
            "once the connection count returns to zero, idle-exit fires",
        );
    }

    #[tokio::test]
    async fn internal_connection_defers_idle_exit_even_when_clock_is_idle() {
        // ADR-003 via ADR daemon-rework-002: idle-exit gates on BOTH work
        // classes. A live Internal guard (e.g. a LanceDB write inside a
        // watcher batch) must block teardown just like an External request.
        let state = test_state().await;
        let last = state.last_activity_secs();
        let guard = state.enter_connection(WorkClass::Internal);
        assert!(
            !state.should_idle_exit_at(300, last + 10_000),
            "an active Internal connection must defer idle-exit even when long idle",
        );
        drop(guard);
        assert!(
            state.should_idle_exit_at(300, last + 10_000),
            "once the Internal guard drops, idle-exit fires",
        );
    }

    #[tokio::test]
    async fn internal_touch_activity_defers_idle_exit() {
        // Idle-exit gates on both classes: Internal activity (the watcher's
        // clock stamp after a batch) must reset the idle window even though it
        // no longer defers maintenance.
        let state = test_state().await;
        state.set_last_activity_secs_for_test(1);
        assert!(
            state.should_idle_exit_at(300, 1000),
            "clock stale at 1 s; now=1000 is well past idle",
        );
        state.touch_activity(WorkClass::Internal, IdleClock::Restart);
        assert!(
            !state.should_idle_exit_at(300, state.last_activity_secs() + 1),
            "Internal activity must stamp the idle clock (both classes gate idle-exit)",
        );
    }

    #[tokio::test]
    async fn keep_touch_activity_does_not_restart_the_idle_window() {
        // #222: a fleet of cheap RPCs must not starve idle-exit. A `Keep`
        // completion moves the External clock (maintenance-defer still sees
        // the request) but leaves the idle-exit clock stale.
        let state = test_state().await;
        // A sentinel far above any real monotonic reading: a stamp lowers it.
        const STALE: u64 = u64::MAX / 2;
        state.set_last_activity_secs_for_test(STALE);
        state.touch_activity(WorkClass::External, IdleClock::Keep);
        assert_eq!(state.last_activity_secs(), STALE);
        assert!(
            state.should_idle_exit_at(300, STALE + 1000),
            "a Keep completion must leave the daemon eligible for idle-exit",
        );
        assert!(
            state
                .inner
                .external_last_activity_secs
                .load(Ordering::Relaxed)
                < STALE,
            "a Keep completion must still stamp the External clock",
        );
    }

    #[tokio::test]
    async fn maintenance_tick_emits_correlated_structured_lifecycle() {
        let capture = EventCapture::default();
        let subscriber = Registry::default().with(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        state.set_last_activity_secs_for_test(u64::MAX / 2);
        let idle_clock_before_tick = state.last_activity_secs();

        let tick = state.run_maintenance_tick(true).await;

        assert_eq!(tick, MaintenanceTick::Continue);
        assert_eq!(
            state.last_activity_secs(),
            idle_clock_before_tick,
            "maintenance must not stamp the idle-activity clock (ADR-002)",
        );
        let events = capture.maintenance_events();
        assert_eq!(
            event_stages(&events),
            [
                "started",
                "write_lane_acquired",
                "compaction_started",
                "compaction_finished",
                "prune_started",
                "prune_finished",
                "finished",
            ],
        );
        assert_correlated(&events);
        let terminal = events.last().expect("terminal maintenance event");
        assert_eq!(
            terminal.strings.get("outcome").map(String::as_str),
            Some("success"),
        );
        assert_terminal_durations(terminal);
        for field in [
            "fragments_removed",
            "fragments_added",
            "old_versions_pruned",
            "bytes_pruned",
        ] {
            assert!(
                terminal.numbers.contains_key(field),
                "success event must retain numeric {field}: {terminal:?}",
            );
        }
        for field in ["fragments_removed", "fragments_added"] {
            assert!(
                events[3].numbers.contains_key(field),
                "compaction event must retain numeric {field}: {:?}",
                events[3],
            );
        }
        assert!(
            events[5].numbers.contains_key("old_versions_pruned"),
            "prune event must retain numeric old_versions_pruned: {:?}",
            events[5],
        );
        assert!(
            !terminal.numbers.contains_key("bytes_read")
                && !terminal.numbers.contains_key("bytes_written"),
            "unmeasured byte counters must not be emitted",
        );
    }

    #[tokio::test]
    async fn maintenance_tick_emits_failure_outcome() {
        let capture = EventCapture::default();
        let subscriber = Registry::default().with(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        let state = test_state().await;

        let tick = state
            .run_maintenance_tick_with(true, |_| async {
                Err(HallouminateError::Config(
                    "forced maintenance failure".to_owned(),
                ))
            })
            .await;

        assert_eq!(tick, MaintenanceTick::Continue);
        let events = capture.maintenance_events();
        assert_eq!(
            event_stages(&events),
            ["started", "write_lane_acquired", "finished"],
        );
        assert_correlated(&events);
        let terminal = events.last().expect("terminal maintenance event");
        assert_eq!(
            terminal.strings.get("outcome").map(String::as_str),
            Some("failure"),
        );
        assert_terminal_durations(terminal);
        assert!(terminal.strings.contains_key("error"));
    }

    #[tokio::test]
    async fn maintenance_tick_emits_cancellation_outcome_when_aborted_while_queued() {
        let capture = EventCapture::default();
        let subscriber = Registry::default().with(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        let state = test_state().await;
        let lane = state.write_lane();
        let _permit = lane.acquire().await.expect("write lane");
        let tick_state = state.clone();
        let task = tokio::spawn(async move { tick_state.run_maintenance_tick(true).await });

        for _ in 0..100 {
            let events = capture.maintenance_events();
            if event_stages(&events) == ["started"] {
                break;
            }
            tokio::task::yield_now().await;
        }
        task.abort();
        let join = task.await;
        assert!(join.expect_err("aborted task").is_cancelled());

        let events = capture.maintenance_events();
        assert_eq!(event_stages(&events), ["started", "finished"]);
        assert_correlated(&events);
        let terminal = events.last().expect("terminal maintenance event");
        assert_eq!(
            terminal.strings.get("outcome").map(String::as_str),
            Some("cancelled"),
        );
        assert_terminal_durations(terminal);
    }

    #[tokio::test]
    async fn maintenance_tick_emits_shutdown_outcome_when_cancelled_while_queued() {
        let capture = EventCapture::default();
        let subscriber = Registry::default().with(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        let state = test_state().await;
        let lane = state.write_lane();
        let _permit = lane.acquire().await.expect("write lane");
        let tick_state = state.clone();
        let task = tokio::spawn(async move { tick_state.run_maintenance_tick(true).await });

        for _ in 0..100 {
            let events = capture.maintenance_events();
            if event_stages(&events) == ["started"] {
                break;
            }
            tokio::task::yield_now().await;
        }
        state.shutdown_token().cancel();
        let tick = task.await.expect("maintenance task");

        assert_eq!(tick, MaintenanceTick::Stop);
        let events = capture.maintenance_events();
        assert_eq!(event_stages(&events), ["started", "finished"]);
        assert_correlated(&events);
        let terminal = events.last().expect("terminal maintenance event");
        assert_eq!(
            terminal.strings.get("outcome").map(String::as_str),
            Some("shutdown"),
        );
        assert_terminal_durations(terminal);
    }

    #[tokio::test]
    async fn maintenance_tick_emits_shutdown_outcome_when_cancelled_while_running() {
        let capture = EventCapture::default();
        let subscriber = Registry::default().with(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        let state = test_state().await;
        let lane = state.write_lane();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let tick_state = state.clone();
        let task = tokio::spawn(async move {
            tick_state
                .run_maintenance_tick_with(true, |_| async move {
                    started_tx.send(()).expect("maintenance started");
                    finish_rx.await.expect("finish maintenance");
                    Ok(MaintenanceStats {
                        fragments_removed: None,
                        fragments_added: None,
                        old_versions_pruned: None,
                        bytes_pruned: None,
                    })
                })
                .await
        });

        started_rx.await.expect("maintenance start signal");
        state.shutdown_token().cancel();
        tokio::task::yield_now().await;
        assert!(
            !task.is_finished(),
            "shutdown must not cancel in-flight maintenance",
        );
        assert!(
            lane.try_acquire().is_err(),
            "write lane must remain held until in-flight maintenance completes",
        );
        finish_tx.send(()).expect("finish signal");
        let tick = task.await.expect("maintenance task");

        assert_eq!(tick, MaintenanceTick::Stop);
        let events = capture.maintenance_events();
        assert_eq!(
            event_stages(&events),
            ["started", "write_lane_acquired", "finished"],
        );
        assert_correlated(&events);
        let terminal = events.last().expect("terminal maintenance event");
        assert_eq!(
            terminal.strings.get("outcome").map(String::as_str),
            Some("shutdown"),
        );
        assert_terminal_durations(terminal);
    }

    async fn test_state() -> DaemonState {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        DaemonState::open(cfg, None).await.expect("open")
    }

    fn key(name: &str, root: &str) -> CorpusKey {
        CorpusKey {
            name: name.to_string(),
            canonical_root: PathBuf::from(root),
        }
    }

    async fn lock_completes_promptly(state: &DaemonState, keys: Vec<CorpusKey>) -> bool {
        let state = state.clone();
        let task = tokio::spawn(async move {
            let _guard = state.lock_corpus(&keys).await;
        });
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        let finished = task.is_finished();
        if !finished {
            task.abort();
        }
        finished
    }

    #[tokio::test]
    async fn same_name_different_roots_lock_independently() {
        let state = test_state().await;
        let _main = state.lock_corpus(&[key("wiki", "/main")]).await;

        assert!(
            lock_completes_promptly(&state, vec![key("wiki", "/worktree")]).await,
            "a worktree root must not wait on the main checkout's key",
        );
        assert!(
            !lock_completes_promptly(&state, vec![key("wiki", "/main")]).await,
            "the same key must still serialize",
        );
    }

    #[tokio::test]
    async fn multi_root_lock_serializes_with_single_root_on_a_shared_key() {
        let state = test_state().await;
        let multi = state
            .lock_corpus(&[key("wiki", "/b"), key("wiki", "/a")])
            .await;

        assert!(
            !lock_completes_promptly(&state, vec![key("wiki", "/b")]).await,
            "single-root op on a held key must wait",
        );
        assert!(
            lock_completes_promptly(&state, vec![key("wiki", "/c")]).await,
            "a key outside the multi-root set stays free",
        );
        drop(multi);
        assert!(lock_completes_promptly(&state, vec![key("wiki", "/b")]).await);
    }

    #[tokio::test]
    async fn multi_key_locks_in_opposite_order_do_not_deadlock() {
        let state = test_state().await;
        let mut tasks = Vec::new();
        for index in 0..32 {
            let state = state.clone();
            let keys = if index % 2 == 0 {
                vec![key("wiki", "/a"), key("wiki", "/b")]
            } else {
                vec![key("wiki", "/b"), key("wiki", "/a")]
            };
            tasks.push(tokio::spawn(async move {
                let _guard = state.lock_corpus(&keys).await;
                tokio::task::yield_now().await;
            }));
        }
        let all = async {
            for task in tasks {
                task.await.expect("lock task");
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), all)
            .await
            .expect("opposite-order multi-key locks must not deadlock");
    }

    #[tokio::test]
    async fn catch_up_slow_scan_does_not_hold_write_lane() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("docs");
        std::fs::create_dir_all(&root).expect("mkdir docs");
        std::fs::write(root.join("a.md"), "# A\n\nbody\n").expect("write a.md");
        let state = test_state().await;
        let corpus = CorpusConfig {
            name: "docs".to_string(),
            paths: vec![root.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".to_string()],
            exclude: Vec::new(),
            global: false,
        };

        let _corpus_guard = state.lock_corpus(&super::corpus_lock_keys(&corpus)).await;
        let res = state
            .resources_for(state.baseline())
            .await
            .expect("resources");
        let registry = state.make_registry();
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let hook = Arc::new(std::sync::Mutex::new(Some((reached_tx, release_rx))));
        let lane_state = state.clone();
        let task = tokio::spawn(async move {
            super::super::dispatch::catch_up_corpus(&res, &registry, &corpus, move || {
                let hook = hook.clone();
                let lane_state = lane_state.clone();
                async move {
                    let first = hook.lock().unwrap().take();
                    if let Some((reached_tx, release_rx)) = first {
                        reached_tx.send(()).unwrap();
                        release_rx.await.unwrap();
                    }
                    lane_state.acquire_write_lane().await
                }
            })
            .await
        });

        reached_rx.await.expect("scan reached the lane hook");
        {
            let lane = state.write_lane();
            let permit = lane
                .try_acquire()
                .expect("lane must be free while scan/plan is in flight");
            drop(permit);
        }
        release_tx.send(()).unwrap();
        let result = task.await.expect("task join");
        assert!(matches!(result, Ok(Some(_))));
    }

    #[tokio::test]
    async fn catch_up_scan_in_flight_blocks_same_corpus_guard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("docs");
        std::fs::create_dir_all(&root).expect("mkdir docs");
        std::fs::write(root.join("a.md"), "# A\n\nbody\n").expect("write a.md");
        let state = test_state().await;
        let corpus = CorpusConfig {
            name: "docs".to_string(),
            paths: vec![root.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".to_string()],
            exclude: Vec::new(),
            global: false,
        };
        let lock_keys = super::corpus_lock_keys(&corpus);

        let _corpus_guard = state.lock_corpus(&super::corpus_lock_keys(&corpus)).await;
        let res = state
            .resources_for(state.baseline())
            .await
            .expect("resources");
        let registry = state.make_registry();
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let hook = Arc::new(std::sync::Mutex::new(Some((reached_tx, release_rx))));
        let lane_state = state.clone();
        let task = tokio::spawn(async move {
            super::super::dispatch::catch_up_corpus(&res, &registry, &corpus, move || {
                let hook = hook.clone();
                let lane_state = lane_state.clone();
                async move {
                    let first = hook.lock().unwrap().take();
                    if let Some((reached_tx, release_rx)) = first {
                        reached_tx.send(()).unwrap();
                        release_rx.await.unwrap();
                    }
                    lane_state.acquire_write_lane().await
                }
            })
            .await
        });
        reached_rx.await.expect("scan reached the lane hook");

        let (second_tx, mut second_rx) = tokio::sync::oneshot::channel();
        let second_state = state.clone();
        let second = tokio::spawn(async move {
            let _guard = second_state.lock_corpus(&lock_keys).await;
            second_tx.send(()).unwrap();
        });
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(
            second_rx.try_recv().is_err(),
            "second lock_corpus must not complete while the outer guard is held",
        );

        release_tx.send(()).unwrap();
        task.await.expect("task join").expect("catch_up_corpus");
        drop(_corpus_guard);
        second.await.expect("second task join");
    }

    #[tokio::test]
    async fn catch_up_apply_holds_lane_until_released() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("docs");
        std::fs::create_dir_all(&root).expect("mkdir docs");
        std::fs::write(root.join("a.md"), "# A\n\nbody\n").expect("write a.md");
        let state = test_state().await;
        let corpus = CorpusConfig {
            name: "docs".to_string(),
            paths: vec![root.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".to_string()],
            exclude: Vec::new(),
            global: false,
        };

        let _corpus_guard = state.lock_corpus(&super::corpus_lock_keys(&corpus)).await;
        let res = state
            .resources_for(state.baseline())
            .await
            .expect("resources");
        let registry = state.make_registry();
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let hook = Arc::new(std::sync::Mutex::new(Some((reached_tx, release_rx))));
        let lane_state = state.clone();
        let task = tokio::spawn(async move {
            super::super::dispatch::catch_up_corpus(&res, &registry, &corpus, move || {
                let hook = hook.clone();
                let lane_state = lane_state.clone();
                async move {
                    let permit = lane_state.acquire_write_lane().await?;
                    let first = hook.lock().unwrap().take();
                    if let Some((reached_tx, release_rx)) = first {
                        reached_tx.send(()).unwrap();
                        release_rx.await.unwrap();
                    }
                    Ok(permit)
                }
            })
            .await
        });

        reached_rx.await.expect("lane acquired before apply");
        assert!(
            state.write_lane().try_acquire().is_err(),
            "lane must be held once acquired, before apply starts",
        );
        release_tx.send(()).unwrap();
        let result = task.await.expect("task join");
        assert!(matches!(result, Ok(Some(_))));
        assert!(
            state.write_lane().try_acquire().is_ok(),
            "lane must be released once apply completes",
        );
    }

    #[tokio::test]
    async fn catch_up_no_work_never_acquires_the_lane() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("docs");
        std::fs::create_dir_all(&root).expect("mkdir docs");
        let state = test_state().await;
        let corpus = CorpusConfig {
            name: "docs".to_string(),
            paths: vec![root.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".to_string()],
            exclude: Vec::new(),
            global: false,
        };

        let res = state
            .resources_for(state.baseline())
            .await
            .expect("resources");
        let registry = state.make_registry();
        let lane_touched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let touched = lane_touched.clone();
        let result = super::super::dispatch::catch_up_corpus(&res, &registry, &corpus, move || {
            let touched = touched.clone();
            async move {
                touched.store(true, Ordering::Relaxed);
                panic!("no-work plan must never acquire the write lane");
                #[allow(unreachable_code)]
                Err("unreachable")
            }
        })
        .await;

        assert!(matches!(result, Ok(None)));
        assert!(!lane_touched.load(Ordering::Relaxed));
        assert!(
            state.write_lane().try_acquire().is_ok(),
            "lane must be untouched when the plan has no work",
        );
    }

    #[tokio::test]
    async fn write_lane_per_batch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let big_root = tmp.path().join("big");
        let small_root = tmp.path().join("small");
        std::fs::create_dir_all(&big_root).expect("mkdir big");
        std::fs::create_dir_all(&small_root).expect("mkdir small");
        for n in 0..20 {
            std::fs::write(
                big_root.join(format!("f{n}.md")),
                format!("# F{n}\n\nbody\n"),
            )
            .expect("write big file");
        }
        std::fs::write(small_root.join("s.md"), "# S\n\nbody\n").expect("write small file");
        let corpus = |name: &str, root: &std::path::Path| CorpusConfig {
            name: name.to_string(),
            paths: vec![root.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".to_string()],
            exclude: Vec::new(),
            global: false,
        };
        let big = corpus("big", &big_root);
        let small = corpus("small", &small_root);
        let state = test_state().await;
        let res = Arc::new(
            state
                .resources_for(state.baseline())
                .await
                .expect("resources"),
        );

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let parked = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let big_task = tokio::spawn({
            let (state, res) = (state.clone(), res.clone());
            let (calls, parked, resume) = (calls.clone(), parked.clone(), resume.clone());
            async move {
                super::super::dispatch::catch_up_corpus(
                    &res,
                    &state.make_registry(),
                    &big,
                    move || {
                        let (state, calls) = (state.clone(), calls.clone());
                        let (parked, resume) = (parked.clone(), resume.clone());
                        async move {
                            if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                                parked.notify_one();
                                resume.notified().await;
                            }
                            state.acquire_write_lane().await
                        }
                    },
                )
                .await
            }
        });

        tokio::time::timeout(Duration::from_secs(10), parked.notified())
            .await
            .expect("large catch-up reaches its second batch");
        let small_stats = tokio::time::timeout(
            Duration::from_secs(10),
            super::super::dispatch::catch_up_corpus(
                &res,
                &state.make_registry(),
                &small,
                super::super::dispatch::state_write_lane(&state),
            ),
        )
        .await
        .expect("small catch-up must write while the large one waits between batches")
        .expect("small catch-up");
        assert!(small_stats.is_some());
        assert!(
            !big_task.is_finished(),
            "large catch-up is still between batches when the small one finishes",
        );

        resume.notify_one();
        let big_stats = big_task
            .await
            .expect("join")
            .expect("large catch-up")
            .expect("large catch-up had work");
        assert_eq!(big_stats.files_upserted, 20);
        assert!(
            state.write_lane().try_acquire().is_ok(),
            "lane must be free after both catch-ups",
        );
    }

    #[tokio::test]
    async fn touch_activity_advances_the_idle_clock() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        let state = DaemonState::open(cfg, None).await.expect("open");
        state.inner.last_activity_secs.store(1, Ordering::Relaxed);
        assert!(
            state.should_idle_exit_at(300, 1000),
            "clock stale at 1 s; now=1000 is well past idle",
        );
        state.touch_activity(WorkClass::External, IdleClock::Restart);
        assert!(
            !state.should_idle_exit_at(300, state.last_activity_secs() + 1),
            "touch_activity must reset the clock so a fresh now is not idle",
        );
    }

    #[tokio::test]
    async fn enter_connection_and_touch_activity_track_per_class_state() {
        let state = test_state().await;
        let baseline = state.last_activity_secs();

        let ext = state.enter_connection(WorkClass::External);
        assert_eq!(
            state
                .inner
                .active_external_connections
                .load(Ordering::SeqCst),
            1
        );
        assert_eq!(
            state
                .inner
                .active_internal_connections
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(
            state.inner.active_connections.load(Ordering::SeqCst),
            1,
            "aggregate must still count both classes",
        );

        let int = state.enter_connection(WorkClass::Internal);
        assert_eq!(
            state
                .inner
                .active_internal_connections
                .load(Ordering::SeqCst),
            1
        );
        assert_eq!(state.inner.active_connections.load(Ordering::SeqCst), 2);

        state.touch_activity(WorkClass::External, IdleClock::Restart);
        assert!(
            state
                .inner
                .external_last_activity_secs
                .load(Ordering::Relaxed)
                >= baseline
        );
        assert_eq!(
            state
                .inner
                .internal_last_activity_secs
                .load(Ordering::Relaxed),
            baseline,
            "External touch must not stamp the Internal clock",
        );

        state.touch_activity(WorkClass::Internal, IdleClock::Restart);
        assert!(
            state
                .inner
                .internal_last_activity_secs
                .load(Ordering::Relaxed)
                >= baseline
        );

        drop(ext);
        assert_eq!(
            state
                .inner
                .active_external_connections
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(
            state.inner.active_connections.load(Ordering::SeqCst),
            1,
            "aggregate reflects only the dropped guard",
        );

        drop(int);
        assert_eq!(
            state
                .inner
                .active_internal_connections
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(state.inner.active_connections.load(Ordering::SeqCst), 0);

        // Existing predicate (aggregate-based) must be unaffected by class split.
        assert!(!state.should_idle_exit_at(300, baseline + 1));
    }

    /// Source-pin (ADR daemon-rework-002): every `enter_connection` call site
    /// must name its `WorkClass` with an explicit literal. Misclassifying (or
    /// defaulting) a caller re-opens the maintenance-starvation incident this
    /// split fixed, so a future zero-arg wrapper or `impl Default for
    /// WorkClass` cannot sneak past review: this scan fails the build instead.
    #[test]
    fn every_enter_connection_call_site_declares_a_work_class() {
        fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read_dir under src") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    rs_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rs_files(&src, &mut files);

        let needle = ".enter_connection";
        let mut call_sites = 0usize;
        for path in files {
            let text =
                std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
            let mut start = 0;
            while let Some(found) = text[start..].find(needle) {
                let after = &text[start + found + needle.len()..];
                start += found + needle.len();
                // Only method calls count; prose mentions have no `(`.
                let Some(args) = after.trim_start().strip_prefix('(') else {
                    continue;
                };
                call_sites += 1;
                assert!(
                    args.trim_start().starts_with("WorkClass::"),
                    "{path:?}: `enter_connection` call site must pass an explicit \
                     `WorkClass::` literal (ADR daemon-rework-002); found: {:?}",
                    after.chars().take(40).collect::<String>(),
                );
            }
        }
        assert!(
            call_sites >= 4,
            "expected at least the four production call sites (server, watcher, \
             boot catch-up, maintenance tick); scan found {call_sites} -- did the \
             scan root move?",
        );
    }

    #[tokio::test]
    async fn defer_count_resets_and_increments() {
        let state = test_state().await;
        assert_eq!(state.defer_count(), 0);
        assert_eq!(state.increment_defer_count(), 1);
        assert_eq!(state.increment_defer_count(), 2);
        assert_eq!(state.defer_count(), 2);
        state.reset_defer_count();
        assert_eq!(state.defer_count(), 0);
    }

    #[tokio::test]
    async fn watcher_counters_track_events_and_reindex_outcomes() {
        let state = test_state().await;
        state.record_watcher_events(3);
        state.record_watcher_reindex(false);
        state.record_watcher_reindex(true);
        assert_eq!(state.watcher_counters_snapshot(), (3, 2, 1));
    }

    #[tokio::test]
    async fn ladder_trip_storage_records_and_overwrites_the_latest_action() {
        let state = test_state().await;
        assert_eq!(state.last_ladder_trip(), None);

        state.record_ladder_trip(LadderAction::ForceMaintenance);
        assert_eq!(
            state.last_ladder_trip().expect("trip recorded").action,
            LadderAction::ForceMaintenance,
        );

        state.record_ladder_trip(LadderAction::WatchdogTrip);
        assert_eq!(
            state.last_ladder_trip().expect("trip recorded").action,
            LadderAction::WatchdogTrip,
        );
    }

    /// Regression for the correctness finding fixed alongside this test:
    /// idle accounting must key off `Instant`-based monotonic ticks, not
    /// wall-clock Unix seconds, so an NTP correction or manual clock change
    /// can't make the daemon exit immediately after activity or postpone
    /// exit until the clock catches up. A process-relative monotonic clock
    /// reads small (seconds since this test binary started); a wall-clock
    /// Unix-seconds reading is always > 1.7 billion (2024+). If this ever
    /// regresses to `unix_secs()`-style wall time, `monotonic_secs()` jumps
    /// to the same huge magnitude and this assertion fails.
    #[test]
    fn idle_clock_is_monotonic_not_wall_clock() {
        let wall_clock_secs = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_secs();
        let monotonic = monotonic_secs();
        assert!(
            monotonic < wall_clock_secs / 2,
            "idle clock must be process-relative (Instant-based), not wall-clock \
             Unix seconds: monotonic={monotonic}, wall_clock={wall_clock_secs}",
        );
    }

    #[tokio::test]
    async fn crossencoder_guard_recovers_after_native_panic() {
        struct PanicCrossencoder;
        impl Crossencoder for PanicCrossencoder {
            fn rerank(
                &mut self,
                _query: &str,
                _hits: &mut [SearchHit],
            ) -> hallouminate_domain::common::Result<()> {
                panic!("test crossencoder panic");
            }
        }

        let state = test_state().await;
        let initializations = Arc::new(AtomicUsize::new(0));
        let initialize: CrossencoderInitializer = {
            let initializations = Arc::clone(&initializations);
            Box::new(move || {
                if initializations.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Box::new(PanicCrossencoder) as Box<dyn Crossencoder>)
                } else {
                    Ok(Box::new(NoopCrossencoder) as Box<dyn Crossencoder>)
                }
            })
        };
        install_test_crossencoder(&state, "bge-reranker-base", initialize);
        let mut first = state
            .crossencoder(Some("bge-reranker-base"))
            .expect("first")
            .expect("configured");
        let panic_result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| first.rerank("q", &mut [])));
        assert!(panic_result.is_err());
        drop(first);

        let mut second = state
            .crossencoder(Some("bge-reranker-base"))
            .expect("second")
            .expect("configured");
        assert!(second.rerank("q", &mut []).is_ok());
        assert_eq!(initializations.load(Ordering::SeqCst), 2);
    }
    #[test]
    fn crossencoder_guard_updates_last_use_on_drop() {
        let last_use_secs = Arc::new(AtomicU64::new(u64::MAX));
        let before_drop = monotonic_secs();
        let initialize: CrossencoderInitializer =
            Box::new(|| Ok(Box::new(NoopCrossencoder) as Box<dyn Crossencoder>));
        let model = Arc::new(StdMutex::new(CrossencoderSlot {
            model: None,
            initialize,
        }));

        drop(CrossencoderGuard {
            model,
            last_use_secs: Arc::clone(&last_use_secs),
        });

        let observed = last_use_secs.load(Ordering::Relaxed);
        assert_ne!(observed, u64::MAX);
        assert!(
            observed >= before_drop,
            "drop should stamp crossencoder use at or after guard lifetime start: observed {observed}, before {before_drop}",
        );
    }

    #[tokio::test]
    async fn prune_stale_backups_removes_dirs_at_or_past_max_age() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground_dir = tmp.path().join("ground");
        tokio::fs::create_dir_all(&ground_dir)
            .await
            .expect("create ground dir");
        let stale = tmp.path().join("ground.bak-v1");
        let unrelated = tmp.path().join("other-dir");
        tokio::fs::create_dir_all(&stale)
            .await
            .expect("create stale backup");
        tokio::fs::create_dir_all(&unrelated)
            .await
            .expect("create unrelated dir");

        let max_age = Duration::from_secs(1);
        let now = SystemTime::now() + Duration::from_secs(10);

        prune_stale_backups(&ground_dir, now, max_age)
            .await
            .expect("prune");

        assert!(!stale.exists(), "backup past max_age must be pruned");
        assert!(
            unrelated.exists(),
            "dirs that don't match the backup prefix must be left alone",
        );
    }

    #[tokio::test]
    async fn prune_stale_backups_keeps_dirs_within_max_age() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground_dir = tmp.path().join("ground");
        tokio::fs::create_dir_all(&ground_dir)
            .await
            .expect("create ground dir");
        let fresh = tmp.path().join("ground.bak-v2");
        tokio::fs::create_dir_all(&fresh)
            .await
            .expect("create fresh backup");

        prune_stale_backups(&ground_dir, SystemTime::now(), STALE_BACKUP_MAX_AGE)
            .await
            .expect("prune");

        assert!(fresh.exists(), "backup younger than max_age must survive");
    }

    #[tokio::test]
    async fn prune_stale_backups_keeps_non_numeric_suffix_even_if_stale() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground_dir = tmp.path().join("ground");
        tokio::fs::create_dir_all(&ground_dir)
            .await
            .expect("create ground dir");
        // Shares the `<base>.bak-v` prefix but the suffix isn't all digits;
        // must never be treated as a pruneable version backup.
        let lookalike = tmp.path().join("ground.bak-vault");
        tokio::fs::create_dir_all(&lookalike)
            .await
            .expect("create lookalike dir");

        let max_age = Duration::from_secs(1);
        let now = SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60);

        prune_stale_backups(&ground_dir, now, max_age)
            .await
            .expect("prune");

        assert!(
            lookalike.exists(),
            "non-numeric-suffix dir must survive even when older than max_age",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prune_stale_backups_does_not_follow_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground_dir = tmp.path().join("ground");
        let target = tmp.path().join("target");
        tokio::fs::create_dir(&ground_dir)
            .await
            .expect("ground dir");
        tokio::fs::create_dir(&target).await.expect("target dir");
        tokio::fs::write(target.join("sentinel"), "keep")
            .await
            .expect("sentinel");
        let configured_dir = tmp.path().join("configured");
        std::os::unix::fs::symlink(&ground_dir, &configured_dir).expect("configured symlink");
        let backup = tmp.path().join("ground.bak-v1");
        tokio::fs::create_dir(&backup)
            .await
            .expect("expired backup");
        let link = tmp.path().join("ground.bak-v2");
        std::os::unix::fs::symlink(&target, &link).expect("symlink backup");
        prune_stale_backups(
            &configured_dir,
            SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60),
            Duration::from_secs(1),
        )
        .await
        .expect("prune");
        assert!(!backup.exists(), "expired physical backup must be removed");
        assert!(link.is_symlink(), "symlink backup must remain");
        assert_eq!(
            tokio::fs::read_to_string(target.join("sentinel"))
                .await
                .expect("target data"),
            "keep"
        );
    }

    #[tokio::test]
    async fn move_stale_store_stamps_backup_mtime_to_now() {
        // `rename(2)` preserves the source dir's mtime, so a store idle >30d
        // would already look prunable the instant it's moved aside — the
        // whole point of the recovery window collapses. Give the source an
        // artificially old mtime, move it, and confirm `prune_stale_backups`
        // does NOT delete the fresh backup.
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground_dir = tmp.path().join("ground");
        tokio::fs::create_dir_all(&ground_dir)
            .await
            .expect("create ground dir");

        let owner = StoreLockOwner::for_process();
        let store_lock = LanceStore::lock(&ground_dir, &owner).await.expect("lock");
        let meta = ground_dir.join("meta.toml");
        std::fs::write(&meta, "stale").expect("meta");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(0o644))
                .expect("readable stale metadata");
        }

        let old_mtime = SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60);
        let dir = ground_dir.clone();
        tokio::task::spawn_blocking(move || set_directory_modified(&dir, old_mtime))
            .await
            .expect("join")
            .expect("backdate ground dir mtime");

        move_stale_store(&ground_dir, 1, store_lock, MigrationPurpose::Request)
            .await
            .expect("move");

        let bak = tmp.path().join("ground.bak-v1");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                std::fs::metadata(&bak).expect("backup metadata").mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(bak.join("meta.toml"))
                    .expect("stale metadata")
                    .mode()
                    & 0o777,
                0o644
            );
        }
        prune_stale_backups(&ground_dir, SystemTime::now(), STALE_BACKUP_MAX_AGE)
            .await
            .expect("prune");

        assert!(
            bak.exists(),
            "backup just moved aside must survive its own boot's prune, \
             even though the source dir's mtime was 60d old",
        );
    }

    #[tokio::test]
    async fn pending_boot_rebuild_protects_aged_backup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground = tmp.path().join("ground");
        let source = tmp.path().join("corpus");
        std::fs::create_dir(&source).expect("corpus");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = ground.to_string_lossy().into_owned();
        cfg.corpora = vec![CorpusConfig {
            name: "docs".into(),
            paths: vec![source.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".into()],
            exclude: vec![],
            global: false,
        }];
        let _seeded = seed_stale_store(&ground, &cfg).await;
        let owner = StoreLockOwner::for_process();
        let lock = LanceStore::lock(&ground, &owner).await.expect("lock");
        let version = hallouminate_adapters::default_schema_version_pub() - 1;
        move_stale_store(&ground, version, lock, MigrationPurpose::Boot)
            .await
            .expect("publish backup");
        let backup = ground.with_file_name(format!("ground.bak-v{version}"));
        let identity = directory_identity(&backup).expect("published backup identity");
        let aged = SystemTime::now() - STALE_BACKUP_MAX_AGE - Duration::from_secs(86_400);
        set_directory_modified(&backup, aged).expect("age");
        prune_stale_backups(&ground, SystemTime::now(), STALE_BACKUP_MAX_AGE)
            .await
            .expect("prune while rebuild pending");
        assert!(directory_identity(&backup).expect("pending backup") == identity);
    }

    #[tokio::test]
    async fn published_migration_proof_limits_cleanup_and_protects_backup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground = tmp.path().join("ground");
        let stage = migration_stage(&ground);
        let next = stage.join("next");
        let previous = stage.join("previous");
        let backup = tmp.path().join("ground.bak-v1");
        std::fs::create_dir(&ground).expect("ground");
        create_private_dir(&stage).expect("stage");
        create_private_dir(&next).expect("next");
        std::fs::create_dir(&previous).expect("previous");
        std::fs::write(previous.join("sentinel"), "prior").expect("prior data");
        std::fs::write(next.join("meta.toml"), "stale").expect("staged data");
        let proof = MigrationProof {
            version: 1,
            stage: directory_identity(&stage).expect("stage identity"),
            next: directory_identity(&next).expect("next identity"),
            previous: Some(directory_identity(&previous).expect("prior identity")),
        };
        std::fs::write(
            migration_marker(&ground),
            serde_json::to_vec(&proof).expect("serialize proof"),
        )
        .expect("proof");
        std::fs::rename(&next, &backup).expect("publish");

        let unknown = stage.join("unknown");
        std::fs::write(&unknown, "keep").expect("unknown entry");
        let error = verify_published_migration(&ground)
            .err()
            .expect("unknown stage entry must refuse recovery");
        assert!(error.to_string().contains("unknown migration stage entry"));
        assert_eq!(
            std::fs::read_to_string(&unknown).expect("unknown data"),
            "keep"
        );
        assert_eq!(
            std::fs::read_to_string(previous.join("sentinel")).expect("prior data"),
            "prior"
        );
        std::fs::remove_file(&unknown).expect("remove test entry");

        prune_stale_backups(
            &ground,
            SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60),
            Duration::from_secs(1),
        )
        .await
        .expect("prune");
        assert!(
            backup.join("meta.toml").exists(),
            "proof must protect exact backup"
        );

        let migration = verify_published_migration(&ground)
            .expect("verify publication")
            .expect("published migration");
        cleanup_published_migration(&migration).expect("cleanup");
        assert!(!stage.exists(), "stage must be removed");
        assert!(
            !migration_marker(&ground).exists(),
            "proof must be removed last"
        );
        assert_eq!(
            std::fs::read_to_string(backup.join("meta.toml")).expect("backup"),
            "stale"
        );
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_recovery_removes_receipt_before_staged_next() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ground = tmp.path().join("ground");
        let stage = migration_stage(&ground);
        let next = stage.join("next");
        std::fs::create_dir(&ground).expect("ground");
        create_private_dir(&stage).expect("stage");
        create_private_dir(&next).expect("next");
        let proof = MigrationProof {
            version: 1,
            stage: directory_identity(&stage).expect("stage identity"),
            next: directory_identity(&next).expect("next identity"),
            previous: None,
        };
        std::fs::write(
            migration_marker(&ground),
            serde_json::to_vec(&proof).expect("serialize proof"),
        )
        .expect("proof");

        std::fs::set_permissions(&ground, std::fs::Permissions::from_mode(0o500))
            .expect("read-only ground dir");
        let interrupted = recover_interrupted_migration(&ground);
        std::fs::set_permissions(&ground, std::fs::Permissions::from_mode(0o700))
            .expect("writable ground dir");
        assert!(
            interrupted.is_err(),
            "receipt removal must fail in a read-only ground dir"
        );

        recover_interrupted_migration(&ground).expect("resume interrupted recovery");
        let published = verify_published_migration(&ground)
            .expect("interrupted recovery must leave a recoverable state");
        assert!(published.is_none(), "recovery must remove the receipt");
        assert!(!stage.exists(), "recovery must remove the stage");
    }

    #[test]
    fn recovery_completes_with_empty_next_and_no_receipt() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground = tmp.path().join("ground");
        let stage = migration_stage(&ground);
        std::fs::create_dir(&ground).expect("ground");
        create_private_dir(&stage).expect("stage");
        create_private_dir(&stage.join("next")).expect("next");

        recover_interrupted_migration(&ground).expect("recover stage without receipt");
        assert!(!stage.exists(), "recovery must remove the stage");
        assert!(
            verify_published_migration(&ground)
                .expect("verify after recovery")
                .is_none()
        );
    }

    #[test]
    fn recovery_discards_torn_receipt_before_any_move() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground = tmp.path().join("ground");
        let stage = migration_stage(&ground);
        std::fs::create_dir(&ground).expect("ground");
        std::fs::write(ground.join("meta.toml"), "active").expect("active meta");
        create_private_dir(&stage).expect("stage");
        create_private_dir(&stage.join("next")).expect("next");
        std::fs::write(migration_marker(&ground), b"{\"version\":1,\"st").expect("torn receipt");

        recover_interrupted_migration(&ground).expect("recover torn receipt");
        assert!(!stage.exists(), "recovery must remove the stage");
        assert!(
            !migration_marker(&ground).exists(),
            "recovery must remove the torn receipt"
        );
        assert_eq!(
            std::fs::read_to_string(ground.join("meta.toml")).expect("active meta"),
            "active"
        );
    }

    #[test]
    fn recovery_keeps_torn_receipt_when_next_holds_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ground = tmp.path().join("ground");
        let stage = migration_stage(&ground);
        let next = stage.join("next");
        std::fs::create_dir(&ground).expect("ground");
        create_private_dir(&stage).expect("stage");
        create_private_dir(&next).expect("next");
        std::fs::write(next.join("meta.toml"), "staged").expect("staged meta");
        std::fs::write(migration_marker(&ground), b"").expect("torn receipt");

        let recovered = recover_interrupted_migration(&ground);
        assert!(
            recovered.is_err(),
            "a torn receipt beside staged entries must stop recovery"
        );
        assert!(migration_marker(&ground).exists());
        assert_eq!(
            std::fs::read_to_string(next.join("meta.toml")).expect("staged meta"),
            "staged"
        );
    }

    /// C0 regression (state.rs unit half): `resources_for` must key its
    /// cache on `storage.ground_dir` alone, without going through the
    /// config-merge layer at all (hermetic — no repo-discovery, no scalar-
    /// conflict guard). Two effective `Config`s differing only in
    /// `ground_dir` must resolve to two distinct `RequestResources`, each
    /// rooted at its own tempdir; the same config queried twice must return
    /// the identical cached `Arc` rather than opening a second store.
    #[tokio::test]
    async fn resources_for_keys_on_ground_dir() {
        let tmp_a = tempfile::tempdir().expect("tempdir a");
        let tmp_b = tempfile::tempdir().expect("tempdir b");

        let mut cfg_a = Config::default();
        cfg_a.embeddings.enabled = false;
        cfg_a.storage.ground_dir = tmp_a.path().to_string_lossy().into_owned();

        let mut cfg_b = cfg_a.clone();
        cfg_b.storage.ground_dir = tmp_b.path().to_string_lossy().into_owned();

        let state = DaemonState::open(cfg_a.clone(), None)
            .await
            .expect("open daemon state");

        let res_a1 = state
            .resources_for(&cfg_a)
            .await
            .expect("resources_for cfg_a (first call)");
        let res_a2 = state
            .resources_for(&cfg_a)
            .await
            .expect("resources_for cfg_a (second call)");
        assert!(
            Arc::ptr_eq(&res_a1, &res_a2),
            "same config must resolve the same cached RequestResources Arc, \
             not rebuild or reopen a second store",
        );

        let res_b = state
            .resources_for(&cfg_b)
            .await
            .expect("resources_for cfg_b");
        assert!(
            !Arc::ptr_eq(&res_a1, &res_b),
            "a different ground_dir must key a distinct RequestResources entry",
        );
        // The baseline store keeps the configured path. A store that
        // `resources_for` opens keeps the canonical path of its resource key.
        assert_eq!(
            res_a1.ground_dir,
            tmp_a.path(),
            "cfg_a's resources must be rooted at tmp_a's ground_dir",
        );
        assert_eq!(
            res_b.ground_dir,
            tmp_b.path().canonicalize().expect("canonicalize tempdir b"),
            "cfg_b's resources must be rooted at tmp_b's ground_dir, not cfg_a's",
        );
        assert!(
            tmp_b.path().join("meta.toml").exists(),
            "resources_for must open (and initialize) a store at the new \
             ground_dir on first use",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resources_for_baseline_reuses_baseline_through_symlinked_ground_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).expect("real ground dir");
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("ground dir symlink");

        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = link.to_string_lossy().into_owned();

        let state = DaemonState::open(cfg, None)
            .await
            .expect("open daemon state");
        let resources = state
            .resources_for(state.baseline())
            .await
            .expect("baseline config must reuse the baseline store");
        assert!(
            Arc::ptr_eq(&resources, &state.inner.baseline_resources),
            "baseline config must resolve the baseline RequestResources, not open a second store",
        );
    }

    /// C0 regression: concurrent `resources_for` calls sharing one key must
    /// build the entry exactly once. The per-key build lock serializes the
    /// racing tasks so only the first opens the store; the rest re-check the
    /// cache and reuse it. A naive "drop the map lock, then insert" fix would
    /// let two tasks open a second `LanceStore` on the same ground dir,
    /// breaking the single-open-per-ground-dir invariant — this asserts every
    /// racer resolves to the identical `Arc`.
    #[tokio::test]
    async fn resources_for_builds_once_under_concurrent_same_key_calls() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();

        let state = DaemonState::open(cfg.clone(), None)
            .await
            .expect("open daemon state");

        // Race the builders on a ground_dir the boot-built baseline does NOT
        // own: the fresh key has no cache entry, so all 16 calls contend on
        // the build path. (Evicting the baseline entry instead would leave
        // its live store holding the ground dir's single-owner flock — #204 —
        // and the rebuild would correctly refuse.)
        let tmp_race = tempfile::tempdir().expect("tempdir race");
        cfg.storage.ground_dir = tmp_race.path().to_string_lossy().into_owned();

        let mut handles = Vec::new();
        for _ in 0..16 {
            let state = state.clone();
            let cfg = cfg.clone();
            handles.push(tokio::spawn(async move {
                state.resources_for(&cfg).await.expect("resources_for")
            }));
        }

        let mut resolved = Vec::new();
        for h in handles {
            resolved.push(h.await.expect("join resources_for task"));
        }

        let first = &resolved[0];
        for (i, res) in resolved.iter().enumerate() {
            assert!(
                Arc::ptr_eq(first, res),
                "racer {i} resolved a different RequestResources Arc — the \
                 store was opened more than once for one ground dir",
            );
        }
    }

    /// #589 regression: a repo-level `[storage].ground_dir` override can hold
    /// an older-schema store. The first request moves it aside and opens a
    /// fresh store without a reindex. The admitted catch-up then refills it.
    #[tokio::test]
    async fn resources_for_moves_stale_override_store_and_catch_up_refills_it() {
        let baseline_dir = tempfile::tempdir().expect("baseline tempdir");
        let corpus_dir = tempfile::tempdir().expect("corpus tempdir");
        let override_root = tempfile::tempdir().expect("override tempdir");
        let (state, cfg, ground_dir) =
            override_fixture(baseline_dir.path(), corpus_dir.path(), override_root.path()).await;
        let StaleSeed {
            current,
            stale,
            backup_meta,
        } = seed_stale_store(&ground_dir, &cfg).await;
        let aged_backup = override_root.path().join("ground.bak-v0");
        std::fs::create_dir(&aged_backup).expect("create aged backup");
        let aged = SystemTime::now() - STALE_BACKUP_MAX_AGE - Duration::from_secs(86_400);
        set_directory_modified(&aged_backup, aged).expect("age the backup");

        let resources = state
            .resources_for(&cfg)
            .await
            .expect("a stale override store must open on the first request");

        assert_eq!(
            std::fs::read_to_string(&backup_meta).expect("read backup meta"),
            stale,
            "the stale store must move aside",
        );
        assert_eq!(
            std::fs::read_to_string(ground_dir.join("meta.toml")).expect("read fresh meta"),
            current,
            "the fresh store must carry the current schema metadata",
        );
        assert!(
            !aged_backup.exists(),
            "the request must prune backups past the maximum age",
        );
        assert_eq!(
            resources.store.count_rows().await.expect("count rows"),
            0,
            "the request must not reindex inline",
        );

        catch_up_override(&state, &resources, &cfg).await;
        assert_ground_finds_arrakis(&resources, &cfg).await;
    }

    struct StaleSeed {
        current: String,
        stale: String,
        backup_meta: PathBuf,
    }

    /// Seed an empty store at `ground_dir`, then rewrite its `meta.toml` to
    /// the schema version before the current one.
    async fn seed_stale_store(ground_dir: &Path, cfg: &Config) -> StaleSeed {
        {
            let _store = LanceStore::open_or_create(
                ground_dir,
                &cfg.embeddings.model,
                cfg.embeddings.quantized,
                cfg.embeddings.enabled,
                None,
            )
            .await
            .expect("seed override store");
        }
        let current_version = hallouminate_adapters::default_schema_version_pub();
        let stale_version = current_version - 1;
        let meta_path = ground_dir.join("meta.toml");
        let current = std::fs::read_to_string(&meta_path).expect("read seeded meta");
        let stale = current.replace(
            &format!("schema_version = {current_version}"),
            &format!("schema_version = {stale_version}"),
        );
        assert_ne!(
            stale, current,
            "seeded meta must carry the current schema version"
        );
        std::fs::write(&meta_path, &stale).expect("write stale meta");
        let backup_meta = ground_dir
            .with_file_name(format!("ground.bak-v{stale_version}"))
            .join("meta.toml");
        StaleSeed {
            current,
            stale,
            backup_meta,
        }
    }

    /// Lexical-only daemon plus an override config whose ground dir sits at
    /// `<override_root>/ground` and whose one corpus holds one markdown file.
    async fn override_fixture(
        baseline_dir: &Path,
        corpus_dir: &Path,
        override_root: &Path,
    ) -> (DaemonState, Config, PathBuf) {
        let mut baseline = Config::default();
        baseline.embeddings.enabled = false;
        baseline.storage.ground_dir = baseline_dir.to_string_lossy().into_owned();
        let state = DaemonState::open(baseline.clone(), None)
            .await
            .expect("open daemon state");
        std::fs::write(
            corpus_dir.join("arrakis.md"),
            "# Arrakis\n\nThe spice must flow.\n",
        )
        .expect("write corpus file");
        let ground_dir = override_root.join("ground");
        let mut cfg = baseline;
        cfg.storage.ground_dir = ground_dir.to_string_lossy().into_owned();
        cfg.corpora = vec![CorpusConfig {
            name: "docs".into(),
            paths: vec![corpus_dir.to_string_lossy().into_owned()],
            globs: vec!["**/*.md".into()],
            exclude: vec![],
            global: false,
        }];
        (state, cfg, ground_dir)
    }

    /// Run the watcher's admitted catch-up for the override corpus.
    async fn catch_up_override(state: &DaemonState, resources: &RequestResources, cfg: &Config) {
        super::super::dispatch::catch_up_corpus(
            resources,
            &state.make_registry(),
            &cfg.corpora[0],
            super::super::dispatch::state_write_lane(state),
        )
        .await
        .expect("catch up the override corpus");
    }

    async fn assert_ground_finds_arrakis(resources: &RequestResources, cfg: &Config) {
        let response = ground(
            "spice",
            &cfg.corpora[0],
            resources.store.as_ref(),
            None,
            rerank_opts(),
        )
        .await
        .expect("ground the override store");
        let mut paths = Vec::new();
        for path in response.docs.keys() {
            paths.push(path.clone());
        }
        assert_eq!(paths.len(), 1, "one file must match: {paths:?}");
        assert!(
            paths[0].ends_with("arrakis.md"),
            "hit must be arrakis.md: {paths:?}"
        );
    }

    /// Press attack (#589): concurrent first requests to one stale override
    /// must move the stale store aside once. A second mover renames the
    /// fresh store over the stale backup.
    #[tokio::test]
    async fn concurrent_requests_move_stale_override_store_once() {
        let baseline_dir = tempfile::tempdir().expect("baseline tempdir");
        let corpus_dir = tempfile::tempdir().expect("corpus tempdir");
        let override_root = tempfile::tempdir().expect("override tempdir");
        let (state, cfg, ground_dir) =
            override_fixture(baseline_dir.path(), corpus_dir.path(), override_root.path()).await;
        let StaleSeed {
            current,
            stale,
            backup_meta,
        } = seed_stale_store(&ground_dir, &cfg).await;

        let mut handles = Vec::new();
        for _ in 0..8 {
            let state = state.clone();
            let cfg = cfg.clone();
            handles.push(tokio::spawn(async move {
                state.resources_for(&cfg).await.expect("resources_for")
            }));
        }
        let mut resolved = Vec::new();
        for handle in handles {
            resolved.push(handle.await.expect("join resources_for task"));
        }

        let first = &resolved[0];
        for (i, res) in resolved.iter().enumerate() {
            assert!(
                Arc::ptr_eq(first, res),
                "racer {i} resolved a different RequestResources Arc",
            );
        }
        assert_one_store_and_one_backup(override_root.path(), &backup_meta);
        assert_eq!(
            std::fs::read_to_string(&backup_meta).expect("read backup meta"),
            stale,
            "the backup must hold the original stale store, not a fresh one",
        );
        assert_eq!(
            std::fs::read_to_string(ground_dir.join("meta.toml")).expect("read fresh meta"),
            current,
        );
    }

    fn assert_one_store_and_one_backup(override_root: &Path, backup_meta: &Path) {
        let backup_dir = backup_meta.parent().expect("backup dir");
        let mut siblings = Vec::new();
        for entry in std::fs::read_dir(override_root).expect("read override root") {
            siblings.push(entry.expect("dir entry").file_name());
        }
        siblings.sort();
        assert_eq!(
            siblings,
            vec![
                std::ffi::OsString::from("ground"),
                backup_dir.file_name().expect("backup name").to_os_string(),
            ],
            "exactly one store and one backup must exist",
        );
    }

    /// Press attack (#589): two resource keys can name one stale dir. Only
    /// the ground-dir lock stops the second key from moving the fresh store
    /// over the stale backup.
    #[tokio::test]
    async fn two_keys_on_one_stale_override_dir_move_it_once() {
        let baseline_dir = tempfile::tempdir().expect("baseline tempdir");
        let corpus_dir = tempfile::tempdir().expect("corpus tempdir");
        let override_root = tempfile::tempdir().expect("override tempdir");
        let (state, cfg, ground_dir) =
            override_fixture(baseline_dir.path(), corpus_dir.path(), override_root.path()).await;
        let StaleSeed {
            current: _,
            stale,
            backup_meta,
        } = seed_stale_store(&ground_dir, &cfg).await;
        let mut quantized = cfg.clone();
        quantized.embeddings.quantized = !cfg.embeddings.quantized;

        let mut handles = Vec::new();
        for request in [cfg, quantized] {
            let state = state.clone();
            handles.push(tokio::spawn(async move {
                state.resources_for(&request).await.map(|_| ())
            }));
        }
        let mut errors = Vec::new();
        for handle in handles {
            match handle.await.expect("join resources_for task") {
                Ok(()) => {}
                Err(error) => errors.push(format!("{error:#}")),
            }
        }

        assert_eq!(errors.len(), 1, "exactly one key must lose: {errors:?}");
        assert!(
            errors[0].contains("embedding store mismatch"),
            "the losing key must fail validation: {errors:?}",
        );
        assert_one_store_and_one_backup(override_root.path(), &backup_meta);
        assert_eq!(
            std::fs::read_to_string(&backup_meta).expect("read backup meta"),
            stale,
            "the backup must hold the original stale store",
        );
    }

    /// Press attack (#589): an override store with a different embedding
    /// model is not stale. The request must fail and leave the store in place.
    #[tokio::test]
    async fn override_store_with_other_model_fails_without_moving_it() {
        let baseline_dir = tempfile::tempdir().expect("baseline tempdir");
        let corpus_dir = tempfile::tempdir().expect("corpus tempdir");
        let override_root = tempfile::tempdir().expect("override tempdir");
        let (state, cfg, ground_dir) =
            override_fixture(baseline_dir.path(), corpus_dir.path(), override_root.path()).await;
        {
            let _store = LanceStore::open_or_create(
                &ground_dir,
                "intfloat/multilingual-e5-small",
                cfg.embeddings.quantized,
                cfg.embeddings.enabled,
                None,
            )
            .await
            .expect("seed store under another model");
        }
        let meta_path = ground_dir.join("meta.toml");
        let before = std::fs::read_to_string(&meta_path).expect("read meta before");

        let Err(err) = state.resources_for(&cfg).await else {
            panic!("a model mismatch must refuse, not rebuild");
        };

        let chain = format!("{err:#}");
        assert!(
            chain.contains("validate ground dir")
                && chain.contains("intfloat/multilingual-e5-small"),
            "error must come from metadata validation and name the stored model: {chain}",
        );
        assert_eq!(
            std::fs::read_to_string(&meta_path).expect("read meta after"),
            before,
            "a refused request must not touch the store",
        );
        let mut backups = Vec::new();
        for entry in std::fs::read_dir(override_root.path()).expect("read override root") {
            let name = entry.expect("dir entry").file_name();
            if name.to_string_lossy().contains(".bak-v") {
                backups.push(name);
            }
        }
        assert!(backups.is_empty(), "no backup may exist: {backups:?}");
    }

    /// #589 enabled path: an embedder failure on the first request must leave
    /// the stale store in place. The next request moves it, installs the
    /// embedder, and catch-up refills the fresh store.
    #[tokio::test]
    async fn failed_embedder_init_leaves_stale_override_store_in_place() {
        let baseline_dir = tempfile::tempdir().expect("baseline tempdir");
        let corpus_dir = tempfile::tempdir().expect("corpus tempdir");
        let override_root = tempfile::tempdir().expect("override tempdir");
        let (state, mut cfg, ground_dir) =
            override_fixture(baseline_dir.path(), corpus_dir.path(), override_root.path()).await;
        cfg.embeddings.enabled = true;
        let StaleSeed {
            current: _,
            stale,
            backup_meta,
        } = seed_stale_store(&ground_dir, &cfg).await;
        let registered = super::super::watch::register_runtime_corpora(
            &state,
            Some(override_root.path()),
            &cfg.corpora,
            &cfg,
        );
        assert!(registered.is_ok(), "register the override corpus");
        let Some(id) = state.watch_registry().begin_next_catch_up(1) else {
            panic!("a new registration must queue its catch-up");
        };
        state
            .watch_registry()
            .finish_catch_up(&id, Err("stale store".into()));
        assert!(
            state.watch_registry().begin_next_catch_up(1).is_none(),
            "a failed catch-up waits for the reconcile tick",
        );

        let failed = state
            .resources_for_with_initializer(&cfg, |_, _, _| async {
                Err(anyhow::anyhow!("model download failed"))
            })
            .await;
        let Err(err) = failed else {
            panic!("a failed embedder init must fail the request");
        };
        assert!(format!("{err:#}").contains("model download failed"));
        assert_eq!(
            std::fs::read_to_string(ground_dir.join("meta.toml")).expect("read meta"),
            stale,
            "a failed request must leave the stale store in place",
        );
        assert!(
            !backup_meta.exists(),
            "a failed request must not move the stale store",
        );
        assert!(
            state.watch_registry().begin_next_catch_up(1).is_none(),
            "a failed request must not queue a catch-up",
        );

        let resources = state
            .resources_for_with_initializer(&cfg, |_, _, _| async {
                Ok(Box::new(ZeroEmbedder) as Box<dyn EmbedBatch>)
            })
            .await
            .expect("the next request opens the override store");
        assert!(resources.store.embedder_available());
        assert_eq!(
            std::fs::read_to_string(&backup_meta).expect("read backup meta"),
            stale,
        );
        assert!(
            state.watch_registry().begin_next_catch_up(1).is_some(),
            "a stale move must queue the catch-up again",
        );
        catch_up_override(&state, &resources, &cfg).await;
        assert_ground_finds_arrakis(&resources, &cfg).await;
    }

    /// #589 boot path: when the stale store cannot move aside, boot fails and
    /// leaves the stale store in place. A file at the backup path blocks the move.
    #[tokio::test]
    async fn boot_move_failure_leaves_stale_store_in_place() {
        let root = tempfile::tempdir().expect("tempdir");
        let ground_dir = root.path().join("ground");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = ground_dir.to_string_lossy().into_owned();
        let StaleSeed {
            current: _,
            stale,
            backup_meta,
        } = seed_stale_store(&ground_dir, &cfg).await;
        let backup_path = backup_meta.parent().expect("backup path");
        std::fs::write(backup_path, "not a directory").expect("block the backup path");

        let Err(err) = DaemonState::open(cfg, None).await else {
            panic!("a failed move must fail boot");
        };

        assert_eq!(
            std::fs::read_to_string(ground_dir.join("meta.toml")).expect("read stale meta"),
            stale,
            "a failed move must leave the stale store in place: {err:#}",
        );
        assert!(backup_path.is_file(), "the blocking file must stay");
    }
    struct ZeroEmbedder;

    impl EmbedBatch for ZeroEmbedder {
        fn embed_batch(
            &mut self,
            texts: &[String],
            _role: EmbedRole,
        ) -> hallouminate_domain::common::Result<Vec<[f32; EMBEDDING_DIM]>> {
            Ok(vec![[0.0; EMBEDDING_DIM]; texts.len()])
        }
    }

    #[tokio::test]
    async fn cached_enabled_resource_retries_transient_embedder_failure() {
        let baseline_dir = tempfile::tempdir().expect("baseline tempdir");
        let mut baseline = Config::default();
        baseline.embeddings.enabled = false;
        baseline.storage.ground_dir = baseline_dir.path().to_string_lossy().into_owned();
        let state = DaemonState::open(baseline, None)
            .await
            .expect("open daemon state");

        let retry_dir = tempfile::tempdir().expect("retry tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = true;
        cfg.storage.ground_dir = retry_dir.path().to_string_lossy().into_owned();
        let store = LanceStore::open_or_create(
            retry_dir.path(),
            &cfg.embeddings.model,
            cfg.embeddings.quantized,
            true,
            None,
        )
        .await
        .expect("open enabled store without embedder");
        let cached = Arc::new(RequestResources {
            store: Arc::new(store),
            tokenizer: load_tokenizer(&cfg.embeddings.model).expect("tokenizer"),
            embeddings_enabled: true,
            ground_dir: retry_dir.path().to_path_buf(),
        });
        state
            .inner
            .resources
            .lock()
            .await
            .insert(ResourceKey::from_config(&cfg), Arc::clone(&cached));

        let first = state
            .resources_for_with_initializer(&cfg, |_, _, _| async {
                Err(anyhow::anyhow!("transient initialization failure"))
            })
            .await
            .expect("cached resources remain usable after retry failure");
        assert!(Arc::ptr_eq(&cached, &first));
        assert!(!first.store.embedder_available());

        let retried = state
            .resources_for_with_initializer(&cfg, |_, _, _| async {
                Ok(Box::new(ZeroEmbedder) as Box<dyn EmbedBatch>)
            })
            .await
            .expect("second request retries initialization");
        assert!(Arc::ptr_eq(&cached, &retried));
        assert!(retried.store.embedder_available());

        let normal = state
            .resources_for_with_initializer(&cfg, |_, _, _| async {
                panic!("ready cache hit must not initialize again")
            })
            .await
            .expect("normal request reuses repaired resource");
        assert!(Arc::ptr_eq(&retried, &normal));
    }

    // --- Test probe double: mutable atomic pressure signal for live-loop tests ---
    struct TestProbe(std::sync::atomic::AtomicBool);

    impl TestProbe {
        fn new(v: bool) -> Self {
            Self(std::sync::atomic::AtomicBool::new(v))
        }

        fn set(&self, v: bool) {
            self.0.store(v, Ordering::SeqCst);
        }
    }

    impl IoPressureProbe for TestProbe {
        fn elevated(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    // --- Decision matrix: maintenance_defer_reason_at ---

    #[tokio::test]
    async fn defer_reason_idle_and_clear_defers_nothing() {
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let probe = TestProbe::new(false);
        // Idle + no pressure means the caller would run a maintenance pass;
        // the pass itself is covered by the existing run_maintenance_tick tests.
        assert_eq!(state.maintenance_defer_reason_at(&probe, 1000), None);
    }

    #[tokio::test]
    async fn defer_reason_external_connection_defers_as_active() {
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let _conn = state.enter_connection(WorkClass::External);
        let probe = TestProbe::new(false);
        assert_eq!(
            state.maintenance_defer_reason_at(&probe, 1000),
            Some(DeferReason::Active),
        );
    }

    #[tokio::test]
    async fn defer_reason_recent_activity_defers_as_active() {
        let state = test_state().await;
        state.set_last_activity_secs_for_test(970);
        let probe = TestProbe::new(false);
        assert_eq!(
            state.maintenance_defer_reason_at(&probe, 1000),
            Some(DeferReason::Active),
        );
    }

    #[tokio::test]
    async fn defer_reason_external_activity_defers_as_active() {
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        state
            .inner
            .external_last_activity_secs
            .store(970, Ordering::Relaxed);
        state.inner.last_activity_secs.store(970, Ordering::Relaxed);
        let probe = TestProbe::new(false);
        assert_eq!(
            state.maintenance_defer_reason_at(&probe, 1000),
            Some(DeferReason::Active),
        );
    }

    #[tokio::test]
    async fn defer_reason_internal_connection_does_not_defer_maintenance() {
        // ADR daemon-rework-002: housekeeping never defers housekeeping. An
        // in-flight Internal guard (watcher batch, boot catch-up, maintenance
        // tick) must leave the daemon maintenance-eligible.
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let _conn = state.enter_connection(WorkClass::Internal);
        let probe = TestProbe::new(false);
        assert_eq!(state.maintenance_defer_reason_at(&probe, 1000), None);
    }

    #[tokio::test]
    async fn defer_reason_internal_connection_with_io_pressure_defers_as_io_pressure() {
        // With the class split, internal work must not mask the real defer
        // reason: an Internal guard plus elevated PSI reads as IoPressure
        // (pre-split it misread as Active), so the ladder and logs see why
        // maintenance actually waited.
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let _conn = state.enter_connection(WorkClass::Internal);
        let probe = TestProbe::new(true);
        assert_eq!(
            state.maintenance_defer_reason_at(&probe, 1000),
            Some(DeferReason::IoPressure),
        );
    }

    #[tokio::test]
    async fn defer_reason_internal_activity_does_not_defer_maintenance() {
        // The 2026-07-17 incident: the watcher stamping the shared clock kept
        // the daemon permanently "Active" and starved maintenance. Internal
        // activity alone must not read as Active.
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        state
            .inner
            .internal_last_activity_secs
            .store(970, Ordering::Relaxed);
        state.inner.last_activity_secs.store(970, Ordering::Relaxed);
        let probe = TestProbe::new(false);
        assert_eq!(state.maintenance_defer_reason_at(&probe, 1000), None);
    }

    #[tokio::test]
    async fn internal_housekeeping_alone_is_maintenance_eligible_but_defers_idle_exit() {
        // Acceptance (daemon-rework curd 5): when internal housekeeping is the
        // only activity, the daemon is maintenance-eligible while idle-exit
        // still waits for the housekeeping to finish (ADR-003 preserved).
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let conn = state.enter_connection(WorkClass::Internal);
        state
            .inner
            .internal_last_activity_secs
            .store(970, Ordering::Relaxed);
        state.inner.last_activity_secs.store(970, Ordering::Relaxed);
        let probe = TestProbe::new(false);
        assert_eq!(
            state.maintenance_defer_reason_at(&probe, 1000),
            None,
            "internal-only housekeeping must leave maintenance eligible",
        );
        assert!(
            !state.should_idle_exit_at(300, 100_000),
            "an in-flight Internal guard must defer idle-exit",
        );
        drop(conn);
        assert!(
            !state.should_idle_exit_at(300, 1000),
            "recent Internal activity (clock at 970) must defer idle-exit at now=1000",
        );
        assert!(
            state.should_idle_exit_at(300, 970 + 300),
            "once housekeeping completes and the window elapses, idle-exit fires",
        );
    }

    #[tokio::test]
    async fn defer_reason_io_pressure_defers_and_clears() {
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let probe = TestProbe::new(true);
        assert_eq!(
            state.maintenance_defer_reason_at(&probe, 1000),
            Some(DeferReason::IoPressure),
        );
        probe.set(false);
        assert_eq!(state.maintenance_defer_reason_at(&probe, 1000), None);
    }

    #[tokio::test]
    async fn defer_reason_active_takes_priority_over_io_pressure() {
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let _conn = state.enter_connection(WorkClass::External);
        let probe = TestProbe::new(true);
        assert_eq!(
            state.maintenance_defer_reason_at(&probe, 1000),
            Some(DeferReason::Active),
        );
    }

    // --- Boundary: is_idle at exactly the 60s activity window edge ---

    #[tokio::test]
    async fn defer_reason_idle_boundary_59s_is_still_active() {
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let probe = TestProbe::new(false);
        assert_eq!(
            state.maintenance_defer_reason_at(&probe, 59),
            Some(DeferReason::Active),
            "59s since last activity must not count as idle",
        );
    }

    #[tokio::test]
    async fn defer_reason_idle_boundary_60s_is_idle() {
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let probe = TestProbe::new(false);
        assert_eq!(
            state.maintenance_defer_reason_at(&probe, 60),
            None,
            "60s since last activity must count as idle (inclusive boundary)",
        );
    }

    #[tokio::test]
    async fn defer_reason_idle_boundary_61s_is_idle() {
        let state = test_state().await;
        state.set_last_activity_secs_for_test(0);
        let probe = TestProbe::new(false);
        assert_eq!(state.maintenance_defer_reason_at(&probe, 61), None);
    }

    // --- Live loop: paused-time, clock-free defer via active_connections ---

    #[tokio::test(start_paused = true)]
    async fn maintenance_loop_warns_after_eleven_consecutive_defers() {
        // Shared OBSERVED slot: an ambient Hard recorded by a concurrent
        // test would skip the defer path this test asserts on.
        let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
        let state = test_state().await;
        // The paused clock cannot wait for the loop's real debt read.
        state.take_debt_unsettled();
        let _conn = state.enter_connection(WorkClass::External);
        let capture = EventCapture::default();
        let subscriber = Registry::default().with(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let cancel = CancellationToken::new();
        let task = tokio::spawn(maintenance_loop(
            state.clone(),
            cancel.clone(),
            Duration::from_secs(100),
            Arc::new(TestProbe::new(false)),
        ));

        // Let the freshly spawned task register its interval sleep timer
        // against the current paused clock before advancing it -- otherwise
        // `advance` moves the clock before the timer exists and the sleep
        // computes its deadline from the already-advanced time.
        tokio::task::yield_now().await;

        // Past interval + max jitter (100 + 10): enters the recheck loop, where
        // the first defer check fires synchronously (consecutive_defers == 1).
        tokio::time::advance(Duration::from_secs(111)).await;
        tokio::task::yield_now().await;

        // W2's heartbeat cadence slices the interval sleep into <=60s
        // chunks, so 60s advances are consumed by chunk completions as well
        // as defer rechecks -- an iteration-indexed schedule no longer maps
        // 1:1 to defer counts. Drive the clock and pin the FIRST captured
        // count-11 event instead: the warn threshold is `> 10`, so a warn
        // firing any earlier would surface tagged with a smaller count.
        let mut saw_eleven = false;
        for _ in 0..30 {
            tokio::time::advance(Duration::from_secs(60)).await;
            tokio::task::yield_now().await;
            let warned = {
                let events = capture.0.lock().expect("capture lock");
                events
                    .iter()
                    .any(|e| e.numbers.get("consecutive_defers").copied() == Some(11))
            };
            if warned {
                saw_eleven = true;
                break;
            }
        }
        assert!(
            saw_eleven,
            "expected a warn event with consecutive_defers == 11 within the advance budget"
        );

        cancel.cancel();
        task.await.expect("maintenance_loop task");
    }

    #[tokio::test(start_paused = true)]
    async fn maintenance_loop_shuts_down_promptly_during_interval_sleep() {
        let state = test_state().await;
        let cancel = CancellationToken::new();
        let task = tokio::spawn(maintenance_loop(
            state.clone(),
            cancel.clone(),
            Duration::from_secs(100),
            Arc::new(TestProbe::new(false)),
        ));

        // Cancel wins the biased select against the interval sleep, so no
        // time advance is needed for the task to complete.
        cancel.cancel();
        task.await.expect("maintenance_loop task");
    }

    #[tokio::test(start_paused = true)]
    async fn maintenance_loop_shuts_down_promptly_during_recheck_sleep() {
        let state = test_state().await;
        let _conn = state.enter_connection(WorkClass::External);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(maintenance_loop(
            state.clone(),
            cancel.clone(),
            Duration::from_secs(100),
            Arc::new(TestProbe::new(false)),
        ));

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(111)).await;
        tokio::task::yield_now().await;

        cancel.cancel();
        task.await.expect("maintenance_loop task");
    }

    #[tokio::test]
    async fn maintenance_interval_zero_disables_the_background_task() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        cfg.daemon.maintenance_interval_secs = 0;

        let capture = EventCapture::default();
        let subscriber = Registry::default().with(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let state = DaemonState::open(cfg, None).await.expect("open");
        assert!(state.take_maintenance_task().await.is_none());

        let events = capture.0.lock().expect("capture lock");
        let disabled = events.iter().any(|e| {
            e.strings
                .get("message")
                .map(|m| m.contains("disabled"))
                .unwrap_or(false)
        });
        assert!(
            disabled,
            "expected a log message mentioning maintenance is disabled"
        );
    }

    // --- Jitter ---

    #[test]
    fn jittered_sleep_secs_stays_within_interval_plus_ten_percent() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let jittered = jittered_sleep_secs(100);
            assert!(
                (100..=110).contains(&jittered),
                "jittered_sleep_secs(100) = {jittered} out of [100, 110]",
            );
            seen.insert(jittered);
        }
        assert!(
            seen.contains(&100) && seen.contains(&110),
            "expected both closed-interval endpoints reachable across 1000 iterations, got {seen:?}",
        );
    }

    #[test]
    fn jittered_sleep_secs_zero_interval_returns_zero() {
        assert_eq!(jittered_sleep_secs(0), 0);
    }
    #[test]
    fn jittered_sleep_secs_below_ten_adds_no_jitter() {
        assert_eq!(jittered_sleep_secs(5), 5);
    }
    struct BlockingCrossencoder {
        started: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
    }

    struct ReleaseOnDrop(Arc<AtomicBool>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl Crossencoder for BlockingCrossencoder {
        fn rerank(
            &mut self,
            _query: &str,
            hits: &mut [SearchHit],
        ) -> hallouminate_domain::common::Result<()> {
            self.started.store(true, Ordering::SeqCst);
            spin_until(&self.release);
            hits.reverse();
            Ok(())
        }
    }

    fn spin_until(flag: &AtomicBool) {
        while !flag.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
    }

    /// Initializer that counts each entry in `entered` and blocks until `release`.
    fn blocking_initializer(
        entered: &Arc<AtomicUsize>,
        release: &Arc<AtomicBool>,
    ) -> CrossencoderInitializer {
        let entered = Arc::clone(entered);
        let release = Arc::clone(release);
        Box::new(move || {
            entered.fetch_add(1, Ordering::SeqCst);
            spin_until(&release);
            Ok(Box::new(NoopCrossencoder) as Box<dyn Crossencoder>)
        })
    }

    /// Yield the runtime until `ready` holds; fail with `what` after one second.
    async fn await_until(ready: impl Fn() -> bool, what: &str) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect(what);
    }

    #[derive(Clone)]
    struct TestChunkStore {
        hits: Vec<SearchHit>,
    }

    #[async_trait]
    impl ChunkRetrieval for TestChunkStore {
        async fn retrieve_phrase(
            &self,
            _corpus_key: &CorpusKey,
            _phrase: &str,
            _limit: usize,
        ) -> hallouminate_domain::common::Result<Vec<SearchHit>> {
            Ok(Vec::new())
        }

        async fn retrieve_signals(
            &self,
            corpus_key: &CorpusKey,
            _query: &str,
            limit: usize,
        ) -> hallouminate_domain::common::Result<SignalLists> {
            let mut hits = Vec::new();
            for hit in &self.hits {
                if hit.corpus_key != *corpus_key {
                    continue;
                }
                if hits.len() >= limit {
                    break;
                }
                hits.push(hit.clone());
            }
            let mut fts = Vec::with_capacity(hits.len());
            let mut hit_map = HashMap::with_capacity(hits.len());
            for hit in hits {
                fts.push(hit.chunk_id.clone());
                hit_map.insert(hit.chunk_id.clone(), hit);
            }
            Ok(SignalLists {
                fts,
                vector: Vec::new(),
                fts_scores: HashMap::new(),
                vector_distances: HashMap::new(),
                hits: hit_map,
            })
        }
    }

    fn install_test_crossencoder(
        state: &DaemonState,
        model_name: &str,
        initialize: CrossencoderInitializer,
    ) {
        let key = canonical_crossencoder_model(model_name).expect("test model name");
        state
            .inner
            .crossencoders
            .lock()
            .expect("crossencoder map lock")
            .insert(
                key,
                Arc::new(StdMutex::new(CrossencoderSlot {
                    model: None,
                    initialize,
                })),
            );
    }

    fn rerank_corpus() -> CorpusConfig {
        CorpusConfig {
            name: "rerank".into(),
            paths: vec!["/tmp".into()],
            globs: vec!["**/*.md".into()],
            exclude: Vec::new(),
            global: false,
        }
    }

    fn rerank_hit(corpus: &CorpusConfig, file_ref: &str, score: f32) -> SearchHit {
        SearchHit {
            chunk_id: format!("{file_ref}#0"),
            corpus_key: corpus
                .corpus_keys()
                .into_iter()
                .next()
                .expect("test corpus key"),
            file_ref: file_ref.into(),
            heading_path: Vec::new(),
            line_start: 1,
            line_end: 2,
            text: "test hit".into(),
            search_text: "test hit".into(),
            summary: String::new(),
            keywords: Vec::new(),
            status: None,
            last_verified: None,
            score,
            mtime_ms: 0,
            claim_marks: Vec::new(),
            structure: None,
            overlap_bytes: 0,
            z_score: None,
        }
    }

    fn rerank_store(corpus: &CorpusConfig) -> TestChunkStore {
        TestChunkStore {
            hits: vec![
                rerank_hit(corpus, "/tmp/a.md", 0.5),
                rerank_hit(corpus, "/tmp/b.md", 0.4),
            ],
        }
    }

    fn rerank_opts() -> GroundOpts {
        GroundOpts {
            top_files: 10,
            chunks_per_file: 10,
            limit: 10,
            rerank_timeout: Duration::from_millis(10),
            ..GroundOpts::default()
        }
    }

    fn spawn_ground(
        corpus: &CorpusConfig,
        store: &TestChunkStore,
        crossencoder: CrossencoderGuard,
    ) -> JoinHandle<hallouminate_domain::common::Result<GroundResponse>> {
        let corpus = corpus.clone();
        let store = store.clone();
        tokio::spawn(async move {
            ground(
                "q",
                &corpus,
                &store,
                Some(Box::new(crossencoder)),
                rerank_opts(),
            )
            .await
        })
    }

    #[tokio::test]
    async fn crossencoder_admission_deadline_falls_back_while_native_rerank_is_blocked() {
        let state = test_state().await;
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let release_guard = ReleaseOnDrop(Arc::clone(&release));
        let initialize: CrossencoderInitializer = {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            Box::new(move || {
                Ok(Box::new(BlockingCrossencoder {
                    started: Arc::clone(&started),
                    release: Arc::clone(&release),
                }) as Box<dyn Crossencoder>)
            })
        };
        install_test_crossencoder(&state, "bge-reranker-base", initialize);

        let corpus = rerank_corpus();
        let store = rerank_store(&corpus);
        let first = state
            .crossencoder(Some("bge-reranker-base"))
            .expect("admit first crossencoder")
            .expect("configured crossencoder");
        let first_task = spawn_ground(&corpus, &store, first);
        await_until(
            || started.load(Ordering::SeqCst),
            "first native rerank starts",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut second = state
            .crossencoder(Some("bge-reranker-base"))
            .expect("admit second crossencoder")
            .expect("configured crossencoder");
        assert!(second.rerank("q", &mut []).is_err());
        let second_started = Instant::now();
        let second = ground("q", &corpus, &store, Some(Box::new(second)), rerank_opts())
            .await
            .expect("second ground request");
        assert!(
            second_started.elapsed() < Duration::from_millis(100),
            "busy admission must return fallback without waiting for the blocked native call",
        );
        assert!(
            second
                .warnings
                .iter()
                .any(|warning| warning.code == "crossencoder-unavailable"),
            "second request must report unavailable fallback after bounded admission"
        );
        assert_eq!(second.docs.len(), 2);
        let first_score = second
            .docs
            .get("/tmp/a.md")
            .expect("first fallback doc")
            .score;
        let second_score = second
            .docs
            .get("/tmp/b.md")
            .expect("second fallback doc")
            .score;
        assert!(
            first_score > second_score,
            "fusion order must remain unchanged on fallback"
        );

        drop(release_guard);
        let first = first_task
            .await
            .expect("first ground task")
            .expect("first ground request");
        assert!(
            first
                .warnings
                .iter()
                .any(|warning| warning.code == "rerank-timeout"),
            "first request must use fusion fallback after its deadline"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn crossencoder_concurrent_reranks_initialize_once() {
        let state = test_state().await;
        let entered = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicBool::new(false));
        let release_guard = ReleaseOnDrop(Arc::clone(&release));
        install_test_crossencoder(
            &state,
            "bge-reranker-base",
            blocking_initializer(&entered, &release),
        );
        let corpus = rerank_corpus();
        let store = rerank_store(&corpus);
        let first = state
            .crossencoder(Some("bge-reranker-base"))
            .expect("first")
            .expect("configured");
        let first_task = spawn_ground(&corpus, &store, first);
        await_until(
            || entered.load(Ordering::SeqCst) == 1,
            "lazy constructor starts on the blocking pool",
        )
        .await;
        let second = state
            .crossencoder(Some("bge-reranker-base"))
            .expect("second")
            .expect("configured");
        let second_opts = GroundOpts {
            rerank_timeout: Duration::from_secs(1),
            ..rerank_opts()
        };
        let second = ground("q", &corpus, &store, Some(Box::new(second)), second_opts)
            .await
            .expect("second ground request");
        assert!(
            second
                .warnings
                .iter()
                .any(|warning| warning.code == "crossencoder-unavailable"),
            "second request must report a busy crossencoder while construction is blocked: {:?}",
            second.warnings
        );
        let first = tokio::time::timeout(Duration::from_secs(5), first_task)
            .await
            .expect("first request falls back while construction is blocked")
            .expect("first ground task")
            .expect("first ground request");
        assert!(
            first
                .warnings
                .iter()
                .any(|warning| warning.code == "rerank-timeout"),
            "first request must time out while construction is blocked: {:?}",
            first.warnings
        );
        drop(release_guard);
        assert_eq!(entered.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn crossencoder_different_models_initialize_independently() {
        let state = test_state().await;
        let entered = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicBool::new(false));
        let release_guard = ReleaseOnDrop(Arc::clone(&release));
        for model_name in ["bge-reranker-base", "bge-reranker-v2-m3"] {
            install_test_crossencoder(&state, model_name, blocking_initializer(&entered, &release));
        }
        let mut first = state
            .crossencoder(Some("bge-reranker-base"))
            .expect("first")
            .expect("configured");
        let mut second = state
            .crossencoder(Some("bge-reranker-v2-m3"))
            .expect("second")
            .expect("configured");
        let first_task = tokio::task::spawn_blocking(move || first.rerank("q", &mut []));
        let second_task = tokio::task::spawn_blocking(move || second.rerank("q", &mut []));
        await_until(
            || entered.load(Ordering::SeqCst) == 2,
            "different models must initialize concurrently",
        )
        .await;
        drop(release_guard);
        tokio::time::timeout(Duration::from_secs(1), async {
            first_task
                .await
                .expect("first model")
                .expect("first rerank");
            second_task
                .await
                .expect("second model")
                .expect("second rerank");
        })
        .await
        .expect("different models must not share an execution lock");
    }
}
