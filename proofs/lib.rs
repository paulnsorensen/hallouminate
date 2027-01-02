//! Standalone checks for the daemon's arithmetic and write policy, and for the
//! retention that the store adapter passes to LanceDB.

#[cfg(any(test, kani))]
#[path = "../crates/hallouminate-daemon/src/backoff.rs"]
mod backoff;

#[cfg(kani)]
#[kani::proof]
fn capped_doubling() {
    let floor: u64 = kani::any();
    let cap: u64 = kani::any();
    let steps: u32 = kani::any();
    let actual = backoff::exponential_backoff_secs(floor, cap, steps);

    // Beyond 64 doublings any positive floor already exceeds every u64 cap.
    let expected = if steps == 0 {
        0
    } else {
        (u128::from(floor) << (steps - 1).min(64)).min(u128::from(cap))
    };
    assert!(u128::from(actual) == expected);
    kani::cover!(steps == 0 && actual == 0);
    kani::cover!(floor == 0 && steps == u32::MAX && cap > 0);
    kani::cover!(floor == 1 && cap == u64::MAX && steps == 64);
    kani::cover!(floor == 1 && cap == u64::MAX && steps == 65);
    kani::cover!(floor == 1 && cap == 60 && steps == u32::MAX);
    kani::cover!(floor == 10 && cap == 300 && steps == 6);
    kani::cover!(floor == u64::MAX && cap == u64::MAX && steps == 32);
}

#[cfg(any(test, kani))]
#[path = "../crates/hallouminate-adapters/src/retention.rs"]
mod retention;

#[cfg(kani)]
#[kani::proof]
fn retention_rounds_up_to_its_limit() {
    let secs: u64 = kani::any();
    let nanos: u32 = kani::any();
    kani::assume(nanos < 1_000_000_000);
    let actual = retention::prune_retention_secs(std::time::Duration::new(secs, nanos));

    let limit = i128::from(retention::MAX_RETENTION_SECS);
    let expected = (i128::from(secs) + i128::from(nanos > 0)).min(limit);
    assert!(i128::from(actual) == expected);
    kani::cover!(secs == 0 && nanos == 0 && actual == 0);
    kani::cover!(secs == 0 && nanos == 1 && actual == 1);
    kani::cover!(secs == 300 && nanos == 0 && actual == 300);
    kani::cover!(i128::from(secs) == limit - 1 && nanos == 1);
    kani::cover!(secs == u64::MAX && nanos == 999_999_999);
}

#[cfg(kani)]
extern crate self as hallouminate_config;
#[cfg(kani)]
use classification::{DaemonConfig, ipc};
#[cfg(kani)]
mod classification;
#[cfg(kani)]
#[allow(dead_code)]
#[path = "../crates/hallouminate-daemon/src/debt.rs"]
mod debt;
