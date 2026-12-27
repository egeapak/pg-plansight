//! Deterministic causal-chain template baseline summarizer.
//!
//! Walks `NodePath` on findings in [`CombinedAnalysisResult`] to connect child
//! root causes (`RowEstimationError`, `LargeSequentialScan`, `MissingIndex`,
//! etc.) to parent symptoms (`LargeNestedLoop`, `LargeSort`, `MemorySpill`,
//! etc.), emitting a concise, strictly grounded summary and top actionable fix.

use crate::prompt::canonical_operator_name;
use pg_plansight_core::{
    CombinedAnalysisResult, Finding, FindingType, NodePath, NodeType, ParsedPlan, PlanNode,
    ScanType,
};
use std::borrow::Cow;

/// Produce a deterministic, grounded causal-chain root-cause summary from a
/// parsed plan and its combined analysis findings.
pub fn summarize_template(plan: &ParsedPlan, analysis: &CombinedAnalysisResult) -> String {
    let findings: Vec<&Finding> = analysis.ranked_findings();
    if findings.is_empty() {
        let root_op = operator_name(&plan.root.node_type);
        return if let Some(ms) = plan.execution_time_ms {
            format!(
                "No significant performance issues detected for {root_op} plan (execution time {ms:.2} ms, total cost {:.2}).",
                plan.root.cost.total_cost()
            )
        } else {
            format!(
                "No significant performance issues detected for {root_op} plan (total cost {:.2}).",
                plan.root.cost.total_cost()
            )
        };
    }

    let root_causes: Vec<&Finding> = findings
        .iter()
        .copied()
        .filter(|f| is_root_cause(&f.finding_type))
        .collect();
    let symptoms: Vec<&Finding> = findings
        .iter()
        .copied()
        .filter(|f| is_symptom(&f.finding_type))
        .collect();

    // Try to find the strongest causal link: prefer strict ancestor
    // (child root cause -> parent symptom) before same-node links.
    let mut best_link: Option<(&Finding, &Finding)> = None;
    for rc in &root_causes {
        for sym in &symptoms {
            if has_strict_ancestor_link(rc, sym) {
                best_link = Some((rc, sym));
                break;
            }
        }
        if best_link.is_some() {
            break;
        }
    }
    if best_link.is_none() {
        for rc in &root_causes {
            for sym in &symptoms {
                if has_causal_path_link(rc, sym) {
                    best_link = Some((rc, sym));
                    break;
                }
            }
            if best_link.is_some() {
                break;
            }
        }
    }

    let mut summary = String::new();
    if let Some((rc, sym)) = best_link {
        let rc_desc = describe_finding_node(plan, rc);
        let sym_desc = describe_finding_node(plan, sym);
        summary.push_str(&format!(
            "Root cause: {} triggers downstream {}.",
            rc_desc, sym_desc
        ));
        if let Some(fix) = pick_actionable_fix(rc, Some(sym)) {
            summary.push_str(&format!(" Fix: {fix}"));
        }
    } else if let Some(primary) = root_causes.first().or_else(|| findings.first()).copied() {
        let primary_desc = describe_finding_node(plan, primary);
        summary.push_str(&format!("Primary bottleneck: {primary_desc}."));
        if let Some(secondary) = findings.iter().copied().find(|f| *f != primary) {
            let sec_desc = describe_finding_node(plan, secondary);
            summary.push_str(&format!(" Secondary impact: {sec_desc}."));
        }
        if let Some(fix) = pick_actionable_fix(primary, None) {
            summary.push_str(&format!(" Fix: {fix}"));
        }
    }

    if let Some(exec_ms) = plan.execution_time_ms {
        summary.push_str(&format!(" (Execution time: {exec_ms:.2} ms.)"));
    }

    summary
}

/// Like [`canonical_operator_name`], but with PostgreSQL's own name for an
/// operator without a node type of its own, such as `Update` or `Result`.
fn operator_name(node_type: &NodeType) -> Cow<'_, str> {
    let NodeType::Unknown(name) = node_type else {
        return Cow::Borrowed(canonical_operator_name(node_type));
    };
    if let Some(scan) = name.strip_prefix("UNKNOWN_SCAN: ") {
        return Cow::Owned(format!("{scan} Scan"));
    }
    // Placeholders such as "(plan not captured)" are not operator names.
    let is_operator = name.starts_with(|c: char| c.is_ascii_uppercase())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b' ')
        && !name.starts_with("Failed ");
    Cow::Borrowed(if is_operator { name } else { "Unknown" })
}

fn is_root_cause(ft: &FindingType) -> bool {
    matches!(
        ft,
        FindingType::RowEstimationError
            | FindingType::LargeSequentialScan
            | FindingType::MissingIndex
            | FindingType::PoorIndexSelectivity
            | FindingType::InefficiientScan
            | FindingType::CartesianProduct
    )
}

fn is_symptom(ft: &FindingType) -> bool {
    matches!(
        ft,
        FindingType::LargeNestedLoop
            | FindingType::LargeSort
            | FindingType::MemorySpill
            | FindingType::HashJoinMemorySpill
            | FindingType::LargeAggregation
            | FindingType::ExcessiveRowProcessing
            | FindingType::ExpensiveOperation
            | FindingType::HighStartupCost
            | FindingType::IneffectiveJoinAlgorithm
    )
}

/// Returns true if any affected node of `cause` is a strict descendant of an
/// affected node of `symptom`.
fn has_strict_ancestor_link(cause: &Finding, symptom: &Finding) -> bool {
    for c_path in &cause.affected_nodes {
        for s_path in &symptom.affected_nodes {
            if s_path.path.len() < c_path.path.len()
                && c_path.path[..s_path.path.len()] == s_path.path[..]
            {
                return true;
            }
        }
    }
    false
}

/// Returns true if any affected node of `cause` is a descendant of (or the
/// same node as) an affected node of `symptom`.
fn has_causal_path_link(cause: &Finding, symptom: &Finding) -> bool {
    for c_path in &cause.affected_nodes {
        for s_path in &symptom.affected_nodes {
            if is_ancestor_or_same(s_path, c_path) {
                return true;
            }
        }
    }
    false
}

fn is_ancestor_or_same(ancestor: &NodePath, descendant: &NodePath) -> bool {
    ancestor.path.len() <= descendant.path.len()
        && descendant.path[..ancestor.path.len()] == ancestor.path[..]
}

/// Resolve a [`NodePath`] inside `plan.root`.
pub fn resolve_node<'a>(plan: &'a ParsedPlan, path: &[usize]) -> Option<&'a PlanNode> {
    let mut cur = &plan.root;
    for &idx in path {
        cur = cur.children.get(idx)?;
    }
    Some(cur)
}

fn describe_finding_node(plan: &ParsedPlan, finding: &Finding) -> String {
    let label = finding_label(&finding.finding_type);
    let node = finding
        .affected_nodes
        .first()
        .and_then(|np| resolve_node(plan, &np.path));

    let Some(node) = node else {
        return label.to_string();
    };

    let op = operator_name(&node.node_type);
    let target = match &node.node_type {
        NodeType::Scan(ScanType::SeqScan { table })
        | NodeType::Scan(ScanType::BitmapHeapScan { table, .. })
        | NodeType::Scan(ScanType::ParallelBitmapHeapScan { table, .. }) => {
            format!(" on {}", table.name)
        }
        NodeType::Scan(ScanType::IndexScan { table, index, .. }) => {
            if let Some(idx) = index {
                format!(" using {} on {}", idx.name, table.name)
            } else {
                format!(" on {}", table.name)
            }
        }
        NodeType::Scan(ScanType::BitmapIndexScan { index: Some(idx) }) => {
            format!(" using {}", idx.name)
        }
        _ => String::new(),
    };

    let mut metrics = Vec::new();
    if let Some(act) = &node.actuals {
        if let Some(act_rows) = act.actual_rows {
            if matches!(finding.finding_type, FindingType::RowEstimationError) {
                metrics.push(format!(
                    "estimated {} vs actual {} rows",
                    node.cost.estimated_rows, act_rows
                ));
            } else {
                metrics.push(format!("{act_rows} actual rows"));
            }
        }
        if let Some(loops) = act.actual_loops
            && loops > 1
        {
            metrics.push(format!("{loops} loops"));
        }
        if let Some(ms) = act.actual_time_ms {
            metrics.push(format!("{ms:.2} ms"));
        }
    } else {
        metrics.push(format!("{} estimated rows", node.cost.estimated_rows));
    }

    if metrics.is_empty() {
        format!("{label} at {op}{target}")
    } else {
        format!("{label} at {op}{target} ({})", metrics.join(", "))
    }
}

fn finding_label(ft: &FindingType) -> &'static str {
    match ft {
        FindingType::RowEstimationError => "row estimation error",
        FindingType::LargeSequentialScan => "large sequential scan",
        FindingType::MissingIndex => "missing index",
        FindingType::PoorIndexSelectivity => "poor index selectivity",
        FindingType::InefficiientScan => "inefficient scan",
        FindingType::CartesianProduct => "cartesian product",
        FindingType::LargeNestedLoop => "large nested loop",
        FindingType::LargeSort => "large sort",
        FindingType::MemorySpill => "memory spill",
        FindingType::HashJoinMemorySpill => "hash join memory spill",
        FindingType::LargeAggregation => "large aggregation",
        FindingType::ExcessiveRowProcessing => "excessive row processing",
        FindingType::ExpensiveOperation => "expensive operation",
        FindingType::HighStartupCost => "high startup cost",
        FindingType::IneffectiveJoinAlgorithm => "ineffective join algorithm",
        FindingType::HighCostVariability => "high cost variability",
        FindingType::InefficientParallelism => "inefficient parallelism",
        FindingType::MissedParallelization => "missed parallelization",
        FindingType::Custom(_) => "performance issue",
    }
}

fn pick_actionable_fix(primary: &Finding, secondary: Option<&Finding>) -> Option<String> {
    let raw = if !primary.suggestion.trim().is_empty() {
        primary.suggestion.trim()
    } else if let Some(sec) = secondary
        && !sec.suggestion.trim().is_empty()
    {
        sec.suggestion.trim()
    } else {
        return None;
    };

    // Keep the first sentence so the summary remains compact and readable.
    let first_sentence = raw.split('\n').next().unwrap_or(raw).trim();
    if first_sentence.ends_with('.') {
        Some(first_sentence.to_string())
    } else {
        Some(format!("{first_sentence}."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operators_without_a_node_type_keep_their_postgresql_name() {
        for (name, expected) in [
            ("Update", "Update"),
            ("ModifyTable", "ModifyTable"),
            ("UNKNOWN_SCAN: Function", "Function Scan"),
            ("Unknown", "Unknown"),
            ("(plan not captured)", "Unknown"),
            ("Failed to parse during import", "Unknown"),
            ("", "Unknown"),
        ] {
            assert_eq!(
                operator_name(&NodeType::Unknown(name.to_string())),
                expected
            );
        }
    }
}
