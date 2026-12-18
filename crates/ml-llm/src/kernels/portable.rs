//! Scalar reference kernels for quantized dot products, RMSNorm, and SwiGLU.
//!
//! Serves both as the universal fallback on targets without SIMD extensions
//! and as the numerical reference oracle for differential SIMD tests.

use crate::quant::{BlockQ4_0, BlockQ8_0, f16_to_f32};

/// Scalar reference `Q4_0 × Q8_0` dot product.
pub fn dot_q4_0_q8_0(a: &[BlockQ4_0], b: &[BlockQ8_0]) -> f32 {
    let mut acc = 0.0f32;
    for (qa, qb) in a.iter().zip(b.iter()) {
        let scale = f16_to_f32(qa.d) * f16_to_f32(qb.d);
        let mut sum_i = 0i32;
        for j in 0..16 {
            let byte = qa.qs[j];
            let q0 = (byte & 0x0F) as i32 - 8;
            let q1 = (byte >> 4) as i32 - 8;
            sum_i += q0 * (qb.qs[j] as i32) + q1 * (qb.qs[j + 16] as i32);
        }
        acc += scale * (sum_i as f32);
    }
    acc
}

/// Scalar reference `Q8_0 × Q8_0` dot product.
pub fn dot_q8_0_q8_0(a: &[BlockQ8_0], b: &[BlockQ8_0]) -> f32 {
    let mut acc = 0.0f32;
    for (qa, qb) in a.iter().zip(b.iter()) {
        let scale = f16_to_f32(qa.d) * f16_to_f32(qb.d);
        let mut sum_i = 0i32;
        for j in 0..32 {
            sum_i += (qa.qs[j] as i32) * (qb.qs[j] as i32);
        }
        acc += scale * (sum_i as f32);
    }
    acc
}

/// Scalar RMSNorm: `out[i] = x[i] * weight[i] / sqrt(mean(x^2) + eps)`.
pub fn rmsnorm(out: &mut [f32], x: &[f32], weight: &[f32], eps: f32) {
    if x.is_empty() {
        return;
    }
    debug_assert_eq!(out.len(), x.len());
    debug_assert_eq!(out.len(), weight.len());
    let n = x.len() as f32;
    let mut ss = 0.0f32;
    for &v in x {
        ss += v * v;
    }
    let inv_rms = 1.0 / (ss / n + eps).sqrt();
    for ((o, &xi), &wi) in out.iter_mut().zip(x.iter()).zip(weight.iter()) {
        *o = xi * inv_rms * wi;
    }
}

/// Scalar fused SwiGLU elementwise activation: `gate[i] = silu(gate[i]) * up[i]`.
pub fn swiglu_silu_mul(gate: &mut [f32], up: &[f32]) {
    debug_assert_eq!(gate.len(), up.len());
    for (g, &u) in gate.iter_mut().zip(up.iter()) {
        let x = *g;
        let silu = x / (1.0 + (-x).exp());
        *g = silu * u;
    }
}
