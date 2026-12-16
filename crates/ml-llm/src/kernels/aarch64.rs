//! AArch64 NEON fused quantized dot-product kernels.

#![cfg(target_arch = "aarch64")]

use crate::quant::{BlockQ4_0, BlockQ8_0, f16_to_f32};
use std::arch::aarch64::*;

/// NEON fused `Q4_0 × Q8_0` dot product.
///
/// # Safety
/// Caller must ensure NEON is available on the current CPU.
#[target_feature(enable = "neon")]
pub unsafe fn dot_q4_0_q8_0_neon(a: &[BlockQ4_0], b: &[BlockQ8_0]) -> f32 {
    let low_mask = vdupq_n_u8(0x0F);
    let eight = vdupq_n_s8(8);
    let mut acc = 0.0f32;

    for (qa, qb) in a.iter().zip(b.iter()) {
        let scale = f16_to_f32(qa.d) * f16_to_f32(qb.d);
        // SAFETY: `qa.qs` has 16 bytes and `qb.qs` has 32 bytes.
        let sum_i = unsafe {
            let raw = vld1q_u8(qa.qs.as_ptr());
            let q_lo = vsubq_s8(vreinterpretq_s8_u8(vandq_u8(raw, low_mask)), eight);
            let q_hi = vsubq_s8(vreinterpretq_s8_u8(vshrq_n_u8(raw, 4)), eight);

            let y_lo = vld1q_s8(qb.qs.as_ptr());
            let y_hi = vld1q_s8(qb.qs.as_ptr().add(16));

            let p0 = vmull_s8(vget_low_s8(q_lo), vget_low_s8(y_lo));
            let p1 = vmlal_s8(p0, vget_high_s8(q_lo), vget_high_s8(y_lo));
            let p2 = vmull_s8(vget_low_s8(q_hi), vget_low_s8(y_hi));
            let p3 = vmlal_s8(p2, vget_high_s8(q_hi), vget_high_s8(y_hi));

            let sum32 = vaddq_s32(vpaddlq_s16(p1), vpaddlq_s16(p3));
            vaddvq_s32(sum32)
        };
        acc += scale * (sum_i as f32);
    }

    acc
}

/// NEON fused `Q8_0 × Q8_0` dot product.
///
/// Widens each `vmull_s8` product directly to `i32` via `vpaddlq_s16` /
/// `vpadalq_s16` before summing so paired `i8::MIN * i8::MIN` (`16384`) lanes
/// never overflow `i16`.
///
/// # Safety
/// Caller must ensure NEON is available on the current CPU.
#[target_feature(enable = "neon")]
pub unsafe fn dot_q8_0_q8_0_neon(a: &[BlockQ8_0], b: &[BlockQ8_0]) -> f32 {
    let mut acc = 0.0f32;

    for (qa, qb) in a.iter().zip(b.iter()) {
        let scale = f16_to_f32(qa.d) * f16_to_f32(qb.d);
        // SAFETY: `qa.qs` and `qb.qs` each have 32 bytes.
        let sum_i = unsafe {
            let a_lo = vld1q_s8(qa.qs.as_ptr());
            let a_hi = vld1q_s8(qa.qs.as_ptr().add(16));
            let b_lo = vld1q_s8(qb.qs.as_ptr());
            let b_hi = vld1q_s8(qb.qs.as_ptr().add(16));

            let p0 = vmull_s8(vget_low_s8(a_lo), vget_low_s8(b_lo));
            let p1 = vmull_s8(vget_high_s8(a_lo), vget_high_s8(b_lo));
            let p2 = vmull_s8(vget_low_s8(a_hi), vget_low_s8(b_hi));
            let p3 = vmull_s8(vget_high_s8(a_hi), vget_high_s8(b_hi));

            let mut sum32 = vpaddlq_s16(p0);
            sum32 = vpadalq_s16(sum32, p1);
            sum32 = vpadalq_s16(sum32, p2);
            sum32 = vpadalq_s16(sum32, p3);
            vaddvq_s32(sum32)
        };
        acc += scale * (sum_i as f32);
    }

    acc
}

pub(super) fn dot_q4_0_q8_0_dispatch(a: &[BlockQ4_0], b: &[BlockQ8_0]) -> f32 {
    // SAFETY: Installed only when NEON is detected at runtime.
    unsafe { dot_q4_0_q8_0_neon(a, b) }
}

pub(super) fn dot_q8_0_q8_0_dispatch(a: &[BlockQ8_0], b: &[BlockQ8_0]) -> f32 {
    // SAFETY: Installed only when NEON is detected at runtime.
    unsafe { dot_q8_0_q8_0_neon(a, b) }
}
