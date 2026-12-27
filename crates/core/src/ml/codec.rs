//! Versioned, checksummed, zero-allocation binary codec for [`DriftModel`].
//!
//! Wire format (`1,364` bytes, little-endian, endian-safe):
//! - `0..4`:      Magic `b"PSML"`
//! - `4..6`:      Format version (`2u16`; version 1 is read too)
//! - `6..8`:      Model kind flags (`0x0001` = `AE16x8`)
//! - `8..1352`:   Canonical little-endian fields of [`DriftModel`]
//! - `1352..1360`: `xxh3_64` checksum over `bytes[0..1352]`
//! - `1360..1364`: Reserved (`0u32`)

use std::fmt;

use xxhash_rust::xxh3::xxh3_64;

use super::{D_ACTIVE, D_PAD, DriftModel, H_DIM};

/// Exact byte length of a serialized [`DriftModel`].
pub const SERIALIZED_LEN: usize = 1364;

const MAGIC: [u8; 4] = *b"PSML";
const FORMAT_VERSION: u16 = 2;
/// Version 1 has the same layout, but its topology hash does not cover table and index
/// names, so it never equals a hash that is computed now.
const VERSION_WITHOUT_NAMES_IN_TOPOLOGY: u16 = 1;
const MODEL_KIND_AE16X8: u16 = 0x0001;
const CHECKSUM_OFFSET: usize = 1352;

/// Errors returned when decoding a persisted [`DriftModel`] blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    InvalidLength(usize),
    BadMagic,
    UnsupportedVersion(u16),
    UnsupportedKind(u16),
    ChecksumMismatch,
    NonFiniteWeight,
    InvalidStatistic,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength(n) => {
                write!(
                    f,
                    "invalid drift model length {n} (expected {SERIALIZED_LEN})"
                )
            }
            Self::BadMagic => write!(f, "invalid drift model magic header"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported drift model version {v}"),
            Self::UnsupportedKind(k) => write!(f, "unsupported drift model kind 0x{k:04x}"),
            Self::ChecksumMismatch => write!(f, "drift model checksum mismatch"),
            Self::NonFiniteWeight => write!(f, "drift model contains NaN or Inf values"),
            Self::InvalidStatistic => write!(f, "drift model contains negative variance statistic"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Serialize `model` into `out` with zero heap allocation.
pub fn encode(model: &DriftModel, out: &mut [u8; SERIALIZED_LEN]) {
    let mut pos = 0usize;

    write_bytes(out, &mut pos, &MAGIC);
    write_u16(out, &mut pos, FORMAT_VERSION);
    write_u16(out, &mut pos, MODEL_KIND_AE16X8);

    for row in &model.w1 {
        for &v in row {
            write_f32(out, &mut pos, v);
        }
    }
    for row in &model.w2 {
        for &v in row {
            write_f32(out, &mut pos, v);
        }
    }
    for &v in &model.b1 {
        write_f32(out, &mut pos, v);
    }
    for &v in &model.b2 {
        write_f32(out, &mut pos, v);
    }
    for &v in &model.mean_slow {
        write_f32(out, &mut pos, v);
    }
    for &v in &model.var_slow {
        write_f32(out, &mut pos, v);
    }
    for &v in &model.mean_fast {
        write_f32(out, &mut pos, v);
    }

    write_f32(out, &mut pos, model.err_mean);
    write_f32(out, &mut pos, model.err_var);
    write_u32(out, &mut pos, model.n_updates);
    write_u16(out, &mut pos, model.topology_votes);
    write_u16(out, &mut pos, model.seen_mask);
    write_u64(out, &mut pos, model.dominant_topology);
    // Was 8 reserved zero bytes in early blobs, so those decode with a zero streak.
    write_u16(out, &mut pos, model.frozen_streak);
    write_bytes(out, &mut pos, &[0u8; 6]);

    debug_assert_eq!(pos, CHECKSUM_OFFSET);
    let checksum = xxh3_64(&out[..CHECKSUM_OFFSET]);
    write_u64(out, &mut pos, checksum);
    write_u32(out, &mut pos, 0);
    debug_assert_eq!(pos, SERIALIZED_LEN);
}

/// Deserialize and validate a [`DriftModel`] from a byte slice.
pub fn decode(bytes: &[u8]) -> Result<DriftModel, DecodeError> {
    if bytes.len() != SERIALIZED_LEN {
        return Err(DecodeError::InvalidLength(bytes.len()));
    }
    if bytes[0..4] != MAGIC {
        return Err(DecodeError::BadMagic);
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if ![FORMAT_VERSION, VERSION_WITHOUT_NAMES_IN_TOPOLOGY].contains(&version) {
        return Err(DecodeError::UnsupportedVersion(version));
    }
    let kind = u16::from_le_bytes([bytes[6], bytes[7]]);
    if kind != MODEL_KIND_AE16X8 {
        return Err(DecodeError::UnsupportedKind(kind));
    }

    let expected_checksum = u64::from_le_bytes(
        bytes[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 8]
            .try_into()
            .unwrap(),
    );
    let actual_checksum = xxh3_64(&bytes[..CHECKSUM_OFFSET]);
    if expected_checksum != actual_checksum {
        return Err(DecodeError::ChecksumMismatch);
    }

    let mut pos = 8usize;
    let mut w1 = [[0.0_f32; D_PAD]; H_DIM];
    for row in &mut w1 {
        for v in row.iter_mut() {
            *v = read_finite_f32(bytes, &mut pos)?;
        }
        row[D_ACTIVE..D_PAD].fill(0.0);
    }
    let mut w2 = [[0.0_f32; D_PAD]; H_DIM];
    for row in &mut w2 {
        for v in row.iter_mut() {
            *v = read_finite_f32(bytes, &mut pos)?;
        }
        row[D_ACTIVE..D_PAD].fill(0.0);
    }
    let mut b1 = [0.0_f32; H_DIM];
    for v in &mut b1 {
        *v = read_finite_f32(bytes, &mut pos)?;
    }
    let mut b2 = [0.0_f32; D_PAD];
    for v in &mut b2 {
        *v = read_finite_f32(bytes, &mut pos)?;
    }
    b2[D_ACTIVE..D_PAD].fill(0.0);
    let mut mean_slow = [0.0_f32; D_PAD];
    for v in &mut mean_slow {
        *v = read_finite_f32(bytes, &mut pos)?;
    }
    mean_slow[D_ACTIVE..D_PAD].fill(0.0);
    let mut var_slow = [0.0_f32; D_PAD];
    for v in &mut var_slow {
        let val = read_finite_f32(bytes, &mut pos)?;
        if val < 0.0 {
            return Err(DecodeError::InvalidStatistic);
        }
        *v = val;
    }
    var_slow[D_ACTIVE..D_PAD].fill(0.0);
    let mut mean_fast = [0.0_f32; D_PAD];
    for v in &mut mean_fast {
        *v = read_finite_f32(bytes, &mut pos)?;
    }
    mean_fast[D_ACTIVE..D_PAD].fill(0.0);

    let err_mean = read_finite_f32(bytes, &mut pos)?;
    let err_var = read_finite_f32(bytes, &mut pos)?;
    if err_var < 0.0 {
        return Err(DecodeError::InvalidStatistic);
    }
    let n_updates = read_u32(bytes, &mut pos);
    let mut topology_votes = read_u16(bytes, &mut pos);
    let seen_mask = read_u16(bytes, &mut pos);
    let mut dominant_topology = read_u64(bytes, &mut pos);
    let frozen_streak = read_u16(bytes, &mut pos);
    if version == VERSION_WITHOUT_NAMES_IN_TOPOLOGY {
        // Learn the usual plan again. With the old hash, every execution would count as a
        // plan flip until the new plan has more votes.
        dominant_topology = 0;
        topology_votes = 0;
    }

    Ok(DriftModel {
        w1,
        w2,
        b1,
        b2,
        mean_slow,
        var_slow,
        mean_fast,
        err_mean,
        err_var,
        n_updates,
        topology_votes,
        seen_mask,
        dominant_topology,
        frozen_streak,
        _tail_pad: [0; 6],
    })
}

#[inline(always)]
fn write_bytes(out: &mut [u8], pos: &mut usize, src: &[u8]) {
    out[*pos..*pos + src.len()].copy_from_slice(src);
    *pos += src.len();
}

#[inline(always)]
fn write_u16(out: &mut [u8], pos: &mut usize, v: u16) {
    write_bytes(out, pos, &v.to_le_bytes());
}

#[inline(always)]
fn write_u32(out: &mut [u8], pos: &mut usize, v: u32) {
    write_bytes(out, pos, &v.to_le_bytes());
}

#[inline(always)]
fn write_u64(out: &mut [u8], pos: &mut usize, v: u64) {
    write_bytes(out, pos, &v.to_le_bytes());
}

#[inline(always)]
fn write_f32(out: &mut [u8], pos: &mut usize, v: f32) {
    write_bytes(out, pos, &v.to_le_bytes());
}

#[inline(always)]
fn read_u16(bytes: &[u8], pos: &mut usize) -> u16 {
    let v = u16::from_le_bytes([bytes[*pos], bytes[*pos + 1]]);
    *pos += 2;
    v
}

#[inline(always)]
fn read_u32(bytes: &[u8], pos: &mut usize) -> u32 {
    let v = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    v
}

#[inline(always)]
fn read_u64(bytes: &[u8], pos: &mut usize) -> u64 {
    let v = u64::from_le_bytes(bytes[*pos..*pos + 8].try_into().unwrap());
    *pos += 8;
    v
}

#[inline(always)]
fn read_finite_f32(bytes: &[u8], pos: &mut usize) -> Result<f32, DecodeError> {
    let v = f32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    if v.is_finite() {
        Ok(v)
    } else {
        Err(DecodeError::NonFiniteWeight)
    }
}
