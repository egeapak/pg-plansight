//! Runtime-dispatched SIMD kernel table (`AVX2+FMA` on x86_64, `NEON` on
//! aarch64, portable scalar fallback everywhere else).

pub mod aarch64;
pub mod portable;
pub mod x86;

use crate::quant::{BlockQ4_0, BlockQ8_0, QK4_0, QK8_0};
use std::sync::OnceLock;

/// Function-pointer dispatch table resolved once per process.
#[derive(Debug, Clone, Copy)]
pub struct KernelTable {
    pub name: &'static str,
    pub dot_q4_0_q8_0: fn(&[BlockQ4_0], &[BlockQ8_0]) -> f32,
    pub dot_q8_0_q8_0: fn(&[BlockQ8_0], &[BlockQ8_0]) -> f32,
    pub rmsnorm: fn(&mut [f32], &[f32], &[f32], f32),
    pub swiglu_silu_mul: fn(&mut [f32], &[f32]),
}

static PORTABLE_KERNELS: KernelTable = KernelTable {
    name: "portable-scalar",
    dot_q4_0_q8_0: portable::dot_q4_0_q8_0,
    dot_q8_0_q8_0: portable::dot_q8_0_q8_0,
    rmsnorm: portable::rmsnorm,
    swiglu_silu_mul: portable::swiglu_silu_mul,
};

static ACTIVE_KERNELS: OnceLock<KernelTable> = OnceLock::new();

/// Return the portable scalar kernel table (always available as an oracle).
#[inline]
pub fn portable_kernels() -> &'static KernelTable {
    &PORTABLE_KERNELS
}

/// Resolve and cache the fastest supported kernel table for the current CPU.
#[inline]
pub fn active_kernels() -> &'static KernelTable {
    ACTIVE_KERNELS.get_or_init(detect_kernels)
}

fn detect_kernels() -> KernelTable {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            return KernelTable {
                name: "x86_64-avx2-fma",
                dot_q4_0_q8_0: x86::dot_q4_0_q8_0_dispatch,
                dot_q8_0_q8_0: x86::dot_q8_0_q8_0_dispatch,
                rmsnorm: portable::rmsnorm,
                swiglu_silu_mul: portable::swiglu_silu_mul,
            };
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("neon") {
            return KernelTable {
                name: "aarch64-neon",
                dot_q4_0_q8_0: aarch64::dot_q4_0_q8_0_dispatch,
                dot_q8_0_q8_0: aarch64::dot_q8_0_q8_0_dispatch,
                rmsnorm: portable::rmsnorm,
                swiglu_silu_mul: portable::swiglu_silu_mul,
            };
        }
    }

    PORTABLE_KERNELS
}

/// Compute `out = W * x` where `W` is `[rows, cols]` in `Q4_0` and `x` is
/// `[cols]` quantized in `Q8_0`.
pub fn matvec_q4_0(
    kernels: &KernelTable,
    out: &mut [f32],
    weights: &[BlockQ4_0],
    x_q8: &[BlockQ8_0],
    rows: usize,
    cols: usize,
) {
    assert_eq!(cols % QK4_0, 0);
    let blocks_per_row = cols / QK4_0;
    assert_eq!(out.len(), rows);
    assert_eq!(x_q8.len(), blocks_per_row);
    assert_eq!(weights.len(), rows * blocks_per_row);

    let dot = kernels.dot_q4_0_q8_0;

    #[cfg(feature = "parallel")]
    if rows >= 256 {
        use rayon::prelude::*;
        out.par_iter_mut().enumerate().for_each(|(r, o)| {
            let row = &weights[r * blocks_per_row..(r + 1) * blocks_per_row];
            *o = dot(row, x_q8);
        });
        return;
    }

    for (r, o) in out.iter_mut().enumerate() {
        let row = &weights[r * blocks_per_row..(r + 1) * blocks_per_row];
        *o = dot(row, x_q8);
    }
}

/// Compute `out = W * x` where `W` is `[rows, cols]` in `Q8_0` and `x` is
/// `[cols]` quantized in `Q8_0`.
pub fn matvec_q8_0(
    kernels: &KernelTable,
    out: &mut [f32],
    weights: &[BlockQ8_0],
    x_q8: &[BlockQ8_0],
    rows: usize,
    cols: usize,
) {
    assert_eq!(cols % QK8_0, 0);
    let blocks_per_row = cols / QK8_0;
    assert_eq!(out.len(), rows);
    assert_eq!(x_q8.len(), blocks_per_row);
    assert_eq!(weights.len(), rows * blocks_per_row);

    let dot = kernels.dot_q8_0_q8_0;

    #[cfg(feature = "parallel")]
    if rows >= 256 {
        use rayon::prelude::*;
        out.par_iter_mut().enumerate().for_each(|(r, o)| {
            let row = &weights[r * blocks_per_row..(r + 1) * blocks_per_row];
            *o = dot(row, x_q8);
        });
        return;
    }

    for (r, o) in out.iter_mut().enumerate() {
        let row = &weights[r * blocks_per_row..(r + 1) * blocks_per_row];
        *o = dot(row, x_q8);
    }
}
