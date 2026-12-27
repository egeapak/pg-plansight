# SQL objects reference (pg_plansight extension)

Every table, view, and column in the `plansight` schema, with example rows.
The objects are created by `crates/pg_extension/sql/schema.sql` (shipped via
`extension_sql_file!` at `lib.rs:19`); `statements_with_pgss` is created at
runtime by `plansight_pgss_view()`. (The TUI does **not** read these — it is a
standalone log-file analyzer sharing only the `pg_plansight_core` library.)

The examples below use one consistent dataset of two query groups:

- **A** — a point query `SELECT * FROM orders WHERE id = $1`, 2 captured calls.
- **B** — an OLAP query `SELECT customer_id, count(*) FROM orders GROUP BY customer_id`, 1500 captured calls.

---

## Tables

### `plansight.statements`

The cumulative per-fingerprint store (one row per distinct query shape per database), folded
in by a single UPSERT per ingest batch. This is the source of truth; the views
below derive from it.

| Column | Type | Description |
|--------|------|-------------|
| `fingerprint` | `text` **PK** part | Stable fingerprint of the normalized query: xxh3 of the normalized text from the core normalizer, the same id as `plansight_fingerprint(sql)`, the CLI export's `query_hash` and the exporter's `normalized_query_hash`. |
| `database` | `text` **PK** part | Database the statement ran in: `current_database()` for hook capture; for log ingest the `%d` of the server's `log_line_prefix`, or `unknown` when the prefix has no `%d`. Rows upgraded from 0.1.0 get `current_database()`, or `unknown` when `capture_mode` is `log`. Appears second-to-last in the column list (before `latency_buckets`). |
| `query_id` | `bigint` | Core `compute_query_id` of the representative execution, to join `pg_stat_statements`. `NULL` on PG12/PG13, when `compute_query_id` is off, or for log-mode ingest. Meaningful only within the DB that produced the representative plan (queryId embeds relation OIDs). |
| `normalized_query` | `text` | Query with literals parameterized (`id = $1`). |
| `representative_sql` | `text` | The slowest-seen example query, raw. Pretty form is derived on demand via `plansight_format()` (needs `EXECUTE`, which `PUBLIC` does not have). |
| `representative_plan` | `text` | Raw `EXPLAIN` text of the slowest-seen execution. Empty for stats-only (`capture_plan=off`) captures. |
| `calls` | `bigint` | Cumulative count of **captured** executions (additive). With `sample_rate<1` this is the sampled count, not the true total. |
| `total_time_ms` | `double precision` | Sum of captured durations (additive). |
| `sum_sq_time_ms` | `double precision` | Sum of squared durations — lets the summary view derive a population stddev without storing every execution. |
| `min_time_ms` | `double precision` | Fastest captured execution (merged with `LEAST`). |
| `max_time_ms` | `double precision` | Slowest captured execution (merged with `GREATEST`); also gates when the representative plan/analysis is replaced. |
| `first_seen` | `timestamptz` | Earliest captured execution (merged with `LEAST`). |
| `last_seen` | `timestamptz` | Latest captured execution (merged with `GREATEST`). |
| `slo_breaches` | `bigint` | Cumulative count of captured executions slower than `plansight.slo_threshold_ms` (additive). `0` when the GUC is unset/disabled. |
| `complexity` | `jsonb` | Core complexity analysis of the representative plan (see [JSONB columns](#jsonb-columns)). `NULL` for stats-only captures. |
| `metadata` | `jsonb` | Query metadata (operation, table/column/function references, hints). `NULL` for stats-only. |
| `plan_analysis` | `jsonb` | Combined analyzer findings (the data the TUI shows). `NULL` for stats-only. |
| `latency_buckets` | `bigint[]` | Non-cumulative latency bucket counts (one per bound in `plansight.latency_bucket_bounds()` plus an overflow bucket). `NULL` for rows captured before 0.2.0. |

Example (scalar columns):

```
 fingerprint |      query_id       |        normalized_query         | calls | total_time_ms | sum_sq_time_ms | min_time_ms | max_time_ms |        first_seen         |         last_seen
-------------+---------------------+---------------------------------+-------+---------------+----------------+-------------+-------------+---------------------------+---------------------------
 a1b2c3d4    | 4823561902837461023 | SELECT * FROM orders WHERE id=$1 |     2 |          31.0 |          530.5 |        10.5 |        20.5 | 2025-06-25 00:11:04+00    | 2025-06-25 00:41:55+00
 e5f6a7b8    | 9182734615092837461 | SELECT customer_id, count(*) ...|  1500 |       30000.0 |       615360.0 |        16.0 |        42.0 | 2025-06-25 00:02:18+00    | 2025-06-25 01:59:50+00
```

### `plansight.query_histogram`

Per-fingerprint execution histogram, bucketed by hour. Additive across ingests;
the time series behind `query_timeline`, the TUI timeline chart, and (Phase 3)
regression detection.

| Column | Type | Description |
|--------|------|-------------|
| `fingerprint` | `text` **PK** part | Query group. |
| `database` | `text` **PK** part | Database of the group. Together with `fingerprint` a foreign key to `statements` (`ON DELETE CASCADE`). |
| `bucket` | `timestamptz` **PK** part | Hour-truncated bucket start. |
| `calls` | `bigint` | Executions in this fingerprint+bucket. |
| `total_time_ms` | `double precision` | Sum of durations in the bucket. |
| `min_time_ms` | `double precision` | Min duration in the bucket. |
| `max_time_ms` | `double precision` | Max duration in the bucket. |

Example:

```
 fingerprint |         bucket          | calls | total_time_ms | min_time_ms | max_time_ms
-------------+-------------------------+-------+---------------+-------------+-------------
 a1b2c3d4    | 2025-06-25 00:00:00+00  |     2 |          31.0 |        10.5 |        20.5
 e5f6a7b8    | 2025-06-25 00:00:00+00  |   800 |       16000.0 |        16.0 |        41.0
 e5f6a7b8    | 2025-06-25 01:00:00+00  |   700 |       14000.0 |        16.5 |        42.0
```

### `plansight.ingest_offset`

Background-worker bookkeeping (not user-facing): how far each tailed log file has
been consumed, advanced in the same transaction as the stats it produced so
restarts never double-count.

| Column | Type | Description |
|--------|------|-------------|
| `log_path` | `text` **PK** | Absolute path of the tailed log file. |
| `byte_offset` | `bigint` | Bytes consumed so far. |
| `updated_at` | `timestamptz` | Last advance. |
| `attempt_end` | `bigint` | Set while the worker parses, `NULL` otherwise: the end offset of the chunk it is working on. A worker that starts and finds a value knows that the previous one died there, and reads that chunk again one entry at a time. |
| `attempt_entry_end` | `bigint` | Set as well while the worker parses a single entry: the end offset of that entry. If the worker dies there, the next one skips the entry and logs a `WARNING`. |

```
            log_path                  | byte_offset |        updated_at
--------------------------------------+-------------+------------------------
 /var/log/postgresql/postgresql.log   |    104857600|  2025-06-25 02:00:03+00
```

### `plansight.query_drift`

Since 0.3.0. One row per `(fingerprint, database)` with the drift model and its latest
score. The worker writes it while `plansight.drift_enabled` is `on`. Read it through
[`plansight.drifting_queries`](#plansightdrifting_queries).

| Column | Type | Description |
|--------|------|-------------|
| `fingerprint` | `text` **PK** part | Query group. |
| `database` | `text` **PK** part | Database of the group. Together with `fingerprint` a foreign key to `statements` (`ON DELETE CASCADE`). |
| `drift_score` | `double precision` | Latest score, from `0` to `1`. It is `0` during the first 32 updates. A value near `1` means that the query is far from its own baseline. |
| `top_feature` | `text` | The measurement that moved most (list below). |
| `n_updates` | `bigint` | How many batches the model has seen. |
| `model_blob` | `bytea` | Model state (internal format). |
| `updated_at` | `timestamptz` | Last update. |

`top_feature` is one of `log_mean_ms`, `log_p95_ms`, `latency_cv`, `log_plan_cost`,
`row_est_log_err` (planner row estimate error), `shared_hit_ratio`, `log_shared_read`,
`log_temp_blocks`, `log_heap_fetches`, `log_rows_removed_ratio`, `seq_scan_ratio` or
`plan_flip` (the plan shape, a table or an index changed). A name that starts with `log_` means that the model
uses the logarithm of the value.

---

## Views

### `plansight.statements_summary`

The primary human-facing view: every `statements` column **except**
`sum_sq_time_ms` (and `latency_buckets`), plus derived **`mean_time_ms`** and population
**`stddev_time_ms`** = `sqrt(max(0, E[X²] − E[X]²))`.

| Added column | Type | Formula |
|--------------|------|---------|
| `mean_time_ms` | `double precision` | `total_time_ms / calls` |
| `stddev_time_ms` | `double precision` | `sqrt(GREATEST(0, sum_sq_time_ms/calls − (total_time_ms/calls)²))` |
| `cv` | `double precision` | `stddev_time_ms / mean_time_ms` (coefficient of variation; flags unstable latency). `NULL` when mean is 0. |
| `slo_breaches` | `bigint` | Carried from `statements` (cumulative SLO-breach count). |
| `slo_breach_pct` | `double precision` | `slo_breaches / calls` (fraction of captured executions over the SLO). `NULL` when `calls` is 0. |

```
 fingerprint |        normalized_query          | calls | total_time_ms | mean_time_ms | min_time_ms | max_time_ms | stddev_time_ms
-------------+----------------------------------+-------+---------------+--------------+-------------+-------------+----------------
 a1b2c3d4    | SELECT * FROM orders WHERE id=$1  |     2 |          31.0 |        15.50 |        10.5 |        20.5 |           5.00
 e5f6a7b8    | SELECT customer_id, count(*) ...  |  1500 |       30000.0 |        20.00 |        16.0 |        42.0 |           3.20
```
(plus `query_id`, `representative_sql`, `representative_plan`, `cv`, `slo_breaches`, `slo_breach_pct`, `first_seen`, `last_seen`, `complexity`, `metadata`, `plan_analysis`, `database`.)

### `plansight.top_by_total_time`

`SELECT * FROM statements_summary ORDER BY total_time_ms DESC` — same columns,
slowest groups first. The go-to "where is the time going" view.

```
 fingerprint |        normalized_query          | calls | total_time_ms | mean_time_ms | max_time_ms | stddev_time_ms
-------------+----------------------------------+-------+---------------+--------------+-------------+----------------
 e5f6a7b8    | SELECT customer_id, count(*) ...  |  1500 |       30000.0 |        20.00 |        42.0 |           3.20
 a1b2c3d4    | SELECT * FROM orders WHERE id=$1  |     2 |          31.0 |        15.50 |        20.5 |           5.00
```

### `plansight.query_timeline`

`query_histogram` per bucket with a derived mean, ordered by `(fingerprint, bucket)` —
for charting and regression.

| Column | Type | Description |
|--------|------|-------------|
| `fingerprint` | `text` | Query group. |
| `bucket` | `timestamptz` | Hour bucket. |
| `calls` | `bigint` | Executions in the bucket. |
| `total_time_ms` | `double precision` | Sum of durations. |
| `mean_time_ms` | `double precision` | `total_time_ms / calls` (derived). |
| `min_time_ms` / `max_time_ms` | `double precision` | Extremes in the bucket. |
| `database` | `text` | Database of the group. |

```
 fingerprint |         bucket          | calls | total_time_ms | mean_time_ms | min_time_ms | max_time_ms
-------------+-------------------------+-------+---------------+--------------+-------------+-------------
 a1b2c3d4    | 2025-06-25 00:00:00+00  |     2 |          31.0 |        15.50 |        10.5 |        20.5
 e5f6a7b8    | 2025-06-25 00:00:00+00  |   800 |       16000.0 |        20.00 |        16.0 |        41.0
 e5f6a7b8    | 2025-06-25 01:00:00+00  |   700 |       14000.0 |        20.00 |        16.5 |        42.0
```

### `plansight.drifting_queries`

Since 0.3.0. Queries ordered by drift score, highest first. A query appears only after
the worker has scored it.

| Column | Source |
|--------|--------|
| `fingerprint`, `database`, `query_id`, `normalized_query`, `calls`, `mean_time_ms`, `max_time_ms`, `stddev_time_ms`, `cv`, `slo_breach_pct`, `last_seen`, `plan_analysis` | `statements_summary` |
| `drift_score`, `top_feature`, `n_updates` | `query_drift` |
| `drift_updated_at` | `query_drift.updated_at` |

```sql
SELECT normalized_query, mean_time_ms, drift_score, top_feature
FROM   plansight.drifting_queries
WHERE  drift_score > 0
LIMIT  10;
```

### `plansight.statements_with_pgss` (created on demand)

Run `SELECT plansight_pgss_view();` after `CREATE EXTENSION pg_stat_statements`
to (re)create this view. It joins `statements` to `pg_stat_statements` on
`p.queryid = s.query_id` — plansight's plan analysis next to pgss's execution
counters. (Returns `false` + warns if pgss isn't installed.) The view is added to
the extension, so `DROP EXTENSION pg_plansight` removes it.

| Column | Type | Source |
|--------|------|--------|
| `fingerprint` | `text` | `statements` |
| `query_id` | `bigint` | `statements` |
| `normalized_query` | `text` | `statements` |
| `representative_sql` | `text` | `statements` |
| `plansight_calls` | `bigint` | `statements.calls` (captured/sampled count) |
| `plansight_mean_ms` | `double precision` | `total_time_ms / calls` |
| `pgss_calls` | `bigint` | `pg_stat_statements.calls` (true total) |
| `pgss_total_exec_ms` | `double precision` | `pg_stat_statements.total_exec_time` |
| `pgss_mean_ms` | `double precision` | `pg_stat_statements.mean_exec_time` |
| `pgss_rows` | `bigint` | `pg_stat_statements.rows` |
| `pgss_shared_hit` | `bigint` | `pg_stat_statements.shared_blks_hit` |
| `pgss_shared_read` | `bigint` | `pg_stat_statements.shared_blks_read` |

```
 fingerprint | plansight_calls | plansight_mean_ms | pgss_calls | pgss_total_exec_ms | pgss_mean_ms | pgss_rows | pgss_shared_hit | pgss_shared_read
-------------+------------------+--------------------+------------+--------------------+--------------+-----------+-----------------+------------------
 a1b2c3d4    |                2 |              15.50 |       1532 |            23110.4 |        15.08 |      1532 |            6128 |               12
 e5f6a7b8    |             1500 |              20.00 |       1500 |            29880.0 |        19.92 |   7500000 |          540000 |             2200
```

> **`plansight_calls` vs `pgss_calls`:** pgss counts *every* execution; plansight
> counts only **captured** ones, so with `sample_rate < 1` (or `min_duration_ms`
> gating) plansight_calls is the smaller, sampled number. For group A above, pgss
> saw 1532 executions while plansight captured 2.

---

## Viewing the captured plan

The plan is stored as raw `EXPLAIN (FORMAT TEXT)` in the **`representative_plan`**
text column (the slowest-seen execution). It is already the indented plan tree —
just select it:

```sql
-- the plan for the costliest query group
SELECT representative_plan
FROM   plansight.top_by_total_time
LIMIT  1;

-- plan for a specific fingerprint, with the pretty-printed SQL
SELECT plansight_format(representative_sql) AS sql,
       representative_plan
FROM   plansight.statements
WHERE  fingerprint = 'a1b2c3d4';
```

```
                                          representative_plan
------------------------------------------------------------------------------------------------------
 HashAggregate  (cost=1234.00..1244.00 rows=1000 width=12) (actual time=18.4..19.9 rows=5000 loops=1)
   Group Key: customer_id
   ->  Seq Scan on orders  (cost=0.00..984.00 rows=50000 width=4) (actual time=0.01..6.2 rows=50000 ...)
 Planning Time: 0.10 ms
 Execution Time: 20.13 ms
```

Notes:
- With `track_timing=off` the per-node `actual time=` is omitted (row counts stay).
- For **stats-only** captures (`capture_plan=off`) `representative_plan` is empty.
- The *structured* version of the plan (findings, costs, node analysis) is in the
  `plan_analysis` JSONB column below; the **raw tree is only the text column** — the
  parsed tree is not stored as its own column.

## JSONB columns

`complexity`, `metadata`, and `plan_analysis` hold the core analyzers' output as
queryable `jsonb` (refreshed when the representative plan changes; `NULL` for
stats-only captures). Enum values serialize as their variant names (no rename),
e.g. `"Select"`, `"OLAP"`, `"MemorySpill"`. Query them with the usual operators,
e.g. `WHERE plan_analysis -> 'summary' ->> 'performance_assessment' = 'Poor'`.

### `complexity` — `ComplexityScore` (`sql_analysis/complexity.rs`)

| Field | Type | Notes |
|-------|------|-------|
| `total_score` | number | overall score |
| `classification` | enum | `Simple` / `Moderate` / `Complex` / `VeryComplex` |
| `components` | object | `join_complexity`, `subquery_complexity`, `function_complexity`, `condition_complexity`, `aggregation_complexity`, `window_complexity` (all numbers) |
| `breakdown` | object | `table_count`; `join_info {total_joins, inner_joins, outer_joins, cross_joins, self_joins, max_join_depth}`; `subquery_info {total_subqueries, correlated_subqueries, max_nesting_level, exists_subqueries, in_subqueries}`; `function_info {total_functions, aggregate_functions, window_functions, scalar_functions, unique_functions[]}`; `condition_info {where_conditions, having_conditions, join_conditions, complex_expressions, case_statements}`; `aggregation_info {group_by_columns, aggregate_functions, having_clause(bool), distinct_aggregates}` |

### `metadata` — `QueryMetadata` (`sql_analysis/metadata.rs`)

| Field | Type | Notes |
|-------|------|-------|
| `operation` | enum | `Select`/`Insert`/`Update`/`Delete`/`CreateTable`/`CreateIndex`/`DropTable`/`DropIndex`/`Analyze`/`Vacuum`/`Other(<text>)` |
| `table_references` | array | `{schema?, table, alias?, access_type: Primary\|Joined\|Subquery\|CTE, join_type?}` |
| `column_references` | array | `{table?, column, usage: Selected\|Filtered\|Joined\|Grouped\|Ordered\|Aggregated\|Updated\|Inserted, data_type?}` |
| `function_references` | array | `{name, category: Aggregate\|Window\|String\|Date\|Math\|Conversion\|System\|UserDefined\|Other, argument_count, has_distinct}` |
| `execution_pattern` | object | `{estimated_selectivity, likely_full_scan(bool), index_hints[]: {table, columns[], index_type: BTree\|Hash\|GIN\|GiST\|BRIN\|Partial\|Unique, reason}, parallel_potential: High\|Medium\|Low\|None}` |
| `access_pattern` | object | `{accesses_hot_data(bool), estimated_volume: Small\|Medium\|Large\|VeryLarge\|Unknown, read_write_ratio, temporal_pattern: Recent\|Historical\|Range\|All\|Unknown}` |
| `classification` | object | `{workload_type: OLTP\|OLAP\|Reporting\|ETL\|Maintenance\|Mixed, frequency_pattern: HighFrequency\|MediumFrequency\|LowFrequency\|OneTime, resource_pattern: CPUIntensive\|IOIntensive\|MemoryIntensive\|NetworkIntensive\|Balanced}` |
| `performance_hints` | array | `{category: Indexing\|QueryRewrite\|…, description, impact, difficulty}` |

### `plan_analysis` — `CombinedAnalysisResult` (`analysis/mod.rs`)

| Field | Type | Notes |
|-------|------|-------|
| `reports` | array | one per analyzer: `{analyzer_name, findings[]: Finding, metrics{<name>:number}, metadata{<key>:<text>}}` |
| `summary` | object | `{total_findings, severity_counts{<Severity>:count}, type_counts{<type>:count}, top_issues[]: Finding, performance_assessment: Excellent\|Good\|Fair\|Poor\|Critical}` |

A **`Finding`** (in `reports[].findings[]` and `summary.top_issues[]`):

| Field | Type | Notes |
|-------|------|-------|
| `finding_type` | enum | `ExcessiveRowProcessing`, `RowEstimationError`, `CartesianProduct`, `LargeSequentialScan`, `InefficiientScan` *(sic)*, `MissingIndex`, `PoorIndexSelectivity`, `IneffectiveJoinAlgorithm`, `LargeNestedLoop`, `HashJoinMemorySpill`, `HighStartupCost`, `ExpensiveOperation`, `HighCostVariability`, `MemorySpill`, `LargeSort`, `LargeAggregation`, `InefficientParallelism`, `MissedParallelization`, `Custom(<text>)` |
| `severity` | enum | `Low` / `Medium` / `High` / `Critical` |
| `title` | string | short label |
| `description` | string | what was found |
| `suggestion` | string | recommended fix |
| `affected_nodes` | array | `{path: [int…], description}` — locates the plan node(s) |
| `evidence` | object | `{<metric>: number}` (e.g. spilled MB, cache-hit ratio) |
| `metadata` | object | `{<key>: <text>}` extra context |

Example `plan_analysis` (one analyzer, one finding):
```json
{
  "reports": [
    { "analyzer_name": "BufferWalAnalyzer",
      "findings": [
        { "finding_type": "MemorySpill", "severity": "Medium",
          "title": "Sort spilled to disk",
          "description": "Sort node spilled 18 MB to temp files",
          "suggestion": "Raise work_mem to keep this sort in memory",
          "affected_nodes": [ { "path": [0, 1], "description": "Sort" } ],
          "evidence": { "spilled_mb": 18.0 },
          "metadata": { "sort_method": "external merge" } } ],
      "metrics": { "temp_read_mb": 18.0 },
      "metadata": {} } ],
  "summary": {
    "total_findings": 1,
    "severity_counts": { "Medium": 1 },
    "type_counts": { "MemorySpill": 1 },
    "top_issues": [ /* … same Finding … */ ],
    "performance_assessment": "Fair"
  }
}
```

> The field **names/types and all enum variants above are exact** (from
> `complexity.rs`, `metadata.rs`, `analysis/mod.rs`); the example *values* are
> illustrative — actual contents depend on the plan and which analyzers fired.


---

## Metrics views

Counters and latency histograms for monitoring, readable by `pg_read_all_stats`
without access to the query text and plans in `plansight.statements`. The
exporter's `[postgres]` source reads these; any SQL-based scraper can too
(`postgres_exporter`, `sql_exporter`). Latency uses fixed bounds
(`plansight.latency_bucket_bounds()`: 1 ms, 10 ms, 100 ms, 1 s, 5 s, 10 s, 30 s,
60 s, 300 s) plus an overflow bucket, stored as non-cumulative counts in
`statements.latency_buckets` (`NULL` for rows captured before 0.2.0). Changing
the bounds later needs a data migration.

### `plansight.metrics`

One row per `(database, fingerprint)`: `calls`, `total_seconds`, `min_seconds`,
`max_seconds`, `slo_breaches`, `first_seen_seconds` and `last_seen_seconds`
(epoch). It carries no query text, so `pg_read_all_stats` roles never see
statements; join `fingerprint` to `plansight.statements` as a privileged role
for text.

### `plansight.metrics_latency_buckets`

Cumulative histogram, one row per bucket: `database`, `fingerprint`, `le`
(seconds; `Infinity` for the last) and `count` (executions at or below `le`).
The `Infinity` row equals `calls` for rows captured since 0.2.0; upgraded rows
count only post-upgrade executions in their buckets, while `calls` keeps the
history.

### `plansight.metrics_recent`

The last `plansight.metrics_window_minutes` (default 15) per `(database,
fingerprint)`: `calls`, `total_seconds`, `calls_per_second`, and
`p50_le_seconds` / `p95_le_seconds` / `p99_le_seconds`, the upper bound of the
latency bucket holding the percentile. Backed by `plansight.metrics_window`
(per-minute rows the worker purges on each flush); `plansight_reset()` clears it.

### `plansight.metrics_capture`

`plansight_capture_stats()` as a view: capture mode, ring counters
(`captured_total`, `dropped_total`, `ring_pending`, `foreign_total`) and the extension's own
per-query overhead.

---

## Diagnostic functions

### `plansight_check()` — configuration doctor

Returns one `(severity, code, category, message)` row per detected issue (or a
single `ok` row when none); `code` is a stable id such as `database.mismatch`.
Severity is `error` (capture won't work), `warning` (works, but likely not as
intended), `info` (a benign interaction), or `ok`. The check also runs at
`CREATE EXTENSION` and `ALTER EXTENSION UPDATE`: errors and warnings become
`WARNING`, info becomes `NOTICE`, and the statement continues.

Every check it performs:

| category | severity | fires when | what it tells you |
|----------|----------|------------|-------------------|
| `preload` | **error** | `capture_mode` ≠ `off` but `pg_plansight` is not in `shared_preload_libraries` | the background worker and executor hooks aren't running; add it and restart |
| `preload` | **error** | `pg_plansight` is in `shared_preload_libraries` but the capture ring is not initialised (`preload.ring_unavailable`) | restart PostgreSQL so the shared-memory ring is allocated |
| `preload` | info | `capture_mode=off` and not preloaded | only manual `plansight_ingest()` works |
| `database` | **warning** (error in `hook` mode) | `plansight.database` ≠ `current_database()` | the worker writes elsewhere, so captures here aren't persisted |
| `log` | **error** | `log` mode and `plansight.log_path` is empty | nothing is tailed |
| `log` | **error** | `log` mode and `auto_explain` isn't loaded | no plans are written to the log |
| `log_line_prefix` | warning | `log` mode and the server's `log_line_prefix` has no `%d` | every log-ingested query is stored with database `unknown` |
| `log` | warning | `auto_explain.log_min_duration = -1` | auto_explain logs no plans |
| `log` | warning | `auto_explain.log_analyze = off` | logged plans lack actual times |
| `log` | warning | `auto_explain.log_format ≠ text` | plansight parses text plans |
| `hook` | warning | `sample_rate = 0` | hook mode captures nothing |
| `hook` | **error** | `hook` mode and `auto_explain` is preloaded *before* `pg_plansight` with `auto_explain.log_min_duration >= 0` (`hook.auto_explain_first`) | `auto_explain` claims `queryDesc->totaltime` first, silently disabling hook capture; list `pg_plansight` before `auto_explain` and restart, or set `auto_explain.log_min_duration = -1` |
| `hook` | info | `hook` mode and `auto_explain` is also active after `pg_plansight` (`hook.auto_explain_also`) | both are instrumenting every matching execution; consider disabling one to halve the overhead |
| `hook` | warning | `synchronous = on` | inline hot-path UPSERT (tests/debug only) |
| `hook` | info | `sample_rate` between 0 and 1 (`hook.sampled`) | calls, total times and histograms count only the sampled executions and are not scaled up |
| `hook` | warning | the server is a standby (`hook.standby`) | hook mode captures nothing until the server is promoted |
| `ring` | warning | captures from other databases were discarded (`ring.foreign_captures`) | hook mode stores only `plansight.database`; set it to the database you want and create the extension there |
| `hook` | info | `sample_by=query_id` but no core queryId (PG12/PG13, or `compute_query_id=off`) | sampling falls back to `random` |
| `hook` | info | `capture_plan=off` and any of `track_io`/`track_settings`/`track_verbose` is on | those render toggles have no effect (no plan is rendered) |
| `capture` | info | `capture_mode = off` | no automatic capture; only manual ingest |
| `ring` | **warning** | lifetime `dropped_total > 0` | the capture ring has overflowed; lower `sample_rate`, raise `min_duration_ms`, or shorten `flush_interval` |
| `config` | `ok` | none of the above | no inconsistencies detected |

**Example — a clean hook setup** (preloaded, `capture_mode=hook`, in the worker's database):

```
 severity |   code    | category |                 message
----------+-----------+----------+------------------------------------------
 ok       | config.ok | config   | no configuration inconsistencies detected.
```

**Example — `log` mode with no `auto_explain` and an empty `log_path`:**

```
 severity |           code           | category |                          message
----------+--------------------------+----------+-----------------------------------------------------------
 error    | log.path_empty           | log      | capture_mode=log but plansight.log_path is empty — …
 error    | log.auto_explain_missing | log      | capture_mode=log needs auto_explain loaded (shared_preload…)
```

**Example — `hook` mode with `synchronous=on` and `sample_rate=0`:**

```
 severity |         code          | category |                          message
----------+-----------------------+----------+-----------------------------------------------------------
 warning  | hook.sample_rate_zero | hook     | sample_rate=0 — hook mode captures nothing.
 warning  | hook.synchronous      | hook     | synchronous=on UPSERTs inline on the query hot path — …
```

### `plansight_capture_stats()` — config, ring counters & self-overhead

One row of live observability. Beyond the config (`capture_mode`, `sample_rate`,
`min_duration_ms`, `synchronous`) and ring counters (`ring_capacity`,
`ring_pending`, `captured_total`, `dropped_total`, `last_drain_epoch`, and
`foreign_total`, the captures from databases other than `plansight.database`,
which are discarded), it
reports the extension's **own per-query overhead** — the time it adds in the
`ExecutorEnd` capture body (EXPLAIN render + ring push / sync persist), **not**
the per-node execution instrumentation (that's the `track_timing` cost):

| column | type | meaning |
|--------|------|---------|
| `overhead_calls` | `bigint` | captures whose overhead was recorded (resettable) |
| `overhead_mean_us` | `double precision` | mean µs added per capture |
| `overhead_min_us` / `overhead_max_us` | `double precision` | fastest / slowest capture |
| `overhead_stddev_us` | `double precision` | population stddev of the overhead |

**Example** (PG16, after 50 captures of a small aggregate, measured):

```
 capture_mode | sample_rate | … | overhead_calls | overhead_mean_us | overhead_min_us | overhead_max_us | overhead_stddev_us
--------------+-------------+---+----------------+------------------+-----------------+-----------------+--------------------
 hook         |         1.0 | … |             50 |            10.80 |            5.72 |           83.60 |              11.09
```

So here capture adds ~11 µs/query on average — the answer to "is tracking adding
too much latency?". `overhead_*` rising or a high `max` means render-heavy plans;
shed it with `track_timing=off`, `capture_plan=off`, or a lower `sample_rate`.

### `plansight_reset_stats()`

`SELECT plansight_reset_stats();` zeroes the `overhead_*` accumulator only. It is
independent of `plansight_reset()` (which truncates the stored `plansight.statements`
data) and leaves the lifetime ring counters (`captured_total`/`dropped_total`) intact.
