//! Bridges the embeddable core parser/analyzers to the cumulative-statistics
//! rows the extension persists. Pure Rust: no Postgres calls happen here, so it
//! is safe to run on the single backend thread.

use pg_plansight_core::analysis::{
    engine::{AnalysisEngine, AnalysisEngineBuilder},
    AnalysisContext, WorkloadImpactContext,
};
use pg_plansight_core::ml::FeatureVector;
use pg_plansight_core::{
    latency_bucket_index, plan_entry_from_capture, LogLinePrefix, PostgreSQLLogParser,
    ProcessedQuery, QueryGrouper, LATENCY_BUCKET_COUNT, UNKNOWN_DATABASE,
};
use std::collections::HashMap;

thread_local! {
    /// Kept for the life of the process: building one compiles several regexes
    /// (about 0.85 ms), and synchronous mode needs one for every capture.
    static CAPTURE_PARSER: PostgreSQLLogParser = PostgreSQLLogParser::new();
}

/// One captured execution from the in-process hook (Phase 2b).
pub struct Capture {
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub duration_ms: f64,
    pub query_text: String,
    /// EXPLAIN (FORMAT TEXT) output rendered in-process.
    pub plan_text: String,
    /// Core `queryId` (`compute_query_id`), 0 when unavailable (PG12/PG13, or the
    /// GUC is off). Lets rows join to `pg_stat_statements`.
    pub query_id: i64,
}

/// One hour-bucket of executions for a single fingerprint.
pub struct HistBucket {
    /// Unix epoch seconds (fractional) of the hour-truncated bucket start.
    pub bucket_epoch: f64,
    pub calls: i64,
    pub total_time_ms: f64,
    pub min_time_ms: f64,
    pub max_time_ms: f64,
}

/// One minute of executions for a single fingerprint, for the short-lived
/// metrics window.
pub struct WindowBucket {
    /// Unix epoch seconds of the minute start.
    pub minute_epoch: f64,
    pub calls: i64,
    pub total_time_ms: f64,
    /// Non-cumulative latency bucket counts (`LATENCY_BUCKET_COUNT` entries).
    pub latency_buckets: Vec<i64>,
}

/// One query group's aggregate, in a form whose timing fields merge trivially
/// (add for sums, min/max for extremes) into the cumulative tables.
pub struct StatRow {
    pub fingerprint: String,
    /// Core `queryId` of the representative execution (`None` when unavailable).
    pub query_id: Option<i64>,
    pub normalized_query: String,
    pub representative_sql: String,
    /// Raw plan text of the slowest-seen execution.
    pub representative_plan: String,
    pub calls: i64,
    pub total_time_ms: f64,
    /// Sum of squared durations, used to derive a population stddev later.
    pub sum_sq_time_ms: f64,
    pub min_time_ms: f64,
    pub max_time_ms: f64,
    /// Count of captured executions whose duration exceeded the active
    /// `plansight.slo_threshold_ms` at capture time. Additive across merges; 0
    /// when the SLO GUC is disabled (threshold <= 0). Independent of timing
    /// counters so the threshold can change over the life of a fingerprint.
    pub slo_breaches: i64,
    /// Unix epoch seconds (fractional) for the earliest/latest execution.
    pub first_seen_epoch: f64,
    pub last_seen_epoch: f64,
    /// Rich analysis of the representative plan (same data the TUI shows),
    /// serialized as JSON. `None` if the analyzer produced nothing.
    pub complexity: Option<serde_json::Value>,
    pub metadata: Option<serde_json::Value>,
    pub plan_analysis: Option<serde_json::Value>,
    /// Per-hour execution histogram for this fingerprint in this batch.
    pub histogram: Vec<HistBucket>,
    /// Database the statements ran in. `None` means the current database (hook
    /// capture, which only ever persists its own database's records).
    pub database: Option<String>,
    /// Non-cumulative latency bucket counts over this batch's executions
    /// (`LATENCY_BUCKET_COUNT` entries, last is overflow).
    pub latency_buckets: Vec<i64>,
    /// Per-minute counts for the short-lived metrics window.
    pub window: Vec<WindowBucket>,
    /// Extracted 16-lane feature observation for online multivariate drift detection.
    pub drift_features: Option<FeatureVector>,
}

// The per-statement spread/SLO stats (stddev, cv, slo_breach_pct) are computed
// canonically by the `statements_summary` SQL view and covered there by
// #[pg_test]; `count_slo_breaches` is the one derived helper the capture path
// itself calls (to fill `slo_breaches` before the UPSERT).
impl StatRow {
    /// Count durations strictly greater than `threshold_ms`. A threshold <= 0.0
    /// means "SLO disabled" → always 0 (so an unset GUC never inflates the
    /// count). Pure; unit-tested. NaN durations never count (NaN > x is false).
    pub fn count_slo_breaches(durations_ms: &[f64], threshold_ms: f64) -> i64 {
        if threshold_ms <= 0.0 {
            return 0;
        }
        durations_ms.iter().filter(|&&d| d > threshold_ms).count() as i64
    }
}

/// Parse a chunk of auto_explain log text and reduce it to one [`StatRow`] per
/// distinct query fingerprint, computing the same per-group analysis the TUI
/// renders (complexity, metadata, plan findings) for the representative plan.
pub fn aggregate_log(
    log_text: &str,
    slo_threshold_ms: f64,
    log_line_prefix: LogLinePrefix,
) -> Vec<StatRow> {
    if log_text.trim().is_empty() {
        return Vec::new();
    }

    let mut parser = PostgreSQLLogParser::new().with_log_line_prefix(log_line_prefix);
    // Fold each plan into its group as it is parsed. Inside a backend an
    // allocation failure aborts the process, so holding every plan of a chunk
    // resident is a risk this can simply not take.
    let mut grouper = QueryGrouper::new();
    if parser
        .parse_string_into_grouper(log_text, |_, _| {}, &mut grouper)
        .is_err()
    {
        // A malformed chunk yields no statistics rather than aborting.
        return Vec::new();
    }
    if grouper.group_count() == 0 {
        return Vec::new();
    }

    // Log mode carries no core queryId, so the side table is empty.
    let qid_by_fingerprint = HashMap::new();
    let processed = grouper.finish();
    let batch_total_duration_ms = batch_total_duration(processed.values());
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    processed
        .into_values()
        .map(|pq| {
            let mut row = build_stat_row(
                &parser,
                &engine,
                pq,
                &qid_by_fingerprint,
                slo_threshold_ms,
                batch_total_duration_ms,
            );
            row.database
                .get_or_insert_with(|| UNKNOWN_DATABASE.to_string());
            row
        })
        .collect()
}

/// Reduce a batch of in-process captures (Phase 2b) to one [`StatRow`] per
/// distinct fingerprint, using the same grouping/analysis as [`aggregate_log`].
pub fn aggregate_captures(captures: Vec<Capture>, slo_threshold_ms: f64) -> Vec<StatRow> {
    // Map fingerprint → core queryId (any non-zero in the group). Keying on the
    // fingerprint (shared by all executions of a group) means the
    // representative row gets the group's id even if its own execution recorded
    // id 0, and avoids threading the id through the core parser.
    let mut qid_by_fingerprint: HashMap<String, i64> = HashMap::new();
    let mut grouper = QueryGrouper::new();
    for c in captures {
        let qid = c.query_id;
        let Ok(entry) =
            plan_entry_from_capture(c.timestamp, c.duration_ms, c.query_text, &c.plan_text)
        else {
            continue;
        };
        if let Some(fingerprint) = grouper.fold_and_identify(entry) {
            if qid != 0 {
                qid_by_fingerprint
                    .entry(format!("{fingerprint:016x}"))
                    .or_insert(qid);
            }
        }
    }
    if grouper.group_count() == 0 {
        return Vec::new();
    }
    let processed = grouper.finish();
    let batch_total_duration_ms = batch_total_duration(processed.values());
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    CAPTURE_PARSER.with(|parser| {
        processed
            .into_values()
            .map(|pq| {
                build_stat_row(
                    parser,
                    &engine,
                    pq,
                    &qid_by_fingerprint,
                    slo_threshold_ms,
                    batch_total_duration_ms,
                )
            })
            .collect()
    })
}

/// Sum finite positive `total_duration_ms` across all groups in a batch so each
/// group can compute its `total_time_share`.
fn batch_total_duration<'a>(queries: impl IntoIterator<Item = &'a ProcessedQuery>) -> f64 {
    queries
        .into_iter()
        .map(|pq| pq.statistics.total_duration_ms)
        .filter(|d| d.is_finite() && *d > 0.0)
        .sum()
}

/// Build the cumulative-stats row for one fingerprint group. Shared by the log
/// and in-process capture paths so both persist identical data.
fn build_stat_row(
    parser: &PostgreSQLLogParser,
    engine: &AnalysisEngine,
    pq: ProcessedQuery,
    qid_by_fingerprint: &HashMap<String, i64>,
    slo_threshold_ms: f64,
    batch_total_duration_ms: f64,
) -> StatRow {
    let stats = &pq.statistics;
    // Exact sum of squares from the per-execution records, so cumulative merges
    // stay exact. (The summary view's E[X^2]-E[X]^2 stddev is fine for realistic
    // ms-scale latencies; a Welford form is a Phase 3 option.)
    let sum_sq: f64 = stats
        .executions
        .iter()
        .map(|e| e.duration_ms * e.duration_ms)
        .sum();

    // Count executions whose duration exceeded the active SLO threshold. The
    // counting rule lives in one tested place (`count_slo_breaches`); a
    // threshold <= 0 disables it (yields 0).
    let durations: Vec<f64> = stats.executions.iter().map(|e| e.duration_ms).collect();
    let slo_breaches = StatRow::count_slo_breaches(&durations, slo_threshold_ms);

    // Rich analysis of the representative (slowest) plan — the same analyzers the
    // TUI runs. Failures degrade to NULL, never abort. Stats-only captures
    // (capture_plan=off) carry no plan, so there is nothing to analyze: store
    // NULL rather than an empty analysis, and skip the analyzer work entirely.
    let has_plan = !pq.representative_plan.raw_plan().trim().is_empty();
    let total_time_share = if batch_total_duration_ms > 0.0
        && stats.total_duration_ms.is_finite()
        && stats.total_duration_ms > 0.0
    {
        (stats.total_duration_ms / batch_total_duration_ms).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let workload = WorkloadImpactContext {
        execution_count: stats.count as u64,
        mean_duration_ms: stats.mean_duration_ms,
        p95_duration_ms: stats.percentiles.p95,
        total_time_share,
    };
    let (complexity, metadata, plan_analysis) = if has_plan {
        (
            parser
                .analyze_complexity(&pq.representative_plan)
                .and_then(|c| serde_json::to_value(c).ok()),
            parser
                .extract_metadata(&pq.representative_plan)
                .and_then(|m| serde_json::to_value(m).ok()),
            run_plan_analysis(engine, &pq.representative_plan, workload),
        )
    } else {
        (None, None, None)
    };

    let drift_features = Some(if has_plan {
        pg_plansight_core::ml::extract_features(&pq, 0)
    } else {
        pg_plansight_core::ml::extract_features_from_parts(
            stats.mean_duration_ms,
            stats.percentiles.p95,
            stats.std_dev_ms,
            stats.max_timestamp,
            None,
            0,
        )
    });

    let histogram = stats
        .hourly_histogram
        .iter()
        .map(|(bucket, m)| HistBucket {
            bucket_epoch: epoch_secs(*bucket),
            calls: m.count as i64,
            total_time_ms: m.total_duration_ms,
            min_time_ms: m.min_duration_ms,
            max_time_ms: m.max_duration_ms,
        })
        .collect();

    let mut latency_buckets = vec![0i64; LATENCY_BUCKET_COUNT];
    let mut minutes: HashMap<i64, WindowBucket> = HashMap::new();
    for execution in &stats.executions {
        let bucket = latency_bucket_index(execution.duration_ms);
        latency_buckets[bucket] += 1;
        let minute = execution.timestamp.timestamp().div_euclid(60) * 60;
        let entry = minutes.entry(minute).or_insert_with(|| WindowBucket {
            minute_epoch: minute as f64,
            calls: 0,
            total_time_ms: 0.0,
            latency_buckets: vec![0; LATENCY_BUCKET_COUNT],
        });
        entry.calls += 1;
        entry.total_time_ms += execution.duration_ms;
        entry.latency_buckets[bucket] += 1;
    }
    let mut window: Vec<WindowBucket> = minutes.into_values().collect();
    window.sort_unstable_by(|a, b| a.minute_epoch.total_cmp(&b.minute_epoch));

    let representative_sql = pq.representative_plan.query_text().to_string();
    let fingerprint = pq.fingerprint();
    let query_id = qid_by_fingerprint.get(&fingerprint).copied();

    StatRow {
        fingerprint,
        database: pq.database().map(str::to_string),
        query_id,
        normalized_query: pq.representative_plan.normalized_query.clone(),
        representative_sql,
        representative_plan: pq.representative_plan.raw_plan().to_string(),
        calls: stats.count as i64,
        total_time_ms: stats.total_duration_ms,
        sum_sq_time_ms: sum_sq,
        min_time_ms: stats.min_duration_ms,
        max_time_ms: stats.max_duration_ms,
        slo_breaches,
        first_seen_epoch: epoch_secs(stats.min_timestamp),
        last_seen_epoch: epoch_secs(stats.max_timestamp),
        complexity,
        metadata,
        plan_analysis,
        histogram,
        latency_buckets,
        window,
        drift_features,
    }
}

/// Run the plan analysis engine (the same analyzer set the TUI uses) over a
/// representative plan and serialize the combined findings.
fn run_plan_analysis(
    engine: &AnalysisEngine,
    plan: &pg_plansight_core::QueryPlan,
    workload: WorkloadImpactContext,
) -> Option<serde_json::Value> {
    let context = AnalysisContext::new()
        .with_query_duration(plan.duration_ms)
        .with_workload_context(workload);
    let result = engine.analyze(&plan.parsed, &context);
    // EngineResult isn't Serialize, but its combined findings are.
    serde_json::to_value(result.combined_result).ok()
}

fn epoch_secs(ts: chrono::DateTime<chrono::Utc>) -> f64 {
    ts.timestamp_micros() as f64 / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_plan_does_not_panic() {
        // The worker runs aggregate_captures over captured (possibly truncated
        // or odd) plan text; it must never panic, only yield fewer/zero rows.
        let cap = Capture {
            timestamp: chrono::Utc::now(),
            duration_ms: 1.0,
            query_text: "definitely not sql ;;;".to_string(),
            plan_text: "\u{0}garbage\nnot a plan  (cost=??) actual\n  ->  ???".to_string(),
            query_id: 0,
        };
        let rows = aggregate_captures(vec![cap], 0.0);
        // No panic is the assertion; row count is unconstrained.
        let _ = rows.len();
    }

    #[test]
    fn stats_only_capture_records_row_without_plan_or_analysis() {
        // capture_plan=off pushes an empty plan; the capture must still produce a
        // stats row (timing/calls) but with no plan and no plan analysis.
        let cap = Capture {
            timestamp: chrono::Utc::now(),
            duration_ms: 12.5,
            query_text: "SELECT * FROM orders WHERE id = 7".to_string(),
            plan_text: String::new(),
            query_id: 42,
        };
        let rows = aggregate_captures(vec![cap], 0.0);
        assert_eq!(rows.len(), 1, "stats-only capture still yields a row");
        let r = &rows[0];
        assert_eq!(r.calls, 1);
        assert_eq!(r.max_time_ms, 12.5);
        assert!(r.representative_plan.is_empty(), "no plan stored");
        assert!(r.plan_analysis.is_none(), "no analysis without a plan");
        assert!(r.complexity.is_none());
        assert_eq!(r.query_id, Some(42));
    }

    #[test]
    fn test_slo_breach_count() {
        // 200, 300 exceed 100 → 2.
        assert_eq!(StatRow::count_slo_breaches(&[10.0, 200.0, 300.0], 100.0), 2);
        // Disabled threshold (0) → 0.
        assert_eq!(StatRow::count_slo_breaches(&[10.0, 200.0, 300.0], 0.0), 0);
        // Negative threshold → 0.
        assert_eq!(StatRow::count_slo_breaches(&[200.0], -5.0), 0);
        // Strictly greater: a duration equal to the threshold does not count.
        assert_eq!(StatRow::count_slo_breaches(&[100.0], 100.0), 0);
        // Empty.
        assert_eq!(StatRow::count_slo_breaches(&[], 100.0), 0);
    }

    const TWO_DATABASE_LOG: &str = "\
2025-01-15 10:00:00.000 UTC [1] alice@shop LOG:  duration: 10.0 ms  plan:\n\tQuery Text: SELECT * FROM t WHERE id = 1\n\tResult  (cost=0.00..0.01 rows=1 width=4)\n\
2025-01-15 10:00:01.000 UTC [2] bob@crm LOG:  duration: 20.0 ms  plan:\n\tQuery Text: SELECT * FROM t WHERE id = 2\n\tResult  (cost=0.00..0.01 rows=1 width=4)\n\
2025-01-15 10:00:02.000 UTC [2] bob@crm LOG:  done\n";

    #[test]
    fn log_ingest_splits_one_statement_per_database_under_one_fingerprint() {
        let prefix = LogLinePrefix::parse("%m [%p] %q%u@%d ").unwrap();
        let mut rows = aggregate_log(TWO_DATABASE_LOG, 0.0, prefix);
        rows.sort_by(|a, b| a.database.cmp(&b.database));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].database.as_deref(), Some("crm"));
        assert_eq!(rows[1].database.as_deref(), Some("shop"));
        assert_eq!(rows[0].fingerprint, rows[1].fingerprint);
        assert_eq!(
            rows[0].fingerprint,
            pg_plansight_core::calculate_query_fingerprint("SELECT * FROM t WHERE id = 1").unwrap()
        );
    }

    #[test]
    fn log_ingest_without_a_database_in_the_prefix_is_unknown() {
        let rows = aggregate_log(TWO_DATABASE_LOG, 0.0, LogLinePrefix::default());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].database.as_deref(), Some("unknown"));
        assert_eq!(rows[0].calls, 2);
    }

    #[test]
    fn hook_captures_have_no_explicit_database() {
        let cap = Capture {
            timestamp: chrono::Utc::now(),
            duration_ms: 1.0,
            query_text: "SELECT 1".to_string(),
            plan_text: "Result  (cost=0.00..0.01 rows=1 width=4)".to_string(),
            query_id: 0,
        };
        let rows = aggregate_captures(vec![cap], 0.0);
        assert_eq!(rows[0].database, None);
    }

    #[test]
    fn rows_carry_latency_buckets_and_minute_windows() {
        let log = "\
2025-01-15 10:00:00.000 UTC [1] LOG:  duration: 0.5 ms  plan:\n\tQuery Text: SELECT * FROM t WHERE id = 1\n\tResult  (cost=0.00..0.01 rows=1 width=4)\n\
2025-01-15 10:00:30.000 UTC [1] LOG:  duration: 50.0 ms  plan:\n\tQuery Text: SELECT * FROM t WHERE id = 2\n\tResult  (cost=0.00..0.01 rows=1 width=4)\n\
2025-01-15 10:01:10.000 UTC [1] LOG:  duration: 400000.0 ms  plan:\n\tQuery Text: SELECT * FROM t WHERE id = 3\n\tResult  (cost=0.00..0.01 rows=1 width=4)\n\
2025-01-15 10:02:00.000 UTC [1] LOG:  done\n";
        let rows = aggregate_log(log, 0.0, LogLinePrefix::default());
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.latency_buckets.len(), LATENCY_BUCKET_COUNT);
        assert_eq!(row.latency_buckets.iter().sum::<i64>(), row.calls);
        assert_eq!(
            row.latency_buckets[0], 1,
            "0.5 ms is within the 1 ms bucket"
        );
        assert_eq!(
            row.latency_buckets[2], 1,
            "50 ms is within the 100 ms bucket"
        );
        assert_eq!(
            row.latency_buckets[LATENCY_BUCKET_COUNT - 1],
            1,
            "400 s overflows"
        );
        let mut minutes: Vec<_> = row
            .window
            .iter()
            .map(|w| (w.minute_epoch as i64, w.calls))
            .collect();
        minutes.sort();
        assert_eq!(minutes.len(), 2);
        assert_eq!(minutes[0].1, 2);
        assert_eq!(minutes[1].1, 1);
    }

    #[test]
    fn plan_analysis_carries_impact_score_and_rank_and_drift_features() {
        let cap = Capture {
            timestamp: chrono::Utc::now(),
            duration_ms: 250.0,
            query_text: "SELECT * FROM orders WHERE customer_id = 42".to_string(),
            plan_text: "Seq Scan on orders  (cost=0.00..25000.00 rows=10 width=64) (actual time=0.500..249.000 rows=150000 loops=1)\n  Filter: (customer_id = 42)\n  Rows Removed by Filter: 500000".to_string(),
            query_id: 99,
        };
        let rows = aggregate_captures(vec![cap], 0.0);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];

        // Drift features must be extracted with plan lanes populated.
        let fv = row.drift_features.expect("drift_features populated");
        assert_eq!(fv.mask[0], 1.0, "log_mean_ms lane active");
        assert_eq!(fv.mask[3], 1.0, "log_plan_cost lane active");
        assert_ne!(fv.topology_hash, 0, "plan topology hash computed");

        // Findings in plan_analysis JSONB must carry impact_score and impact_rank,
        // and summary.top_issues must be ranked by impact.
        let analysis = row.plan_analysis.as_ref().expect("plan_analysis populated");
        let reports = analysis["reports"]
            .as_array()
            .expect("reports array present");
        let findings: Vec<&serde_json::Value> = reports
            .iter()
            .filter_map(|r| r["findings"].as_array())
            .flatten()
            .collect();
        assert!(!findings.is_empty(), "expected findings on large seq scan");
        for f in &findings {
            assert!(
                f["impact_score"].is_number(),
                "finding missing impact_score: {f}"
            );
            assert!(
                f["impact_rank"].as_u64().unwrap_or(0) >= 1,
                "finding missing positive impact_rank: {f}"
            );
        }
        let top_issues = analysis["summary"]["top_issues"]
            .as_array()
            .expect("summary.top_issues array present");
        assert!(!top_issues.is_empty(), "expected ranked top_issues");
        for pair in top_issues.windows(2) {
            let s0 = pair[0]["impact_score"].as_f64().unwrap();
            let s1 = pair[1]["impact_score"].as_f64().unwrap();
            assert!(
                s0 >= s1,
                "top_issues not sorted by impact_score DESC: {s0} < {s1}"
            );
        }
    }

    #[test]
    fn stats_only_capture_masks_plan_drift_lanes() {
        let cap = Capture {
            timestamp: chrono::Utc::now(),
            duration_ms: 15.0,
            query_text: "SELECT * FROM orders WHERE id = 7".to_string(),
            plan_text: String::new(),
            query_id: 42,
        };
        let rows = aggregate_captures(vec![cap], 0.0);
        let fv = rows[0].drift_features.expect("drift_features populated");
        assert_eq!(fv.mask[0], 1.0, "log_mean_ms active without plan");
        assert_eq!(fv.mask[3], 0.0, "log_plan_cost masked without plan");
        assert_eq!(fv.topology_hash, 0, "no topology hash without plan");
    }

    #[test]
    fn batch_total_time_share_reflects_relative_duration() {
        let plan = "Seq Scan on orders  (cost=0.00..25000.00 rows=10 width=64) (actual time=0.500..100.000 rows=150000 loops=1)\n  Filter: (customer_id = 42)\n  Rows Removed by Filter: 500000";
        let heavy = Capture {
            timestamp: chrono::Utc::now(),
            duration_ms: 900.0,
            query_text: "SELECT * FROM orders WHERE customer_id = 1".to_string(),
            plan_text: plan.to_string(),
            query_id: 1,
        };
        let light = Capture {
            timestamp: chrono::Utc::now(),
            duration_ms: 100.0,
            query_text: "SELECT * FROM invoices WHERE customer_id = 1".to_string(),
            plan_text: plan.to_string(),
            query_id: 2,
        };
        let rows = aggregate_captures(vec![heavy, light], 0.0);
        assert_eq!(rows.len(), 2);
        let heavy_row = rows.iter().find(|r| r.query_id == Some(1)).unwrap();
        let light_row = rows.iter().find(|r| r.query_id == Some(2)).unwrap();
        let heavy_top = heavy_row.plan_analysis.as_ref().unwrap()["summary"]["top_issues"][0]
            ["impact_score"]
            .as_f64()
            .unwrap();
        let light_top = light_row.plan_analysis.as_ref().unwrap()["summary"]["top_issues"][0]
            ["impact_score"]
            .as_f64()
            .unwrap();
        assert!(
            heavy_top > light_top,
            "90% time-share query should score higher than 10% time-share query: {heavy_top} <= {light_top}"
        );
    }
}
