# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Each release section is either generated with
[git-cliff](https://git-cliff.org/) from Conventional-Commit squash-merge
titles — `just changelog X.Y.Z`, see `cliff.toml` — or curated by hand and
promoted from `[Unreleased]`. Do not do both for one release: the generator
inserts its section *below* `[Unreleased]` without moving hand-written notes,
so running it over a curated block strands the real notes and publishes a bare
list of commit titles. 0.1.0, 0.2.0 and 0.3.0 are all curated. Remember to add the
comparison link at the bottom of this file when you promote a section.

## [Unreleased]

## [0.3.0] - 2026-12-28

0.3.0 adds searchable bundles, drift detection, a live view of a PostgreSQL server and
PostgreSQL 19 packages. It also fixes crashes, data loss in the exporter, and literal values
that stayed in redacted files. It reads logs several times faster.

**Read these points before you upgrade:**

- **Extension:** the new version deletes stored statistics above 10,000 statements or older
  than 90 days. To keep all data, change two settings before the restart. See
  "Upgrading the extension" below.
- **Extension:** update soon if you use it. In 0.2.0, any role could restart the server with
  one long SQL statement, and `hook` mode made parallel queries fail.
- **Extension:** in 0.2.0, `hook` mode captured nothing when `pg_stat_statements` or an
  active `auto_explain` was listed before `pg_plansight` in `shared_preload_libraries`. After
  the upgrade it captures, so its load starts then. See "Fixed".
- **Exporter:** the scan type, join type and plan cost metrics now count executions and not
  poll cycles, so their values go up. Check your alerts and dashboards.
- **Redacted files:** `--redact` in 0.2.0 left some literal values, and with `%d` in
  `log_line_prefix` the database names, in the file. Check the redacted files that you shared.
- **Fingerprints:** some queries get a new fingerprint, so their history starts again. The
  entries under "Changed", "Fixed" and "Security" name the affected statements.

### Added

- **Parquet bundles and a searchable index.** The new `pg-plansight-storage` crate writes
  compressed `.plansight` bundles with an SQLite FTS5 index. The CLI gains the subcommands
  `query` (alias `search`), `diff`, `index`, `pull` and `archive`. Export picks the format
  from the path (`.json` stays JSON format 3). Opening one query of a large bundle reads
  only the part of the file that holds its executions. Bundles from other people are
  checked: a `manifest.json` cannot name a file outside the bundle, and a damaged bundle
  gives an error. (#69, #91, #106, #109)
- **Live TUI mode** with `--pg-dsn`, which can also come from the `PG_PLANSIGHT_DSN`
  environment variable. The TUI also gains `/` search and hourly time-window slicing.
  (#69, #87)
- **Online drift detection.** A small per-query autoencoder scores how far each
  statement's latency, row and plan profile moves from its own baseline, and names
  the feature that moved most. The extension stores it in `plansight.query_drift`
  and ranks it in the `plansight.drifting_queries` view (`plansight.drift_enabled`
  GUC). The exporter publishes `<namespace>_query_drift_score` and
  `<namespace>_query_drift_feature_id` (new `[drift]` config section; its SQLite
  state moves to schema v3). A switch to another table or index in a sequential, index or
  bitmap scan counts as a plan change (`plan_flip`), so a query that reads another partition
  on each run can report plan changes often. (#70, #111)
- **Finding impact ranker.** Plan findings carry `impact_score` and `impact_rank`,
  and `top_issues` is sorted by impact in the TUI and in the extension's
  `plan_analysis` JSON. (#70)
- **Root-cause summaries** in the TUI Insights tab from the new
  `pg-plansight-ml-llm` crate: a template summary works with no model files, and
  `--model-path` / `--lora-path` load a local model. `pg-plansight train` trains a
  LoRA adapter on saved queries. (#70)
- **PostgreSQL 19 support** for the extension and its packages. (#62)
- **Signed build provenance** for release packages. Check a download with
  `gh attestation verify <file> --repo egeapak/pg-plansight`. (#85)
- The CLI and exporter packages include their README. (#85)
- PostgreSQL connections of the CLI and the exporter accept `sslrootcert` for a private CA
  and `sslmode=verify-ca` / `verify-full`, and read `PGPASSWORD` when the DSN has no
  password. With `sslrootcert=system`, `sslmode` defaults to `require`. (#84, #93)
- The CLI and the exporter warn when a remote PostgreSQL connection can be unencrypted.
  (#84, #94)
- TUI: `?` opens a help screen, `w` saves the SQL and the plan to a file, and `Tab` selects
  the pane to scroll in the detail view. Copying works over SSH in terminals that support
  OSC 52. (#87)
- Extension settings `plansight.max_statements` and `plansight.histogram_retention_days` limit
  the stored statistics. The defaults are 10,000 statements and 90 days of hourly history,
  and `0` means no limit. (#98, #104)
- `plansight_capture_stats()` and `plansight.metrics_capture` have a new counter,
  `foreign_total`: captures from databases other than `plansight.database`, which are
  discarded. `plansight_check()` reports them, and also reports a standby server and
  sampled totals. (#101)
- `--log-timezone CST=+08:00` in the CLI, and `log_parsing.log_timezone` in the exporter, set
  the meaning of a time zone abbreviation in the log. Before, `CST` was always US Central
  Time and `IST` always India, so times from other zones were wrong by hours. An offset other
  than `+00:00` for `UTC` or `GMT` gives a warning. (#107, #114, #115)
- Documentation: a command-line reference (`docs/CLI.md`), a rewritten export guide, and
  corrected setup steps for the extension. (#85)

### Changed

- **Log parsing is several times faster.** Each query text is parsed once and not three
  times, and a plan tree is built only for the execution that represents its group. An
  uncompressed file of 32 MiB or more is read on all CPU cores. Example: the export of a
  100 MiB text log with 23 different queries on 4 cores takes 0.2 s, and took 1.6 s with
  0.2.0. (#112, #117)
- **Exporter scan type, join type and plan cost metrics count executions.** They counted
  poll cycles before, so the values changed with `poll_interval`. The values go up after
  the upgrade: check the alerts and dashboards that use them. (#84)
- Exporter `process` and `process-rest` stop with an error when Prometheus is the only
  backend. Before, they marked the logs as read and lost the metrics. (#84)
- Exporter `process` and `process-rest` fail and leave the logs unread when the
  OpenTelemetry collector does not accept the metrics. A run that is killed after it sent a
  part of the metrics sends that part again the next time. (#93)
- Exporter `process` and `process-rest` leave the state database unchanged when they fail, and
  need much less memory for logs with many distinct queries. The README describes when log
  entries can be counted twice or lost. (#105)
- Exporter `check-config` runs offline by default; pass `--check-db` to probe PostgreSQL. It
  rejects a backend that the build does not include, and an `opentelemetry` backend without
  its section. `daemon` without `--config` logs the defaults in use. (#56, #84)
- RPM upgrades restart a running exporter, as deb upgrades already did. (#56)
- **`--export` exits non-zero when it cannot read a path.** It still exports the files that
  it can read. It writes nothing when no file looks like a PostgreSQL log. A log without
  plans gives a warning and exit code 0. (#87)
- The TUI shows read errors and the reason for an empty result, stacks its panes below 120
  columns, and shows measured time, rows and loops for each plan node. (#87)
- `CREATE EXTENSION` and `ALTER EXTENSION UPDATE` report configuration errors as `WARNING`
  and continue. Before, they failed, which also broke a restore into a database with
  another name. (#92)
- Groups with fewer than about 8 executions no longer report a regression. (#90, #100)
- The regression analysis of a query with many executions is much faster: 30,000 executions
  take 14 ms, before 3.9 s. The results are the same. (#110)
- Import reads a JSON plan that is one object (`{"Plan": ...}`). Before, only the array form
  worked, and the plan was replaced by "Failed to parse during import". (#119)
- `Tid Range Scan` and the foreign `Insert`, `Update` and `Delete` nodes have their own names
  in the plan data. Before, they shared one name with `Tid Scan` or `Foreign Scan`. (#111)
- **Some query fingerprints change.** Normalization grouped some statements wrongly:
  - Every typed literal is replaced and keeps its type: `DATE '...'` becomes
    `$1::DATE`, and `inet '...'`, `json '...'` or `uuid '...'` work the same way.
    They now share a group with the `'...'::type` form.
  - Dollar-quoted, bit, hex, national and Unicode strings are replaced, so one
    statement no longer makes one group per value.
  - Column numbers in `ORDER BY`, `GROUP BY` and `DISTINCT ON` are kept, so
    `ORDER BY 1` and `ORDER BY 2` are two groups. The other placeholders of such a
    statement get new numbers: `GROUP BY 1 LIMIT 5` ends in `LIMIT $1`, not `$2`.
  - New placeholders start after the highest `$n` of the statement.
  - A signed number is one literal everywhere, so `x > -5` and `x > 5` are one
    group. This includes `LIMIT -1`, `arr[-1]`, `SET x = -1` and `(-5)::int`.
  - The body of `CREATE FUNCTION` is kept, also when it is in single quotes.

  Only statements with one of these forms get a new fingerprint. For them, the
  extension tables and the exporter start a new row or series next to the old one,
  and a `diff` against an older file shows one removed and one new query. Existing
  data is not converted. (#97)

### Fixed

- Extension `hook` mode no longer makes parallel queries fail with
  `could not find key ... in shm TOC`. (#83)
- **Extension `hook` mode captures queries in every load order.** Before, it captured nothing
  when `pg_stat_statements` or an active `auto_explain` was listed before `pg_plansight` in
  `shared_preload_libraries`, and `plansight_check()` reported only the `auto_explain` case.
  The code `hook.auto_explain_first` of `plansight_check()` is removed. (#126)
- `pg_stat_statements` counts buffers and WAL again when it is listed after `pg_plansight`.
  Before, these columns stayed at 0 for the queries that the extension captured on
  PostgreSQL 12 to 18. (#126)
- The extension's background worker no longer restarts the server again and again when a log
  entry crashes it: it skips that entry. An SQL error no longer ends the worker, and it reads
  at most 8 MiB of the log at a time. (#92)
- When the extension's capture ring is full, queries skip the plan capture and its cost. The
  worker empties the ring earlier, and does not capture its own statements. (#98)
- A cancel or statement timeout that arrives while the extension renders a plan now stops the
  statement. Errors that pass through the extension keep all their fields, such as the
  constraint name. (#101)
- On a standby server, `hook` mode does no capture work and `plansight_check()` no longer fails.
  `plansight_check()` reports `auto_explain` as active only when the library is loaded. (#101)
- `plansight_check()` reads `compute_query_id` and quoted `shared_preload_libraries` entries
  correctly. (#56)
- **One query group per statement on PostgreSQL 16 and later.** The parser added
  the `Query Parameters:` line to the query text, so each set of parameter values
  became its own group. The new group has a different fingerprint, so it does not
  continue the history of the old ones. (#95, #99)
- **Multi-line queries in text logs keep their exact text.** The parser kept the
  tab that PostgreSQL adds to each log line. The fingerprint changes for a query in
  which a dollar-quoted string, a `U&'...'` string or a quoted identifier spans
  lines, and for a multi-line query that does not parse. (#95, #99)
- **Entries no longer disappear** when a line of a multi-line query opens a `[` or
  `{` without closing it. The parser now logs a warning when it drops entries. (#95, #99)
- A log with only auto_explain entries no longer loses one entry per 256 MiB. The size limit
  for one entry counted the entries before it too. (#112)
- **Text and JSON plans give the same node types and findings.** Outer, semi and
  anti joins, `HashAggregate`, `GroupAggregate` and `Gather` were not recognised in
  text plans, and JSON plans had no buffer, WAL or sort findings. Hash aggregates
  that spill to disk are now reported. The plan shape of affected queries changes,
  so each of them can report one plan change after the upgrade. (#89)
- Text plans: a node marked `(never executed)` has zero time, rows and loops, as in JSON
  plans. So the scan analyzer no longer reports a large sequential scan for a node that
  never ran. Findings that use only the planner's estimates can still name such a node. (#118)
- For JSON logs, the plan tree shows the details of a node in the order of the log. Before,
  the order of some lines changed each time the TUI started. (#125)
- Regression detection no longer reports regressions in stable latencies. It needs a
  statistically significant slowdown. (#90, #100)
- Plan analyzers no longer report cartesian products, wrong row estimates, dominant nodes and
  startup costs on healthy plans. The severity of inefficient filters is correct inside loops
  and parallel workers, which can add findings. (#96, #100)
- The complexity score, the metadata and the Insights tab show the tables, joins and conditions
  of `INSERT`, `UPDATE` and `DELETE`. Before, they showed 0 tables and a score of 0. (#108, #115)
- Error messages of the CLI include the cause. (#87)
- Importing a redacted file keeps the original query fingerprints. Before, every
  query without text got the same one. (#91)
- Exports store when the slowest execution ran (`plan_timestamp`). Before, an
  imported plan showed the time of the last execution. (#91)
- The exporter rejects invalid configuration values at the start. (#56)

### Security

- **Long SQL no longer crashes the process.** A long operator chain, a long
  `UNION` chain, or many joins without a condition overflowed the stack. In the
  extension, any role could restart the whole server this way, and one such query
  in the log crashed the CLI, the exporter and the log-mode worker. Statements over
  256 KiB, 1,500 chained operators, 100 joins, or 16 joins without a condition are
  now treated as SQL that does not parse: they are grouped by their exact text.
  The fingerprint of such a statement can change. (#86)
- **`--redact` no longer leaves literal values in the output.** It kept values from
  statements that do not parse, from statements with more literals than the
  parameter limit, and from forms such as `DATE '...'`. Check redacted files that
  you shared before. Redaction now checks every token: a remaining string becomes
  `'?'`, a remaining number becomes `0`, and text that does not parse is dropped. The
  normalized SQL is left out when PostgreSQL can read a string or a comment in another way
  than the parser. (#91, #109, #116, #121)
- `--redact` renames the databases to `database_1`, `database_2` and so on. Before, a
  redacted file contained their names when `log_line_prefix` has `%d`. Each file has its own
  numbers, so `diff` compares redacted files correctly only when both contain the same
  databases, and prints a warning when they do not have the same number of them. (#109, #116)
- `PUBLIC` can no longer execute `plansight_format` and `plansight_fingerprint`. Roles that
  are not superusers and call them need `GRANT EXECUTE`. (#92)
- The exporter does not connect again without encryption after a TLS or authentication error
  under `sslmode=prefer`, and its debug output does not contain the password of the DSN. (#56)

### Library changes

These changes matter only if you use the crates in your own code.

- New: `AnalysisEngine::analyze_query`, `AnalysisContext::for_query`,
  `WorkloadImpactContext::for_query` and `total_db_time_ms` analyze the plan of a query group
  with its workload statistics. (#122)
- The shared PostgreSQL client is in the new `pg-plansight-pg-client` crate. (#69)
- The parser delivers a `PlanEntry` instead of a finished `QueryPlan` to a
  `PlanSink`; `PlanEntry::into_query_plan` builds the plan. `LogEntryParser`,
  `FingerprintCache`, `MAX_FINGERPRINT_CACHE_ENTRIES`, `PlanSource::Text::plan_lines`,
  `QueryPlan::plan_text`, `plan_lines` and `as_text_plan`, the fingerprint cache of
  `PostgreSQLLogParser`, `impl PlanSink for Vec<QueryPlan>`,
  `PlanFactory::create_json_query_plan_from_struct` and `ContinuationOutcome::error` are
  removed. Use `QueryPlan::raw_plan` for the plan text. In `TextPlanBuilder` and
  `JsonPlanBuilder`, `finalize` is now `finish`; in `TextPlanBuilder`, `add_line` is now
  `push_line` and `content_lines` is now `plan_text`. (#112)
- `QueryGrouper::fold` with a `QueryPlan`, and `get_processed_queries`, group by the
  `normalized_query` of the plan. Before, they normalized `query_text` again. A plan whose
  `normalized_query` you changed goes into another group than before.
  `QueryGrouper::fold_and_identify` also returns the fingerprint. (#112)
- `ParsedPlan::from_text_plan` and `from_json_plan` parse a plan, and
  `PlanEntry::from_stored` followed by `into_query_plan` builds a `QueryPlan`. Use
  `PlanEntry::build` if you already have the normalized and formatted query, and
  `JsonPlan::from_text` for a JSON plan document. These items are removed (#119):
  - `TextPlanParser`, `JsonPlanParser`, `PlanFactory` and `detect_plan_format`.
  - In `parsing`: `PlanFormat`, `ParseMetadata`, `ParsedPlanResult`, `PlanParserCore`, the
    trait `PlanParser`, and the modules `factory`, `json_parser`, `parser_trait` and
    `text_parser`. `PlanSourceFormat` is now only in `models`.
  - `PlanParser::parse_plan_from_lines` and `parse_query_plan`, and the fields
    `PostgreSQLLogParser::plan_parser` and `RegexPatterns::placeholder_regex`.
  - In the TUI library: `PlanNodeRenderer::extract_table_from_description` and
    `extract_index_from_description`.
- `PlanParser::parse_plan` and `ParsedPlan::from_text_plan` accept lines that are
  indented with tabs or no-break spaces, as in a log. (#119)
- `JsonPlanNode::properties` is an `indexmap::IndexMap` and not a `HashMap`. (#125)
- `parse_multiple_files_with_prefix_async` is now `parse_multiple_files_with_format_async`
  and takes a `LogFormat`. (#107)
- `LiteralInfo.position` is the number of the placeholder, not the count of literals. (#97)
- `looks_parameterised` is removed. Use `sql_analysis::redact_sql`. `ProcessedQuery` and
  `ExportedQuery` have one new field each. (#91)
- The exporter's `MetricsBackend` trait takes one typed call per query group. (#105)

### Upgrading the extension

- **The new version deletes stored statistics above the default limits.** It keeps the 10,000
  most recently seen statements and 90 days of hourly history, and deletes the rest soon
  after the restart that loads it. This happens even before you run `ALTER EXTENSION`. To
  keep all data, set `plansight.max_statements = 0` and
  `plansight.histogram_retention_days = 0` in `postgresql.conf` before that restart. (#104)
- Run `ALTER EXTENSION pg_plansight UPDATE` in each database after restarting onto
  0.3.0. The update adds `plansight.query_drift` and `plansight.drifting_queries` and runs
  the configuration check. Until the update runs, the new module captures statistics as
  before and skips drift scoring.
- The update from 0.2.0 drops `plansight.metrics_capture` and
  `plansight_capture_stats()` and creates them again. If one of your views uses them, the
  update fails with `cannot drop view plansight.metrics_capture because other objects depend
  on it`, and 0.2.0 stays as it was. Drop your view, run the update, and create your view
  again. Privileges that you granted on these two objects are lost: grant them again. (#101)

## [0.2.0] - 2026-10-18

### Added

- **Database label.** The CLI (`--log-line-prefix`), the exporter
  (`log_parsing.log_line_prefix`) and the extension read the database from `%d` in
  the server's `log_line_prefix`. Without `%d` every query is labelled `unknown`
  and a warning is printed. Export format 3 records `database` per query;
  `filters.include_databases` works again (needs `%d`) and `exclude_databases` is new.
  The extension keys `plansight.statements` and `query_histogram` by
  `(fingerprint, database)`; rows upgraded from 0.1.0 get `current_database()` (`unknown` when `capture_mode` is `log`).
  The TUI query list gains a Database column when any query has one. The exporter's
  first/last-seen state is kept per `(normalized_query_hash, database)`; its existing
  state rows move to `unknown`.
- **Metrics views** `plansight.metrics`, `metrics_latency_buckets`, `metrics_recent`
  and `metrics_capture`, readable by `pg_read_all_stats`, with a fixed latency
  histogram and a short per-minute window (`plansight.metrics_window_minutes`,
  default 15).
- **Exporter `[postgres]` source** exposing those views as `<namespace>_ext_*`
  Prometheus metrics, restart-safe because values are absolute.
- **Install-time checks.** `plansight_check()` returns a stable `code` per finding and
  runs at `CREATE EXTENSION` and `ALTER EXTENSION UPDATE`: warnings and info reach the
  client, and an error-level finding (capture on but unable to work) aborts the statement.
  `pg-plansight-exporter check-config` reports the shared `log_line_prefix` findings and
  exits non-zero on an error.
- Run `ALTER EXTENSION pg_plansight UPDATE` right after restarting onto 0.2.0: until then
  the new module's writes fail against the 0.1.0 columns. The update rewrites both
  tables under an exclusive lock.
- `plansight_pgss_view()` now adds `plansight.statements_with_pgss` to the extension, so a plain `DROP EXTENSION pg_plansight` removes it.
- `plansight_fingerprint(sql)` SQL function returning the grouping fingerprint of a statement.
- **PostgreSQL 12 support for the extension.** pgrx 0.19 dropped PG12, so it
  builds from a sibling manifest (`crates/pg_extension/pg12`) pinned to pgrx
  0.13.1 over the same sources. On PG12 (as on PG13) there is no core queryId,
  so statements are fingerprinted from their text.
- **Extension packages need glibc 2.17** (RHEL/CentOS 7 and newer). They are built on
  Ubuntu 18.04 and linked by zig against glibc 2.17 symbol stubs, with PostgreSQL
  compiled from source, so they install on CentOS 7, Debian 9, Ubuntu 16.04 and
  newer (RPMs target the PGDG `/usr/pgsql-N` layout) (previously glibc 2.38
  with no declared floor). The release also install-tests the PG12–15 packages
  on `ubuntu:18.04` with the module preloaded, and runs the end-to-end package
  tests on CentOS 7, Ubuntu 16.04 and Debian 9. Local equivalent:
  `just ext-package-bionic <pg>`.
- **Woodpecker pipelines** (`.woodpecker/`) mirroring the release workflow.
- **Export format version 3.** Exports now carry a `format_version` field, a
  per-query `plan_format`, and `database` (when `%d` is present in
  `log_line_prefix`). Import rejects a file whose `format_version` is newer
  than the reader understands; format versions 1 and 2 (including 0.1.0 exports
  written before `format_version` existed) still load unchanged.
- **Streaming query grouping** (`QueryGrouper`). Each plan is folded into its
  query group as it is parsed and then dropped, so peak memory is driven by the
  number of distinct query shapes plus 24 bytes per execution instead of the
  execution count times the size of a plan (~4.4 KB each). On a 34 MiB synthetic
  log of 50,000 plans across 500 shapes, peak falls from 265 MiB to 7.6 MiB
  (35x); at 20 shapes, 98x. It is also ~13-15% faster on such a log, from the
  reduced allocator traffic (the gain holds with the benchmark's arm order
  reversed). A log in which nothing groups — every query a distinct fingerprint
  — is the case this cannot help: memory falls only 1.4x and the run is no
  faster, so a warning is logged once 50,000 distinct fingerprints are retained.
  `cargo run --release -p pg-plansight-core --example mem_pipeline` reproduces the measurement.
  The threshold is overridable per grouper (`with_group_warn_threshold`) for
  embedders under tighter limits than a CLI.
- **`--since`/`--until` now bound memory, not just results.** The window is
  applied while folding, so an out-of-window plan is never retained. Previously
  every plan of every file was materialized and *then* filtered, which made the
  documented advice to narrow the window useless against an out-of-memory abort.
- **`GET /ready`** reports whether a collection cycle has succeeded within three
  poll intervals (503 otherwise), and the HTTP listener now starts regardless of
  which metrics backend is configured. Previously it only started when
  `"prometheus"` was in `metrics.backends`, so an OpenTelemetry-only deployment
  had no HTTP surface at all and nothing for a probe to hit. `/health` remains
  an unconditional liveness check.
- `log_parsing.max_read_bytes_per_cycle` (default 64 MiB) caps how much unread
  content one poll cycle ingests from a file. The hold-back read allocated the
  entire unread range in a single `Vec`, so a restart against a log that grew
  while the daemon was down allocated the whole backlog at once — and an
  allocation failure in Rust aborts the process, repeating on every restart.
  The remainder is deferred to the next cycle, so nothing is skipped; 0 restores
  the old unbounded behaviour.
- `pg-plansight --redact` omits query text, formatted text, plan text, and
  host/user metadata from a JSON export, keeping fingerprints and statistics.
  Use it when an export leaves the host: query and plan text both embed literal
  values.
- `pg-plansight-exporter check-config` validates a config file and exits
  non-zero with a diagnostic. Replaces the `--dry-run` / `--check-config` flags
  the docs referenced but which never existed.
- `pg-plansight-core` ships a README (also its crate-level docs, with a tested
  example). The published crates carry the `LICENSE` and leave tests and
  packaging inputs out of their crates.io source.
- `plansight_check()` reports `auto_explain` preloaded *before* `pg_plansight`,
  which silently disables hook capture entirely.
- Documented extension rollback in `docs/INSTALLATION.md`, including the
  ordering hazard: removing the package while the library is still in
  `shared_preload_libraries` prevents PostgreSQL from starting.

### Changed

- **The CLI and exporter are static musl binaries.** Packages for all four
  architectures carry no libc dependency and run on any Linux, including old
  glibc releases and Alpine. On musl the binaries use mimalloc, which parses
  logs about 25% faster than the previous glibc build (musl's own allocator is
  about 30% slower). The static exporter resolves hostnames through
  `/etc/hosts` and `/etc/resolv.conf` only, ignoring `/etc/nsswitch.conf`.
  The extension still needs glibc, because it runs inside PostgreSQL's process
  and must use PostgreSQL's C library.
- The grouping fingerprint is now an xxh3 hash of the normalized text instead of Rust's `DefaultHasher`, whose algorithm is not guaranteed stable across toolchains. `ALTER EXTENSION pg_plansight UPDATE` re-keys existing `plansight.statements` and `query_histogram` rows, merging rows that now share a fingerprint. `pg-plansight --export` files from earlier versions keep their old `query_hash` values.
- The exporter's `normalized_query_hash` label is now that same fingerprint, matching the CLI export's `query_hash` and the extension's `plansight.statements.fingerprint`, so the three can be joined. The exporter's label values are unchanged from 0.1.0 (it already hashed the normalized text with xxh3); the CLI export and the extension now match them.

### Breaking

- **All-literal `IN (...)` lists collapse to a single placeholder**, so
  `IN (1,2,3)` and `IN (1,2,3,4)` are one query group. Every distinct list
  length was previously its own fingerprint, which fragments ORM batch loads
  into hundreds of groups — each also an extra Prometheus series and another
  row competing in the top-N view. `pg_stat_statements` collapses these the
  same way. Query hashes for such queries change, so historical series will not
  line up across the upgrade.
- **Metric label rename: `file_path` → `log_path_pattern`** on
  `pg_plansight_logs_parsed_total` and `pg_plansight_parse_errors_total`. The
  label now carries the configured glob rather than the concrete filename.
  Rotation schemes such as `log_filename = 'postgresql-%Y-%m-%d.log'` minted a
  new label value every rotation, and Prometheus client label sets are never
  evicted — so these two families grew without bound for the daemon's whole
  lifetime (the cardinality limiter only ever covered `normalized_query_hash`).
  **Dashboards and alerts selecting on `file_path` must be updated.** Per-file
  detail remains in the log output.
- **Unknown config keys are now rejected.** A typo such as `poll_intervall` was
  silently ignored and the default used — and a SIGHUP reload still logged
  "Configuration reloaded successfully". This will refuse to start a config that
  previously "worked"; run `check-config` before restarting.
- **`[pushgateway]` is removed.** It was never wired up: `PushgatewayClient` was
  only ever constructed by its own unit test, so the section did nothing, while
  a *partial* section was a hard startup failure on a no-op feature. The section
  is tolerated with a warning for one release, then dropped.
- **Extension capture defaults changed.** `plansight.min_duration_ms` now
  defaults to `1` (was `0`) and `plansight.sample_rate` to `0.8` (was `1.0`).
  The old defaults ran a full `EXPLAIN (ANALYZE, BUFFERS, WAL, SETTINGS)` on
  every statement while the capture ring could only retain a fraction of them.
  Set them explicitly to restore exhaustive capture.
- The exporter now **exits non-zero** when the metrics server or scheduler dies
  (previously exit 0). Supervisors configured with `Restart=on-failure` will
  now see these as failures, which is the intended behaviour.
- **Library API: plans are grouped during parsing, not after.**
  `ParseProgress::Complete` now carries a `GroupedPlans` (grouped map plus plan
  count) instead of a `Vec<QueryPlan>`; `ProcessedQuery::execution_indices` is
  removed, since the group's own `statistics.executions` carry everything the
  regression engine reads; and `PostgreSQLLogParser::analyze_regression` takes
  `&[ExecutionRecord]` rather than `&[&QueryPlan]`. `parse_*_with_progress` and
  `get_processed_queries` are unchanged for callers that genuinely want the
  individual plans.

### Performance

- **SIMD byte scanners in the parse hot path — 1.49x end-to-end.** Portable
  [`fearless_simd`](https://crates.io/crates/fearless_simd) kernels (no
  `unsafe`; SSE2 on x86_64, NEON on aarch64, scalar elsewhere) replace the regex
  probes that dominated the log-scanning loop, with exhaustive sweep tests
  pinning each kernel against its scalar oracle. Core benchmarks are now
  measured continuously with CodSpeed.

### Fixed

- **Disk spills reported "using 0 kB".** PostgreSQL packs several fields onto
  one text plan line (`Sort Method: external merge  Disk: 524288kB`,
  `Heap Blocks: exact=100 lossy=900`, `Buckets: 1024  Batches: 4`), and the
  generic first-colon split swallowed the tail into the first key. `Sort Space
  Used`, `Sort Space Type`, `Batches` and `Heap Blocks: lossy` therefore never
  existed on text plans — the format auto_explain emits by default — so the
  spill size was always 0, its size-based severity escalation could never fire,
  and the hash-batch and lossy-bitmap rules were dead. PostgreSQL's JSON
  spellings (`Exact Heap Blocks`, `Hash Batches`, …) are now aliased onto the
  same keys, so both formats agree.
- **PG18 JSON plans were silently dropped.** PostgreSQL 18 prints `Actual Rows`
  as a per-loop *average* with decimals when `loops > 1`. Deserializing into an
  integer made serde reject the whole document, which the state machine then
  demoted to plain query text — so with `auto_explain.log_format = json` on
  PG18, every plan containing a nested-loop node vanished from the analysis
  with only a warning.
- **Group standard deviation used the population divisor** (N) while the
  function it documents itself as matching uses the sample divisor (N-1).
  This is the value that reaches `std_dev_ms` and the export; small groups —
  which is what slow queries usually form — were understated by up to ~30%.
- **A zero baseline produced an infinite "Critical" regression.** The basic
  regression path divided by the first-half average without a guard, so a
  first half of all-zero durations reported `+inf%` at maximum confidence.
  Not hypothetical: `auto_explain.log_min_duration = 0` makes
  `duration: 0.000 ms` entries routine.
- **Heap-fetch ratio was inflated by the loop count.** `Heap Fetches` is
  cumulative across loops while `rows=N` is the per-loop average, so the ratio
  on the inner side of a nested loop was overstated by a factor of `loops`,
  producing false "visibility map" findings.
- **Seasonality was detected in logs that do not span full days.** Unobserved
  hours were treated as `0.0` and the mean divided by a fixed 24, understating
  the mean and inflating the variance — so business-hours-only traffic reported
  a "significant daily pattern" that was an artefact of the missing buckets.
- **Exports were not reproducible.** Groups with equal total duration came out
  in the iteration order of a randomly-seeded hash map, so two runs over the
  same log produced byte-different JSON that could not be diffed or checksummed.
  Ties now break on the query hash.
- **A single byte could abort an entire parse run.** The timezone-offset parser
  sliced by byte index while measuring length in bytes; `regex`'s Unicode-aware
  `\d` admits multi-byte digits, so one such character panicked the rayon
  worker and failed the whole run.
- **Packaged installs could not start.** The systemd unit's `ExecStart` was
  rejected by clap, and `postinst`/RPM scriptlets generated a `config.toml`
  using sections that do not exist in the schema. The RPM's maintainer
  scriptlets were never wired into its metadata at all.
- The exporter now handles **SIGTERM**, so `systemctl stop` runs the metric
  flush instead of dropping up to a full OTel export interval.
- `RUST_LOG` unset no longer means an effective log level of ERROR.
- `pg_plansight_exporter_up` now tracks the most recent cycle's outcome instead
  of being set to 1 once at construction and never updated — any alert on it was
  previously decorative. Note that liveness is properly expressed by Prometheus's
  own synthetic `up{job=...}`; for "is it keeping up", alert on staleness of
  `pg_plansight_last_successful_parse_timestamp`.
- `process` and `process-rest` now reject an empty `metrics.backends` like
  `daemon` always did. They previously built an empty composite backend that
  discarded every metric while still advancing checkpoints to EOF, so a backfill
  silently consumed the backlog into nothing.
- systemd unit: `StartLimit*` moved to `[Unit]` (systemd ignored them in
  `[Service]`, so the crash-loop brake did not exist), `AF_UNIX`/`AF_NETLINK`
  allowed so hostname resolution works, `ReadOnlyPaths` made tolerant of paths
  absent on RHEL, memory ceilings added, and the state-db environment variable
  corrected to the one the binary reads.
- Releases are now gated on a green tree and on the package-installation tests,
  and carry a `SHA256SUMS` file.
- **RUSTSEC-2026-0204** (invalid pointer dereference in `crossbeam-epoch`,
  reached via `rayon-core` — the parser's hot path) and the `quick-xml` DoS
  advisories RUSTSEC-2026-0194/0195 are resolved by dependency updates. A new
  `cargo-deny` CI job now gates advisories, licenses and sources over both
  workspaces.
- `pg-plansight` and `pg-plansight-exporter` declared `pg-plansight-core` by
  path with no version, so neither crate was actually publishable despite
  carrying publishable metadata.
- **Every v0.1.0 package declared the wrong libc dependency.** `$auto` let
  `dpkg-shlibdeps` derive it, and only one architecture came out usable: amd64
  demanded `libc6 (>= 2.39)` because the release was built natively on an
  Ubuntu 24.04 runner — a correct dependency for that binary, which genuinely
  cannot load on glibc 2.36, but a binary that should never have been built
  that way; arm64 and armhf declared no libc dependency at all, because a
  cross-compiled binary gives `dpkg-shlibdeps` nothing to inspect, so they
  installed anywhere and failed at exec; and i386 named
  `libc6-i386`/`lib32gcc-s1` — amd64-multilib package names that do not exist
  on a real i386 system, making that package uninstallable on its own
  architecture. The CLI and exporter are now static musl binaries (see
  Changed) and their packages need no libc at all; `just validate-static`
  fails the release if a shipped binary links any shared library.
- **The extension packages declared no libc floor at all**, and their module is
  built natively against each PostgreSQL major's server headers, so on the
  Ubuntu 24.04 runner it acquired a hard `GLIBC_2.38` requirement. `dpkg`
  installed it on Debian 12 without complaint and the module then failed to
  load — and with `pg_plansight` in `shared_preload_libraries`, that stops the
  cluster from starting. They are now built in an Ubuntu 18.04 container,
  declare `libc6 (>= 2.17)` / `glibc >= 2.17`, and are checked by
  `just validate-glibc-ext`.
- **The exporter package would not install on Debian 13 or Ubuntu 24.04.**
  Replacing `$auto` with an explicit dependency list made that list the only
  source of truth, and it omitted `adduser`, which `postinst` calls under
  `set -e`. `adduser` is Priority: important and absent from both base images,
  so the install aborted with exit 127 and left the package half-configured.
  `adduser` and `passwd` are now declared.
- **The default configuration was not installed on minimised systems.** The
  postinst installs its template from disk, and the template shipped under
  `/usr/share/doc`, which every Ubuntu container image strips by default with
  `path-exclude=/usr/share/doc/*` — so the package installed cleanly, the
  postinst warned into a log nobody reads, and the service had no config. The
  template now ships at `/usr/share/pg-plansight-exporter/example.toml`, and
  the DEB install test runs with that exclusion in place so the case is
  covered.
- **The extension had no `ALTER EXTENSION … UPDATE` path.** `default_version`
  tracks the crate version, so bumping it without an upgrade script strands
  every installed cluster on "no update path from version 0.1.0 to version
  0.2.0", recoverable only by `DROP EXTENSION` — which discards all captured
  statistics. `sql/pg_plansight--0.1.0--0.2.0.sql` now ships (migrating the
  schema to `(fingerprint, database)` with xxh3 fingerprints, adding
  `plansight_fingerprint()`, updating `plansight_check()`, and adding
  `latency_buckets` and the `plansight.metrics*` views), and `version-check.yml`
  now fails a build whose version has no script targeting it.
- **Upgrading left the exporter unable to start.** v0.1.0's post-install script
  wrote a `config.toml` using `[logs]`/`[database]` sections that are not in the
  schema, and both `dpkg` and `rpm` preserve an existing config across an
  upgrade — so the unusable file survived and the service kept failing, now with
  a stricter error since unknown keys became fatal. The post-install scripts
  validate the config with `check-config`, and move a rejected one to
  `config.toml.unusable-<timestamp>` before installing the shipped default.
  Nothing is deleted.
- **A reinstall left the exporter installed but disabled.** `[ -z "$2" ]` is
  not "first install": after `dpkg -r` the package sits in `rc` state and dpkg
  still passes the old version, so a later install — or
  `apt-get install --reinstall`, which INSTALLATION.md documents as the repair
  step — skipped `enable` and left a silent daemon. Enabling now goes through
  `deb-systemd-helper`, which is idempotent and still honours an operator who
  disabled the unit. On the RPM side `dnf reinstall` passes `$1 = 2` and so was
  treated as an upgrade; it is now handled.
- **`prerm deconfigure` stopped and disabled the service.** `deconfigure` means
  the package stays installed and will be reconfigured, so this left the unit
  down with nothing to bring it back.
- **The RPM destroyed configuration and state on removal.** rpm has no
  `remove`/`purge` distinction, and `dnf remove` deleted the hand-edited
  config, the `.unusable-*` backups and the SQLite checkpoint database, while
  the DEB path preserved all of it. Removal now keeps them and prints how to
  delete them.
- **Repairing two unusable configs in the same second destroyed the first
  backup.** `date` has one-second granularity and `mv` overwrites; backup names
  are now made unique.
- **`conf-files` named a file the package does not ship.** `dpkg-deb` refuses
  to build such a package outright and lintian reports it as an error; only
  cargo-deb's hand-rolled assembly allowed it. dpkg recorded a `newconffile`
  placeholder that never resolved, so the declaration bought nothing while
  setting a trap for the day the file was added to `assets`. Removed; the file
  stays postinst-managed and is still deleted on purge.
- **Upgrading the exporter package left the service stopped.** The DEB `prerm`
  ran `systemctl stop` *and* `systemctl disable` on its `upgrade` arm, and
  `postinst` only ran `enable` -- so a package upgrade stopped monitoring and
  nothing started it again. The RPM was worse: rpm runs the old `%preun` *after*
  the new `%post`, and `pre_uninstall_script` had no `$1` guard at all, so an
  upgrade left the service stopped **and** disabled. `prerm`/`pre_uninstall`
  now act only on real removal, `enable` runs only on a first install (so an
  upgrade no longer overrides an administrator who disabled the unit), and the
  upgrade restart is a `try-restart` placed where each format runs it last --
  `postinst` for DEB, `post_uninstall_script` for RPM. A running exporter picks
  up the new binary; a deliberately stopped one stays stopped. The DEB job now
  proves both on real systemd. `postrm` also stopped announcing "Plansight
  Exporter removed" in the middle of a successful upgrade.
- **The extension's container builds installed the wrong cargo-pgrx.**
  `Dockerfile.bionic` (which backs `just ext-package-bionic`, the documented way
  to build extension packages locally) and `Dockerfile.bench` were previously
  out of sync with the crate's `pgrx = "=0.19.1"` pin; cargo-pgrx refuses to
  build a crate pinned to a different pgrx. `version-check.yml` now fails when
  any cargo-pgrx pin disagrees with the crate — including the two documentation
  pages, which additionally used a caret requirement that would break the moment
  0.19.2 is published.
- Package installation is tested on arm64 as well as x86_64, for the DEB, RPM
  and extension packages alike. Testing only x86_64 is how the dependency
  problems above shipped unnoticed. RPM automatic requirement discovery is now
  disabled outright rather than only when `ldd` is missing: it cannot read a
  cross-compiled binary, so it produced meaningful output for one architecture
  and silence for the other three.
- Documented download URLs were wrong. Release assets carry a package revision
  (`pg-plansight_0.2.0-1_amd64.deb`), so substituting only the version into the
  documented URL returned a 404. The supported-distribution list has been
  corrected to what the packages actually accept.

## [0.1.0] - 2026-07-19

Initial public release.

### Added

- **TUI (`pg-plansight`)** — interactive terminal interface for analyzing
  PostgreSQL `auto_explain` logs: query plan browsing, grouping of similar
  queries, aggregate timing statistics, and sortable results (count, mean, min,
  max, stddev). Copy SQL or execution plans to the clipboard.
- **Log parsing engine (`pg-plansight-core`)** — parallel parsing of `text` and
  `json` `auto_explain` formats, support for gzip/bzip2 compressed logs, file
  globbing, and `--since` / `--until` time filtering. The core is feature-gated
  (`parallel`, `file-io`, `regression-analysis`) so it can be embedded without
  heavy or unsafe dependencies — the extension links a minimal build.
- **Analysis** — index usage, row-estimation accuracy, scan analysis, join
  analysis, buffer usage, parallelization, startup cost, and query-pattern
  analyzers, plus regression detection across executions. Additional analyzers:
  sort-memory, filter-efficiency, index-efficiency, plan-shape,
  estimation-health, and a SQL anti-pattern analyzer. The basic regression
  engine is always available; the statistical (statrs) detector is behind the
  `regression-analysis` feature.
- **Export / import** — persist analysis results as JSON for archiving and
  sharing, and re-open them without re-parsing (`--export` / `--import`).
- **Prometheus exporter (`pg-plansight-exporter`)** — background daemon that
  continuously monitors log files and exports metrics to Prometheus and/or
  OpenTelemetry, with SQLite-backed state tracking and systemd integration.
  Derived metrics include per-query coefficient of variation, total-time share,
  and p95/p99 latency, plus first-seen / last-seen gauges per query group.
- **PostgreSQL extension (`pg_plansight`)** — pgrx-based in-database capture of
  cumulative query statistics (PostgreSQL 13–18), queryable via SQL views with
  tunable capture overhead. Cumulative stats include coefficient of variation
  and SLO-breach counts alongside the timing aggregates.
- **Packaging** — `.deb` and `.rpm` packages for the CLI (x86_64, aarch64,
  armv7, i686) and per-PostgreSQL-major extension packages (13–18, x86_64 and
  arm64), built and smoke-tested on tagged releases.

### Notes

- Minimum Supported Rust Version (MSRV): Rust 1.96.
- The extension is built with pgrx 0.19.1.

[Unreleased]: https://github.com/egeapak/pg-plansight/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/egeapak/pg-plansight/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/egeapak/pg-plansight/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/egeapak/pg-plansight/releases/tag/v0.1.0
