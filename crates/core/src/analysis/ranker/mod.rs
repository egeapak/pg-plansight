//! Impact-based finding ranker.
//!
//! Scores and ranks [`crate::analysis::Finding`] items produced by plan analyzers so
//! high-impact bottlenecks (e.g., a 90%-time SeqScan missing an index) surface ahead of
//! noisy findings on negligible leaf nodes.

pub mod features;
pub mod heuristic;
pub mod model;
pub mod simd_kernel;

use crate::ParsedPlan;
use crate::analysis::{AnalysisContext, AnalysisReport, Severity};

pub use features::{FEATURE_SCHEMA_HASH, FeatureExtractor, NUM_FEATURES, RankerFeature};
pub use heuristic::heuristic_score;
pub use model::{
    BLOCK_BYTE_SIZE, NUM_LEAVES, ObliviousGbdtModel, ObliviousTreeBlock8, RankerCodecError,
    TREE_DEPTH, TREES_PER_BLOCK,
};
pub use simd_kernel::eval_simd;

/// Strategy used by the ranker to assign `impact_score` and `impact_rank`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RankerMode {
    /// Use an [`ObliviousGbdtModel`] if supplied, otherwise fall back to [`heuristic_score`].
    #[default]
    Auto,
    /// Always use the deterministic [`heuristic_score`] formula.
    Heuristic,
    /// Rank purely by finding [`Severity`] (baseline for evaluation/compatibility).
    SeverityOnly,
}

/// Score all findings across `reports` and assign contiguous 1-based `impact_rank`s.
pub fn score_and_rank_reports(
    plan: &ParsedPlan,
    context: &AnalysisContext,
    reports: &mut [AnalysisReport],
    mode: RankerMode,
) {
    score_and_rank_reports_with_model(plan, context, reports, mode, None);
}

/// Score all findings across `reports` with an optional [`ObliviousGbdtModel`] and assign
/// contiguous 1-based `impact_rank`s.
pub fn score_and_rank_reports_with_model(
    plan: &ParsedPlan,
    context: &AnalysisContext,
    reports: &mut [AnalysisReport],
    mode: RankerMode,
    gbdt_model: Option<&ObliviousGbdtModel>,
) {
    let total_findings: usize = reports.iter().map(|r| r.findings.len()).sum();
    if total_findings == 0 {
        return;
    }

    let extractor = match mode {
        RankerMode::SeverityOnly => None,
        RankerMode::Auto | RankerMode::Heuristic => Some(FeatureExtractor::new(plan, context)),
    };

    let mut ranked_indices: Vec<(usize, usize, f32, u8)> = Vec::with_capacity(total_findings);

    for (r_idx, report) in reports.iter_mut().enumerate() {
        for (f_idx, finding) in report.findings.iter_mut().enumerate() {
            let score = match mode {
                RankerMode::SeverityOnly => severity_only_score(&finding.severity),
                RankerMode::Heuristic => {
                    let fv = extractor
                        .as_ref()
                        .expect("extractor initialized")
                        .extract(finding);
                    heuristic_score(&fv)
                }
                RankerMode::Auto => {
                    let fv = extractor
                        .as_ref()
                        .expect("extractor initialized")
                        .extract(finding);
                    if let Some(m) = gbdt_model
                        && m.feature_schema_hash == FEATURE_SCHEMA_HASH
                    {
                        let s = eval_simd(m, &fv);
                        if s.is_finite() {
                            s
                        } else {
                            heuristic_score(&fv)
                        }
                    } else {
                        heuristic_score(&fv)
                    }
                }
            };

            finding.impact_score = Some(score);
            ranked_indices.push((r_idx, f_idx, score, severity_rank_key(&finding.severity)));
        }
    }

    ranked_indices.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });

    for (rank, (r_idx, f_idx, _, _)) in ranked_indices.into_iter().enumerate() {
        reports[r_idx].findings[f_idx].impact_rank = Some((rank + 1) as u32);
    }
}

#[inline]
fn severity_only_score(s: &Severity) -> f32 {
    match s {
        Severity::Low => 0.25,
        Severity::Medium => 0.50,
        Severity::High => 0.75,
        Severity::Critical => 1.00,
    }
}

#[inline]
fn severity_rank_key(s: &Severity) -> u8 {
    match s {
        Severity::Low => 0,
        Severity::Medium => 1,
        Severity::High => 2,
        Severity::Critical => 3,
    }
}
