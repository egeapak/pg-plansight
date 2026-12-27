use chrono::{Duration, Utc};
use pg_plansight_core::{
    ExecutionRecord, HourlyMetrics, NodeType, ParsedPlan, PerformancePercentiles, PlanCost,
    PlanNode, PlanProperties, PlanSource, ProcessedQuery, QueryGroupStatistics, QueryPlan,
    ScanType, TableReference,
};
use std::collections::HashMap as StdHashMap;
use std::sync::Arc;

pub fn sample_query(
    db: &str,
    sql: &str,
    norm: &str,
    table: &str,
    mean_ms: f64,
    count: usize,
    base_ts: chrono::DateTime<Utc>,
) -> (String, ProcessedQuery) {
    let raw_plan = format!(
        "Seq Scan on {table}  (cost=0.00..10.00 rows=100 width=32) (actual time=0.100..{mean_ms:.3} rows=100 loops=1)\n  Filter: (email = 'secret@example.com'::text)"
    );
    let root = PlanNode {
        node_type: NodeType::Scan(ScanType::SeqScan {
            table: TableReference {
                schema: None,
                name: table.to_string(),
                alias: None,
            },
        }),
        cost: PlanCost {
            startup_cost: 0.0,
            min_total_cost: 10.0,
            max_total_cost: 10.0,
            estimated_rows: 100,
            estimated_width: 32,
        },
        actuals: None,
        children: Vec::new(),
        properties: PlanProperties::default(),
        original_text: format!("Seq Scan on {table}"),
    };
    let qp = QueryPlan {
        database: Some(Arc::from(db)),
        timestamp: base_ts,
        duration_ms: mean_ms,
        query_text: sql.to_string(),
        normalized_query: norm.to_string(),
        formatted_query: sql.to_string(),
        source: PlanSource::Text {
            raw_text: raw_plan,
            plan_lines: Vec::new(),
        },
        parsed: ParsedPlan {
            root,
            planning_time_ms: Some(0.2),
            execution_time_ms: Some(mean_ms),
        },
    };
    let mut hourly = StdHashMap::new();
    hourly.insert(
        base_ts,
        HourlyMetrics {
            count,
            total_duration_ms: mean_ms * count as f64,
            min_duration_ms: mean_ms * 0.5,
            max_duration_ms: mean_ms * 1.5,
            mean_duration_ms: mean_ms,
        },
    );
    let executions: Vec<ExecutionRecord> = (0..count)
        .map(|i| ExecutionRecord {
            timestamp: base_ts + Duration::seconds(i as i64 * 10),
            duration_ms: mean_ms,
        })
        .collect();
    let pq = ProcessedQuery {
        representative_plan: qp,
        statistics: QueryGroupStatistics {
            count,
            total_duration_ms: mean_ms * count as f64,
            min_duration_ms: mean_ms * 0.5,
            max_duration_ms: mean_ms * 1.5,
            mean_duration_ms: mean_ms,
            std_dev_ms: 1.5,
            min_timestamp: base_ts,
            max_timestamp: base_ts + Duration::seconds(count as i64 * 10),
            percentiles: PerformancePercentiles {
                p25: mean_ms * 0.8,
                p50: mean_ms,
                p90: mean_ms * 1.2,
                p95: mean_ms * 1.3,
                p99: mean_ms * 1.4,
            },
            hourly_histogram: hourly,
            executions,
        },
        complexity_score: None,
        metadata: None,
        regression_analysis: None,
        plan_analysis: None,
        imported_fingerprint: None,
    };
    let key = pg_plansight_core::grouping::group_key(&pq.fingerprint(), db);
    (key, pq)
}
