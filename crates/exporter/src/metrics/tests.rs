use super::*;

/// One group with a value for every per-query metric.
pub(crate) fn sample_query(hash: &str) -> QueryMetrics<'_> {
    QueryMetrics {
        labels: QueryLabels {
            hash,
            database: "testdb",
        },
        durations_secs: &[0.5, 5.5],
        plan_cost: 150.0,
        slow: &[("5s", 1)],
        scans: &[("seq_scan", 4), ("index_scan", 2)],
        joins: &[("hash_join", 2)],
        latency_cv: 0.5,
        total_time_share_pct: 25.0,
        latency_p95_ms: 12.0,
        latency_p99_ms: 30.0,
        first_seen_secs: 1_700_000_000.0,
        last_seen_secs: 1_700_100_000.0,
        drift: Some(DriftMetrics {
            score: 0.72,
            feature_id: 8.0,
        }),
    }
}

/// Call every recording method of the trait.
pub(crate) fn record_everything(backend: &dyn MetricsBackend) {
    backend.record_query(&sample_query("hash123"));
    backend.set_exporter_up(0);
    backend.add_logs_parsed("/var/log/*.log", 3);
    backend.increment_parse_errors("/var/log/*.log", "parse_error");
    backend.record_export_duration("collect", 1.5);
    backend.set_memory_usage(1024);
    backend.set_last_successful_parse(1_699_300_000);
}

#[cfg(feature = "prometheus")]
mod prometheus_backend {
    use super::*;
    use prometheus::proto::MetricType;

    /// `name{label="value",...} = value` of every series, sorted. A histogram
    /// shows its count and sum.
    fn series(backend: &PrometheusBackend) -> Vec<String> {
        let mut out = Vec::new();
        for family in backend.registry.gather() {
            for metric in family.get_metric() {
                let labels: Vec<String> = metric
                    .get_label()
                    .iter()
                    .map(|l| format!("{}={}", l.name(), l.value()))
                    .collect();
                let value = match family.get_field_type() {
                    MetricType::COUNTER => metric.get_counter().value().to_string(),
                    MetricType::GAUGE => metric.get_gauge().value().to_string(),
                    _ => {
                        let histogram = metric.get_histogram();
                        format!(
                            "{}/{}",
                            histogram.get_sample_count(),
                            histogram.get_sample_sum()
                        )
                    }
                };
                out.push(format!("{}{{{}}} {value}", family.name(), labels.join(",")));
            }
        }
        out.sort();
        out
    }

    /// Metric names, labels and values are an interface: dashboards and alerts
    /// use them.
    #[test]
    fn records_every_series_with_its_labels() {
        let backend = PrometheusBackend::new("t", vec![1.0], 0).unwrap();
        record_everything(&backend);
        assert_eq!(
            series(&backend),
            [
                "t_export_duration_seconds{operation=collect} 1/1.5",
                "t_exporter_up{} 0",
                "t_last_successful_parse_timestamp{} 1699300000",
                "t_logs_parsed_total{log_path_pattern=/var/log/*.log,status=success} 3",
                "t_memory_usage_bytes{} 1024",
                "t_parse_errors_total{error_type=parse_error,log_path_pattern=/var/log/*.log} 1",
                "t_query_drift_feature_id{database=testdb,normalized_query_hash=hash123} 8",
                "t_query_drift_score{database=testdb,normalized_query_hash=hash123} 0.72",
                "t_query_duration_seconds{database=testdb,normalized_query_hash=hash123} 2/6",
                "t_query_executions_total{database=testdb,normalized_query_hash=hash123,status=success} 2",
                "t_query_first_seen_seconds{database=testdb,normalized_query_hash=hash123} 1700000000",
                "t_query_join_types_total{database=testdb,join_type=hash_join} 2",
                "t_query_last_seen_seconds{database=testdb,normalized_query_hash=hash123} 1700100000",
                "t_query_latency_cv{database=testdb,normalized_query_hash=hash123} 0.5",
                "t_query_latency_p95_ms{database=testdb,normalized_query_hash=hash123} 12",
                "t_query_latency_p99_ms{database=testdb,normalized_query_hash=hash123} 30",
                "t_query_plan_cost{database=testdb,normalized_query_hash=hash123} 2/300",
                "t_query_scan_types_total{database=testdb,scan_type=index_scan} 2",
                "t_query_scan_types_total{database=testdb,scan_type=seq_scan} 4",
                "t_query_total_time_share_pct{database=testdb,normalized_query_hash=hash123} 25",
                "t_slow_queries_total{database=testdb,threshold=5s} 1",
            ]
        );
    }

    #[test]
    fn a_group_without_drift_has_no_drift_series() {
        let backend = PrometheusBackend::new("t", vec![1.0], 0).unwrap();
        backend.record_query(&QueryMetrics {
            drift: None,
            ..sample_query("h")
        });
        assert!(!series(&backend).iter().any(|s| s.contains("drift")));
    }

    #[test]
    fn helpers_record_memory_and_the_last_parse() {
        let backend = PrometheusBackend::new("t", vec![1.0], 0).unwrap();
        update_memory_usage(&backend);
        record_successful_parse(&backend);
        assert!(!series(&backend).contains(&"t_last_successful_parse_timestamp{} 0".to_string()));
    }

    #[test]
    fn factory_builds_a_backend_that_downcasts() {
        let backend = create_metrics_backend(MetricsBackendType::Prometheus {
            namespace: "t".to_string(),
            histogram_buckets: vec![1.0],
            max_query_cardinality: 0,
        })
        .unwrap();
        // The daemon finds the registry to serve this way.
        assert!(
            backend
                .as_any()
                .downcast_ref::<PrometheusBackend>()
                .is_some()
        );
    }
}

#[cfg(feature = "opentelemetry")]
mod opentelemetry_backend {
    use super::*;
    use opentelemetry_sdk::error::OTelSdkResult;
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, Metric, MetricData, ResourceMetrics,
    };
    use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
    use opentelemetry_sdk::metrics::{SdkMeterProvider, Temporality};
    use std::sync::{Arc, Mutex};

    /// Keeps `name{label=value,...} value` of every exported point.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<String>>>);

    impl PushMetricExporter for Captured {
        async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
            let mut points = self.0.lock().unwrap();
            for metric in metrics.scope_metrics().flat_map(|scope| scope.metrics()) {
                match metric.data() {
                    AggregatedMetrics::F64(data) => capture(metric, data, &mut points),
                    AggregatedMetrics::U64(data) => capture(metric, data, &mut points),
                    AggregatedMetrics::I64(data) => capture(metric, data, &mut points),
                }
            }
            points.sort();
            Ok(())
        }
        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }
        fn shutdown_with_timeout(&self, _timeout: std::time::Duration) -> OTelSdkResult {
            Ok(())
        }
        fn temporality(&self) -> Temporality {
            Temporality::Cumulative
        }
    }

    fn capture<T: Copy + std::fmt::Display>(
        metric: &Metric,
        data: &MetricData<T>,
        out: &mut Vec<String>,
    ) {
        let mut point = |labels: Vec<&opentelemetry::KeyValue>, value: String| {
            let mut labels: Vec<String> = labels
                .iter()
                .map(|kv| format!("{}={}", kv.key, kv.value))
                .collect();
            labels.sort();
            out.push(format!("{}{{{}}} {value}", metric.name(), labels.join(",")));
        };
        match data {
            MetricData::Gauge(gauge) => gauge
                .data_points()
                .for_each(|p| point(p.attributes().collect(), p.value().to_string())),
            MetricData::Sum(sum) => sum
                .data_points()
                .for_each(|p| point(p.attributes().collect(), p.value().to_string())),
            MetricData::Histogram(histogram) => histogram.data_points().for_each(|p| {
                point(
                    p.attributes().collect(),
                    format!("{}/{}", p.count(), p.sum()),
                )
            }),
            MetricData::ExponentialHistogram(_) => unreachable!("not configured"),
        }
    }

    #[test]
    fn exports_every_series_with_its_labels() {
        let captured = Captured::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(captured.clone())
            .build();
        let backend = OpenTelemetryBackend::new(provider, "t").unwrap();
        record_everything(&backend);
        backend.shutdown().unwrap();

        assert_eq!(
            *captured.0.lock().unwrap(),
            [
                "t.exporter.export_duration_seconds{operation=collect} 1/1.5",
                "t.exporter.last_successful_parse_timestamp{} 1699300000",
                "t.exporter.logs_parsed_total{log_path_pattern=/var/log/*.log,status=success} 3",
                "t.exporter.memory_usage_bytes{} 1024",
                "t.exporter.parse_errors_total{error_type=parse_error,log_path_pattern=/var/log/*.log} 1",
                "t.exporter.up{} 0",
                "t.plan.join_types_total{database=testdb,join_type=hash_join} 2",
                "t.plan.scan_types_total{database=testdb,scan_type=index_scan} 2",
                "t.plan.scan_types_total{database=testdb,scan_type=seq_scan} 4",
                "t.query.drift_feature_id{database=testdb,normalized_query_hash=hash123} 8",
                "t.query.drift_score{database=testdb,normalized_query_hash=hash123} 0.72",
                "t.query.duration_seconds{database=testdb,normalized_query_hash=hash123} 2/6",
                "t.query.executions_total{database=testdb,normalized_query_hash=hash123,status=success} 2",
                "t.query.first_seen_seconds{database=testdb,normalized_query_hash=hash123} 1700000000",
                "t.query.last_seen_seconds{database=testdb,normalized_query_hash=hash123} 1700100000",
                "t.query.latency_cv{database=testdb,normalized_query_hash=hash123} 0.5",
                "t.query.latency_p95_ms{database=testdb,normalized_query_hash=hash123} 12",
                "t.query.latency_p99_ms{database=testdb,normalized_query_hash=hash123} 30",
                "t.query.plan_cost{database=testdb,normalized_query_hash=hash123} 2/300",
                "t.query.slow_queries_total{database=testdb,threshold=5s} 1",
                "t.query.total_time_share_pct{database=testdb,normalized_query_hash=hash123} 25",
            ]
        );
    }
}
mod one_shot_export {
    use crate::config::Config;
    use crate::metrics::ensure_one_shot_export;

    fn check(backends: &[&str]) -> anyhow::Result<()> {
        let mut metrics = Config::default().metrics;
        metrics.backends = backends.iter().map(|b| b.to_string()).collect();
        ensure_one_shot_export(&metrics, "process")
    }

    #[test]
    fn prometheus_alone_is_refused() {
        let err = check(&["prometheus"]).unwrap_err().to_string();
        assert!(err.contains("log_parsing.log_paths"), "{err}");
    }

    #[test]
    fn a_push_backend_is_accepted() {
        check(&["opentelemetry"]).unwrap();
        check(&["prometheus", "opentelemetry"]).unwrap();
    }
}
