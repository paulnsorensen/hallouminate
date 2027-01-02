//! Standalone checks for daemon policies and ground requests.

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

#[cfg(kani)]
extern crate self as hallouminate_daemon;
#[cfg(kani)]
extern crate self as hallouminate_domain;
#[cfg(kani)]
mod ground;
#[cfg(kani)]
use ground::{GroundRequest, footnotes, indexer};
