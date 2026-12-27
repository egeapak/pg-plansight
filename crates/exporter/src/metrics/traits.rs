use anyhow::Result;
use std::any::Any;

/// The labels that identify one query group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryLabels<'a> {
    /// The `normalized_query_hash` label.
    pub hash: &'a str,
    pub database: &'a str,
}

/// Drift gauges of one query group.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftMetrics {
    /// Score in `[0.0, 1.0]`; `0.0` during warmup.
    pub score: f64,
    /// Numeric `DriftFeature` discriminant of the feature that moved most.
    pub feature_id: f64,
}

/// Everything one collection batch knows about one query group.
///
/// Backends get the whole group in one call, so they resolve its labels once
/// and not once per execution.
#[derive(Debug, Clone, Copy)]
pub struct QueryMetrics<'a> {
    pub labels: QueryLabels<'a>,
    /// Duration of each execution, in seconds.
    pub durations_secs: &'a [f64],
    /// Estimated cost of the group's plan, observed once per execution.
    pub plan_cost: f64,
    /// `(threshold label, executions at or above it)`, without zero counts.
    pub slow: &'a [(&'a str, u64)],
    /// `(scan type, nodes)`, weighted by the executions.
    pub scans: &'a [(&'a str, u64)],
    /// `(join type, nodes)`, weighted by the executions.
    pub joins: &'a [(&'a str, u64)],
    pub latency_cv: f64,
    pub total_time_share_pct: f64,
    pub latency_p95_ms: f64,
    pub latency_p99_ms: f64,
    /// Unix epoch seconds.
    pub first_seen_secs: f64,
    /// Unix epoch seconds.
    pub last_seen_secs: f64,
    /// `None` when drift detection is off.
    pub drift: Option<DriftMetrics>,
}

/// Unified metrics backend trait supporting both Prometheus and OpenTelemetry.
///
/// The recording methods do nothing by default, so a test double implements
/// only what it observes. A real backend must implement all of them.
pub trait MetricsBackend: Send + Sync {
    fn as_any(&self) -> &dyn Any;

    /// Record one query group of a collection batch.
    fn record_query(&self, _query: &QueryMetrics<'_>) {}

    // Exporter self-monitoring metrics
    fn set_exporter_up(&self, _up: i64) {}
    /// Count `count` log entries parsed from files that match `log_path_pattern`.
    fn add_logs_parsed(&self, _log_path_pattern: &str, _count: u64) {}
    fn increment_parse_errors(&self, _log_path_pattern: &str, _error_type: &str) {}
    fn record_export_duration(&self, _operation: &str, _duration_secs: f64) {}
    fn set_memory_usage(&self, _bytes: i64) {}
    fn set_last_successful_parse(&self, _timestamp: i64) {}

    /// Export what is still buffered. An error means that metrics were lost.
    ///
    /// Required, unlike the recording methods: one-shot commands mark logs as
    /// read when this returns `Ok`, so a backend that ignores it loses data.
    fn shutdown(&self) -> Result<()>;
}
