//! Feature extraction from [`ProcessedQuery`] and [`ParsedPlan`] into [`FeatureVector`].

use chrono::{DateTime, Timelike, Utc};
use xxhash_rust::xxh3::Xxh3;

use crate::analysis::analyzers::buffer_analysis::{Buffers, node_buffers};
use crate::{
    AggregateType, JoinType, NodeType, ParsedPlan, PlanNode, PlanProperty, ProcessedQuery,
    ScanType, UtilityType,
};

use super::{D_PAD, DriftFeature, FeatureVector};

/// Extract a 16-lane [`FeatureVector`] from a [`ProcessedQuery`].
///
/// `dominant_topology` is optional (`0` if unknown); [`crate::ml::DriftModel::step`] also
/// computes the live `plan_flip` signal directly against its internal Boyer-Moore majority
/// topology baseline.
pub fn extract_features(pq: &ProcessedQuery, dominant_topology: u64) -> FeatureVector {
    extract_features_from_parts(
        pq.statistics.mean_duration_ms,
        pq.statistics.percentiles.p95,
        pq.statistics.std_dev_ms,
        pq.statistics.max_timestamp,
        Some(pq.parsed_plan()),
        dominant_topology,
    )
}

/// Extract a [`FeatureVector`] directly from summary statistics and an optional [`ParsedPlan`].
///
/// This entry point is designed for both `pg-plansight-exporter` and `pg_extension` (where
/// `capture_plan = off` may omit the plan tree).
pub fn extract_features_from_parts(
    mean_duration_ms: f64,
    p95_duration_ms: f64,
    std_dev_ms: f64,
    timestamp: DateTime<Utc>,
    plan: Option<&ParsedPlan>,
    dominant_topology: u64,
) -> FeatureVector {
    let mut values = [0.0_f32; D_PAD];
    let mut mask = [0.0_f32; D_PAD];

    // 0: log_mean_ms
    if mean_duration_ms.is_finite() {
        let v = (mean_duration_ms.max(0.0) as f32).ln_1p();
        if v.is_finite() {
            values[DriftFeature::LogMeanMs as usize] = v;
            mask[DriftFeature::LogMeanMs as usize] = 1.0;
        }
    }

    // 1: log_p95_ms
    if p95_duration_ms.is_finite() {
        let v = (p95_duration_ms.max(0.0) as f32).ln_1p();
        if v.is_finite() {
            values[DriftFeature::LogP95Ms as usize] = v;
            mask[DriftFeature::LogP95Ms as usize] = 1.0;
        }
    }

    // 2: latency_cv
    if mean_duration_ms.is_finite() && std_dev_ms.is_finite() {
        let cv = if mean_duration_ms > 1e-6 {
            (std_dev_ms / mean_duration_ms).clamp(0.0, 10.0) as f32
        } else {
            0.0
        };
        if cv.is_finite() {
            values[DriftFeature::LatencyCv as usize] = cv;
            mask[DriftFeature::LatencyCv as usize] = 1.0;
        }
    }

    // 12–13: diurnal phase (UTC hour + minute fraction)
    let hour_frac = timestamp.hour() as f32 + (timestamp.minute() as f32) / 60.0;
    let angle = std::f32::consts::TAU * (hour_frac / 24.0);
    values[DriftFeature::DiurnalSin as usize] = angle.sin();
    mask[DriftFeature::DiurnalSin as usize] = 1.0;
    values[DriftFeature::DiurnalCos as usize] = angle.cos();
    mask[DriftFeature::DiurnalCos as usize] = 1.0;

    let mut topology_hash = 0u64;

    if let Some(parsed) = plan {
        topology_hash = compute_plan_topology_hash(parsed);

        // 3: log_plan_cost
        if parsed.root.cost.max_total_cost.is_finite() {
            let root_cost = (parsed.root.cost.max_total_cost.max(0.0) as f32).ln_1p();
            if root_cost.is_finite() {
                values[DriftFeature::LogPlanCost as usize] = root_cost;
                mask[DriftFeature::LogPlanCost as usize] = 1.0;
            }
        }

        let mut acc = PlanSignalAcc::default();
        // PostgreSQL root Buffers: is cumulative across the entire plan (including parallel workers).
        // Prefer it directly when present; only fall back to walking child deltas when root lacks Buffers.
        let collect_buffers = if let Some(root_buf) = node_buffers(&parsed.root) {
            acc.has_buffers = true;
            acc.shared_hit = root_buf.shared_hit.saturating_add(root_buf.local_hit);
            acc.shared_read = root_buf.shared_read.saturating_add(root_buf.local_read);
            acc.temp_blocks = root_buf.temp_read.saturating_add(root_buf.temp_written);
            false
        } else {
            true
        };
        walk_plan(&parsed.root, &mut acc, collect_buffers);

        // 4: row_est_log_err
        if acc.has_actuals {
            values[DriftFeature::RowEstLogErr as usize] = acc.max_signed_log_row_err;
            mask[DriftFeature::RowEstLogErr as usize] = 1.0;
        }

        // 5–7: Buffers
        if acc.has_buffers {
            let total_shared = acc.shared_hit.saturating_add(acc.shared_read);
            let hit_ratio = if total_shared > 0 {
                acc.shared_hit as f32 / total_shared as f32
            } else {
                1.0
            };
            values[DriftFeature::SharedHitRatio as usize] = hit_ratio;
            mask[DriftFeature::SharedHitRatio as usize] = 1.0;

            values[DriftFeature::LogSharedRead as usize] = (acc.shared_read as f32).ln_1p();
            mask[DriftFeature::LogSharedRead as usize] = 1.0;

            values[DriftFeature::LogTempBlocks as usize] = (acc.temp_blocks as f32).ln_1p();
            mask[DriftFeature::LogTempBlocks as usize] = 1.0;
        }

        // 8: log_heap_fetches (active whenever an index-only scan or HeapFetches property exists)
        if acc.has_heap_fetches || (acc.has_index_only_scan && acc.has_actuals) {
            values[DriftFeature::LogHeapFetches as usize] = (acc.heap_fetches as f32).ln_1p();
            mask[DriftFeature::LogHeapFetches as usize] = 1.0;
        }

        // 9: log_rows_removed_ratio
        if acc.has_actuals {
            let ratio = acc.rows_removed as f32 / (acc.total_actual_rows.max(1) as f32);
            values[DriftFeature::LogRowsRemovedRatio as usize] = ratio.ln_1p();
            mask[DriftFeature::LogRowsRemovedRatio as usize] = 1.0;
        }

        // 10: seq_scan_ratio
        if acc.total_scans > 0 {
            values[DriftFeature::SeqScanRatio as usize] =
                acc.seq_scans as f32 / acc.total_scans as f32;
            mask[DriftFeature::SeqScanRatio as usize] = 1.0;
        }

        // 11: plan_flip
        if topology_hash != 0 {
            let flipped = dominant_topology != 0 && topology_hash != dominant_topology;
            values[DriftFeature::PlanFlip as usize] = if flipped { 1.0 } else { 0.0 };
            mask[DriftFeature::PlanFlip as usize] = 1.0;
        }
    }

    FeatureVector {
        values,
        mask,
        topology_hash,
    }
}

/// Compute a deterministic structural hash of a plan's operator topology (node types,
/// scan/join kinds, table and index names, and tree shape), ignoring costs, row counts,
/// and timings.
///
/// The names come only from sequential, index and bitmap scans. All other scans (such as
/// foreign, TID, sample, CTE, subquery, function and values scans) and data-changing nodes
/// count with their node type, not their target.
///
/// Stored drift models hold this hash. When you change what it covers, raise the format
/// version in `codec.rs`, so that old models drop the old hash.
pub fn compute_plan_topology_hash(plan: &ParsedPlan) -> u64 {
    let mut hasher = Xxh3::new();
    hash_node_topology(&plan.root, &mut hasher);
    // Reserve 0 for "no plan".
    let h = hasher.digest();
    if h == 0 { 1 } else { h }
}

fn hash_node_topology(node: &PlanNode, hasher: &mut Xxh3) {
    let tag: u8 = match &node.node_type {
        NodeType::Scan(ScanType::SeqScan { .. }) => 1,
        NodeType::Scan(ScanType::IndexScan { only: false, .. }) => 2,
        NodeType::Scan(ScanType::IndexScan { only: true, .. }) => 3,
        NodeType::Scan(ScanType::BitmapHeapScan { .. }) => 4,
        NodeType::Scan(ScanType::BitmapIndexScan { .. }) => 5,
        NodeType::Scan(_) => 6,
        NodeType::Join(JoinType::NestedLoop { .. }) => 10,
        NodeType::Join(JoinType::HashJoin { .. }) => 11,
        NodeType::Join(JoinType::MergeJoin { .. }) => 12,
        NodeType::Join(_) => 13,
        NodeType::Aggregate(AggregateType::HashAggregate { .. }) => 20,
        NodeType::Aggregate(AggregateType::GroupAggregate { .. }) => 21,
        NodeType::Aggregate(_) => 22,
        NodeType::Utility(UtilityType::Sort { .. }) => 30,
        NodeType::Utility(UtilityType::Gather { .. }) => 31,
        NodeType::Utility(UtilityType::GatherMerge { .. }) => 32,
        NodeType::Utility(UtilityType::Limit { .. }) => 33,
        NodeType::Utility(UtilityType::Materialize) => 34,
        NodeType::Utility(_) => 35,
        NodeType::Unknown(name) => {
            hasher.update(name.as_bytes());
            99
        }
    };
    hasher.update(&[tag, node.children.len().min(255) as u8]);
    let (table, index) = match &node.node_type {
        NodeType::Scan(scan) => scan_target(scan),
        _ => (None, None),
    };
    // The marker and the length keep `table a, index b` apart from `table ab`.
    for (marker, name) in [(b'@', table), (b'#', index)] {
        if let Some(name) = name {
            hasher.update(&[marker]);
            hasher.update(&(name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
        }
    }
    for child in &node.children {
        hash_node_topology(child, hasher);
    }
}

/// The table and the index that a scan reads. The schema is left out, because text output
/// has it only with `VERBOSE`.
fn scan_target(scan: &ScanType) -> (Option<&str>, Option<&str>) {
    match scan {
        ScanType::SeqScan { table }
        | ScanType::BitmapHeapScan { table, .. }
        | ScanType::ParallelBitmapHeapScan { table, .. } => (Some(&table.name), None),
        ScanType::IndexScan { table, index, .. } => {
            (Some(&table.name), index.as_ref().map(|i| i.name.as_str()))
        }
        ScanType::BitmapIndexScan { index } => (None, index.as_ref().map(|i| i.name.as_str())),
    }
}

#[derive(Default)]
struct PlanSignalAcc {
    has_actuals: bool,
    has_buffers: bool,
    has_heap_fetches: bool,
    has_index_only_scan: bool,
    max_signed_log_row_err: f32,
    shared_hit: u64,
    shared_read: u64,
    temp_blocks: u64,
    heap_fetches: u64,
    rows_removed: u64,
    total_actual_rows: u64,
    seq_scans: u32,
    total_scans: u32,
}

fn walk_plan(node: &PlanNode, acc: &mut PlanSignalAcc, collect_buffers: bool) {
    match &node.node_type {
        NodeType::Scan(ScanType::SeqScan { .. }) => {
            acc.seq_scans += 1;
            acc.total_scans += 1;
        }
        NodeType::Scan(ScanType::IndexScan { only: true, .. }) => {
            acc.has_index_only_scan = true;
            acc.total_scans += 1;
        }
        NodeType::Scan(_) => {
            acc.total_scans += 1;
        }
        _ => {}
    }

    let loops = u64::from(
        node.actuals
            .as_ref()
            .and_then(|a| a.actual_loops)
            .unwrap_or(1),
    );

    if let Some(actuals) = &node.actuals
        && let Some(act_rows) = actuals.actual_rows
    {
        acc.has_actuals = true;
        let total_act = act_rows.saturating_mul(loops);
        acc.total_actual_rows = acc.total_actual_rows.saturating_add(total_act);

        if actuals.actual_loops != Some(0) {
            let est = node.cost.estimated_rows;
            let log_err = (((act_rows as f64) + 1.0) / ((est as f64) + 1.0))
                .ln()
                .clamp(-10.0, 10.0) as f32;
            if log_err.abs() > acc.max_signed_log_row_err.abs() {
                acc.max_signed_log_row_err = log_err;
            }
        }
    }

    // Fallback when root lacks Buffers: compute each node's self delta from its children.
    if collect_buffers && let Some(nb) = node_buffers(node) {
        acc.has_buffers = true;
        let cb =
            node.children
                .iter()
                .filter_map(node_buffers)
                .fold(Buffers::default(), |mut sum, c| {
                    sum.shared_hit = sum.shared_hit.saturating_add(c.shared_hit);
                    sum.shared_read = sum.shared_read.saturating_add(c.shared_read);
                    sum.local_hit = sum.local_hit.saturating_add(c.local_hit);
                    sum.local_read = sum.local_read.saturating_add(c.local_read);
                    sum.temp_read = sum.temp_read.saturating_add(c.temp_read);
                    sum.temp_written = sum.temp_written.saturating_add(c.temp_written);
                    sum
                });
        acc.shared_hit = acc.shared_hit.saturating_add(
            nb.shared_hit
                .saturating_sub(cb.shared_hit)
                .saturating_add(nb.local_hit.saturating_sub(cb.local_hit)),
        );
        acc.shared_read = acc.shared_read.saturating_add(
            nb.shared_read
                .saturating_sub(cb.shared_read)
                .saturating_add(nb.local_read.saturating_sub(cb.local_read)),
        );
        acc.temp_blocks = acc.temp_blocks.saturating_add(
            nb.temp_read
                .saturating_sub(cb.temp_read)
                .saturating_add(nb.temp_written.saturating_sub(cb.temp_written)),
        );
    }

    for prop in node.properties.iter() {
        match prop {
            PlanProperty::HeapFetches(n) => {
                acc.has_heap_fetches = true;
                acc.heap_fetches = acc.heap_fetches.saturating_add(*n);
            }
            PlanProperty::RowsRemovedByFilter(n)
            | PlanProperty::RowsRemovedByIndexRecheck(n)
            | PlanProperty::RowsRemovedByJoinFilter(n) => {
                acc.rows_removed = acc.rows_removed.saturating_add(n.saturating_mul(loops));
            }
            _ => {}
        }
    }

    for child in &node.children {
        walk_plan(child, acc, collect_buffers);
    }
}
