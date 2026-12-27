//! The same statements, logged by one PostgreSQL 16 server first with
//! `auto_explain.log_format = text` and then with `json`, must give the same
//! analysis. All four logs are real server output.

use pg_plansight_core::analysis::AnalysisContext;
use pg_plansight_core::analysis::engine::AnalysisEngineBuilder;
use pg_plansight_core::ml::{
    DriftFeature, compute_plan_topology_hash, extract_features_from_parts,
};
use pg_plansight_core::{
    AggregateType, FindingType, NodeType, PlanNode, PostgreSQLLogParser, QueryPlan, UtilityType,
};
use std::collections::BTreeSet;

/// A mixed workload with parallel plans, CTEs and nested statements.
const WORKLOAD: (&str, &str) = (
    include_str!("fixtures/pg16_auto_explain_text.log"),
    include_str!("fixtures/pg16_auto_explain_json.log"),
);
/// One statement per rarer operator: full merge join, spilled hash aggregate,
/// Memoize, SetOp, MixedAggregate, Incremental Sort, backward scan, MERGE, WAL.
const PLAN_SHAPES: (&str, &str) = (
    include_str!("fixtures/pg16_plan_shapes_text.log"),
    include_str!("fixtures/pg16_plan_shapes_json.log"),
);

fn parse(log: &str) -> Vec<QueryPlan> {
    PostgreSQLLogParser::new()
        .parse_string_with_progress(log, |_, _| {})
        .expect("fixture parses")
}

fn plan_pairs() -> Vec<(QueryPlan, QueryPlan)> {
    let mut pairs = Vec::new();
    for ((text_log, json_log), shared) in [(WORKLOAD, 28), (PLAN_SHAPES, 15)] {
        // The workload logs start with setup statements that differ.
        let (mut text, mut json) = (parse(text_log), parse(json_log));
        let text = text.split_off(text.len() - shared);
        let json = json.split_off(json.len() - shared);
        pairs.extend(text.into_iter().zip(json));
    }
    for (text, json) in &pairs {
        let first_line = |plan: &QueryPlan| plan.query_text.lines().next().map(str::to_string);
        assert_eq!(first_line(text), first_line(json), "logs are out of step");
        assert!(text.is_text_plan() && json.is_json_plan());
    }
    pairs
}

/// The operators of a plan, one per line, indented by depth.
fn outline(node: &PlanNode, depth: usize, out: &mut String) {
    let label = node.original_text.split("  (cost=").next().unwrap_or("");
    out.push_str(&format!(
        "{:depth$}{} | {:?}\n",
        "",
        label.trim_start_matches("->").trim(),
        std::mem::discriminant(&node.node_type)
    ));
    for child in &node.children {
        outline(child, depth + 1, out);
    }
}

#[test]
fn operators_match() {
    for (text, json) in plan_pairs() {
        let (mut a, mut b) = (String::new(), String::new());
        outline(&text.parsed().root, 0, &mut a);
        outline(&json.parsed().root, 0, &mut b);
        assert_eq!(a, b, "{}", text.query_text);
        assert_eq!(
            compute_plan_topology_hash(text.parsed()),
            compute_plan_topology_hash(json.parsed()),
            "{}",
            text.query_text
        );
    }
}

#[test]
fn findings_match() {
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    let findings = |plan: &QueryPlan| -> BTreeSet<String> {
        engine
            .analyze(plan.parsed(), &AnalysisContext::new())
            .analyzer_results
            .iter()
            .filter_map(|result| result.report.as_ref())
            .flat_map(|report| &report.findings)
            .map(|f| {
                let paths: Vec<_> = f.affected_nodes.iter().map(|n| &n.path).collect();
                // The two logs are separate runs, so measured amounts vary.
                let title = f.title.replace(|c: char| c.is_ascii_digit(), "");
                format!("{:?} at {paths:?}: {title}", f.finding_type)
            })
            .collect()
    };
    let mut seen = BTreeSet::new();
    for (text, json) in plan_pairs() {
        let from_text = findings(&text);
        assert_eq!(from_text, findings(&json), "{}", text.query_text);
        seen.extend(from_text);
    }
    assert!(
        seen.iter().any(|f| f.starts_with("MemorySpill")),
        "{seen:?}"
    );
}

#[test]
fn drift_features_match() {
    for (text, json) in plan_pairs() {
        let features = |plan: &QueryPlan| {
            extract_features_from_parts(1.0, 1.0, 0.0, plan.timestamp, Some(plan.parsed()), 0)
        };
        let (a, b) = (features(&text), features(&json));
        assert_eq!(a.mask, b.mask, "{}", text.query_text);
        // Temp blocks depend on the plan, not on what the cache holds.
        let temp = DriftFeature::LogTempBlocks as usize;
        assert!(
            (a.values[temp] - b.values[temp]).abs() < 0.1,
            "{}: {} != {}",
            text.query_text,
            a.values[temp],
            b.values[temp]
        );
    }
}

/// PostgreSQL prints `Planned Partitions: 4  Batches: 341  Memory Usage: …
/// Disk Usage: …` for a hash aggregate, and `HashAgg Batches` in JSON.
#[test]
fn hash_aggregate_spill_is_found_in_both_formats() {
    let (text, json) = plan_pairs()
        .into_iter()
        .find(|(text, _)| text.query_text.starts_with("select g, count(*)"))
        .expect("fixture has the statement");
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    for plan in [text, json] {
        let root = &plan.parsed().root;
        assert!(
            matches!(
                root.node_type,
                NodeType::Aggregate(AggregateType::HashAggregate {
                    hash_batches: Some(341),
                    ..
                })
            ),
            "{:?}",
            root.node_type
        );
        let result = engine.analyze(plan.parsed(), &AnalysisContext::new());
        let spill = result
            .analyzer_results
            .iter()
            .filter_map(|r| r.report.as_ref())
            .flat_map(|report| &report.findings)
            .find(|f| matches!(f.finding_type, FindingType::HashJoinMemorySpill))
            .expect("the spill is reported");
        assert_eq!(spill.evidence.get("batches"), Some(&341.0));
        assert_eq!(spill.evidence.get("disk_usage_kb"), Some(&3464.0));
    }
}

#[test]
fn typed_node_details_are_filled_in_both_formats() {
    fn find<'a>(node: &'a PlanNode, out: &mut Vec<&'a PlanNode>) {
        out.push(node);
        for child in &node.children {
            find(child, out);
        }
    }
    let mut sorts = 0;
    for (text, json) in plan_pairs() {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        find(&text.parsed().root, &mut a);
        find(&json.parsed().root, &mut b);
        for (a, b) in a.into_iter().zip(b) {
            assert_eq!(a.get_property("Join Type"), b.get_property("Join Type"));
            match &a.node_type {
                // JSON always prints `Inner Unique`; text output needs VERBOSE.
                NodeType::Join(_) => {}
                // JSON nests the keys of several grouping sets one level deeper.
                _ if a.original_text.contains("MixedAggregate") => {}
                _ => assert_eq!(a.node_type, b.node_type, "{}", text.query_text),
            }
            if let NodeType::Utility(UtilityType::Sort { sort_keys, .. }) = &b.node_type {
                assert!(!sort_keys.is_empty());
                sorts += 1;
            }
        }
    }
    assert!(sorts > 0);
}

/// A node that never ran has zero loops in JSON output and `(never executed)` in text
/// output. No fixture has one, so these plans are written by hand in PostgreSQL's format.
#[test]
fn nodes_that_never_ran_match() {
    let header = "2025-06-15 10:00:00.000 UTC [1] app@shop LOG:  duration: 5.000 ms  plan:";
    let node = |name: &str, table: &str, actual: &str| {
        format!(
            r#""Node Type": "{name}", "Relation Name": "{table}", "Alias": "{table}", "Startup Cost": 0.00, "Total Cost": 9000.00, "Plan Rows": 5000000, "Plan Width": 4, {actual}"#
        )
    };
    let ran = r#""Actual Startup Time": 0.010, "Actual Total Time": 0.010, "Actual Rows": 0, "Actual Loops": 1"#;
    let never_ran = r#""Actual Startup Time": 0.000, "Actual Total Time": 0.000, "Actual Rows": 0, "Actual Loops": 0"#;
    let json = format!(
        "{header}\n\t{{\n\t  \"Query Text\": \"SELECT 1\",\n\t  \"Plan\": {{\n\t    \"Node Type\": \"Nested Loop\", \"Join Type\": \"Inner\", \"Startup Cost\": 0.00, \"Total Cost\": 20000.00, \"Plan Rows\": 1, \"Plan Width\": 4, {ran},\n\t    \"Plans\": [\n\t      {{{}}},\n\t      {{{}}}\n\t    ]\n\t  }}\n\t}}\n",
        node("Seq Scan", "a", ran),
        node("Seq Scan", "b", never_ran),
    );
    let text = format!(
        "{header}\n\
         \tQuery Text: SELECT 1\n\
         \tNested Loop  (cost=0.00..20000.00 rows=1 width=4) (actual time=0.010..0.010 rows=0 loops=1)\n\
         \t  ->  Seq Scan on a  (cost=0.00..9000.00 rows=5000000 width=4) (actual time=0.010..0.010 rows=0 loops=1)\n\
         \t  ->  Seq Scan on b  (cost=0.00..9000.00 rows=5000000 width=4) (never executed)\n"
    );
    let (text, json) = (parse(&text), parse(&json));
    let (text, json) = (&text[0], &json[0]);
    assert!(text.is_text_plan() && json.is_json_plan());

    let actuals = |plan: &QueryPlan| plan.parsed().root.children[1].actuals.clone();
    assert_eq!(actuals(text), actuals(json));
    assert_eq!(actuals(text).unwrap().actual_loops, Some(0));

    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    for plan in [text, json] {
        let result = engine.analyze(plan.parsed(), &AnalysisContext::new());
        let scans = result
            .combined_result
            .reports
            .iter()
            .flat_map(|report| &report.findings)
            .filter(|f| f.finding_type == FindingType::LargeSequentialScan)
            .count();
        assert_eq!(scans, 0, "a scan that never ran reads no rows");
    }
}
