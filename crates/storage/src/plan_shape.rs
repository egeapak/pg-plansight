//! Plan-tree shape hashing, flattening for `plan_nodes.parquet`, and facet extraction.

use pg_plansight_core::{
    AggregateType, JoinType, NodeType, ParsedPlan, PlanNode, ScanType, UtilityType,
};
use std::collections::BTreeSet;

/// Canonical human-readable name for a [`NodeType`].
pub fn node_type_name(node_type: &NodeType) -> String {
    match node_type {
        NodeType::Scan(scan) => match scan {
            ScanType::SeqScan { .. } => "Seq Scan".to_string(),
            ScanType::IndexScan { only: true, .. } => "Index Only Scan".to_string(),
            ScanType::IndexScan { backward: true, .. } => "Index Scan Backward".to_string(),
            ScanType::IndexScan { .. } => "Index Scan".to_string(),
            ScanType::BitmapHeapScan { .. } => "Bitmap Heap Scan".to_string(),
            ScanType::BitmapIndexScan { .. } => "Bitmap Index Scan".to_string(),
            ScanType::ParallelBitmapHeapScan { .. } => "Parallel Bitmap Heap Scan".to_string(),
        },
        NodeType::Join(join) => match join {
            JoinType::NestedLoop { .. } => "Nested Loop".to_string(),
            JoinType::NestedLoopLeftJoin { .. } => "Nested Loop Left Join".to_string(),
            JoinType::HashJoin { .. } => "Hash Join".to_string(),
            JoinType::MergeJoin { .. } => "Merge Join".to_string(),
        },
        NodeType::Aggregate(agg) => match agg {
            AggregateType::Aggregate { .. } => "Aggregate".to_string(),
            AggregateType::GroupAggregate { .. } => "GroupAggregate".to_string(),
            AggregateType::HashAggregate { .. } => "HashAggregate".to_string(),
        },
        NodeType::Utility(util) => match util {
            UtilityType::Sort { .. } => "Sort".to_string(),
            UtilityType::Limit { .. } => "Limit".to_string(),
            UtilityType::Gather { .. } => "Gather".to_string(),
            UtilityType::GatherMerge { .. } => "Gather Merge".to_string(),
            UtilityType::Materialize => "Materialize".to_string(),
            UtilityType::Memoize { .. } => "Memoize".to_string(),
            UtilityType::SubPlan { .. } => "SubPlan".to_string(),
            UtilityType::BitmapAnd => "BitmapAnd".to_string(),
            UtilityType::BitmapOr => "BitmapOr".to_string(),
        },
        NodeType::Unknown(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "Unknown".to_string()
            } else {
                trimmed.to_string()
            }
        }
    }
}

/// Extract relation (table) name from a node, if applicable.
pub fn node_relation_name(node_type: &NodeType) -> Option<&str> {
    match node_type {
        NodeType::Scan(ScanType::SeqScan { table })
        | NodeType::Scan(ScanType::IndexScan { table, .. })
        | NodeType::Scan(ScanType::BitmapHeapScan { table, .. })
        | NodeType::Scan(ScanType::ParallelBitmapHeapScan { table, .. }) => Some(&table.name),
        _ => None,
    }
}

/// Extract index name from a node, if applicable.
pub fn node_index_name(node_type: &NodeType) -> Option<&str> {
    match node_type {
        NodeType::Scan(ScanType::IndexScan {
            index: Some(idx), ..
        })
        | NodeType::Scan(ScanType::BitmapIndexScan { index: Some(idx) }) => Some(&idx.name),
        _ => None,
    }
}

/// Stable 64-bit structural hash of a [`ParsedPlan`] tree (node types, target
/// relations, target indexes, and child topology — independent of costs, timings,
/// and literal filter values). Used to detect plan-shape changes across snapshots.
pub fn plan_shape_hash(plan: &ParsedPlan) -> u64 {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    hash_node(&plan.root, &mut hasher);
    hasher.digest()
}

fn hash_node(node: &PlanNode, hasher: &mut xxhash_rust::xxh3::Xxh3) {
    hasher.update(b"(");
    hasher.update(node_type_name(&node.node_type).as_bytes());
    if let Some(rel) = node_relation_name(&node.node_type) {
        hasher.update(b"@");
        hasher.update(rel.as_bytes());
    }
    if let Some(idx) = node_index_name(&node.node_type) {
        hasher.update(b"#");
        hasher.update(idx.as_bytes());
    }
    for child in &node.children {
        hash_node(child, hasher);
    }
    hasher.update(b")");
}

/// Distinct plan facets extracted from a [`ParsedPlan`] for SQLite indexing.
#[derive(Debug, Default, Clone)]
pub struct PlanFacets {
    pub tables: BTreeSet<String>,
    pub indexes: BTreeSet<String>,
    pub node_types: BTreeSet<String>,
}

pub fn extract_plan_facets(plan: &ParsedPlan) -> PlanFacets {
    let mut facets = PlanFacets::default();
    collect_facets(&plan.root, &mut facets);
    facets
}

fn collect_facets(node: &PlanNode, facets: &mut PlanFacets) {
    let name = node_type_name(&node.node_type);
    if !name.starts_with("(plan not captured)") && name != "Failed to parse during import" {
        facets.node_types.insert(name);
    }
    if let Some(rel) = node_relation_name(&node.node_type)
        && !rel.is_empty()
    {
        facets.tables.insert(rel.to_string());
    }
    if let Some(idx) = node_index_name(&node.node_type)
        && !idx.is_empty()
    {
        facets.indexes.insert(idx.to_string());
    }
    for child in &node.children {
        collect_facets(child, facets);
    }
}

/// One flattened row for `plan_nodes.parquet`.
#[derive(Debug, Clone)]
pub struct FlattenedPlanNode {
    pub fingerprint: String,
    pub database: Option<String>,
    pub node_ordinal: u32,
    pub parent_ordinal: Option<u32>,
    pub depth: u16,
    pub node_type: String,
    pub relation_name: Option<String>,
    pub index_name: Option<String>,
    pub startup_cost: f64,
    pub min_total_cost: f64,
    pub max_total_cost: f64,
    pub estimated_rows: u64,
    pub estimated_width: u32,
    pub actual_time_ms: Option<f64>,
    pub actual_rows: Option<u64>,
    pub actual_loops: Option<u32>,
    pub properties_json: Option<String>,
}

/// Flatten a [`ParsedPlan`] in pre-order DFS for `plan_nodes.parquet`.
pub fn flatten_plan_nodes(
    fingerprint: &str,
    database: Option<&str>,
    plan: &ParsedPlan,
) -> Vec<FlattenedPlanNode> {
    let mut out = Vec::new();
    flatten_rec(fingerprint, database, &plan.root, None, 0, &mut out);
    out
}

fn flatten_rec(
    fingerprint: &str,
    database: Option<&str>,
    node: &PlanNode,
    parent_ordinal: Option<u32>,
    depth: u16,
    out: &mut Vec<FlattenedPlanNode>,
) {
    let ordinal = out.len() as u32;
    let properties_json = serde_json::to_string(&node.properties).ok();
    out.push(FlattenedPlanNode {
        fingerprint: fingerprint.to_string(),
        database: database.map(str::to_string),
        node_ordinal: ordinal,
        parent_ordinal,
        depth,
        node_type: node_type_name(&node.node_type),
        relation_name: node_relation_name(&node.node_type).map(str::to_string),
        index_name: node_index_name(&node.node_type).map(str::to_string),
        startup_cost: node.cost.startup_cost,
        min_total_cost: node.cost.min_total_cost,
        max_total_cost: node.cost.max_total_cost,
        estimated_rows: node.cost.estimated_rows,
        estimated_width: node.cost.estimated_width,
        actual_time_ms: node.actuals.as_ref().and_then(|a| a.actual_time_ms),
        actual_rows: node.actuals.as_ref().and_then(|a| a.actual_rows),
        actual_loops: node.actuals.as_ref().and_then(|a| a.actual_loops),
        properties_json,
    });
    for child in &node.children {
        flatten_rec(
            fingerprint,
            database,
            child,
            Some(ordinal),
            depth.saturating_add(1),
            out,
        );
    }
}
