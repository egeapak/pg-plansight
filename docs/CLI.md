# Command-line reference

`pg-plansight` opens a terminal interface, exports an analysis, or runs a subcommand.
For the full option list of your version, run `pg-plansight --help` or
`pg-plansight <subcommand> --help`.

The subcommands, `--pg-dsn`, `--format`, `--no-executions`, `--include-plan-nodes` and the
model options are new in 0.3.0.

| Command | What it does |
|---------|--------------|
| [`pg-plansight <logs>`](#analyze-logs) | Analyze log files in the terminal interface |
| [`pg-plansight --export <path> <logs>`](#export-and-import) | Analyze log files and save the result |
| [`pg-plansight --import <path>`](#export-and-import) | Open a saved result |
| [`pg-plansight --pg-dsn <dsn>`](#read-from-the-extension) | Open the statistics that the extension collected |
| [`query`](#query) (or `search`) | Search a saved bundle |
| [`diff`](#diff) | Compare two bundles |
| [`index`](#index) | Build the search index of a bundle again |
| [`pull`](#pull) | Save the extension's statistics as a bundle |
| [`archive`](#archive) | Save old statistics from the extension, then delete them from PostgreSQL |
| [`train`](#train) | Train an adapter for the local summary model |

A *bundle* is the `.plansight` directory that `--export`, `pull` and `archive` write. See
[EXPORT_IMPORT.md](EXPORT_IMPORT.md).

## Times

`--since` and `--until` take a relative time (`2h`, `3d`, `1w`, which means that long ago)
or a date and time (`2026-01-31T10:30:00`). `--since` must not be later than `--until`.

## Analyze logs

```bash
pg-plansight /var/log/postgresql/postgresql-16-main.log
pg-plansight '/var/log/postgresql/*.log.gz' --since 1d
```

You can pass several files and quoted patterns. Files that end in `.gz` or `.bz2` are
decompressed while reading.

| Option | Default | Meaning |
|--------|---------|---------|
| `--since <TIME>`, `--until <TIME>` | all | Use only this part of the logs |
| `--log-line-prefix <FORMAT>` | `%m [%p] ` | The server's `log_line_prefix` (`SHOW log_line_prefix;`). It must start with `%m` or `%t`. Include `%d` to group queries per database |
| `--log-timezone <NAME=OFFSET>` | none | Meaning of a time zone abbreviation in the log, see below |
| `--model-path <FILE>` | none | Local model (`.pslm`) for the root-cause summary in the Insights tab. Also `PG_PLANSIGHT_MODEL_PATH` |
| `--lora-path <FILE>` | none | Adapter (`.psla`) for that model. Also `PG_PLANSIGHT_LORA_PATH` |
| `--no-llm` | off | Always use the built-in summary template |
| `--llm-threads <N>` | `4` | CPU threads for the local model |

PostgreSQL can write the time zone as an abbreviation, and some abbreviations have several
meanings. pg-plansight reads `CST` as US Central Time, `IST` as India and `BST` as British
Summer Time. If your server means another zone, all times are wrong by some hours, and so are
the results of `--since` and `--until`. To correct this, give the offset from UTC:

```bash
pg-plansight --log-timezone CST=+08:00 postgresql.log             # China
pg-plansight --log-timezone GMT=+00:00,IST=+01:00 postgresql.log  # Ireland
pg-plansight --log-timezone IST=+02:00,IDT=+03:00 postgresql.log  # Israel
```

If the zone has daylight saving time, give both abbreviations. pg-plansight reads an
abbreviation that it does not know, such as `IDT`, as UTC.

An offset in the log itself, such as `+08`, is always used as it is.

The extension's `log` capture mode has no such setting. If your server writes an abbreviation
with another meaning, set the server's `log_timezone` to `UTC`.

Without a model file, the summary comes from the template. pg-plansight does not download a
model and does not send your data anywhere.

## Export and import

```bash
pg-plansight --export monday.plansight /var/log/postgresql/*.log   # Parquet bundle
pg-plansight --export monday.json      /var/log/postgresql/*.log   # JSON
pg-plansight --import monday.plansight
```

The options and formats, and what happens when a file cannot be read, are described in
[EXPORT_IMPORT.md](EXPORT_IMPORT.md).

## Read from the extension

These commands need the `pg_plansight` extension in the target database and a role that can
read the tables in the `plansight` schema.

```bash
pg-plansight --pg-dsn 'host=/var/run/postgresql dbname=myapp user=postgres'
```

This copies the current statistics into a temporary bundle and opens it. The view does not
update while it is open. `--since` and `--until` work here too.

### Connection string

To keep the connection string out of the command, set `PG_PLANSIGHT_DSN`. Then pass
`--pg-dsn` without a value, and leave the option out for `pull` and `archive`:

```bash
export PG_PLANSIGHT_DSN='host=/var/run/postgresql dbname=myapp user=postgres'
pg-plansight --pg-dsn
pg-plansight pull --out today.plansight
```

If you set both, then the value of `--pg-dsn` is used.

A password in `--pg-dsn` is visible to other users of the machine in the process list. Put
the password in `PGPASSWORD` or in `PG_PLANSIGHT_DSN`, or use a local socket with peer
authentication.

For a remote server, add `sslmode=require` to the connection string. It encrypts the
connection and verifies the certificate and the host name. For a private CA, also add
`sslrootcert=/path/to/ca.pem`. Without `sslmode`, the connection continues without
encryption when the server refuses TLS. pg-plansight warns when a connection string allows this.

## Subcommands

### query

Searches one bundle and prints the matching queries.

```bash
pg-plansight query monday.plansight                          # slowest 50 by mean time
pg-plansight query monday.plansight -q 'orders p99>100'
pg-plansight query monday.plansight --table orders --node 'Seq Scan' --sort total
pg-plansight query monday.plansight --severity high --format csv > slow.csv
```

| Option | Default | Meaning |
|--------|---------|---------|
| `-q`, `--q <TEXT>` | none | Search words and [filter tokens](#search-syntax) |
| `--db <NAME>` | all | Only this database |
| `--table <NAME>` | all | Only queries that use this table |
| `--index <NAME>` | all | Only plans that use this index |
| `--node <NAME>` | all | Only plans with this node type |
| `--severity <LEVEL>` | all | Only queries with a finding of this level or higher: `info`, `low`, `medium`, `high`, `critical` |
| `--min-mean <MS>`, `--min-p99 <MS>` | none | Minimum mean or 99th percentile time in milliseconds |
| `--min-calls <N>` | none | Minimum number of executions |
| `--slo-only` | off | Only queries with executions over the time limit that the extension's `plansight.slo_threshold_ms` sets |
| `--since <TIME>`, `--until <TIME>` | all | Only queries that ran in this period |
| `--sort <COLUMN>` | `mean` | `count`, `mean`, `min`, `max`, `stddev`, `p99`, `total`, `slo` or `delta` |
| `--asc` | off | Smallest value first |
| `--limit <N>` | `50` | Maximum number of rows |
| `--format <FORMAT>` | `table` | `table`, `json` or `csv` |

You can repeat `--db`, `--table`, `--index` and `--node`.

```
FINGERPRINT       DATABASE         CALLS   MEAN(ms)    P99(ms)    MAX(ms)  QUERY
60c9adde86ecc7ed  -                    1     139.56     139.56     139.56  SELECT * FROM orders ORDER BY total DESC OFFSET $1
ff188cdd852655c2  -                    1      74.18      74.18      74.18  SELECT count(*) FROM users u LEFT JOIN orders o ON o.user_id
```

`FINGERPRINT` is the same id as `query_hash` in a JSON export, `normalized_query_hash` in the
exporter's metrics and `fingerprint` in the extension's views. To find the text behind a
metric, search the CSV or JSON output for the hash.

### Search syntax

`query -q` and the `/` key in the terminal interface use the same syntax. Separate words and
tokens with spaces. Put a value that contains a space in double quotes, for example
`node:"Seq Scan"`.

| Token | Meaning |
|-------|---------|
| `orders` | Word in the query text, table, index, plan node or finding |
| `db:shop` | Database |
| `table:orders` | Table |
| `idx:orders_pkey` or `index:orders_pkey` | Index |
| `node:Sort` | Plan node type |
| `sev:high` or `severity:high` | Finding of this level or higher |
| `mean>50`, `p99>100` | Minimum time in milliseconds |
| `calls>1000` | Minimum number of executions |
| `slo:true` | Has executions over the time limit |
| `changed:true` | The plan changed (only in a comparison) |

A number or level that cannot be read is ignored.

### diff

Compares a baseline bundle with a newer one. It matches queries by fingerprint and database.

```bash
pg-plansight diff monday.plansight tuesday.plansight
pg-plansight diff monday.plansight tuesday.plansight --plan-changed-only
pg-plansight diff monday.plansight tuesday.plansight --tui
```

| Option | Default | Meaning |
|--------|---------|---------|
| `--threshold-pct <PCT>` | `20` | Change in mean time, in percent, that counts as `Regressed` or `Improved` |
| `--plan-changed-only` | off | Only queries whose plan shape changed |
| `--tui` | off | Open the comparison in the terminal interface |
| `--format <FORMAT>` | `table` | `table`, `json` or `csv` |

```
FINGERPRINT       DATABASE      STATUS       BASE(ms)   TARG(ms)    DELTA%  PLAN  QUERY
d3a9b8b150aaafc9  -             Regressed       39.77      72.23    +81.6%   CHG  SELECT o.status, count(*) FROM orders o JOIN users u ON u.id
f80e89f91a4bff80  -             Regressed       18.80      33.93    +80.5%     -  SELECT count(*) FROM orders WHERE total > $1
```

`CHG` means that the plan shape changed.

The largest slowdowns come first, and at most 200 rows are printed.

### index

```bash
pg-plansight index monday.plansight
pg-plansight index monday.plansight --rebuild
```

Every command that needs the index builds it when it is missing or out of date, so you
rarely need this. `--rebuild` builds it even when it is up to date.

### pull

Saves the extension's statistics as a bundle, from one consistent snapshot.

```bash
pg-plansight pull --pg-dsn 'host=/var/run/postgresql dbname=myapp' --out today.plansight
```

| Option | Meaning |
|--------|---------|
| `--pg-dsn <DSN>` | [Connection string](#connection-string). Required, unless `PG_PLANSIGHT_DSN` is set |
| `-o`, `--out <PATH>` | Bundle to write. Required |
| `--database <NAME>` | Only this database |
| `--since <TIME>`, `--until <TIME>` | Only this period |
| `--redact` | Leave out the original SQL, the plan text and host details, and rename the databases. See [Sensitive data](EXPORT_IMPORT.md#sensitive-data) |

The extension does not keep single executions. The percentiles in a pulled bundle are
therefore estimates from its latency histogram.

### archive

**This command deletes data from PostgreSQL.** It writes old rows of
`plansight.query_histogram` to a bundle, reads the bundle back to verify it, and then deletes
the same rows. If a step fails, nothing is deleted.

```bash
# Look first: writes and verifies the bundle, deletes nothing
pg-plansight archive --pg-dsn 'host=/var/run/postgresql dbname=myapp' \
  --out check.plansight --histogram-older-than 30d --dry-run

# Archive and delete
pg-plansight archive --pg-dsn 'host=/var/run/postgresql dbname=myapp' \
  --out history-2026-12.plansight --histogram-older-than 30d
```

| Option | Meaning |
|--------|---------|
| `--pg-dsn <DSN>` | [Connection string](#connection-string). Required, unless `PG_PLANSIGHT_DSN` is set |
| `-o`, `--out <PATH>` | Bundle to write. It must not exist yet, so use a new name for each run. Required |
| `--histogram-older-than <TIME>` | Archive and delete hourly rows older than this. Required |
| `--prune-inactive-statements <TIME>` | Also archive and delete queries that last ran before this time. It must not be later than `--histogram-older-than` |
| `--redact` | Leave out the original SQL and the plan text, and rename the databases. After the delete, the SQL, the plans and the real names are lost. Each archive numbers its databases on its own, so `database_1` can be another database in the next archive |
| `--dry-run` | Write and verify the bundle, but delete nothing |

### train

Trains a LoRA adapter (a small add-on file) for the local summary model on your own queries.
You need this only if you use `--model-path`.

```bash
pg-plansight train --input monday.json --base-model summary.pslm --out my.psla
pg-plansight --model-path summary.pslm --lora-path my.psla postgresql.log
```

| Option | Default | Meaning |
|--------|---------|---------|
| `--input <FILE>...` | required | JSON exports or log files |
| `--base-model <FILE>` | the cache directory | Model to adapt. Also `PG_PLANSIGHT_MODEL_PATH` |
| `--out <FILE>` | the cache directory | Adapter to write |
| `--rank`, `--alpha`, `--epochs`, `--lr` | `4`, `8.0`, `3`, `0.0003` | Training settings |
| `--max-seq-len`, `--max-queries` | `256`, no limit | Limits on the training data |
| `--threads <N>` | `4` | CPU threads |
| `--log-line-prefix <FORMAT>` | `%m [%p] ` | For log file input |
| `--init-tiny`, `--save-base-model <FILE>` | off | Use, and optionally save, a very small random model. For tests only |

The cache directory is `$XDG_CACHE_HOME/pg-plansight/models/`.

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | The command finished |
| `1` | The command failed, `--export` could not read every path, or `--since` is later than `--until`. The reason is on standard error |
| `2` | An option is unknown or its value cannot be read, or `--log-line-prefix` cannot be used |
