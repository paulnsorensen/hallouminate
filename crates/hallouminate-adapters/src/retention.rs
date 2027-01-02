//! Whole-second retention for LanceDB version pruning. This file uses only the
//! standard library, so the Kani proofs in `proofs/` import it by path.

use std::time::Duration;

/// Longest retention passed to LanceDB: 1,000 years.
///
/// LanceDB subtracts the retention from the current time, which panics when the
/// result is not a valid date. Every version is younger than this limit, so the
/// limit still keeps all of them.
pub(crate) const MAX_RETENTION_SECS: i64 = 1_000 * 365 * 24 * 60 * 60;

/// Rounds a prune retention up to whole seconds, limited to
/// [`MAX_RETENTION_SECS`].
///
/// Rounding up keeps a sub-second retention from becoming zero, which would
/// prune every superseded version.
pub(crate) fn prune_retention_secs(d: Duration) -> i64 {
    let secs = d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0));
    i64::try_from(secs)
        .unwrap_or(MAX_RETENTION_SECS)
        .min(MAX_RETENTION_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_up_to_whole_seconds() {
        assert_eq!(prune_retention_secs(Duration::ZERO), 0);
        assert_eq!(prune_retention_secs(Duration::from_nanos(1)), 1);
        assert_eq!(prune_retention_secs(Duration::from_secs(300)), 300);
        assert_eq!(prune_retention_secs(Duration::new(300, 1)), 301);
    }

    #[test]
    fn limits_extreme_retention() {
        let limit = MAX_RETENTION_SECS.unsigned_abs();
        for d in [
            Duration::from_secs(limit),
            Duration::new(limit, 1),
            Duration::from_secs(u64::MAX),
            Duration::MAX,
        ] {
            assert_eq!(prune_retention_secs(d), MAX_RETENTION_SECS, "{d:?}");
        }
    }
}
