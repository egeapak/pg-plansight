use super::super::consolidated_config::AnalysisConfiguration;
use super::super::traversal::{NodeVisitor, PlanTraversal};
use super::super::{
    AnalysisContext, AnalysisReport, Analyzer, Finding, FindingType, NodePath, Severity,
};
use super::plan_structure::reads_all_input_first;
use crate::{NodeType, ParsedPlan, PlanNode, UtilityType};

/// A node's estimate is "significantly off" once its misestimate ratio leaves
/// the band [0.5, 2.0] (i.e. ratio >= 2.0).
const SIGNIFICANT_MISESTIMATE: f64 = 2.0;
/// Minimum number of nodes-with-actuals before judging a *pattern*.
const MIN_NODES_FOR_PATTERN: usize = 4;
/// Minimum significantly-off nodes before calling it systematic (so a single
/// outlier doesn't trip the systematic rule).
const MIN_SIGNIFICANT_FOR_SYSTEMATIC: usize = 2;
/// Fraction of significant nodes that must skew the same way to be "systematic".
const SYSTEMATIC_AGREEMENT: f64 = 0.8;
/// Average misestimate among significant nodes required to flag systematic.
const SYSTEMATIC_AVG_RATIO: f64 = 3.0;
/// A lone node this far off (with the rest accurate) is an "outlier".
const OUTLIER_RATIO: f64 = 50.0;

/// Whole-plan view of planner estimate accuracy. Complements the per-node
/// `RowEstimationAnalyzer` by classifying the *pattern*: systematic skew (stale
/// stats → ANALYZE) vs a single anomalous node (data skew / correlated
/// predicates). Emits at most two plan-level findings using distinct custom
/// finding types so it never collides with the per-node analyzer.
pub struct EstimationHealthAnalyzer;

impl EstimationHealthAnalyzer {
    pub fn new() -> Self {
        Self
    }

    pub fn with_config(_config: &AnalysisConfiguration) -> Self {
        Self::new()
    }
}

impl Default for EstimationHealthAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl Analyzer for EstimationHealthAnalyzer {
    fn analyze(&self, plan: &ParsedPlan, context: &AnalysisContext) -> AnalysisReport {
        let mut report = AnalysisReport::new("EstimationHealthAnalyzer".to_string())
            .with_metadata("version", self.version());

        let mut visitor = EstimationVisitor::new();
        PlanTraversal::depth_first(plan, &mut visitor, context);

        let over = visitor.nodes_overestimated;
        let under = visitor.nodes_underestimated;
        let significant = over + under;

        // --- Rule 1: systematic misestimation ---------------------------------
        if visitor.nodes_with_actuals >= MIN_NODES_FOR_PATTERN
            && significant >= MIN_SIGNIFICANT_FOR_SYSTEMATIC
        {
            let dominant = over.max(under);
            let agreement = dominant as f64 / significant as f64;
            let avg_ratio = if significant > 0 {
                visitor.significant_ratio_sum / significant as f64
            } else {
                0.0
            };

            if agreement >= SYSTEMATIC_AGREEMENT && avg_ratio >= SYSTEMATIC_AVG_RATIO {
                let direction = if under >= over { "under" } else { "over" };
                let severity = if avg_ratio >= 10.0 {
                    Severity::High
                } else {
                    Severity::Medium
                };
                report = report.add_finding(
                    Finding::new(
                        FindingType::Custom("EstimationPatternSystematic".to_string()),
                        severity,
                        "Planner systematically misestimates row counts".to_string(),
                        format!(
                            "{} of {} nodes with measured rows skew the same way (the planner \
                             {}-estimates by ~{:.0}x on average). This usually means stale or \
                             missing statistics.",
                            dominant, visitor.nodes_with_actuals, direction, avg_ratio
                        ),
                        "Run ANALYZE on the involved tables; for correlated columns consider \
                         CREATE STATISTICS (extended statistics)."
                            .to_string(),
                    )
                    .with_node(NodePath::root())
                    .with_evidence("nodes_overestimated", over as f64)
                    .with_evidence("nodes_underestimated", under as f64)
                    .with_evidence("avg_misestimate_ratio", avg_ratio),
                );
            }
        }

        // --- Rule 2: single-node outlier --------------------------------------
        // Needs at least two measured nodes so "the rest of the plan is
        // accurate" is meaningful (one anomaly against an accurate remainder).
        if visitor.nodes_with_actuals >= 2
            && significant == 1
            && visitor.max_misestimate_ratio >= OUTLIER_RATIO
        {
            let mut finding = Finding::new(
                FindingType::Custom("EstimationPatternOutlier".to_string()),
                Severity::Medium,
                "One node has a severe estimate error".to_string(),
                format!(
                    "A single node is misestimated by ~{:.0}x while the rest of the plan is \
                     accurate. This points at localized data skew or correlated predicates on \
                     that relation rather than global stale stats.",
                    visitor.max_misestimate_ratio
                ),
                "Consider CREATE STATISTICS on the correlated columns, or a partial/expression \
                 index targeting that predicate."
                    .to_string(),
            )
            .with_evidence("max_misestimate_ratio", visitor.max_misestimate_ratio);
            if let Some(path) = visitor.worst_path.clone() {
                finding = finding.with_node(path);
            }
            report = report.add_finding(finding);
        }

        report = report
            .with_metric("nodes_with_actuals", visitor.nodes_with_actuals as f64)
            .with_metric("nodes_overestimated", over as f64)
            .with_metric("nodes_underestimated", under as f64)
            .with_metric("max_misestimate_ratio", visitor.max_misestimate_ratio)
            .with_metric("root_misestimate_ratio", visitor.root_misestimate_ratio);

        report
    }

    fn name(&self) -> &'static str {
        "EstimationHealthAnalyzer"
    }

    fn description(&self) -> &'static str {
        "Classifies whole-plan estimate accuracy: systematic skew vs single-node outlier"
    }

    fn version(&self) -> &'static str {
        "1.0.0"
    }
}

struct EstimationVisitor {
    nodes_with_actuals: usize,
    nodes_overestimated: usize,
    nodes_underestimated: usize,
    significant_ratio_sum: f64,
    max_misestimate_ratio: f64,
    root_misestimate_ratio: f64,
    worst_path: Option<NodePath>,
    /// For each ancestor of the current node: can a `Limit` stop its children
    /// before they return all of their rows?
    cut_short: Vec<bool>,
}

impl EstimationVisitor {
    fn new() -> Self {
        Self {
            nodes_with_actuals: 0,
            nodes_overestimated: 0,
            nodes_underestimated: 0,
            significant_ratio_sum: 0.0,
            max_misestimate_ratio: 0.0,
            root_misestimate_ratio: 0.0,
            worst_path: None,
            cut_short: Vec::new(),
        }
    }
}

/// True for a `Limit` that stopped its input early.
///
/// The row estimate of a `Limit` is the limit only when its input is estimated
/// to be larger. Otherwise the limit is not known, and only a `Limit` that
/// returned more rows than estimated counts. A `Limit` that returned fewer rows
/// than estimated ran out of input, so the input was read to the end.
fn limit_was_reached(node: &PlanNode) -> bool {
    // InitPlans come before the input.
    let estimate_is_limit = node
        .children
        .last()
        .is_some_and(|input| input.cost.estimated_rows > node.cost.estimated_rows);
    matches!(node.node_type, NodeType::Utility(UtilityType::Limit { .. }))
        && node
            .actuals
            .as_ref()
            .and_then(|a| a.actual_rows)
            .is_some_and(|rows| {
                rows > node.cost.estimated_rows
                    || (estimate_is_limit && rows == node.cost.estimated_rows)
            })
}

impl NodeVisitor for EstimationVisitor {
    fn enter_node(&mut self, node: &PlanNode, _path: &NodePath, _context: &AnalysisContext) {
        let inherited = self.cut_short.last().copied().unwrap_or(false);
        self.cut_short
            .push(limit_was_reached(node) || (inherited && !reads_all_input_first(node)));
    }

    fn exit_node(&mut self, _node: &PlanNode, _path: &NodePath, _context: &AnalysisContext) {
        self.cut_short.pop();
    }

    fn visit_node(&mut self, node: &PlanNode, path: &NodePath, _context: &AnalysisContext) {
        let Some(actuals) = node.actuals.as_ref() else {
            return;
        };
        let Some(actual) = actuals.actual_rows else {
            return;
        };
        // JSON plans print 0 rows and 0 loops for a node that never ran.
        if actuals.actual_loops == Some(0) {
            return;
        }
        // Fewer rows than planned is normal for a node that a `Limit` stopped.
        // The last entry is this node's own, so look at its parent's.
        let parent = self.cut_short.len().checked_sub(2);
        if parent.is_some_and(|i| self.cut_short[i]) && actual < node.cost.estimated_rows {
            return;
        }
        self.nodes_with_actuals += 1;

        let actual_f = actual.max(1) as f64;
        let estimated_f = node.cost.estimated_rows.max(1) as f64;
        let ratio = actual_f / estimated_f;
        let misestimate = ratio.max(1.0 / ratio);

        if path.path.is_empty() {
            self.root_misestimate_ratio = misestimate;
        }
        if misestimate > self.max_misestimate_ratio {
            self.max_misestimate_ratio = misestimate;
            self.worst_path = Some(path.clone());
        }

        if misestimate >= SIGNIFICANT_MISESTIMATE {
            self.significant_ratio_sum += misestimate;
            if ratio > 1.0 {
                self.nodes_underestimated += 1; // actual > estimated
            } else {
                self.nodes_overestimated += 1; // estimated > actual
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NodeType, PlanActuals, PlanCost, PlanNode, ScanType, TableReference};

    fn node(estimated: u64, actual: Option<u64>) -> PlanNode {
        let mut n = PlanNode::new(
            NodeType::Scan(ScanType::SeqScan {
                table: TableReference {
                    schema: None,
                    name: "t".to_string(),
                    alias: None,
                },
            }),
            PlanCost {
                startup_cost: 0.0,
                min_total_cost: 0.0,
                max_total_cost: 100.0,
                estimated_rows: estimated,
                estimated_width: 50,
            },
            "Seq Scan on t".to_string(),
        );
        if let Some(a) = actual {
            n.set_actuals(PlanActuals {
                actual_time_ms: Some(1.0),
                actual_rows: Some(a),
                actual_loops: Some(1),
            });
        }
        n
    }

    fn chain(mut nodes: Vec<PlanNode>) -> ParsedPlan {
        // Build a linear chain root -> child -> ... from the given nodes.
        let mut iter = nodes.drain(..).rev();
        let mut current = iter.next().expect("at least one node");
        for mut parent in iter {
            parent.add_child(current);
            current = parent;
        }
        ParsedPlan::new(current)
    }

    fn analyze(plan: ParsedPlan) -> AnalysisReport {
        EstimationHealthAnalyzer::new().analyze(&plan, &AnalysisContext::new())
    }

    #[test]
    fn test_systematic_underestimation_flagged() {
        // 5 nodes, all actual (10000) >> estimated (100): ratio 100, all "under".
        let plan = chain((0..5).map(|_| node(100, Some(10_000))).collect());
        let report = analyze(plan);
        assert!(report.findings.iter().any(
            |f| matches!(&f.finding_type, FindingType::Custom(s) if s == "EstimationPatternSystematic"),
        ));
    }

    #[test]
    fn test_single_outlier_flagged() {
        // 4 accurate nodes (ratio 1.0) + 1 wildly off (ratio 100).
        let mut nodes: Vec<PlanNode> = (0..4).map(|_| node(1000, Some(1000))).collect();
        nodes.push(node(100, Some(10_000)));
        let report = analyze(chain(nodes));
        let outliers: Vec<_> = report
            .findings
            .iter()
            .filter(
                |f| matches!(&f.finding_type, FindingType::Custom(s) if s == "EstimationPatternOutlier"),
            )
            .collect();
        assert_eq!(outliers.len(), 1);
        // It must NOT also be flagged as systematic (single significant node).
        assert!(!report.findings.iter().any(
            |f| matches!(&f.finding_type, FindingType::Custom(s) if s == "EstimationPatternSystematic"),
        ));
    }

    #[test]
    fn test_accurate_plan_no_finding() {
        // All within band [0.5, 2.0].
        let plan = chain((0..5).map(|_| node(1000, Some(1200))).collect());
        let report = analyze(plan);
        assert!(report.findings.is_empty());
        assert_eq!(report.metrics.get("nodes_with_actuals"), Some(&5.0));
    }

    #[test]
    fn test_no_actuals_metrics_only() {
        let plan = chain((0..5).map(|_| node(1000, None)).collect());
        let report = analyze(plan);
        assert!(report.findings.is_empty());
        assert_eq!(report.metrics.get("nodes_with_actuals"), Some(&0.0));
    }

    fn limit(estimated: u64, actual: u64, child: PlanNode) -> PlanNode {
        let mut n = node(estimated, Some(actual));
        n.node_type = NodeType::Utility(UtilityType::Limit {
            limit_count: None,
            offset_count: None,
        });
        n.original_text = "Limit".to_string();
        n.add_child(child);
        n
    }

    /// Two streaming nodes that returned 3 of 10,000 planned rows.
    fn stopped_early() -> PlanNode {
        let mut parent = node(10_000, Some(3));
        parent.add_child(node(10_000, Some(3)));
        parent
    }

    #[test]
    fn test_never_executed_nodes_are_not_measured() {
        let mut root = node(1000, Some(1000));
        for _ in 0..4 {
            let mut never_ran = node(5000, Some(0));
            never_ran.actuals.as_mut().unwrap().actual_loops = Some(0);
            root.add_child(never_ran);
        }
        let report = analyze(ParsedPlan::new(root));
        assert!(report.findings.is_empty());
        assert_eq!(report.metrics.get("nodes_with_actuals"), Some(&1.0));
    }

    #[test]
    fn test_nodes_stopped_by_limit_are_not_overestimates() {
        let report = analyze(ParsedPlan::new(limit(3, 3, stopped_early())));
        assert!(report.findings.is_empty());
        assert_eq!(report.metrics.get("nodes_overestimated"), Some(&0.0));
    }

    #[test]
    fn test_limit_that_ran_out_of_input_keeps_overestimates() {
        // LIMIT 100 got 3 rows, so the input really has only 3 rows.
        let report = analyze(ParsedPlan::new(limit(100, 3, stopped_early())));
        assert_eq!(report.metrics.get("nodes_overestimated"), Some(&3.0));
    }

    #[test]
    fn test_limit_above_a_small_estimate_keeps_overestimates() {
        // LIMIT 100 above an input of one row: the limit was not reached.
        let mut filter = node(1, Some(1));
        filter.add_child(node(10_000, Some(3)));
        let report = analyze(ParsedPlan::new(limit(1, 1, filter)));
        assert_eq!(report.metrics.get("nodes_overestimated"), Some(&1.0));
    }

    #[test]
    fn test_input_of_sort_below_limit_is_still_checked() {
        let mut sort = node(10_000, Some(3));
        sort.original_text = "Sort  (cost=0.00..1.00 rows=10000 width=4)".to_string();
        sort.add_child(node(10_000, Some(20)));
        let report = analyze(ParsedPlan::new(limit(3, 3, sort)));
        // Only the scan: the sort itself was stopped, its input was not.
        assert_eq!(report.metrics.get("nodes_overestimated"), Some(&1.0));
    }

    #[test]
    fn test_underestimate_below_limit_is_kept() {
        let report = analyze(ParsedPlan::new(limit(500, 500, node(10, Some(500)))));
        assert_eq!(report.metrics.get("nodes_underestimated"), Some(&1.0));
    }
}
