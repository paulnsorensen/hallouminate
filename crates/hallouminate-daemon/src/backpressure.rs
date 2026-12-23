//! Writer backpressure on maintenance debt (ADR daemon-rework-001):
//! mutations pay for maintenance debt, reads never stall. `Soft` taxes
//! each mutation with `debt_soft_delay_ms`; `Hard` blocks mutations until
//! debt drops below Hard (the forced maintenance pass completing), bounded
//! by `hard_block_wait_secs`, then fails with [`RETRYABLE_HARD_DEBT`]. The
//! gate always runs BEFORE any corpus lock: [`acquire`] calls
//! [`await_debt_gate`] before `lock_corpus`, and the catch-up scan/plan/
//! apply split's two call sites (`dispatch::catch_up_index`,
//! `watch::spawn_registration_catch_up`) call [`await_debt_gate`] themselves
//! before their own `lock_corpus`, so a Hard-debt block never holds a corpus
//! lock that would head-of-line-block an unrelated mutation on the same corpus.
//! [`acquire_lane`] only takes the
//! write-lane permit -- callers reaching it already cleared the gate and
//! hold the corpus lock the catch-up split documents.
//! The watcher pump must not wait for maintenance at all, so it calls
//! [`acquire_or_defer`], which refuses the write instead.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use hallouminate_domain::common::{CorpusKey, HallouminateError};
use tokio::sync::OwnedSemaphorePermit;

use hallouminate_adapters::LanceDebt;
use hallouminate_config::DaemonConfig;

use super::debt::{self, DebtLevel, MaintenanceDebt};
use super::maintenance::PRUNE_GRACE;
use super::oplog;
use super::state::{DaemonState, MutationGuard};

/// Error for a mutation that timed out waiting out `DebtLevel::Hard`. The
/// operation was never started, so retrying is safe; dispatch should map
/// exactly this message to `ErrorKind::Retryable` on the wire (`ipc.rs`).
pub(crate) const RETRYABLE_HARD_DEBT: &str =
    "maintenance debt is Hard; mutation timed out waiting for maintenance -- retry shortly";

/// Debt-graduated gate, then the corpus-lock + write-lane acquisition that
/// `DaemonState::acquire_mutation_guard` delegates here (corpus lock, then
/// write-lane permit, in that documented order).
pub(super) async fn acquire(
    state: &DaemonState,
    keys: &[CorpusKey],
) -> Result<MutationGuard, &'static str> {
    let debt_gate_wait = oplog::stage("debt_gate_wait");
    await_debt_gate(state).await?;
    drop(debt_gate_wait);
    let corpus_lock_wait = oplog::stage("corpus_lock_wait");
    let corpus_guard = state.lock_corpus(keys).await;
    drop(corpus_lock_wait);
    let write_lane_wait = oplog::stage("write_lane_wait");
    let permit = acquire_lane(state).await?;
    drop(write_lane_wait);
    Ok(MutationGuard::new(permit, corpus_guard))
}

/// The debt-graduated gate alone, with no lock or permit acquired. Callers
/// that will hold a corpus lock across a scan/plan/apply span -- the
/// `dispatch::catch_up_index` and `watch::spawn_registration_catch_up` call
/// sites -- must call this *before* `lock_corpus`, not after. A Hard-debt block
/// must never run while a corpus lock is held, or an unrelated mutation on the
/// same corpus head-of-line-blocks behind it for up to `hard_block_wait_secs`.
pub(super) async fn await_debt_gate(state: &DaemonState) -> Result<(), &'static str> {
    let daemon_cfg = &state.baseline().daemon;
    gate(
        || admission_level(state),
        Duration::from_millis(daemon_cfg.debt_soft_delay_ms),
        Duration::from_secs(daemon_cfg.hard_block_wait_secs),
        poll_interval(daemon_cfg),
    )
    .await
}

/// Gap between two debt probes while `Hard` lasts: the debt-cache TTL, since
/// a faster poll could only hit the cache.
pub(super) fn poll_interval(daemon_cfg: &DaemonConfig) -> Duration {
    Duration::from_secs(daemon_cfg.debt_cache_ttl_secs.max(1))
}

/// How long [`acquire_or_defer`] waits before it checks whether maintenance is
/// what it waits for. Far below any useful watchdog limit.
const LANE_CHECK: Duration = Duration::from_secs(1);

/// [`acquire`] for a caller that must not wait for maintenance, such as the
/// watcher pump, whose one task also serves the reconcile tick and the
/// watchdog heartbeat. `Ok(None)` means debt is `Hard`, or a maintenance pass
/// holds the write lane after a whole [`LANE_CHECK`]. That pass can also be
/// the reason for a held corpus lock, because another write keeps it while
/// waiting for the lane. Nothing started; the caller keeps the work and
/// retries. `Soft` still charges its delay.
///
/// The wait for any other lock holder has no bound, so a write that never
/// ends still trips the watchdog.
pub(super) async fn acquire_or_defer(
    state: &DaemonState,
    keys: &[CorpusKey],
) -> Result<Option<MutationGuard>, &'static str> {
    match admission_level(state).await {
        DebtLevel::Ok => {}
        DebtLevel::Soft => {
            tokio::time::sleep(Duration::from_millis(
                state.baseline().daemon.debt_soft_delay_ms,
            ))
            .await;
        }
        DebtLevel::Hard => {
            warn_deferred();
            return Ok(None);
        }
    }
    // Dropping this future gives up both waits and any lock it already holds.
    let admission = async {
        let corpus_guard = state.lock_corpus(keys).await;
        let permit = acquire_lane(state).await?;
        Ok(MutationGuard::new(permit, corpus_guard))
    };
    tokio::pin!(admission);
    loop {
        tokio::select! {
            biased;
            guard = &mut admission => return guard.map(Some),
            () = tokio::time::sleep(LANE_CHECK) => {
                if state.maintenance_in_lane() {
                    return Ok(None);
                }
            }
        }
    }
}

/// Whether [`acquire_or_defer`] would refuse a write now.
pub(super) async fn defers_writes(state: &DaemonState) -> bool {
    match admission_level(state).await {
        DebtLevel::Ok | DebtLevel::Soft => state.maintenance_in_lane(),
        DebtLevel::Hard => {
            warn_deferred();
            true
        }
    }
}

fn warn_deferred() {
    if HARD_DEBT_DEFER_WARN.should_log() {
        tracing::warn!(
            target: "hallouminate::daemon",
            "maintenance debt is Hard; watcher changes wait until maintenance catches up",
        );
    }
}

async fn admission_level(state: &DaemonState) -> DebtLevel {
    let maintenance_disabled = state.baseline().daemon.maintenance_interval_secs == 0;
    probe_admitting_hard_debt_without_maintenance(state, maintenance_disabled).await
}

/// The write-lane permit alone, for a caller that already cleared
/// [`await_debt_gate`] and holds `lock_corpus` for the corpus it is about to
/// mutate (the catch-up scan/plan/apply split -- see
/// `DaemonState::acquire_write_lane`).
pub(super) async fn acquire_lane(
    state: &DaemonState,
) -> Result<OwnedSemaphorePermit, &'static str> {
    let permit = state
        .write_lane()
        .acquire_owned()
        .await
        .map_err(|_| "write lane closed")?;
    state.mark_debt_unsettled();
    Ok(permit)
}

/// Wraps [`observed_level`] so `gate` never enters its bounded Hard block
/// when automatic maintenance is disabled (`maintenance_interval_secs == 0`
/// -- `DaemonState::open` never spawns `maintenance_loop` in that case, see
/// the comment there). With nothing to pay the debt down, an unrelieved
/// Hard block would soft-lock every mutation forever. Downgrades the
/// observation to `Soft` instead: the mutation still pays
/// `debt_soft_delay_ms`, but is admitted.
async fn probe_admitting_hard_debt_without_maintenance(
    state: &DaemonState,
    maintenance_disabled: bool,
) -> DebtLevel {
    let level = observed_level(state).await;
    if level == DebtLevel::Hard && maintenance_disabled {
        if HARD_DEBT_NO_MAINTENANCE_WARN.should_log() {
            tracing::warn!(
                target: "hallouminate::daemon",
                "maintenance debt is Hard but automatic maintenance is disabled \
                 (daemon.maintenance_interval_secs = 0); admitting the mutation \
                 instead of blocking",
            );
        }
        return DebtLevel::Soft;
    }
    level
}

/// Current debt level: the cached observation while younger than
/// `debt_cache_ttl_secs`, else a fresh re-read via [`refresh_observed`]. The
/// cache addresses the spec risk of a metadata read on every mutation.
async fn observed_level(state: &DaemonState) -> DebtLevel {
    if let Some(level) = state.forced_debt_level() {
        return level;
    }
    let daemon_cfg = &state.baseline().daemon;
    let ttl = Duration::from_secs(daemon_cfg.debt_cache_ttl_secs);
    if let Some(level) = debt::OBSERVED.fresh_level(ttl) {
        return level;
    }
    refresh_observed(state).await
}

/// Minimum gap between consecutive throttled warnings on the hot write
/// path -- a persistent condition under a write storm must not flood logs
/// (both callers below run on every uncached mutation).
const WARN_WINDOW: Duration = Duration::from_secs(60);

/// Throttles a warning to at most one log line per [`WARN_WINDOW`],
/// regardless of call volume. Each hot-path warning site gets its own
/// static instance so the two conditions below throttle independently.
struct WarnThrottle(Mutex<Option<Instant>>);

impl WarnThrottle {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn should_log(&self) -> bool {
        let mut last = self.0.lock().expect("warn throttle lock");
        let now = Instant::now();
        let should_log = last.is_none_or(|at| now.duration_since(at) >= WARN_WINDOW);
        if should_log {
            *last = Some(now);
        }
        should_log
    }
}

static DEBT_READ_FAILURE_WARN: WarnThrottle = WarnThrottle::new();
static HARD_DEBT_NO_MAINTENANCE_WARN: WarnThrottle = WarnThrottle::new();
static HARD_DEBT_BLOCK_WARN: WarnThrottle = WarnThrottle::new();
static HARD_DEBT_DEFER_WARN: WarnThrottle = WarnThrottle::new();

/// Re-reads real debt from the store, classifies it, and records the fresh
/// level into `debt::OBSERVED`. Used by the mutation gate's cache-miss path
/// and by `maintenance_loop` to refresh the observation after a Hard-forced
/// pass -- otherwise a write-idle-but-read-active daemon that once observed
/// Hard keeps running full-speed passes off the stale reading. A failed
/// read fails OPEN (`Ok`, logged): a broken stats call must not stall the
/// write path -- the write itself surfaces real store errors.
pub(super) async fn refresh_observed(state: &DaemonState) -> DebtLevel {
    match read_debt(state, PRUNE_GRACE).await {
        Some(debt) => record_observed(&debt, &state.baseline().daemon),
        None => DebtLevel::Ok,
    }
}

/// Why maintenance should start before its interval ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PruneDue {
    No,
    /// The removable versions would soon reach the Hard limit and block writes.
    Versions,
    /// The removable versions are few but hold many bytes of the disk.
    Bytes,
}

/// Whether the superseded versions that outlived `prune_grace` are many
/// enough, or hold enough bytes, that a prune should not wait for the
/// maintenance interval. Reads the store only while an earlier write can still
/// have versions to prune.
pub(super) async fn prune_due(state: &DaemonState, prune_grace: Duration) -> PruneDue {
    if !state.take_debt_unsettled() {
        return PruneDue::No;
    }
    // A writer in the lane requested the check when it started, but it can
    // commit more versions after this read.
    if state.write_lane().available_permits() == 0 {
        state.mark_debt_unsettled();
    }
    let Some(debt) = read_debt(state, prune_grace).await else {
        state.mark_debt_unsettled();
        return PruneDue::No;
    };
    let daemon_cfg = &state.baseline().daemon;
    record_observed(&debt, daemon_cfg);
    if debt::versions_need_prune(&debt, daemon_cfg) {
        state.mark_debt_unsettled();
        return PruneDue::Versions;
    }
    if debt.protected_versions > 0 {
        state.mark_debt_unsettled();
    }
    // The byte read opens every version: about 0.2 s for 250 versions and 10 s
    // for 2,500 in a debug build. A larger backlog soon meets the version
    // limit by itself, so it needs no byte read.
    let bytes_are_cheap_to_read = debt.removable_versions > 0
        && debt.removable_versions + debt.protected_versions <= daemon_cfg.debt_hard_stale_versions;
    if bytes_are_cheap_to_read
        && removable_bytes_are_due(state, prune_grace, daemon_cfg.debt_soft_stale_bytes).await
    {
        state.mark_debt_unsettled();
        return PruneDue::Bytes;
    }
    PruneDue::No
}

async fn removable_bytes_are_due(state: &DaemonState, prune_grace: Duration, limit: u64) -> bool {
    if limit == 0 {
        return false;
    }
    match state.store().removable_bytes(prune_grace).await {
        Ok(removable_bytes) => {
            tracing::debug!(
                target: "hallouminate::daemon",
                removable_bytes,
                debt_soft_stale_bytes = limit,
                "measured the bytes that a prune would delete",
            );
            removable_bytes >= limit
        }
        Err(error) => {
            warn_debt_read_failed(&error);
            state.mark_debt_unsettled();
            false
        }
    }
}

fn warn_debt_read_failed(error: &HallouminateError) {
    if DEBT_READ_FAILURE_WARN.should_log() {
        tracing::warn!(
            target: "hallouminate::daemon",
            error = %error,
            "debt read failed; falling open on this observation",
        );
    }
}

fn record_observed(debt: &MaintenanceDebt, daemon_cfg: &DaemonConfig) -> DebtLevel {
    let level = debt::classify(debt, daemon_cfg);
    debt::OBSERVED.record(level);
    level
}

/// Real debt summed over both tables, or `None` (logged) when the read fails.
async fn read_debt(state: &DaemonState, prune_grace: Duration) -> Option<MaintenanceDebt> {
    match state.store().debt(prune_grace).await {
        Ok(LanceDebt { content, files }) => Some(MaintenanceDebt {
            fragments: content.fragments + files.fragments,
            removable_versions: content.removable_versions + files.removable_versions,
            protected_versions: content.protected_versions + files.protected_versions,
        }),
        Err(error) => {
            warn_debt_read_failed(&error);
            None
        }
    }
}

/// The graduated gate, generic over the level probe so tests drive level
/// sequences without a store. `Hard` re-probes every `poll` (the debt-cache
/// TTL -- fresher polls could only hit the cache) with one final probe at
/// the deadline, then fails retryable.
async fn gate<P, Fut>(
    mut probe: P,
    soft_delay: Duration,
    hard_wait: Duration,
    poll: Duration,
) -> Result<(), &'static str>
where
    P: FnMut() -> Fut,
    Fut: std::future::Future<Output = DebtLevel>,
{
    match probe().await {
        DebtLevel::Ok => Ok(()),
        DebtLevel::Soft => {
            tokio::time::sleep(soft_delay).await;
            Ok(())
        }
        DebtLevel::Hard => {
            // Throttled: under a write storm every blocked mutation reaches
            // this branch, so emit at most one WARN per `WARN_WINDOW` -- the
            // condition, not each instance, is what an operator needs.
            if HARD_DEBT_BLOCK_WARN.should_log() {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    hard_block_wait_secs = hard_wait.as_secs(),
                    "maintenance debt is Hard; blocking mutation until maintenance catches up",
                );
            }
            let deadline = tokio::time::Instant::now() + hard_wait;
            loop {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return Err(RETRYABLE_HARD_DEBT);
                }
                tokio::time::sleep_until(std::cmp::min(now + poll, deadline)).await;
                if probe().await != DebtLevel::Hard {
                    tracing::debug!(
                        target: "hallouminate::daemon",
                        "maintenance debt dropped below Hard; mutation unblocked",
                    );
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant as StdInstant;

    use super::debt::DebtCache;
    use super::*;
    use crate::maintenance::tests::prepared_file;
    use hallouminate_config::{Config, DaemonConfig};
    use hallouminate_domain::indexer::ChunkStore as _;

    const SOFT_DELAY: Duration = Duration::from_millis(250);
    const HARD_WAIT: Duration = Duration::from_secs(30);
    const POLL: Duration = Duration::from_secs(5);

    fn signals(fragments: u64, removable_versions: u64) -> MaintenanceDebt {
        MaintenanceDebt {
            fragments,
            removable_versions,
            protected_versions: 0,
        }
    }

    // -- classify: config-threshold boundaries --

    #[test]
    fn classify_below_both_soft_thresholds_is_ok() {
        let cfg = DaemonConfig::default();
        assert_eq!(debt::classify(&signals(99, 49), &cfg), DebtLevel::Ok);
    }

    #[test]
    fn classify_reaching_either_soft_threshold_is_soft() {
        let cfg = DaemonConfig::default();
        assert_eq!(debt::classify(&signals(100, 0), &cfg), DebtLevel::Soft);
        assert_eq!(debt::classify(&signals(0, 50), &cfg), DebtLevel::Soft);
        assert_eq!(
            debt::classify(&signals(499, 249), &cfg),
            DebtLevel::Soft,
            "just under both hard thresholds must stay Soft",
        );
    }

    #[test]
    fn classify_reaching_either_hard_threshold_is_hard() {
        let cfg = DaemonConfig::default();
        assert_eq!(debt::classify(&signals(500, 0), &cfg), DebtLevel::Hard);
        assert_eq!(
            debt::classify(&signals(0, 250), &cfg),
            DebtLevel::Hard,
            "the worse signal wins even when the other is below Soft",
        );
    }

    /// Blocking on versions that a prune must keep would last the whole
    /// reader grace, so only the ceiling counts them.
    #[test]
    fn classify_counts_protected_versions_only_toward_the_ceiling() {
        let cfg = DaemonConfig::default();
        let protected = |protected_versions| MaintenanceDebt {
            fragments: 0,
            removable_versions: 0,
            protected_versions,
        };
        let below = cfg.debt_version_ceiling - 1;
        assert_eq!(debt::classify(&protected(below), &cfg), DebtLevel::Ok);
        assert_eq!(debt::classify(&protected(below + 1), &cfg), DebtLevel::Hard);
        let mixed = MaintenanceDebt {
            fragments: 0,
            removable_versions: 1,
            protected_versions: below,
        };
        assert_eq!(debt::classify(&mixed, &cfg), DebtLevel::Hard);
    }

    #[test]
    fn a_prune_is_needed_from_the_soft_version_limit() {
        let cfg = DaemonConfig::default();
        let limit = cfg.debt_soft_stale_versions;
        assert!(!debt::versions_need_prune(&signals(0, limit - 1), &cfg));
        assert!(debt::versions_need_prune(&signals(0, limit), &cfg));
    }

    // -- DebtCache TTL semantics (injected clock) --

    #[test]
    fn cache_serves_recorded_level_within_ttl_and_expires_at_ttl() {
        let cache = DebtCache::new();
        let base = StdInstant::now();
        cache.record_at(DebtLevel::Hard, base);
        let ttl = Duration::from_secs(5);
        assert_eq!(
            cache.fresh_level_at(ttl, base + Duration::from_millis(4_999)),
            Some(DebtLevel::Hard),
        );
        assert_eq!(
            cache.fresh_level_at(ttl, base + ttl),
            None,
            "a reading exactly ttl old must trigger a re-read",
        );
    }

    #[test]
    fn cache_ttl_zero_disables_caching() {
        let cache = DebtCache::new();
        let base = StdInstant::now();
        cache.record_at(DebtLevel::Soft, base);
        assert_eq!(cache.fresh_level_at(Duration::ZERO, base), None);
    }

    #[test]
    fn cache_level_defaults_ok_and_outlives_ttl_expiry() {
        let cache = DebtCache::new();
        assert_eq!(
            cache.level(),
            DebtLevel::Ok,
            "no observation yet must read as Ok, not stall anything",
        );
        let base = StdInstant::now();
        cache.record_at(DebtLevel::Hard, base);
        assert_eq!(
            cache.fresh_level_at(Duration::from_secs(5), base + Duration::from_secs(60)),
            None,
        );
        assert_eq!(
            cache.level(),
            DebtLevel::Hard,
            "the maintenance loop keys forced runs on the last observation regardless of cache age",
        );
    }

    #[test]
    fn recorded_observation_reaches_the_maintenance_loops_level_read() {
        // The activation seam: backpressure records into debt::OBSERVED and
        // maintenance_loop's forced-run branch reads debt::level(). An
        // ambient Soft reading parks a paused-clock test's catch-up in the
        // debt gate, so hold the exclusive slot and restore Ok.
        let _coord = debt::OBSERVED_HARD_COORD.blocking_write();
        debt::OBSERVED.record(DebtLevel::Soft);
        let level = debt::level();
        debt::OBSERVED.record(DebtLevel::Ok);
        assert_eq!(level, DebtLevel::Soft);
    }

    /// Another write of the same corpus can wait for the lane and hold the
    /// corpus lock meanwhile. The debt-cache TTL must not set the wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deferring_caller_waits_for_maintenance_at_neither_lock() {
        let _coord = debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().join("ground").to_string_lossy().into_owned();
        cfg.daemon.maintenance_interval_secs = 0;
        cfg.daemon.idle_exit_secs = 0;
        cfg.daemon.debt_cache_ttl_secs = 3600;
        let state = DaemonState::open(cfg, None).await.expect("open");
        let key = [CorpusKey::from_configured_root("wiki", "/wiki")];
        let lane = state
            .acquire_maintenance_lane(state.shutdown_token())
            .await
            .expect("maintenance lane");
        let is_deferred = async || {
            tokio::time::timeout(Duration::from_secs(10), acquire_or_defer(&state, &key))
                .await
                .expect("the caller must not wait for the pass")
                .expect("the lane is open")
                .is_none()
        };

        assert!(is_deferred().await, "maintenance holds the lane");
        let other_write = state.lock_corpus(&key).await;
        assert!(is_deferred().await, "a waiting write holds the corpus");
        drop(lane);
        drop(other_write);
        assert!(!is_deferred().await, "both locks are free");
    }

    // -- gate: graduated behavior under a paused clock --

    #[tokio::test(start_paused = true)]
    async fn ok_debt_admits_the_mutation_without_delay() {
        let started = tokio::time::Instant::now();
        gate(|| async { DebtLevel::Ok }, SOFT_DELAY, HARD_WAIT, POLL)
            .await
            .expect("Ok debt admits");
        assert_eq!(
            tokio::time::Instant::now(),
            started,
            "no debt must cost no time",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn soft_debt_charges_the_per_mutation_delay() {
        let started = tokio::time::Instant::now();
        gate(|| async { DebtLevel::Soft }, SOFT_DELAY, HARD_WAIT, POLL)
            .await
            .expect("Soft debt admits after the delay");
        assert_eq!(tokio::time::Instant::now() - started, SOFT_DELAY);
    }

    #[tokio::test(start_paused = true)]
    async fn hard_debt_fails_retryable_after_exactly_the_bounded_wait() {
        let started = tokio::time::Instant::now();
        let err = gate(|| async { DebtLevel::Hard }, SOFT_DELAY, HARD_WAIT, POLL)
            .await
            .expect_err("unrelieved Hard debt must not admit the mutation");
        assert_eq!(err, RETRYABLE_HARD_DEBT);
        assert_eq!(
            tokio::time::Instant::now() - started,
            HARD_WAIT,
            "the block must be bounded at hard_block_wait, not indefinite",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hard_debt_unblocks_as_soon_as_a_poll_sees_the_level_drop() {
        let probes = AtomicUsize::new(0);
        let probe = || {
            let n = probes.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 3 {
                    DebtLevel::Hard
                } else {
                    DebtLevel::Ok
                }
            }
        };
        let started = tokio::time::Instant::now();
        gate(probe, SOFT_DELAY, HARD_WAIT, POLL)
            .await
            .expect("mutation admitted once maintenance pays the debt down");
        assert_eq!(
            tokio::time::Instant::now() - started,
            3 * POLL,
            "unblocks at the first poll observing the drop, well before the bound",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hard_debt_gets_a_final_probe_at_the_deadline() {
        let probes = AtomicUsize::new(0);
        let probe = || {
            let n = probes.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    DebtLevel::Hard
                } else {
                    DebtLevel::Ok
                }
            }
        };
        // Shorter than POLL: one sleep straight to the deadline, one last
        // probe there.
        let short_wait = Duration::from_secs(2);
        let started = tokio::time::Instant::now();
        gate(probe, SOFT_DELAY, short_wait, POLL)
            .await
            .expect("a level drop at the deadline still admits the mutation");
        assert_eq!(tokio::time::Instant::now() - started, short_wait);
    }

    // -- acquire: config + store wiring through DaemonState --

    async fn open_state(tmp: &tempfile::TempDir, daemon: DaemonConfig) -> DaemonState {
        let mut cfg = Config::default();
        cfg.embeddings.enabled = false;
        cfg.storage.ground_dir = tmp.path().to_string_lossy().into_owned();
        cfg.daemon = daemon;
        DaemonState::open(cfg, None)
            .await
            .expect("open daemon state")
    }

    fn wiki_key() -> CorpusKey {
        CorpusKey {
            name: "wiki".to_string(),
            canonical_root: std::path::PathBuf::from("/wiki"),
        }
    }

    #[tokio::test]
    async fn acquire_on_a_fresh_store_classifies_ok_and_grants_the_guard_promptly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // ttl 0 pins classification to THIS store's real (empty) debt; the
        // huge soft delay would make a misclassification visible below.
        let daemon = DaemonConfig {
            debt_cache_ttl_secs: 0,
            debt_soft_delay_ms: 10_000,
            ..DaemonConfig::default()
        };
        let state = open_state(&tmp, daemon).await;
        let started = StdInstant::now();
        let _guard = state
            .acquire_mutation_guard(&[wiki_key()])
            .await
            .expect("fresh store must not be backpressured");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "an Ok-debt mutation paid a delay it must not pay",
        );
    }

    /// Opens a store under `daemon` and writes one file, which leaves only
    /// stale versions younger than the prune grace.
    async fn state_with_young_versions(
        tmp: &tempfile::TempDir,
        daemon: DaemonConfig,
    ) -> DaemonState {
        let state = open_state(tmp, daemon).await;
        state
            .store()
            .apply_batch(vec![prepared_file(&wiki_key(), "/wiki/page.md")])
            .await
            .expect("seed one file");
        state
    }

    #[tokio::test]
    async fn young_versions_block_writes_only_at_the_ceiling() {
        // Exclusive OBSERVED slot: the second store records Hard.
        let _coord = debt::OBSERVED_HARD_COORD.write().await;
        let no_removable_allowed = DaemonConfig {
            debt_soft_stale_versions: 1,
            debt_hard_stale_versions: 1,
            debt_cache_ttl_secs: 0,
            hard_block_wait_secs: 0,
            ..DaemonConfig::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = state_with_young_versions(&tmp, no_removable_allowed).await;
        let debt = read_debt(&state, PRUNE_GRACE).await.expect("debt");
        assert_eq!(debt.removable_versions, 0);
        assert!(debt.protected_versions > 0, "a write supersedes versions");
        let admitted = state.acquire_mutation_guard(&[wiki_key()]).await.is_ok();
        let due = prune_due(&state, PRUNE_GRACE).await;
        let read_again_later = state.take_debt_unsettled();

        let at_ceiling = DaemonConfig {
            debt_version_ceiling: debt.protected_versions,
            ..no_removable_allowed
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = state_with_young_versions(&tmp, at_ceiling).await;
        let refused = state.acquire_mutation_guard(&[wiki_key()]).await.err();
        debt::OBSERVED.record(DebtLevel::Ok);
        assert!(admitted, "maintenance cannot delete young versions");
        assert_eq!(due, PruneDue::No, "an early pass would delete nothing");
        assert!(
            read_again_later,
            "the young versions become removable later"
        );
        assert_eq!(refused, Some(RETRYABLE_HARD_DEBT));
    }

    /// A store with more versions than the Hard limit gets no byte read, which
    /// would take seconds there. Its versions make the prune due instead.
    #[tokio::test]
    async fn removable_bytes_make_a_prune_due_below_the_version_limit() {
        let _coord = debt::OBSERVED_HARD_COORD.write().await;
        for (byte_limit, hard_versions, expected) in [
            (1, 250, PruneDue::Bytes),
            (u64::MAX, 250, PruneDue::No),
            (0, 250, PruneDue::No),
            (1, 1, PruneDue::No),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let daemon = DaemonConfig {
                maintenance_interval_secs: 0,
                debt_soft_stale_bytes: byte_limit,
                debt_hard_stale_versions: hard_versions,
                ..DaemonConfig::default()
            };
            let state = state_with_young_versions(&tmp, daemon).await;
            let due = prune_due(&state, Duration::ZERO).await;
            let level = debt::level();
            debt::OBSERVED.record(DebtLevel::Ok);
            assert_eq!(due, expected, "limits {byte_limit} and {hard_versions}");
            if due == PruneDue::Bytes {
                assert_eq!(level, DebtLevel::Ok, "bytes never block a write");
            }
            assert_eq!(
                state.take_debt_unsettled(),
                expected != PruneDue::No,
                "a store with nothing left to prune is not read again"
            );
        }
    }

    /// The byte read fails on a version file that Lance cannot decode.
    #[tokio::test]
    async fn a_failed_byte_read_is_repeated() {
        let _coord = debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = state_with_young_versions(&tmp, DaemonConfig::default()).await;
        state.take_debt_unsettled();
        for table in std::fs::read_dir(tmp.path()).expect("list tables") {
            let versions = table.expect("table").path().join("_versions");
            if !versions.is_dir() {
                continue;
            }
            for version in std::fs::read_dir(versions).expect("list versions") {
                std::fs::write(version.expect("version").path(), "damaged").expect("damage");
            }
        }
        assert!(!removable_bytes_are_due(&state, Duration::ZERO, 1).await);
        assert!(state.take_debt_unsettled());
    }
    /// during the run must not be the last one.
    #[tokio::test]
    async fn a_check_during_a_write_is_repeated_after_the_write() {
        let _coord = debt::OBSERVED_HARD_COORD.read().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let daemon = DaemonConfig {
            maintenance_interval_secs: 0,
            ..DaemonConfig::default()
        };
        let state = open_state(&tmp, daemon).await;
        let guard = state
            .acquire_mutation_guard(&[wiki_key()])
            .await
            .expect("admitted");
        assert_eq!(prune_due(&state, Duration::ZERO).await, PruneDue::No);
        assert_eq!(prune_due(&state, Duration::ZERO).await, PruneDue::No);
        drop(guard);
        assert!(state.take_debt_unsettled(), "the write can add versions");

        state.mark_debt_unsettled();
        assert_eq!(prune_due(&state, Duration::ZERO).await, PruneDue::No);
        assert!(!state.take_debt_unsettled(), "an idle store is settled");
    }

    #[tokio::test]
    async fn acquire_charges_the_configured_soft_delay_when_debt_is_soft() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Exclusive OBSERVED slot: acquire's refresh records Soft into the
        // process-wide cache (see debt::OBSERVED_HARD_COORD).
        let _coord = debt::OBSERVED_HARD_COORD.write().await;
        // Soft threshold 0 makes even an empty store classify Soft; ttl 0
        // keeps the classification pinned to this store + config.
        let daemon = DaemonConfig {
            debt_soft_fragments: 0,
            debt_cache_ttl_secs: 0,
            debt_soft_delay_ms: 250,
            ..DaemonConfig::default()
        };
        let state = open_state(&tmp, daemon).await;
        let started = StdInstant::now();
        let _guard = state
            .acquire_mutation_guard(&[wiki_key()])
            .await
            .expect("Soft debt admits after the delay");
        debt::OBSERVED.record(DebtLevel::Ok);
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "Soft debt must charge debt_soft_delay_ms per mutation",
        );
    }

    #[tokio::test]
    async fn acquire_admits_promptly_when_hard_debt_and_maintenance_disabled() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Exclusive OBSERVED slot: acquire's refresh records Hard into the
        // process-wide cache; loop-spawning tests hold `read` so they never
        // observe it (see debt::OBSERVED_HARD_COORD).
        let _coord = debt::OBSERVED_HARD_COORD.write().await;
        // Hard threshold 0 makes even an empty store classify Hard; ttl 0
        // keeps the classification pinned to this store + config.
        // maintenance_interval_secs 0 means DaemonState::open never spawns
        // maintenance_loop -- nothing would ever pay the debt down, so an
        // unrelieved Hard gate would soft-lock every mutation forever.
        let daemon = DaemonConfig {
            maintenance_interval_secs: 0,
            debt_hard_fragments: 0,
            debt_hard_stale_versions: 0,
            debt_cache_ttl_secs: 0,
            debt_soft_delay_ms: 10,
            hard_block_wait_secs: 30,
            ..DaemonConfig::default()
        };
        let state = open_state(&tmp, daemon).await;
        let started = StdInstant::now();
        let _guard = state
            .acquire_mutation_guard(&[wiki_key()])
            .await
            .expect("Hard debt with maintenance disabled must not soft-lock the mutation");
        // acquire's refresh recorded Hard into the process-wide
        // debt::OBSERVED (nothing here ever re-classifies it away, unlike
        // the maintenance loop's post-pass refresh) -- restore it so
        // parallel loop-spawning tests don't inherit a forced-run trigger.
        // Proper isolation is the deferred OBSERVED-into-DaemonState move.
        debt::OBSERVED.record(DebtLevel::Ok);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "must admit well under hard_block_wait_secs, not block for it; got {:?}",
            started.elapsed(),
        );
    }
}
