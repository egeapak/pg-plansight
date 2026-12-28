# pg-plansight-exporter

A daemon service that continuously monitors PostgreSQL `auto_explain` logs and exports metrics to Prometheus and/or OpenTelemetry.

## Features

- **Continuous Monitoring**: Runs as a background daemon, polling log files at configurable intervals
- **Multiple Backends**: Support for both Prometheus and OpenTelemetry metrics exporters
- **State Management**: Tracks file positions and processing history using SQLite
- **Query Normalization**: Groups similar queries for meaningful aggregations
- **Comprehensive Metrics**: Tracks query performance, execution patterns, plan analysis, and more
- **Compressed Logs**: Handles gzip and bzip2 compressed log files
- **Production Ready**: Includes systemd integration and packaging for Debian/RPM

## Installation

### From Source

```bash
# Build with Prometheus support (default)
cargo build --release

# Build with OpenTelemetry support
cargo build --release --features opentelemetry

# Build with both
cargo build --release --features "prometheus,opentelemetry"
```

### System Packages

```bash
# Debian/Ubuntu
dpkg -i pg-plansight-exporter_*.deb

# RHEL/CentOS/Fedora
dnf install ./pg-plansight-exporter-*.rpm
```

## Configuration

Create a configuration file at `/etc/pg-plansight-exporter/config.toml`:

```toml
[server]
bind_address = "127.0.0.1:9090"
metrics_path = "/metrics"

[log_parsing]
log_paths = ["/var/log/postgresql/*.log", "/var/log/postgresql/*.log.gz"]
poll_interval = "30s"
max_read_bytes_per_cycle = 67108864     # 64 MiB per file per cycle (0 = unlimited)
log_line_prefix = "%m [%p] %q%u@%d "   # the server's setting; %d labels metrics by database
# log_timezone = "CST=+08:00"           # if a time zone abbreviation in the log has another meaning

[metrics]
namespace = "pg_plansight"
backends = ["prometheus"]  # Can use multiple: ["prometheus", "opentelemetry"]
histogram_buckets = [0.001, 0.01, 0.1, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0]
slow_query_thresholds = ["1s", "5s", "10s", "30s"]
retain_days = 7
max_query_cardinality = 10000           # LRU eviction cap for normalized_query_hash series (0 = unlimited)

# Required if backends contains "opentelemetry"
# [metrics.opentelemetry]
# endpoint = "http://localhost:4317"

[state]
database_path = "/var/lib/pg-plansight-exporter/state.db"

# Optional filters. An enabled filter drops every query that does not match it.
# [filters]
# include_databases = ["production", "analytics"]   # needs %d in log_line_prefix
# exclude_databases = ["template1"]                 # needs %d in log_line_prefix
# exclude_query_patterns = ["^EXPLAIN", "^SET"]
# min_duration_ms = 100.0
```

[`config/example.toml`](config/example.toml) describes every key. The packages
install that file as `/etc/pg-plansight-exporter/config.toml`.

Port 9090 is also the default port of the Prometheus server. If both run on the
same host, then set `bind_address` to a different port, for example `127.0.0.1:9187`.

Without `--config`, the daemon uses the built-in defaults and logs a warning that
lists them.

### Reading from the extension (`[postgres]`)

With the `pg_plansight` extension (0.2.0+) installed, the exporter can read its
`plansight.metrics*` views instead of parsing logs:

```toml
[postgres]
dsn = "host=/var/run/postgresql user=monitor dbname=app"
poll_interval = "30s"
max_series = 1000        # busiest queries by total time; 0 = unlimited
```

The role needs `pg_read_all_stats` (the views expose counters only, not query text
or plans). Metrics are named `<namespace>_ext_*`: `query_executions_total` and
`query_duration_seconds` (a histogram) per `{normalized_query_hash, database}`,
`query_recent_calls_per_second` and `query_recent_p95_seconds` / `_p99_seconds`
from the extension's short recent window, `capture_*` counters, and `up`. Values
are absolute and read from the database, so a restart does not reset them.
`normalized_query_hash` is the same id as `plansight_fingerprint(sql)` and the CLI
export's `query_hash`. `check-config --check-db` connects and reports `plansight_check()` as warnings.
Not supported with the OpenTelemetry-only backend.

#### Connect to a remote server

```toml
[postgres]
dsn = "host=db.example user=monitor dbname=app sslmode=require sslrootcert=/etc/pg-plansight-exporter/ca.pem"
```

- Set `sslmode=require`. It encrypts the connection and verifies the certificate and
  the host name of the server. `verify-ca` and `verify-full` do the same here.
- Without `sslmode`, the default is `prefer`. If the server, or an attacker on the
  network path, refuses TLS, then the connection continues without encryption. The
  exporter and `check-config` warn about this for every host that is not local.
- `sslrootcert` is a PEM file with one or more CA certificates. The client then trusts
  only these certificates. Without `sslrootcert`, the client trusts the system
  certificates. `sslrootcert=system` also trusts the system certificates, and makes
  `sslmode=require` the default. Use a file for a private CA and for Amazon RDS. The user that runs the
  exporter must be able to read the file.

To keep the password out of the config file, leave it out of the DSN and set
`PGPASSWORD`. With systemd, put `PGPASSWORD=...` in a file that only root can read, and
add the file with `systemctl edit pg-plansight-exporter`:

```ini
[Service]
EnvironmentFile=/etc/pg-plansight-exporter/password.env
```

## Usage

### Config Validation

```bash
# Validate configuration offline (checks schema, thresholds, log_line_prefix)
pg-plansight-exporter --config /etc/pg-plansight-exporter/config.toml check-config

# Also connect to PostgreSQL and run plansight_check() when [postgres] is configured
pg-plansight-exporter --config /etc/pg-plansight-exporter/config.toml check-config --check-db
```

### Daemon Mode

```bash
# Start the daemon
pg-plansight-exporter --config /etc/pg-plansight-exporter/config.toml daemon

# With systemd
systemctl start pg-plansight-exporter
systemctl enable pg-plansight-exporter
```

### One-Time Processing

`process` and `process-rest` read logs, push the metrics, and exit. They need the
`opentelemetry` backend. With only the `prometheus` backend they stop with an error
and read nothing, because Prometheus metrics exist only while the daemon runs.
The logs are marked as read only after the collector accepts the metrics. If the command
fails or is stopped before that, then it leaves the state database unchanged and you can
run it again. See [Delivery guarantees](#delivery-guarantees) for what a second run sends.

```bash
# Process specific log files once
pg-plansight-exporter --config config.toml process --logs "/var/log/postgresql/postgresql-*.log"

# Process remaining unread content
pg-plansight-exporter --config config.toml process-rest
```

To export old logs with the `prometheus` backend, add their paths to
`log_parsing.log_paths` and start the daemon. The daemon reads each file from the
start the first time it sees it. The old executions are part of the first scraped
counter values. Prometheus stores them at the time of the scrape, not at the time
in the log.

If an earlier version of `process` marked your logs as read, stop the daemon, run
`state reset`, and start the daemon again. It then reads all matching logs again.

### Delivery guarantees

`process-rest` reads each file to its end. `process` can leave a part of a file unread:

- It does not read the last entry of an uncompressed file, because PostgreSQL may still be
  writing that entry.
- It reads at most `log_parsing.max_read_bytes_per_cycle` (64 MiB by default) of each
  uncompressed file.

To send what `process` left unread, run `process-rest`.

`process` and `process-rest` deliver each entry that they mark as read **at least once**.
The collector can count an entry twice in these cases:

- The command is stopped after the collector accepted some metrics and before the logs are
  marked as read. A long run sends metrics several times before it ends.
- The collector accepts the metrics, but its answer does not arrive. The command then
  fails, although the metrics were delivered.
- The collector accepts the metrics, but the command cannot save the state, for example
  because another process locks the state database for more than 5 seconds.

In these cases, the next run reads the same entries and sends them again. The exporter
cannot detect this. If exact counts matter, then check the collector before you run a
failed command again.

The daemon records the metrics of a read in memory first, and marks the content as read
directly after that:

- If the daemon is killed between these two steps, then the next start reads that content
  again. Entries that were already scraped or pushed are then counted twice.
- If the daemon is killed later, then the metrics that were not yet scraped or pushed are
  lost, because the content is already marked as read. On `SIGTERM` or `SIGINT`, the daemon
  sends the last metrics to the OpenTelemetry collector before it exits. Prometheus does
  not get the values that were recorded after its last scrape.

### State Management

```bash
# Initialize state database
pg-plansight-exporter --config config.toml state init

# Show current state
pg-plansight-exporter --config config.toml state show

# Reset state (clear all tracking)
pg-plansight-exporter --config config.toml state reset
```

## Metrics

### Query Performance
- `pg_plansight_query_duration_seconds` - Query execution duration histogram
- `pg_plansight_query_executions_total` - Total query executions counter
- `pg_plansight_slow_queries_total` - Slow queries counter by threshold
- `pg_plansight_query_latency_cv` - Per-query latency coefficient of variation
- `pg_plansight_query_total_time_share_pct` - Per-query percentage share of total execution time
- `pg_plansight_query_latency_p95_ms` - Per-query p95 execution latency (ms)
- `pg_plansight_query_latency_p99_ms` - Per-query p99 execution latency (ms)
- `pg_plansight_query_first_seen_seconds` - Unix timestamp when each query group was first seen
- `pg_plansight_query_last_seen_seconds` - Unix timestamp when each query group was last seen

### Drift detection
- `pg_plansight_query_drift_score` - How far the query moved from its own baseline, from 0.0 to 1.0
- `pg_plansight_query_drift_feature_id` - The feature that moved most (see [Drift detection](#drift-detection-1))

### Plan Analysis
- `pg_plansight_query_plan_cost` - Query plan estimated cost histogram
- `pg_plansight_query_scan_types_total` - Scan type counters (seq scan, index scan, etc.)
- `pg_plansight_query_join_types_total` - Join type counters (hash join, nested loop, etc.)

These three metrics count executions: a query that ran 100 times with one sequential
scan adds 100 to `seq_scan`. The exporter keeps one plan per query for each read of a
log file (the plan of the slowest execution) and uses it for all executions in that read.

### Exporter Health
- `pg_plansight_exporter_up` - Whether the exporter is running
- `pg_plansight_logs_parsed_total` - Total log entries parsed
- `pg_plansight_parse_errors_total` - Parse errors counter
- `pg_plansight_export_duration_seconds` - Time spent exporting metrics
- `pg_plansight_memory_usage_bytes` - Current memory usage
- `pg_plansight_last_successful_parse_timestamp` - Last successful parse timestamp

## Drift detection

The exporter keeps a small online model for each query and database. The model
learns the normal latency, row, buffer, and plan profile of the query, and scores
how far new executions move from it. The models are stored in the state database,
so a restart keeps them.

```toml
[drift]
enabled = true          # default
warmup_samples = 32     # updates per query before a score is emitted (minimum 8)
learning_rate = 0.015   # greater than 0.0, at most 1.0
```

- The model is updated once per query each time the exporter reads new content from
  a log file, not once per execution. With the defaults, the score stays `0.0`
  until a query was seen in 32 such reads.
- If a shift persists, the model accepts it as the new baseline and the score goes
  down again.
- `enabled = false` stops the scoring. Each cycle then also does less work.

`query_drift_feature_id` is a number, so that it does not multiply the series:

| Id | Feature | Id | Feature |
|---|---|---|---|
| 0 | mean latency | 6 | shared blocks read |
| 1 | p95 latency | 7 | temporary blocks |
| 2 | latency variation | 8 | heap fetches |
| 3 | plan cost | 9 | rows removed by filters |
| 4 | row estimate error | 10 | share of sequential scans |
| 5 | shared buffer hit ratio | 11 | plan changed |

The feature id has a meaning only while the score is high. To find queries that
drift:

```promql
pg_plansight_query_drift_score > 0.75
```

## Metrics Backends

The exporter supports exporting metrics to multiple backends simultaneously!

### Using Multiple Backends

You can configure the exporter to send metrics to both Prometheus and OpenTelemetry at the same time:

```toml
[metrics]
backends = ["prometheus", "opentelemetry"]

[metrics.opentelemetry]
endpoint = "http://otel-collector:4317"
```

### Prometheus

When Prometheus is enabled, metrics are exposed via HTTP at the configured endpoint (default: `http://127.0.0.1:9090/metrics`).

Add to your Prometheus configuration:

```yaml
scrape_configs:
  - job_name: 'pg-plansight'
    static_configs:
      - targets: ['localhost:9090']
```

**Prometheus-only configuration:**
```toml
[metrics]
backends = ["prometheus"]
```

### OpenTelemetry

When OpenTelemetry is enabled, metrics are pushed to an OTLP endpoint via gRPC.

**OpenTelemetry-only configuration:**
```toml
[metrics]
backends = ["opentelemetry"]

[metrics.opentelemetry]
endpoint = "http://otel-collector:4317"
```

The exporter will push metrics to the configured OTLP endpoint at regular intervals.

### Dual Backend Configuration

For maximum observability, use both backends simultaneously:

```toml
[metrics]
backends = ["prometheus", "opentelemetry"]

[metrics.opentelemetry]
endpoint = "http://otel-collector:4317"
```

This allows you to:
- Scrape metrics with Prometheus for local monitoring and alerting
- Push metrics to OpenTelemetry for centralized observability platforms
- Maintain compatibility with existing Prometheus setups while migrating to OpenTelemetry

## PostgreSQL Setup

Ensure `auto_explain` is configured in your PostgreSQL:

```sql
-- postgresql.conf
shared_preload_libraries = 'auto_explain'
auto_explain.log_min_duration = 1000  # Log queries taking > 1s
auto_explain.log_analyze = true
auto_explain.log_buffers = true
auto_explain.log_timing = true
auto_explain.log_format = 'text'  # 'text' or 'json', both are supported
```

The exporter and the `pg-plansight` command line tool read both formats. The `log`
capture mode of the `pg_plansight` extension needs `text`.

## Architecture

```
PostgreSQL Logs → Log Parser → State Manager → Metrics Backend → Prometheus/OpenTelemetry
                       ↓              ↓
                  Query Plans    SQLite DB
```

- **Log Parser**: Parses PostgreSQL logs with auto_explain output
- **State Manager**: Tracks file positions, checksums, and processing history
- **Metrics Backend**: Abstraction layer supporting multiple exporters
- **Scheduler**: Coordinates periodic collection runs

## Development

```bash
# Run tests
cargo test

# Run with debug logging
RUST_LOG=debug cargo run -- --config config.toml daemon

# Build the workspace or all release packages
cargo build --workspace
just build-all
```

## Troubleshooting

### No metrics appearing

1. Check that PostgreSQL auto_explain is enabled and logging
2. Verify log paths in configuration match actual log locations
3. Check exporter logs: `journalctl -u pg-plansight-exporter -f`
4. Verify state database is writable: `ls -la /var/lib/pg-plansight-exporter/`

### High memory usage

- Lower `log_parsing.max_read_bytes_per_cycle` to bound per-cycle ingestion when catching up on a backlog
- Lower `metrics.max_query_cardinality` to cap live Prometheus series
- Increase `poll_interval` to reduce frequency
- Enable log rotation and compression

### Parse errors

- Set `auto_explain.log_format` to `text` or `json`. The exporter does not read `xml` or `yaml`
- Check that `log_parsing.log_line_prefix` is the same as `log_line_prefix` in PostgreSQL, and that it starts with `%m` or `%t`
- Review parse errors metric for error types

## License

MIT
