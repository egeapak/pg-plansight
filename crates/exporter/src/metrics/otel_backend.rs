#[cfg(feature = "opentelemetry")]
use super::traits::{MetricsBackend, QueryMetrics};
#[cfg(feature = "opentelemetry")]
use anyhow::Result;
#[cfg(feature = "opentelemetry")]
use opentelemetry::{
    KeyValue,
    metrics::{Counter, Gauge, Histogram, Meter, MeterProvider},
};
#[cfg(feature = "opentelemetry")]
use opentelemetry_sdk::metrics::SdkMeterProvider;
#[cfg(feature = "opentelemetry")]
use std::sync::Arc;

#[cfg(feature = "opentelemetry")]
pub struct OpenTelemetryBackend {
    _meter_provider: Arc<SdkMeterProvider>,
    _meter: Meter,

    // Query performance metrics
    query_duration: Histogram<f64>,
    query_executions: Counter<u64>,
    slow_queries: Counter<u64>,

    // Query complexity metrics
    query_plan_cost: Histogram<f64>,

    // Plan analysis metrics
    scan_types: Counter<u64>,
    join_types: Counter<u64>,

    // Exporter self-monitoring metrics. These are point-in-time values, so
    // they must be Gauge instruments: implementing set_* as
    // UpDownCounter.add() summed every snapshot into a meaningless total.
    exporter_up: Gauge<i64>,
    logs_parsed_total: Counter<u64>,
    parse_errors_total: Counter<u64>,
    export_duration: Histogram<f64>,
    memory_usage: Gauge<i64>,
    last_successful_parse: Gauge<i64>,

    // Derived per-query metrics (F7)
    query_latency_cv: Gauge<f64>,
    query_total_time_share_pct: Gauge<f64>,
    query_latency_p95_ms: Gauge<f64>,
    query_latency_p99_ms: Gauge<f64>,

    // First/last seen gauges (F9)
    query_first_seen_seconds: Gauge<f64>,
    query_last_seen_seconds: Gauge<f64>,

    // Online multivariate drift detection gauges
    query_drift_score: Gauge<f64>,
    query_drift_feature_id: Gauge<f64>,
}

#[cfg(feature = "opentelemetry")]
impl OpenTelemetryBackend {
    pub fn new(meter_provider: SdkMeterProvider, namespace: &str) -> Result<Self> {
        let meter_provider = Arc::new(meter_provider);
        // Convert namespace to 'static lifetime (acceptable for initialization-time setup)
        let static_namespace: &'static str = Box::leak(namespace.to_string().into_boxed_str());
        let meter = meter_provider.meter(static_namespace);

        // Query performance metrics
        let query_duration = meter
            .f64_histogram(format!("{}.query.duration_seconds", namespace))
            .with_description("Query execution duration in seconds")
            .build();

        let query_executions = meter
            .u64_counter(format!("{}.query.executions_total", namespace))
            .with_description("Total number of query executions")
            .build();

        let slow_queries = meter
            .u64_counter(format!("{}.query.slow_queries_total", namespace))
            .with_description("Total number of slow queries by threshold")
            .build();

        // Query complexity metrics
        let query_plan_cost = meter
            .f64_histogram(format!("{}.query.plan_cost", namespace))
            .with_description("Estimated plan cost, observed once per execution")
            .build();

        // Plan analysis metrics
        let scan_types = meter
            .u64_counter(format!("{}.plan.scan_types_total", namespace))
            .with_description("Scan nodes by type, counted once per execution")
            .build();

        let join_types = meter
            .u64_counter(format!("{}.plan.join_types_total", namespace))
            .with_description("Join nodes by type, counted once per execution")
            .build();

        // Exporter self-monitoring metrics
        let exporter_up = meter
            .i64_gauge(format!("{}.exporter.up", namespace))
            .with_description("Whether the exporter is running successfully")
            .build();

        let logs_parsed_total = meter
            .u64_counter(format!("{}.exporter.logs_parsed_total", namespace))
            .with_description("Total number of log entries parsed")
            .build();

        let parse_errors_total = meter
            .u64_counter(format!("{}.exporter.parse_errors_total", namespace))
            .with_description("Total number of parse errors")
            .build();

        let export_duration = meter
            .f64_histogram(format!("{}.exporter.export_duration_seconds", namespace))
            .with_description("Time spent exporting metrics")
            .build();

        let memory_usage = meter
            .i64_gauge(format!("{}.exporter.memory_usage_bytes", namespace))
            .with_description("Current memory usage in bytes")
            .build();

        let last_successful_parse = meter
            .i64_gauge(format!(
                "{}.exporter.last_successful_parse_timestamp",
                namespace
            ))
            .with_description("Timestamp of last successful parse operation")
            .build();

        // Derived per-query metrics (F7)
        let query_latency_cv = meter
            .f64_gauge(format!("{}.query.latency_cv", namespace))
            .with_description(
                "Coefficient of variation of query latency (stddev/mean); flags unstable/bimodal queries",
            )
            .build();

        let query_total_time_share_pct = meter
            .f64_gauge(format!("{}.query.total_time_share_pct", namespace))
            .with_description(
                "Percent of total DB time across the exported set attributable to this query",
            )
            .build();

        let query_latency_p95_ms = meter
            .f64_gauge(format!("{}.query.latency_p95_ms", namespace))
            .with_description("95th percentile query latency in milliseconds")
            .build();

        let query_latency_p99_ms = meter
            .f64_gauge(format!("{}.query.latency_p99_ms", namespace))
            .with_description("99th percentile query latency in milliseconds")
            .build();

        // First/last seen gauges (F9)
        let query_first_seen_seconds = meter
            .f64_gauge(format!("{}.query.first_seen_seconds", namespace))
            .with_description("Unix epoch seconds when this query fingerprint was first seen")
            .build();

        let query_last_seen_seconds = meter
            .f64_gauge(format!("{}.query.last_seen_seconds", namespace))
            .with_description("Unix epoch seconds when this query fingerprint was last seen")
            .build();

        // Online multivariate drift detection gauges
        let query_drift_score = meter
            .f64_gauge(format!("{}.query.drift_score", namespace))
            .with_description(
                "Online multivariate drift/anomaly score in [0.0, 1.0] (0.0 during warmup)",
            )
            .build();

        let query_drift_feature_id = meter
            .f64_gauge(format!("{}.query.drift_feature_id", namespace))
            .with_description(
                "Numeric DriftFeature discriminant (0..12) of the primary contributing feature",
            )
            .build();

        // Set initial value for exporter_up
        exporter_up.record(1, &[]);

        Ok(Self {
            _meter_provider: meter_provider,
            _meter: meter,
            query_duration,
            query_executions,
            slow_queries,
            query_plan_cost,
            scan_types,
            join_types,
            exporter_up,
            logs_parsed_total,
            parse_errors_total,
            export_duration,
            memory_usage,
            last_successful_parse,
            query_latency_cv,
            query_total_time_share_pct,
            query_latency_p95_ms,
            query_latency_p99_ms,
            query_first_seen_seconds,
            query_last_seen_seconds,
            query_drift_score,
            query_drift_feature_id,
        })
    }
}

#[cfg(feature = "opentelemetry")]
impl MetricsBackend for OpenTelemetryBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn record_query(&self, query: &QueryMetrics<'_>) {
        let database = KeyValue::new("database", query.labels.database.to_string());
        let labels = [
            KeyValue::new("normalized_query_hash", query.labels.hash.to_string()),
            database.clone(),
        ];

        for &duration in query.durations_secs {
            self.query_duration.record(duration, &labels);
            self.query_plan_cost.record(query.plan_cost, &labels);
        }
        let [hash, _] = &labels;
        self.query_executions.add(
            query.durations_secs.len() as u64,
            &[
                hash.clone(),
                database.clone(),
                KeyValue::new("status", "success"),
            ],
        );

        for (counter, label, counts) in [
            (&self.slow_queries, "threshold", query.slow),
            (&self.scan_types, "scan_type", query.scans),
            (&self.join_types, "join_type", query.joins),
        ] {
            for &(value, count) in counts {
                counter.add(
                    count,
                    &[database.clone(), KeyValue::new(label, value.to_string())],
                );
            }
        }

        self.query_latency_cv.record(query.latency_cv, &labels);
        self.query_total_time_share_pct
            .record(query.total_time_share_pct, &labels);
        self.query_latency_p95_ms
            .record(query.latency_p95_ms, &labels);
        self.query_latency_p99_ms
            .record(query.latency_p99_ms, &labels);
        self.query_first_seen_seconds
            .record(query.first_seen_secs, &labels);
        self.query_last_seen_seconds
            .record(query.last_seen_secs, &labels);
        if let Some(drift) = query.drift {
            self.query_drift_score.record(drift.score, &labels);
            self.query_drift_feature_id
                .record(drift.feature_id, &labels);
        }
    }

    fn set_exporter_up(&self, up: i64) {
        self.exporter_up.record(up, &[]);
    }

    fn add_logs_parsed(&self, log_path_pattern: &str, count: u64) {
        self.logs_parsed_total.add(
            count,
            &[
                KeyValue::new("log_path_pattern", log_path_pattern.to_string()),
                KeyValue::new("status", "success"),
            ],
        );
    }

    fn increment_parse_errors(&self, log_path_pattern: &str, error_type: &str) {
        self.parse_errors_total.add(
            1,
            &[
                KeyValue::new("log_path_pattern", log_path_pattern.to_string()),
                KeyValue::new("error_type", error_type.to_string()),
            ],
        );
    }

    fn record_export_duration(&self, operation: &str, duration_secs: f64) {
        self.export_duration.record(
            duration_secs,
            &[KeyValue::new("operation", operation.to_string())],
        );
    }

    fn set_memory_usage(&self, bytes: i64) {
        self.memory_usage.record(bytes, &[]);
    }

    fn set_last_successful_parse(&self, timestamp: i64) {
        self.last_successful_parse.record(timestamp, &[]);
    }

    fn shutdown(&self) -> Result<()> {
        use anyhow::Context as _;
        self._meter_provider
            .shutdown()
            .context("the final OpenTelemetry export failed")
    }
}
