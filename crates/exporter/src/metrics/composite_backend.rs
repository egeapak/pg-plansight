use super::traits::{MetricsBackend, QueryMetrics};
use anyhow::Result;
use std::sync::Arc;

/// Composite backend that forwards metrics to multiple backends simultaneously
pub struct CompositeBackend {
    backends: Vec<Arc<dyn MetricsBackend>>,
}

impl CompositeBackend {
    pub fn new(backends: Vec<Arc<dyn MetricsBackend>>) -> Self {
        Self { backends }
    }

    pub fn backends(&self) -> &[Arc<dyn MetricsBackend>] {
        &self.backends
    }
}

impl MetricsBackend for CompositeBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn record_query(&self, query: &QueryMetrics<'_>) {
        for backend in &self.backends {
            backend.record_query(query);
        }
    }

    fn set_exporter_up(&self, up: i64) {
        for backend in &self.backends {
            backend.set_exporter_up(up);
        }
    }

    fn add_logs_parsed(&self, log_path_pattern: &str, count: u64) {
        for backend in &self.backends {
            backend.add_logs_parsed(log_path_pattern, count);
        }
    }

    fn increment_parse_errors(&self, log_path_pattern: &str, error_type: &str) {
        for backend in &self.backends {
            backend.increment_parse_errors(log_path_pattern, error_type);
        }
    }

    fn record_export_duration(&self, operation: &str, duration_secs: f64) {
        for backend in &self.backends {
            backend.record_export_duration(operation, duration_secs);
        }
    }

    fn set_memory_usage(&self, bytes: i64) {
        for backend in &self.backends {
            backend.set_memory_usage(bytes);
        }
    }

    fn set_last_successful_parse(&self, timestamp: i64) {
        for backend in &self.backends {
            backend.set_last_successful_parse(timestamp);
        }
    }

    fn shutdown(&self) -> Result<()> {
        // Shut down every backend, then report the first failure.
        let mut result = Ok(());
        for backend in &self.backends {
            result = result.and(backend.shutdown());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::tests::sample_query;

    /// The trait methods do nothing by default, so a method that the composite
    /// does not forward would lose a metric without a compile error.
    #[cfg(feature = "prometheus")]
    #[test]
    fn every_metric_reaches_every_backend() {
        use crate::metrics::PrometheusBackend;
        use crate::metrics::tests::record_everything;

        let new_backend = || Arc::new(PrometheusBackend::new("test", vec![1.0], 0).unwrap());
        let direct = new_backend();
        record_everything(direct.as_ref());

        let forwarded = [new_backend(), new_backend()];
        let composite =
            CompositeBackend::new(forwarded.iter().map(|b| b.clone() as Arc<_>).collect());
        record_everything(&composite);

        for backend in forwarded {
            assert_eq!(backend.registry.gather(), direct.registry.gather());
        }
    }

    /// One-shot commands mark logs as read when `shutdown` returns `Ok`.
    #[test]
    fn shutdown_reaches_every_backend_and_reports_a_failure() {
        use std::sync::atomic::{AtomicU32, Ordering};

        struct Flush {
            delivered: bool,
            calls: AtomicU32,
        }
        impl MetricsBackend for Flush {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            fn shutdown(&self) -> Result<()> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                anyhow::ensure!(self.delivered, "not delivered");
                Ok(())
            }
        }

        for delivered in [[true, true], [true, false], [false, true]] {
            let backends = delivered.map(|delivered| {
                Arc::new(Flush {
                    delivered,
                    calls: AtomicU32::new(0),
                })
            });
            let composite =
                CompositeBackend::new(backends.iter().map(|b| b.clone() as Arc<_>).collect());
            assert_eq!(composite.shutdown().is_ok(), delivered == [true, true]);
            for backend in &backends {
                assert_eq!(backend.calls.load(Ordering::Relaxed), 1);
            }
        }
    }

    #[test]
    fn test_composite_backend_empty() {
        let composite = CompositeBackend::new(vec![]);

        // Should not panic with empty backends
        composite.record_query(&sample_query("hash"));
        composite.set_exporter_up(1);
    }
}
