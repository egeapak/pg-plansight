//! Oblivious GBDT model representation, `PGRK` binary codec, and scalar reference evaluator.
//!
//! Each [`ObliviousTreeBlock8`] packs 8 symmetric (oblivious) decision trees of depth 6
//! (64 leaves each) in a 32-byte aligned, 2,304-byte struct-of-arrays layout designed for
//! branchless 8-wide SIMD evaluation.

use std::fmt;

use xxhash_rust::xxh3::xxh3_64;

use super::features::{FEATURE_SCHEMA_HASH, NUM_FEATURES};

/// Depth of every oblivious tree in an [`ObliviousTreeBlock8`].
pub const TREE_DEPTH: usize = 6;
/// Number of leaves per depth-6 oblivious tree (`2^6 = 64`).
pub const NUM_LEAVES: usize = 1 << TREE_DEPTH;
/// Number of trees packed into one SIMD block.
pub const TREES_PER_BLOCK: usize = 8;

/// Exact in-memory byte size of one [`ObliviousTreeBlock8`].
pub const BLOCK_BYTE_SIZE: usize = 2304;

const PGRK_MAGIC: [u8; 4] = *b"PGRK";
const PGRK_VERSION: u16 = 1;
const HEADER_LEN: usize = 24;
const TRAILER_LEN: usize = 8;
const BLOCK_WIRE_LEN: usize = (TREE_DEPTH * TREES_PER_BLOCK * 4)
    + (NUM_LEAVES * TREES_PER_BLOCK * 4)
    + (TREE_DEPTH * TREES_PER_BLOCK);
const MAX_BLOCKS: u32 = 1024;

/// Eight depth-6 oblivious decision trees packed in struct-of-arrays layout (`2,304` bytes).
///
/// Memory layout (`#[repr(C, align(32))]`):
/// - `thresholds`: `[[f32; 8]; 6]` = `192` bytes
/// - `leaf_values`: `[[f32; 8]; 64]` = `2,048` bytes
/// - `feat_idx`: `[[u8; 8]; 6]` = `48` bytes
/// - `_pad`: `[u8; 16]` = `16` bytes
/// - Total: `2,304` bytes (`72 × 32` bytes).
#[repr(C, align(32))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObliviousTreeBlock8 {
    /// Split thresholds indexed as `[depth][tree_lane]`.
    pub thresholds: [[f32; TREES_PER_BLOCK]; TREE_DEPTH],
    /// Leaf prediction deltas indexed as `[leaf_idx][tree_lane]`.
    pub leaf_values: [[f32; TREES_PER_BLOCK]; NUM_LEAVES],
    /// Feature indices (`< 32`) indexed as `[depth][tree_lane]`.
    pub feat_idx: [[u8; TREES_PER_BLOCK]; TREE_DEPTH],
    /// Explicit trailing padding to keep the block 32-byte aligned (`2,304` B).
    pub _pad: [u8; 16],
}

const _: () = assert!(std::mem::size_of::<ObliviousTreeBlock8>() == BLOCK_BYTE_SIZE);
const _: () = assert!(std::mem::align_of::<ObliviousTreeBlock8>() == 32);

impl Default for ObliviousTreeBlock8 {
    fn default() -> Self {
        Self {
            thresholds: [[0.0; TREES_PER_BLOCK]; TREE_DEPTH],
            leaf_values: [[0.0; TREES_PER_BLOCK]; NUM_LEAVES],
            feat_idx: [[0; TREES_PER_BLOCK]; TREE_DEPTH],
            _pad: [0; 16],
        }
    }
}

/// Errors returned when decoding a `PGRK` binary model blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankerCodecError {
    Truncated,
    BadMagic,
    UnsupportedVersion(u16),
    UnsupportedDepth(u16),
    TooManyBlocks(u32),
    InvalidLength {
        expected: usize,
        actual: usize,
    },
    SchemaHashMismatch {
        expected: u64,
        actual: u64,
    },
    ChecksumMismatch,
    NonFiniteWeight,
    InvalidFeatureIndex {
        block: usize,
        depth: usize,
        lane: usize,
        index: u8,
    },
}

impl fmt::Display for RankerCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "PGRK model buffer is truncated"),
            Self::BadMagic => write!(f, "invalid PGRK magic header"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported PGRK format version {v}"),
            Self::UnsupportedDepth(d) => {
                write!(f, "unsupported PGRK tree depth {d} (expected {TREE_DEPTH})")
            }
            Self::TooManyBlocks(n) => {
                write!(f, "PGRK block count {n} exceeds maximum {MAX_BLOCKS}")
            }
            Self::InvalidLength { expected, actual } => {
                write!(f, "invalid PGRK length {actual} (expected {expected})")
            }
            Self::SchemaHashMismatch { expected, actual } => write!(
                f,
                "PGRK feature schema hash mismatch (expected 0x{expected:016x}, got 0x{actual:016x})"
            ),
            Self::ChecksumMismatch => write!(f, "PGRK xxh3_64 checksum mismatch"),
            Self::NonFiniteWeight => write!(f, "PGRK model contains NaN or Inf weights"),
            Self::InvalidFeatureIndex {
                block,
                depth,
                lane,
                index,
            } => write!(
                f,
                "PGRK invalid feature index {index} at block={block} depth={depth} lane={lane} (must be < {NUM_FEATURES})"
            ),
        }
    }
}

impl std::error::Error for RankerCodecError {}

/// Ensemble of depth-6 oblivious decision trees evaluated in 8-tree SIMD blocks.
#[derive(Debug, Clone, PartialEq)]
pub struct ObliviousGbdtModel {
    /// Base margin added to the sum of all tree leaf predictions.
    pub bias: f32,
    /// Schema hash binding this model to a specific 32-feature layout.
    pub feature_schema_hash: u64,
    /// Sequence of 8-tree blocks (`blocks.len() * 8` trees total).
    pub blocks: Vec<ObliviousTreeBlock8>,
}

impl ObliviousGbdtModel {
    /// Construct a new model bound to the current [`FEATURE_SCHEMA_HASH`].
    pub fn new(bias: f32, blocks: Vec<ObliviousTreeBlock8>) -> Self {
        Self {
            bias,
            feature_schema_hash: FEATURE_SCHEMA_HASH,
            blocks,
        }
    }

    /// Total number of trees in the ensemble.
    #[inline]
    pub fn num_trees(&self) -> usize {
        self.blocks.len() * TREES_PER_BLOCK
    }

    /// Exact in-memory byte footprint of the tree blocks.
    #[inline]
    pub fn blocks_byte_size(&self) -> usize {
        self.blocks.len() * BLOCK_BYTE_SIZE
    }

    /// Validate an in-memory model's schema hash, block count, finite weights, and feature indices.
    pub fn validate(&self) -> Result<(), RankerCodecError> {
        if !self.bias.is_finite() {
            return Err(RankerCodecError::NonFiniteWeight);
        }
        if self.feature_schema_hash != FEATURE_SCHEMA_HASH {
            return Err(RankerCodecError::SchemaHashMismatch {
                expected: FEATURE_SCHEMA_HASH,
                actual: self.feature_schema_hash,
            });
        }
        if self.blocks.len() > MAX_BLOCKS as usize {
            return Err(RankerCodecError::TooManyBlocks(
                self.blocks.len().min(u32::MAX as usize) as u32,
            ));
        }
        for (block_i, block) in self.blocks.iter().enumerate() {
            for row in &block.thresholds {
                for &v in row {
                    if !v.is_finite() {
                        return Err(RankerCodecError::NonFiniteWeight);
                    }
                }
            }
            for row in &block.leaf_values {
                for &v in row {
                    if !v.is_finite() {
                        return Err(RankerCodecError::NonFiniteWeight);
                    }
                }
            }
            for (depth_i, row) in block.feat_idx.iter().enumerate() {
                for (lane_i, &idx) in row.iter().enumerate() {
                    if (idx as usize) >= NUM_FEATURES {
                        return Err(RankerCodecError::InvalidFeatureIndex {
                            block: block_i,
                            depth: depth_i,
                            lane: lane_i,
                            index: idx,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Reference scalar evaluator for a 32-element feature vector.
    ///
    /// Uses the same ordered `>=` split predicate as [`super::simd_kernel::eval_simd`]
    /// so NaN features consistently take the left (`0`) branch.
    #[inline]
    pub fn eval_scalar(&self, features: &[f32; NUM_FEATURES]) -> f32 {
        let mut lane_acc = [0.0_f32; TREES_PER_BLOCK];

        for block in &self.blocks {
            for (lane, acc_slot) in lane_acc.iter_mut().enumerate() {
                let mut leaf_idx = 0usize;
                for depth in 0..TREE_DEPTH {
                    let f_idx = (block.feat_idx[depth][lane] as usize) & (NUM_FEATURES - 1);
                    let x = features[f_idx];
                    let thresh = block.thresholds[depth][lane];
                    let bit = usize::from(x >= thresh);
                    leaf_idx = (leaf_idx << 1) | bit;
                }
                *acc_slot += block.leaf_values[leaf_idx][lane];
            }
        }

        let sum = (lane_acc[0] + lane_acc[1])
            + (lane_acc[2] + lane_acc[3])
            + (lane_acc[4] + lane_acc[5])
            + (lane_acc[6] + lane_acc[7]);
        self.bias + sum
    }

    /// Evaluate the model using the branchless 8-wide `fearless_simd` kernel.
    #[inline]
    pub fn eval_simd(&self, features: &[f32; NUM_FEATURES]) -> f32 {
        super::simd_kernel::eval_simd(self, features)
    }

    /// Encode this model into the canonical little-endian `PGRK` binary format
    /// with a trailing `xxh3_64` checksum.
    pub fn encode(&self) -> Vec<u8> {
        let total_len = HEADER_LEN + self.blocks.len() * BLOCK_WIRE_LEN + TRAILER_LEN;
        let mut out = Vec::with_capacity(total_len);

        out.extend_from_slice(&PGRK_MAGIC);
        out.extend_from_slice(&PGRK_VERSION.to_le_bytes());
        out.extend_from_slice(&(TREE_DEPTH as u16).to_le_bytes());
        out.extend_from_slice(&(self.blocks.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.bias.to_le_bytes());
        out.extend_from_slice(&self.feature_schema_hash.to_le_bytes());

        for block in &self.blocks {
            for row in &block.thresholds {
                for &v in row {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            for row in &block.leaf_values {
                for &v in row {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            for row in &block.feat_idx {
                out.extend_from_slice(row);
            }
        }

        let checksum = xxh3_64(&out);
        out.extend_from_slice(&checksum.to_le_bytes());
        debug_assert_eq!(out.len(), total_len);
        out
    }

    /// Decode and validate a `PGRK` binary blob against the current [`FEATURE_SCHEMA_HASH`].
    pub fn decode(bytes: &[u8]) -> Result<Self, RankerCodecError> {
        Self::decode_with_schema(bytes, FEATURE_SCHEMA_HASH)
    }

    /// Decode and validate a `PGRK` binary blob against an explicit expected `schema_hash`.
    pub fn decode_with_schema(
        bytes: &[u8],
        expected_schema_hash: u64,
    ) -> Result<Self, RankerCodecError> {
        if bytes.len() < HEADER_LEN + TRAILER_LEN {
            return Err(RankerCodecError::Truncated);
        }
        if bytes[0..4] != PGRK_MAGIC {
            return Err(RankerCodecError::BadMagic);
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != PGRK_VERSION {
            return Err(RankerCodecError::UnsupportedVersion(version));
        }
        let depth = u16::from_le_bytes([bytes[6], bytes[7]]);
        if depth as usize != TREE_DEPTH {
            return Err(RankerCodecError::UnsupportedDepth(depth));
        }
        let num_blocks = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if num_blocks > MAX_BLOCKS {
            return Err(RankerCodecError::TooManyBlocks(num_blocks));
        }

        let expected_len = HEADER_LEN + (num_blocks as usize) * BLOCK_WIRE_LEN + TRAILER_LEN;
        if bytes.len() != expected_len {
            return Err(RankerCodecError::InvalidLength {
                expected: expected_len,
                actual: bytes.len(),
            });
        }

        // Verify xxh3_64 checksum before parsing payload.
        let payload_end = bytes.len() - TRAILER_LEN;
        let expected_checksum =
            u64::from_le_bytes(bytes[payload_end..].try_into().expect("8-byte trailer"));
        let actual_checksum = xxh3_64(&bytes[..payload_end]);
        if expected_checksum != actual_checksum {
            return Err(RankerCodecError::ChecksumMismatch);
        }

        let bias = f32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if !bias.is_finite() {
            return Err(RankerCodecError::NonFiniteWeight);
        }

        let schema_hash = u64::from_le_bytes(bytes[16..24].try_into().expect("8-byte schema hash"));
        if schema_hash != expected_schema_hash {
            return Err(RankerCodecError::SchemaHashMismatch {
                expected: expected_schema_hash,
                actual: schema_hash,
            });
        }

        let mut pos = HEADER_LEN;
        let mut blocks = Vec::with_capacity(num_blocks as usize);

        for block_i in 0..(num_blocks as usize) {
            let mut block = ObliviousTreeBlock8::default();

            for row in &mut block.thresholds {
                for slot in row.iter_mut() {
                    *slot = read_finite_f32(bytes, &mut pos)?;
                }
            }
            for row in &mut block.leaf_values {
                for slot in row.iter_mut() {
                    *slot = read_finite_f32(bytes, &mut pos)?;
                }
            }
            for (depth_i, row) in block.feat_idx.iter_mut().enumerate() {
                for (lane_i, slot) in row.iter_mut().enumerate() {
                    let idx = bytes[pos];
                    pos += 1;
                    if (idx as usize) >= NUM_FEATURES {
                        return Err(RankerCodecError::InvalidFeatureIndex {
                            block: block_i,
                            depth: depth_i,
                            lane: lane_i,
                            index: idx,
                        });
                    }
                    *slot = idx;
                }
            }

            blocks.push(block);
        }

        debug_assert_eq!(pos, payload_end);

        Ok(Self {
            bias,
            feature_schema_hash: schema_hash,
            blocks,
        })
    }
}

#[inline(always)]
fn read_finite_f32(bytes: &[u8], pos: &mut usize) -> Result<f32, RankerCodecError> {
    let v = f32::from_le_bytes([
        bytes[*pos],
        bytes[*pos + 1],
        bytes[*pos + 2],
        bytes[*pos + 3],
    ]);
    *pos += 4;
    if v.is_finite() {
        Ok(v)
    } else {
        Err(RankerCodecError::NonFiniteWeight)
    }
}
