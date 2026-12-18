//! The `[postgres]` source: polls the pg_plansight extension's `plansight.metrics*`
//! views and serves them as Prometheus metrics.
//!
//! The extension already aggregates, so the values are absolute and are exposed
//! as they are by a custom collector at scrape time. Nothing is incremented
//! here, which is why an exporter restart does not reset a counter.

use crate::config::PostgresConfig;
use anyhow::{Context, Result};
use pg_plansight_core::checks::{Finding, Severity};
use prometheus::core::{Collector, Desc};
use prometheus::proto::{
    Bucket, Counter, Gauge, Histogram, LabelPair, Metric, MetricFamily, MetricType,
};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_postgres::{Client, Row};
use tracing::{error, info, warn};

const SERIES_SQL: &str = "\
    SELECT database, fingerprint, calls, total_seconds \
    FROM plansight.metrics \
    ORDER BY total_seconds DESC \
    LIMIT $1";

const BUCKETS_SQL: &str = "\
    WITH top AS ( \
        SELECT database, fingerprint FROM plansight.metrics \
        ORDER BY total_seconds DESC LIMIT $1 \
    ) \
    SELECT b.database, b.fingerprint, b.le, b.count \
    FROM plansight.metrics_latency_buckets b \
    JOIN top USING (database, fingerprint) \
    ORDER BY b.database, b.fingerprint, b.le";

const RECENT_SQL: &str = "\
    WITH top AS ( \
        SELECT database, fingerprint FROM plansight.metrics \
        ORDER BY total_seconds DESC LIMIT $1 \
    ) \
    SELECT r.database, r.fingerprint, r.calls_per_second, r.p95_le_seconds, r.p99_le_seconds \
    FROM plansight.metrics_recent r \
    JOIN top USING (database, fingerprint)";

const CAPTURE_SQL: &str = "\
    SELECT captured_total, dropped_total, ring_pending FROM plansight.metrics_capture";

#[derive(Debug, Clone, Default)]
struct Series {
    database: String,
    hash: String,
    calls: i64,
    total_seconds: f64,
    /// `(le, cumulative count)`; empty for rows captured before 0.2.0.
    buckets: Vec<(f64, i64)>,
    recent: Option<Recent>,
}

#[derive(Debug, Clone)]
struct Recent {
    calls_per_second: f64,
    p95_le_seconds: f64,
    p99_le_seconds: f64,
}

#[derive(Debug, Clone, Default)]
struct Capture {
    captured_total: i64,
    dropped_total: i64,
    ring_pending: i64,
}

#[derive(Debug, Clone, Default)]
struct Snapshot {
    up: bool,
    polled_at_seconds: f64,
    series: Vec<Series>,
    capture: Option<Capture>,
}

pub struct PostgresSource;

impl PostgresSource {
    /// Register the collector on `registry` and start polling. The task lives
    /// until the process exits.
    pub fn spawn(
        config: PostgresConfig,
        namespace: &str,
        registry: &prometheus::Registry,
    ) -> Result<tokio::task::JoinHandle<()>> {
        let interval = crate::config::parse_duration(&config.poll_interval)
            .context("invalid postgres.poll_interval")?;
        let state = Arc::new(RwLock::new(Snapshot::default()));
        registry
            .register(Box::new(ExtensionCollector {
                namespace: namespace.to_string(),
                state: state.clone(),
            }))
            .context("registering the pg_plansight extension collector")?;

        Ok(tokio::spawn(async move {
            poll_loop(config, interval, state).await;
        }))
    }
}

async fn poll_loop(config: PostgresConfig, interval: Duration, state: Arc<RwLock<Snapshot>>) {
    // A hung server or a half-open connection must not leave the loop stuck with
    // the last values still served as live.
    let timeout = interval.max(Duration::from_secs(10));
    let mut client: Option<Client> = None;
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        if client.as_ref().is_none_or(Client::is_closed) {
            client = match tokio::time::timeout(timeout, connect(&config.dsn)).await {
                Ok(Ok(connected)) => {
                    info!("Connected to PostgreSQL for the pg_plansight extension source");
                    Some(connected)
                }
                Ok(Err(e)) => {
                    warn!("pg_plansight extension source: {e:#}");
                    mark_down(&state);
                    continue;
                }
                Err(_) => {
                    warn!("pg_plansight extension source: connecting timed out");
                    mark_down(&state);
                    continue;
                }
            };
        }
        let Some(connected) = client.as_ref() else {
            continue;
        };
        match tokio::time::timeout(timeout, fetch(connected, config.max_series)).await {
            Ok(Ok(snapshot)) => {
                *state.write().unwrap_or_else(|e| e.into_inner()) = snapshot;
            }
            Ok(Err(e)) => {
                error!("pg_plansight extension source: poll failed: {e:#}");
                mark_down(&state);
                client = None;
            }
            Err(_) => {
                error!("pg_plansight extension source: poll timed out");
                mark_down(&state);
                client = None;
            }
        }
    }
}

/// Report the source as down and drop the last values, so a dead database does not
/// keep serving stale counters and rates as if they were live.
fn mark_down(state: &RwLock<Snapshot>) {
    *state.write().unwrap_or_else(|e| e.into_inner()) = Snapshot::default();
}

async fn connect(dsn: &str) -> Result<Client> {
    let config = connection_config(dsn)?;
    if socket_only(&config) || config.get_ssl_mode() == tokio_postgres::config::SslMode::Disable {
        // tokio-postgres builds the TLS connector for every host before it looks
        // at sslmode, and rustls rejects the empty server name of a socket.
        let (client, connection) = config
            .connect(tokio_postgres::NoTls)
            .await
            .context("cannot connect to PostgreSQL")?;
        tokio::spawn(async move { report_connection_end(connection.await) });
        return Ok(client);
    }
    // Under SslMode::Prefer, tokio-postgres itself falls back to plaintext when
    // the server replies 'N' to SSLRequest. We deliberately do NOT retry with
    // NoTls when TLS handshake/certificate verification or authentication fails,
    // as that would downgrade MITM/cert failures or retransmit passwords in
    // cleartext. Operators wanting unencrypted TCP can set sslmode=disable.
    let (client, connection) = config
        .connect(tls_connector()?)
        .await
        .context("cannot connect to PostgreSQL")?;
    tokio::spawn(async move { report_connection_end(connection.await) });
    Ok(client)
}

fn report_connection_end(result: Result<(), tokio_postgres::Error>) {
    if let Err(e) = result {
        warn!("pg_plansight extension source: connection ended: {e}");
    }
}

fn socket_only(config: &tokio_postgres::Config) -> bool {
    use tokio_postgres::config::Host;
    !config.get_hosts().is_empty()
        && config
            .get_hosts()
            .iter()
            .all(|host| matches!(host, Host::Unix(_)))
}

fn connection_config(dsn: &str) -> Result<tokio_postgres::Config> {
    dsn.parse().context("invalid postgres.dsn")
}

fn tls_connector() -> Result<tokio_postgres_rustls::MakeRustlsConnect> {
    let native = rustls_native_certs::load_native_certs();
    let mut roots = rustls::RootCertStore::empty();
    for certificate in native.certs {
        // A malformed system certificate must not stop the connection.
        let _ = roots.add(certificate);
    }
    if roots.is_empty() && !native.errors.is_empty() {
        let msgs: Vec<String> = native.errors.iter().map(|e| e.to_string()).collect();
        anyhow::bail!(
            "failed to load system root certificates for TLS: {}",
            msgs.join("; ")
        );
    } else if !native.errors.is_empty() {
        warn!(
            count = native.errors.len(),
            "Some system root certificates could not be loaded; continuing with {} loaded roots",
            roots.len()
        );
    }
    // rustls 0.23.48 deprecates the ring provider because ring has no
    // post-quantum key exchange. We keep ring on purpose (see the rustls entry
    // in crates/exporter/Cargo.toml). Moving to aws-lc-rs is a separate change.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .context("selecting TLS protocol versions")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(tls))
}

async fn fetch(client: &Client, max_series: usize) -> Result<Snapshot> {
    let limit: i64 = if max_series == 0 {
        i64::MAX
    } else {
        i64::try_from(max_series).unwrap_or(i64::MAX)
    };
    // One snapshot, so buckets never run ahead of the counters they belong to.
    client
        .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .context("starting the snapshot")?;
    let snapshot = fetch_in_transaction(client, limit).await;
    let _ = client.batch_execute("ROLLBACK").await;
    snapshot
}

async fn fetch_in_transaction(client: &Client, limit: i64) -> Result<Snapshot> {
    let series_rows = client
        .query(SERIES_SQL, &[&limit])
        .await
        .context("reading plansight.metrics")?;
    let mut series: Vec<Series> = series_rows
        .iter()
        .map(series_from_row)
        .collect::<Result<Vec<_>>>()
        .context("decoding plansight.metrics row")?;

    let mut buckets: HashMap<(String, String), Vec<(f64, i64)>> = HashMap::new();
    for row in client
        .query(BUCKETS_SQL, &[&limit])
        .await
        .context("reading plansight.metrics_latency_buckets")?
    {
        let db: String = row.try_get(0).context("decoding bucket database")?;
        let fp: String = row.try_get(1).context("decoding bucket fingerprint")?;
        let le: f64 = row.try_get(2).context("decoding bucket le")?;
        let count: i64 = row.try_get(3).context("decoding bucket count")?;
        buckets.entry((db, fp)).or_default().push((le, count));
    }
    for entry in &mut series {
        if let Some(found) = buckets.remove(&(entry.database.clone(), entry.hash.clone())) {
            entry.buckets = found;
        }
    }

    let mut recent: HashMap<(String, String), Recent> = HashMap::new();
    for row in client
        .query(RECENT_SQL, &[&limit])
        .await
        .context("reading plansight.metrics_recent")?
    {
        let db: String = row.try_get(0).context("decoding recent database")?;
        let fp: String = row.try_get(1).context("decoding recent fingerprint")?;
        let calls_per_second: f64 = row.try_get(2).context("decoding calls_per_second")?;
        let p95_le_seconds: f64 = row
            .try_get::<_, Option<f64>>(3)
            .context("decoding p95_le_seconds")?
            .unwrap_or(0.0);
        let p99_le_seconds: f64 = row
            .try_get::<_, Option<f64>>(4)
            .context("decoding p99_le_seconds")?
            .unwrap_or(0.0);
        recent.insert(
            (db, fp),
            Recent {
                calls_per_second,
                p95_le_seconds,
                p99_le_seconds,
            },
        );
    }
    for entry in &mut series {
        entry.recent = recent.remove(&(entry.database.clone(), entry.hash.clone()));
    }

    let capture = match client
        .query_opt(CAPTURE_SQL, &[])
        .await
        .context("reading plansight.metrics_capture")?
    {
        Some(row) => Some(Capture {
            captured_total: row.try_get(0).context("decoding captured_total")?,
            dropped_total: row.try_get(1).context("decoding dropped_total")?,
            ring_pending: row.try_get(2).context("decoding ring_pending")?,
        }),
        None => None,
    };

    Ok(Snapshot {
        up: true,
        polled_at_seconds: now_seconds(),
        series,
        capture,
    })
}

fn series_from_row(row: &Row) -> Result<Series> {
    Ok(Series {
        database: row.try_get(0)?,
        hash: row.try_get(1)?,
        calls: row.try_get(2)?,
        total_seconds: row.try_get(3)?,
        buckets: Vec::new(),
        recent: None,
    })
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// Timeout for the one-shot `check-config --check-db` probe.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Connect once and report what `plansight_check()` finds, for `check-config --check-db`.
/// A connection failure or timeout is an error; the extension's own findings are
/// capped at a warning, since the exporter can still run against a misconfigured server.
pub async fn check(config: &PostgresConfig) -> Vec<Finding> {
    match tokio::time::timeout(CHECK_TIMEOUT, check_inner(config)).await {
        Ok(findings) => findings,
        Err(_) => vec![Finding::new(
            Severity::Error,
            "postgres.timeout",
            "postgres",
            format!(
                "timed out after {}s connecting to PostgreSQL or running plansight_check()",
                CHECK_TIMEOUT.as_secs()
            ),
        )],
    }
}

async fn check_inner(config: &PostgresConfig) -> Vec<Finding> {
    let client = match connect(&config.dsn).await {
        Ok(client) => client,
        Err(e) => {
            return vec![Finding::new(
                Severity::Error,
                "postgres.connect",
                "postgres",
                format!("{e:#}"),
            )];
        }
    };
    let rows = match client
        .query(
            "SELECT severity, code, category, message FROM plansight_check()",
            &[],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            return vec![Finding::new(
                Severity::Error,
                "postgres.no_extension",
                "postgres",
                format!(
                    "plansight_check() failed ({e}); is the pg_plansight extension 0.2.0 installed in this database?"
                ),
            )];
        }
    };
    rows.iter()
        .filter_map(|row| {
            let severity: String = row.try_get(0).ok()?;
            let code: String = row.try_get(1).ok()?;
            let category: String = row.try_get(2).ok()?;
            let message: String = row.try_get(3).ok()?;
            let severity = match severity.as_str() {
                "ok" => return None,
                "info" => Severity::Info,
                _ => Severity::Warn,
            };
            Some(Finding::new(
                severity,
                "postgres.extension_check",
                "postgres",
                format!("pg_plansight {code} ({category}): {message}"),
            ))
        })
        .collect()
}

struct ExtensionCollector {
    namespace: String,
    state: Arc<RwLock<Snapshot>>,
}

impl std::fmt::Debug for ExtensionCollector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionCollector")
            .field("namespace", &self.namespace)
            .finish_non_exhaustive()
    }
}

impl Collector for ExtensionCollector {
    // Unchecked collector: the families are built per scrape.
    fn desc(&self) -> Vec<&Desc> {
        Vec::new()
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let snapshot = self.state.read().unwrap_or_else(|e| e.into_inner()).clone();
        families(&self.namespace, &snapshot)
    }
}

fn label(name: &str, value: &str) -> LabelPair {
    let mut pair = LabelPair::default();
    pair.set_name(name.to_string());
    pair.set_value(value.to_string());
    pair
}

fn series_labels(series: &Series) -> Vec<LabelPair> {
    vec![
        label("database", &series.database),
        label("normalized_query_hash", &series.hash),
    ]
}

fn family(
    namespace: &str,
    name: &str,
    help: &str,
    kind: MetricType,
    metrics: Vec<Metric>,
) -> MetricFamily {
    let mut family = MetricFamily::default();
    family.set_name(format!("{namespace}_ext_{name}"));
    family.set_help(help.to_string());
    family.set_field_type(kind);
    family.set_metric(metrics);
    family
}

fn gauge_metric(labels: Vec<LabelPair>, value: f64) -> Metric {
    let mut gauge = Gauge::default();
    gauge.set_value(value);
    let mut metric = Metric::default();
    metric.set_label(labels);
    metric.set_gauge(gauge);
    metric
}

fn counter_metric(labels: Vec<LabelPair>, value: f64) -> Metric {
    let mut counter = Counter::default();
    counter.set_value(value);
    let mut metric = Metric::default();
    metric.set_label(labels);
    metric.set_counter(counter);
    metric
}

fn histogram_metric(series: &Series) -> Metric {
    let mut histogram = Histogram::default();
    histogram.set_sample_count(series.calls.max(0) as u64);
    histogram.set_sample_sum(series.total_seconds);
    let buckets = series
        .buckets
        .iter()
        .filter(|(le, _)| le.is_finite())
        .map(|(le, count)| {
            let mut bucket = Bucket::default();
            bucket.set_upper_bound(*le);
            bucket.set_cumulative_count((*count).max(0) as u64);
            bucket
        })
        .collect();
    histogram.set_bucket(buckets);
    let mut metric = Metric::default();
    metric.set_label(series_labels(series));
    metric.set_histogram(histogram);
    metric
}

fn families(namespace: &str, snapshot: &Snapshot) -> Vec<MetricFamily> {
    let mut out = vec![
        family(
            namespace,
            "up",
            "1 if the last poll of the pg_plansight extension succeeded.",
            MetricType::GAUGE,
            vec![gauge_metric(
                Vec::new(),
                if snapshot.up { 1.0 } else { 0.0 },
            )],
        ),
        family(
            namespace,
            "last_poll_timestamp_seconds",
            "Unix time of the last successful poll of the pg_plansight extension.",
            MetricType::GAUGE,
            vec![gauge_metric(Vec::new(), snapshot.polled_at_seconds)],
        ),
    ];

    if !snapshot.series.is_empty() {
        out.push(family(
            namespace,
            "query_executions_total",
            "Captured executions per query and database, as counted by the extension.",
            MetricType::COUNTER,
            snapshot
                .series
                .iter()
                .map(|s| counter_metric(series_labels(s), s.calls as f64))
                .collect(),
        ));
        out.push(family(
            namespace,
            "query_duration_seconds",
            "Execution time per query and database, from the extension's cumulative buckets.",
            MetricType::HISTOGRAM,
            snapshot
                .series
                .iter()
                .filter(|s| !s.buckets.is_empty())
                .map(histogram_metric)
                .collect(),
        ));
        let recent: Vec<_> = snapshot
            .series
            .iter()
            .filter_map(|s| s.recent.as_ref().map(|r| (s, r)))
            .collect();
        if !recent.is_empty() {
            out.push(family(
                namespace,
                "query_recent_calls_per_second",
                "Executions per second over the extension's recent window.",
                MetricType::GAUGE,
                recent
                    .iter()
                    .map(|(s, r)| gauge_metric(series_labels(s), r.calls_per_second))
                    .collect(),
            ));
            for (name, pick) in [
                (
                    "query_recent_p95_seconds",
                    (|r: &Recent| r.p95_le_seconds) as fn(&Recent) -> f64,
                ),
                ("query_recent_p99_seconds", |r: &Recent| r.p99_le_seconds),
            ] {
                out.push(family(
                    namespace,
                    name,
                    "Upper bound of the latency bucket holding the percentile over the recent window.",
                    MetricType::GAUGE,
                    recent
                        .iter()
                        .map(|(s, r)| gauge_metric(series_labels(s), pick(r)))
                        .collect(),
                ));
            }
        }
    }

    if let Some(capture) = &snapshot.capture {
        out.push(family(
            namespace,
            "capture_captured_total",
            "Executions the extension captured.",
            MetricType::COUNTER,
            vec![counter_metric(Vec::new(), capture.captured_total as f64)],
        ));
        out.push(family(
            namespace,
            "capture_dropped_total",
            "Executions the extension dropped because its ring was full.",
            MetricType::COUNTER,
            vec![counter_metric(Vec::new(), capture.dropped_total as f64)],
        ));
        out.push(family(
            namespace,
            "capture_ring_pending",
            "Captures waiting in the extension's ring for the background worker.",
            MetricType::GAUGE,
            vec![gauge_metric(Vec::new(), capture.ring_pending as f64)],
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(hash: &str, database: &str) -> Series {
        Series {
            database: database.to_string(),
            hash: hash.to_string(),
            calls: 7,
            total_seconds: 0.35,
            buckets: vec![(0.001, 0), (0.01, 2), (0.1, 7), (f64::INFINITY, 7)],
            recent: Some(Recent {
                calls_per_second: 0.5,
                p95_le_seconds: 0.1,
                p99_le_seconds: 0.1,
            }),
        }
    }

    fn names(families: &[MetricFamily]) -> Vec<String> {
        families.iter().map(|f| f.name().to_string()).collect()
    }

    #[test]
    fn a_down_source_exports_only_up_and_the_last_poll_time() {
        let out = families("pg_plansight", &Snapshot::default());
        assert_eq!(
            names(&out),
            [
                "pg_plansight_ext_up",
                "pg_plansight_ext_last_poll_timestamp_seconds"
            ]
        );
        assert_eq!(out[0].get_metric()[0].get_gauge().value(), 0.0);
    }

    #[test]
    fn series_carry_database_and_hash_labels_and_a_consistent_histogram() {
        let snapshot = Snapshot {
            up: true,
            polled_at_seconds: 1.0,
            series: vec![series("abc", "shop"), series("abc", "crm")],
            capture: Some(Capture {
                captured_total: 14,
                dropped_total: 1,
                ring_pending: 0,
            }),
        };
        let out = families("pg_plansight", &snapshot);
        let executions = out
            .iter()
            .find(|f| f.name() == "pg_plansight_ext_query_executions_total")
            .unwrap();
        assert_eq!(executions.get_metric().len(), 2);
        let labels: Vec<_> = executions.get_metric()[0]
            .get_label()
            .iter()
            .map(|l| (l.name().to_string(), l.value().to_string()))
            .collect();
        assert_eq!(
            labels,
            [
                ("database".to_string(), "shop".to_string()),
                ("normalized_query_hash".to_string(), "abc".to_string())
            ]
        );

        let histogram = out
            .iter()
            .find(|f| f.name() == "pg_plansight_ext_query_duration_seconds")
            .unwrap()
            .get_metric()[0]
            .get_histogram();
        assert_eq!(histogram.get_sample_count(), 7);
        let counts: Vec<u64> = histogram
            .get_bucket()
            .iter()
            .map(|b| b.cumulative_count())
            .collect();
        assert!(
            counts.windows(2).all(|w| w[0] <= w[1]),
            "buckets must be cumulative"
        );
        assert_eq!(histogram.get_bucket().len(), 3, "+Inf is implicit");
        assert!(names(&out).contains(&"pg_plansight_ext_capture_dropped_total".to_string()));
    }

    #[test]
    fn rows_without_buckets_still_export_a_counter_but_no_histogram() {
        let mut legacy = series("old", "shop");
        legacy.buckets.clear();
        let snapshot = Snapshot {
            up: true,
            series: vec![legacy],
            ..Snapshot::default()
        };
        let out = families("ns", &snapshot);
        let histogram = out
            .iter()
            .find(|f| f.name() == "ns_ext_query_duration_seconds")
            .unwrap();
        assert!(histogram.get_metric().is_empty());
        assert!(names(&out).contains(&"ns_ext_query_executions_total".to_string()));
    }

    #[test]
    fn only_socket_only_dsns_skip_tls() {
        let socket = connection_config("host=/var/run/postgresql user=monitor").unwrap();
        assert!(socket_only(&socket));
        let tcp = connection_config("host=db.example user=monitor").unwrap();
        assert!(!socket_only(&tcp));
        let mixed = connection_config("host=/var/run/postgresql,db.example").unwrap();
        assert!(!socket_only(&mixed));
        let none = connection_config("user=monitor").unwrap();
        assert!(!socket_only(&none));
    }

    #[test]
    fn the_collector_registers_and_gathers() {
        let registry = prometheus::Registry::new();
        let state = Arc::new(RwLock::new(Snapshot {
            up: true,
            series: vec![series("abc", "shop")],
            ..Snapshot::default()
        }));
        registry
            .register(Box::new(ExtensionCollector {
                namespace: "t".to_string(),
                state,
            }))
            .unwrap();
        let gathered = registry.gather();
        assert!(
            gathered
                .iter()
                .any(|f| f.name() == "t_ext_query_duration_seconds")
        );
    }
}
