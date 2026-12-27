//! Zero-allocation feature extraction for the finding impact ranker.
//!
//! [`FeatureExtractor`] performs a single iterative pass over a [`ParsedPlan`] to cache
//! plan-wide denominators (root time/cost, node count, max depth, workload statistics),
//! and then extracts a fixed `[f32; 32]` feature vector per [`Finding`] with **zero
//! heap allocations**.

use crate::analysis::{AnalysisContext, Finding, FindingType, Severity};
use crate::plan_properties::PlanProperty;
use crate::{JoinType, NodeType, ParsedPlan, PlanNode, ScanType, UtilityType};

/// Fixed width of the ranker feature vector (4 × 8 lanes for SIMD alignment).
pub const NUM_FEATURES: usize = 32;

// The SIMD and scalar evaluators bound feature indices with `& (NUM_FEATURES - 1)`.
const _: () = assert!(NUM_FEATURES.is_power_of_two());

/// Stable FNV-1a 64-bit schema hash over the ordered 32 feature names and schema version.
///
/// Any reordering or semantic change to [`RankerFeature`] changes this constant so
/// persisted `PGRK` GBDT models fail fast on schema mismatch.
pub const FEATURE_SCHEMA_HASH: u64 = compute_schema_hash();

/// Canonical 32-element feature layout for finding impact ranking.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RankerFeature {
    // 0..4: Presence flags
    HasActuals = 0,
    HasNode = 1,
    HasBuffers = 2,
    HasWorkload = 3,

    // 4..6: Finding type & severity
    FindingTypeCode = 4,
    SeverityOrdinal = 5,

    // 6..12: Node self/inclusive time & cost shares
    NodeSelfTimeShare = 6,
    NodeInclusiveTimeShare = 7,
    NodeSelfCostShare = 8,
    NodeInclusiveCostShare = 9,
    LogNodeSelfTimeMs = 10,
    LogPlanTotalTimeMs = 11,

    // 12..16: Cardinality & q-error
    LogEstimatedRows = 12,
    LogActualRows = 13,
    LogQError = 14,
    LogActualLoops = 15,

    // 16..22: Node kind, depth, nested-loop amplification, plan topology
    NodeKindCode = 16,
    NodeDepthNorm = 17,
    UnderNestedLoop = 18,
    NestedLoopAncestorLoopsLog = 19,
    AffectedNodeCountLog = 20,
    PlanNodeCountLog = 21,

    // 22..28: Normalized physical evidence & node properties
    LogRowsRemoved = 22,
    FilterSelectivity = 23,
    SpillIndicator = 24,
    LogSpillMagnitudeKb = 25,
    MemoryPressureRatio = 26,
    SharedBufferReadRatio = 27,

    // 28..32: Workload context statistics
    LogWorkloadExecCount = 28,
    LogWorkloadMeanMs = 29,
    WorkloadTailRatio = 30,
    WorkloadTimeShare = 31,
}

const FEATURE_NAMES: [&str; NUM_FEATURES] = [
    "has_actuals",
    "has_node",
    "has_buffers",
    "has_workload",
    "finding_type_code",
    "severity_ordinal",
    "node_self_time_share",
    "node_inclusive_time_share",
    "node_self_cost_share",
    "node_inclusive_cost_share",
    "log_node_self_time_ms",
    "log_plan_total_time_ms",
    "log_estimated_rows",
    "log_actual_rows",
    "log_q_error",
    "log_actual_loops",
    "node_kind_code",
    "node_depth_norm",
    "under_nested_loop",
    "nested_loop_ancestor_loops_log",
    "affected_node_count_log",
    "plan_node_count_log",
    "log_rows_removed",
    "filter_selectivity",
    "spill_indicator",
    "log_spill_magnitude_kb",
    "memory_pressure_ratio",
    "shared_buffer_read_ratio",
    "log_workload_exec_count",
    "log_workload_mean_ms",
    "workload_tail_ratio",
    "workload_time_share",
];

const fn compute_schema_hash() -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let prefix = b"pgrk:v1:";
    let mut i = 0;
    while i < prefix.len() {
        hash ^= prefix[i] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    let mut f = 0;
    while f < FEATURE_NAMES.len() {
        let bytes = FEATURE_NAMES[f].as_bytes();
        let mut j = 0;
        while j < bytes.len() {
            hash ^= bytes[j] as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
            j += 1;
        }
        hash ^= b',' as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        f += 1;
    }
    hash
}

/// Single-pass plan feature extractor producing stack-allocated `[f32; 32]` vectors
/// with zero heap allocations per finding.
pub struct FeatureExtractor<'a> {
    plan: &'a ParsedPlan,
    plan_has_actuals: bool,
    root_total_time_ms: f64,
    root_total_cost: f64,
    total_nodes: usize,
    max_depth: usize,
    work_mem_kb: f32,
    has_workload: bool,
    log_workload_exec_count: f32,
    log_workload_mean_ms: f32,
    workload_tail_ratio: f32,
    workload_time_share: f32,
}

impl<'a> FeatureExtractor<'a> {
    /// Inspect `plan` once (iteratively) and cache plan-wide statistics.
    pub fn new(plan: &'a ParsedPlan, context: &AnalysisContext) -> Self {
        let mut total_nodes = 0usize;
        let mut max_depth = 0usize;
        let mut any_actuals = false;

        // Iterative traversal to avoid stack overflow on deep plans.
        let mut stack: Vec<(&PlanNode, usize)> = Vec::with_capacity(32);
        stack.push((&plan.root, 0));
        while let Some((node, depth)) = stack.pop() {
            total_nodes += 1;
            if depth > max_depth {
                max_depth = depth;
            }
            if node
                .actuals
                .as_ref()
                .and_then(|a| a.actual_time_ms)
                .is_some()
            {
                any_actuals = true;
            }
            for child in &node.children {
                stack.push((child, depth + 1));
            }
        }

        let root_inclusive_time = node_inclusive_time_ms(&plan.root);
        let root_total_time_ms = plan
            .execution_time_ms
            .filter(|t| t.is_finite() && *t > 0.0)
            .or(root_inclusive_time.filter(|t| *t > 0.0))
            .or(context
                .query_duration_ms
                .filter(|t| t.is_finite() && *t > 0.0))
            .unwrap_or(0.0);

        let root_total_cost = sanitize_nonneg_f64(plan.root.cost.max_total_cost);
        let work_mem_kb = (context.work_mem_kb.max(1)) as f32;

        let (
            has_workload,
            log_workload_exec_count,
            log_workload_mean_ms,
            workload_tail_ratio,
            workload_time_share,
        ) = if let Some(w) = context.workload {
            let exec_log = (w.execution_count as f32).ln_1p();
            let mean_ms = f64_to_nonneg_f32(w.mean_duration_ms);
            let p95_ms = f64_to_nonneg_f32(w.p95_duration_ms);
            let tail = if p95_ms > 0.0 && mean_ms > 1e-3 {
                (p95_ms / mean_ms).clamp(1.0, 50.0).ln()
            } else {
                0.0
            };
            let share = f64_to_nonneg_f32(w.total_time_share).clamp(0.0, 1.0);
            (true, exec_log, mean_ms.ln_1p(), tail, share)
        } else {
            (false, 0.0, 0.0, 0.0, 0.0)
        };

        Self {
            plan,
            plan_has_actuals: any_actuals,
            root_total_time_ms,
            root_total_cost,
            total_nodes,
            max_depth,
            work_mem_kb,
            has_workload,
            log_workload_exec_count,
            log_workload_mean_ms,
            workload_tail_ratio,
            workload_time_share,
        }
    }

    /// Extract a stack-allocated `[f32; 32]` feature vector for `finding` with
    /// **zero heap allocations**.
    #[inline]
    pub fn extract(&self, finding: &Finding) -> [f32; NUM_FEATURES] {
        let mut f = [0.0_f32; NUM_FEATURES];

        f[RankerFeature::HasActuals as usize] = if self.plan_has_actuals { 1.0 } else { 0.0 };
        f[RankerFeature::HasWorkload as usize] = if self.has_workload { 1.0 } else { 0.0 };
        f[RankerFeature::FindingTypeCode as usize] = finding_type_code(&finding.finding_type);
        f[RankerFeature::SeverityOrdinal as usize] = severity_ordinal(&finding.severity);
        f[RankerFeature::AffectedNodeCountLog as usize] =
            (finding.affected_nodes.len() as f32).ln_1p();
        f[RankerFeature::PlanNodeCountLog as usize] = (self.total_nodes as f32).ln_1p();

        let plan_time_log = if self.root_total_time_ms > 0.0 {
            f64_to_nonneg_f32(self.root_total_time_ms).ln_1p()
        } else {
            f64_to_nonneg_f32(self.root_total_cost).ln_1p()
        };
        f[RankerFeature::LogPlanTotalTimeMs as usize] = plan_time_log;

        // Workload stats
        f[RankerFeature::LogWorkloadExecCount as usize] = self.log_workload_exec_count;
        f[RankerFeature::LogWorkloadMeanMs as usize] = self.log_workload_mean_ms;
        f[RankerFeature::WorkloadTailRatio as usize] = self.workload_tail_ratio;
        f[RankerFeature::WorkloadTimeShare as usize] = self.workload_time_share;

        // Resolve primary affected node (highest self-time/cost valid node) without allocating.
        let mut node_rows_removed = 0u64;
        let mut node_spill = false;
        let mut node_spill_kb = 0.0_f32;

        if let Some(resolved) = self.select_primary_node(finding) {
            let node = resolved.node;
            f[RankerFeature::HasNode as usize] = 1.0;
            f[RankerFeature::NodeKindCode as usize] = node_kind_code(&node.node_type);
            f[RankerFeature::NodeDepthNorm as usize] =
                (resolved.depth as f32 / self.max_depth.max(1) as f32).clamp(0.0, 1.0);
            f[RankerFeature::UnderNestedLoop as usize] =
                if resolved.under_nested_loop { 1.0 } else { 0.0 };
            f[RankerFeature::NestedLoopAncestorLoopsLog as usize] =
                resolved.max_nl_ancestor_loops.ln_1p();

            // Cost shares (always available)
            let node_inc_cost = sanitize_nonneg_f64(node.cost.max_total_cost);
            let node_self_cost = compute_node_self_cost(node);
            let (self_cost_share, inc_cost_share) = if self.root_total_cost > 1e-9 {
                (
                    f64_to_nonneg_f32(node_self_cost / self.root_total_cost).clamp(0.0, 1.0),
                    f64_to_nonneg_f32(node_inc_cost / self.root_total_cost).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 0.0)
            };
            f[RankerFeature::NodeSelfCostShare as usize] = self_cost_share;
            f[RankerFeature::NodeInclusiveCostShare as usize] = inc_cost_share;

            // Time shares (prefer actuals, fall back to cost shares when absent)
            if let Some(node_inc_time) = node_inclusive_time_ms(node)
                && self.root_total_time_ms > 1e-9
            {
                let node_self_time = compute_node_self_time(node, node_inc_time);
                f[RankerFeature::NodeSelfTimeShare as usize] =
                    f64_to_nonneg_f32(node_self_time / self.root_total_time_ms).clamp(0.0, 1.0);
                f[RankerFeature::NodeInclusiveTimeShare as usize] =
                    f64_to_nonneg_f32(node_inc_time / self.root_total_time_ms).clamp(0.0, 1.0);
                f[RankerFeature::LogNodeSelfTimeMs as usize] =
                    f64_to_nonneg_f32(node_self_time).ln_1p();
            } else {
                f[RankerFeature::NodeSelfTimeShare as usize] = self_cost_share;
                f[RankerFeature::NodeInclusiveTimeShare as usize] = inc_cost_share;
                f[RankerFeature::LogNodeSelfTimeMs as usize] =
                    f64_to_nonneg_f32(node_self_cost).ln_1p();
            }

            // Cardinality & q-error
            let est_rows = node.cost.estimated_rows as f64;
            f[RankerFeature::LogEstimatedRows as usize] = f64_to_nonneg_f32(est_rows).ln_1p();

            if let Some(actuals) = &node.actuals {
                let loops = actuals.actual_loops.unwrap_or(1) as f64;
                f[RankerFeature::LogActualLoops as usize] = f64_to_nonneg_f32(loops).ln_1p();
                if let Some(act_rows_per_loop) = actuals.actual_rows {
                    let total_act = (act_rows_per_loop as f64) * loops;
                    f[RankerFeature::LogActualRows as usize] = f64_to_nonneg_f32(total_act).ln_1p();
                    // A node that never ran does not show whether its estimate was wrong.
                    if loops > 0.0 {
                        let a = (act_rows_per_loop as f64).max(1.0);
                        let e = est_rows.max(1.0);
                        let q = (a / e).max(e / a).max(1.0);
                        f[RankerFeature::LogQError as usize] =
                            f64_to_nonneg_f32(q.ln()).clamp(0.0, 20.0);
                    }
                }
            }

            // Inspect typed node properties with zero allocations.
            let mut shared_hit = 0u64;
            let mut shared_read = 0u64;
            let mut temp_blocks = 0u64;
            let mut has_buffers = false;

            for prop in node.properties.iter() {
                match prop {
                    PlanProperty::RowsRemovedByFilter(n)
                    | PlanProperty::RowsRemovedByIndexRecheck(n)
                    | PlanProperty::RowsRemovedByJoinFilter(n) => {
                        node_rows_removed = node_rows_removed.saturating_add(*n);
                    }
                    PlanProperty::Batches(b) if *b > 1 => {
                        node_spill = true;
                        node_spill_kb = node_spill_kb.max(f64_to_nonneg_f32(
                            f64::from(*b) * f64::from(self.work_mem_kb),
                        ));
                    }
                    PlanProperty::SortSpaceUsed(s) => {
                        if let Some(kb) = parse_size_kb_zero_alloc(s) {
                            node_spill_kb = node_spill_kb.max(kb);
                        }
                    }
                    PlanProperty::SortSpaceType(s) if s.eq_ignore_ascii_case("disk") => {
                        node_spill = true;
                    }
                    PlanProperty::SortMethod(s)
                        if s.len() >= 8 && contains_ignore_ascii_case(s, "external") =>
                    {
                        node_spill = true;
                    }
                    PlanProperty::Custom { key, value } if key == "Buffers" => {
                        let (hit, read, temp) = parse_buffers_zero_alloc(value);
                        shared_hit = shared_hit.saturating_add(hit);
                        shared_read = shared_read.saturating_add(read);
                        temp_blocks = temp_blocks.saturating_add(temp);
                        has_buffers = true;
                    }
                    _ => {}
                }
            }

            if has_buffers {
                f[RankerFeature::HasBuffers as usize] = 1.0;
                let total_shared = shared_hit.saturating_add(shared_read);
                if total_shared > 0 {
                    f[RankerFeature::SharedBufferReadRatio as usize] =
                        (shared_read as f32 / total_shared as f32).clamp(0.0, 1.0);
                }
                if temp_blocks > 0 {
                    node_spill = true;
                    // PostgreSQL blocks are 8 KB by default.
                    node_spill_kb =
                        node_spill_kb.max(f64_to_nonneg_f32((temp_blocks as f64) * 8.0));
                }
            }
        }

        // Physical evidence from the finding (zero-alloc &str lookups).
        let ev_rows_removed = evidence_nonneg(finding, "rows_removed")
            .max(evidence_nonneg(finding, "rows_removed_by_index_recheck"))
            .max(evidence_nonneg(finding, "rows_removed_by_join_filter"))
            .max(node_rows_removed as f32);
        f[RankerFeature::LogRowsRemoved as usize] = ev_rows_removed.ln_1p();

        let selectivity = if let Some(&s) = finding.evidence.get("selectivity")
            && s.is_finite()
        {
            f64_to_nonneg_f32(s).clamp(0.0, 1.0)
        } else {
            let kept = evidence_nonneg(finding, "rows_kept");
            if kept + ev_rows_removed > 0.0 {
                (kept / (kept + ev_rows_removed)).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        f[RankerFeature::FilterSelectivity as usize] = selectivity;

        let ev_temp_blocks_kb = finding
            .evidence
            .get("temp_blocks")
            .copied()
            .map(|v| f64_to_nonneg_f32(sanitize_nonneg_f64(v) * 8.0))
            .unwrap_or(0.0);
        let ev_temp_mb_kb = finding
            .evidence
            .get("temp_mb")
            .copied()
            .map(|v| f64_to_nonneg_f32(sanitize_nonneg_f64(v) * 1024.0))
            .unwrap_or(0.0);
        let ev_spill_kb = evidence_nonneg(finding, "sort_space_used_kb")
            .max(evidence_nonneg(finding, "estimated_memory_kb"))
            .max(ev_temp_blocks_kb)
            .max(ev_temp_mb_kb)
            .max(node_spill_kb);
        let ev_batches = evidence_nonneg(finding, "batches");
        let is_spill_type = matches!(
            finding.finding_type,
            FindingType::MemorySpill | FindingType::HashJoinMemorySpill
        );
        let spill = node_spill
            || is_spill_type
            || ev_batches > 1.0
            || ev_temp_blocks_kb > 0.0
            || ev_temp_mb_kb > 0.0
            || ev_spill_kb > self.work_mem_kb;
        f[RankerFeature::SpillIndicator as usize] = if spill { 1.0 } else { 0.0 };
        f[RankerFeature::LogSpillMagnitudeKb as usize] = ev_spill_kb.ln_1p();

        let mem_pressure = if let Some(&ratio) = finding.evidence.get("memory_pressure_ratio")
            && ratio.is_finite()
        {
            f64_to_nonneg_f32(ratio).clamp(0.0, 10.0)
        } else if ev_spill_kb > 0.0 {
            (ev_spill_kb / self.work_mem_kb).clamp(0.0, 10.0)
        } else {
            0.0
        };
        f[RankerFeature::MemoryPressureRatio as usize] = mem_pressure;

        f
    }

    #[inline]
    fn select_primary_node(&self, finding: &Finding) -> Option<ResolvedNode<'a>> {
        let mut best: Option<(ResolvedNode<'a>, bool, f64, f64)> = None;
        for np in &finding.affected_nodes {
            if let Some(resolved) = self.resolve_path(&np.path) {
                let self_cost = compute_node_self_cost(resolved.node);
                let (has_time, self_time) = if self.root_total_time_ms > 1e-9
                    && let Some(inc_time) = node_inclusive_time_ms(resolved.node)
                {
                    (true, compute_node_self_time(resolved.node, inc_time))
                } else {
                    (false, 0.0)
                };

                let is_better = match &best {
                    None => true,
                    Some((_, best_has_time, best_time, best_cost)) => {
                        match (has_time, *best_has_time) {
                            (true, false) => true,
                            (false, true) => false,
                            (true, true) => {
                                self_time > *best_time
                                    || (self_time == *best_time && self_cost > *best_cost)
                            }
                            (false, false) => self_cost > *best_cost,
                        }
                    }
                };
                if is_better {
                    best = Some((resolved, has_time, self_time, self_cost));
                }
            }
        }
        best.map(|(r, _, _, _)| r)
    }

    #[inline]
    fn resolve_path(&self, path: &[usize]) -> Option<ResolvedNode<'a>> {
        let mut cur = &self.plan.root;
        let mut under_nested_loop = false;
        let mut max_nl_ancestor_loops = 0.0_f32;

        for &idx in path {
            // Only the inner side (`idx > 0`) of a Nested Loop is re-executed per outer row;
            // `children[0]` is the outer side and executes once.
            if idx > 0
                && matches!(
                    cur.node_type,
                    NodeType::Join(
                        JoinType::NestedLoop { .. } | JoinType::NestedLoopLeftJoin { .. }
                    )
                )
            {
                under_nested_loop = true;
                let loops = cur
                    .actuals
                    .as_ref()
                    .and_then(|a| a.actual_loops)
                    .unwrap_or(1) as f64;
                let outer_rows = cur
                    .children
                    .first()
                    .and_then(|c| c.actuals.as_ref())
                    .and_then(|a| a.actual_rows)
                    .unwrap_or_else(|| {
                        cur.children
                            .first()
                            .map(|c| c.cost.estimated_rows)
                            .unwrap_or(1)
                    }) as f64;
                let nl_loops = f64_to_nonneg_f32(loops * outer_rows.max(1.0));
                max_nl_ancestor_loops = max_nl_ancestor_loops.max(nl_loops);
            }
            cur = cur.children.get(idx)?;
        }

        Some(ResolvedNode {
            node: cur,
            depth: path.len(),
            under_nested_loop,
            max_nl_ancestor_loops,
        })
    }
}

struct ResolvedNode<'a> {
    node: &'a PlanNode,
    depth: usize,
    under_nested_loop: bool,
    max_nl_ancestor_loops: f32,
}

#[inline]
fn sanitize_nonneg_f64(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 { v } else { 0.0 }
}

#[inline]
fn f64_to_nonneg_f32(v: f64) -> f32 {
    let clean = sanitize_nonneg_f64(v);
    let f = clean as f32;
    if f.is_finite() { f } else { f32::MAX }
}

#[inline]
fn evidence_nonneg(finding: &Finding, key: &str) -> f32 {
    finding
        .evidence
        .get(key)
        .copied()
        .map(f64_to_nonneg_f32)
        .unwrap_or(0.0)
}

#[inline]
fn node_inclusive_time_ms(node: &PlanNode) -> Option<f64> {
    let actuals = node.actuals.as_ref()?;
    let t = actuals.actual_time_ms?;
    if !t.is_finite() || t < 0.0 {
        return None;
    }
    let loops = actuals.actual_loops.unwrap_or(1) as f64;
    let total = t * loops;
    if total.is_finite() { Some(total) } else { None }
}

#[inline]
fn compute_node_self_cost(node: &PlanNode) -> f64 {
    let node_inc_cost = sanitize_nonneg_f64(node.cost.max_total_cost);
    let child_cost_sum: f64 = node
        .children
        .iter()
        .map(|c| sanitize_nonneg_f64(c.cost.max_total_cost))
        .sum();
    (node_inc_cost - child_cost_sum).max(0.0)
}

#[inline]
fn gather_workers_launched(node: &PlanNode) -> Option<u32> {
    let is_gather = match &node.node_type {
        NodeType::Utility(
            UtilityType::Gather {
                workers_launched: Some(w),
                ..
            }
            | UtilityType::GatherMerge {
                workers_launched: Some(w),
                ..
            },
        ) if *w > 0 => return Some(*w),
        NodeType::Utility(UtilityType::Gather { .. } | UtilityType::GatherMerge { .. }) => true,
        NodeType::Unknown(name) => {
            name.eq_ignore_ascii_case("gather") || name.eq_ignore_ascii_case("gather merge")
        }
        _ => false,
    };
    if !is_gather {
        return None;
    }
    for prop in node.properties.iter() {
        if let PlanProperty::WorkersLaunched(w) = prop
            && *w > 0
        {
            return Some(*w);
        }
    }
    None
}

#[inline]
fn compute_node_self_time(node: &PlanNode, node_inc_time: f64) -> f64 {
    let raw_child_time_sum: f64 = node
        .children
        .iter()
        .filter_map(node_inclusive_time_ms)
        .sum();
    let child_time_sum = if let Some(w) = gather_workers_launched(node) {
        raw_child_time_sum / (f64::from(w) + 1.0)
    } else {
        raw_child_time_sum
    };
    (node_inc_time - child_time_sum).max(0.0)
}

/// Parse PostgreSQL size strings such as `"25kB"`, `"64MB"`, `"2GB"`, or `"1024"` into KB
/// with zero heap allocations.
fn parse_size_kb_zero_alloc(s: &str) -> Option<f32> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(trimmed.len());
    let num_part = trimmed[..split].trim();
    if num_part.is_empty() {
        return None;
    }
    let val: f64 = num_part.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let unit = trimmed[split..].trim();
    let kb =
        if unit.is_empty() || unit.eq_ignore_ascii_case("kb") || unit.eq_ignore_ascii_case("kib") {
            val
        } else if unit.eq_ignore_ascii_case("mb") || unit.eq_ignore_ascii_case("mib") {
            val * 1024.0
        } else if unit.eq_ignore_ascii_case("gb") || unit.eq_ignore_ascii_case("gib") {
            val * 1024.0 * 1024.0
        } else if unit.eq_ignore_ascii_case("tb") || unit.eq_ignore_ascii_case("tib") {
            val * 1024.0 * 1024.0 * 1024.0
        } else if unit.eq_ignore_ascii_case("b") || unit.eq_ignore_ascii_case("bytes") {
            val / 1024.0
        } else {
            val
        };
    Some(f64_to_nonneg_f32(kb))
}

/// Deterministic numeric code for [`FindingType`].
#[inline]
pub fn finding_type_code(ft: &FindingType) -> f32 {
    match ft {
        FindingType::ExcessiveRowProcessing => 0.0,
        FindingType::RowEstimationError => 1.0,
        FindingType::CartesianProduct => 2.0,
        FindingType::LargeSequentialScan => 3.0,
        FindingType::InefficiientScan => 4.0,
        FindingType::MissingIndex => 5.0,
        FindingType::PoorIndexSelectivity => 6.0,
        FindingType::IneffectiveJoinAlgorithm => 7.0,
        FindingType::LargeNestedLoop => 8.0,
        FindingType::HashJoinMemorySpill => 9.0,
        FindingType::HighStartupCost => 10.0,
        FindingType::ExpensiveOperation => 11.0,
        FindingType::HighCostVariability => 12.0,
        FindingType::MemorySpill => 13.0,
        FindingType::LargeSort => 14.0,
        FindingType::LargeAggregation => 15.0,
        FindingType::InefficientParallelism => 16.0,
        FindingType::MissedParallelization => 17.0,
        FindingType::Custom(_) => 18.0,
    }
}

/// Deterministic ordinal encoding for [`Severity`].
#[inline]
pub fn severity_ordinal(s: &Severity) -> f32 {
    match s {
        Severity::Low => 0.0,
        Severity::Medium => 1.0,
        Severity::High => 2.0,
        Severity::Critical => 3.0,
    }
}

#[inline]
fn node_kind_code(nt: &NodeType) -> f32 {
    match nt {
        NodeType::Unknown(_) => 0.0,
        NodeType::Scan(ScanType::SeqScan { .. }) => 1.0,
        NodeType::Scan(ScanType::IndexScan { .. }) => 2.0,
        NodeType::Scan(
            ScanType::BitmapHeapScan { .. }
            | ScanType::BitmapIndexScan { .. }
            | ScanType::ParallelBitmapHeapScan { .. },
        ) => 3.0,
        NodeType::Join(JoinType::NestedLoop { .. } | JoinType::NestedLoopLeftJoin { .. }) => 4.0,
        NodeType::Join(JoinType::HashJoin { .. }) => 5.0,
        NodeType::Join(JoinType::MergeJoin { .. }) => 6.0,
        NodeType::Utility(UtilityType::Sort { .. }) => 7.0,
        NodeType::Aggregate(_) => 8.0,
        NodeType::Utility(_) => 9.0,
    }
}

#[inline]
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Parse PostgreSQL `Buffers:` property value into `(shared_hit, shared_read, temp_blocks)`
/// with zero heap allocations.
fn parse_buffers_zero_alloc(s: &str) -> (u64, u64, u64) {
    let mut shared_hit = 0u64;
    let mut shared_read = 0u64;
    let mut temp_blocks = 0u64;

    for segment in s.split(',') {
        let seg = segment.trim();
        let (is_shared, is_temp, rest) = if let Some(r) = seg.strip_prefix("shared") {
            (true, false, r)
        } else if let Some(r) = seg.strip_prefix("temp") {
            (false, true, r)
        } else {
            continue;
        };

        for token in rest.split_whitespace() {
            if let Some((k, v)) = token.split_once('=')
                && let Ok(n) = v.parse::<u64>()
            {
                if is_shared {
                    match k {
                        "hit" => shared_hit = shared_hit.saturating_add(n),
                        "read" => shared_read = shared_read.saturating_add(n),
                        _ => {}
                    }
                } else if is_temp && (k == "read" || k == "written") {
                    temp_blocks = temp_blocks.saturating_add(n);
                }
            }
        }
    }

    (shared_hit, shared_read, temp_blocks)
}
