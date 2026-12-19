//! Failure detection: phi-accrual + probe-kind split (SPEC §3).
//!
//! - [`ProbeKind`]: liveness ≠ readiness ≠ startup (K8s mapping).
//! - [`PhiAccrual`]: Cassandra-style accrual detector for flaky TCP.
//! - [`should_failover`]: N-consecutive-unhealthy gate.

/// Which probe produced a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeKind {
    Liveness,
    Readiness,
    Startup,
}

impl ProbeKind {
    /// K8s action on failure.
    pub fn on_failure(self) -> &'static str {
        match self {
            Self::Liveness => "restart container",
            Self::Readiness => "remove from endpoints",
            Self::Startup => "block readiness, keep restarting probe",
        }
    }
}

/// Minimal phi-accrual detector (Hayashibara et al.).
/// Tracks intervals between heartbeats; phi grows when late.
#[derive(Debug, Clone)]
pub struct PhiAccrual {
    intervals_ms: Vec<u64>,
    last_heartbeat_ms: Option<u64>,
    cap: usize,
}

impl PhiAccrual {
    pub fn new() -> Self {
        Self {
            intervals_ms: Vec::new(),
            last_heartbeat_ms: None,
            cap: 100,
        }
    }

    /// Record a heartbeat at `now_ms`.
    pub fn heartbeat(&mut self, now_ms: u64) {
        if let Some(last) = self.last_heartbeat_ms {
            let dt = now_ms.saturating_sub(last);
            self.intervals_ms.push(dt);
            if self.intervals_ms.len() > self.cap {
                self.intervals_ms.remove(0);
            }
        }
        self.last_heartbeat_ms = Some(now_ms);
    }

    /// Mean interval, if enough samples.
    pub fn mean_ms(&self) -> Option<f64> {
        if self.intervals_ms.is_empty() {
            return None;
        }
        Some(self.intervals_ms.iter().sum::<u64>() as f64 / self.intervals_ms.len() as f64)
    }

    /// Phi at `now_ms`. None = no data yet.
    /// `phi = -log10(1 - CDF)` with exponential CDF on mean.
    pub fn phi(&self, now_ms: u64) -> Option<f64> {
        let mean = self.mean_ms()?;
        if mean <= 0.0 {
            return Some(0.0);
        }
        let last = self.last_heartbeat_ms?;
        let elapsed = now_ms.saturating_sub(last) as f64;
        let cdf = 1.0 - (-elapsed / mean).exp();
        let cdf = cdf.clamp(0.0, 1.0 - 1e-10);
        Some(-(1.0 - cdf).log10())
    }

    /// True when phi ≥ threshold (default SPEC: 8.0).
    pub fn is_failed(&self, now_ms: u64, threshold: f64) -> bool {
        self.phi(now_ms).map(|p| p >= threshold).unwrap_or(false)
    }
}

impl Default for PhiAccrual {
    fn default() -> Self {
        Self::new()
    }
}

/// N-consecutive-failures gate (default threshold 3).
pub fn should_failover(consecutive_failures: u32, threshold: u32, probe: ProbeKind) -> bool {
    if threshold == 0 {
        return false;
    }
    // Only readiness/liveness drive failover; startup blocks instead.
    if probe == ProbeKind::Startup {
        return false;
    }
    consecutive_failures >= threshold
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_never_fails_over() {
        assert!(!should_failover(100, 3, ProbeKind::Startup));
    }

    #[test]
    fn readiness_fires_at_threshold() {
        assert!(!should_failover(2, 3, ProbeKind::Readiness));
        assert!(should_failover(3, 3, ProbeKind::Readiness));
        assert!(should_failover(4, 3, ProbeKind::Liveness));
        assert!(!should_failover(9, 0, ProbeKind::Liveness));
    }

    #[test]
    fn phi_rises_when_late() {
        let mut d = PhiAccrual::new();
        for t in [0, 100, 200, 300, 400] {
            d.heartbeat(t);
        }
        let early = d.phi(450).unwrap();
        let late = d.phi(5000).unwrap();
        assert!(late > early);
        assert!(d.is_failed(5000, 8.0) || late > 1.0);
    }

    #[test]
    fn phi_monotonic_under_bursty_intervals() {
        // Loop16 chaos: jittery heartbeats (50..150ms) — phi still grows when late.
        let mut d = PhiAccrual::new();
        let mut t = 0u64;
        for i in 0..20u64 {
            d.heartbeat(t);
            t += 50 + (i * 37) % 100;
        }
        let ontime = d.phi(t + 50).unwrap();
        let late = d.phi(t + 5000).unwrap();
        assert!(late > ontime, "late {late} should exceed ontime {ontime}");
    }

    #[test]
    fn phi_tolerates_packet_loss_no_false_positive() {
        // Loop26 chaos: 50% heartbeat loss (every other dropped → 200ms observed
        // intervals). Normal 100ms gap must NOT trip default threshold 8.0;
        // a real 5s outage still must. healthkit uses latency thresholds;
        // phi-accrual is the differentiator — lock it here.
        let mut d = PhiAccrual::new();
        let mut t = 0u64;
        for _ in 0..20u64 {
            d.heartbeat(t);
            t += 200; // observed after 50% loss of 100ms beats
        }
        assert!(!d.is_failed(t + 100, 8.0), "100ms gap must not trip");
        assert!(d.phi(t + 5000).unwrap() > d.phi(t + 100).unwrap());
        assert!(d.is_failed(t + 30_000, 8.0), "30s outage must trip");
    }

    #[test]
    fn phi_none_without_data() {
        let d = PhiAccrual::new();
        assert!(d.phi(1000).is_none());
        assert!(!d.is_failed(1000, 8.0));
    }
}
