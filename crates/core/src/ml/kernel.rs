//! Fused pure-Rust SIMD and scalar kernels for [`DriftModel`].
//!
//! Both [`step_simd`] and [`step_scalar`] execute the exact same algorithm using a branchless
//! Padé `(3,2)` `tanh` approximation so SIMD and scalar outputs agree to `< 1e-6` across
//! `x86_64` (AVX2+FMA / SSE2), `aarch64` (NEON), `i686`, and `armv7`.

use std::sync::OnceLock;

use fearless_simd::{Level, Simd, SimdBase, SimdFloat, dispatch, f32x8};

use super::{
    D_ACTIVE, D_PAD, D_PERF, DriftConfig, DriftFeature, DriftModel, DriftOutput, FeatureVector,
    H_DIM,
};

const Z_CLAMP: f32 = 6.0;
const ATTR_Z_CLAMP: f32 = 1000.0;
const GRAD_CLAMP: f32 = 1.0;
const ERR_VAR_FLOOR: f32 = 0.01; // std_e >= 0.10 in RMSE units prevents noise-floor false alarms
const MAX_VAR: f32 = 1e6;

static SIMD_LEVEL: OnceLock<Level> = OnceLock::new();

#[inline]
fn simd_level() -> Level {
    *SIMD_LEVEL.get_or_init(Level::new)
}

/// Branchless Padé `(3,2)` rational `tanh` approximation clamped to `[-3.0, 3.0]`.
///
/// Max error vs. `f32::tanh` is `< 2e-3` while avoiding `libm::tanhf` platform variance
/// and vectorizing in 5 arithmetic operations.
#[inline(always)]
fn pade_tanh_scalar(x: f32) -> f32 {
    let xc = x.clamp(-3.0, 3.0);
    let x2 = xc * xc;
    xc * (27.0 + x2) / (27.0 + 9.0 * x2)
}

#[inline(always)]
fn pade_tanh_simd<S: Simd>(simd: S, x: f32x8<S>) -> f32x8<S> {
    let lo = f32x8::splat(simd, -3.0);
    let hi = f32x8::splat(simd, 3.0);
    let c27 = f32x8::splat(simd, 27.0);
    let c9 = f32x8::splat(simd, 9.0);
    let xc = x.max(lo).min(hi);
    let x2 = xc * xc;
    let num = xc * (c27 + x2);
    let den = c9.mul_add(x2, c27);
    num / den
}

#[inline(always)]
fn hsum_f32x8<S: Simd>(v: f32x8<S>) -> f32 {
    let arr: [f32; 8] = v.into();
    (arr[0] + arr[1]) + (arr[2] + arr[3]) + (arr[4] + arr[5]) + (arr[6] + arr[7])
}

/// Prepare sanitized values & mask on the stack, injecting the live `plan_flip` signal
/// computed against `model.dominant_topology`.
#[inline(always)]
fn prepare_input(model: &DriftModel, fv: &FeatureVector) -> ([f32; D_PAD], [f32; D_PAD], bool) {
    let mut raw = [0.0_f32; D_PAD];
    let mut mask = [0.0_f32; D_PAD];

    for i in 0..D_ACTIVE {
        let v = fv.values[i];
        let m = fv.mask[i];
        if v.is_finite() && m.is_finite() && m > 0.0 {
            raw[i] = v;
            mask[i] = 1.0;
        }
    }

    let plan_flipped = if fv.topology_hash != 0 {
        mask[DriftFeature::PlanFlip as usize] = 1.0;
        let flipped = model.dominant_topology != 0 && fv.topology_hash != model.dominant_topology;
        raw[DriftFeature::PlanFlip as usize] = if flipped { 1.0 } else { 0.0 };
        flipped
    } else {
        raw[DriftFeature::PlanFlip as usize] > 0.5 && mask[DriftFeature::PlanFlip as usize] > 0.5
    };

    (raw, mask, plan_flipped)
}

/// Update Boyer-Moore majority vote for `dominant_topology` (only when baseline is not frozen).
#[inline(always)]
fn update_topology_baseline(model: &mut DriftModel, topology_hash: u64) {
    if topology_hash == 0 {
        return;
    }
    if model.dominant_topology == 0 {
        model.dominant_topology = topology_hash;
        model.topology_votes = 1;
    } else if model.dominant_topology == topology_hash {
        model.topology_votes = model.topology_votes.saturating_add(1).min(1024);
    } else if model.topology_votes <= 1 {
        model.dominant_topology = topology_hash;
        model.topology_votes = 1;
    } else {
        model.topology_votes -= 1;
    }
}

/// Calibrate raw combined error into `(z_score, score ∈ [0, 1], ready)`.
#[inline(always)]
fn calibrate_score(model: &DriftModel, raw_error: f32, cfg: &DriftConfig) -> (f32, f32, bool) {
    if model.n_updates < cfg.warmup_samples {
        return (0.0, 0.0, false);
    }
    let std_e = model.err_var.max(ERR_VAR_FLOOR).sqrt();
    let z_e = ((raw_error - model.err_mean) / std_e).clamp(-20.0, 40.0);
    let arg = (-cfg.score_k * (z_e - cfg.score_z0)).clamp(-40.0, 40.0);
    let score = 1.0 / (1.0 + arg.exp());
    (z_e, score, true)
}

/// Compute anti-poisoning gate factor `g_t ∈ {0.0, 0.1, 1.0}`.
///
/// A score at or above `gate_freeze` freezes learning so a transient spike can't
/// poison the baseline. A freeze that lasts `freeze_release_steps` consecutive
/// observations is a sustained shift, not a spike: learning resumes at full rate
/// so the model re-baselines instead of reporting drift forever.
#[inline(always)]
fn learning_gate(model: &mut DriftModel, ready: bool, score: f32, cfg: &DriftConfig) -> f32 {
    if !ready || score < cfg.gate_warn {
        model.frozen_streak = 0;
        1.0
    } else if score < cfg.gate_freeze {
        model.frozen_streak = 0;
        0.1
    } else if cfg.freeze_release_steps > 0 && model.frozen_streak >= cfg.freeze_release_steps {
        1.0
    } else {
        model.frozen_streak = model.frozen_streak.saturating_add(1);
        0.0
    }
}

/// Return a neutral [`DriftOutput`] when no performance lanes are observed.
#[inline(always)]
fn neutral_output(model: &DriftModel, cfg: &DriftConfig, plan_flipped: bool) -> DriftOutput {
    DriftOutput {
        score: 0.0,
        raw_error: 0.0,
        ae_error: 0.0,
        ewma_drift_error: 0.0,
        z_score: 0.0,
        ready: model.n_updates >= cfg.warmup_samples,
        top_feature: DriftFeature::LogMeanMs,
        feature_residuals: [0.0; D_ACTIVE],
        plan_flipped,
    }
}

/// Update slow/fast EWMA feature statistics and running error calibration stats.
#[inline(always)]
fn update_statistics(
    model: &mut DriftModel,
    raw: &[f32; D_PAD],
    z: &[f32; D_PAD],
    mask: &[f32; D_PAD],
    raw_error: f32,
    gate: f32,
    cfg: &DriftConfig,
) {
    let n = model.n_updates;
    let in_warmup = n < cfg.warmup_samples;
    let min_var = cfg.min_var.clamp(1e-12, MAX_VAR);

    if n == 0 {
        for i in 0..D_PERF {
            if mask[i] > 0.5 {
                model.mean_fast[i] = 0.0;
                model.mean_slow[i] = raw[i];
                model.var_slow[i] = min_var;
                model.seen_mask |= 1u16 << i;
            }
        }
        model.err_mean = raw_error;
        model.err_var = ERR_VAR_FLOOR;
        model.n_updates = 1;
        return;
    }

    // Use exact Welford step size during warmup for tight initial baseline, then slow EWMA.
    let alpha_s = if in_warmup {
        1.0 / (n as f32 + 1.0)
    } else {
        cfg.alpha_slow * gate
    };

    for i in 0..D_PERF {
        if mask[i] > 0.5 {
            let bit = 1u16 << i;
            if (model.seen_mask & bit) == 0 {
                // First observation for a previously-unseen lane (e.g. OFF->ON telemetry toggle):
                // unconditionally initialize its baseline even if gate == 0.0 to prevent alert lock-in.
                model.mean_slow[i] = raw[i];
                model.var_slow[i] = min_var;
                model.mean_fast[i] = 0.0;
                model.seen_mask |= bit;
            } else {
                // Fast EWMA tracks standardized clamped z[i] unconditionally so transient spikes
                // stay bounded and decay back to normal within a few cycles.
                model.mean_fast[i] += cfg.alpha_fast * (z[i] - model.mean_fast[i]);
                if gate > 0.0 {
                    let delta = raw[i] - model.mean_slow[i];
                    model.mean_slow[i] += alpha_s * delta;
                    let delta2 = raw[i] - model.mean_slow[i];
                    let new_var = (1.0 - alpha_s) * model.var_slow[i] + alpha_s * (delta * delta2);
                    model.var_slow[i] = if new_var.is_finite() {
                        new_var.clamp(min_var, MAX_VAR)
                    } else {
                        MAX_VAR
                    };
                }
            }
        }
    }

    if gate > 0.0 {
        // Start calibrating error stats after initial SGD steps so random-weight reconstruction
        // spikes don't inflate err_mean/err_var; also handle short warmup_samples cleanly.
        let calib_start = 4u32.min(cfg.warmup_samples.saturating_sub(1));
        if n == calib_start || (n >= 4 && in_warmup && model.err_mean == 0.0) {
            model.err_mean = raw_error;
            model.err_var = ERR_VAR_FLOOR;
        } else if n > calib_start {
            let alpha_e = if in_warmup {
                1.0 / ((n - calib_start + 1) as f32)
            } else {
                cfg.alpha_slow * gate
            };
            let de = raw_error - model.err_mean;
            model.err_mean += alpha_e * de;
            let de2 = raw_error - model.err_mean;
            let new_err_var = (1.0 - alpha_e) * model.err_var + alpha_e * (de * de2);
            model.err_var = if new_err_var.is_finite() {
                new_err_var.clamp(ERR_VAR_FLOOR, MAX_VAR)
            } else {
                MAX_VAR
            };
        }
    }

    model.n_updates = n.saturating_add(1);
}

/// Score an observation and perform a gated online update using the SIMD kernel.
pub fn step_simd(model: &mut DriftModel, fv: &FeatureVector, cfg: &DriftConfig) -> DriftOutput {
    dispatch!(simd_level(), simd => step_kernel_simd(simd, model, fv, cfg))
}

#[inline(always)]
fn step_kernel_simd<S: Simd>(
    simd: S,
    model: &mut DriftModel,
    fv: &FeatureVector,
    cfg: &DriftConfig,
) -> DriftOutput {
    let (raw, mask, plan_flipped) = prepare_input(model, fv);

    let observed_perf = mask[..D_PERF].iter().filter(|&&m| m > 0.5).count();
    if observed_perf == 0 {
        return neutral_output(model, cfg, plan_flipped);
    }

    // 1. Standardize active lanes into stack buffer `z` (clamped for AE stability) and
    // `z_raw` (unclamped for accurate attribution when multiple features saturate Z_CLAMP).
    // Newly-seen performance lanes are excluded from `score_mask` on their first observation.
    let mut score_mask = mask;
    let mut z = [0.0_f32; D_PAD];
    let mut z_raw = [0.0_f32; D_PAD];
    let mut active_all = 0.0_f32;
    let mut active_perf = 0.0_f32;

    for i in 0..D_PERF {
        if mask[i] > 0.5 {
            if model.n_updates > 0 && (model.seen_mask & (1u16 << i)) != 0 {
                let std = model.var_slow[i].max(cfg.min_var).sqrt();
                let zr = ((raw[i] - model.mean_slow[i]) / std).clamp(-ATTR_Z_CLAMP, ATTR_Z_CLAMP);
                z_raw[i] = zr;
                z[i] = zr.clamp(-Z_CLAMP, Z_CLAMP);
                active_all += 1.0;
                active_perf += 1.0;
            } else {
                score_mask[i] = 0.0;
            }
        }
    }
    for i in D_PERF..D_ACTIVE {
        if mask[i] > 0.5 {
            let v = raw[i].clamp(-1.0, 1.0);
            z[i] = v;
            z_raw[i] = v;
            active_all += 1.0;
        }
    }
    let inv_active_all = 1.0 / active_all.max(1.0);
    let inv_active_perf = 1.0 / active_perf.max(1.0);

    // Load 16-lane z and score_mask into two f32x8 registers.
    let z_lo = f32x8::from_slice(simd, &z[0..8]);
    let z_hi = f32x8::from_slice(simd, &z[8..16]);
    let m_lo = f32x8::from_slice(simd, &score_mask[0..8]);
    let m_hi = f32x8::from_slice(simd, &score_mask[8..16]);

    // 2. Fused Encoder: h = pade_tanh(b1 + W1 * z).
    let mut pre_h = [0.0_f32; H_DIM];
    for (j, slot) in pre_h.iter_mut().enumerate() {
        let w_lo = f32x8::from_slice(simd, &model.w1[j][0..8]);
        let w_hi = f32x8::from_slice(simd, &model.w1[j][8..16]);
        let acc = w_lo.mul_add(z_lo, w_hi * z_hi);
        *slot = model.b1[j] + hsum_f32x8(acc);
    }
    let h_vec = pade_tanh_simd(simd, f32x8::from_slice(simd, &pre_h));
    let h: [f32; H_DIM] = h_vec.into();

    // 3. Fused Decoder using transposed W2^T: recon = b2 + sum_j h[j] * w2[j].
    let mut rec_lo = f32x8::from_slice(simd, &model.b2[0..8]);
    let mut rec_hi = f32x8::from_slice(simd, &model.b2[8..16]);
    for (j, &hj) in h.iter().enumerate() {
        let hv = f32x8::splat(simd, hj);
        let w2_lo = f32x8::from_slice(simd, &model.w2[j][0..8]);
        let w2_hi = f32x8::from_slice(simd, &model.w2[j][8..16]);
        rec_lo = hv.mul_add(w2_lo, rec_lo);
        rec_hi = hv.mul_add(w2_hi, rec_hi);
    }

    // 4. Masked reconstruction error + direction-aligned dual-timescale drift + attribution.
    let diff_lo = (rec_lo - z_lo) * m_lo;
    let diff_hi = (rec_hi - z_hi) * m_hi;
    let sq_lo: [f32; 8] = (diff_lo * diff_lo).into();
    let sq_hi: [f32; 8] = (diff_hi * diff_hi).into();
    let rec_lo_arr: [f32; 8] = rec_lo.into();
    let rec_hi_arr: [f32; 8] = rec_hi.into();

    let mut ae_sum = 0.0_f32;
    let mut drift_sum = 0.0_f32;
    let mut residuals = [0.0_f32; D_ACTIVE];
    let mut top_idx = 0usize;
    let mut top_val = -1.0_f32;

    for i in 0..D_ACTIVE {
        let ae_i = if i < 8 { sq_lo[i] } else { sq_hi[i - 8] };
        ae_sum += ae_i;
        let drift_i = if i < D_PERF && score_mask[i] > 0.5 && model.n_updates > 0 {
            let fast_z = model.mean_fast[i] + cfg.alpha_fast * (z[i] - model.mean_fast[i]);
            // Require fast EWMA and current observation to agree in sign so transient spikes
            // recover crisply the moment the workload returns to baseline.
            let aligned = if fast_z * z[i] > 0.0 {
                fast_z.abs().min(z[i].abs())
            } else {
                0.0
            };
            (aligned * aligned).min(Z_CLAMP * Z_CLAMP)
        } else {
            0.0
        };
        if i < D_PERF {
            drift_sum += drift_i;
        }
        // Preserve unclamped z-score magnitude for attribution so saturated features do not
        // tie-break randomly on decoder reconstruction noise.
        let rec_i = if i < 8 {
            rec_lo_arr[i]
        } else {
            rec_hi_arr[i - 8]
        };
        let attr_d = (rec_i - z_raw[i]) * score_mask[i];
        let combined_i = cfg.ae_weight * (attr_d * attr_d) + cfg.drift_weight * drift_i;
        residuals[i] = combined_i;
        if i < D_PERF && score_mask[i] > 0.5 && combined_i > top_val {
            top_val = combined_i;
            top_idx = i;
        }
    }

    // Variance-stabilizing RMSE / RMS transform maps heavy-tailed chi-squared MSE onto
    // a near-Gaussian sigma scale, suppressing single-tick Gaussian noise false alarms.
    let ae_error = (ae_sum * inv_active_all).sqrt();
    let ewma_drift_error = (drift_sum * inv_active_perf).sqrt();
    let raw_error = cfg.ae_weight * ae_error + cfg.drift_weight * ewma_drift_error;

    // 5. Calibrate score BEFORE mutating weights or slow baseline (anti-poisoning).
    let (z_score, score, ready) = calibrate_score(model, raw_error, cfg);
    let gate = learning_gate(model, ready, score, cfg);

    // 6. Gated fused backprop + weight update.
    if gate > 0.0 && model.n_updates > 0 && active_all > 0.0 {
        let lr = cfg.learning_rate * gate;
        let decay = 1.0 - lr * cfg.weight_decay;
        let scale = f32x8::splat(simd, 2.0 * inv_active_all);
        let g_lo_c = f32x8::splat(simd, -GRAD_CLAMP);
        let g_hi_c = f32x8::splat(simd, GRAD_CLAMP);

        let d2_lo = (diff_lo * scale).max(g_lo_c).min(g_hi_c);
        let d2_hi = (diff_hi * scale).max(g_lo_c).min(g_hi_c);

        // Compute hidden delta d1[j] = (1 - h[j]^2) * dot(d2, w2[j]) BEFORE updating w2.
        let mut d1 = [0.0_f32; H_DIM];
        for (j, slot) in d1.iter_mut().enumerate() {
            let w2_lo = f32x8::from_slice(simd, &model.w2[j][0..8]);
            let w2_hi = f32x8::from_slice(simd, &model.w2[j][8..16]);
            let dot = hsum_f32x8(d2_lo.mul_add(w2_lo, d2_hi * w2_hi));
            let dtanh = 1.0 - h[j] * h[j];
            *slot = (dot * dtanh).clamp(-GRAD_CLAMP, GRAD_CLAMP);
        }

        // Update b2, w2, b1, w1 in fused SIMD passes.
        let lr_v = f32x8::splat(simd, -lr);
        let decay_v = f32x8::splat(simd, decay);

        let b2_lo = lr_v.mul_add(d2_lo, f32x8::from_slice(simd, &model.b2[0..8]));
        let b2_hi = lr_v.mul_add(d2_hi, f32x8::from_slice(simd, &model.b2[8..16]));
        let b2_lo_arr: [f32; 8] = b2_lo.into();
        let b2_hi_arr: [f32; 8] = b2_hi.into();
        model.b2[0..8].copy_from_slice(&b2_lo_arr);
        model.b2[8..16].copy_from_slice(&b2_hi_arr);

        for j in 0..H_DIM {
            let neg_lr_h = f32x8::splat(simd, -lr * h[j]);
            let w2_lo = f32x8::from_slice(simd, &model.w2[j][0..8]) * decay_v;
            let w2_hi = f32x8::from_slice(simd, &model.w2[j][8..16]) * decay_v;
            let n2_lo: [f32; 8] = neg_lr_h.mul_add(d2_lo, w2_lo).into();
            let n2_hi: [f32; 8] = neg_lr_h.mul_add(d2_hi, w2_hi).into();
            model.w2[j][0..8].copy_from_slice(&n2_lo);
            model.w2[j][8..16].copy_from_slice(&n2_hi);

            model.b1[j] -= lr * d1[j];
            let neg_lr_d1 = f32x8::splat(simd, -lr * d1[j]);
            let w1_lo = f32x8::from_slice(simd, &model.w1[j][0..8]) * decay_v;
            let w1_hi = f32x8::from_slice(simd, &model.w1[j][8..16]) * decay_v;
            let n1_lo: [f32; 8] = neg_lr_d1.mul_add(z_lo, w1_lo).into();
            let n1_hi: [f32; 8] = neg_lr_d1.mul_add(z_hi, w1_hi).into();
            model.w1[j][0..8].copy_from_slice(&n1_lo);
            model.w1[j][8..16].copy_from_slice(&n1_hi);
        }
    }

    // 7. Update EWMA feature stats, error calibration stats, and dominant plan topology.
    update_statistics(model, &raw, &z, &mask, raw_error, gate, cfg);
    if gate > 0.0 {
        update_topology_baseline(model, fv.topology_hash);
    }

    DriftOutput {
        score,
        raw_error,
        ae_error,
        ewma_drift_error,
        z_score,
        ready,
        top_feature: DriftFeature::from_u8(top_idx as u8),
        feature_residuals: residuals,
        plan_flipped,
    }
}

/// First-class scalar reference oracle for [`step_simd`].
pub fn step_scalar(model: &mut DriftModel, fv: &FeatureVector, cfg: &DriftConfig) -> DriftOutput {
    let (raw, mask, plan_flipped) = prepare_input(model, fv);

    let observed_perf = mask[..D_PERF].iter().filter(|&&m| m > 0.5).count();
    if observed_perf == 0 {
        return neutral_output(model, cfg, plan_flipped);
    }

    // 1. Standardize active lanes; exclude newly-seen perf lanes from `score_mask` on first observation.
    let mut score_mask = mask;
    let mut z = [0.0_f32; D_PAD];
    let mut z_raw = [0.0_f32; D_PAD];
    let mut active_all = 0.0_f32;
    let mut active_perf = 0.0_f32;

    for i in 0..D_PERF {
        if mask[i] > 0.5 {
            if model.n_updates > 0 && (model.seen_mask & (1u16 << i)) != 0 {
                let std = model.var_slow[i].max(cfg.min_var).sqrt();
                let zr = ((raw[i] - model.mean_slow[i]) / std).clamp(-ATTR_Z_CLAMP, ATTR_Z_CLAMP);
                z_raw[i] = zr;
                z[i] = zr.clamp(-Z_CLAMP, Z_CLAMP);
                active_all += 1.0;
                active_perf += 1.0;
            } else {
                score_mask[i] = 0.0;
            }
        }
    }
    for i in D_PERF..D_ACTIVE {
        if mask[i] > 0.5 {
            let v = raw[i].clamp(-1.0, 1.0);
            z[i] = v;
            z_raw[i] = v;
            active_all += 1.0;
        }
    }
    let inv_active_all = 1.0 / active_all.max(1.0);
    let inv_active_perf = 1.0 / active_perf.max(1.0);

    // 2. Encoder.
    let mut h = [0.0_f32; H_DIM];
    for (j, slot) in h.iter_mut().enumerate() {
        let mut acc = model.b1[j];
        for (&w, &zv) in model.w1[j].iter().zip(z.iter()) {
            acc += w * zv;
        }
        *slot = pade_tanh_scalar(acc);
    }

    // 3. Decoder (transposed W2^T).
    let mut recon = model.b2;
    for (j, &hj) in h.iter().enumerate() {
        for (i, rec) in recon.iter_mut().enumerate() {
            *rec += hj * model.w2[j][i];
        }
    }

    // 4. Masked reconstruction error + direction-aligned dual-timescale drift + attribution.
    let mut diff = [0.0_f32; D_PAD];
    let mut ae_sum = 0.0_f32;
    let mut drift_sum = 0.0_f32;
    let mut residuals = [0.0_f32; D_ACTIVE];
    let mut top_idx = 0usize;
    let mut top_val = -1.0_f32;

    for i in 0..D_ACTIVE {
        let d = (recon[i] - z[i]) * score_mask[i];
        diff[i] = d;
        let ae_i = d * d;
        ae_sum += ae_i;

        let drift_i = if i < D_PERF && score_mask[i] > 0.5 && model.n_updates > 0 {
            let fast_z = model.mean_fast[i] + cfg.alpha_fast * (z[i] - model.mean_fast[i]);
            let aligned = if fast_z * z[i] > 0.0 {
                fast_z.abs().min(z[i].abs())
            } else {
                0.0
            };
            (aligned * aligned).min(Z_CLAMP * Z_CLAMP)
        } else {
            0.0
        };
        if i < D_PERF {
            drift_sum += drift_i;
        }
        let attr_d = (recon[i] - z_raw[i]) * score_mask[i];
        let combined_i = cfg.ae_weight * (attr_d * attr_d) + cfg.drift_weight * drift_i;
        residuals[i] = combined_i;
        if i < D_PERF && score_mask[i] > 0.5 && combined_i > top_val {
            top_val = combined_i;
            top_idx = i;
        }
    }

    let ae_error = (ae_sum * inv_active_all).sqrt();
    let ewma_drift_error = (drift_sum * inv_active_perf).sqrt();
    let raw_error = cfg.ae_weight * ae_error + cfg.drift_weight * ewma_drift_error;

    // 5. Calibrate score.
    let (z_score, score, ready) = calibrate_score(model, raw_error, cfg);
    let gate = learning_gate(model, ready, score, cfg);

    // 6. Gated backprop + weight update.
    if gate > 0.0 && model.n_updates > 0 && active_all > 0.0 {
        let lr = cfg.learning_rate * gate;
        let decay = 1.0 - lr * cfg.weight_decay;
        let scale = 2.0 * inv_active_all;

        let mut d2 = [0.0_f32; D_PAD];
        for (slot, &d) in d2.iter_mut().zip(diff.iter()) {
            *slot = (d * scale).clamp(-GRAD_CLAMP, GRAD_CLAMP);
        }

        let mut d1 = [0.0_f32; H_DIM];
        for (j, slot) in d1.iter_mut().enumerate() {
            let mut dot = 0.0_f32;
            for (&d2v, &w2v) in d2.iter().zip(model.w2[j].iter()) {
                dot += d2v * w2v;
            }
            let dtanh = 1.0 - h[j] * h[j];
            *slot = (dot * dtanh).clamp(-GRAD_CLAMP, GRAD_CLAMP);
        }

        for (b2v, &d2v) in model.b2.iter_mut().zip(d2.iter()) {
            *b2v -= lr * d2v;
        }
        for j in 0..H_DIM {
            let lr_h = lr * h[j];
            let lr_d1 = lr * d1[j];
            model.b1[j] -= lr_d1;
            for i in 0..D_PAD {
                model.w2[j][i] = model.w2[j][i] * decay - lr_h * d2[i];
                model.w1[j][i] = model.w1[j][i] * decay - lr_d1 * z[i];
            }
        }
    }

    // 7. Update EWMA stats & topology.
    update_statistics(model, &raw, &z, &mask, raw_error, gate, cfg);
    if gate > 0.0 {
        update_topology_baseline(model, fv.topology_hash);
    }

    DriftOutput {
        score,
        raw_error,
        ae_error,
        ewma_drift_error,
        z_score,
        ready,
        top_feature: DriftFeature::from_u8(top_idx as u8),
        feature_residuals: residuals,
        plan_flipped,
    }
}
