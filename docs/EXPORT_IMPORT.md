# Export and import

pg-plansight can save an analysis and open it again without parsing the logs. Use this
to archive results, share them, search them, or compare two periods.

There are two formats:

| | Parquet bundle | JSON file |
|---|---|---|
| What it is | A directory, usually named `<name>.plansight` | One `.json` file |
| Since version | 0.3.0 | 0.1.0 |
| Size | Small (compressed) | Large |
| Open with `--import` | Yes | Yes |
| `query`, `diff` and `index` subcommands | Yes | No |
| Works with | DuckDB, pandas, Spark and other Parquet readers | `jq` and any JSON reader |
| Single executions (time and duration) | Yes, unless you pass `--no-executions` | A sample |

## Export

### From the command line

```bash
# Parquet bundle
pg-plansight --export monday.plansight /var/log/postgresql/postgresql-*.log

# JSON
pg-plansight --export monday.json /var/log/postgresql/postgresql-*.log
```

The file name selects the format. A name that ends in `.json` gives JSON. **Every other
name gives a bundle, and a bundle is a directory.** To choose the format yourself, pass
`--format json` or `--format parquet`.

Options that you can add to `--export`:

| Option | Effect |
|--------|--------|
| `--since`, `--until` | Use only a part of the log, for example `--since 2h` |
| `--log-line-prefix <FORMAT>` | The server's `log_line_prefix`. Include `%d` to keep queries from different databases apart |
| `--log-timezone <NAME=OFFSET>` | Meaning of a time zone abbreviation in the log, for example `CST=+08:00` for China |
| `--redact` | Leave out the original SQL, the plan text and host details. Statistics, fingerprints and the normalized SQL stay. In that SQL, `$1`, `'?'` or `0` replaces each value and each column number. SQL that cannot be parsed is left out. Databases are renamed, see [Sensitive data](#sensitive-data) |
| `--no-executions` | Bundle only: leave out `executions.parquet`, for a smaller bundle |
| `--include-plan-nodes` | Bundle only: add `plan_nodes.parquet`, with one row per plan node |

Progress goes to standard output:

```
Parsing logs in non-interactive mode...
Found 1 log file(s) to process
  Processing postgresql.log: 100.0% (0 queries total)
Parsed 32 query plans
Grouped into 31 unique queries
Successfully exported Parquet bundle + FTS5 index to: monday.plansight
  - Query groups: 31
  - Total executions: 32
```

An export to the path of an existing bundle or JSON file replaces it.

If something is wrong with the input, then `--export` does this:

| Input | Export written | Exit code |
|-------|----------------|-----------|
| Some paths cannot be read | Yes, with the other files | `1` |
| No path can be read | No | `1` |
| No file looks like a PostgreSQL log | No | `1` |
| The log has no plans, or none in the `--since` / `--until` period | Yes, with 0 queries, and a warning | `0` |

### From the terminal interface

Press **Ctrl+X** in the query list. pg-plansight writes a bundle named
`pg_analysis_YYYYMMDD_HHMMSS.plansight` to the current directory. The terminal interface
does not write JSON. For JSON, use `--export` on the command line.

### From a database with the extension

`pg-plansight pull` writes a bundle from the statistics that the `pg_plansight` extension
collected. See [CLI.md](CLI.md#pull).

## Import

```bash
pg-plansight --import monday.plansight
pg-plansight --import monday.json
```

This opens the terminal interface with the saved queries, statistics and plans. You cannot
combine `--import` with log files, `--since` or `--until`.

## Examples

### Daily report from cron

```bash
#!/bin/bash
# daily_analysis.sh
set -euo pipefail

DATE=$(date -d yesterday +%Y-%m-%d)
pg-plansight "/var/log/postgresql/postgresql-${DATE}.log" \
  --export "/var/reports/postgresql/${DATE}.plansight"
```

```cron
0 1 * * * /path/to/daily_analysis.sh
```

The script fails when the log cannot be read. A log without plans gives an export of 0
queries, a warning and exit code `0`. To catch that in a script, check the count:

```bash
jq -e '.query_count > 0' "/var/reports/postgresql/${DATE}.plansight/manifest.json"
```

### Compare before and after a change

```bash
pg-plansight --export before.plansight logs/before.log
# Change the database, then run the same workload
pg-plansight --export after.plansight logs/after.log

pg-plansight diff before.plansight after.plansight
pg-plansight diff before.plansight after.plansight --tui
```

### Share an analysis

A bundle is a directory, so pack it first:

```bash
pg-plansight --export monday.plansight --redact production.log
tar czf monday.tar.gz monday.plansight
```

The receiver unpacks it and runs `pg-plansight --import monday.plansight`.

### Fail a build when a query is slow

```bash
pg-plansight --export report.json postgresql.log
jq -e '[.queries[] | select(.statistics.mean_duration_ms > 100)] | length == 0' report.json
```

`jq -e` exits with a non-zero code when the result is `false`.

### Read a bundle with SQL

```bash
duckdb -c "
  SELECT fingerprint, count, mean_duration_ms, normalized_query
  FROM 'monday.plansight/statements.parquet'
  ORDER BY total_duration_ms DESC LIMIT 10"
```

### Read JSON with jq

```bash
# The five slowest queries by mean time
jq '.queries | sort_by(-.statistics.mean_duration_ms) | .[0:5]' monday.json

# Total number of executions
jq '.execution_count' monday.json
```

## Bundle layout

| File | Contents |
|------|----------|
| `manifest.json` | Format version, pg-plansight version, period, number of queries, checksums, source files |
| `statements.parquet` | One row per query group: text, plan, statistics and analysis |
| `histograms.parquet` | One row per query group and hour |
| `executions.parquet` | One row per execution. Not written with `--no-executions`, and not by `pull` |
| `plan_nodes.parquet` | One row per plan node. Only with `--include-plan-nodes`, and never with `--redact` |
| `index.sqlite` | Search index for `query` and the `/` search. `pg-plansight index <bundle>` builds it again |

Keep the files together. pg-plansight reads a bundle only when its `format_version`
(in `manifest.json`) is not newer than the version it knows.

## JSON layout

The export file contains:

```json
{
  "format_version": 3,
  "version": "0.3.0",
  "exported_at": "2025-11-07T15:30:45Z",
  "analysis_period": {
    "start": "2025-06-12T00:00:00Z",
    "end": "2025-06-12T23:59:59Z"
  },
  "query_count": 10,
  "execution_count": 1500,
  "queries": [
    {
      "query_hash": "000000000000abcd",
      "database": "shop",
      "original_query": "SELECT * FROM users WHERE id = $1",
      "normalized_query": "SELECT * FROM users WHERE id = ?",
      "formatted_query": "SELECT * FROM users WHERE id = ?",
      "plan": "Index Scan using users_pkey...",
      "plan_format": "text",
      "statistics": {
        "count": 150,
        "total_duration_ms": 1500.0,
        "min_duration_ms": 5.0,
        "max_duration_ms": 25.0,
        "mean_duration_ms": 10.0,
        "std_dev_ms": 3.5,
        "min_timestamp": "2025-06-12T00:15:00Z",
        "max_timestamp": "2025-06-12T23:45:00Z",
        "percentiles": {
          "p25": 8.0,
          "p50": 10.0,
          "p90": 15.0,
          "p95": 18.0,
          "p99": 22.0
        },
        "hourly_histogram": {
          "2025-06-12T14:00:00Z": {
            "count": 25,
            "total_duration_ms": 250.0,
            "min_duration_ms": 7.0,
            "max_duration_ms": 15.0,
            "mean_duration_ms": 10.0
          }
        },
        "sample_execution_times": [10.5, 9.8, 11.2, ...]
      }
    }
  ],
  "metadata": {
    "source_files": [
      "/var/log/postgresql/postgresql-2025-06-12.log"
    ],
    "hostname": "prod-db-01",
    "user": "dbadmin",
    "tags": {}
  }
}
```

`query_hash` is the grouping fingerprint (xxh3 of the normalized query). It is the
same id the exporter uses as `normalized_query_hash` and the extension stores in
`plansight.statements.fingerprint` (`SELECT plansight_fingerprint(sql)`), so the three
can be joined. `database` is present when the log's `log_line_prefix` contains `%d` and
is passed with `--log-line-prefix`; the same statement in two databases is two entries
with the same `query_hash`. Without `%d` the field is absent. Files from format
versions 1 and 2 still import, but their `query_hash` values come from an older hash
and do not match current ids.

## Sensitive data

Without `--redact`, both formats contain:

- the original SQL, including literal values such as email addresses and tokens
- the plans, with table names, column names and filter values
- the host name, the user name and the paths of the log files
- the database names, if `log_line_prefix` has `%d`

`--redact` renames the databases to `database_1`, `database_2` and so on, in the order of
the length of their names and then of the names. `unknown` stays. Each file has its own
numbers. `diff` compares redacted files correctly only when both contain the same databases,
and prints a warning when they do not have the same number of databases.

A redacted file still contains the names of tables, columns and functions, in the
normalized SQL. If a statement names a database, as in `mydb.public.orders`, that name
stays too.

A string with a backslash before a quote, such as `'a\'`, ends at a different place when the
server runs with `standard_conforming_strings = off`. Pg-plansight does not know the setting,
so `--redact` leaves out the normalized SQL of a query that can be read in both ways. A
query with only one possible reading keeps it, for example one that ends in `ESCAPE '\'`.
A statement of 1,021 bytes or more counts as readable in both ways when it has such a
string, because the extension cuts long SQL and the last quote can be missing.

`--redact` also leaves out the normalized SQL of a query with a comment directly after an
operator such as `||`, as in `a ||-- text`. With a space before the comment, the SQL stays.

Use `--redact` when an export leaves your environment. Keep exports out of version
control, for example with these lines in `.gitignore`:

```
*.plansight/
pg_analysis_*
```

## Troubleshooting

**The import fails.** `--import` needs a `.plansight` directory or a JSON file that
pg-plansight wrote. To analyze a log file, pass it without `--import`. For JSON, check
the file:

```bash
jq '.format_version, .version, .query_count' monday.json
```

A file with a `format_version` newer than your pg-plansight knows is rejected. Install the
newer version.

**The export has 0 queries.** The warning names the reason. Check these in order:

1. The log contains `auto_explain` output: `grep -c 'plan:' postgresql.log`
2. The `--since` / `--until` period contains plans.
3. `--log-line-prefix` is the same as the server's `log_line_prefix`.

**"Nothing was exported."** No line starts with a timestamp. The server's `log_line_prefix`
must start with `%m` or `%t`, and the log must be in the `stderr` format, not CSV or JSON.

**The bundle is too large.** Use `--no-executions`, or limit the period with `--since`
and `--until`.

## See also

- [Command-line reference](CLI.md)
- [Installation](INSTALLATION.md)
- [Configuration of the extension](CONFIGURATION.md)
