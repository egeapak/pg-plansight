//! Safe, branchless 8-wide SIMD evaluator for [`ObliviousGbdtModel`] using `fearless_simd`.
//!
//! Contains **zero `unsafe`** code and performs **zero heap allocations**.

use std::sync::OnceLock;

use fearless_simd::{Level, Select, Simd, SimdBase, dispatch, f32x8, u32x8};

use super::features::NUM_FEATURES;
use super::model::{NUM_LEAVES, ObliviousGbdtModel, TREE_DEPTH};

static SIMD_LEVEL: OnceLock<Level> = OnceLock::new();

#[inline]
fn simd_level() -> Level {
    *SIMD_LEVEL.get_or_init(Level::new)
}

#[inline(always)]
fn hsum_f32x8<S: Simd>(v: f32x8<S>) -> f32 {
    let arr: [f32; 8] = v.into();
    (arr[0] + arr[1]) + (arr[2] + arr[3]) + (arr[4] + arr[5]) + (arr[6] + arr[7])
}

/// Evaluate `model` on `features` using an 8-wide branchless SIMD kernel.
pub fn eval_simd(model: &ObliviousGbdtModel, features: &[f32; NUM_FEATURES]) -> f32 {
    dispatch!(simd_level(), simd => eval_kernel_simd(simd, model, features))
}

#[inline(always)]
fn eval_kernel_simd<S: Simd>(
    simd: S,
    model: &ObliviousGbdtModel,
    features: &[f32; NUM_FEATURES],
) -> f32 {
    let mut acc = f32x8::splat(simd, 0.0);
    let zeros = u32x8::splat(simd, 0);
    let ones = u32x8::splat(simd, 1);
    const FEAT_MASK: usize = NUM_FEATURES - 1;
    const LEAF_MASK: usize = NUM_LEAVES - 1;

    for block in &model.blocks {
        let mut leaf_idx = zeros;

        for depth in 0..TREE_DEPTH {
            let fi = &block.feat_idx[depth];
            let gathered = [
                features[(fi[0] as usize) & FEAT_MASK],
                features[(fi[1] as usize) & FEAT_MASK],
                features[(fi[2] as usize) & FEAT_MASK],
                features[(fi[3] as usize) & FEAT_MASK],
                features[(fi[4] as usize) & FEAT_MASK],
                features[(fi[5] as usize) & FEAT_MASK],
                features[(fi[6] as usize) & FEAT_MASK],
                features[(fi[7] as usize) & FEAT_MASK],
            ];
            let xv = f32x8::from_slice(simd, &gathered);
            let tv = f32x8::from_slice(simd, &block.thresholds[depth]);
            let cmp = xv.simd_ge(tv);
            let bit = cmp.select(ones, zeros);
            leaf_idx = (leaf_idx + leaf_idx) + bit;
        }

        let idx: [u32; 8] = leaf_idx.into();
        let leaves = [
            block.leaf_values[(idx[0] as usize) & LEAF_MASK][0],
            block.leaf_values[(idx[1] as usize) & LEAF_MASK][1],
            block.leaf_values[(idx[2] as usize) & LEAF_MASK][2],
            block.leaf_values[(idx[3] as usize) & LEAF_MASK][3],
            block.leaf_values[(idx[4] as usize) & LEAF_MASK][4],
            block.leaf_values[(idx[5] as usize) & LEAF_MASK][5],
            block.leaf_values[(idx[6] as usize) & LEAF_MASK][6],
            block.leaf_values[(idx[7] as usize) & LEAF_MASK][7],
        ];
        acc += f32x8::from_slice(simd, &leaves);
    }

    model.bias + hsum_f32x8(acc)
}
