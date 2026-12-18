//! Block quantization primitives (`Q4_0`, `Q8_0`) and exact IEEE-754 binary16
//! conversion routines.
//!
//! Memory layout matches GGML/llama.cpp split-nibble conventions so SIMD
//! kernels can unpack 32 values with minimal shuffle overhead:
//! - [`BlockQ4_0`] (18 bytes): `d` (`f16` scale) + `qs[16]` where low nibbles
//!   `qs[j] & 0x0F` hold elements `0..16` and high nibbles `qs[j] >> 4` hold
//!   elements `16..32`. Each 4-bit unsigned nibble `q` represents signed `q - 8`
//!   in `[-8, 7]`.
//! - [`BlockQ8_0`] (34 bytes): `d` (`f16` scale) + `qs[32]` (`i8` in `[-127, 127]`).

/// Number of weights per `Q4_0` quantization block.
pub const QK4_0: usize = 32;

/// Number of weights/activations per `Q8_0` quantization block.
pub const QK8_0: usize = 32;

/// 4-bit symmetric block quantization (32 values in 18 bytes = 4.5 bits/weight).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockQ4_0 {
    /// IEEE-754 binary16 scale factor.
    pub d: u16,
    /// Packed 4-bit unsigned nibbles (`q_signed = q_unsigned - 8`).
    /// Low nibbles store indices `0..16`, high nibbles store indices `16..32`.
    pub qs: [u8; 16],
}

/// 8-bit symmetric block quantization (32 values in 34 bytes = 8.5 bits/value).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockQ8_0 {
    /// IEEE-754 binary16 scale factor.
    pub d: u16,
    /// Signed 8-bit quantized values (`[-127, 127]`).
    pub qs: [i8; 32],
}

const _: () = assert!(std::mem::size_of::<BlockQ4_0>() == 18);
const _: () = assert!(std::mem::size_of::<BlockQ8_0>() == 34);

/// Convert an IEEE-754 binary16 (`f16`) bit pattern to `f32`.
///
/// Handles zero, subnormals, normals, infinities, and NaNs accurately.
#[inline]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = (bits >> 10) & 0x1F;
    let frac = (bits & 0x03FF) as u32;

    if exp == 0 {
        if frac == 0 {
            return f32::from_bits(sign);
        }
        // Subnormal binary16: (-1)^sign * 2^-14 * (frac / 2^10) = frac * 2^-24.
        let mut mant = frac;
        let mut e: u32 = 127 - 14;
        while (mant & 0x0400) == 0 {
            mant <<= 1;
            e -= 1;
        }
        mant &= 0x03FF;
        return f32::from_bits(sign | (e << 23) | (mant << 13));
    }

    if exp == 31 {
        // Infinity or NaN.
        let f32_frac = if frac == 0 {
            0
        } else {
            (frac << 13) | 0x0040_0000 // quiet NaN payload
        };
        return f32::from_bits(sign | 0x7F80_0000 | f32_frac);
    }

    let f32_exp = ((exp as u32) + (127 - 15)) << 23;
    let f32_frac = frac << 13;
    f32::from_bits(sign | f32_exp | f32_frac)
}

/// Convert an `f32` to IEEE-754 binary16 (`f16`) using round-to-nearest-even.
#[inline]
pub fn f32_to_f16(val: f32) -> u16 {
    let bits = val.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let frac = bits & 0x007F_FFFF;

    // NaN or Infinity.
    if exp == 0xFF {
        if frac == 0 {
            return sign | 0x7C00;
        }
        let payload = ((frac >> 13) as u16).max(1);
        return sign | 0x7E00 | (payload & 0x03FF);
    }

    let unbiased = exp - 127;

    // Overflow to infinity (max finite f16 is 65504, unbiased exp 15).
    if unbiased > 15 {
        return sign | 0x7C00;
    }

    // Subnormal or underflow to zero.
    if unbiased < -14 {
        if unbiased < -25 {
            return sign;
        }
        // Implicit leading 1 bit in mantissa.
        let mant = frac | 0x0080_0000;
        let shift = (-14 - unbiased) as u32 + 13;
        let half = 1u32 << (shift - 1);
        let mask = (1u32 << shift) - 1;
        let rem = mant & mask;
        let mut rounded = mant >> shift;
        if rem > half || (rem == half && (rounded & 1) != 0) {
            rounded += 1;
        }
        return sign | (rounded as u16);
    }

    // Normal binary16 with round-to-nearest-even.
    let f16_exp = (unbiased + 15) as u32;
    let rem = frac & 0x1FFF;
    let mut f16_frac = frac >> 13;
    if rem > 0x1000 || (rem == 0x1000 && (f16_frac & 1) != 0) {
        f16_frac += 1;
        if f16_frac == 0x0400 {
            let next_exp = f16_exp + 1;
            if next_exp >= 31 {
                return sign | 0x7C00;
            }
            return sign | ((next_exp as u16) << 10);
        }
    }

    sign | ((f16_exp as u16) << 10) | (f16_frac as u16)
}

/// Quantize a contiguous slice of `f32` values into `Q8_0` blocks.
///
/// # Panics
/// Panics if `src.len()` is not a multiple of [`QK8_0`] (32) or if
/// `dst.len() != src.len() / QK8_0`.
pub fn quantize_row_q8_0(src: &[f32], dst: &mut [BlockQ8_0]) {
    assert_eq!(
        src.len() % QK8_0,
        0,
        "quantize_row_q8_0 input length must be a multiple of {QK8_0}"
    );
    assert_eq!(
        dst.len(),
        src.len() / QK8_0,
        "quantize_row_q8_0 output block count mismatch"
    );

    for (chunk, out_block) in src.as_chunks::<QK8_0>().0.iter().zip(dst.iter_mut()) {
        let mut amax = 0.0f32;
        for &v in chunk {
            let av = v.abs();
            if av > amax {
                amax = av;
            }
        }

        let d = amax / 127.0;
        let id = if d != 0.0 { 1.0 / d } else { 0.0 };
        out_block.d = f32_to_f16(d);

        for (j, &v) in chunk.iter().enumerate() {
            let q = (v * id).round().clamp(-127.0, 127.0) as i8;
            out_block.qs[j] = q;
        }
    }
}

/// Quantize a contiguous slice of `f32` values into `Q4_0` blocks.
///
/// Uses split-nibble layout: low nibbles store elements `0..16`, high nibbles
/// store elements `16..32`.
///
/// # Panics
/// Panics if `src.len()` is not a multiple of [`QK4_0`] (32) or if
/// `dst.len() != src.len() / QK4_0`.
pub fn quantize_row_q4_0(src: &[f32], dst: &mut [BlockQ4_0]) {
    assert_eq!(
        src.len() % QK4_0,
        0,
        "quantize_row_q4_0 input length must be a multiple of {QK4_0}"
    );
    assert_eq!(
        dst.len(),
        src.len() / QK4_0,
        "quantize_row_q4_0 output block count mismatch"
    );

    for (chunk, out_block) in src.as_chunks::<QK4_0>().0.iter().zip(dst.iter_mut()) {
        let mut amax = 0.0f32;
        let mut max_val = 0.0f32;
        for &v in chunk {
            let av = v.abs();
            if av > amax {
                amax = av;
                max_val = v;
            }
        }

        let d = max_val / -8.0;
        let id = if d != 0.0 { 1.0 / d } else { 0.0 };
        out_block.d = f32_to_f16(d);

        for j in 0..16 {
            let x0 = chunk[j] * id;
            let x1 = chunk[j + 16] * id;
            let q0 = ((x0 + 8.5).floor() as i32).clamp(0, 15) as u8;
            let q1 = ((x1 + 8.5).floor() as i32).clamp(0, 15) as u8;
            out_block.qs[j] = q0 | (q1 << 4);
        }
    }
}

/// Dequantize a row of `Q4_0` blocks into `f32`.
pub fn dequantize_row_q4_0(src: &[BlockQ4_0], dst: &mut [f32]) {
    assert_eq!(dst.len(), src.len() * QK4_0);
    for (block, out_chunk) in src.iter().zip(dst.as_chunks_mut::<QK4_0>().0) {
        let d = f16_to_f32(block.d);
        for j in 0..16 {
            let q0 = (block.qs[j] & 0x0F) as i32 - 8;
            let q1 = (block.qs[j] >> 4) as i32 - 8;
            out_chunk[j] = (q0 as f32) * d;
            out_chunk[j + 16] = (q1 as f32) * d;
        }
    }
}

/// Dequantize a row of `Q8_0` blocks into `f32`.
pub fn dequantize_row_q8_0(src: &[BlockQ8_0], dst: &mut [f32]) {
    assert_eq!(dst.len(), src.len() * QK8_0);
    for (block, out_chunk) in src.iter().zip(dst.as_chunks_mut::<QK8_0>().0) {
        let d = f16_to_f32(block.d);
        for (out, &q) in out_chunk.iter_mut().zip(block.qs.iter()) {
            *out = (q as f32) * d;
        }
    }
}

/// Pack a slice of [`BlockQ4_0`] into raw little-endian bytes.
pub fn blocks_q4_0_to_bytes(blocks: &[BlockQ4_0]) -> Vec<u8> {
    let mut out = Vec::with_capacity(blocks.len() * 18);
    for b in blocks {
        out.extend_from_slice(&b.d.to_le_bytes());
        out.extend_from_slice(&b.qs);
    }
    out
}

/// Unpack raw little-endian bytes into a `Vec<BlockQ4_0>`.
pub fn blocks_q4_0_from_bytes(bytes: &[u8]) -> Option<Vec<BlockQ4_0>> {
    if !bytes.len().is_multiple_of(18) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 18);
    for chunk in bytes.as_chunks::<18>().0 {
        let d = u16::from_le_bytes([chunk[0], chunk[1]]);
        let mut qs = [0u8; 16];
        qs.copy_from_slice(&chunk[2..18]);
        out.push(BlockQ4_0 { d, qs });
    }
    Some(out)
}

/// Pack a slice of [`BlockQ8_0`] into raw little-endian bytes.
pub fn blocks_q8_0_to_bytes(blocks: &[BlockQ8_0]) -> Vec<u8> {
    let mut out = Vec::with_capacity(blocks.len() * 34);
    for b in blocks {
        out.extend_from_slice(&b.d.to_le_bytes());
        for &q in &b.qs {
            out.push(q as u8);
        }
    }
    out
}

/// Unpack raw little-endian bytes into a `Vec<BlockQ8_0>`.
pub fn blocks_q8_0_from_bytes(bytes: &[u8]) -> Option<Vec<BlockQ8_0>> {
    if !bytes.len().is_multiple_of(34) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 34);
    for chunk in bytes.as_chunks::<34>().0 {
        let d = u16::from_le_bytes([chunk[0], chunk[1]]);
        let mut qs = [0i8; 32];
        for (j, &byte) in chunk[2..34].iter().enumerate() {
            qs[j] = byte as i8;
        }
        out.push(BlockQ8_0 { d, qs });
    }
    Some(out)
}

/// Pack a slice of `f32` into raw little-endian bytes.
pub fn f32_slice_to_bytes(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for &v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Unpack raw little-endian bytes into a `Vec<f32>`.
pub fn f32_slice_from_bytes(bytes: &[u8]) -> Option<Vec<f32>> {
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Some(out)
}
