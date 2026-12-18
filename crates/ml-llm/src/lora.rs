//! Framework-free pure-Rust LoRA (Low-Rank Adaptation) trainer and `.psla`
//! binary adapter format for [`LlmModel`].
//!
//! Features:
//! - Deterministic `SplitMix64` Kaiming-uniform `A` initialization and exact
//!   zero `B` initialization (bitwise-identical output to the base model at step 0)
//! - Exact analytical backpropagation through `lm_head`, final `RMSNorm`, and
//!   all transformer layers (`SwiGLU`, `RMSNorm`, `w_o`, causal GQA attention,
//!   `RoPE`, `w_q`/`w_k`/`w_v`, `RMSNorm`)
//! - Masked cross-entropy loss computed strictly on target tokens
//! - Global L2 gradient norm clipping, decoupled AdamW, cosine LR decay, and
//!   cooperative `&AtomicBool` cancellation
//! - Compact `.psla` binary codec with `xxh3_64` integrity checksum, checked
//!   arithmetic, and strict `is_finite()` validation

use crate::format::ModelConfig;
use crate::model::LlmModel;
use crate::quant::{BlockQ4_0, QK4_0, QK8_0, dequantize_row_q4_0, dequantize_row_q8_0};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use xxhash_rust::xxh3::Xxh3;

/// 8-byte `.psla` adapter container magic: `PSLA\0\0\0\x01`.
pub const PSLA_MAGIC: [u8; 8] = *b"PSLA\0\0\0\x01";

/// Fixed `.psla` header size in bytes (40 header fields + 8-byte `xxh3_64` checksum).
pub const PSLA_HEADER_SIZE: usize = 48;

/// Maximum supported LoRA rank (stack-allocated inner buffer during decode).
pub const MAX_LORA_RANK: usize = 64;

/// Errors returned while configuring, validating, training, or serializing LoRA adapters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoraError {
    InvalidConfig(&'static str),
    InvalidRank(usize),
    ConfigHashMismatch {
        expected: u64,
        actual: u64,
    },
    DimensionMismatch {
        name: &'static str,
        expected: usize,
        actual: usize,
    },
    NonFiniteWeight(&'static str),
    TooShort,
    BadMagic,
    ChecksumMismatch {
        expected: u64,
        actual: u64,
    },
    EmptyDataset,
    Cancelled,
    Overflow(&'static str),
}

impl fmt::Display for LoraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid LoRA config: {msg}"),
            Self::InvalidRank(r) => {
                write!(f, "invalid LoRA rank {r}: must be in 1..={MAX_LORA_RANK}")
            }
            Self::ConfigHashMismatch { expected, actual } => write!(
                f,
                "LoRA base_config_hash mismatch: expected {expected:#018x}, got {actual:#018x}"
            ),
            Self::DimensionMismatch {
                name,
                expected,
                actual,
            } => write!(
                f,
                "LoRA dimension mismatch for {name}: expected {expected}, got {actual}"
            ),
            Self::NonFiniteWeight(where_) => write!(f, "non-finite LoRA weight in {where_}"),
            Self::TooShort => write!(f, "PSLA buffer too short"),
            Self::BadMagic => write!(f, "invalid PSLA magic header"),
            Self::ChecksumMismatch { expected, actual } => write!(
                f,
                "PSLA checksum mismatch: expected {expected:#018x}, actual {actual:#018x}"
            ),
            Self::EmptyDataset => write!(f, "training dataset contains no trainable target tokens"),
            Self::Cancelled => write!(f, "LoRA training cancelled"),
            Self::Overflow(what) => write!(f, "integer overflow while computing {what}"),
        }
    }
}

impl std::error::Error for LoraError {}

/// Compute a deterministic `xxh3_64` architecture fingerprint for [`ModelConfig`].
pub fn model_config_hash(config: &ModelConfig) -> u64 {
    let mut h = Xxh3::new();
    h.update(&config.vocab_size.to_le_bytes());
    h.update(&config.dim.to_le_bytes());
    h.update(&config.hidden_dim.to_le_bytes());
    h.update(&config.n_layers.to_le_bytes());
    h.update(&config.n_heads.to_le_bytes());
    h.update(&config.n_kv_heads.to_le_bytes());
    h.update(&config.max_seq_len.to_le_bytes());
    h.update(&config.rope_theta_bits.to_le_bytes());
    h.update(&config.rms_norm_eps_bits.to_le_bytes());
    h.update(&config.bos_token_id.to_le_bytes());
    h.update(&config.eos_token_id.to_le_bytes());
    h.digest()
}

/// Hyperparameters for pure-Rust LoRA training.
#[derive(Debug, Clone, PartialEq)]
pub struct LoraConfig {
    pub rank: usize,
    pub alpha: f32,
    pub learning_rate: f32,
    pub weight_decay: f32,
    pub epochs: usize,
    pub max_seq_len: usize,
    pub max_grad_norm: f32,
    pub seed: u64,
}

impl Default for LoraConfig {
    fn default() -> Self {
        Self {
            rank: 4,
            alpha: 8.0,
            learning_rate: 3e-4,
            weight_decay: 0.01,
            epochs: 3,
            max_seq_len: 256,
            max_grad_norm: 1.0,
            seed: 42,
        }
    }
}

impl LoraConfig {
    /// Validate training hyperparameters.
    pub fn validate(&self) -> Result<(), LoraError> {
        if self.rank == 0 || self.rank > MAX_LORA_RANK {
            return Err(LoraError::InvalidRank(self.rank));
        }
        if !self.alpha.is_finite() || self.alpha <= 0.0 {
            return Err(LoraError::InvalidConfig("alpha must be finite and > 0"));
        }
        if !self.learning_rate.is_finite() || self.learning_rate <= 0.0 {
            return Err(LoraError::InvalidConfig(
                "learning_rate must be finite and > 0",
            ));
        }
        if !self.weight_decay.is_finite() || self.weight_decay < 0.0 {
            return Err(LoraError::InvalidConfig(
                "weight_decay must be finite and >= 0",
            ));
        }
        let wd_step = self.learning_rate * self.weight_decay;
        if !wd_step.is_finite() || wd_step >= 1.0 {
            return Err(LoraError::InvalidConfig(
                "learning_rate * weight_decay must be finite and < 1.0",
            ));
        }
        if self.epochs == 0 {
            return Err(LoraError::InvalidConfig("epochs must be >= 1"));
        }
        if self.max_seq_len < 2 {
            return Err(LoraError::InvalidConfig("max_seq_len must be >= 2"));
        }
        if !self.max_grad_norm.is_finite() || self.max_grad_norm <= 0.0 {
            return Err(LoraError::InvalidConfig(
                "max_grad_norm must be finite and > 0",
            ));
        }
        Ok(())
    }
}

/// Low-rank adaptation factor pair `ΔW = scale * (B @ A)`.
///
/// - `a` has row-major shape `[rank, in_dim]`
/// - `b` has row-major shape `[out_dim, rank]`
#[derive(Debug, Clone, PartialEq)]
pub struct LoraMatrix {
    pub rank: usize,
    pub in_dim: usize,
    pub out_dim: usize,
    pub a: Vec<f32>,
    pub b: Vec<f32>,
}

impl LoraMatrix {
    /// Initialize `A` with deterministic `SplitMix64` Kaiming uniform
    /// `[-1/sqrt(in_dim), 1/sqrt(in_dim)]` and `B` with exact zeros.
    fn new_kaiming(rank: usize, in_dim: usize, out_dim: usize, rng: &mut SplitMix64) -> Self {
        let a_len = rank
            .checked_mul(in_dim)
            .expect("LoraMatrix A dimensions overflow usize");
        let b_len = out_dim
            .checked_mul(rank)
            .expect("LoraMatrix B dimensions overflow usize");
        let bound = 1.0 / (in_dim as f32).sqrt();
        let mut a = Vec::with_capacity(a_len);
        for _ in 0..a_len {
            a.push((rng.next_f32_unit() * 2.0 - 1.0) * bound);
        }
        let b = vec![0.0f32; b_len];
        Self {
            rank,
            in_dim,
            out_dim,
            a,
            b,
        }
    }

    /// Total number of trainable scalar weights (`a.len() + b.len()`).
    #[inline]
    pub fn num_params(&self) -> usize {
        self.a.len() + self.b.len()
    }

    /// Add `scale * (B @ (A @ x))` into `out` without heap allocation for
    /// `rank <= MAX_LORA_RANK`.
    pub fn forward_add(&self, x: &[f32], scale: f32, out: &mut [f32]) {
        debug_assert_eq!(x.len(), self.in_dim);
        debug_assert_eq!(out.len(), self.out_dim);
        debug_assert_eq!(self.a.len(), self.rank * self.in_dim);
        debug_assert_eq!(self.b.len(), self.out_dim * self.rank);

        let mut h_stack = [0.0f32; MAX_LORA_RANK];
        let mut h_heap;
        let h: &mut [f32] = if self.rank <= MAX_LORA_RANK {
            &mut h_stack[..self.rank]
        } else {
            h_heap = vec![0.0f32; self.rank];
            &mut h_heap
        };

        // h = A @ x
        for (r, hr) in h.iter_mut().enumerate() {
            let a_row = &self.a[r * self.in_dim..(r + 1) * self.in_dim];
            let mut sum = 0.0f32;
            for (&ai, &xi) in a_row.iter().zip(x.iter()) {
                sum += ai * xi;
            }
            *hr = sum;
        }

        // out += scale * (B @ h)
        for (o, out_o) in out.iter_mut().enumerate() {
            let b_row = &self.b[o * self.rank..(o + 1) * self.rank];
            let mut sum = 0.0f32;
            for (&br, &hr) in b_row.iter().zip(h.iter()) {
                sum += br * hr;
            }
            *out_o += scale * sum;
        }
    }

    /// Accumulate exact analytical gradients into `grad_a`, `grad_b`, and `dx`.
    pub fn backward_accumulate(
        &self,
        x: &[f32],
        dy: &[f32],
        scale: f32,
        grad_a: &mut [f32],
        grad_b: &mut [f32],
        dx: &mut [f32],
    ) {
        debug_assert_eq!(x.len(), self.in_dim);
        debug_assert_eq!(dy.len(), self.out_dim);
        debug_assert_eq!(grad_a.len(), self.a.len());
        debug_assert_eq!(grad_b.len(), self.b.len());
        debug_assert_eq!(dx.len(), self.in_dim);

        let mut h_stack = [0.0f32; MAX_LORA_RANK];
        let mut dh_stack = [0.0f32; MAX_LORA_RANK];
        let mut h_heap;
        let mut dh_heap;
        let (h, dh): (&mut [f32], &mut [f32]) = if self.rank <= MAX_LORA_RANK {
            (&mut h_stack[..self.rank], &mut dh_stack[..self.rank])
        } else {
            h_heap = vec![0.0f32; self.rank];
            dh_heap = vec![0.0f32; self.rank];
            (&mut h_heap, &mut dh_heap)
        };

        // 1. Recompute h = A @ x
        for (r, hr) in h.iter_mut().enumerate() {
            let a_row = &self.a[r * self.in_dim..(r + 1) * self.in_dim];
            let mut sum = 0.0f32;
            for (&ai, &xi) in a_row.iter().zip(x.iter()) {
                sum += ai * xi;
            }
            *hr = sum;
        }

        // 2. grad_b += scale * outer(dy, h) and dh = scale * (B^T @ dy)
        for (o, &dy_o) in dy.iter().enumerate() {
            let s_dy = scale * dy_o;
            let b_row = &self.b[o * self.rank..(o + 1) * self.rank];
            let gb_row = &mut grad_b[o * self.rank..(o + 1) * self.rank];
            for r in 0..self.rank {
                gb_row[r] += s_dy * h[r];
                dh[r] += s_dy * b_row[r];
            }
        }

        // 3. grad_a += outer(dh, x) and dx += A^T @ dh
        for (r, &dh_r) in dh.iter().enumerate() {
            let a_row = &self.a[r * self.in_dim..(r + 1) * self.in_dim];
            let ga_row = &mut grad_a[r * self.in_dim..(r + 1) * self.in_dim];
            for i in 0..self.in_dim {
                ga_row[i] += dh_r * x[i];
                dx[i] += dh_r * a_row[i];
            }
        }
    }

    fn validate_dims(
        &self,
        name: &'static str,
        rank: usize,
        in_dim: usize,
        out_dim: usize,
    ) -> Result<(), LoraError> {
        if self.rank != rank {
            return Err(LoraError::DimensionMismatch {
                name,
                expected: rank,
                actual: self.rank,
            });
        }
        if self.in_dim != in_dim {
            return Err(LoraError::DimensionMismatch {
                name,
                expected: in_dim,
                actual: self.in_dim,
            });
        }
        if self.out_dim != out_dim {
            return Err(LoraError::DimensionMismatch {
                name,
                expected: out_dim,
                actual: self.out_dim,
            });
        }
        let expected_a = rank
            .checked_mul(in_dim)
            .ok_or(LoraError::Overflow("LoraMatrix A length"))?;
        if self.a.len() != expected_a {
            return Err(LoraError::DimensionMismatch {
                name,
                expected: expected_a,
                actual: self.a.len(),
            });
        }
        let expected_b = out_dim
            .checked_mul(rank)
            .ok_or(LoraError::Overflow("LoraMatrix B length"))?;
        if self.b.len() != expected_b {
            return Err(LoraError::DimensionMismatch {
                name,
                expected: expected_b,
                actual: self.b.len(),
            });
        }
        if self.a.iter().any(|w| !w.is_finite()) || self.b.iter().any(|w| !w.is_finite()) {
            return Err(LoraError::NonFiniteWeight(name));
        }
        Ok(())
    }
}

/// Per-layer LoRA adapters targeting attention query, value, and output projections.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerLora {
    pub w_q: LoraMatrix,
    pub w_v: LoraMatrix,
    pub w_o: LoraMatrix,
}

/// Complete LoRA adapter attached to an [`LlmModel`].
#[derive(Debug, Clone, PartialEq)]
pub struct LoraAdapter {
    pub base_config_hash: u64,
    pub rank: usize,
    pub alpha: f32,
    pub layers: Vec<LayerLora>,
    pub lm_head: LoraMatrix,
}

impl LoraAdapter {
    /// Allocate a freshly initialized LoRA adapter for `config` with zero `B`
    /// matrices (producing identical output to the base model at step 0).
    pub fn new_for_model(
        config: &ModelConfig,
        rank: usize,
        alpha: f32,
        seed: u64,
    ) -> Result<Self, LoraError> {
        config
            .validate()
            .map_err(|_| LoraError::InvalidConfig("base ModelConfig failed validation"))?;
        if rank == 0 || rank > MAX_LORA_RANK {
            return Err(LoraError::InvalidRank(rank));
        }
        if !alpha.is_finite() || alpha <= 0.0 {
            return Err(LoraError::InvalidConfig("alpha must be finite and > 0"));
        }

        let dim = config.dim as usize;
        let kv_dim = config.kv_dim();
        let vocab = config.vocab_size as usize;
        let n_layers = config.n_layers as usize;

        let mut rng = SplitMix64::new(seed);
        let mut layers = Vec::with_capacity(n_layers);
        for _ in 0..n_layers {
            layers.push(LayerLora {
                w_q: LoraMatrix::new_kaiming(rank, dim, dim, &mut rng),
                w_v: LoraMatrix::new_kaiming(rank, dim, kv_dim, &mut rng),
                w_o: LoraMatrix::new_kaiming(rank, dim, dim, &mut rng),
            });
        }
        let lm_head = LoraMatrix::new_kaiming(rank, dim, vocab, &mut rng);

        Ok(Self {
            base_config_hash: model_config_hash(config),
            rank,
            alpha,
            layers,
            lm_head,
        })
    }

    /// LoRA scaling factor `alpha / rank`.
    #[inline]
    pub fn scale(&self) -> f32 {
        self.alpha / (self.rank as f32)
    }

    /// Validate that this adapter matches `config` and contains only finite weights.
    pub fn validate_for_model(&self, config: &ModelConfig) -> Result<(), LoraError> {
        if self.rank == 0 || self.rank > MAX_LORA_RANK {
            return Err(LoraError::InvalidRank(self.rank));
        }
        if !self.alpha.is_finite() || self.alpha <= 0.0 {
            return Err(LoraError::InvalidConfig("alpha must be finite and > 0"));
        }
        let expected_hash = model_config_hash(config);
        if self.base_config_hash != expected_hash {
            return Err(LoraError::ConfigHashMismatch {
                expected: expected_hash,
                actual: self.base_config_hash,
            });
        }
        let n_layers = config.n_layers as usize;
        if self.layers.len() != n_layers {
            return Err(LoraError::DimensionMismatch {
                name: "n_layers",
                expected: n_layers,
                actual: self.layers.len(),
            });
        }
        let dim = config.dim as usize;
        let kv_dim = config.kv_dim();
        let vocab = config.vocab_size as usize;

        for layer in &self.layers {
            layer.w_q.validate_dims("layer.w_q", self.rank, dim, dim)?;
            layer
                .w_v
                .validate_dims("layer.w_v", self.rank, dim, kv_dim)?;
            layer.w_o.validate_dims("layer.w_o", self.rank, dim, dim)?;
        }
        self.lm_head
            .validate_dims("lm_head", self.rank, dim, vocab)?;
        Ok(())
    }

    /// Total number of trainable parameters across all layers and `lm_head`.
    pub fn num_trainable_params(&self) -> usize {
        let layer_params: usize = self
            .layers
            .iter()
            .map(|l| l.w_q.num_params() + l.w_v.num_params() + l.w_o.num_params())
            .sum();
        layer_params + self.lm_head.num_params()
    }

    /// Encode this adapter into the `.psla` binary format with an `xxh3_64`
    /// integrity checksum over header + payload.
    pub fn encode_psla(&self) -> Vec<u8> {
        debug_assert!(self.rank <= MAX_LORA_RANK && !self.layers.is_empty());
        let n_layers = self.layers.len() as u32;
        let dim = self.lm_head.in_dim as u32;
        let kv_dim = self.layers.first().map_or(0, |l| l.w_v.out_dim as u32);
        let vocab_size = self.lm_head.out_dim as u32;
        let rank_u16 = self.rank as u16;

        let total_f32s = self.num_trainable_params();
        let total_bytes = PSLA_HEADER_SIZE + total_f32s * 4;
        let mut buf = Vec::with_capacity(total_bytes);

        // Header [0..40]
        buf.extend_from_slice(&PSLA_MAGIC);
        buf.extend_from_slice(&self.base_config_hash.to_le_bytes());
        buf.extend_from_slice(&rank_u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // reserved
        buf.extend_from_slice(&self.alpha.to_bits().to_le_bytes());
        buf.extend_from_slice(&n_layers.to_le_bytes());
        buf.extend_from_slice(&dim.to_le_bytes());
        buf.extend_from_slice(&kv_dim.to_le_bytes());
        buf.extend_from_slice(&vocab_size.to_le_bytes());
        debug_assert_eq!(buf.len(), 40);

        // Placeholder checksum [40..48]
        buf.extend_from_slice(&0u64.to_le_bytes());
        debug_assert_eq!(buf.len(), PSLA_HEADER_SIZE);

        // Payload [48..]
        for layer in &self.layers {
            push_f32_slice(&mut buf, &layer.w_q.a);
            push_f32_slice(&mut buf, &layer.w_q.b);
            push_f32_slice(&mut buf, &layer.w_v.a);
            push_f32_slice(&mut buf, &layer.w_v.b);
            push_f32_slice(&mut buf, &layer.w_o.a);
            push_f32_slice(&mut buf, &layer.w_o.b);
        }
        push_f32_slice(&mut buf, &self.lm_head.a);
        push_f32_slice(&mut buf, &self.lm_head.b);

        let checksum = compute_psla_checksum(&buf[..40], &buf[PSLA_HEADER_SIZE..]);
        buf[40..48].copy_from_slice(&checksum.to_le_bytes());
        buf
    }

    /// Decode and strictly validate a `.psla` binary adapter.
    pub fn decode_psla(bytes: &[u8]) -> Result<Self, LoraError> {
        if bytes.len() < PSLA_HEADER_SIZE {
            return Err(LoraError::TooShort);
        }
        if bytes[0..8] != PSLA_MAGIC {
            return Err(LoraError::BadMagic);
        }

        let stored_checksum = read_u64_le(&bytes[40..48]);
        let actual_checksum = compute_psla_checksum(&bytes[0..40], &bytes[PSLA_HEADER_SIZE..]);
        if stored_checksum != actual_checksum {
            return Err(LoraError::ChecksumMismatch {
                expected: stored_checksum,
                actual: actual_checksum,
            });
        }

        let base_config_hash = read_u64_le(&bytes[8..16]);
        let rank = u16::from_le_bytes([bytes[16], bytes[17]]) as usize;
        if rank == 0 || rank > MAX_LORA_RANK {
            return Err(LoraError::InvalidRank(rank));
        }
        let alpha = f32::from_bits(read_u32_le(&bytes[20..24]));
        if !alpha.is_finite() || alpha <= 0.0 {
            return Err(LoraError::InvalidConfig("alpha must be finite and > 0"));
        }
        let n_layers = read_u32_le(&bytes[24..28]) as usize;
        let dim = read_u32_le(&bytes[28..32]) as usize;
        let kv_dim = read_u32_le(&bytes[32..36]) as usize;
        let vocab_size = read_u32_le(&bytes[36..40]) as usize;

        if n_layers == 0 || dim == 0 || kv_dim == 0 || vocab_size == 0 {
            return Err(LoraError::InvalidConfig(
                "n_layers, dim, kv_dim, and vocab_size must be non-zero",
            ));
        }

        // Checked payload size computation.
        let q_a = rank
            .checked_mul(dim)
            .ok_or(LoraError::Overflow("w_q.a size"))?;
        let q_b = dim
            .checked_mul(rank)
            .ok_or(LoraError::Overflow("w_q.b size"))?;
        let v_a = q_a;
        let v_b = kv_dim
            .checked_mul(rank)
            .ok_or(LoraError::Overflow("w_v.b size"))?;
        let o_a = q_a;
        let o_b = q_b;
        let per_layer = q_a
            .checked_add(q_b)
            .and_then(|s| s.checked_add(v_a))
            .and_then(|s| s.checked_add(v_b))
            .and_then(|s| s.checked_add(o_a))
            .and_then(|s| s.checked_add(o_b))
            .ok_or(LoraError::Overflow("per-layer parameter count"))?;
        let all_layers = per_layer
            .checked_mul(n_layers)
            .ok_or(LoraError::Overflow("total layer parameter count"))?;
        let lm_a = rank
            .checked_mul(dim)
            .ok_or(LoraError::Overflow("lm_head.a size"))?;
        let lm_b = vocab_size
            .checked_mul(rank)
            .ok_or(LoraError::Overflow("lm_head.b size"))?;
        let total_f32s = all_layers
            .checked_add(lm_a)
            .and_then(|s| s.checked_add(lm_b))
            .ok_or(LoraError::Overflow("total parameter count"))?;
        let expected_payload_bytes = total_f32s
            .checked_mul(4)
            .ok_or(LoraError::Overflow("payload byte length"))?;

        let payload = &bytes[PSLA_HEADER_SIZE..];
        if payload.len() != expected_payload_bytes {
            return Err(LoraError::DimensionMismatch {
                name: "psla_payload_bytes",
                expected: expected_payload_bytes,
                actual: payload.len(),
            });
        }

        let mut cursor = 0usize;
        let mut layers = Vec::with_capacity(n_layers);
        for _ in 0..n_layers {
            let w_q = LoraMatrix {
                rank,
                in_dim: dim,
                out_dim: dim,
                a: read_finite_f32s(payload, &mut cursor, q_a, "layer.w_q.a")?,
                b: read_finite_f32s(payload, &mut cursor, q_b, "layer.w_q.b")?,
            };
            let w_v = LoraMatrix {
                rank,
                in_dim: dim,
                out_dim: kv_dim,
                a: read_finite_f32s(payload, &mut cursor, v_a, "layer.w_v.a")?,
                b: read_finite_f32s(payload, &mut cursor, v_b, "layer.w_v.b")?,
            };
            let w_o = LoraMatrix {
                rank,
                in_dim: dim,
                out_dim: dim,
                a: read_finite_f32s(payload, &mut cursor, o_a, "layer.w_o.a")?,
                b: read_finite_f32s(payload, &mut cursor, o_b, "layer.w_o.b")?,
            };
            layers.push(LayerLora { w_q, w_v, w_o });
        }
        let lm_head = LoraMatrix {
            rank,
            in_dim: dim,
            out_dim: vocab_size,
            a: read_finite_f32s(payload, &mut cursor, lm_a, "lm_head.a")?,
            b: read_finite_f32s(payload, &mut cursor, lm_b, "lm_head.b")?,
        };

        Ok(Self {
            base_config_hash,
            rank,
            alpha,
            layers,
            lm_head,
        })
    }
}

/// Free-function wrapper for [`LoraAdapter::encode_psla`].
pub fn encode_psla(adapter: &LoraAdapter) -> Vec<u8> {
    adapter.encode_psla()
}

/// Free-function wrapper for [`LoraAdapter::decode_psla`].
pub fn decode_psla(bytes: &[u8]) -> Result<LoraAdapter, LoraError> {
    LoraAdapter::decode_psla(bytes)
}

/// A single supervised `(prompt, target)` training pair.
///
/// Cross-entropy loss is computed strictly on `target_tokens` (prompt tokens
/// are masked out of the loss).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainingExample {
    pub prompt_tokens: Vec<u32>,
    pub target_tokens: Vec<u32>,
}

/// Progress snapshot emitted after each optimization step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrainProgress {
    pub epoch: usize,
    pub total_epochs: usize,
    pub step: usize,
    pub total_steps: usize,
    pub loss: f32,
    pub learning_rate: f32,
}

/// Summary report returned upon completion of [`train_lora`].
#[derive(Debug, Clone, PartialEq)]
pub struct TrainReport {
    pub epochs_completed: usize,
    pub examples_used: usize,
    pub tokens_trained: usize,
    pub initial_loss: f32,
    pub final_loss: f32,
    pub epoch_losses: Vec<f32>,
    pub trainable_params: usize,
}

/// Analytical gradient buffers matching a [`LoraMatrix`].
#[derive(Debug, Clone)]
pub struct LoraMatrixGrad {
    pub a: Vec<f32>,
    pub b: Vec<f32>,
}

impl LoraMatrixGrad {
    fn zeros_like(m: &LoraMatrix) -> Self {
        Self {
            a: vec![0.0f32; m.a.len()],
            b: vec![0.0f32; m.b.len()],
        }
    }

    fn zero(&mut self) {
        self.a.fill(0.0);
        self.b.fill(0.0);
    }
}

/// Analytical gradient buffers matching a [`LayerLora`].
#[derive(Debug, Clone)]
pub struct LayerLoraGrad {
    pub w_q: LoraMatrixGrad,
    pub w_v: LoraMatrixGrad,
    pub w_o: LoraMatrixGrad,
}

/// Analytical gradient buffers matching a [`LoraAdapter`].
#[derive(Debug, Clone)]
pub struct LoraGrads {
    pub layers: Vec<LayerLoraGrad>,
    pub lm_head: LoraMatrixGrad,
}

impl LoraGrads {
    /// Allocate zero-initialized gradient buffers shaped like `adapter`.
    pub fn zeros_like(adapter: &LoraAdapter) -> Self {
        let layers = adapter
            .layers
            .iter()
            .map(|l| LayerLoraGrad {
                w_q: LoraMatrixGrad::zeros_like(&l.w_q),
                w_v: LoraMatrixGrad::zeros_like(&l.w_v),
                w_o: LoraMatrixGrad::zeros_like(&l.w_o),
            })
            .collect();
        Self {
            layers,
            lm_head: LoraMatrixGrad::zeros_like(&adapter.lm_head),
        }
    }

    /// Reset all gradient accumulators to zero.
    pub fn zero(&mut self) {
        for l in &mut self.layers {
            l.w_q.zero();
            l.w_v.zero();
            l.w_o.zero();
        }
        self.lm_head.zero();
    }

    fn global_l2_norm(&self) -> f32 {
        let mut sum_sq = 0.0f64;
        for l in &self.layers {
            for &g in l
                .w_q
                .a
                .iter()
                .chain(l.w_q.b.iter())
                .chain(l.w_v.a.iter())
                .chain(l.w_v.b.iter())
                .chain(l.w_o.a.iter())
                .chain(l.w_o.b.iter())
            {
                sum_sq += (g as f64) * (g as f64);
            }
        }
        for &g in self.lm_head.a.iter().chain(self.lm_head.b.iter()) {
            sum_sq += (g as f64) * (g as f64);
        }
        sum_sq.sqrt() as f32
    }

    fn scale_all(&mut self, factor: f32) {
        for l in &mut self.layers {
            for g in l
                .w_q
                .a
                .iter_mut()
                .chain(l.w_q.b.iter_mut())
                .chain(l.w_v.a.iter_mut())
                .chain(l.w_v.b.iter_mut())
                .chain(l.w_o.a.iter_mut())
                .chain(l.w_o.b.iter_mut())
            {
                *g *= factor;
            }
        }
        for g in self.lm_head.a.iter_mut().chain(self.lm_head.b.iter_mut()) {
            *g *= factor;
        }
    }
}

struct DequantLayer {
    wq: Vec<f32>,
    wk: Vec<f32>,
    wv: Vec<f32>,
    wo: Vec<f32>,
    w_gate: Vec<f32>,
    w_up: Vec<f32>,
    w_down: Vec<f32>,
}

struct DequantBase {
    layers: Vec<DequantLayer>,
    lm_head: Vec<f32>,
}

impl DequantBase {
    fn from_model(model: &LlmModel) -> Self {
        let cfg = model.config();
        let dim = cfg.dim as usize;
        let kv_dim = cfg.kv_dim();
        let hidden = cfg.hidden_dim as usize;
        let vocab = cfg.vocab_size as usize;

        let layers = model
            .layers()
            .iter()
            .map(|l| DequantLayer {
                wq: dequant_matrix_q4_0(&l.wq, dim, dim),
                wk: dequant_matrix_q4_0(&l.wk, kv_dim, dim),
                wv: dequant_matrix_q4_0(&l.wv, kv_dim, dim),
                wo: dequant_matrix_q4_0(&l.wo, dim, dim),
                w_gate: dequant_matrix_q4_0(&l.w_gate, hidden, dim),
                w_up: dequant_matrix_q4_0(&l.w_up, hidden, dim),
                w_down: dequant_matrix_q4_0(&l.w_down, dim, hidden),
            })
            .collect();
        let lm_head = dequant_matrix_q4_0(model.lm_head(), vocab, dim);
        Self { layers, lm_head }
    }
}

struct LayerCache {
    x_in: Vec<f32>,         // [T * dim]
    inv_rms_attn: Vec<f32>, // [T]
    x_attn_norm: Vec<f32>,  // [T * dim]
    q: Vec<f32>,            // [T * dim] (post-RoPE)
    k: Vec<f32>,            // [T * kv_dim] (post-RoPE)
    v: Vec<f32>,            // [T * kv_dim]
    attn_probs: Vec<f32>,   // [n_heads * T * T]
    attn_out: Vec<f32>,     // [T * dim]
    x_mid: Vec<f32>,        // [T * dim]
    inv_rms_ffn: Vec<f32>,  // [T]
    gate_pre: Vec<f32>,     // [T * hidden]
    up_pre: Vec<f32>,       // [T * hidden]
}

struct PreparedSequence {
    tokens: Vec<u32>,
    target_mask: Vec<bool>,
    target_count: usize,
}

fn prepare_sequence(example: &TrainingExample, max_seq_len: usize) -> Option<PreparedSequence> {
    let total = example.prompt_tokens.len() + example.target_tokens.len();
    if max_seq_len < 2 || total < 2 || example.target_tokens.is_empty() {
        return None;
    }

    let mut tokens = Vec::with_capacity(total.min(max_seq_len));
    let prompt_len = example.prompt_tokens.len();
    if total <= max_seq_len {
        tokens.extend_from_slice(&example.prompt_tokens);
        tokens.extend_from_slice(&example.target_tokens);
        let t_len = tokens.len() - 1;
        let mut target_mask = vec![false; t_len];
        let mut target_count = 0usize;
        for (t, slot) in target_mask.iter_mut().enumerate() {
            if t + 1 >= prompt_len {
                *slot = true;
                target_count += 1;
            }
        }
        if target_count == 0 {
            return None;
        }
        Some(PreparedSequence {
            tokens,
            target_mask,
            target_count,
        })
    } else {
        // Keep the tail up to max_seq_len so target tokens are preserved.
        let drop_count = total - max_seq_len;
        tokens.extend(
            example
                .prompt_tokens
                .iter()
                .chain(example.target_tokens.iter())
                .skip(drop_count)
                .copied(),
        );
        let shifted_prompt_len = prompt_len.saturating_sub(drop_count);
        let t_len = tokens.len() - 1;
        let mut target_mask = vec![false; t_len];
        let mut target_count = 0usize;
        for (t, slot) in target_mask.iter_mut().enumerate() {
            if t + 1 >= shifted_prompt_len {
                *slot = true;
                target_count += 1;
            }
        }
        if target_count == 0 {
            return None;
        }
        Some(PreparedSequence {
            tokens,
            target_mask,
            target_count,
        })
    }
}

/// Evaluate exact masked cross-entropy loss on a single example using the
/// smooth `f32` dequantized training forward pass (useful for validation and
/// finite-difference gradient checks).
pub fn eval_example_loss(
    model: &LlmModel,
    adapter: &LoraAdapter,
    example: &TrainingExample,
    max_seq_len: usize,
) -> Result<f32, LoraError> {
    adapter.validate_for_model(model.config())?;
    let eff_max = max_seq_len.min(model.config().max_seq_len as usize);
    if eff_max < 2 {
        return Err(LoraError::InvalidConfig("max_seq_len must be >= 2"));
    }
    let seq = prepare_sequence(example, eff_max).ok_or(LoraError::EmptyDataset)?;
    let base = DequantBase::from_model(model);
    let (loss, _) = forward_and_optional_backward(model, &base, adapter, &seq, None);
    Ok(loss)
}

/// Compute exact masked cross-entropy loss and analytical LoRA gradients on a
/// single training example.
pub fn compute_example_loss_and_grads(
    model: &LlmModel,
    adapter: &LoraAdapter,
    example: &TrainingExample,
    max_seq_len: usize,
) -> Result<(f32, LoraGrads), LoraError> {
    adapter.validate_for_model(model.config())?;
    let eff_max = max_seq_len.min(model.config().max_seq_len as usize);
    if eff_max < 2 {
        return Err(LoraError::InvalidConfig("max_seq_len must be >= 2"));
    }
    let seq = prepare_sequence(example, eff_max).ok_or(LoraError::EmptyDataset)?;
    let base = DequantBase::from_model(model);
    let mut grads = LoraGrads::zeros_like(adapter);
    let (loss, _) = forward_and_optional_backward(model, &base, adapter, &seq, Some(&mut grads));
    Ok((loss, grads))
}

/// Train a LoRA adapter on `examples` using exact analytical backpropagation,
/// global L2 gradient clipping, decoupled AdamW, and cosine LR decay.
pub fn train_lora(
    model: &LlmModel,
    examples: &[TrainingExample],
    cfg: &LoraConfig,
    cancel: Option<&AtomicBool>,
    mut on_progress: impl FnMut(TrainProgress),
) -> Result<(LoraAdapter, TrainReport), LoraError> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(LoraError::Cancelled);
    }
    cfg.validate()?;
    let model_cfg = model.config();
    let eff_max_seq = cfg.max_seq_len.min(model_cfg.max_seq_len as usize);
    if eff_max_seq < 2 {
        return Err(LoraError::InvalidConfig(
            "effective max_seq_len must be >= 2",
        ));
    }

    let prepared: Vec<PreparedSequence> = examples
        .iter()
        .filter_map(|ex| prepare_sequence(ex, eff_max_seq))
        .collect();
    if prepared.is_empty() {
        return Err(LoraError::EmptyDataset);
    }

    let mut adapter = LoraAdapter::new_for_model(model_cfg, cfg.rank, cfg.alpha, cfg.seed)?;
    let base = DequantBase::from_model(model);
    let mut grads = LoraGrads::zeros_like(&adapter);
    let mut optim = AdamWState::new(&adapter);

    let total_steps = cfg
        .epochs
        .checked_mul(prepared.len())
        .ok_or(LoraError::Overflow("total training steps"))?;

    let mut step_idx = 0usize;
    let mut tokens_trained = 0usize;
    let mut epoch_losses = Vec::with_capacity(cfg.epochs);

    for epoch in 0..cfg.epochs {
        let mut epoch_loss_sum = 0.0f64;
        for seq in &prepared {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(LoraError::Cancelled);
            }

            grads.zero();
            let (loss, tok_count) =
                forward_and_optional_backward(model, &base, &adapter, seq, Some(&mut grads));

            // Guard against NaN/Inf loss or gradients before updating weights.
            let grad_norm = grads.global_l2_norm();
            if !loss.is_finite() || !grad_norm.is_finite() {
                return Err(LoraError::NonFiniteWeight("training loss or gradients"));
            }

            tokens_trained += tok_count;
            epoch_loss_sum += loss as f64;

            // Global L2 gradient norm clipping.
            if grad_norm > cfg.max_grad_norm {
                grads.scale_all(cfg.max_grad_norm / grad_norm);
            }

            // Cosine LR schedule with 10% floor.
            let lr = cosine_lr(cfg.learning_rate, step_idx, total_steps);
            optim.step(&mut adapter, &grads, lr, cfg.weight_decay);

            step_idx += 1;
            on_progress(TrainProgress {
                epoch,
                total_epochs: cfg.epochs,
                step: step_idx,
                total_steps,
                loss,
                learning_rate: lr,
            });
        }
        epoch_losses.push((epoch_loss_sum / prepared.len() as f64) as f32);
    }

    let initial_loss = epoch_losses[0];
    let final_loss = *epoch_losses.last().unwrap_or(&initial_loss);
    let trainable_params = adapter.num_trainable_params();

    Ok((
        adapter,
        TrainReport {
            epochs_completed: cfg.epochs,
            examples_used: prepared.len(),
            tokens_trained,
            initial_loss,
            final_loss,
            epoch_losses,
            trainable_params,
        },
    ))
}

fn cosine_lr(base_lr: f32, step: usize, total_steps: usize) -> f32 {
    if total_steps <= 1 {
        return base_lr;
    }
    let progress = ((step as f32) / ((total_steps - 1) as f32)).clamp(0.0, 1.0);
    let min_lr = base_lr * 0.1;
    min_lr + 0.5 * (base_lr - min_lr) * (1.0 + (std::f32::consts::PI * progress).cos())
}

fn forward_and_optional_backward(
    model: &LlmModel,
    base: &DequantBase,
    adapter: &LoraAdapter,
    seq: &PreparedSequence,
    mut grads: Option<&mut LoraGrads>,
) -> (f32, usize) {
    let cfg = model.config();
    let dim = cfg.dim as usize;
    let kv_dim = cfg.kv_dim();
    let hidden = cfg.hidden_dim as usize;
    let vocab = cfg.vocab_size as usize;
    let n_layers = cfg.n_layers as usize;
    let n_heads = cfg.n_heads as usize;
    let n_kv_heads = cfg.n_kv_heads as usize;
    let head_dim = cfg.head_dim();
    let half_dim = head_dim / 2;
    let kv_mul = n_heads / n_kv_heads;
    let eps = cfg.rms_norm_eps();
    let inv_sqrt_hd = 1.0 / (head_dim as f32).sqrt();
    let scale = adapter.scale();

    let t_len = seq.tokens.len() - 1;
    let emb_blocks = dim / QK8_0;
    let tok_embs = model.tok_embeddings();
    let rope_cos = model.rope_cos();
    let rope_sin = model.rope_sin();
    let model_layers = model.layers();

    // Initial token embeddings x[t] for t in 0..t_len.
    let mut x = vec![0.0f32; t_len * dim];
    for t in 0..t_len {
        let tok_idx = (seq.tokens[t] as usize).min(vocab - 1);
        let row = &tok_embs[tok_idx * emb_blocks..(tok_idx + 1) * emb_blocks];
        dequantize_row_q8_0(row, &mut x[t * dim..(t + 1) * dim]);
    }

    let need_backward = grads.is_some();
    let mut caches: Vec<LayerCache> = if need_backward {
        Vec::with_capacity(n_layers)
    } else {
        Vec::new()
    };

    // Single-token scratch temporaries reused across layers.
    let mut wo_out = vec![0.0f32; dim];
    let mut fn_t = vec![0.0f32; dim];
    let mut h_t = vec![0.0f32; hidden];
    let mut down_out = vec![0.0f32; dim];

    // Forward pass through all transformer layers.
    for ((m_layer, b_layer), l_lora) in model_layers
        .iter()
        .zip(base.layers.iter())
        .zip(adapter.layers.iter())
    {
        let x_in = if need_backward { x.clone() } else { Vec::new() };
        let mut inv_rms_attn = vec![0.0f32; t_len];
        let mut x_attn_norm = vec![0.0f32; t_len * dim];
        let mut q = vec![0.0f32; t_len * dim];
        let mut k = vec![0.0f32; t_len * kv_dim];
        let mut v = vec![0.0f32; t_len * kv_dim];

        for t in 0..t_len {
            let x_t = &x[t * dim..(t + 1) * dim];
            let xn_t = &mut x_attn_norm[t * dim..(t + 1) * dim];
            inv_rms_attn[t] = rmsnorm_fwd(xn_t, x_t, &m_layer.attn_norm, eps);

            let q_t = &mut q[t * dim..(t + 1) * dim];
            let k_t = &mut k[t * kv_dim..(t + 1) * kv_dim];
            let v_t = &mut v[t * kv_dim..(t + 1) * kv_dim];

            matvec_f32(q_t, &b_layer.wq, xn_t, dim, dim);
            l_lora.w_q.forward_add(xn_t, scale, q_t);

            matvec_f32(k_t, &b_layer.wk, xn_t, kv_dim, dim);

            matvec_f32(v_t, &b_layer.wv, xn_t, kv_dim, dim);
            l_lora.w_v.forward_add(xn_t, scale, v_t);

            let cos_row = &rope_cos[t * half_dim..(t + 1) * half_dim];
            let sin_row = &rope_sin[t * half_dim..(t + 1) * half_dim];
            apply_rope_fwd(q_t, n_heads, head_dim, cos_row, sin_row);
            apply_rope_fwd(k_t, n_kv_heads, head_dim, cos_row, sin_row);
        }

        // Causal GQA attention.
        let mut attn_probs = vec![0.0f32; n_heads * t_len * t_len];
        let mut attn_out = vec![0.0f32; t_len * dim];
        for h in 0..n_heads {
            let kv_h = h / kv_mul;
            for t in 0..t_len {
                let q_head = &q[t * dim + h * head_dim..t * dim + (h + 1) * head_dim];
                let probs_row =
                    &mut attn_probs[(h * t_len + t) * t_len..(h * t_len + t) * t_len + t + 1];

                let mut max_s = f32::NEG_INFINITY;
                for (j, slot) in probs_row.iter_mut().enumerate() {
                    let k_head =
                        &k[j * kv_dim + kv_h * head_dim..j * kv_dim + (kv_h + 1) * head_dim];
                    let mut dot = 0.0f32;
                    for d in 0..head_dim {
                        dot += q_head[d] * k_head[d];
                    }
                    let s = dot * inv_sqrt_hd;
                    *slot = s;
                    if s > max_s {
                        max_s = s;
                    }
                }
                let mut sum_e = 0.0f32;
                for p in probs_row.iter_mut() {
                    *p = (*p - max_s).exp();
                    sum_e += *p;
                }
                let inv_sum = if sum_e > 0.0 { 1.0 / sum_e } else { 0.0 };
                for p in probs_row.iter_mut() {
                    *p *= inv_sum;
                }

                let out_head = &mut attn_out[t * dim + h * head_dim..t * dim + (h + 1) * head_dim];
                for (j, &w) in probs_row.iter().enumerate() {
                    let v_head =
                        &v[j * kv_dim + kv_h * head_dim..j * kv_dim + (kv_h + 1) * head_dim];
                    for d in 0..head_dim {
                        out_head[d] += w * v_head[d];
                    }
                }
            }
        }

        // Output projection + residual.
        let mut x_mid = vec![0.0f32; t_len * dim];
        for t in 0..t_len {
            let ao_t = &attn_out[t * dim..(t + 1) * dim];
            matvec_f32(&mut wo_out, &b_layer.wo, ao_t, dim, dim);
            l_lora.w_o.forward_add(ao_t, scale, &mut wo_out);
            let x_t = &x[t * dim..(t + 1) * dim];
            let xm_t = &mut x_mid[t * dim..(t + 1) * dim];
            for i in 0..dim {
                xm_t[i] = x_t[i] + wo_out[i];
            }
        }

        // Pre-FFN RMSNorm + SwiGLU FFN + residual.
        let mut inv_rms_ffn = vec![0.0f32; t_len];
        let mut gate_pre = vec![0.0f32; t_len * hidden];
        let mut up_pre = vec![0.0f32; t_len * hidden];

        for t in 0..t_len {
            let xm_t = &x_mid[t * dim..(t + 1) * dim];
            inv_rms_ffn[t] = rmsnorm_fwd(&mut fn_t, xm_t, &m_layer.ffn_norm, eps);

            let g_t = &mut gate_pre[t * hidden..(t + 1) * hidden];
            let u_t = &mut up_pre[t * hidden..(t + 1) * hidden];

            matvec_f32(g_t, &b_layer.w_gate, &fn_t, hidden, dim);
            matvec_f32(u_t, &b_layer.w_up, &fn_t, hidden, dim);
            for m in 0..hidden {
                let gv = g_t[m];
                let silu = gv / (1.0 + (-gv).exp());
                h_t[m] = silu * u_t[m];
            }

            matvec_f32(&mut down_out, &b_layer.w_down, &h_t, dim, hidden);
            let x_next = &mut x[t * dim..(t + 1) * dim];
            for i in 0..dim {
                x_next[i] = xm_t[i] + down_out[i];
            }
        }

        if need_backward {
            caches.push(LayerCache {
                x_in,
                inv_rms_attn,
                x_attn_norm,
                q,
                k,
                v,
                attn_probs,
                attn_out,
                x_mid,
                inv_rms_ffn,
                gate_pre,
                up_pre,
            });
        }
    }

    // Final RMSNorm + LM Head + masked cross-entropy loss.
    let norm_final = model.norm_final();
    let mut x_final_norm = vec![0.0f32; dim];
    let mut logits = vec![0.0f32; vocab];
    let mut total_loss = 0.0f64;

    let inv_target_count = 1.0 / (seq.target_count as f32);
    let mut dx = if need_backward {
        vec![0.0f32; t_len * dim]
    } else {
        Vec::new()
    };
    let mut dx_final_norm = if need_backward {
        vec![0.0f32; dim]
    } else {
        Vec::new()
    };

    for t in 0..t_len {
        if !seq.target_mask[t] {
            continue;
        }
        let x_t = &x[t * dim..(t + 1) * dim];
        let inv_rms_final = rmsnorm_fwd(&mut x_final_norm, x_t, norm_final, eps);

        matvec_f32(&mut logits, &base.lm_head, &x_final_norm, vocab, dim);
        adapter
            .lm_head
            .forward_add(&x_final_norm, scale, &mut logits);

        let target = (seq.tokens[t + 1] as usize).min(vocab - 1);
        let max_l = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let mut sum_e = 0.0f64;
        for &lv in &logits {
            sum_e += ((lv - max_l) as f64).exp();
        }
        let log_sum_e = max_l as f64 + sum_e.ln();
        total_loss += log_sum_e - (logits[target] as f64);

        if let Some(ref mut g) = grads {
            // dlogits = (softmax(logits) - one_hot(target)) / target_count
            let inv_sum_e = (1.0 / sum_e) as f32;
            for (v_idx, lv) in logits.iter_mut().enumerate() {
                let p = (*lv - max_l).exp() * inv_sum_e;
                let diff = if v_idx == target { p - 1.0 } else { p };
                *lv = diff * inv_target_count;
            }
            // dx_final_norm = W_lm^T @ dlogits + LoRA_lm^T @ dlogits
            matvec_transpose_f32(&mut dx_final_norm, &base.lm_head, &logits, vocab, dim);
            adapter.lm_head.backward_accumulate(
                &x_final_norm,
                &logits,
                scale,
                &mut g.lm_head.a,
                &mut g.lm_head.b,
                &mut dx_final_norm,
            );
            rmsnorm_bwd_add(
                &mut dx[t * dim..(t + 1) * dim],
                &dx_final_norm,
                x_t,
                norm_final,
                inv_rms_final,
            );
        }
    }

    let mean_loss = (total_loss / (seq.target_count as f64)) as f32;

    let Some(g) = grads else {
        return (mean_loss, seq.target_count);
    };

    // Analytical backpropagation through layers L-1 down to 0.
    let mut dh_ff = vec![0.0f32; hidden];
    let mut dgate = vec![0.0f32; hidden];
    let mut dup = vec![0.0f32; hidden];
    let mut df_norm = vec![0.0f32; dim];
    let mut do_attn_all = vec![0.0f32; t_len * dim];
    let mut dq_all = vec![0.0f32; t_len * dim];
    let mut dk_all = vec![0.0f32; t_len * kv_dim];
    let mut dv_all = vec![0.0f32; t_len * kv_dim];
    let mut dp = vec![0.0f32; t_len];
    let mut ds = vec![0.0f32; t_len];
    let mut da_norm = vec![0.0f32; dim];

    for l in (0..n_layers).rev() {
        let m_layer = &model_layers[l];
        let b_layer = &base.layers[l];
        let l_lora = &adapter.layers[l];
        let l_grad = &mut g.layers[l];
        let cache = &caches[l];

        // 1. FFN backward -> dx_mid
        let mut dx_mid = dx; // residual branch starts equal to incoming dx
        for t in 0..t_len {
            let dy_ff = &dx_mid[t * dim..(t + 1) * dim];
            matvec_transpose_f32(&mut dh_ff, &b_layer.w_down, dy_ff, dim, hidden);

            let g_t = &cache.gate_pre[t * hidden..(t + 1) * hidden];
            let u_t = &cache.up_pre[t * hidden..(t + 1) * hidden];
            for m in 0..hidden {
                let gv = g_t[m];
                let sig = 1.0 / (1.0 + (-gv).exp());
                let silu = gv * sig;
                let dsilu = sig * (1.0 + gv * (1.0 - sig));
                dup[m] = dh_ff[m] * silu;
                dgate[m] = dh_ff[m] * u_t[m] * dsilu;
            }

            matvec_transpose_f32(&mut df_norm, &b_layer.w_gate, &dgate, hidden, dim);
            matvec_transpose_add_f32(&mut df_norm, &b_layer.w_up, &dup, hidden, dim);

            rmsnorm_bwd_add(
                &mut dx_mid[t * dim..(t + 1) * dim],
                &df_norm,
                &cache.x_mid[t * dim..(t + 1) * dim],
                &m_layer.ffn_norm,
                cache.inv_rms_ffn[t],
            );
        }

        // 2. Output projection (w_o + LoRA w_o) backward -> do_attn_all & residual dx_prev
        let mut dx_prev = dx_mid; // residual branch starts equal to dx_mid
        for t in 0..t_len {
            let du = &dx_prev[t * dim..(t + 1) * dim];
            let do_t = &mut do_attn_all[t * dim..(t + 1) * dim];
            matvec_transpose_f32(do_t, &b_layer.wo, du, dim, dim);
            l_lora.w_o.backward_accumulate(
                &cache.attn_out[t * dim..(t + 1) * dim],
                du,
                scale,
                &mut l_grad.w_o.a,
                &mut l_grad.w_o.b,
                do_t,
            );
        }

        // 3. Causal GQA attention backward -> dq_all, dk_all, dv_all
        dq_all.fill(0.0);
        dk_all.fill(0.0);
        dv_all.fill(0.0);
        for h in 0..n_heads {
            let kv_h = h / kv_mul;
            for t in 0..t_len {
                let do_head = &do_attn_all[t * dim + h * head_dim..t * dim + (h + 1) * head_dim];
                let probs_row =
                    &cache.attn_probs[(h * t_len + t) * t_len..(h * t_len + t) * t_len + t + 1];

                // dp[j] = dot(do_head, v[j]) and dv[j] += p[j] * do_head
                let mut dot_p_dp = 0.0f32;
                for j in 0..=t {
                    let v_head =
                        &cache.v[j * kv_dim + kv_h * head_dim..j * kv_dim + (kv_h + 1) * head_dim];
                    let dv_head = &mut dv_all
                        [j * kv_dim + kv_h * head_dim..j * kv_dim + (kv_h + 1) * head_dim];
                    let p_j = probs_row[j];
                    let mut acc = 0.0f32;
                    for d in 0..head_dim {
                        acc += do_head[d] * v_head[d];
                        dv_head[d] += p_j * do_head[d];
                    }
                    dp[j] = acc;
                    dot_p_dp += p_j * acc;
                }

                // Softmax backward: ds[j] = p[j] * (dp[j] - dot_p_dp)
                for j in 0..=t {
                    ds[j] = probs_row[j] * (dp[j] - dot_p_dp);
                }

                // Scaled dot-product backward
                let q_head = &cache.q[t * dim + h * head_dim..t * dim + (h + 1) * head_dim];
                let dq_head = &mut dq_all[t * dim + h * head_dim..t * dim + (h + 1) * head_dim];
                for j in 0..=t {
                    let ds_scaled = ds[j] * inv_sqrt_hd;
                    let k_head =
                        &cache.k[j * kv_dim + kv_h * head_dim..j * kv_dim + (kv_h + 1) * head_dim];
                    let dk_head = &mut dk_all
                        [j * kv_dim + kv_h * head_dim..j * kv_dim + (kv_h + 1) * head_dim];
                    for d in 0..head_dim {
                        dq_head[d] += ds_scaled * k_head[d];
                        dk_head[d] += ds_scaled * q_head[d];
                    }
                }
            }
        }

        // 4. RoPE backward + Q/K/V projections backward + pre-attn RMSNorm backward
        for t in 0..t_len {
            let cos_row = &rope_cos[t * half_dim..(t + 1) * half_dim];
            let sin_row = &rope_sin[t * half_dim..(t + 1) * half_dim];
            let dq_t = &mut dq_all[t * dim..(t + 1) * dim];
            let dk_t = &mut dk_all[t * kv_dim..(t + 1) * kv_dim];
            let dv_t = &dv_all[t * kv_dim..(t + 1) * kv_dim];
            apply_rope_bwd(dq_t, n_heads, head_dim, cos_row, sin_row);
            apply_rope_bwd(dk_t, n_kv_heads, head_dim, cos_row, sin_row);

            let xn_t = &cache.x_attn_norm[t * dim..(t + 1) * dim];
            matvec_transpose_f32(&mut da_norm, &b_layer.wq, dq_t, dim, dim);
            matvec_transpose_add_f32(&mut da_norm, &b_layer.wk, dk_t, kv_dim, dim);
            matvec_transpose_add_f32(&mut da_norm, &b_layer.wv, dv_t, kv_dim, dim);

            l_lora.w_q.backward_accumulate(
                xn_t,
                dq_t,
                scale,
                &mut l_grad.w_q.a,
                &mut l_grad.w_q.b,
                &mut da_norm,
            );
            l_lora.w_v.backward_accumulate(
                xn_t,
                dv_t,
                scale,
                &mut l_grad.w_v.a,
                &mut l_grad.w_v.b,
                &mut da_norm,
            );

            rmsnorm_bwd_add(
                &mut dx_prev[t * dim..(t + 1) * dim],
                &da_norm,
                &cache.x_in[t * dim..(t + 1) * dim],
                &m_layer.attn_norm,
                cache.inv_rms_attn[t],
            );
        }

        dx = dx_prev;
    }

    (mean_loss, seq.target_count)
}

// ---------------------------------------------------------------------------
// AdamW optimizer state
// ---------------------------------------------------------------------------

struct MatrixMoments {
    m_a: Vec<f32>,
    v_a: Vec<f32>,
    m_b: Vec<f32>,
    v_b: Vec<f32>,
}

impl MatrixMoments {
    fn new(mat: &LoraMatrix) -> Self {
        Self {
            m_a: vec![0.0f32; mat.a.len()],
            v_a: vec![0.0f32; mat.a.len()],
            m_b: vec![0.0f32; mat.b.len()],
            v_b: vec![0.0f32; mat.b.len()],
        }
    }

    fn update(
        &mut self,
        mat: &mut LoraMatrix,
        grad: &LoraMatrixGrad,
        lr: f32,
        weight_decay: f32,
        bc1: f32,
        bc2: f32,
    ) {
        adamw_slice(
            &mut mat.a,
            &grad.a,
            &mut self.m_a,
            &mut self.v_a,
            lr,
            weight_decay,
            bc1,
            bc2,
        );
        adamw_slice(
            &mut mat.b,
            &grad.b,
            &mut self.m_b,
            &mut self.v_b,
            lr,
            weight_decay,
            bc1,
            bc2,
        );
    }
}

struct LayerMoments {
    w_q: MatrixMoments,
    w_v: MatrixMoments,
    w_o: MatrixMoments,
}

struct AdamWState {
    step: u32,
    layers: Vec<LayerMoments>,
    lm_head: MatrixMoments,
}

impl AdamWState {
    fn new(adapter: &LoraAdapter) -> Self {
        let layers = adapter
            .layers
            .iter()
            .map(|l| LayerMoments {
                w_q: MatrixMoments::new(&l.w_q),
                w_v: MatrixMoments::new(&l.w_v),
                w_o: MatrixMoments::new(&l.w_o),
            })
            .collect();
        Self {
            step: 0,
            layers,
            lm_head: MatrixMoments::new(&adapter.lm_head),
        }
    }

    fn step(&mut self, adapter: &mut LoraAdapter, grads: &LoraGrads, lr: f32, weight_decay: f32) {
        self.step = self.step.saturating_add(1);
        let t = self.step.min(i32::MAX as u32) as i32;
        let bc1 = 1.0 - 0.9f32.powi(t);
        let bc2 = 1.0 - 0.999f32.powi(t);

        for ((lm, la), lg) in self
            .layers
            .iter_mut()
            .zip(adapter.layers.iter_mut())
            .zip(grads.layers.iter())
        {
            lm.w_q
                .update(&mut la.w_q, &lg.w_q, lr, weight_decay, bc1, bc2);
            lm.w_v
                .update(&mut la.w_v, &lg.w_v, lr, weight_decay, bc1, bc2);
            lm.w_o
                .update(&mut la.w_o, &lg.w_o, lr, weight_decay, bc1, bc2);
        }
        self.lm_head.update(
            &mut adapter.lm_head,
            &grads.lm_head,
            lr,
            weight_decay,
            bc1,
            bc2,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn adamw_slice(
    params: &mut [f32],
    grads: &[f32],
    m: &mut [f32],
    v: &mut [f32],
    lr: f32,
    weight_decay: f32,
    bc1: f32,
    bc2: f32,
) {
    const BETA1: f32 = 0.9;
    const BETA2: f32 = 0.999;
    const EPS: f32 = 1e-8;
    let wd_factor = 1.0 - lr * weight_decay;

    for i in 0..params.len() {
        let g = grads[i];
        let mi = BETA1 * m[i] + (1.0 - BETA1) * g;
        let vi = BETA2 * v[i] + (1.0 - BETA2) * g * g;
        m[i] = mi;
        v[i] = vi;
        let m_hat = mi / bc1;
        let v_hat = vi / bc2;
        params[i] = params[i] * wd_factor - lr * m_hat / (v_hat.sqrt() + EPS);
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust math & serialization helpers
// ---------------------------------------------------------------------------

fn dequant_matrix_q4_0(blocks: &[BlockQ4_0], rows: usize, cols: usize) -> Vec<f32> {
    let bpr = cols / QK4_0;
    let mut out = vec![0.0f32; rows * cols];
    for r in 0..rows {
        dequantize_row_q4_0(
            &blocks[r * bpr..(r + 1) * bpr],
            &mut out[r * cols..(r + 1) * cols],
        );
    }
    out
}

fn matvec_f32(out: &mut [f32], w: &[f32], x: &[f32], rows: usize, cols: usize) {
    debug_assert_eq!(out.len(), rows);
    debug_assert_eq!(x.len(), cols);
    debug_assert_eq!(w.len(), rows * cols);
    for (r, out_r) in out.iter_mut().enumerate() {
        let row = &w[r * cols..(r + 1) * cols];
        let mut sum = 0.0f32;
        for (&wr, &xi) in row.iter().zip(x.iter()) {
            sum += wr * xi;
        }
        *out_r = sum;
    }
}

fn matvec_transpose_f32(out: &mut [f32], w: &[f32], dy: &[f32], rows: usize, cols: usize) {
    out.fill(0.0);
    matvec_transpose_add_f32(out, w, dy, rows, cols);
}

fn matvec_transpose_add_f32(out: &mut [f32], w: &[f32], dy: &[f32], rows: usize, cols: usize) {
    debug_assert_eq!(out.len(), cols);
    debug_assert_eq!(dy.len(), rows);
    debug_assert_eq!(w.len(), rows * cols);
    for (r, &dy_r) in dy.iter().enumerate() {
        let row = &w[r * cols..(r + 1) * cols];
        for (o, &wr) in out.iter_mut().zip(row.iter()) {
            *o += dy_r * wr;
        }
    }
}

fn rmsnorm_fwd(out: &mut [f32], x: &[f32], weight: &[f32], eps: f32) -> f32 {
    let n = x.len() as f32;
    let mut ss = 0.0f32;
    for &v in x {
        ss += v * v;
    }
    let inv_rms = 1.0 / (ss / n + eps).sqrt();
    for ((o, &xi), &wi) in out.iter_mut().zip(x.iter()).zip(weight.iter()) {
        *o = xi * inv_rms * wi;
    }
    inv_rms
}

fn rmsnorm_bwd_add(dx: &mut [f32], dy: &[f32], x: &[f32], weight: &[f32], inv_rms: f32) {
    let n = x.len() as f32;
    let mut dot = 0.0f32;
    for i in 0..x.len() {
        dot += dy[i] * weight[i] * x[i];
    }
    let c = dot * inv_rms * inv_rms / n;
    for i in 0..x.len() {
        dx[i] += inv_rms * (dy[i] * weight[i] - x[i] * c);
    }
}

fn apply_rope_fwd(
    vec: &mut [f32],
    n_heads: usize,
    head_dim: usize,
    cos_row: &[f32],
    sin_row: &[f32],
) {
    let half_dim = head_dim / 2;
    for h in 0..n_heads {
        let head = &mut vec[h * head_dim..(h + 1) * head_dim];
        for p in 0..half_dim {
            let i = p * 2;
            let c = cos_row[p];
            let s = sin_row[p];
            let v0 = head[i];
            let v1 = head[i + 1];
            head[i] = v0 * c - v1 * s;
            head[i + 1] = v0 * s + v1 * c;
        }
    }
}

fn apply_rope_bwd(
    dvec: &mut [f32],
    n_heads: usize,
    head_dim: usize,
    cos_row: &[f32],
    sin_row: &[f32],
) {
    let half_dim = head_dim / 2;
    for h in 0..n_heads {
        let head = &mut dvec[h * head_dim..(h + 1) * head_dim];
        for p in 0..half_dim {
            let i = p * 2;
            let c = cos_row[p];
            let s = sin_row[p];
            let dy0 = head[i];
            let dy1 = head[i + 1];
            head[i] = dy0 * c + dy1 * s;
            head[i + 1] = -dy0 * s + dy1 * c;
        }
    }
}

fn compute_psla_checksum(header_prefix: &[u8], payload: &[u8]) -> u64 {
    let mut h = Xxh3::new();
    h.update(header_prefix);
    h.update(payload);
    h.digest()
}

fn push_f32_slice(buf: &mut Vec<u8>, vals: &[f32]) {
    for &v in vals {
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn read_u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn read_finite_f32s(
    payload: &[u8],
    cursor: &mut usize,
    count: usize,
    name: &'static str,
) -> Result<Vec<f32>, LoraError> {
    let byte_len = count
        .checked_mul(4)
        .ok_or(LoraError::Overflow("f32 slice byte length"))?;
    let end = cursor
        .checked_add(byte_len)
        .ok_or(LoraError::Overflow("payload cursor"))?;
    if end > payload.len() {
        return Err(LoraError::TooShort);
    }
    let slice = &payload[*cursor..end];
    *cursor = end;
    let mut out = Vec::with_capacity(count);
    for chunk in slice.as_chunks::<4>().0 {
        let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if !v.is_finite() {
            return Err(LoraError::NonFiniteWeight(name));
        }
        out.push(v);
    }
    Ok(out)
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        let mut z = self.0;
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_f32_unit(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32)
    }
}
