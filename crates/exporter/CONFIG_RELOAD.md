# Configuration Hot Reload

The pg-plansight-exporter supports reloading configuration without restart using the standard Unix SIGHUP signal.

## How It Works

The exporter listens for SIGHUP signals and reloads the configuration file when received. This approach:

- ✅ Gives operators explicit control over when to reload
- ✅ Allows validation of config before applying
- ✅ Avoids issues with partial file writes during editing
- ✅ Follows Unix daemon conventions (like nginx, postgres, etc.)
- ✅ Integrates seamlessly with systemd

## Usage

### Manual Reload

Find the process ID and send SIGHUP:

```bash
# Find PID
ps aux | grep pg-plansight-exporter

# Send SIGHUP to reload config
kill -HUP <pid>
```

### Using systemd

If running as a systemd service:

```bash
# Reload configuration (sends SIGHUP)
systemctl reload pg-plansight-exporter

# Check logs to verify reload
journalctl -u pg-plansight-exporter -f
```

### Verification

After sending SIGHUP, check the logs:

```
INFO Config reload enabled via SIGHUP signal
INFO Config file: /etc/pg-plansight-exporter/config.toml
INFO To reload: kill -HUP 12345 or systemctl reload pg-plansight-exporter
...
INFO SIGHUP received, reloading configuration...
INFO Configuration reloaded successfully
```

## What Can Be Reloaded

### Log Parsing
- `log_parsing.log_paths` - Watch new files
- `log_parsing.poll_interval` - Change collection frequency
- `log_parsing.max_read_bytes_per_cycle` - Tune per-cycle read budget
- `log_parsing.log_line_prefix` - Rebuilds the log parser
- `log_parsing.log_timezone` - Rebuilds the log parser

### Metrics
- `metrics.slow_query_thresholds` - Update threshold tracking
- `metrics.retain_days` - Change retention policy

### Filters
- `filters.include_databases` / `filters.exclude_databases` - Filter by database (needs `%d` in `log_parsing.log_line_prefix`)
- `filters.exclude_query_patterns` - Exclude query patterns
- `filters.min_duration_ms` - Filter by duration

### Requires Restart
Changes to these settings are not applied on SIGHUP and require a full restart:
- `server.bind_address` - Socket binding happens once at startup
- `server.metrics_path` - HTTP routes are registered once at startup
- `metrics.namespace` - Prometheus/OTel metric families are registered once at startup
- `metrics.histogram_buckets` - Histogram buckets are fixed at startup
- `metrics.max_query_cardinality` - Cardinality tracker is initialized once at startup
- `metrics.opentelemetry` - OpenTelemetry exporter pipeline is initialized once at startup
- `state.database_path` - State DB path is fixed at startup
- `[postgres]` - Extension source connection/poller is initialized once at startup

## Validation

The exporter validates configuration before applying:

```bash
# Edit config
vim /etc/pg-plansight-exporter/config.toml

# Test configuration (will fail if invalid)
pg-plansight-exporter --config /etc/pg-plansight-exporter/config.toml check-config

# If valid, reload
systemctl reload pg-plansight-exporter
```

## Error Handling

If the new configuration is invalid:

1. Error is logged
2. Previous configuration remains active
3. Service continues running

Example error:

```
ERROR SIGHUP received, reloading configuration...
ERROR Failed to reload configuration: Invalid poll_interval in config
ERROR Keeping previous configuration
```

## Best Practices

### 1. Validate Before Reload

Always test configuration before reloading in production:

```bash
# Copy current config
cp /etc/pg-plansight-exporter/config.toml /tmp/config.toml.new

# Edit new config
vim /tmp/config.toml.new

# Test new config before reloading
pg-plansight-exporter --config /tmp/config.toml.new check-config

# If OK, replace and reload
mv /tmp/config.toml.new /etc/pg-plansight-exporter/config.toml
systemctl reload pg-plansight-exporter
```

### 2. Monitor After Reload

```bash
# Watch logs during reload
journalctl -u pg-plansight-exporter -f

# Check metrics are still being collected
curl http://localhost:9090/metrics | grep pg_plansight
```

### 3. Use Version Control

```bash
# Keep config in git
cd /etc/pg-plansight-exporter
git add config.toml
git commit -m "Update poll interval to 60s"
systemctl reload pg-plansight-exporter
```

## Systemd Integration

The service file supports reload:

```ini
[Service]
ExecStart=/usr/bin/pg-plansight-exporter daemon --config /etc/pg-plansight-exporter/config.toml
ExecReload=/bin/kill -HUP $MAINPID
```

This allows:

```bash
systemctl reload pg-plansight-exporter
```

## Limitations

For settings listed under [Requires Restart](#requires-restart) above, restart the service instead of reloading:

```bash
systemctl restart pg-plansight-exporter
```

## Automation

### Reload on Config Change (with validation)

```bash
#!/bin/bash
# /usr/local/bin/reload-pg-exporter

set -e

CONFIG="/etc/pg-plansight-exporter/config.toml"

# Validate config before sending SIGHUP
if pg-plansight-exporter --config "$CONFIG" check-config >/dev/null 2>&1; then
    echo "Config valid, reloading..."
    systemctl reload pg-plansight-exporter
    echo "Reloaded successfully"
else
    echo "Config validation failed, not reloading"
    exit 1
fi
```

## Troubleshooting

### SIGHUP Not Working

1. Check process is running:
   ```bash
   systemctl status pg-plansight-exporter
   ```

2. Check config file path:
   ```bash
   ps aux | grep pg-plansight-exporter
   # Should show --config flag
   ```

3. Check permissions:
   ```bash
   ls -l /etc/pg-plansight-exporter/config.toml
   # Should be readable by pg-plansight user
   ```

### Config Not Reloading

1. Check logs for errors:
   ```bash
   journalctl -u pg-plansight-exporter -n 100
   ```

2. Verify config syntax:
   ```bash
   toml-lint /etc/pg-plansight-exporter/config.toml
   ```

3. Send signal manually:
   ```bash
   kill -HUP $(pgrep pg-plansight-exporter)
   ```

## Implementation Notes

For developers:

- Uses `tokio::signal::unix::signal(SignalKind::hangup())`
- Config changes propagated via `tokio::sync::watch` channel
- Scheduler and Collector updated atomically
- Invalid configs rejected, previous config retained
- No file watching - explicit operator control

See `crates/exporter/src/config_watcher.rs` for implementation details.
