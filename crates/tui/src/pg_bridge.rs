//! Bridge between PostgreSQL `plansight.*` extension tables and local
//! `.plansight` Parquet bundles (`pull`, `--pg-dsn` live TUI, and `archive`).

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeZone, Utc};
use pg_plansight_core::{LATENCY_BUCKET_BOUNDS_SECONDS, LATENCY_BUCKET_COUNT, looks_parameterised};
use pg_plansight_pg_client::tokio_postgres::{self, Client};
use pg_plansight_storage::{
    BundleManifest, BundleReader, BundleWriteOptions, BundleWriter, HistogramRecord,
    StatementRecord, deserialize_plan_analysis, ensure_index, infer_plan_format, plan_shape_hash,
};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct PullOptions {
    pub database: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub write_options: BundleWriteOptions,
}

#[derive(Debug, Clone)]
pub struct ArchiveSummary {
    pub statements_archived: u64,
    pub histograms_archived: u64,
    pub histograms_pruned: u64,
    pub statements_pruned: u64,
}

/// Pull a transactionally consistent snapshot of `plansight.statements` and
/// `plansight.query_histogram` from PostgreSQL into a `.plansight` Parquet bundle.
pub async fn pull_snapshot(
    dsn: &str,
    out_dir: &Path,
    options: &PullOptions,
) -> Result<BundleManifest> {
    let client = pg_plansight_pg_client::connect(dsn).await?;

    client
        .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .context("starting repeatable-read snapshot transaction")?;

    let fetch_res = fetch_snapshot_in_tx(&client, options).await;
    let _ = client.batch_execute("ROLLBACK").await;

    let (statements, histograms) = fetch_res?;
    let manifest = BundleWriter::write_records(
        out_dir,
        statements,
        histograms,
        Vec::new(),
        Vec::new(),
        &options.write_options,
    )?;

    let reader = BundleReader::open(out_dir)?;
    ensure_index(&reader, true)?;

    Ok(manifest)
}

/// Archive historical `plansight.query_histogram` (and optionally inactive
/// `plansight.statements`) into a verified `.plansight` Parquet bundle, then
/// safely prune the archived rows from PostgreSQL.
pub async fn archive_history(
    dsn: &str,
    out_dir: &Path,
    histogram_older_than: DateTime<Utc>,
    prune_inactive_statements: Option<DateTime<Utc>>,
    redact: bool,
    dry_run: bool,
) -> Result<ArchiveSummary> {
    // Relative values such as `30d` are parsed separately against the wall
    // clock, so the same value for both flags can differ by a few microseconds.
    // Treat a gap under one second as equal and clamp to the histogram cutoff.
    let prune_inactive_statements = match prune_inactive_statements {
        Some(inactive_before)
            if inactive_before > histogram_older_than
                && inactive_before - histogram_older_than < chrono::Duration::seconds(1) =>
        {
            Some(histogram_older_than)
        }
        other => other,
    };
    if let Some(inactive_before) = prune_inactive_statements
        && inactive_before > histogram_older_than
    {
        bail!(
            "--prune-inactive-statements ({inactive_before}) must be earlier than or equal to \
             --histogram-older-than ({histogram_older_than}) so ON DELETE CASCADE cannot delete \
             unarchived histogram buckets"
        );
    }

    // Never replace an existing archive: its rows may already be pruned from
    // PostgreSQL, so overwriting it would lose that history for good.
    if out_dir.exists() {
        bail!(
            "archive target {} already exists; choose a new --out path (for example one \
             per run) so earlier archives are never overwritten",
            out_dir.display()
        );
    }

    let client = pg_plansight_pg_client::connect(dsn).await?;

    // One REPEATABLE READ transaction covers read, archive and prune. The
    // DELETEs only see rows in the snapshot that was archived. If a concurrent
    // capture changes one of those rows, PostgreSQL raises a serialization
    // failure, the transaction rolls back, and nothing is pruned.
    client
        .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .await
        .context("starting repeatable-read archival transaction")?;

    let res = archive_in_tx(
        &client,
        out_dir,
        histogram_older_than,
        prune_inactive_statements,
        redact,
        dry_run,
    )
    .await;

    match res {
        Ok(summary) if !dry_run => {
            client
                .batch_execute("COMMIT")
                .await
                .context("committing archival prune")?;
            Ok(summary)
        }
        Ok(summary) => {
            let _ = client.batch_execute("ROLLBACK").await;
            Ok(summary)
        }
        Err(e) => {
            let _ = client.batch_execute("ROLLBACK").await;
            // Nothing was pruned, and `out_dir` did not exist before this run,
            // so remove the partial archive and let a retry use the same path.
            if out_dir.exists() {
                let _ = std::fs::remove_dir_all(out_dir);
            }
            Err(e)
        }
    }
}

async fn archive_in_tx(
    client: &Client,
    out_dir: &Path,
    histogram_older_than: DateTime<Utc>,
    prune_inactive_statements: Option<DateTime<Utc>>,
    redact: bool,
    dry_run: bool,
) -> Result<ArchiveSummary> {
    let (statements, histograms) = fetch_archival_in_tx(
        client,
        histogram_older_than,
        prune_inactive_statements,
        redact,
    )
    .await?;
    let expected_stmts = statements.len() as u64;
    let expected_hists = histograms.len() as u64;

    if expected_stmts == 0 && expected_hists == 0 {
        return Ok(ArchiveSummary {
            statements_archived: 0,
            histograms_archived: 0,
            histograms_pruned: 0,
            statements_pruned: 0,
        });
    }

    let write_opts = BundleWriteOptions {
        redact,
        include_executions: false,
        include_plan_nodes: false,
        ..Default::default()
    };

    BundleWriter::write_records(
        out_dir,
        statements,
        histograms,
        Vec::new(),
        Vec::new(),
        &write_opts,
    )?;

    // Verify the archive from disk before pruning: checksums match and the
    // Parquet files read back with the expected row counts.
    let verified =
        BundleReader::open(out_dir).context("verifying archived Parquet bundle before pruning")?;
    verified
        .verify_checksums()
        .context("verifying archived Parquet bundle checksums before pruning")?;
    let read_stmts = verified
        .read_statements()
        .context("reading back archived statements before pruning")?
        .len() as u64;
    let read_hists = verified
        .read_histograms()
        .context("reading back archived histograms before pruning")?
        .len() as u64;
    if read_stmts != expected_stmts || read_hists != expected_hists {
        bail!(
            "archive verification failed (expected {expected_stmts} statements / \
             {expected_hists} histograms, read back {read_stmts} / {read_hists}); aborting prune"
        );
    }
    ensure_index(&verified, true)?;

    if dry_run {
        return Ok(ArchiveSummary {
            statements_archived: expected_stmts,
            histograms_archived: expected_hists,
            histograms_pruned: 0,
            statements_pruned: 0,
        });
    }

    let histograms_pruned = client
        .execute(
            "DELETE FROM plansight.query_histogram WHERE bucket < to_timestamp($1)",
            &[&dt_to_epoch(histogram_older_than)],
        )
        .await
        .context("pruning plansight.query_histogram")?;
    if histograms_pruned != expected_hists {
        bail!(
            "histogram prune would delete {histograms_pruned} rows but {expected_hists} were \
             archived; rolling back"
        );
    }

    let statements_pruned = if let Some(inactive_before) = prune_inactive_statements {
        let pruned = client
            .execute(
                "DELETE FROM plansight.statements WHERE last_seen < to_timestamp($1)",
                &[&dt_to_epoch(inactive_before)],
            )
            .await
            .context("pruning inactive plansight.statements")?;
        if pruned != expected_stmts {
            bail!(
                "statement prune would delete {pruned} rows but {expected_stmts} were archived; \
                 rolling back"
            );
        }
        pruned
    } else {
        0
    };

    Ok(ArchiveSummary {
        statements_archived: expected_stmts,
        histograms_archived: expected_hists,
        histograms_pruned,
        statements_pruned,
    })
}

async fn fetch_snapshot_in_tx(
    client: &Client,
    options: &PullOptions,
) -> Result<(Vec<StatementRecord>, Vec<HistogramRecord>)> {
    let since_epoch: Option<f64> = options.since.map(dt_to_epoch);
    let until_epoch: Option<f64> = options.until.map(dt_to_epoch);
    let db_filter: Option<&str> = options.database.as_deref();

    let stmt_sql = "
        SELECT
            fingerprint,
            database,
            query_id,
            normalized_query,
            representative_sql,
            representative_plan,
            calls,
            total_time_ms,
            sum_sq_time_ms,
            min_time_ms,
            max_time_ms,
            slo_breaches,
            extract(epoch FROM first_seen)::double precision AS first_seen_epoch,
            extract(epoch FROM last_seen)::double precision  AS last_seen_epoch,
            latency_buckets,
            complexity::text,
            metadata::text,
            plan_analysis::text
        FROM plansight.statements
        WHERE ($1::text IS NULL OR database = $1)
          AND ($2::double precision IS NULL OR last_seen >= to_timestamp($2))
          AND ($3::double precision IS NULL OR first_seen <= to_timestamp($3))
    ";

    let stmt_rows = client
        .query(stmt_sql, &[&db_filter, &since_epoch, &until_epoch])
        .await
        .map_err(|e| classify_pg_error(e, "plansight.statements"))?;

    let mut statements = Vec::with_capacity(stmt_rows.len());
    for row in &stmt_rows {
        statements.push(pg_row_to_statement(row, options.write_options.redact));
    }

    let hist_sql = "
        SELECT
            fingerprint,
            database,
            extract(epoch FROM bucket)::double precision AS bucket_epoch,
            calls,
            total_time_ms,
            min_time_ms,
            max_time_ms
        FROM plansight.query_histogram
        WHERE ($1::text IS NULL OR database = $1)
          AND ($2::double precision IS NULL OR bucket >= to_timestamp(floor($2 / 3600.0) * 3600.0))
          AND ($3::double precision IS NULL OR bucket <= to_timestamp($3))
    ";

    let hist_rows = client
        .query(hist_sql, &[&db_filter, &since_epoch, &until_epoch])
        .await
        .map_err(|e| classify_pg_error(e, "plansight.query_histogram"))?;

    let histograms: Vec<HistogramRecord> = hist_rows.iter().map(pg_row_to_histogram).collect();
    Ok((statements, histograms))
}

async fn fetch_archival_in_tx(
    client: &Client,
    histogram_older_than: DateTime<Utc>,
    prune_inactive_statements: Option<DateTime<Utc>>,
    redact: bool,
) -> Result<(Vec<StatementRecord>, Vec<HistogramRecord>)> {
    let hist_cutoff = dt_to_epoch(histogram_older_than);

    let hist_rows = client
        .query(
            "SELECT
                fingerprint,
                database,
                extract(epoch FROM bucket)::double precision AS bucket_epoch,
                calls,
                total_time_ms,
                min_time_ms,
                max_time_ms
             FROM plansight.query_histogram
             WHERE bucket < to_timestamp($1)",
            &[&hist_cutoff],
        )
        .await
        .map_err(|e| classify_pg_error(e, "plansight.query_histogram"))?;
    let histograms: Vec<HistogramRecord> = hist_rows.iter().map(pg_row_to_histogram).collect();

    let statements = if let Some(inactive_before) = prune_inactive_statements {
        let inactive_epoch = dt_to_epoch(inactive_before);
        let stmt_rows = client
            .query(
                "SELECT
                    fingerprint,
                    database,
                    query_id,
                    normalized_query,
                    representative_sql,
                    representative_plan,
                    calls,
                    total_time_ms,
                    sum_sq_time_ms,
                    min_time_ms,
                    max_time_ms,
                    slo_breaches,
                    extract(epoch FROM first_seen)::double precision AS first_seen_epoch,
                    extract(epoch FROM last_seen)::double precision  AS last_seen_epoch,
                    latency_buckets,
                    complexity::text,
                    metadata::text,
                    plan_analysis::text
                 FROM plansight.statements
                 WHERE last_seen < to_timestamp($1)",
                &[&inactive_epoch],
            )
            .await
            .map_err(|e| classify_pg_error(e, "plansight.statements"))?;
        stmt_rows
            .iter()
            .map(|r| pg_row_to_statement(r, redact))
            .collect()
    } else {
        Vec::new()
    };

    Ok((statements, histograms))
}

fn pg_row_to_statement(row: &tokio_postgres::Row, redact: bool) -> StatementRecord {
    let fingerprint: String = row.get(0);
    let database: String = row.get(1);
    let query_id: Option<i64> = row.get(2);
    let normalized_query_raw: String = row.get(3);
    let representative_sql_raw: String = row.get(4);
    let representative_plan_raw: String = row.get(5);
    let calls: i64 = row.get(6);
    let total_time_ms: f64 = row.get(7);
    let sum_sq_time_ms: f64 = row.get(8);
    let min_time_ms: f64 = row.get(9);
    let max_time_ms: f64 = row.get(10);
    let slo_breaches: i64 = row.get(11);
    let first_seen_epoch: f64 = row.get(12);
    let last_seen_epoch: f64 = row.get(13);
    let buckets_vec: Option<Vec<i64>> = row.get(14);
    let complexity_json: Option<String> = row.get(15);
    let metadata_json: Option<String> = row.get(16);
    let plan_analysis_json_raw: Option<String> = row.get(17);

    let count = calls.max(0) as u64;
    let mean_ms = if count > 0 {
        total_time_ms / count as f64
    } else {
        0.0
    };
    let variance = if count > 0 {
        (sum_sq_time_ms / count as f64 - mean_ms * mean_ms).max(0.0)
    } else {
        0.0
    };
    let std_dev_ms = variance.sqrt();

    let latency_buckets: Option<[i64; LATENCY_BUCKET_COUNT]> = buckets_vec.and_then(|v| {
        if v.len() == LATENCY_BUCKET_COUNT {
            let mut arr = [0i64; LATENCY_BUCKET_COUNT];
            arr.copy_from_slice(&v);
            Some(arr)
        } else {
            None
        }
    });

    let (p25, p50, p90, p95, p99) = match &latency_buckets {
        Some(b) => (
            estimate_percentile_ms(b, 0.25, min_time_ms, max_time_ms),
            estimate_percentile_ms(b, 0.50, min_time_ms, max_time_ms),
            estimate_percentile_ms(b, 0.90, min_time_ms, max_time_ms),
            estimate_percentile_ms(b, 0.95, min_time_ms, max_time_ms),
            estimate_percentile_ms(b, 0.99, min_time_ms, max_time_ms),
        ),
        None => (None, None, None, None, None),
    };

    let (complexity_score, complexity_class) = complexity_json
        .as_deref()
        .and_then(|s| {
            serde_json::from_str::<pg_plansight_core::sql_analysis::ComplexityScore>(s).ok()
        })
        .map(|c| (Some(c.total_score), Some(format!("{:?}", c.classification))))
        .unwrap_or((None, None));

    let (operation, workload_type) = metadata_json
        .as_deref()
        .and_then(|s| {
            serde_json::from_str::<pg_plansight_core::sql_analysis::QueryMetadata>(s).ok()
        })
        .map(|m| {
            (
                Some(format!("{:?}", m.operation)),
                Some(format!("{:?}", m.classification.workload_type)),
            )
        })
        .unwrap_or((None, None));

    let (total_findings, critical_findings, high_findings, plan_assessment) = if let Some(pa_str) =
        plan_analysis_json_raw.as_deref()
        && let Some(er) = deserialize_plan_analysis(pa_str)
    {
        let sum = &er.combined_result.summary;
        let crit = *sum
            .severity_counts
            .get(&pg_plansight_core::analysis::Severity::Critical)
            .unwrap_or(&0) as u32;
        let high = *sum
            .severity_counts
            .get(&pg_plansight_core::analysis::Severity::High)
            .unwrap_or(&0) as u32;
        (
            Some(sum.total_findings as u32),
            Some(crit),
            Some(high),
            Some(format!("{:?}", sum.performance_assessment)),
        )
    } else {
        (None, None, None, None)
    };

    // Compute plan_shape_hash from the representative plan if present.
    let shape_hash = if !representative_plan_raw.trim().is_empty() {
        let tmp_ts = epoch_to_dt(last_seen_epoch);
        pg_plansight_core::query_plan_from_capture(
            tmp_ts,
            max_time_ms,
            representative_sql_raw.clone(),
            &representative_plan_raw,
        )
        .map(|qp| plan_shape_hash(qp.parsed()))
        .unwrap_or(0)
    } else {
        0
    };

    let (original_query, normalized_query, plan, plan_format, plan_analysis_json) = if redact {
        let safe_norm = if looks_parameterised(&normalized_query_raw) {
            Some(normalized_query_raw)
        } else {
            None
        };
        (None, safe_norm, None, None, None)
    } else {
        let plan_opt = if representative_plan_raw.trim().is_empty() {
            None
        } else {
            Some(representative_plan_raw)
        };
        let fmt_opt = plan_opt.as_deref().map(|p| match infer_plan_format(p) {
            pg_plansight_core::ExportedPlanFormat::Json => "json".to_string(),
            pg_plansight_core::ExportedPlanFormat::Text => "text".to_string(),
        });
        (
            Some(representative_sql_raw),
            Some(normalized_query_raw),
            plan_opt,
            fmt_opt,
            plan_analysis_json_raw,
        )
    };

    StatementRecord {
        fingerprint,
        database: if database.is_empty() {
            None
        } else {
            Some(database)
        },
        query_id,
        plan_shape_hash: shape_hash,
        original_query,
        normalized_query,
        formatted_query: None, // Derived lazily on demand via format_sql_query()
        plan,
        plan_format,
        planning_time_ms: None,
        execution_time_ms: None,
        count,
        total_duration_ms: total_time_ms,
        sum_sq_duration_ms: Some(sum_sq_time_ms),
        min_duration_ms: min_time_ms,
        max_duration_ms: max_time_ms,
        mean_duration_ms: mean_ms,
        std_dev_ms,
        min_timestamp: epoch_to_dt(first_seen_epoch),
        max_timestamp: epoch_to_dt(last_seen_epoch),
        p25_ms: p25,
        p50_ms: p50,
        p90_ms: p90,
        p95_ms: p95,
        p99_ms: p99,
        percentiles_estimated: true,
        slo_breaches: Some(slo_breaches),
        latency_buckets,
        complexity_score,
        complexity_class,
        operation,
        workload_type,
        regression_status: None,
        plan_assessment,
        total_findings,
        critical_findings,
        high_findings,
        complexity_json,
        metadata_json,
        plan_analysis_json,
        regression_analysis_json: None,
    }
}

fn pg_row_to_histogram(row: &tokio_postgres::Row) -> HistogramRecord {
    let fingerprint: String = row.get(0);
    let database: String = row.get(1);
    let bucket_epoch: f64 = row.get(2);
    let calls: i64 = row.get(3);
    let total_time_ms: f64 = row.get(4);
    let min_time_ms: f64 = row.get(5);
    let max_time_ms: f64 = row.get(6);
    let count = calls.max(0) as u64;
    HistogramRecord {
        fingerprint,
        database: if database.is_empty() {
            None
        } else {
            Some(database)
        },
        bucket_start: epoch_to_dt(bucket_epoch),
        count,
        total_duration_ms: total_time_ms,
        min_duration_ms: min_time_ms,
        max_duration_ms: max_time_ms,
        mean_duration_ms: if count > 0 {
            total_time_ms / count as f64
        } else {
            0.0
        },
    }
}

/// Estimate percentile (ms) from non-cumulative `latency_buckets` using linear
/// interpolation within the bucket holding `q`, clamped to `[min_time_ms, max_time_ms]`.
fn estimate_percentile_ms(
    buckets: &[i64; LATENCY_BUCKET_COUNT],
    q: f64,
    min_time_ms: f64,
    max_time_ms: f64,
) -> Option<f64> {
    let total: i64 = buckets.iter().sum();
    if total <= 0 {
        return None;
    }
    let lo_clamp = min_time_ms.min(max_time_ms);
    let hi_clamp = max_time_ms.max(lo_clamp);
    let target = q * total as f64;
    let mut cumulative = 0i64;
    let mut lower_ms = 0.0f64;
    for (idx, &n) in buckets.iter().enumerate() {
        let prev = cumulative;
        cumulative += n;
        let upper_ms = if idx < LATENCY_BUCKET_BOUNDS_SECONDS.len() {
            (LATENCY_BUCKET_BOUNDS_SECONDS[idx] * 1000.0)
                .min(hi_clamp)
                .max(lower_ms)
        } else {
            hi_clamp.max(lower_ms)
        };
        if cumulative as f64 >= target {
            if n <= 0 {
                return Some(upper_ms.clamp(lo_clamp, hi_clamp));
            }
            let frac = ((target - prev as f64) / n as f64).clamp(0.0, 1.0);
            return Some((lower_ms + frac * (upper_ms - lower_ms)).clamp(lo_clamp, hi_clamp));
        }
        lower_ms = upper_ms;
    }
    Some(hi_clamp)
}

fn dt_to_epoch(dt: DateTime<Utc>) -> f64 {
    dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9
}

fn epoch_to_dt(epoch: f64) -> DateTime<Utc> {
    let secs = epoch.trunc() as i64;
    let nanos = ((epoch.fract() * 1e9).clamp(0.0, 999_999_999.0)) as u32;
    Utc.timestamp_opt(secs, nanos)
        .single()
        .unwrap_or_else(Utc::now)
}

fn classify_pg_error(e: tokio_postgres::Error, table: &str) -> anyhow::Error {
    if let Some(db_err) = e.as_db_error() {
        let code = db_err.code().code();
        if code == "42P01" || code == "3F000" {
            return anyhow::anyhow!(
                "table {table} does not exist — is the pg_plansight extension installed in this database? (run CREATE EXTENSION pg_plansight;)"
            );
        }
        if code == "42501" {
            return anyhow::anyhow!(
                "permission denied reading {table} — note that pg_read_all_stats only grants access to label-safe plansight.metrics* views; grant SELECT on {table} to pull statements and plans"
            );
        }
    }
    anyhow::Error::new(e).context(format!("querying {table}"))
}
