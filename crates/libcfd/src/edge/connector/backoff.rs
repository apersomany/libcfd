//! Reconnect delay computation, mirroring cloudflared's
//! `retry.BackoffHandler`: a random value in `[0, base * 2^retries)`.

use std::time::Duration;

/// The reconnect delay for a failed attempt.
pub(crate) fn retry_delay(retries: u32, base: Duration) -> Duration {
    let exponent = retries.min(30);
    let base_nanoseconds = u64::try_from(base.as_nanos()).unwrap_or(u64::MAX);
    let maximum_nanoseconds = base_nanoseconds
        .saturating_mul(1u64 << exponent)
        .min(1u64 << 62);
    if maximum_nanoseconds == 0 {
        return Duration::ZERO;
    }
    let mut buffer = [0u8; 8];
    let _ = getrandom::fill(&mut buffer);
    let nanoseconds = u64::from_le_bytes(buffer) % maximum_nanoseconds;
    Duration::from_nanos(nanoseconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_bounded_by_base_times_power_of_two() {
        let base = Duration::from_secs(1);
        for retries in 0..10 {
            let delay = retry_delay(retries, base);
            let maximum = Duration::from_secs(1).saturating_mul(1 << retries.min(30));
            assert!(
                delay <= maximum,
                "retries={retries} delay={delay:?} maximum={maximum:?}"
            );
        }
    }

    #[test]
    fn zero_base_backoff_is_instant() {
        assert_eq!(retry_delay(5, Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn large_base_duration_saturates_instead_of_truncating() {
        let two_to_the_64: u128 = 1u128 << 64;
        let base = Duration::new(
            (two_to_the_64 / 1_000_000_000) as u64,
            (two_to_the_64 % 1_000_000_000) as u32,
        );
        assert_eq!(base.as_nanos(), two_to_the_64);
        let maximum = Duration::from_nanos(1u64 << 62);
        let mut observed_nonzero = false;
        for _ in 0..4 {
            let delay = retry_delay(0, base);
            assert!(delay < maximum);
            if delay > Duration::ZERO {
                observed_nonzero = true;
            }
        }
        assert!(observed_nonzero);
        assert!(retry_delay(30, Duration::MAX) < maximum);
    }
}
