//! Metrics guardrails (SPEC §10, OTel 2026 rules).
//!
//! - Label values must be bounded (no user IDs, request IDs, raw paths).
//! - Series per metric capped (default 2000); overflow → `overflow=true` bucket.
//! - Counters end `_total`; gauges must not.

use std::collections::HashSet;

/// Default max distinct series per metric (OTel 2026 default).
pub const DEFAULT_MAX_SERIES: usize = 2000;

/// Returns sanitized label value or `None` if it must be rejected/coarsened.
/// Rejects: empty-if-required, >128 chars, contains control chars/newlines.
pub fn sanitize_label_value(v: &str) -> Option<String> {
    if v.is_empty() {
        return None;
    }
    if v.len() > 128 {
        return None;
    }
    if v.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(v.to_string())
}

/// Cardinality tracker: `true` = accept, `false` = overflow (count separately).
#[derive(Debug)]
pub struct CardinalityGuard {
    seen: HashSet<String>,
    max_series: usize,
    pub overflow_count: u64,
}

impl CardinalityGuard {
    pub fn new(max_series: usize) -> Self {
        Self {
            seen: HashSet::new(),
            max_series,
            overflow_count: 0,
        }
    }

    /// Canonical series key from sorted `k=v` pairs.
    pub fn series_key(labels: &[(&str, &str)]) -> String {
        let mut pairs: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        pairs.sort();
        pairs.join(",")
    }

    pub fn observe(&mut self, labels: &[(&str, &str)]) -> bool {
        let key = Self::series_key(labels);
        if self.seen.contains(&key) {
            return true;
        }
        if self.seen.len() >= self.max_series {
            self.overflow_count += 1;
            return false;
        }
        self.seen.insert(key);
        true
    }

    pub fn series_count(&self) -> usize {
        self.seen.len()
    }
}

impl Default for CardinalityGuard {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SERIES)
    }
}

/// Estate alignment (Loop20 dogfooding spike): `metrics-kit` carries a per-registry
/// series budget (`Registry::with_max_series`); this guard is the per-metric
/// equivalent. Budgets compose: keep per-metric ≤ registry budget.
/// No new dependency here — semantics-only adapter, full migration later.
pub fn estate_budget_compatible(per_metric: usize, registry_budget: usize) -> bool {
    per_metric <= registry_budget
}

/// Naming audit: counters must end `_total`; gauges must not.
pub fn is_valid_counter_name(name: &str) -> bool {
    name.ends_with("_total")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
}

pub fn is_valid_gauge_name(name: &str) -> bool {
    !name.ends_with("_total")
        && !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unbounded_labels() {
        assert!(sanitize_label_value("ok").is_some());
        assert!(sanitize_label_value("").is_none());
        assert!(sanitize_label_value(&"x".repeat(200)).is_none());
        assert!(sanitize_label_value("a\nb").is_none());
    }

    #[test]
    fn caps_series_with_overflow() {
        let mut g = CardinalityGuard::new(2);
        assert!(g.observe(&[("s", "a")]));
        assert!(g.observe(&[("s", "b")]));
        assert!(!g.observe(&[("s", "c")]));
        assert_eq!(g.overflow_count, 1);
        assert!(g.observe(&[("s", "a")])); // known still accepted
    }

    #[test]
    fn estate_budget_composes() {
        // Loop20: per-metric default fits a 4096-series registry budget.
        assert!(estate_budget_compatible(DEFAULT_MAX_SERIES, 4096));
        assert!(!estate_budget_compatible(4097, 4096));
    }

    #[test]
    fn naming_rules() {
        assert!(is_valid_counter_name("shim_events_published_total"));
        assert!(!is_valid_counter_name("shim_events_published"));
        assert!(is_valid_gauge_name("shim_health_status"));
        assert!(!is_valid_gauge_name("shim_x_total"));
    }
}
