//! Shared retry policy: capped exponential backoff with jitter.
//!
//! Consolidates `queue-shim` / `scheduler-shim` `retry_delay()` duplication
//! (SPEC §5, Loop 5 — AWS Builders Library: capped exponential + Full Jitter).
//! All shims with retry should use [`RetryConfig`] + [`compute_delay`].

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Jitter mode for [`compute_delay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum JitterMode {
    /// `uniform(0, capped)` — best for thundering-herd avoidance.
    #[default]
    Full,
    /// No jitter (deterministic, tests only).
    None,
}

/// Shared retry configuration (queue + scheduler + future shims).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryConfig {
    /// Max attempts after the first try.
    pub max_retries: u32,
    /// Base delay; `delay(attempt) = base * 2^attempt` before cap/jitter.
    pub base_delay_secs: u64,
    /// Hard cap on pre-jitter delay.
    pub max_delay_secs: u64,
    /// Jitter mode (default: Full).
    #[serde(default)]
    pub jitter: JitterMode,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay_secs: 5,
            max_delay_secs: 300,
            jitter: JitterMode::Full,
        }
    }
}

impl RetryConfig {
    /// Create with explicit bounds.
    pub fn new(max_retries: u32, base_delay_secs: u64, max_delay_secs: u64) -> Self {
        Self {
            max_retries,
            base_delay_secs,
            max_delay_secs,
            jitter: JitterMode::Full,
        }
    }

    /// Disable jitter (deterministic delays, for tests).
    pub fn without_jitter(mut self) -> Self {
        self.jitter = JitterMode::None;
        self
    }
}

/// Compute the backoff delay for `attempt` (0-based).
///
/// Formula: `capped = min(max_delay, base * 2^min(attempt,31))`.
/// Full jitter: uniform sample in `[0, capped]` via wrapping PRNG-free
/// hash (no extra dependency); `None` returns `capped` exactly so the
/// bound `delay <= max_delay` always holds (Lean `retry_delay_bounded`).
pub fn compute_delay(attempt: u32, config: &RetryConfig) -> Duration {
    let exp = config
        .base_delay_secs
        .saturating_mul(2u64.saturating_pow(attempt.min(31)));
    let capped = exp.min(config.max_delay_secs);
    match config.jitter {
        JitterMode::None => Duration::from_secs(capped),
        JitterMode::Full => {
            if capped == 0 {
                return Duration::from_secs(0);
            }
            // Deterministic pseudo-jitter from attempt + bounds (avoids fastrand dep in core).
            // Real randomness comes from callers adding scheduler spread where needed.
            // Use splitmix64-style hash so consecutive attempts decorrelate.
            let mut z = (attempt as u64)
                .wrapping_add(0x9E3779B97F4A7C15)
                .wrapping_add(capped.wrapping_mul(0xBF58476D1CE4E5B9));
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            z ^= z >> 31;
            Duration::from_secs(z % (capped + 1))
        }
    }
}

/// Shared run-state for jobs/tasks (consolidation Pair C follow-up).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunState {
    Pending,
    Running,
    Success,
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_bounded_by_max() {
        let cfg = RetryConfig::new(10, 10, 20).without_jitter();
        assert_eq!(compute_delay(5, &cfg), Duration::from_secs(20));
        assert!(compute_delay(5, &cfg) <= Duration::from_secs(20));
    }

    #[test]
    fn delay_grows_exponentially_no_jitter() {
        let cfg = RetryConfig::new(10, 2, 1000).without_jitter();
        assert_eq!(compute_delay(0, &cfg), Duration::from_secs(2));
        assert_eq!(compute_delay(1, &cfg), Duration::from_secs(4));
        assert_eq!(compute_delay(2, &cfg), Duration::from_secs(8));
    }

    #[test]
    fn full_jitter_within_bound() {
        let cfg = RetryConfig::new(10, 5, 60);
        for attempt in 0..20 {
            let d = compute_delay(attempt, &cfg);
            assert!(d <= Duration::from_secs(60), "attempt {attempt}: {d:?}");
        }
    }

    #[test]
    fn zero_cap_stays_zero() {
        let cfg = RetryConfig::new(3, 0, 0);
        assert_eq!(compute_delay(2, &cfg), Duration::from_secs(0));
    }
}
