use crate::debt::{DebtLevel, MaintenanceDebt, classify, versions_need_prune};

// Only the data read by debt.rs. Keep the daemon's full dependency tree out of Kani.
pub(super) struct DaemonConfig {
    pub(super) debt_soft_fragments: u64,
    pub(super) debt_hard_fragments: u64,
    pub(super) debt_soft_stale_versions: u64,
    pub(super) debt_hard_stale_versions: u64,
    pub(super) debt_version_ceiling: u64,
}

pub(super) mod ipc {
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum DebtLevel {
        Ok,
        Soft,
        Hard,
    }
}

fn thresholds() -> DaemonConfig {
    DaemonConfig {
        debt_soft_fragments: kani::any(),
        debt_hard_fragments: kani::any(),
        debt_soft_stale_versions: kani::any(),
        debt_hard_stale_versions: kani::any(),
        debt_version_ceiling: kani::any(),
    }
}

fn counters() -> MaintenanceDebt {
    MaintenanceDebt {
        fragments: kani::any(),
        removable_versions: kani::any(),
        protected_versions: kani::any(),
    }
}

fn total(d: &MaintenanceDebt) -> u128 {
    u128::from(d.removable_versions) + u128::from(d.protected_versions)
}

fn severity(level: DebtLevel) -> u8 {
    match level {
        DebtLevel::Ok => 0,
        DebtLevel::Soft => 1,
        DebtLevel::Hard => 2,
    }
}

fn signal(count: u64, soft: u64, hard: u64) -> u8 {
    u8::from(count >= soft).max(2 * u8::from(count >= hard))
}

#[kani::proof]
fn strongest_signal_wins() {
    let cfg = thresholds();
    let d = counters();
    kani::assume(total(&d) <= u128::from(u64::MAX));
    let fragments = signal(
        d.fragments,
        cfg.debt_soft_fragments,
        cfg.debt_hard_fragments,
    );
    let stale = signal(
        d.removable_versions,
        cfg.debt_soft_stale_versions,
        cfg.debt_hard_stale_versions,
    );
    let ceiling = u128::from(cfg.debt_version_ceiling);
    let all = 2 * u8::from(total(&d) >= ceiling);
    let level = classify(&d, &cfg);
    assert!(severity(level) == fragments.max(stale).max(all));
    assert!(
        versions_need_prune(&d, &cfg) == (d.removable_versions >= cfg.debt_soft_stale_versions)
    );
    kani::cover!(level == DebtLevel::Ok && total(&d) + 1 == ceiling);
    kani::cover!(level == DebtLevel::Soft && stale == 1 && fragments == 0);
    kani::cover!(total(&d) == ceiling && fragments == 0 && stale == 0);
    kani::cover!(total(&d) == u128::from(u64::MAX) && fragments == 0 && stale == 0);
    kani::cover!(d.fragments == cfg.debt_hard_fragments && stale == 0 && all == 0);
    kani::cover!(
        d.removable_versions == cfg.debt_hard_stale_versions && fragments == 0 && all == 0
    );
}

#[kani::proof]
fn more_debt_never_lowers_severity() {
    let cfg = thresholds();
    let a = counters();
    let b = counters();
    kani::assume(a.fragments <= b.fragments);
    kani::assume(a.removable_versions <= b.removable_versions);
    kani::assume(a.protected_versions <= b.protected_versions);
    kani::assume(total(&b) <= u128::from(u64::MAX));
    let before = severity(classify(&a, &cfg));
    let after = severity(classify(&b, &cfg));
    assert!(before <= after);
    kani::cover!(before == 0 && after == 1);
    kani::cover!(before == 1 && after == 2);
}

#[kani::proof]
fn protected_versions_only_count_toward_the_ceiling() {
    let cfg = thresholds();
    let d = counters();
    kani::assume(total(&d) < u128::from(cfg.debt_version_ceiling));
    let bare = MaintenanceDebt {
        protected_versions: 0,
        ..d
    };
    assert!(classify(&d, &cfg) == classify(&bare, &cfg));
    assert!(versions_need_prune(&d, &cfg) == versions_need_prune(&bare, &cfg));
    kani::cover!(
        d.protected_versions >= cfg.debt_hard_stale_versions && classify(&d, &cfg) == DebtLevel::Ok
    );
}

// Model the two slices partitioned by table_debt and summed by read_debt.
#[kani::proof]
fn two_table_version_counts_fit() {
    let (content, files) = (kani::any::<u64>(), kani::any::<u64>());
    let limit = isize::MAX as u64;
    kani::assume(content <= limit && files <= limit);
    let (x, y) = (kani::any::<u64>(), kani::any::<u64>());
    kani::assume(x <= content && y <= files);
    let d = MaintenanceDebt {
        fragments: 0,
        removable_versions: x + y,
        protected_versions: (content - x) + (files - y),
    };
    assert!(u128::from(d.superseded_versions()) == u128::from(content) + u128::from(files));
    kani::cover!(content == limit && files == limit);
}
