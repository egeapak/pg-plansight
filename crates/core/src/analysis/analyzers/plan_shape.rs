use super::super::consolidated_config::AnalysisConfiguration;
use super::super::traversal::{NodeVisitor, PlanTraversal};
use super::super::{
    AnalysisContext, AnalysisReport, Analyzer, Finding, FindingType, NodePath, Severity,
};
use super::plan_structure::{is_nested_loop, join_input_indices};
use crate::{NodeType, ParsedPlan, PlanNode, UtilityType};

/// Flag plans deeper than this.
const MAX_DEPTH_THRESHOLD: usize = 12;
/// Flag plans with at least this many nodes.
const NODE_COUNT_THRESHOLD: usize = 40;
/// A single node is "dominant" when its self-cost is at least this fraction of
/// the whole plan's cost.
const DOMINANT_FRACTION_THRESHOLD: f64 = 0.7;
/// Don't flag dominance on trivially cheap plans.
const MIN_PLAN_COST_FOR_DOMINANCE: f64 = 1000.0;
/// Don't flag dominance when the plan is known to run faster than this.
const MIN_MEASURED_MS_FOR_DOMINANCE: f64 = 1.0;

/// Computes whole-plan structural metrics (depth, node count, node-type mix) and
/// flags two shape problems: an excessively deep/large plan, and a single node
/// whose own (self) cost dominates the plan — the hotspot to focus tuning on.
pub struct PlanShapeAnalyzer;

impl PlanShapeAnalyzer {
    pub fn new() -> Self {
        Self
    }

    pub fn with_config(_config: &AnalysisConfiguration) -> Self {
        Self::new()
    }
}

impl Default for PlanShapeAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl Analyzer for PlanShapeAnalyzer {
    fn analyze(&self, plan: &ParsedPlan, context: &AnalysisContext) -> AnalysisReport {
        let mut report = AnalysisReport::new("PlanShapeAnalyzer".to_string())
            .with_metadata("version", self.version());

        let mut visitor = PlanShapeVisitor::new();
        PlanTraversal::depth_first(plan, &mut visitor, context);

        let total_plan_cost = plan.root.cost.total_cost();
        let dominant_fraction = if total_plan_cost > 0.0 {
            visitor.max_self_cost / total_plan_cost
        } else {
            0.0
        };

        // --- Rule 1: very deep / large plan -----------------------------------
        if visitor.max_depth >= MAX_DEPTH_THRESHOLD || visitor.node_count >= NODE_COUNT_THRESHOLD {
            report = report.add_finding(
                Finding::new(
                    FindingType::Custom("ComplexPlanShape".to_string()),
                    Severity::Medium,
                    "Structurally complex plan".to_string(),
                    format!(
                        "Plan has {} nodes and a maximum depth of {}. Deeply nested or very large \
                         plans are harder to optimize and often come from stacked CTEs/subqueries.",
                        visitor.node_count, visitor.max_depth
                    ),
                    "Consider simplifying or flattening CTEs/subqueries, or splitting the query."
                        .to_string(),
                )
                .with_node(NodePath::root())
                .with_evidence("max_depth", visitor.max_depth as f64)
                .with_evidence("node_count", visitor.node_count as f64),
            );
        }

        // --- Rule 2: cost-dominant node ---------------------------------------
        // Require at least two nodes: on a single-node plan the only node is
        // trivially "dominant" (fraction 1.0), which is not a useful finding.
        let measured_ms = plan.root.actuals.as_ref().and_then(|a| a.actual_time_ms);
        if visitor.node_count >= 2
            && measured_ms.is_none_or(|ms| ms >= MIN_MEASURED_MS_FOR_DOMINANCE)
            && total_plan_cost > MIN_PLAN_COST_FOR_DOMINANCE
            && dominant_fraction >= DOMINANT_FRACTION_THRESHOLD
        {
            let mut finding = Finding::new(
                FindingType::ExpensiveOperation,
                Severity::Medium,
                "One operation dominates plan cost".to_string(),
                format!(
                    "Operation '{}' accounts for {:.0}% of the plan's total cost ({:.0} of {:.0}). \
                     Focus tuning on this node.",
                    visitor.dominant_description,
                    dominant_fraction * 100.0,
                    visitor.max_self_cost,
                    total_plan_cost
                ),
                "Tune the dominant operation directly — e.g. add an index, reduce the rows it \
                 processes, or restructure the surrounding query."
                    .to_string(),
            )
            .with_evidence("dominant_cost_fraction", dominant_fraction)
            .with_evidence("most_expensive_self_cost", visitor.max_self_cost)
            .with_evidence("total_plan_cost", total_plan_cost)
            .with_metadata("dominant_node", &visitor.dominant_description);
            if let Some(path) = visitor.dominant_path.clone() {
                finding = finding.with_node(path);
            }
            report = report.add_finding(finding);
        }

        report = report
            .with_metric("node_count", visitor.node_count as f64)
            .with_metric("max_depth", visitor.max_depth as f64)
            .with_metric("scan_count", visitor.scan_count as f64)
            .with_metric("join_count", visitor.join_count as f64)
            .with_metric("aggregate_count", visitor.aggregate_count as f64)
            .with_metric("sort_count", visitor.sort_count as f64)
            .with_metric("most_expensive_self_cost", visitor.max_self_cost)
            .with_metric("total_plan_cost", total_plan_cost)
            .with_metric("dominant_cost_fraction", dominant_fraction);

        report
    }

    fn name(&self) -> &'static str {
        "PlanShapeAnalyzer"
    }

    fn description(&self) -> &'static str {
        "Computes plan shape metrics and flags deep/large plans and cost-dominant nodes"
    }

    fn version(&self) -> &'static str {
        "1.0.0"
    }
}

struct PlanShapeVisitor {
    node_count: usize,
    max_depth: usize,
    scan_count: usize,
    join_count: usize,
    aggregate_count: usize,
    sort_count: usize,
    max_self_cost: f64,
    dominant_description: String,
    dominant_path: Option<NodePath>,
    /// One entry for each node from the root to the current node.
    ancestors: Vec<CostScale>,
}

/// How the printed cost of a node and its inputs relates to the whole plan.
struct CostScale {
    /// Factor from the printed cost of this node to its cost in the whole plan.
    node: f64,
    /// For a nested loop: position of the inner input, and the factor from its
    /// printed cost to its cost in all loops.
    inner: Option<(usize, f64)>,
    /// Factor that keeps the inputs together within the cost of this node. It is
    /// below 1.0 when the node does not read all of its input, for example a
    /// `Limit`.
    share_read: f64,
}

impl CostScale {
    fn new(node: &PlanNode, scale: f64) -> Self {
        let mut cost_scale = Self {
            node: scale,
            inner: inner_loop_factor(node),
            share_read: 1.0,
        };
        let inputs_cost = cost_scale.inputs_cost(node);
        if inputs_cost > node.cost.total_cost() {
            cost_scale.share_read = node.cost.total_cost() / inputs_cost;
        }
        cost_scale
    }

    fn child(&self, index: usize) -> f64 {
        match self.inner {
            Some((inner, factor)) if inner == index => factor * self.share_read,
            _ => self.share_read,
        }
    }

    fn inputs_cost(&self, node: &PlanNode) -> f64 {
        node.children
            .iter()
            .enumerate()
            .map(|(index, child)| child.cost.total_cost() * self.child(index))
            .sum()
    }
}

/// The inner input of a nested loop prints its cost for one loop. Returns its
/// position and how many times that cost is part of the join's total cost.
fn inner_loop_factor(node: &PlanNode) -> Option<(usize, f64)> {
    if !is_nested_loop(node) {
        return None;
    }
    let (outer, inner) = join_input_indices(node)?;
    let (outer_node, inner_node) = (&node.children[outer], &node.children[inner]);
    // A Materialize node runs its input once and then replays the stored rows.
    if matches!(
        inner_node.node_type,
        NodeType::Utility(UtilityType::Materialize)
    ) {
        return None;
    }
    let inner_cost = inner_node.cost.total_cost();
    if inner_cost <= 0.0 {
        return None;
    }
    // Repeated scans can be cheaper than the first one (cached pages, Memoize),
    // so the inner side never gets more than the join has left.
    let available = node.cost.total_cost() - outer_node.cost.total_cost();
    let loops = outer_node.cost.estimated_rows.max(1) as f64;
    Some((inner, loops.min(available / inner_cost).max(1.0)))
}

impl PlanShapeVisitor {
    fn new() -> Self {
        Self {
            node_count: 0,
            max_depth: 0,
            scan_count: 0,
            join_count: 0,
            aggregate_count: 0,
            sort_count: 0,
            max_self_cost: 0.0,
            dominant_description: String::new(),
            dominant_path: None,
            ancestors: Vec::new(),
        }
    }
}

impl NodeVisitor for PlanShapeVisitor {
    fn enter_node(&mut self, node: &PlanNode, path: &NodePath, _context: &AnalysisContext) {
        let scale = match (self.ancestors.last(), path.path.last()) {
            (Some(parent), Some(&index)) => parent.node * parent.child(index),
            _ => 1.0,
        };
        self.ancestors.push(CostScale::new(node, scale));
    }

    fn exit_node(&mut self, _node: &PlanNode, _path: &NodePath, _context: &AnalysisContext) {
        self.ancestors.pop();
    }

    fn visit_node(&mut self, node: &PlanNode, path: &NodePath, _context: &AnalysisContext) {
        self.node_count += 1;
        self.max_depth = self.max_depth.max(path.path.len());

        match &node.node_type {
            NodeType::Scan(_) => self.scan_count += 1,
            NodeType::Join(_) => self.join_count += 1,
            NodeType::Aggregate(_) => self.aggregate_count += 1,
            NodeType::Utility(UtilityType::Sort { .. }) => self.sort_count += 1,
            _ => {}
        }

        // Self cost = this node's total cost minus the cost of its children, so a
        // node that merely passes its children's work upward isn't counted as
        // doing that work itself. Repeated inner work of a nested loop belongs
        // to the inner side.
        let Some(scale) = self.ancestors.last() else {
            return;
        };
        let self_cost = (node.cost.total_cost() - scale.inputs_cost(node)).max(0.0) * scale.node;
        if self_cost > self.max_self_cost {
            self.max_self_cost = self_cost;
            self.dominant_description = node.description();
            self.dominant_path = Some(path.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        JoinType, NodeType, PlanCost, PlanNode, ScanType, SortKey, TableReference, UtilityType,
    };

    fn cost(total: f64) -> PlanCost {
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: total,
            max_total_cost: total,
            estimated_rows: 1000,
            estimated_width: 50,
        }
    }

    fn scan(total: f64) -> PlanNode {
        PlanNode::new(
            NodeType::Scan(ScanType::SeqScan {
                table: TableReference {
                    schema: None,
                    name: "t".to_string(),
                    alias: None,
                },
            }),
            cost(total),
            "Seq Scan on t".to_string(),
        )
    }

    fn analyze(node: PlanNode) -> AnalysisReport {
        let plan = ParsedPlan::new(node);
        PlanShapeAnalyzer::new().analyze(&plan, &AnalysisContext::new())
    }

    #[test]
    fn test_metrics_counts() {
        // root Join -> [ scan, Sort -> [ scan ] ]
        let mut sort = PlanNode::new(
            NodeType::Utility(UtilityType::Sort {
                sort_keys: vec![SortKey {
                    expression: "c".to_string(),
                    direction: None,
                }],
                sort_method: None,
            }),
            cost(200.0),
            "Sort".to_string(),
        );
        sort.add_child(scan(100.0));

        let mut root = PlanNode::new(
            NodeType::Join(JoinType::HashJoin {
                hash_condition: None,
                hash_buckets: None,
            }),
            cost(400.0),
            "Hash Join".to_string(),
        );
        root.add_child(scan(100.0));
        root.add_child(sort);

        let report = analyze(root);
        assert_eq!(report.metrics.get("node_count"), Some(&4.0));
        assert_eq!(report.metrics.get("max_depth"), Some(&2.0));
        assert_eq!(report.metrics.get("scan_count"), Some(&2.0));
        assert_eq!(report.metrics.get("join_count"), Some(&1.0));
        assert_eq!(report.metrics.get("sort_count"), Some(&1.0));
    }

    #[test]
    fn test_deep_plan_flagged() {
        // 15-deep chain of scans.
        let mut node = scan(10.0);
        for _ in 0..15 {
            let mut parent = scan(10.0);
            parent.add_child(node);
            node = parent;
        }
        let report = analyze(node);
        assert!(
            report.findings.iter().any(
                |f| matches!(&f.finding_type, FindingType::Custom(s) if s == "ComplexPlanShape"),
            )
        );
    }

    #[test]
    fn test_simple_plan_no_shape_finding() {
        // root 300 over two scans of 100 each: self-costs 100/100/100, max
        // fraction 0.33, total < 1000 -> no findings.
        let mut root = scan(300.0);
        root.add_child(scan(100.0));
        root.add_child(scan(100.0));

        let report = analyze(root);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn test_dominant_node_flagged() {
        // root total 10000 with a single child scan total 9500: child self-cost
        // 9500 dominates (0.95).
        let mut root = scan(10_000.0);
        root.add_child(scan(9_500.0));

        let report = analyze(root);
        let f: Vec<_> = report
            .findings
            .iter()
            .filter(|f| matches!(f.finding_type, FindingType::ExpensiveOperation))
            .collect();
        assert_eq!(f.len(), 1);
        let frac = f[0]
            .evidence
            .get("dominant_cost_fraction")
            .copied()
            .unwrap();
        assert!((0.94..=0.96).contains(&frac), "fraction was {frac}");
    }

    #[test]
    fn test_dominant_fraction_below_threshold_no_finding() {
        // root 3000 over two children of 1000 each: self-costs 1000/1000/1000,
        // max fraction 0.33 -> no dominant finding (and not deep/large).
        let mut root = scan(3_000.0);
        root.add_child(scan(1_000.0));
        root.add_child(scan(1_000.0));

        let report = analyze(root);
        assert!(
            !report
                .findings
                .iter()
                .any(|f| matches!(f.finding_type, FindingType::ExpensiveOperation))
        );
    }

    fn nested_loop(total: f64, outer_rows: u64, outer: f64, inner: PlanNode) -> PlanNode {
        let mut join = PlanNode::new(
            NodeType::Join(JoinType::NestedLoop {
                inner_unique: false,
            }),
            cost(total),
            "Nested Loop".to_string(),
        );
        let mut outer = scan(outer);
        outer.cost.estimated_rows = outer_rows;
        join.add_child(outer);
        join.add_child(inner);
        join
    }

    #[test]
    fn test_repeated_inner_cost_belongs_to_the_inner_side() {
        // 100 loops of 50 = 5,000 of the 6,000 total.
        let report = analyze(nested_loop(6_000.0, 100, 500.0, scan(50.0)));
        let finding = &report.findings[0];
        assert_eq!(finding.affected_nodes[0].path, vec![1]);
        assert_eq!(finding.evidence["most_expensive_self_cost"], 5_000.0);
    }

    #[test]
    fn test_nested_loop_factors_multiply() {
        // 10 loops of an inner join, which has 20 loops of a scan of cost 20.
        let inner = nested_loop(420.0, 20, 10.0, scan(20.0));
        let report = analyze(nested_loop(4_300.0, 10, 50.0, inner));
        let finding = &report.findings[0];
        assert_eq!(finding.affected_nodes[0].path, vec![1, 1]);
        assert_eq!(finding.evidence["most_expensive_self_cost"], 4_000.0);
    }

    #[test]
    fn test_materialized_inner_side_leaves_the_cost_at_the_join() {
        let mut materialize = PlanNode::new(
            NodeType::Utility(UtilityType::Materialize),
            cost(110.0),
            "Materialize".to_string(),
        );
        materialize.add_child(scan(100.0));
        let report = analyze(nested_loop(10_000.0, 1_000, 100.0, materialize));
        assert!(report.findings[0].affected_nodes[0].path.is_empty());
    }

    #[test]
    fn test_input_of_limit_never_exceeds_the_plan_cost() {
        // The Limit reads a small part of a scan with a total cost of 90,000.
        let mut limit = PlanNode::new(
            NodeType::Utility(UtilityType::Limit {
                limit_count: None,
                offset_count: None,
            }),
            cost(30.0),
            "Limit".to_string(),
        );
        limit.add_child(scan(90_000.0));
        let report = analyze(nested_loop(3_200.0, 100, 100.0, limit));
        let finding = &report.findings[0];
        assert_eq!(finding.affected_nodes[0].path, vec![1, 0]);
        let fraction = finding.evidence["dominant_cost_fraction"];
        assert!((0.93..=0.94).contains(&fraction), "{fraction}");
    }

    #[test]
    fn test_sub_millisecond_plan_has_no_dominant_node() {
        let mut root = scan(10_000.0);
        root.add_child(scan(9_500.0));
        root.set_actuals(crate::PlanActuals {
            actual_time_ms: Some(0.2),
            actual_rows: Some(1),
            actual_loops: Some(1),
        });
        assert!(analyze(root).findings.is_empty());
    }
}
