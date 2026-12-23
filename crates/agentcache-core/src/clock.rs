//! Time source abstraction.

use std::time::{SystemTime, UNIX_EPOCH};

/// A source of wall-clock time in milliseconds since the Unix epoch.
///
/// Tests and deterministic simulations can implement this trait with a manual
/// clock.
pub trait Clock: Send + Sync {
    /// Returns the current time in milliseconds since the Unix epoch.
    fn now_ms(&self) -> u64;
}

/// [`Clock`] backed by the operating system wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_clock_returns_epoch_milliseconds() {
        // Sanity check: after 2020-01-01 and before 2100-01-01.
        let now = SystemClock.now_ms();
        assert!(now > 1_577_836_800_000, "now was {now}");
        assert!(now < 4_102_444_800_000, "now was {now}");
    }
}
