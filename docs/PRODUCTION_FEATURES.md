# Roadmap

This page lists what is missing for production use, and what is already there. For the
history of each version, see [CHANGELOG.md](../CHANGELOG.md).

**Last checked against the code:** 2026-12-26 (`master`, version 0.3.0)

## Available

| Area | What exists |
|------|-------------|
| Exporter health | `/health` and `/ready` endpoints, structured logs through `RUST_LOG` |
| Exporter configuration | Validation with `check-config`, unknown keys rejected, reload on `SIGHUP` |
| Exporter state | SQLite state with retention (`metrics.retain_days`) and a series limit (`metrics.max_query_cardinality`) |
| Large logs | Streaming parser. Memory depends on the number of distinct queries, not on the log size |
| Search and filter | `/` in the terminal interface, `pg-plansight query` on the command line |
| Comparison | `pg-plansight diff` for latency and plan changes between two bundles |
| Export | JSON and Parquet bundles; CSV output from `query` and `diff` |
| History | `pg-plansight pull` and `archive` for data that the extension collected |
| Analysis | Index suggestions, regression detection, drift detection, findings ranked by impact |
| Sharing | `--redact` removes the original SQL and the plan text, and renames the databases |
| Tests | Unit and integration tests, a parser test against a real PostgreSQL, package tests on several distributions |
| Packages | DEB and RPM for the command line tool, the exporter and the extension |

See [CLI.md](CLI.md), [EXPORT_IMPORT.md](EXPORT_IMPORT.md) and
[CONFIGURATION.md](CONFIGURATION.md) for how to use them.

## Not available yet

### Operations

- Authentication and TLS on the exporter's `/metrics` endpoint. The default address is
  loopback. If you listen on another address, put a reverse proxy in front.
- Encryption of the exporter's state database
- A log file for the terminal interface
- Hook capture from more than one database per cluster
- Sample Grafana dashboards and alert rules
- A way to find the query text from a metric's `normalized_query_hash` without a
  separate export

### Input

- The `csvlog`, `jsonlog` and syslog formats
- A `log_line_prefix` that does not start with `%m` or `%t`
- Automatic detection of `log_line_prefix`
- Logs from other database systems

### Terminal interface

- A configuration file (default sort order, colors, keys)
- Bookmarks

### Output

- A text, Markdown or HTML summary report

### Distribution

- Container images and Helm charts
- An apt or yum repository
- Homebrew, Snap, Flatpak and Windows packages

## Contributing

Pick an item, open an issue that says how you plan to do it, and send a pull request
with tests and documentation. Move the item to "Available" in the same pull request.
See [DEVELOPMENT.md](DEVELOPMENT.md).
