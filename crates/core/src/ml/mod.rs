//! Pure-Rust, zero-allocation multivariate drift and pre-regression anomaly detector.
//!
//! # Overview
//!
//! Existing univariate latency anomaly detection ([`crate::sql_analysis::RegressionDetector`])
//! only fires *after* mean execution time has already spiked, and requires `statrs`
//! (unavailable in `pg_extension` with `default-features = false`).
//!
//! This module implements a lightweight, online **14-feature (16-lane padded) → 8 hidden →
//! 14-output Autoencoder** coupled with dual-timescale EWMA drift tracking and an
//! anti-poisoning learning gate:
//!
//! - **Joint manifold learning**: catches correlated pre-regression shifts (e.g., rising
//!   `HeapFetches` + dropping `shared_hit_ratio` while `mean_duration_ms` is still flat) and
//!   models bimodal workloads (fast vs. cold tenants) without false alerts.
//! - **Missing-data masking**: deployments without `auto_explain.log_buffers = on` or
//!   `log_analyze = on` mask unavailable lanes out of loss and gradients automatically.
//! - **Zero external ML runtimes**: uses `fearless_simd` (already a core dependency) with
//!   runtime CPU level detection cached in a `OnceLock`, plus an identical scalar oracle for
//!   differential verification across `x86_64`, `aarch64`, `i686`, and `armv7`.
//! - **Zero heap allocations** on the `step` and `encode` hot paths, safe for TUI,
//!   `pg-plansight-exporter`, and `pg_extension` background workers.

pub mod codec;
pub mod features;
pub mod kernel;

pub use codec::{DecodeError, SERIALIZED_LEN};
pub use features::{compute_plan_topology_hash, extract_features, extract_features_from_parts};
pub use kernel::{step_scalar, step_simd};

/// Number of active semantic telemetry features.
pub const D_ACTIVE: usize = 14;
/// SIMD-padded feature dimension (2× `f32x8` or 4× `f32x4`).
pub const D_PAD: usize = 16;
/// Hidden bottleneck dimension (1× `f32x8` or 2× `f32x4`).
pub const H_DIM: usize = 8;
/// Number of non-diurnal performance features eligible for drift attribution.
pub const D_PERF: usize = 12;

/// Canonical feature indices in [`FeatureVector::values`].
///
/// Numeric discriminants (`0..14`) are exported directly as Prometheus/OTel gauge values
/// (`query_drift_feature_id`) to avoid multiplying metric series cardinality by 14×.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriftFeature {
    LogMeanMs = 0,
    LogP95Ms = 1,
    LatencyCv = 2,
    LogPlanCost = 3,
    RowEstLogErr = 4,
    SharedHitRatio = 5,
    LogSharedRead = 6,
    LogTempBlocks = 7,
    LogHeapFetches = 8,
    LogRowsRemovedRatio = 9,
    SeqScanRatio = 10,
    PlanFlip = 11,
    DiurnalSin = 12,
    DiurnalCos = 13,
}

impl DriftFeature {
    /// Convert a lane index into a [`DriftFeature`], defaulting to [`DriftFeature::LogMeanMs`]
    /// if out of range.
    #[inline]
    pub const fn from_u8(id: u8) -> Self {
        match id {
            0 => Self::LogMeanMs,
            1 => Self::LogP95Ms,
            2 => Self::LatencyCv,
            3 => Self::LogPlanCost,
            4 => Self::RowEstLogErr,
            5 => Self::SharedHitRatio,
            6 => Self::LogSharedRead,
            7 => Self::LogTempBlocks,
            8 => Self::LogHeapFetches,
            9 => Self::LogRowsRemovedRatio,
            10 => Self::SeqScanRatio,
            11 => Self::PlanFlip,
            12 => Self::DiurnalSin,
            13 => Self::DiurnalCos,
            _ => Self::LogMeanMs,
        }
    }

    /// Stable snake_case identifier for logs, SQL views, and reports.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LogMeanMs => "log_mean_ms",
            Self::LogP95Ms => "log_p95_ms",
            Self::LatencyCv => "latency_cv",
            Self::LogPlanCost => "log_plan_cost",
            Self::RowEstLogErr => "row_est_log_err",
            Self::SharedHitRatio => "shared_hit_ratio",
            Self::LogSharedRead => "log_shared_read",
            Self::LogTempBlocks => "log_temp_blocks",
            Self::LogHeapFetches => "log_heap_fetches",
            Self::LogRowsRemovedRatio => "log_rows_removed_ratio",
            Self::SeqScanRatio => "seq_scan_ratio",
            Self::PlanFlip => "plan_flip",
            Self::DiurnalSin => "diurnal_sin",
            Self::DiurnalCos => "diurnal_cos",
        }
    }
}

/// Hyperparameters governing online standardization, drift sensitivity, and gating.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftConfig {
    /// Slow baseline EWMA smoothing factor (default `0.015`, half-life ~46 updates).
    pub alpha_slow: f32,
    /// Fast tracker EWMA smoothing factor (default `0.35`, half-life ~1.6 updates).
    pub alpha_fast: f32,
    /// Online SGD learning rate for the autoencoder (default `0.015`).
    pub learning_rate: f32,
    /// L2 weight decay coefficient (default `1e-4`).
    pub weight_decay: f32,
    /// Minimum updates before emitting non-zero calibrated scores (default `32`).
    pub warmup_samples: u32,
    /// Z-score center for the sigmoid calibration curve (default `5.0`).
    pub score_z0: f32,
    /// Sigmoid steepness parameter (default `1.0`).
    pub score_k: f32,
    /// Weight on masked autoencoder reconstruction RMSE (default `0.7`).
    pub ae_weight: f32,
    /// Weight on dual-timescale fast-vs-slow EWMA RMS divergence (default `0.3`).
    pub drift_weight: f32,
    /// Score threshold above which learning rate is damped to 10% (default `0.25`).
    pub gate_warn: f32,
    /// Score threshold above which slow baseline & AE weights freeze (default `0.75`), until
    /// `freeze_release_steps` consecutive frozen observations release the freeze.
    pub gate_freeze: f32,
    /// Consecutive frozen observations after which a sustained shift (new data
    /// volume, new index, new plan) is accepted as the new baseline and learning
    /// resumes at full rate (default `48`; `0` disables the release).
    pub freeze_release_steps: u16,
    /// Minimum variance floor preventing division-by-zero on constant features (default `1e-4`).
    pub min_var: f32,
}

impl Default for DriftConfig {
    fn default() -> Self {
        Self {
            alpha_slow: 0.015,
            alpha_fast: 0.35,
            learning_rate: 0.015,
            weight_decay: 1e-4,
            warmup_samples: 32,
            score_z0: 5.0,
            score_k: 1.0,
            ae_weight: 0.7,
            drift_weight: 0.3,
            gate_warn: 0.25,
            gate_freeze: 0.75,
            freeze_release_steps: 48,
            min_var: 1e-4,
        }
    }
}

/// Extracted 16-lane feature observation with explicit missing-data mask.
#[repr(C, align(32))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeatureVector {
    /// Raw feature values; lanes `14..16` are zero padding.
    pub values: [f32; D_PAD],
    /// `1.0` where the feature was observed, `0.0` where unavailable or padded.
    pub mask: [f32; D_PAD],
    /// Structural topology hash of the representative plan (`0` if no plan was available).
    pub topology_hash: u64,
}

impl Default for FeatureVector {
    fn default() -> Self {
        Self {
            values: [0.0; D_PAD],
            mask: [0.0; D_PAD],
            topology_hash: 0,
        }
    }
}

/// Output produced by a single [`DriftModel::step`] update.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftOutput {
    /// Calibrated anomaly/drift score in `[0.0, 1.0]` (`0.0` during warmup).
    pub score: f32,
    /// Combined raw error `ae_weight * ae_error + drift_weight * ewma_drift_error`.
    pub raw_error: f32,
    /// Masked autoencoder reconstruction RMSE.
    pub ae_error: f32,
    /// Dual-timescale fast-vs-slow EWMA normalized RMS divergence.
    pub ewma_drift_error: f32,
    /// Standardized error z-score relative to the model's running error baseline.
    pub z_score: f32,
    /// `true` once `n_updates >= cfg.warmup_samples`.
    pub ready: bool,
    /// Primary contributing performance feature (`0..12`).
    pub top_feature: DriftFeature,
    /// Per-feature combined residual contribution for diagnostics/attribution.
    pub feature_residuals: [f32; D_ACTIVE],
    /// `true` if this observation's plan topology differed from the dominant baseline.
    pub plan_flipped: bool,
}

/// Per-query online multivariate drift detector (`1,344` bytes, 32-byte aligned).
///
/// `w2` is stored transposed (`[H_DIM][D_PAD]`) so the decoder forward pass executes as
/// 8 fused vector FMAs over contiguous 16-lane rows with zero horizontal reductions.
#[repr(C, align(32))]
#[derive(Clone, Debug, PartialEq)]
pub struct DriftModel {
    /// Encoder weights `[H_DIM][D_PAD]`.
    pub w1: [[f32; D_PAD]; H_DIM],
    /// Transposed decoder weights `W2^T [H_DIM][D_PAD]`.
    pub w2: [[f32; D_PAD]; H_DIM],
    /// Encoder hidden biases `[H_DIM]`.
    pub b1: [f32; H_DIM],
    /// Decoder output biases `[D_PAD]`.
    pub b2: [f32; D_PAD],

    /// Slow baseline per-feature running mean.
    pub mean_slow: [f32; D_PAD],
    /// Slow baseline per-feature running variance.
    pub var_slow: [f32; D_PAD],
    /// Fast tracker per-feature running mean.
    pub mean_fast: [f32; D_PAD],

    /// Running mean of combined raw error (for `[0, 1]` calibration).
    pub err_mean: f32,
    /// Running variance of combined raw error.
    pub err_var: f32,
    /// Total observations processed by this model.
    pub n_updates: u32,
    /// Boyer-Moore majority vote counter for `dominant_topology`.
    pub topology_votes: u16,
    /// Bitmask of performance lanes (`0..D_PERF`) whose baseline statistics have been initialized.
    pub seen_mask: u16,
    /// Dominant baseline plan topology hash (`0` until first plan observed).
    pub dominant_topology: u64,
    /// Consecutive observations scored at or above `gate_freeze` (learning frozen).
    /// Once it reaches [`DriftConfig::freeze_release_steps`], the model treats the
    /// shift as the new normal and re-baselines instead of staying frozen forever.
    pub frozen_streak: u16,
    /// Tail padding to keep `size_of::<DriftModel>() == 1344` (multiple of 32).
    pub _tail_pad: [u8; 6],
}

impl DriftModel {
    /// Create a deterministically initialized model (Xavier-uniform via splitmix64).
    ///
    /// Pass a query fingerprint hash (or constant) as `seed` for reproducible weights with
    /// zero `rand` dependency.
    pub fn new(seed: u64) -> Self {
        let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
        // Xavier uniform bound for (D_ACTIVE=14, H_DIM=8): sqrt(6 / (14 + 8)) ≈ 0.522233
        let limit = (6.0_f32 / (D_ACTIVE + H_DIM) as f32).sqrt();

        let mut w1 = [[0.0_f32; D_PAD]; H_DIM];
        let mut w2 = [[0.0_f32; D_PAD]; H_DIM];

        for row in &mut w1 {
            for val in row.iter_mut().take(D_ACTIVE) {
                *val = next_uniform(&mut state, limit);
            }
        }
        for row in &mut w2 {
            for val in row.iter_mut().take(D_ACTIVE) {
                *val = next_uniform(&mut state, limit);
            }
        }

        let mut var_slow = [0.0_f32; D_PAD];
        for v in var_slow.iter_mut().take(D_ACTIVE) {
            *v = 0.01;
        }

        Self {
            w1,
            w2,
            b1: [0.0; H_DIM],
            b2: [0.0; D_PAD],
            mean_slow: [0.0; D_PAD],
            var_slow,
            mean_fast: [0.0; D_PAD],
            err_mean: 0.0,
            err_var: 0.01,
            n_updates: 0,
            topology_votes: 0,
            seen_mask: 0,
            dominant_topology: 0,
            frozen_streak: 0,
            _tail_pad: [0; 6],
        }
    }

    /// Score an observation and perform a gated online update using the SIMD kernel.
    #[inline]
    pub fn step(&mut self, fv: &FeatureVector, cfg: &DriftConfig) -> DriftOutput {
        kernel::step_simd(self, fv, cfg)
    }

    /// Score an observation and perform a gated online update using the scalar oracle.
    #[inline]
    pub fn step_scalar(&mut self, fv: &FeatureVector, cfg: &DriftConfig) -> DriftOutput {
        kernel::step_scalar(self, fv, cfg)
    }

    /// Encode into a fixed-size, checksummed little-endian binary blob (zero allocation).
    #[inline]
    pub fn encode(&self, out: &mut [u8; SERIALIZED_LEN]) {
        codec::encode(self, out);
    }

    /// Decode and validate a serialized binary blob.
    #[inline]
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        codec::decode(bytes)
    }
}

/// Deterministic splitmix64 PRNG returning a uniform float in `[-limit, +limit]`.
#[inline]
fn next_uniform(state: &mut u64, limit: f32) -> f32 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // Map upper 24 bits to [-1.0, 1.0].
    let u = ((z >> 40) as f32) * (1.0 / ((1u32 << 24) as f32));
    (u * 2.0 - 1.0) * limit
}
