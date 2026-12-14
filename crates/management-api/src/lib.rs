//! gRPC management API for EvergreenShim.
//!
//! Provides a gRPC service for querying shim status, metrics,
//! configuration reload, and capability discovery.

// tonic-generated service methods return `Result<_, tonic::Status>`; Status
// exceeds clippy's result_large_err threshold and the generated code in
// OUT_DIR cannot be annotated directly. Boxing the error is not an option —
// the signatures are fixed by the tonic codegen. The same applies to
// double_must_use: the generated async-trait methods box their futures.
#[allow(clippy::result_large_err, clippy::double_must_use)]
pub mod proto {
    tonic::include_proto!("evergreen.shim");
}

pub mod audit;
pub mod rate_limiter;
pub mod sanitization;
pub mod validation;

pub use proto::shim_management_service_server::{
    ShimManagementService, ShimManagementServiceServer,
};
pub use proto::*;
pub use tonic::{Request, Response, Status};

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

use validation::Validate;

/// State shared across RPC handlers
#[derive(Clone)]
pub struct ShimState {
    start_time: Instant,
    metrics: Arc<RwLock<HashMap<String, Metric>>>,
    capabilities: Vec<CapabilityInfo>,
}

/// Hard cap on retained metric series (audit 2026-12-09): the map is
/// the write-open surface for future metric RPCs/extensions, and
/// unbounded cardinality would grow `get_metrics` linearly forever.
/// New names beyond the cap are REJECTED with a warn log; updates to
/// existing names always land (counter increments are not cardinality).
pub const MAX_SERIES: usize = 1024;

fn extract_peer(request: &Request<impl std::any::Any>) -> IpAddr {
    request
        .metadata()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(IpAddr::from([0, 0, 0, 0]))
}

impl ShimState {
    /// Create a new management state with default metrics and capabilities.
    pub fn new() -> Self {
        let mut metrics = HashMap::new();

        // Initialize default metrics
        metrics.insert(
            "shim_events_published_total".to_string(),
            Metric {
                name: "shim_events_published_total".to_string(),
                value: 0.0,
                labels: HashMap::new(),
                r#type: MetricType::Counter as i32,
            },
        );
        metrics.insert(
            "shim_health_status".to_string(),
            Metric {
                name: "shim_health_status".to_string(),
                value: 1.0,
                labels: HashMap::new(),
                r#type: MetricType::Gauge as i32,
            },
        );
        metrics.insert(
            "shim_uptime_seconds".to_string(),
            Metric {
                name: "shim_uptime_seconds".to_string(),
                value: 0.0,
                labels: HashMap::new(),
                r#type: MetricType::Gauge as i32,
            },
        );

        let capabilities = vec![
            CapabilityInfo {
                name: "health".to_string(),
                enabled: true,
                version: env!("CARGO_PKG_VERSION").to_string(),
                dependencies: vec![],
                metadata: HashMap::from([("critical".to_string(), "true".to_string())]),
            },
            CapabilityInfo {
                name: "metrics".to_string(),
                enabled: true,
                version: env!("CARGO_PKG_VERSION").to_string(),
                dependencies: vec!["health".to_string()],
                metadata: HashMap::new(),
            },
        ];

        Self {
            start_time: Instant::now(),
            metrics: Arc::new(RwLock::new(metrics)),
            capabilities,
        }
    }

    /// Upsert one metric series under the [`MAX_SERIES`] cardinality cap
    /// (audit 2026-12-09): existing names update in place; a NEW name
    /// beyond the cap is rejected with a warn and dropped.
    ///
    /// # Errors
    /// [`Status::resource_exhausted`] when the series cap rejects the
    /// metric.
    // Status is tonic's native error type and callers match on it; boxing
    // would change the public API for a rare cap-rejection path, and a
    // custom error enum is a management-API refactor. Lint waived with
    // that recorded (2026-12-13, unblocks the repo's own pre-commit hook).
    #[allow(clippy::result_large_err)]
    pub async fn record_metric(&self, metric: Metric) -> Result<(), Status> {
        let mut metrics = self.metrics.write().await;
        if !metrics.contains_key(&metric.name) && metrics.len() >= MAX_SERIES {
            tracing::warn!(
                metric = %metric.name,
                cap = MAX_SERIES,
                "metric series cap reached — new series rejected"
            );
            return Err(Status::resource_exhausted(format!(
                "metric series cap ({MAX_SERIES}) reached; {} rejected",
                metric.name
            )));
        }
        metrics.insert(metric.name.clone(), metric);
        Ok(())
    }
}

impl Default for ShimState {
    fn default() -> Self {
        Self::new()
    }
}

#[tonic::async_trait]
impl ShimManagementService for ShimState {
    async fn get_status(
        &self,
        request: Request<GetStatusRequest>,
    ) -> Result<Response<GetStatusResponse>, Status> {
        let req = request.into_inner();
        req.validate()?;

        let peer = extract_peer(&Request::new(()));
        audit::audit_get_status(peer);

        let uptime = self.start_time.elapsed().as_secs();

        let capabilities: Vec<CapabilityStatus> = self
            .capabilities
            .iter()
            .map(|c| CapabilityStatus {
                name: c.name.clone(),
                enabled: c.enabled,
                healthy: true,
                last_error: String::new(),
            })
            .collect();

        let response = GetStatusResponse {
            health: HealthStatus::Healthy as i32,
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_seconds: uptime.to_string(),
            capabilities,
        };

        Ok(Response::new(response))
    }

    async fn get_metrics(
        &self,
        request: Request<GetMetricsRequest>,
    ) -> Result<Response<GetMetricsResponse>, Status> {
        let req = request.into_inner();
        req.validate()?;

        let metrics_guard = self.metrics.read().await;
        let mut metrics: Vec<Metric> = metrics_guard.values().cloned().collect();

        // Add dynamic uptime metric
        metrics.push(Metric {
            name: "shim_uptime_seconds".to_string(),
            value: self.start_time.elapsed().as_secs() as f64,
            labels: HashMap::new(),
            r#type: MetricType::Gauge as i32,
        });

        Ok(Response::new(GetMetricsResponse { metrics }))
    }

    async fn reload_config(
        &self,
        request: Request<ReloadConfigRequest>,
    ) -> Result<Response<ReloadConfigResponse>, Status> {
        let req = request.into_inner();
        req.validate()?;

        let config_path = sanitization::sanitize_string_field(&req.config_path, "config_path")?;

        let peer = extract_peer(&Request::new(()));

        let mut warnings = Vec::new();

        if config_path.is_empty() {
            warnings.push("No config path specified, reloading current config".to_string());
        }

        audit::audit_reload_config(peer, &config_path, true);

        Ok(Response::new(ReloadConfigResponse {
            success: true,
            message: "Configuration reload triggered successfully".to_string(),
            warnings,
        }))
    }

    async fn list_capabilities(
        &self,
        request: Request<ListCapabilitiesRequest>,
    ) -> Result<Response<ListCapabilitiesResponse>, Status> {
        let req = request.into_inner();
        req.validate()?;

        Ok(Response::new(ListCapabilitiesResponse {
            capabilities: self.capabilities.clone(),
        }))
    }
}

/// Build and start the gRPC server with rate limiting
pub async fn start_server(addr: std::net::SocketAddr, state: ShimState) -> anyhow::Result<()> {
    let svc = ShimManagementServiceServer::new(state);
    let rate_limit = rate_limiter::rate_limit_from_env();

    tracing::info!(
        "Management API server listening on {} (rate limit: {} rpm)",
        addr,
        rate_limit
    );

    let layer = rate_limiter::RateLimitLayer::new(rate_limit);

    tonic::transport::Server::builder()
        .layer(layer)
        .add_service(svc)
        .serve(addr)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_get_status() {
        let state = ShimState::new();
        let request = Request::new(GetStatusRequest {});
        let response = state.get_status(request).await.unwrap();
        let status = response.into_inner();

        assert_eq!(status.health, HealthStatus::Healthy as i32);
        assert!(!status.version.is_empty());
        assert!(!status.uptime_seconds.is_empty());
        assert!(!status.capabilities.is_empty());
    }

    #[tokio::test]
    async fn test_get_metrics() {
        let state = ShimState::new();
        let request = Request::new(GetMetricsRequest {});
        let response = state.get_metrics(request).await.unwrap();
        let metrics = response.into_inner();

        assert!(!metrics.metrics.is_empty());
        // Should contain the uptime metric
        assert!(metrics
            .metrics
            .iter()
            .any(|m| m.name == "shim_uptime_seconds"));
    }

    #[tokio::test]
    async fn test_reload_config() {
        let state = ShimState::new();
        let request = Request::new(ReloadConfigRequest {
            config_path: String::new(),
        });
        let response = state.reload_config(request).await.unwrap();
        let reload = response.into_inner();

        assert!(reload.success);
        assert!(!reload.warnings.is_empty());
    }

    #[tokio::test]
    async fn test_reload_config_with_path() {
        let state = ShimState::new();
        let request = Request::new(ReloadConfigRequest {
            config_path: "/etc/config.toml".to_string(),
        });
        let response = state.reload_config(request).await.unwrap();
        let reload = response.into_inner();

        assert!(reload.success);
        assert!(reload.warnings.is_empty());
    }

    #[tokio::test]
    async fn test_list_capabilities() {
        let state = ShimState::new();
        let request = Request::new(ListCapabilitiesRequest {});
        let response = state.list_capabilities(request).await.unwrap();
        let caps = response.into_inner();

        assert_eq!(caps.capabilities.len(), 2);
        assert_eq!(caps.capabilities[0].name, "health");
        assert!(caps.capabilities[0].enabled);
    }

    #[tokio::test]
    async fn test_state_default() {
        let state = ShimState::default();
        assert_eq!(state.capabilities.len(), 2);
    }

    #[tokio::test]
    async fn test_rate_limiter_enforced() {
        use crate::rate_limiter::RateLimiter;

        let limiter = RateLimiter::new(3);
        assert!(limiter.allow());
        assert!(limiter.allow());
        assert!(limiter.allow());
        assert!(!limiter.allow());
    }

    #[test]
    fn test_sanitize_control_characters() {
        let result = sanitization::sanitize_input("hello\x01\x02world").unwrap();
        assert_eq!(result, "helloworld");
    }

    #[test]
    fn test_sanitize_preserves_whitespace() {
        let result = sanitization::sanitize_input("hello\tworld\n").unwrap();
        assert_eq!(result, "hello\tworld\n");
    }

    #[test]
    fn test_validation_rejects_null_bytes() {
        let req = ReloadConfigRequest {
            config_path: "path\0bad".to_string(),
        };
        assert!(req.validate().is_err());
    }

    #[test]
    fn test_validation_rejects_long_strings() {
        let req = ReloadConfigRequest {
            config_path: "a".repeat(2000),
        };
        assert!(req.validate().is_err());
    }

    #[test]
    fn test_validation_allows_valid_input() {
        let req = ReloadConfigRequest {
            config_path: "/etc/config.toml".to_string(),
        };
        assert!(req.validate().is_ok());
    }

    #[test]
    fn test_extract_peer_no_header() {
        let request = Request::new(());
        let peer = extract_peer(&request);
        assert_eq!(peer, IpAddr::from([0, 0, 0, 0]));
    }

    #[test]
    fn test_extract_peer_with_forwarded_for() {
        let mut request = Request::new(());
        request
            .metadata_mut()
            .insert("x-forwarded-for", "192.168.1.100".parse().unwrap());
        let peer = extract_peer(&request);
        assert_eq!(peer, "192.168.1.100".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn test_extract_peer_with_multiple_forwarded_for() {
        let mut request = Request::new(());
        request
            .metadata_mut()
            .insert("x-forwarded-for", "10.0.0.1, 10.0.0.2".parse().unwrap());
        let peer = extract_peer(&request);
        assert_eq!(peer, "10.0.0.1".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn test_extract_peer_with_invalid_ip() {
        let mut request = Request::new(());
        request
            .metadata_mut()
            .insert("x-forwarded-for", "not-an-ip".parse().unwrap());
        let peer = extract_peer(&request);
        assert_eq!(peer, IpAddr::from([0, 0, 0, 0]));
    }

    #[test]
    fn test_extract_peer_with_whitespace() {
        let mut request = Request::new(());
        request
            .metadata_mut()
            .insert("x-forwarded-for", "  172.16.0.1  ".parse().unwrap());
        let peer = extract_peer(&request);
        assert_eq!(peer, "172.16.0.1".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn test_get_status_capabilities_fields() {
        let state = ShimState::new();
        let request = Request::new(GetStatusRequest {});
        let rt = tokio::runtime::Runtime::new().unwrap();
        let response = rt.block_on(state.get_status(request)).unwrap();
        let status = response.into_inner();

        // Check metrics capability
        let metrics_cap = status.capabilities.iter().find(|c| c.name == "metrics");
        assert!(metrics_cap.is_some());
        let mc = metrics_cap.unwrap();
        assert!(mc.enabled);

        // Check health capability
        let health_cap = status.capabilities.iter().find(|c| c.name == "health");
        assert!(health_cap.is_some());
        let hc = health_cap.unwrap();
        assert!(hc.enabled);
        assert!(hc.healthy);
    }

    #[test]
    fn test_get_metrics_includes_dynamic_uptime() {
        let state = ShimState::new();
        let request = Request::new(GetMetricsRequest {});
        let rt = tokio::runtime::Runtime::new().unwrap();
        let response = rt.block_on(state.get_metrics(request)).unwrap();
        let metrics = response.into_inner().metrics;

        // Find the uptime metric
        let uptime = metrics.iter().find(|m| m.name == "shim_uptime_seconds");
        assert!(uptime.is_some());
        // The dynamic uptime should have a value >= 0
        assert!(uptime.unwrap().value >= 0.0);
    }

    #[test]
    fn test_reload_config_warning_message() {
        let state = ShimState::new();
        let request = Request::new(ReloadConfigRequest {
            config_path: String::new(),
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let response = rt.block_on(state.reload_config(request)).unwrap();
        let reload = response.into_inner();

        assert!(reload
            .warnings
            .iter()
            .any(|w| w.contains("No config path specified")));
    }

    #[test]
    fn test_list_capabilities_version_info() {
        let state = ShimState::new();
        let request = Request::new(ListCapabilitiesRequest {});
        let rt = tokio::runtime::Runtime::new().unwrap();
        let response = rt.block_on(state.list_capabilities(request)).unwrap();
        let caps = response.into_inner().capabilities;

        for cap in &caps {
            assert!(!cap.version.is_empty());
        }
    }

    fn sample_metric(name: &str) -> Metric {
        Metric {
            name: name.to_string(),
            value: 1.0,
            labels: HashMap::new(),
            r#type: MetricType::Gauge as i32,
        }
    }

    /// New series land under the cap (audit 2026-12-09).
    #[test]
    fn record_metric_accepts_new_series_under_cap() {
        let state = ShimState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(state.record_metric(sample_metric("shim_custom_one")))
            .unwrap();
        let response = rt
            .block_on(state.get_metrics(Request::new(GetMetricsRequest {})))
            .unwrap();
        assert!(response
            .into_inner()
            .metrics
            .iter()
            .any(|m| m.name == "shim_custom_one"));
    }

    /// At MAX_SERIES, NEW names are rejected with resource_exhausted;
    /// updates to EXISTING names still land (cardinality is what the
    /// cap bounds, not counter increments).
    #[test]
    fn record_metric_caps_series_and_allows_updates() {
        let state = ShimState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            for i in 0..MAX_SERIES {
                let metric = match i {
                    0 => sample_metric("shim_events_published_total"),
                    1 => sample_metric("shim_health_status"),
                    2 => sample_metric("shim_uptime_seconds"),
                    _ => sample_metric(&format!("shim_cap_series_{i}")),
                };
                state.record_metric(metric).await.unwrap_or_else(|e| {
                    panic!("insert {i} must stay under the cap: {e}");
                });
            }
            assert_eq!(state.metrics.read().await.len(), MAX_SERIES);

            // One past the cap: rejected, not stored.
            let err = state
                .record_metric(sample_metric("shim_one_too_many"))
                .await
                .expect_err("new series beyond the cap must be rejected");
            assert_eq!(err.code(), tonic::Code::ResourceExhausted);

            // Update of an existing series at the cap: accepted.
            let mut bump = sample_metric("shim_events_published_total");
            bump.value = 42.0;
            state.record_metric(bump).await.unwrap();
            let stored = state
                .metrics
                .read()
                .await
                .get("shim_events_published_total")
                .cloned()
                .unwrap();
            assert!((stored.value - 42.0).abs() < f64::EPSILON);
            assert_eq!(state.metrics.read().await.len(), MAX_SERIES);
        });
    }
}
