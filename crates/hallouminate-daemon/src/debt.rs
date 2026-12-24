//! Maintenance debt accounting (ADR daemon-rework-001): real backlog
//! signals (fragments, superseded versions) classified into the
//! `DebtLevel` ladder by the `[daemon]` config thresholds. The latest
//! classification is recorded process-wide so the no-arg `level()` read in
//! `maintenance_loop`'s Hard=>forced-run branch works without a
//! `DaemonState` (one daemon per process makes the global per-daemon).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use hallouminate_config::DaemonConfig;

/// Real debt signals behind a `DebtLevel` classification, read from
/// `LanceStore::debt()` and summed over the store's tables.
pub(crate) struct MaintenanceDebt {
    pub(crate) fragments: u64,
    /// Superseded versions that a maintenance pass deletes now.
    pub(crate) removable_versions: u64,
    /// Superseded versions that maintenance must keep for in-flight readers
    /// until its prune grace ends.
    pub(crate) protected_versions: u64,
}

impl MaintenanceDebt {
    pub(super) fn superseded_versions(&self) -> u64 {
        self.removable_versions + self.protected_versions
    }
}

/// Graduated maintenance debt level (ADR daemon-rework-001): `Soft` taxes
/// each mutation with a small delay; `Hard` blocks mutations (bounded) and
/// forces a maintenance run past the Active/IoPressure defer gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DebtLevel {
    Ok,
    Soft,
    Hard,
}

/// Classifies debt against the config thresholds: any signal reaching a
/// bound trips that level, and the worst signal wins. Protected versions
/// count only toward the ceiling, because no maintenance pass can lower
/// them and blocking on them would last the whole prune grace.
pub(super) fn classify(debt: &MaintenanceDebt, cfg: &DaemonConfig) -> DebtLevel {
    if debt.fragments >= cfg.debt_hard_fragments
        || debt.removable_versions >= cfg.debt_hard_stale_versions
        || debt.superseded_versions() >= cfg.debt_version_ceiling
    {
        DebtLevel::Hard
    } else if debt.fragments >= cfg.debt_soft_fragments
        || debt.removable_versions >= cfg.debt_soft_stale_versions
    {
        DebtLevel::Soft
    } else {
        DebtLevel::Ok
    }
}

/// Whether enough versions wait for a prune that maintenance should start
/// before its interval ends.
pub(super) fn versions_need_prune(debt: &MaintenanceDebt, cfg: &DaemonConfig) -> bool {
    debt.removable_versions >= cfg.debt_soft_stale_versions
}

/// A timestamped classification cache. A struct with an injectable clock
/// (mirroring `maintenance_defer_reason_at`) so tests exercise instances
/// without touching the process-wide [`OBSERVED`].
pub(super) struct DebtCache {
    last: Mutex<Option<(DebtLevel, Instant)>>,
}

impl DebtCache {
    pub(super) const fn new() -> Self {
        Self {
            last: Mutex::new(None),
        }
    }

    pub(super) fn record(&self, level: DebtLevel) {
        self.record_at(level, Instant::now());
    }

    pub(super) fn record_at(&self, level: DebtLevel, at: Instant) {
        *self.last.lock().expect("debt cache lock") = Some((level, at));
    }

    /// The recorded level while it is younger than `ttl`; `None` asks the
    /// caller to re-read real debt. A `ttl` of zero disables caching.
    pub(super) fn fresh_level(&self, ttl: Duration) -> Option<DebtLevel> {
        self.fresh_level_at(ttl, Instant::now())
    }

    pub(super) fn fresh_level_at(&self, ttl: Duration, now: Instant) -> Option<DebtLevel> {
        let last = *self.last.lock().expect("debt cache lock");
        last.filter(|&(_, at)| now.saturating_duration_since(at) < ttl)
            .map(|(level, _)| level)
    }

    /// Last recorded level regardless of age (`Ok` before any record).
    pub(super) fn level(&self) -> DebtLevel {
        let last = *self.last.lock().expect("debt cache lock");
        last.map(|(level, _)| level).unwrap_or(DebtLevel::Ok)
    }
}

/// Process-wide observations feeding both `backpressure`'s mutation gate
/// and the maintenance loop's forced-run branch.
pub(super) static OBSERVED: DebtCache = DebtCache::new();

/// Test-only coordination for [`OBSERVED`]: a test that records `Soft` or
/// `Hard` into the shared cache holds `write` for its whole body and restores
/// `Ok` before it releases the slot; tests whose assertions break under an
/// ambient non-`Ok` reading hold `read`. A paused-clock test that spins with
/// `yield_now` is one such test: the debt-gate sleep never ends there.
/// Async-aware (tokio) so holding a guard across the test body's await points
/// is sound. Proper isolation is the deferred move of the cache into
/// `DaemonState`.
#[cfg(test)]
pub(super) static OBSERVED_HARD_COORD: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Latest observed debt level. Staleness is bounded in the direction that
/// matters: debt only grows through mutations, and every mutation refreshes
/// the observation via `backpressure`.
pub(super) fn level() -> DebtLevel {
    #[cfg(test)]
    if let Some(level) = TEST_LEVEL.with(std::cell::Cell::get) {
        return level;
    }
    OBSERVED.level()
}

// Test-only override for `level()`, isolated per OS thread since Rust's
// default test harness reuses threads across sequential tests. Callers
// MUST reset to `None` (an RAII guard, mirroring `maintenance.rs`'s test
// module) so the override doesn't leak into the next test scheduled on the
// same thread. `None` (the default) falls through to `OBSERVED.level()`
// unchanged, so existing tests that never call this are unaffected.
#[cfg(test)]
thread_local! {
    static TEST_LEVEL: std::cell::Cell<Option<DebtLevel>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn set_test_level(level: Option<DebtLevel>) {
    TEST_LEVEL.with(|cell| cell.set(level));
}
