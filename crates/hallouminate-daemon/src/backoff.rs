//! Shared exponential backoff curve for the daemon's supervision layer.
//! The task supervisor (restart-on-panic, `supervisor.rs`) and the crash-loop
//! watchdog (boot backoff, `watchdog.rs`) both escalate `floor` doubling per
//! step, saturating at `cap`. This is the single source for that curve.

/// `floor` doubling per step past the first, saturating at `cap`.
///
/// `steps == 0` ⇒ no backoff (`0`); `steps == 1` ⇒ `floor` (clamped to `cap`).
/// When the multiplier no longer fits, every positive floor reaches the cap.
pub(super) fn exponential_backoff_secs(floor: u64, cap: u64, steps: u32) -> u64 {
    if steps == 0 {
        return 0;
    }
    let multiplier = 1u64.checked_shl(steps - 1).unwrap_or(u64::MAX);
    floor.saturating_mul(multiplier).min(cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_steps_means_no_backoff() {
        assert_eq!(exponential_backoff_secs(10, 300, 0), 0);
    }

    #[test]
    fn curve_is_floor_doubling_capped() {
        let expected = [10, 20, 40, 80, 160, 300, 300];
        for (i, want) in expected.iter().enumerate() {
            let steps = u32::try_from(i).unwrap() + 1;
            assert_eq!(
                exponential_backoff_secs(10, 300, steps),
                *want,
                "step {steps}"
            );
        }
    }

    #[test]
    fn saturates_when_the_multiplier_no_longer_fits() {
        assert_eq!(exponential_backoff_secs(1, u64::MAX, 64), 1 << 63);
        assert_eq!(exponential_backoff_secs(1, u64::MAX, 65), u64::MAX);
        assert_eq!(exponential_backoff_secs(1, u64::MAX, 66), u64::MAX);
        assert_eq!(exponential_backoff_secs(0, u64::MAX, 65), 0);
    }

    #[test]
    fn saturates_at_cap_for_huge_step_counts() {
        assert_eq!(exponential_backoff_secs(10, 300, u32::MAX), 300);
        assert_eq!(
            exponential_backoff_secs(u64::MAX, u64::MAX, u32::MAX),
            u64::MAX
        );
    }

    #[test]
    fn floor_above_cap_clamps_to_cap() {
        assert_eq!(exponential_backoff_secs(100, 60, 1), 60);
    }

    #[test]
    fn zero_floor_imposes_no_wait() {
        assert_eq!(exponential_backoff_secs(0, 300, 5), 0);
    }
}
