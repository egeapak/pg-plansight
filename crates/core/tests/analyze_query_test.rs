//! The context that `AnalysisEngine::analyze_query` builds for a query group.

use pg_plansight_core::analysis::{WorkloadImpactContext, engine::AnalysisEngineBuilder};
use pg_plansight_core::{ProcessedQuery, QueryGrouper, plan_entry_from_capture, total_db_time_ms};

const PLAN: &str = "Seq Scan on orders  (cost=0.00..25000.00 rows=10 width=64) \
                    (actual time=0.500..100.000 rows=150000 loops=1)\n  \
                    Filter: (customer_id = 42)\n  Rows Removed by Filter: 500000";

fn groups() -> Vec<ProcessedQuery> {
    let mut grouper = QueryGrouper::new();
    for (table, duration_ms) in [("orders", 100.0), ("orders", 200.0), ("invoices", 100.0)] {
        let sql = format!("SELECT * FROM {table} WHERE customer_id = 1");
        let entry = plan_entry_from_capture(chrono::Utc::now(), duration_ms, sql, PLAN).unwrap();
        grouper.fold_and_identify(entry);
    }
    let mut groups: Vec<_> = grouper.finish().into_values().collect();
    groups.sort_by_key(|group| group.statistics.count);
    groups
}

#[test]
fn the_context_holds_the_statistics_of_the_group() {
    let groups = groups();
    let total = total_db_time_ms(&groups);
    assert_eq!(total, 400.0);

    let orders = &groups[1];
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    let result = engine.analyze_query(orders, total);
    assert!(!result.combined_result.ranked_findings().is_empty());
    // The representative plan is the slowest execution.
    assert_eq!(result.context.query_duration_ms, Some(200.0));
    assert_eq!(
        result.context.workload,
        Some(WorkloadImpactContext {
            execution_count: 2,
            mean_duration_ms: 150.0,
            p95_duration_ms: orders.statistics.percentiles.p95,
            total_time_share: 0.75,
        })
    );
}

#[test]
fn unusable_durations_give_no_time_share() {
    let mut groups = groups();
    let share = |query: &ProcessedQuery, total| {
        WorkloadImpactContext::for_query(query, total).total_time_share
    };
    for total in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert_eq!(share(&groups[0], total), 0.0, "total {total}");
    }
    for duration in [-5.0, f64::NAN, f64::INFINITY] {
        groups[0].statistics.total_duration_ms = duration;
        assert_eq!(share(&groups[0], 300.0), 0.0, "duration {duration}");
        assert_eq!(total_db_time_ms(&groups), 300.0, "duration {duration}");
    }
}
