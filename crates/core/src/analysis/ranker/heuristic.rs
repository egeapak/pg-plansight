//! Deterministic heuristic baseline for finding impact scoring.
//!
//! Computes:
//! `base_share * type_weight * severity_mult * nl_amp * spill_amp * workload_scale`
//! purely on the stack with zero heap allocations and full non-finite input sanitization.

use super::features::{NUM_FEATURES, RankerFeature};

#[inline(always)]
fn finite_or_zero(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// Deterministic zero-allocation heuristic impact score from a 32-element feature vector.
///
/// Higher values indicate higher expected latency/resource savings from addressing the finding.
#[inline]
pub fn heuristic_score(features: &[f32; NUM_FEATURES]) -> f32 {
    let has_node = finite_or_zero(features[RankerFeature::HasNode as usize]);
    let self_time_share =
        finite_or_zero(features[RankerFeature::NodeSelfTimeShare as usize]).clamp(0.0, 1.0);
    let inc_time_share =
        finite_or_zero(features[RankerFeature::NodeInclusiveTimeShare as usize]).clamp(0.0, 1.0);

    // Primary time/cost share of the affected node (or neutral 0.25 for plan-wide findings).
    let base_share = if has_node > 0.5 {
        self_time_share.max(0.15 * inc_time_share).clamp(0.01, 1.0)
    } else {
        0.25
    };

    // Actionability weight by FindingTypeCode.
    let type_code =
        finite_or_zero(features[RankerFeature::FindingTypeCode as usize]).round() as i32;
    let type_weight: f32 = match type_code {
        2 => 1.35,  // CartesianProduct
        5 => 1.30,  // MissingIndex
        9 => 1.25,  // HashJoinMemorySpill
        13 => 1.25, // MemorySpill
        8 => 1.20,  // LargeNestedLoop
        3 => 1.15,  // LargeSequentialScan
        14 => 1.15, // LargeSort
        7 => 1.10,  // IneffectiveJoinAlgorithm
        1 => 1.05,  // RowEstimationError
        6 => 1.05,  // PoorIndexSelectivity
        0 => 1.00,  // ExcessiveRowProcessing
        4 => 1.00,  // InefficiientScan
        15 => 1.00, // LargeAggregation
        11 => 0.90, // ExpensiveOperation
        10 => 0.85, // HighStartupCost
        12 => 0.85, // HighCostVariability
        16 => 0.85, // InefficientParallelism
        17 => 0.80, // MissedParallelization
        _ => 0.85,  // Custom / unknown
    };

    // Severity multiplier (compressed relative to node_self_time_share so a 90%-time Medium
    // finding clearly outranks a 2%-time High finding).
    let sev = finite_or_zero(features[RankerFeature::SeverityOrdinal as usize]).round() as i32;
    let severity_mult: f32 = match sev {
        0 => 0.65,             // Low
        1 => 1.00,             // Medium
        2 => 1.35,             // High
        _ if sev >= 3 => 1.75, // Critical
        _ => 0.65,
    };

    // Nested-loop inner amplification.
    let under_nl = finite_or_zero(features[RankerFeature::UnderNestedLoop as usize]);
    let nl_loops_log = finite_or_zero(features[RankerFeature::NestedLoopAncestorLoopsLog as usize])
        .clamp(0.0, 12.0);
    let nl_amp = if under_nl > 0.5 {
        (1.0 + 0.12 * nl_loops_log).clamp(1.0, 2.5)
    } else {
        1.0
    };

    // Disk/memory spill amplification.
    let spill = finite_or_zero(features[RankerFeature::SpillIndicator as usize]);
    let log_spill_kb =
        finite_or_zero(features[RankerFeature::LogSpillMagnitudeKb as usize]).clamp(0.0, 16.0);
    let spill_amp = if spill > 0.5 {
        (1.0 + 0.15 + 0.04 * log_spill_kb).clamp(1.0, 1.8)
    } else {
        1.0
    };

    // Workload frequency/latency/tail scaling when workload context is attached.
    let has_workload = finite_or_zero(features[RankerFeature::HasWorkload as usize]);
    let workload_scale = if has_workload > 0.5 {
        let log_exec =
            finite_or_zero(features[RankerFeature::LogWorkloadExecCount as usize]).clamp(0.0, 16.0);
        let tail =
            finite_or_zero(features[RankerFeature::WorkloadTailRatio as usize]).clamp(0.0, 4.0);
        let share =
            finite_or_zero(features[RankerFeature::WorkloadTimeShare as usize]).clamp(0.0, 1.0);
        (1.0 + 0.25 * (log_exec / 16.0) + 0.50 * share + 0.15 * (tail / 4.0)).clamp(1.0, 1.9)
    } else {
        1.0
    };

    let score = base_share * type_weight * severity_mult * nl_amp * spill_amp * workload_scale;
    if score.is_finite() && score >= 0.0 {
        score
    } else {
        0.0
    }
}
