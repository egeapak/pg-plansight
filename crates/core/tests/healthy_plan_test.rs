//! Runs the default analyzers on real PostgreSQL 16 plans that have no problem,
//! and asserts that the findings that used to be false alarms do not appear.
//!
//! `fixtures/pg16_healthy_plans.log` comes from `auto_explain` with
//! `log_analyze = on` on two freshly analyzed tables. The last text plan is a
//! real cross join, so the tests also show that the rule still works.

use pg_plansight_core::analysis::engine::AnalysisEngineBuilder;
use pg_plansight_core::analysis::{AnalysisContext, Finding, FindingType};
use pg_plansight_core::log_parser::PostgreSQLLogParser;

const PLANS: &str = include_str!("fixtures/pg16_healthy_plans.log");
const CROSS_JOIN: &str = "small a, small b";

/// The query text and the findings of each plan in the fixture.
fn findings() -> Vec<(String, Vec<Finding>)> {
    let plans = PostgreSQLLogParser::new()
        .parse_string_with_progress(PLANS, |_, _| {})
        .expect("fixture must parse");
    assert_eq!(plans.len(), 8);

    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    plans
        .iter()
        .map(|plan| {
            let result = engine.analyze(&plan.parsed, &AnalysisContext::new());
            let findings = result.combined_result.all_findings();
            (
                plan.query_text().to_string(),
                findings.into_iter().cloned().collect(),
            )
        })
        .collect()
}

#[test]
fn index_nested_loops_are_not_cartesian_products() {
    for (query, findings) in findings() {
        let flagged = findings
            .iter()
            .any(|f| f.finding_type == FindingType::CartesianProduct);
        assert_eq!(flagged, query.contains(CROSS_JOIN), "{query}");
    }
}

#[test]
fn accurate_estimates_give_no_estimation_finding() {
    for (query, findings) in findings() {
        let flagged: Vec<_> = findings
            .iter()
            .filter(|f| {
                matches!(&f.finding_type, FindingType::Custom(name) if name.starts_with("EstimationPattern"))
            })
            .collect();
        assert!(flagged.is_empty(), "{query}: {flagged:#?}");
    }
}

#[test]
fn startup_cost_is_reported_at_most_once_per_plan() {
    for (query, findings) in findings() {
        let count = findings
            .iter()
            .filter(|f| f.finding_type == FindingType::Custom("StartupCostDominant".to_string()))
            .count();
        assert!(count <= 1, "{query}: {count} findings");
    }
}

#[test]
fn repeated_inner_scans_are_not_blamed_on_the_nested_loop() {
    for (query, findings) in findings() {
        for finding in findings {
            if finding.finding_type == FindingType::ExpensiveOperation {
                let node = &finding.metadata["dominant_node"];
                assert_eq!(
                    node.starts_with("Nested Loop"),
                    query.contains(CROSS_JOIN),
                    "{query}: {node}"
                );
            }
        }
    }
}

#[test]
fn point_lookups_have_no_findings() {
    for (query, findings) in findings() {
        if query.contains("u.id=5") || query.contains("limit 7") {
            assert!(findings.is_empty(), "{query}: {findings:#?}");
        }
    }
}
