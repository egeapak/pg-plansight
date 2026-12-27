//! Deterministic prompt serializer converting a parsed PostgreSQL execution
//! plan, combined analyzer findings, and optional group latency statistics into
//! the compact `[STATS]` / `[PLAN]` / `[FINDINGS]` / `<|summarize|>` format.

use hashbrown::{HashMap, HashSet};
use pg_plansight_core::{
    AggregateType, CombinedAnalysisResult, Finding, JoinType, NodeType, ParsedPlan, PlanNode,
    QueryGroupStatistics, ScanType, UtilityType,
};
use std::fmt::Write as _;

/// Maximum number of plan nodes emitted in the `[PLAN]` section.
pub const MAX_PROMPT_NODES: usize = 10;

/// Maximum number of findings emitted in the `[FINDINGS]` section.
pub const MAX_PROMPT_FINDINGS: usize = 5;

#[derive(Debug)]
struct FlatNode<'a> {
    id: usize,
    parent_id: Option<usize>,
    path: Vec<usize>,
    node: &'a PlanNode,
    is_root: bool,
    is_finding: bool,
    clean_time: f64,
    clean_cost: f64,
}

/// Deterministically serialize a parsed plan, its analysis findings, and
/// optional query-group statistics into a compact LLM prompt.
pub fn serialize_plan_prompt(
    plan: &ParsedPlan,
    analysis: &CombinedAnalysisResult,
    stats: Option<&QueryGroupStatistics>,
) -> String {
    let mut out = String::with_capacity(1024);

    // 1. [STATS] section
    out.push_str("[STATS]\n");
    if let Some(exec_ms) = plan.execution_time_ms {
        let _ = writeln!(out, "exec_ms={exec_ms:.2}");
    }
    if let Some(plan_ms) = plan.planning_time_ms {
        let _ = writeln!(out, "plan_ms={plan_ms:.2}");
    }
    let _ = writeln!(out, "total_cost={:.2}", plan.root.cost.total_cost());
    let _ = writeln!(
        out,
        "assessment={:?} findings={}",
        analysis.summary.performance_assessment, analysis.summary.total_findings
    );
    if let Some(st) = stats {
        let _ = writeln!(
            out,
            "group count={} mean_ms={:.2} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2} max_ms={:.2}",
            st.count,
            st.mean_duration_ms,
            st.percentiles.p50,
            st.percentiles.p95,
            st.percentiles.p99,
            st.max_duration_ms
        );
    }

    // 2. Flatten tree and select up to MAX_PROMPT_NODES highest-priority nodes.
    let finding_paths: HashSet<Vec<usize>> = analysis
        .all_findings()
        .into_iter()
        .flat_map(|f| f.affected_nodes.iter().map(|np| np.path.clone()))
        .collect();

    let mut flat = Vec::new();
    flatten_plan(&plan.root, None, &mut Vec::new(), &finding_paths, &mut flat);

    let selected_ids = select_top_nodes(&flat, MAX_PROMPT_NODES);
    let mut path_to_compact_id: HashMap<Vec<usize>, usize> = HashMap::new();
    let mut old_to_compact: HashMap<usize, usize> = HashMap::new();

    // Preserve pre-order traversal numbering (`n0`, `n1`, ...) for determinism.
    let mut compact_nodes: Vec<&FlatNode<'_>> = flat
        .iter()
        .filter(|n| selected_ids.contains(&n.id))
        .collect();
    compact_nodes.sort_by_key(|n| n.id);

    for (new_id, n) in compact_nodes.iter().enumerate() {
        old_to_compact.insert(n.id, new_id);
        path_to_compact_id.insert(n.path.clone(), new_id);
    }

    // 3. [PLAN] section
    out.push_str("[PLAN]\n");
    for (new_id, n) in compact_nodes.iter().enumerate() {
        // Walk up parent chain to nearest kept ancestor so topology stays intact.
        let mut parent_compact = None;
        let mut cur_parent = n.parent_id;
        while let Some(pid) = cur_parent {
            if let Some(&cid) = old_to_compact.get(&pid) {
                parent_compact = Some(cid);
                break;
            }
            cur_parent = flat[pid].parent_id;
        }

        if let Some(pid) = parent_compact {
            let _ = write!(out, "n{new_id}->n{pid} ");
        } else {
            let _ = write!(out, "n{new_id} ");
        }

        write_node_summary(&mut out, n.node);
        out.push('\n');
    }

    // 4. [FINDINGS] section (top MAX_PROMPT_FINDINGS, impact-ranked order)
    out.push_str("[FINDINGS]\n");
    let mut findings: Vec<&Finding> = analysis.ranked_findings();
    findings.truncate(MAX_PROMPT_FINDINGS);

    if findings.is_empty() {
        out.push_str("none\n");
    } else {
        for (idx, f) in findings.iter().enumerate() {
            let mut node_refs: Vec<String> = f
                .affected_nodes
                .iter()
                .filter_map(|np| path_to_compact_id.get(&np.path).map(|id| format!("n{id}")))
                .collect();
            node_refs.sort();
            node_refs.dedup();
            let nodes_str = if !node_refs.is_empty() {
                node_refs.join(",")
            } else if f.affected_nodes.is_empty() {
                "root".to_string()
            } else {
                "omitted".to_string()
            };

            let mut ev_pairs: Vec<(&String, &f64)> = f.evidence.iter().collect();
            ev_pairs.sort_by(|a, b| a.0.cmp(b.0));
            let ev_str: String = ev_pairs
                .into_iter()
                .take(4)
                .map(|(k, v)| format!("{k}={v:.2}"))
                .collect::<Vec<_>>()
                .join(" ");

            let _ = write!(
                out,
                "f{idx} [{:?}] {:?} nodes={nodes_str}",
                f.severity, f.finding_type
            );
            if !ev_str.is_empty() {
                let _ = write!(out, " {ev_str}");
            }
            if !f.suggestion.is_empty() {
                let _ = write!(out, " fix=\"{}\"", compact_ws(&f.suggestion, 120));
            }
            out.push('\n');
        }
    }

    out.push_str("<|summarize|>\n");
    out
}

fn flatten_plan<'a>(
    node: &'a PlanNode,
    parent_id: Option<usize>,
    cur_path: &mut Vec<usize>,
    finding_paths: &HashSet<Vec<usize>>,
    out: &mut Vec<FlatNode<'a>>,
) {
    let id = out.len();
    let is_root = parent_id.is_none();
    let is_finding = finding_paths.contains(cur_path);
    let raw_time = node
        .actuals
        .as_ref()
        .and_then(|a| a.actual_time_ms)
        .unwrap_or(0.0);
    let clean_time = if raw_time.is_finite() { raw_time } else { 0.0 };
    let raw_cost = node.cost.total_cost();
    let clean_cost = if raw_cost.is_finite() { raw_cost } else { 0.0 };

    out.push(FlatNode {
        id,
        parent_id,
        path: cur_path.clone(),
        node,
        is_root,
        is_finding,
        clean_time,
        clean_cost,
    });

    for (child_idx, child) in node.children.iter().enumerate() {
        cur_path.push(child_idx);
        flatten_plan(child, Some(id), cur_path, finding_paths, out);
        cur_path.pop();
    }
}

fn select_top_nodes(flat: &[FlatNode<'_>], limit: usize) -> HashSet<usize> {
    if flat.len() <= limit {
        return (0..flat.len()).collect();
    }
    let mut ranked: Vec<&FlatNode<'_>> = flat.iter().collect();
    ranked.sort_by(|a, b| {
        b.is_root
            .cmp(&a.is_root)
            .then_with(|| b.is_finding.cmp(&a.is_finding))
            .then_with(|| b.clean_time.total_cmp(&a.clean_time))
            .then_with(|| b.clean_cost.total_cmp(&a.clean_cost))
            .then_with(|| a.id.cmp(&b.id))
    });
    ranked.truncate(limit);
    ranked.into_iter().map(|n| n.id).collect()
}

fn write_node_summary(out: &mut String, node: &PlanNode) {
    let op = canonical_operator_name(&node.node_type);
    out.push_str(op);

    match &node.node_type {
        NodeType::Scan(ScanType::SeqScan { table })
        | NodeType::Scan(ScanType::BitmapHeapScan { table, .. })
        | NodeType::Scan(ScanType::ParallelBitmapHeapScan { table, .. }) => {
            let _ = write!(out, " on {}", table.name);
        }
        NodeType::Scan(ScanType::IndexScan { table, index, .. }) => {
            if let Some(idx) = index {
                let _ = write!(out, " using {} on {}", idx.name, table.name);
            } else {
                let _ = write!(out, " on {}", table.name);
            }
        }
        NodeType::Scan(ScanType::BitmapIndexScan { index: Some(idx) }) => {
            let _ = write!(out, " using {}", idx.name);
        }
        _ => {}
    }

    let _ = write!(
        out,
        " est_rows={} cost={:.2}",
        node.cost.estimated_rows,
        node.cost.total_cost()
    );

    if let Some(act) = &node.actuals {
        if let Some(rows) = act.actual_rows {
            let _ = write!(out, " act_rows={rows}");
        }
        if let Some(loops) = act.actual_loops {
            let _ = write!(out, " loops={loops}");
        }
        if let Some(ms) = act.actual_time_ms {
            let _ = write!(out, " time_ms={ms:.2}");
        }
    }

    if let Some(filter) = node.get_property("Filter") {
        let redacted = redact_sql_literals(&filter);
        let _ = write!(out, " filter=\"{}\"", compact_ws(&redacted, 64));
    }
    if let Some(method) = node.get_property("Sort Method") {
        let _ = write!(out, " sort=\"{}\"", compact_ws(&method, 48));
    }
    if let Some(cond) = node.get_property("Hash Cond") {
        let _ = write!(out, " hash_cond=\"{}\"", compact_ws(&cond, 64));
    }
}

/// Redact quoted SQL string literals (`'...'`, including `''` escapes) to `'?'`
/// so PII / user values in filter predicates are not emitted into LLM prompts.
fn redact_sql_literals(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            out.push_str("'?'");
            while let Some(inner) = chars.next() {
                if inner == '\'' {
                    if chars.peek() == Some(&'\'') {
                        let _ = chars.next();
                    } else {
                        break;
                    }
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Canonical human-readable operator name for a [`NodeType`].
pub fn canonical_operator_name(nt: &NodeType) -> &'static str {
    match nt {
        NodeType::Scan(ScanType::SeqScan { .. }) => "Seq Scan",
        NodeType::Scan(ScanType::IndexScan { only: true, .. }) => "Index Only Scan",
        NodeType::Scan(ScanType::IndexScan { only: false, .. }) => "Index Scan",
        NodeType::Scan(ScanType::BitmapHeapScan { .. }) => "Bitmap Heap Scan",
        NodeType::Scan(ScanType::BitmapIndexScan { .. }) => "Bitmap Index Scan",
        NodeType::Scan(ScanType::ParallelBitmapHeapScan { .. }) => "Parallel Bitmap Heap Scan",
        NodeType::Join(JoinType::NestedLoop { .. }) => "Nested Loop",
        NodeType::Join(JoinType::NestedLoopLeftJoin { .. }) => "Nested Loop Left Join",
        NodeType::Join(JoinType::HashJoin { .. }) => "Hash Join",
        NodeType::Join(JoinType::MergeJoin { .. }) => "Merge Join",
        NodeType::Aggregate(AggregateType::Aggregate { .. }) => "Aggregate",
        NodeType::Aggregate(AggregateType::GroupAggregate { .. }) => "Group Aggregate",
        NodeType::Aggregate(AggregateType::HashAggregate { .. }) => "Hash Aggregate",
        NodeType::Utility(UtilityType::Sort { .. }) => "Sort",
        NodeType::Utility(UtilityType::Limit { .. }) => "Limit",
        NodeType::Utility(UtilityType::Gather { .. }) => "Gather",
        NodeType::Utility(UtilityType::GatherMerge { .. }) => "Gather Merge",
        NodeType::Utility(UtilityType::Materialize) => "Materialize",
        NodeType::Utility(UtilityType::Memoize { .. }) => "Memoize",
        NodeType::Utility(UtilityType::SubPlan { .. }) => "SubPlan",
        NodeType::Utility(UtilityType::BitmapAnd) => "BitmapAnd",
        NodeType::Utility(UtilityType::BitmapOr) => "BitmapOr",
        NodeType::Unknown(_) => "Unknown",
    }
}

fn compact_ws(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut char_count = 0usize;
    let mut prev_space = false;
    for ch in s.chars() {
        let c = if ch.is_whitespace() || ch == '"' {
            ' '
        } else {
            ch
        };
        if c == ' ' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                char_count += 1;
            }
            prev_space = true;
        } else {
            out.push(c);
            char_count += 1;
            prev_space = false;
        }
        if char_count >= max_chars {
            break;
        }
    }
    out.trim().to_string()
}
