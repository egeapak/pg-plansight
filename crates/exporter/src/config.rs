use anyhow::Context;
use pg_plansight_core::{LogFormat, LogLinePrefix};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub log_parsing: LogParsingConfig,
    pub metrics: MetricsConfig,
    pub state: StateConfig,
    pub filters: Option<FiltersConfig>,
    /// Read metrics from the pg_plansight extension's views instead of (or next
    /// to) parsing logs.
    #[serde(default)]
    pub postgres: Option<PostgresConfig>,
    /// Online multivariate drift detector settings.
    #[serde(default)]
    pub drift: DriftSettings,
    /// Accepted and ignored.
    ///
    /// The pushgateway integration was never wired up: `PushgatewayClient` was
    /// only ever constructed by its own unit test, so setting this did nothing
    /// — and because `url`/`job_name` had no defaults, a *partial* section was
    /// a hard startup failure on a feature that was a no-op even when complete.
    /// Kept as an untyped value for one release so an existing config still
    /// starts (and warns) rather than failing once unknown keys are rejected.
    #[serde(default, skip_serializing)]
    pub pushgateway: Option<toml::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "default_bind_address")]
    pub bind_address: String,
    #[serde(default = "default_metrics_path")]
    pub metrics_path: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogParsingConfig {
    pub log_paths: Vec<String>,
    #[serde(default = "default_poll_interval")]
    pub poll_interval: String,
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    /// Maximum file size to process in MB (0 = unlimited)
    #[serde(default = "default_max_file_size_mb")]
    pub max_file_size_mb: u64,
    /// Maximum queries to collect per file (0 = unlimited)
    #[serde(default = "default_max_queries_per_file")]
    pub max_queries_per_file: usize,
    /// Maximum bytes of unread content to ingest from one file per poll cycle
    /// (0 = unlimited). Bounds peak memory during catch-up; the remainder is
    /// picked up on subsequent cycles.
    #[serde(default = "default_max_read_bytes_per_cycle")]
    pub max_read_bytes_per_cycle: u64,
    /// The server's `log_line_prefix`. Include `%d` to label metrics with the
    /// database and to use `filters.include_databases` / `exclude_databases`.
    #[serde(default = "default_log_line_prefix")]
    pub log_line_prefix: String,
    /// Meaning of the time zone abbreviations in the log, as comma-separated
    /// `NAME=OFFSET`, e.g. `CST=+08:00` for a server in China. Abbreviations
    /// that are not named here keep PostgreSQL's default meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_timezone: Option<String>,
}

impl LogParsingConfig {
    /// The log format that these settings describe.
    pub fn log_format(&self) -> anyhow::Result<LogFormat> {
        Ok(LogFormat {
            prefix: LogLinePrefix::parse(&self.log_line_prefix)
                .context("invalid log_parsing.log_line_prefix")?,
            timezone: self
                .log_timezone
                .as_deref()
                .map(str::parse)
                .transpose()
                .context("invalid log_parsing.log_timezone")?
                .unwrap_or_default(),
        })
    }
}

/// The `[postgres]` source: polls `plansight.metrics*` in a database where the
/// pg_plansight extension is installed.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PostgresConfig {
    /// libpq-style connection string, e.g. `host=/var/run/postgresql user=monitor
    /// dbname=app` or `postgres://monitor@db.example/app?sslmode=require`. The
    /// role needs `pg_read_all_stats`. `sslmode=require` verifies the server
    /// certificate against the system roots, or against the `sslrootcert` file.
    /// Without a password here, `PGPASSWORD` is used.
    pub dsn: String,
    #[serde(default = "default_postgres_poll_interval")]
    pub poll_interval: String,
    /// Maximum query series exported, busiest by total time first (0 = unlimited).
    #[serde(default = "default_postgres_max_series")]
    pub max_series: usize,
}

impl std::fmt::Debug for PostgresConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresConfig")
            .field("dsn", &"[REDACTED]")
            .field("poll_interval", &self.poll_interval)
            .field("max_series", &self.max_series)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    #[serde(default = "default_namespace")]
    pub namespace: String,
    #[serde(default = "default_backends")]
    pub backends: Vec<String>,
    #[serde(default)]
    pub opentelemetry: Option<OpenTelemetryConfig>,
    #[serde(default = "default_histogram_buckets")]
    pub histogram_buckets: Vec<f64>,
    #[serde(default = "default_slow_query_thresholds")]
    pub slow_query_thresholds: Vec<String>,
    #[serde(default = "default_retain_days")]
    pub retain_days: u32,
    /// Maximum number of distinct `normalized_query_hash` label values the
    /// Prometheus backend keeps as live series (0 = unlimited). Prometheus
    /// client label sets are never evicted on their own, so a long-running
    /// daemon that observes many distinct query shapes grows series (and
    /// memory) without bound. When this cap is exceeded the least-recently-used
    /// query hash's series are evicted from the registry.
    #[serde(default = "default_max_query_cardinality")]
    pub max_query_cardinality: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OpenTelemetryConfig {
    #[serde(default = "default_otlp_endpoint")]
    pub endpoint: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateConfig {
    #[serde(default = "default_database_path")]
    pub database_path: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FiltersConfig {
    /// Export only queries from these databases. Needs `%d` in
    /// `log_parsing.log_line_prefix`; queries whose database cannot be
    /// determined are excluded.
    #[serde(default)]
    pub include_databases: Option<Vec<String>>,
    /// Skip queries from these databases. Needs `%d` in `log_line_prefix`.
    #[serde(default)]
    pub exclude_databases: Option<Vec<String>>,
    pub exclude_query_patterns: Option<Vec<String>>,
    pub min_duration_ms: Option<f64>,
}

/// Configuration for the online multivariate drift detector.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DriftSettings {
    /// Enable online drift scoring and SQLite model persistence (default `true`).
    #[serde(default = "default_drift_enabled")]
    pub enabled: bool,
    /// Minimum updates before emitting non-zero calibrated drift scores (default `32`).
    #[serde(default = "default_drift_warmup_samples")]
    pub warmup_samples: u32,
    /// Online SGD learning rate for the autoencoder (default `0.015`).
    #[serde(default = "default_drift_learning_rate")]
    pub learning_rate: f32,
}

impl Default for DriftSettings {
    fn default() -> Self {
        Self {
            enabled: default_drift_enabled(),
            warmup_samples: default_drift_warmup_samples(),
            learning_rate: default_drift_learning_rate(),
        }
    }
}

impl DriftSettings {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.learning_rate.is_finite() || self.learning_rate <= 0.0 || self.learning_rate > 1.0
        {
            anyhow::bail!(
                "invalid drift.learning_rate {:?}: must be finite and in (0.0, 1.0]",
                self.learning_rate
            );
        }
        if self.warmup_samples < 8 {
            anyhow::bail!(
                "invalid drift.warmup_samples {}: must be at least 8",
                self.warmup_samples
            );
        }
        Ok(())
    }

    pub fn to_drift_config(&self) -> pg_plansight_core::DriftConfig {
        pg_plansight_core::DriftConfig {
            warmup_samples: self.warmup_samples,
            learning_rate: self.learning_rate,
            ..pg_plansight_core::DriftConfig::default()
        }
    }
}

impl Config {
    pub fn load_from_file(path: &PathBuf) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let config: Config = toml::from_str(&content)?;
        config.validate()?;
        Ok(config)
    }

    pub fn poll_interval_duration(&self) -> anyhow::Result<std::time::Duration> {
        parse_duration(&self.log_parsing.poll_interval)
    }

    /// Reject a config whose values parse as TOML but would fail later on a
    /// hot path.
    ///
    /// Every field checked here is one the collector re-parses per collection
    /// cycle. Without this, a typo such as `slow_query_thresholds = ["5sec"]`
    /// is accepted at startup and on SIGHUP reload (which then logs
    /// "Configuration reloaded successfully"), after which *every* cycle fails
    /// — stalling the file checkpoint permanently while re-incrementing
    /// counters for the same byte range on each retry.
    pub fn validate(&self) -> anyhow::Result<()> {
        let metrics_path = self.server.metrics_path.as_str();
        if !metrics_path.starts_with('/') || metrics_path.contains(char::is_whitespace) {
            anyhow::bail!(
                "invalid server.metrics_path {:?}: must start with '/' and contain no whitespace",
                metrics_path
            );
        }
        if matches!(metrics_path, "/health" | "/ready") {
            anyhow::bail!(
                "invalid server.metrics_path {:?}: collides with built-in health endpoints (/health, /ready)",
                metrics_path
            );
        }

        let bind_address = self.server.bind_address.trim();
        let bind_valid = bind_address.parse::<std::net::SocketAddr>().is_ok()
            || bind_address
                .rsplit_once(':')
                .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
        if !bind_valid {
            anyhow::bail!(
                "invalid server.bind_address {:?}: expected host:port (e.g. '127.0.0.1:9090')",
                self.server.bind_address
            );
        }

        self.poll_interval_duration()
            .context("invalid log_parsing.poll_interval")?;

        for threshold in &self.metrics.slow_query_thresholds {
            parse_threshold_to_ms(threshold).with_context(|| {
                format!("invalid metrics.slow_query_thresholds entry {threshold:?}")
            })?;
        }

        let prefix = self.log_parsing.log_format()?.prefix;

        if let Some(filters) = &self.filters {
            if let Some(patterns) = &filters.exclude_query_patterns {
                for pattern in patterns {
                    regex::Regex::new(pattern).with_context(|| {
                        format!("invalid filters.exclude_query_patterns entry {pattern:?}")
                    })?;
                }
            }

            let filters_by_database = filters
                .include_databases
                .as_ref()
                .is_some_and(|names| !names.is_empty())
                || filters
                    .exclude_databases
                    .as_ref()
                    .is_some_and(|names| !names.is_empty());
            if filters_by_database && !prefix.has_database() {
                anyhow::bail!(
                    "filters.include_databases / exclude_databases need the database in the log, \
                     but log_parsing.log_line_prefix {:?} has no %d, so every query is \
                     attributed to \"unknown\". Add %d to the prefix (it must match the server's \
                     log_line_prefix) or remove the filter.",
                    self.log_parsing.log_line_prefix
                );
            }
        }

        if let Some(postgres) = &self.postgres {
            parse_duration(&postgres.poll_interval).context("invalid postgres.poll_interval")?;
            #[cfg(feature = "postgres-source")]
            pg_plansight_pg_client::connection_config(&postgres.dsn)
                .context("invalid postgres.dsn")?;
            #[cfg(not(feature = "postgres-source"))]
            anyhow::bail!("[postgres] needs an exporter built with the postgres-source feature");
        }

        if self.metrics.backends.is_empty() {
            anyhow::bail!(
                "metrics.backends is empty: nothing would be exported, while file \
                 checkpoints would still advance to EOF"
            );
        }
        let available = crate::metrics::available_backend_names();
        for name in &self.metrics.backends {
            if !available.contains(&name.as_str()) {
                anyhow::bail!(
                    "unsupported metrics.backends entry {name:?}; available in this build: {}. \
                     A source build needs `--features opentelemetry` for \"opentelemetry\".",
                    available.join(", ")
                );
            }
        }
        if self.metrics.backends.iter().any(|b| b == "opentelemetry")
            && self.metrics.opentelemetry.is_none()
        {
            anyhow::bail!(
                "metrics.backends contains \"opentelemetry\", but there is no \
                 [metrics.opentelemetry] section"
            );
        }

        self.drift.validate()?;

        if self.pushgateway.is_some() {
            tracing::warn!(
                "[pushgateway] is no longer supported and is ignored; remove it from your config"
            );
        }

        Ok(())
    }
}

/// Parse a slow-query threshold (`"500ms"`, `"1s"`) into milliseconds.
///
/// Shared with the collector so that a threshold accepted by
/// [`Config::validate`] can never be rejected later on the collection path.
pub fn parse_threshold_to_ms(threshold: &str) -> anyhow::Result<f64> {
    let trimmed = threshold.trim();

    // `ms` must be tested before `s`, otherwise "500ms" strips to "500m".
    let value = if let Some(ms) = trimmed.strip_suffix("ms") {
        ms.trim().parse::<f64>()?
    } else if let Some(s) = trimmed.strip_suffix('s') {
        s.trim().parse::<f64>()? * 1000.0
    } else {
        anyhow::bail!("Invalid threshold format: {trimmed:?}. Use e.g. '500ms' or '1s'");
    };

    if !value.is_finite() || value < 0.0 {
        anyhow::bail!("Invalid threshold value: {trimmed:?}. Must be finite and non-negative");
    }

    Ok(value)
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig {
                bind_address: default_bind_address(),
                metrics_path: default_metrics_path(),
            },
            log_parsing: LogParsingConfig {
                log_paths: vec!["/var/log/postgresql/*.log".to_string()],
                poll_interval: default_poll_interval(),
                batch_size: default_batch_size(),
                max_file_size_mb: default_max_file_size_mb(),
                max_queries_per_file: default_max_queries_per_file(),
                max_read_bytes_per_cycle: default_max_read_bytes_per_cycle(),
                log_line_prefix: default_log_line_prefix(),
                log_timezone: None,
            },
            metrics: MetricsConfig {
                namespace: default_namespace(),
                backends: default_backends(),
                opentelemetry: None,
                histogram_buckets: default_histogram_buckets(),
                slow_query_thresholds: default_slow_query_thresholds(),
                retain_days: default_retain_days(),
                max_query_cardinality: default_max_query_cardinality(),
            },
            state: StateConfig {
                database_path: default_database_path(),
            },
            filters: None,
            postgres: None,
            drift: DriftSettings::default(),
            pushgateway: None,
        }
    }
}

fn default_bind_address() -> String {
    // Bind to loopback by default: the endpoint is unauthenticated, so exposing
    // it on all interfaces out of the box is unsafe. Operators who need remote
    // scraping can set an explicit address (and front it with TLS/auth).
    "127.0.0.1:9090".to_string()
}

fn default_metrics_path() -> String {
    "/metrics".to_string()
}

fn default_poll_interval() -> String {
    "30s".to_string()
}

fn default_log_line_prefix() -> String {
    pg_plansight_core::DEFAULT_LOG_LINE_PREFIX.to_string()
}

fn default_postgres_poll_interval() -> String {
    "30s".to_string()
}

fn default_postgres_max_series() -> usize {
    1000
}

fn default_batch_size() -> usize {
    1000
}

fn default_max_file_size_mb() -> u64 {
    // 0 = unlimited. Kept unlimited by default: the collector reads logs
    // *incrementally* (only new bytes per poll), and an oversized file is
    // skipped wholesale rather than truncated — so a non-zero default would
    // silently and permanently halt ingestion of a busy log once it grows past
    // the limit. Real DoS protection (decompression-bomb cap, recursion cap)
    // lives in the core parser. Set a non-zero value to opt into skipping.
    0
}

fn default_max_read_bytes_per_cycle() -> u64 {
    // 64 MiB. Unlike `max_file_size_mb` (which skips an oversized file
    // wholesale, and so is off by default) this only *defers* the remainder to
    // the next cycle, so a non-zero default is safe and is what bounds peak
    // memory. Without it the hold-back read allocates the entire unread range
    // in a single Vec: after a restart against a log that grew while the daemon
    // was down, that is the whole backlog at once, and an allocation failure in
    // Rust aborts the process — which then repeats on every restart.
    64 * 1024 * 1024
}

fn default_max_queries_per_file() -> usize {
    // 0 = unlimited. Opt-in cap on queries held in memory per file.
    0
}

fn default_namespace() -> String {
    "pg_plansight".to_string()
}

fn default_backends() -> Vec<String> {
    vec!["prometheus".to_string()]
}

fn default_otlp_endpoint() -> String {
    "http://localhost:4317".to_string()
}

fn default_histogram_buckets() -> Vec<f64> {
    vec![0.001, 0.01, 0.1, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0]
}

fn default_slow_query_thresholds() -> Vec<String> {
    vec![
        "1s".to_string(),
        "5s".to_string(),
        "10s".to_string(),
        "30s".to_string(),
    ]
}

fn default_retain_days() -> u32 {
    7
}

fn default_max_query_cardinality() -> usize {
    // Cap the number of distinct query fingerprints tracked by the Prometheus
    // backend. Prometheus client label sets are never evicted, so an unbounded
    // daemon leaks one series set per unique query shape until restart. 10k is
    // generous for real workloads while bounding worst-case memory; set 0 to
    // disable eviction and keep the historical unbounded behavior.
    10_000
}

fn default_database_path() -> String {
    "/var/lib/pg-plansight-exporter/state.db".to_string()
}

fn default_drift_enabled() -> bool {
    true
}

fn default_drift_warmup_samples() -> u32 {
    32
}

fn default_drift_learning_rate() -> f32 {
    0.015
}

#[cfg(test)]
pub(crate) fn parse_duration_pub(s: &str) -> anyhow::Result<std::time::Duration> {
    parse_duration(s)
}

pub(crate) fn parse_duration(duration_str: &str) -> anyhow::Result<std::time::Duration> {
    let duration_str = duration_str.trim();

    let (num_str, multiplier) = if let Some(n) = duration_str.strip_suffix('s') {
        (n, 1.0)
    } else if let Some(n) = duration_str.strip_suffix('m') {
        (n, 60.0)
    } else if let Some(n) = duration_str.strip_suffix('h') {
        (n, 3600.0)
    } else {
        anyhow::bail!(
            "Invalid duration format: {}. Use format like '30s', '5m', '2h'",
            duration_str
        );
    };

    let value: f64 = num_str.parse()?;
    let total_secs = value * multiplier;
    if !total_secs.is_finite() || total_secs <= 0.0 {
        anyhow::bail!(
            "Invalid duration {:?}: must be a finite value greater than zero",
            duration_str
        );
    }
    std::time::Duration::try_from_secs_f64(total_secs)
        .map_err(|e| anyhow::anyhow!("Invalid duration {:?}: {}", duration_str, e))
}

#[cfg(test)]
mod shipped_artifact_tests {
    use super::*;

    // -------------------------------------------------------------------------
    // Phase 5: config surface
    // -------------------------------------------------------------------------

    const MINIMAL: &str = r#"
[server]
[log_parsing]
log_paths = []
[metrics]
[state]
"#;

    /// A typo'd key was silently ignored and the default used, and the SIGHUP
    /// reload still logged "Configuration reloaded successfully".
    #[test]
    fn unknown_top_level_key_is_rejected() {
        let src = format!("{MINIMAL}\npoll_intervall = \"30s\"\n");
        let err = toml::from_str::<Config>(&src).unwrap_err().to_string();
        assert!(
            err.contains("poll_intervall"),
            "the error should name the offending key: {err}"
        );
    }

    /// The attribute has to be on every struct, not just the outer one.
    #[test]
    fn unknown_nested_key_is_rejected() {
        let src = r#"
[server]
[log_parsing]
log_paths = []
[metrics]
max_query_cardinallity = 100
[state]
"#;
        let err = toml::from_str::<Config>(src).unwrap_err().to_string();
        assert!(
            err.contains("max_query_cardinallity"),
            "nested unknown keys must be rejected too: {err}"
        );
    }

    /// An existing config carrying the dead `[pushgateway]` section must still
    /// start — otherwise `deny_unknown_fields` turns a no-op setting into an
    /// unstartable daemon on upgrade.
    #[test]
    fn legacy_pushgateway_section_is_accepted_and_ignored() {
        let src = format!("{MINIMAL}\n[pushgateway]\nenabled = true\n");
        let config: Config =
            toml::from_str(&src).expect("a legacy [pushgateway] section must not be fatal");
        config
            .validate()
            .expect("the legacy section must warn, not fail");
    }

    /// An empty backends list exported nothing while checkpoints still advanced.
    #[test]
    fn empty_metrics_backends_is_rejected() {
        let src = r#"
[server]
[log_parsing]
log_paths = []
[metrics]
backends = []
[state]
"#;
        let config: Config = toml::from_str(src).unwrap();
        assert!(
            config.validate().is_err(),
            "an empty metrics.backends must be rejected: nothing would be exported \
             while checkpoints still advanced to EOF"
        );
    }

    /// `check-config` accepted a backend that `daemon` then refused.
    #[test]
    fn unsupported_backend_is_rejected_by_validate() {
        let mut config = Config::default();
        config.metrics.backends = vec!["statsd".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("statsd"), "{err}");

        // Without the feature: not in this build. With it: no endpoint section.
        config.metrics.backends = vec!["opentelemetry".to_string()];
        assert!(config.validate().is_err());
    }

    /// First TOML block of the README's Configuration section.
    fn readme_example_config() -> &'static str {
        let readme = include_str!("../README.md");
        let section = readme.split("## Configuration").nth(1).unwrap();
        let block = section.split("```toml\n").nth(1).unwrap();
        block.split("```").next().unwrap()
    }

    #[test]
    fn readme_example_config_is_valid_and_filters_nothing() {
        let config: Config = toml::from_str(readme_example_config()).unwrap();
        config.validate().unwrap();
        assert!(
            config.filters.is_none(),
            "a copied README config must not drop queries"
        );
    }

    /// Keys that followed the commented `[metrics.opentelemetry]` header moved
    /// into that section when a user removed the comment marks.
    #[test]
    fn readme_example_config_parses_with_optional_sections_enabled() {
        let enabled = readme_example_config()
            .replace("# [", "[")
            .replace("# endpoint", "endpoint")
            .replace("# include_databases", "include_databases")
            .replace("# exclude_", "exclude_")
            .replace("# min_duration_ms", "min_duration_ms");
        let config: Config = toml::from_str(&enabled).unwrap();
        assert!(config.metrics.opentelemetry.is_some());
        assert!(config.filters.is_some());
    }

    /// The example config is shipped in both packages and (as of the packaging
    /// fix) is the file `postinst` installs to /etc. Nothing else in the suite
    /// parses it, which is how it drifted from the real schema.
    #[test]
    fn shipped_example_config_parses() {
        let toml_src = include_str!("../config/example.toml");
        let parsed: Result<Config, _> = toml::from_str(toml_src);
        assert!(
            parsed.is_ok(),
            "config/example.toml does not match the Config schema: {}",
            parsed.err().unwrap()
        );
    }

    /// The example config is what a fresh install runs with, so its defaults
    /// must be safe and must not silently drop all input.
    #[test]
    fn shipped_example_config_has_safe_defaults() {
        let config: Config = toml::from_str(include_str!("../config/example.toml")).unwrap();

        assert!(
            !config.server.bind_address.starts_with("0.0.0.0"),
            "example config binds all interfaces on an unauthenticated endpoint: {}",
            config.server.bind_address
        );

        // `include_databases = ["production"]` shipped enabled means a staging
        // install silently exports nothing.
        if let Some(filters) = &config.filters {
            assert!(
                filters.include_databases.is_none(),
                "example config ships an enabled include_databases filter ({:?}); \
                 a fresh install would silently drop every query",
                filters.include_databases
            );
        }
    }

    const DATABASE_FILTER_CONFIG: &str = r#"
[server]
[log_parsing]
log_paths = ["/var/log/postgresql/*.log"]
log_line_prefix = "%PREFIX%"
[metrics]
[state]
[filters]
include_databases = ["production"]
exclude_databases = ["template1"]
"#;

    /// Without `%d` every query is "unknown", so a database filter would drop
    /// everything. That must stay a loud config error.
    #[test]
    fn database_filters_without_percent_d_are_rejected() {
        let src = DATABASE_FILTER_CONFIG.replace("%PREFIX%", "%m [%p] ");
        let config: Config = toml::from_str(&src).unwrap();
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("%d"), "error should explain the fix: {err}");
    }

    #[test]
    fn database_filters_with_percent_d_are_accepted() {
        let src = DATABASE_FILTER_CONFIG.replace("%PREFIX%", "%m [%p] %q%u@%d ");
        let config: Config = toml::from_str(&src).unwrap();
        config
            .validate()
            .expect("a prefix with %d supports the filters");
    }

    #[test]
    fn an_unparseable_log_line_prefix_is_rejected() {
        let src = DATABASE_FILTER_CONFIG.replace("%PREFIX%", "%p %d ");
        let config: Config = toml::from_str(&src).unwrap();
        let err = format!("{:#}", config.validate().unwrap_err());
        assert!(err.contains("log_line_prefix"), "{err}");
    }

    #[test]
    fn log_timezone_is_validated() {
        let with = |value: &str| {
            let src = DATABASE_FILTER_CONFIG.replace(
                "log_line_prefix = \"%PREFIX%\"",
                &format!("log_line_prefix = \"%m %d \"\nlog_timezone = \"{value}\""),
            );
            toml::from_str::<Config>(&src).unwrap().validate()
        };
        with("CST=+08:00").unwrap();
        let err = format!("{:#}", with("Asia/Shanghai").unwrap_err());
        assert!(err.contains("log_parsing.log_timezone"), "{err}");
    }

    /// Other filter keys must keep working — the rejection above is specific.
    #[test]
    fn other_filters_remain_supported() {
        let toml_src = r#"
[server]
[log_parsing]
log_paths = []
[metrics]
[state]

[filters]
min_duration_ms = 100
exclude_query_patterns = ["^BEGIN$"]
"#;
        let config: Config = toml::from_str(toml_src).unwrap();
        config
            .validate()
            .expect("min_duration_ms and exclude_query_patterns must still be accepted");
    }

    /// Every threshold in the shipped config must be parseable by the
    /// collector, otherwise each collection cycle fails permanently.
    #[test]
    fn shipped_example_config_thresholds_are_valid() {
        let config: Config = toml::from_str(include_str!("../config/example.toml")).unwrap();
        config
            .validate()
            .expect("shipped example.toml fails config validation");
    }

    #[test]
    fn postgres_config_debug_redacts_dsn() {
        let pg = PostgresConfig {
            dsn: "postgres://monitor:super-secret@db.internal/app".to_string(),
            poll_interval: "15s".to_string(),
            max_series: 1000,
        };
        let rendered = format!("{pg:?}");
        assert!(
            !rendered.contains("super-secret"),
            "Debug output must not leak DSN credentials: {rendered}"
        );
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn invalid_metrics_path_and_bind_address_are_rejected() {
        for bad_path in ["", "metrics", "/health", "/ready", "/bad path"] {
            let mut cfg = Config::default();
            cfg.server.metrics_path = bad_path.to_string();
            assert!(
                cfg.validate().is_err(),
                "metrics_path {bad_path:?} should be rejected"
            );
        }

        for bad_addr in ["", "not-an-address", "127.0.0.1", "127.0.0.1:notaport"] {
            let mut cfg = Config::default();
            cfg.server.bind_address = bad_addr.to_string();
            assert!(
                cfg.validate().is_err(),
                "bind_address {bad_addr:?} should be rejected"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    // -------------------------------------------------------------------------
    // parse_duration edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn test_parse_duration_seconds() {
        let d = parse_duration_pub("30s").unwrap();
        assert_eq!(d.as_secs(), 30);
    }

    #[test]
    fn test_parse_duration_minutes() {
        let d = parse_duration_pub("5m").unwrap();
        assert_eq!(d.as_secs(), 300);
    }

    #[test]
    fn test_parse_duration_hours() {
        let d = parse_duration_pub("2h").unwrap();
        assert_eq!(d.as_secs(), 7200);
    }

    #[test]
    fn test_parse_duration_rejects_zero_negative_and_non_finite() {
        for bad in ["0s", "-5s", "-1m", "NaNs", "infs", "1e30s"] {
            assert!(
                parse_duration_pub(bad).is_err(),
                "duration {bad:?} must be rejected instead of panicking"
            );
        }
    }

    #[test]
    fn test_parse_duration_missing_unit_returns_err() {
        // A bare number with no unit suffix should fail.
        let result = parse_duration_pub("30");
        assert!(result.is_err(), "bare number without unit should fail");
    }

    #[test]
    fn test_parse_duration_unknown_suffix_returns_err() {
        // "ms" is not a supported unit in parse_duration (only s/m/h).
        // Note: parse_threshold_to_ms in collector.rs handles "ms" separately.
        let result = parse_duration_pub("30ms");
        // "30ms" strips 's' giving num_str "30m" which parses as f64 "30m" — that
        // actually fails to parse as f64, so it returns Err.
        assert!(
            result.is_err(),
            "\"30ms\" should not parse as a valid duration"
        );
    }

    #[test]
    fn test_parse_duration_empty_string_returns_err() {
        let result = parse_duration_pub("");
        assert!(result.is_err());
    }

    // -------------------------------------------------------------------------
    // Config::load_from_file — partial / truncated TOML
    // -------------------------------------------------------------------------

    #[test]
    fn test_load_from_file_truncated_toml_returns_err() {
        let mut temp_file = NamedTempFile::with_suffix(".toml").unwrap();
        // Write a truncated / syntactically broken TOML
        temp_file
            .write_all(b"[server\nbind_address = \"0.0.0")
            .unwrap();
        temp_file.flush().unwrap();

        let result = Config::load_from_file(&temp_file.path().to_path_buf());
        assert!(result.is_err(), "truncated TOML should return an error");
    }

    #[test]
    fn test_load_from_file_missing_required_field_returns_err() {
        let mut temp_file = NamedTempFile::with_suffix(".toml").unwrap();
        // `log_paths` under `[log_parsing]` is required (no default)
        let content = r#"
[server]
bind_address = "0.0.0.0:9090"
metrics_path = "/metrics"

[log_parsing]
# log_paths intentionally omitted

[metrics]
namespace = "test"

[state]
database_path = "/tmp/state.db"
"#;
        temp_file.write_all(content.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = Config::load_from_file(&temp_file.path().to_path_buf());
        assert!(
            result.is_err(),
            "missing log_paths should fail to deserialise"
        );
    }

    // -------------------------------------------------------------------------
    // Config::poll_interval_duration round-trips
    // -------------------------------------------------------------------------

    #[test]
    fn test_poll_interval_duration_fractional_seconds() {
        let config = Config {
            log_parsing: LogParsingConfig {
                log_paths: vec![],
                poll_interval: "1.5s".to_string(),
                batch_size: 1000,
                max_file_size_mb: 0,
                max_queries_per_file: 0,
                max_read_bytes_per_cycle: 0,
                log_line_prefix: pg_plansight_core::DEFAULT_LOG_LINE_PREFIX.to_string(),
                log_timezone: None,
            },
            ..Config::default()
        };
        let d = config.poll_interval_duration().unwrap();
        assert_eq!(d.as_millis(), 1500);
    }

    #[test]
    fn test_drift_settings_defaults_when_omitted_from_toml() {
        let toml_src = r#"
[server]
[log_parsing]
log_paths = []
[metrics]
[state]
"#;
        let config: Config = toml::from_str(toml_src).unwrap();
        config.validate().unwrap();
        assert!(config.drift.enabled);
        assert_eq!(config.drift.warmup_samples, 32);
        assert!((config.drift.learning_rate - 0.015).abs() < 1e-6);
    }

    #[test]
    fn test_drift_settings_partial_override_and_validation() {
        let toml_src = r#"
[server]
[log_parsing]
log_paths = []
[metrics]
[state]
[drift]
enabled = false
warmup_samples = 16
"#;
        let config: Config = toml::from_str(toml_src).unwrap();
        config.validate().unwrap();
        assert!(!config.drift.enabled);
        assert_eq!(config.drift.warmup_samples, 16);
        assert!((config.drift.learning_rate - 0.015).abs() < 1e-6);

        let mut bad = config;
        bad.drift.learning_rate = 0.0;
        assert!(bad.validate().is_err());

        // Unknown key under [drift] is rejected.
        let unknown_src = r#"
[server]
[log_parsing]
log_paths = []
[metrics]
[state]
[drift]
typo_key = true
"#;
        assert!(toml::from_str::<Config>(unknown_src).is_err());
    }

    #[test]
    fn test_drift_settings_validate_rejects_invalid_learning_rate_and_warmup() {
        for bad_lr in [
            0.0,
            -0.01,
            1.01,
            10.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            let mut cfg = Config::default();
            cfg.drift.learning_rate = bad_lr;
            assert!(
                cfg.validate().is_err(),
                "learning_rate {bad_lr:?} should be rejected"
            );
        }

        for bad_warmup in [0, 1, 7] {
            let mut cfg = Config::default();
            cfg.drift.warmup_samples = bad_warmup;
            assert!(
                cfg.validate().is_err(),
                "warmup_samples {bad_warmup} should be rejected"
            );
        }

        // Exact lower/upper valid boundaries should pass.
        let mut ok_cfg = Config::default();
        ok_cfg.drift.learning_rate = 1.0;
        ok_cfg.drift.warmup_samples = 8;
        ok_cfg
            .validate()
            .expect("boundary values learning_rate=1.0 and warmup_samples=8 should be accepted");
    }
}
