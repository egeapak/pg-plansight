//! x86_64 AVX2 + FMA fused quantized dot-product kernels.
//!
//! Uses `_mm256_maddubs_epi16` + `_mm256_madd_epi16` + `_mm256_fmadd_ps` for
//! exact, overflow-free `Q4_0 × Q8_0` accumulation with 2-block unrolling to
//! hide FMA latency.

#![cfg(target_arch = "x86_64")]

use crate::quant::{BlockQ4_0, BlockQ8_0, f16_to_f32};
use std::arch::x86_64::*;

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn hsum256_ps(v: __m256) -> f32 {
    let hi = _mm256_extractf128_ps(v, 1);
    let lo = _mm256_castps256_ps128(v);
    let sum128 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(sum128);
    let sums = _mm_add_ps(sum128, shuf);
    let shuf2 = _mm_movehl_ps(shuf, sums);
    let total = _mm_add_ss(sums, shuf2);
    _mm_cvtss_f32(total)
}

/// AVX2 + FMA fused `Q4_0 × Q8_0` dot product.
///
/// # Safety
/// Caller must ensure the current CPU supports `avx2` and `fma`.
#[target_feature(enable = "avx2,fma")]
pub unsafe fn dot_q4_0_q8_0_avx2(a: &[BlockQ4_0], b: &[BlockQ8_0]) -> f32 {
    let n = a.len().min(b.len());

    let low_mask = _mm_set1_epi8(0x0F);
    let eights = _mm256_set1_epi8(8);
    let ones_16 = _mm256_set1_epi16(1);

    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();

    let mut i = 0usize;
    while i + 2 <= n {
        // Block 0
        // SAFETY: `i + 2 <= n` guarantees `a[i]`, `b[i]`, `a[i + 1]`, `b[i + 1]`
        // are in bounds; unaligned loads are valid for arbitrary slice alignment.
        unsafe {
            let qa0 = a.get_unchecked(i);
            let qb0 = b.get_unchecked(i);
            let scale0 = f16_to_f32(qa0.d) * f16_to_f32(qb0.d);

            let raw0 = _mm_loadu_si128(qa0.qs.as_ptr().cast::<__m128i>());
            let lo0 = _mm_and_si128(raw0, low_mask);
            let hi0 = _mm_and_si128(_mm_srli_epi16(raw0, 4), low_mask);
            let q4_0 = _mm256_set_m128i(hi0, lo0);
            let q8_0 = _mm256_loadu_si256(qb0.qs.as_ptr().cast::<__m256i>());

            let prod_u0 = _mm256_maddubs_epi16(q4_0, q8_0);
            let prod_80 = _mm256_maddubs_epi16(eights, q8_0);
            let diff0 = _mm256_sub_epi16(prod_u0, prod_80);
            let sum32_0 = _mm256_madd_epi16(diff0, ones_16);
            acc0 = _mm256_fmadd_ps(_mm256_set1_ps(scale0), _mm256_cvtepi32_ps(sum32_0), acc0);

            // Block 1
            let qa1 = a.get_unchecked(i + 1);
            let qb1 = b.get_unchecked(i + 1);
            let scale1 = f16_to_f32(qa1.d) * f16_to_f32(qb1.d);

            let raw1 = _mm_loadu_si128(qa1.qs.as_ptr().cast::<__m128i>());
            let lo1 = _mm_and_si128(raw1, low_mask);
            let hi1 = _mm_and_si128(_mm_srli_epi16(raw1, 4), low_mask);
            let q4_1 = _mm256_set_m128i(hi1, lo1);
            let q8_1 = _mm256_loadu_si256(qb1.qs.as_ptr().cast::<__m256i>());

            let prod_u1 = _mm256_maddubs_epi16(q4_1, q8_1);
            let prod_81 = _mm256_maddubs_epi16(eights, q8_1);
            let diff1 = _mm256_sub_epi16(prod_u1, prod_81);
            let sum32_1 = _mm256_madd_epi16(diff1, ones_16);
            acc1 = _mm256_fmadd_ps(_mm256_set1_ps(scale1), _mm256_cvtepi32_ps(sum32_1), acc1);
        }
        i += 2;
    }

    if i < n {
        // SAFETY: `i < n` guarantees `a[i]` and `b[i]` are in bounds.
        unsafe {
            let qa = a.get_unchecked(i);
            let qb = b.get_unchecked(i);
            let scale = f16_to_f32(qa.d) * f16_to_f32(qb.d);

            let raw = _mm_loadu_si128(qa.qs.as_ptr().cast::<__m128i>());
            let lo = _mm_and_si128(raw, low_mask);
            let hi = _mm_and_si128(_mm_srli_epi16(raw, 4), low_mask);
            let q4 = _mm256_set_m128i(hi, lo);
            let q8 = _mm256_loadu_si256(qb.qs.as_ptr().cast::<__m256i>());

            let prod_u = _mm256_maddubs_epi16(q4, q8);
            let prod_8 = _mm256_maddubs_epi16(eights, q8);
            let diff = _mm256_sub_epi16(prod_u, prod_8);
            let sum32 = _mm256_madd_epi16(diff, ones_16);
            acc0 = _mm256_fmadd_ps(_mm256_set1_ps(scale), _mm256_cvtepi32_ps(sum32), acc0);
        }
    }

    // SAFETY: AVX2 is active on this function.
    unsafe { hsum256_ps(_mm256_add_ps(acc0, acc1)) }
}

/// AVX2 + FMA fused `Q8_0 × Q8_0` dot product.
///
/// Sign-extends 16-byte halves to `i16` before `_mm256_madd_epi16` so even
/// extremal `i8::MIN * i8::MIN` inputs never saturate.
///
/// # Safety
/// Caller must ensure the current CPU supports `avx2` and `fma`.
#[target_feature(enable = "avx2,fma")]
pub unsafe fn dot_q8_0_q8_0_avx2(a: &[BlockQ8_0], b: &[BlockQ8_0]) -> f32 {
    let mut acc = _mm256_setzero_ps();

    for (qa, qb) in a.iter().zip(b.iter()) {
        let scale = f16_to_f32(qa.d) * f16_to_f32(qb.d);
        // SAFETY: `qa.qs` and `qb.qs` are 32-byte arrays; both 16-byte halves
        // are valid for unaligned `_mm_loadu_si128`.
        unsafe {
            let a_ptr = qa.qs.as_ptr();
            let b_ptr = qb.qs.as_ptr();

            let a_lo = _mm256_cvtepi8_epi16(_mm_loadu_si128(a_ptr.cast::<__m128i>()));
            let b_lo = _mm256_cvtepi8_epi16(_mm_loadu_si128(b_ptr.cast::<__m128i>()));
            let prod_lo = _mm256_madd_epi16(a_lo, b_lo);

            let a_hi = _mm256_cvtepi8_epi16(_mm_loadu_si128(a_ptr.add(16).cast::<__m128i>()));
            let b_hi = _mm256_cvtepi8_epi16(_mm_loadu_si128(b_ptr.add(16).cast::<__m128i>()));
            let prod_hi = _mm256_madd_epi16(a_hi, b_hi);

            let sum32 = _mm256_add_epi32(prod_lo, prod_hi);
            acc = _mm256_fmadd_ps(_mm256_set1_ps(scale), _mm256_cvtepi32_ps(sum32), acc);
        }
    }

    // SAFETY: AVX2 is active on this function.
    unsafe { hsum256_ps(acc) }
}

/// Safe entry point stored in [`super::KernelTable`] only after runtime
/// `is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")`.
pub(super) fn dot_q4_0_q8_0_dispatch(a: &[BlockQ4_0], b: &[BlockQ8_0]) -> f32 {
    // SAFETY: This function pointer is only installed when AVX2+FMA are detected.
    unsafe { dot_q4_0_q8_0_avx2(a, b) }
}

/// Safe entry point stored in [`super::KernelTable`] only after runtime
/// `is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")`.
pub(super) fn dot_q8_0_q8_0_dispatch(a: &[BlockQ8_0], b: &[BlockQ8_0]) -> f32 {
    // SAFETY: This function pointer is only installed when AVX2+FMA are detected.
    unsafe { dot_q8_0_q8_0_avx2(a, b) }
}
