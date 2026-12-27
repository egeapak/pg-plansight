#[cfg(feature = "prometheus")]
use super::traits::{MetricsBackend, QueryMetrics};
#[cfg(feature = "prometheus")]
use anyhow::Result;
#[cfg(feature = "prometheus")]
use prometheus::{CounterVec, GaugeVec, HistogramOpts, HistogramVec, IntGauge, Opts, Registry};
#[cfg(feature = "prometheus")]
use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(feature = "prometheus")]
use std::sync::Mutex;

/// The `status` label of `query_executions_total`. auto_explain logs a plan only
/// for a statement that finished, so there is no other value.
#[cfg(feature = "prometheus")]
const EXECUTION_STATUS: &str = "success";

/// Minimal LRU tracker that bounds how many distinct `normalized_query_hash`
/// label values the Prometheus backend keeps as live series.
///
/// Prometheus client label sets are never evicted on their own, so a
/// long-running daemon that observes many distinct query shapes would grow
/// series (and memory) without bound. `order` maps a monotonic access tick to a
/// hash so the least-recently-used hash is the first entry (O(log n) lookup),
/// and `entries` records, per hash, exactly which label combinations must be
/// removed from the metric vectors when that hash is evicted.
#[cfg(feature = "prometheus")]
#[derive(Default)]
struct QueryCardinalityLimiter {
    /// Maximum distinct hashes to retain. 0 means unlimited, but in that case
    /// the backend skips the limiter entirely, so `touch` is never called.
    max: usize,
    /// Monotonic counter used as the recency timestamp.
    tick: u64,
    /// hash -> the series recorded for that hash.
    entries: HashMap<String, QueryHashEntry>,
    /// recency tick -> hash, ordered so the first entry is the LRU hash.
    order: BTreeMap<u64, String>,
}

/// The set of series recorded for a single query hash, kept so they can be
/// removed from the metric vectors when the hash is evicted.
#[cfg(feature = "prometheus")]
#[derive(Default)]
struct QueryHashEntry {
    /// Last access tick; matches the key under which this hash lives in `order`.
    tick: u64,
    /// `database` values seen with this hash.
    databases: HashSet<String>,
}

/// Series that must be removed from the metric vectors after a hash is evicted.
#[cfg(feature = "prometheus")]
struct EvictedQuerySeries {
    hash: String,
    databases: HashSet<String>,
}

#[cfg(feature = "prometheus")]
impl QueryCardinalityLimiter {
    fn new(max: usize) -> Self {
        Self {
            max,
            ..Default::default()
        }
    }

    /// Record an access to `hash` in `database`. Returns the series that must
    /// be removed from the metric vectors if inserting this hash evicted the
    /// LRU hash.
    fn touch(&mut self, hash: &str, database: &str) -> Option<EvictedQuerySeries> {
        self.tick += 1;
        let now = self.tick;

        if let Some(entry) = self.entries.get_mut(hash) {
            // Known hash: bump its recency and remember any newly seen labels.
            self.order.remove(&entry.tick);
            entry.tick = now;
            entry.databases.insert(database.to_string());
            self.order.insert(now, hash.to_string());
            return None;
        }

        // New hash: evict the LRU one first if we are already at the cap.
        let evicted = if self.entries.len() >= self.max {
            self.evict_lru()
        } else {
            None
        };

        let mut entry = QueryHashEntry {
            tick: now,
            ..Default::default()
        };
        entry.databases.insert(database.to_string());
        self.entries.insert(hash.to_string(), entry);
        self.order.insert(now, hash.to_string());
        evicted
    }

    /// Remove and return the least-recently-used hash's tracked series.
    fn evict_lru(&mut self) -> Option<EvictedQuerySeries> {
        let (&lru_tick, _) = self.order.first_key_value()?;
        let hash = self.order.remove(&lru_tick)?;
        let entry = self.entries.remove(&hash)?;
        Some(EvictedQuerySeries {
            hash,
            databases: entry.databases,
        })
    }
}

#[cfg(feature = "prometheus")]
pub struct PrometheusBackend {
    pub registry: Registry,
    query_duration: HistogramVec,
    query_executions: CounterVec,
    slow_queries: CounterVec,
    query_plan_cost: HistogramVec,
    scan_types: CounterVec,
    join_types: CounterVec,
    exporter_up: IntGauge,
    logs_parsed_total: CounterVec,
    parse_errors_total: CounterVec,
    export_duration: HistogramVec,
    memory_usage: IntGauge,
    last_successful_parse: IntGauge,
    // Derived per-query metrics (F7)
    query_latency_cv: GaugeVec,
    query_total_time_share_pct: GaugeVec,
    query_latency_p95_ms: GaugeVec,
    query_latency_p99_ms: GaugeVec,
    // First/last seen gauges (F9)
    query_first_seen_seconds: GaugeVec,
    query_last_seen_seconds: GaugeVec,
    // Online multivariate drift detection gauges
    query_drift_score: GaugeVec,
    query_drift_feature_id: GaugeVec,
    // Bounded cardinality for per-query series. `max_query_cardinality` == 0
    // disables eviction entirely (unbounded, the historical behavior); the
    // limiter is only consulted when the cap is non-zero.
    max_query_cardinality: usize,
    query_cardinality: Mutex<QueryCardinalityLimiter>,
}

#[cfg(feature = "prometheus")]
impl PrometheusBackend {
    pub fn new(
        namespace: &str,
        histogram_buckets: Vec<f64>,
        max_query_cardinality: usize,
    ) -> Result<Self> {
        let registry = Registry::new();

        let query_duration = HistogramVec::new(
            HistogramOpts::new(
                format!("{}_query_duration_seconds", namespace),
                "Query execution duration in seconds",
            )
            .buckets(histogram_buckets.clone()),
            &["normalized_query_hash", "database"],
        )?;

        let query_executions = CounterVec::new(
            Opts::new(
                format!("{}_query_executions_total", namespace),
                "Total number of query executions",
            ),
            &["normalized_query_hash", "database", "status"],
        )?;

        let slow_queries = CounterVec::new(
            Opts::new(
                format!("{}_slow_queries_total", namespace),
                "Total number of slow queries by threshold",
            ),
            &["database", "threshold"],
        )?;

        let query_plan_cost = HistogramVec::new(
            HistogramOpts::new(
                format!("{}_query_plan_cost", namespace),
                "Estimated plan cost, observed once per execution",
            )
            .buckets(vec![0.01, 0.1, 1.0, 10.0, 100.0, 1000.0, 10000.0, 100000.0]),
            &["normalized_query_hash", "database"],
        )?;

        let scan_types = CounterVec::new(
            Opts::new(
                format!("{}_query_scan_types_total", namespace),
                "Scan nodes by type, counted once per execution",
            ),
            &["scan_type", "database"],
        )?;

        let join_types = CounterVec::new(
            Opts::new(
                format!("{}_query_join_types_total", namespace),
                "Join nodes by type, counted once per execution",
            ),
            &["join_type", "database"],
        )?;

        let exporter_up = IntGauge::new(
            format!("{}_exporter_up", namespace),
            "1 if the most recent collection cycle completed with no per-file errors, else 0. For liveness use Prometheus's own up{job=...}; for staleness alert on last_successful_parse_timestamp.",
        )?;
        exporter_up.set(1);

        let logs_parsed_total = CounterVec::new(
            Opts::new(
                format!("{}_logs_parsed_total", namespace),
                "Total number of log entries parsed",
            ),
            &["log_path_pattern", "status"],
        )?;

        let parse_errors_total = CounterVec::new(
            Opts::new(
                format!("{}_parse_errors_total", namespace),
                "Total number of parse errors",
            ),
            &["log_path_pattern", "error_type"],
        )?;

        let export_duration = HistogramVec::new(
            HistogramOpts::new(
                format!("{}_export_duration_seconds", namespace),
                "Time spent exporting metrics",
            )
            .buckets(vec![0.001, 0.01, 0.1, 1.0, 5.0, 10.0]),
            &["operation"],
        )?;

        let memory_usage = IntGauge::new(
            format!("{}_memory_usage_bytes", namespace),
            "Current memory usage in bytes",
        )?;

        let last_successful_parse = IntGauge::new(
            format!("{}_last_successful_parse_timestamp", namespace),
            "Timestamp of last successful parse operation",
        )?;

        // Derived per-query metrics (F7)
        let query_latency_cv = GaugeVec::new(
            Opts::new(
                format!("{}_query_latency_cv", namespace),
                "Coefficient of variation of query latency (stddev/mean); flags unstable/bimodal queries",
            ),
            &["normalized_query_hash", "database"],
        )?;

        let query_total_time_share_pct = GaugeVec::new(
            Opts::new(
                format!("{}_query_total_time_share_pct", namespace),
                "Percent of total DB time across the exported set attributable to this query",
            ),
            &["normalized_query_hash", "database"],
        )?;

        let query_latency_p95_ms = GaugeVec::new(
            Opts::new(
                format!("{}_query_latency_p95_ms", namespace),
                "95th percentile query latency in milliseconds",
            ),
            &["normalized_query_hash", "database"],
        )?;

        let query_latency_p99_ms = GaugeVec::new(
            Opts::new(
                format!("{}_query_latency_p99_ms", namespace),
                "99th percentile query latency in milliseconds",
            ),
            &["normalized_query_hash", "database"],
        )?;

        // First/last seen gauges (F9)
        let query_first_seen_seconds = GaugeVec::new(
            Opts::new(
                format!("{}_query_first_seen_seconds", namespace),
                "Unix epoch seconds when this query fingerprint was first seen",
            ),
            &["normalized_query_hash", "database"],
        )?;

        let query_last_seen_seconds = GaugeVec::new(
            Opts::new(
                format!("{}_query_last_seen_seconds", namespace),
                "Unix epoch seconds when this query fingerprint was last seen",
            ),
            &["normalized_query_hash", "database"],
        )?;

        // Online multivariate drift detection gauges
        let query_drift_score = GaugeVec::new(
            Opts::new(
                format!("{}_query_drift_score", namespace),
                "Online multivariate drift/anomaly score in [0.0, 1.0] (0.0 during warmup)",
            ),
            &["normalized_query_hash", "database"],
        )?;

        let query_drift_feature_id = GaugeVec::new(
            Opts::new(
                format!("{}_query_drift_feature_id", namespace),
                "Numeric DriftFeature discriminant (0..12) of the primary contributing feature",
            ),
            &["normalized_query_hash", "database"],
        )?;

        registry.register(Box::new(query_duration.clone()))?;
        registry.register(Box::new(query_executions.clone()))?;
        registry.register(Box::new(slow_queries.clone()))?;
        registry.register(Box::new(query_plan_cost.clone()))?;
        registry.register(Box::new(scan_types.clone()))?;
        registry.register(Box::new(join_types.clone()))?;
        registry.register(Box::new(exporter_up.clone()))?;
        registry.register(Box::new(logs_parsed_total.clone()))?;
        registry.register(Box::new(parse_errors_total.clone()))?;
        registry.register(Box::new(export_duration.clone()))?;
        registry.register(Box::new(memory_usage.clone()))?;
        registry.register(Box::new(last_successful_parse.clone()))?;
        registry.register(Box::new(query_latency_cv.clone()))?;
        registry.register(Box::new(query_total_time_share_pct.clone()))?;
        registry.register(Box::new(query_latency_p95_ms.clone()))?;
        registry.register(Box::new(query_latency_p99_ms.clone()))?;
        registry.register(Box::new(query_first_seen_seconds.clone()))?;
        registry.register(Box::new(query_last_seen_seconds.clone()))?;
        registry.register(Box::new(query_drift_score.clone()))?;
        registry.register(Box::new(query_drift_feature_id.clone()))?;

        Ok(Self {
            registry,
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
            max_query_cardinality,
            query_cardinality: Mutex::new(QueryCardinalityLimiter::new(max_query_cardinality)),
        })
    }

    /// Record that a per-query series carrying `normalized_query_hash` = `hash`
    /// was just touched, evicting the least-recently-used hash's series when the
    /// configured cap would otherwise be exceeded. A cap of 0 disables this
    /// entirely and preserves the historical unbounded behavior.
    fn note_query(&self, hash: &str, database: &str) {
        if self.max_query_cardinality == 0 {
            return;
        }
        let evicted = {
            let mut limiter = self
                .query_cardinality
                .lock()
                .expect("query cardinality limiter mutex poisoned");
            limiter.touch(hash, database)
        };
        if let Some(evicted) = evicted {
            self.remove_query_series(&evicted);
        }
    }

    /// Remove every series belonging to an evicted query hash from the
    /// per-query metric vectors so it disappears from `/metrics`. Errors are
    /// ignored: not every vec necessarily has a series for a given label tuple.
    fn remove_query_series(&self, evicted: &EvictedQuerySeries) {
        for database in &evicted.databases {
            // Two-label vecs, label order [normalized_query_hash, database].
            let labels = [evicted.hash.as_str(), database.as_str()];
            let _ = self.query_duration.remove_label_values(&labels);
            let _ = self.query_plan_cost.remove_label_values(&labels);
            let _ = self.query_latency_cv.remove_label_values(&labels);
            let _ = self.query_total_time_share_pct.remove_label_values(&labels);
            let _ = self.query_latency_p95_ms.remove_label_values(&labels);
            let _ = self.query_latency_p99_ms.remove_label_values(&labels);
            let _ = self.query_first_seen_seconds.remove_label_values(&labels);
            let _ = self.query_last_seen_seconds.remove_label_values(&labels);
            let _ = self.query_drift_score.remove_label_values(&labels);
            let _ = self.query_drift_feature_id.remove_label_values(&labels);
            let [hash, database] = labels;
            let _ = self
                .query_executions
                .remove_label_values(&[hash, database, EXECUTION_STATUS]);
        }
    }
}

#[cfg(feature = "prometheus")]
impl MetricsBackend for PrometheusBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn record_query(&self, query: &QueryMetrics<'_>) {
        let database = query.labels.database;
        let labels = [query.labels.hash, database];
        self.note_query(query.labels.hash, database);

        let duration = self.query_duration.with_label_values(&labels);
        let plan_cost = self.query_plan_cost.with_label_values(&labels);
        for &secs in query.durations_secs {
            duration.observe(secs);
            plan_cost.observe(query.plan_cost);
        }
        self.query_executions
            .with_label_values(&[query.labels.hash, database, EXECUTION_STATUS])
            .inc_by(query.durations_secs.len() as f64);

        for &(threshold, count) in query.slow {
            self.slow_queries
                .with_label_values(&[database, threshold])
                .inc_by(count as f64);
        }
        for &(scan_type, count) in query.scans {
            self.scan_types
                .with_label_values(&[scan_type, database])
                .inc_by(count as f64);
        }
        for &(join_type, count) in query.joins {
            self.join_types
                .with_label_values(&[join_type, database])
                .inc_by(count as f64);
        }

        let set = |gauge: &GaugeVec, value| gauge.with_label_values(&labels).set(value);
        set(&self.query_latency_cv, query.latency_cv);
        set(&self.query_total_time_share_pct, query.total_time_share_pct);
        set(&self.query_latency_p95_ms, query.latency_p95_ms);
        set(&self.query_latency_p99_ms, query.latency_p99_ms);
        set(&self.query_first_seen_seconds, query.first_seen_secs);
        set(&self.query_last_seen_seconds, query.last_seen_secs);
        if let Some(drift) = query.drift {
            set(&self.query_drift_score, drift.score);
            set(&self.query_drift_feature_id, drift.feature_id);
        }
    }

    fn set_exporter_up(&self, up: i64) {
        self.exporter_up.set(up);
    }

    fn add_logs_parsed(&self, log_path_pattern: &str, count: u64) {
        self.logs_parsed_total
            .with_label_values(&[log_path_pattern, "success"])
            .inc_by(count as f64);
    }

    fn increment_parse_errors(&self, log_path_pattern: &str, error_type: &str) {
        self.parse_errors_total
            .with_label_values(&[log_path_pattern, error_type])
            .inc();
    }

    fn record_export_duration(&self, operation: &str, duration_secs: f64) {
        self.export_duration
            .with_label_values(&[operation])
            .observe(duration_secs);
    }

    fn set_memory_usage(&self, bytes: i64) {
        self.memory_usage.set(bytes);
    }

    fn set_last_successful_parse(&self, timestamp: i64) {
        self.last_successful_parse.set(timestamp);
    }

    fn shutdown(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(all(test, feature = "prometheus"))]
mod cardinality_tests {
    use super::{MetricsBackend, PrometheusBackend};
    use crate::metrics::tests::sample_query;

    /// Collect all `normalized_query_hash` label values currently present in the
    /// gathered metric family named `metric_name`.
    fn query_hashes_in_family(backend: &PrometheusBackend, metric_name: &str) -> Vec<String> {
        let mut hashes = Vec::new();
        for family in backend.registry.gather() {
            if family.name() != metric_name {
                continue;
            }
            for metric in family.get_metric() {
                for pair in metric.get_label() {
                    if pair.name() == "normalized_query_hash" {
                        hashes.push(pair.value().to_string());
                    }
                }
            }
        }
        hashes
    }

    #[test]
    fn evicts_least_recently_used_query_hash_when_cap_exceeded() {
        // Cap of 2 distinct query hashes.
        let backend = PrometheusBackend::new("test", vec![1.0], 2).unwrap();

        // Record three distinct hashes in order: a, b, c. Once "c" arrives the
        // cap is exceeded and the LRU hash ("a") must be evicted.
        backend.record_query(&sample_query("a"));
        backend.record_query(&sample_query("b"));
        backend.record_query(&sample_query("c"));

        let mut hashes = query_hashes_in_family(&backend, "test_query_duration_seconds");
        hashes.sort();
        assert_eq!(
            hashes,
            vec!["b".to_string(), "c".to_string()],
            "only the two most-recent hashes should remain; 'a' should be evicted"
        );
    }

    #[test]
    fn eviction_removes_series_across_all_per_query_vecs() {
        let backend = PrometheusBackend::new("test", vec![1.0], 1).unwrap();

        // Populates every per-query metric for hash "a".
        backend.record_query(&sample_query("a"));

        // A second hash evicts "a" (cap is 1).
        backend.record_query(&sample_query("b"));

        let mut checked = 0;
        for family in backend.registry.gather() {
            let hashes = query_hashes_in_family(&backend, family.name());
            if !hashes.is_empty() {
                assert_eq!(hashes, ["b"], "{}", family.name());
                checked += 1;
            }
        }
        assert_eq!(checked, 11, "per-query metric families");
    }

    #[test]
    fn unlimited_cap_keeps_all_query_hashes() {
        // A cap of 0 disables eviction and preserves the unbounded behavior.
        let backend = PrometheusBackend::new("test", vec![1.0], 0).unwrap();
        for hash in ["a", "b", "c", "d"] {
            backend.record_query(&sample_query(hash));
        }
        let hashes = query_hashes_in_family(&backend, "test_query_duration_seconds");
        assert_eq!(hashes.len(), 4, "no hashes should be evicted when cap is 0");
    }

    #[test]
    fn touching_a_hash_refreshes_its_recency() {
        // The core LRU semantic: re-recording an existing hash must move it to
        // most-recently-used so a genuinely idle hash is evicted instead. With
        // cap 2: record a, b; touch a again; record c. LRU is now "b", so "b"
        // (not "a") must be evicted even though "a" was inserted first.
        let backend = PrometheusBackend::new("test", vec![1.0], 2).unwrap();
        backend.record_query(&sample_query("a"));
        backend.record_query(&sample_query("b"));
        backend.record_query(&sample_query("a")); // refresh "a"
        backend.record_query(&sample_query("c")); // evicts LRU = "b"

        let mut hashes = query_hashes_in_family(&backend, "test_query_duration_seconds");
        hashes.sort();
        assert_eq!(
            hashes,
            vec!["a".to_string(), "c".to_string()],
            "recently-touched 'a' must survive; idle 'b' must be evicted"
        );
    }

    #[test]
    fn evicted_hash_can_be_readmitted() {
        // Eviction is not permanent blacklisting: a churned-out hash that is
        // seen again is re-admitted as a fresh series (its counter restarts —
        // the documented trade-off of bounded cardinality). Cap 1: a, then b
        // evicts a, then a again evicts b and reappears.
        let backend = PrometheusBackend::new("test", vec![1.0], 1).unwrap();
        backend.record_query(&sample_query("a"));
        backend.record_query(&sample_query("b"));
        backend.record_query(&sample_query("a"));

        let hashes = query_hashes_in_family(&backend, "test_query_duration_seconds");
        assert_eq!(
            hashes,
            vec!["a".to_string()],
            "re-seen 'a' should be re-admitted and 'b' evicted"
        );
    }
}
