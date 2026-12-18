//! Framework-free pure-Rust Llama-style GQA decoder model.
//!
//! Features:
//! - `f16` [`KvCache`] (2× memory reduction vs `f32`)
//! - Preallocated [`ScratchArena`] (zero heap allocations during token decode)
//! - Pre-norm RMSNorm, rotary position embeddings (RoPE), Grouped-Query
//!   Attention (GQA), fused SwiGLU FFN, `Q4_0` linear projections with on-the-fly
//!   `Q8_0` activation quantization
//! - Greedy and temperature/top-p sampling with `&AtomicBool` cooperative
//!   cancellation

use crate::format::{
    AlignedBuf, FormatError, ModelConfig, PslmFile, TensorDType, TensorSpec, encode_pslm,
};
use crate::kernels::{KernelTable, active_kernels, matvec_q4_0};
use crate::lora::{LoraAdapter, LoraError};
use crate::quant::{
    BlockQ4_0, BlockQ8_0, QK4_0, QK8_0, blocks_q4_0_from_bytes, blocks_q4_0_to_bytes,
    blocks_q8_0_from_bytes, blocks_q8_0_to_bytes, dequantize_row_q8_0, f16_to_f32,
    f32_slice_from_bytes, f32_slice_to_bytes, f32_to_f16, quantize_row_q4_0, quantize_row_q8_0,
};
use std::sync::atomic::{AtomicBool, Ordering};

/// `f16` Key/Value cache for all transformer layers.
#[derive(Debug, Clone)]
pub struct KvCache {
    n_layers: usize,
    max_seq_len: usize,
    kv_dim: usize,
    k: Vec<u16>,
    v: Vec<u16>,
}

impl KvCache {
    /// Allocate a zeroed `f16` KV cache for `config`.
    pub fn new(config: &ModelConfig) -> Self {
        let n_layers = config.n_layers as usize;
        let max_seq_len = config.max_seq_len as usize;
        let kv_dim = config.kv_dim();
        let total = n_layers
            .checked_mul(max_seq_len)
            .and_then(|v| v.checked_mul(kv_dim))
            .expect("KvCache dimensions overflow usize");
        Self {
            n_layers,
            max_seq_len,
            kv_dim,
            k: vec![0u16; total],
            v: vec![0u16; total],
        }
    }

    /// Reset cache contents without reallocating.
    pub fn clear(&mut self) {
        self.k.fill(0);
        self.v.fill(0);
    }

    #[inline]
    pub fn max_seq_len(&self) -> usize {
        self.max_seq_len
    }

    #[inline]
    fn slot_offset(&self, layer: usize, pos: usize) -> usize {
        debug_assert!(layer < self.n_layers);
        debug_assert!(pos < self.max_seq_len);
        (layer * self.max_seq_len + pos) * self.kv_dim
    }

    #[inline]
    fn store_kv(&mut self, layer: usize, pos: usize, k_src: &[f32], v_src: &[f32]) {
        let off = self.slot_offset(layer, pos);
        let k_dst = &mut self.k[off..off + self.kv_dim];
        let v_dst = &mut self.v[off..off + self.kv_dim];
        for i in 0..self.kv_dim {
            k_dst[i] = f32_to_f16(k_src[i]);
            v_dst[i] = f32_to_f16(v_src[i]);
        }
    }

    #[inline]
    fn key_slice(&self, layer: usize, pos: usize, kv_head: usize, head_dim: usize) -> &[u16] {
        let off = self.slot_offset(layer, pos) + kv_head * head_dim;
        &self.k[off..off + head_dim]
    }

    #[inline]
    fn val_slice(&self, layer: usize, pos: usize, kv_head: usize, head_dim: usize) -> &[u16] {
        let off = self.slot_offset(layer, pos) + kv_head * head_dim;
        &self.v[off..off + head_dim]
    }
}

/// Preallocated activation workspace so token decode performs zero allocations.
#[derive(Debug, Clone)]
pub struct ScratchArena {
    pub x: Vec<f32>,
    pub xb: Vec<f32>,
    pub xb2: Vec<f32>,
    pub q: Vec<f32>,
    pub k: Vec<f32>,
    pub v: Vec<f32>,
    pub att: Vec<f32>,
    pub hb: Vec<f32>,
    pub hb2: Vec<f32>,
    pub logits: Vec<f32>,
    pub q8_dim: Vec<BlockQ8_0>,
    pub q8_hidden: Vec<BlockQ8_0>,
}

impl ScratchArena {
    /// Allocate scratch buffers sized for `config`.
    pub fn new(config: &ModelConfig) -> Self {
        let dim = config.dim as usize;
        let kv_dim = config.kv_dim();
        let hidden = config.hidden_dim as usize;
        let max_seq = config.max_seq_len as usize;
        let vocab = config.vocab_size as usize;

        Self {
            x: vec![0.0; dim],
            xb: vec![0.0; dim],
            xb2: vec![0.0; dim],
            q: vec![0.0; dim],
            k: vec![0.0; kv_dim],
            v: vec![0.0; kv_dim],
            att: vec![0.0; max_seq],
            hb: vec![0.0; hidden],
            hb2: vec![0.0; hidden],
            logits: vec![0.0; vocab],
            q8_dim: vec![BlockQ8_0::default(); dim / QK8_0],
            q8_hidden: vec![BlockQ8_0::default(); hidden / QK8_0],
        }
    }
}

/// Quantized weights for a single GQA transformer decoder block.
#[derive(Debug, Clone)]
pub struct LayerWeights {
    pub attn_norm: Vec<f32>,
    pub wq: Vec<BlockQ4_0>,
    pub wk: Vec<BlockQ4_0>,
    pub wv: Vec<BlockQ4_0>,
    pub wo: Vec<BlockQ4_0>,
    pub ffn_norm: Vec<f32>,
    pub w_gate: Vec<BlockQ4_0>,
    pub w_up: Vec<BlockQ4_0>,
    pub w_down: Vec<BlockQ4_0>,
}

/// Sampling and stopping configuration for text generation.
#[derive(Debug, Clone)]
pub struct GenerateConfig {
    pub max_new_tokens: usize,
    /// `<= 0.0` selects deterministic greedy argmax decoding.
    pub temperature: f32,
    /// Nucleus sampling cutoff in `(0.0, 1.0]` when `temperature > 0.0`.
    pub top_p: f32,
    pub seed: u64,
}

impl Default for GenerateConfig {
    fn default() -> Self {
        Self {
            max_new_tokens: 128,
            temperature: 0.0,
            top_p: 0.9,
            seed: 42,
        }
    }
}

/// Result of an autoregressive generation run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerateOutput {
    pub tokens: Vec<u32>,
    pub cancelled: bool,
    pub stopped_on_eos: bool,
}

/// Quantized Llama-style GQA decoder model.
#[derive(Debug)]
pub struct LlmModel {
    config: ModelConfig,
    tok_embeddings: Vec<BlockQ8_0>,
    layers: Vec<LayerWeights>,
    norm_final: Vec<f32>,
    lm_head: Vec<BlockQ4_0>,
    rope_cos: Vec<f32>,
    rope_sin: Vec<f32>,
    kernels: &'static KernelTable,
    lora: Option<LoraAdapter>,
}

impl LlmModel {
    /// Return the model's architecture configuration.
    #[inline]
    pub fn config(&self) -> &ModelConfig {
        &self.config
    }

    /// Return the active kernel dispatch table.
    #[inline]
    pub fn kernels(&self) -> &'static KernelTable {
        self.kernels
    }

    /// Return read-only access to the quantized token embedding table.
    #[inline]
    pub fn tok_embeddings(&self) -> &[BlockQ8_0] {
        &self.tok_embeddings
    }

    /// Return read-only access to the transformer layer weights.
    #[inline]
    pub fn layers(&self) -> &[LayerWeights] {
        &self.layers
    }

    /// Return read-only access to the final RMSNorm weights.
    #[inline]
    pub fn norm_final(&self) -> &[f32] {
        &self.norm_final
    }

    /// Return read-only access to the quantized LM head projection weights.
    #[inline]
    pub fn lm_head(&self) -> &[BlockQ4_0] {
        &self.lm_head
    }

    /// Return read-only access to the precomputed RoPE cosine table.
    #[inline]
    pub fn rope_cos(&self) -> &[f32] {
        &self.rope_cos
    }

    /// Return read-only access to the precomputed RoPE sine table.
    #[inline]
    pub fn rope_sin(&self) -> &[f32] {
        &self.rope_sin
    }

    /// Attach or detach a validated [`LoraAdapter`] for inference.
    pub fn set_lora(&mut self, adapter: Option<LoraAdapter>) -> Result<(), LoraError> {
        if let Some(ref a) = adapter {
            a.validate_for_model(&self.config)?;
        }
        self.lora = adapter;
        Ok(())
    }

    /// Return a reference to the currently attached [`LoraAdapter`], if any.
    #[inline]
    pub fn lora(&self) -> Option<&LoraAdapter> {
        self.lora.as_ref()
    }

    /// Return `true` when a [`LoraAdapter`] is attached to this model.
    #[inline]
    pub fn has_lora(&self) -> bool {
        self.lora.is_some()
    }

    /// Override the kernel dispatch table (useful for differential testing and
    /// benchmarking scalar vs SIMD).
    pub fn with_kernels(mut self, kernels: &'static KernelTable) -> Self {
        self.kernels = kernels;
        self
    }

    /// Build a deterministic synthetic model with pseudo-random quantized
    /// weights for end-to-end testing and throughput benchmarking.
    pub fn new_synthetic(config: ModelConfig, seed: u64) -> Result<Self, FormatError> {
        config.validate()?;
        let mut rng = SplitMix64::new(seed);
        let dim = config.dim as usize;
        let kv_dim = config.kv_dim();
        let hidden = config.hidden_dim as usize;
        let vocab = config.vocab_size as usize;

        let tok_embeddings = synth_q8_matrix(&mut rng, vocab, dim, 0.05);
        let mut layers = Vec::with_capacity(config.n_layers as usize);
        for _ in 0..config.n_layers {
            layers.push(LayerWeights {
                attn_norm: vec![1.0f32; dim],
                wq: synth_q4_matrix(&mut rng, dim, dim, 0.04),
                wk: synth_q4_matrix(&mut rng, kv_dim, dim, 0.04),
                wv: synth_q4_matrix(&mut rng, kv_dim, dim, 0.04),
                wo: synth_q4_matrix(&mut rng, dim, dim, 0.04),
                ffn_norm: vec![1.0f32; dim],
                w_gate: synth_q4_matrix(&mut rng, hidden, dim, 0.04),
                w_up: synth_q4_matrix(&mut rng, hidden, dim, 0.04),
                w_down: synth_q4_matrix(&mut rng, dim, hidden, 0.04),
            });
        }
        let norm_final = vec![1.0f32; dim];
        let lm_head = synth_q4_matrix(&mut rng, vocab, dim, 0.04);
        let (rope_cos, rope_sin) = precompute_rope_tables(
            config.max_seq_len as usize,
            config.head_dim(),
            config.rope_theta(),
        );

        Ok(Self {
            config,
            tok_embeddings,
            layers,
            norm_final,
            lm_head,
            rope_cos,
            rope_sin,
            kernels: active_kernels(),
            lora: None,
        })
    }

    /// Serialize this model into a 64-byte-aligned `.pslm` binary container.
    pub fn to_pslm(&self) -> Result<AlignedBuf, FormatError> {
        let dim = self.config.dim;
        let kv_dim = self.config.kv_dim() as u32;
        let hidden = self.config.hidden_dim;
        let vocab = self.config.vocab_size;

        let mut owned: Vec<(String, TensorDType, [u32; 2], Vec<u8>)> = Vec::new();
        owned.push((
            "tok_emb".to_string(),
            TensorDType::Q8_0,
            [vocab, dim],
            blocks_q8_0_to_bytes(&self.tok_embeddings),
        ));

        for (i, layer) in self.layers.iter().enumerate() {
            owned.push((
                format!("l{i}.attn_norm"),
                TensorDType::F32,
                [dim, 1],
                f32_slice_to_bytes(&layer.attn_norm),
            ));
            owned.push((
                format!("l{i}.wq"),
                TensorDType::Q4_0,
                [dim, dim],
                blocks_q4_0_to_bytes(&layer.wq),
            ));
            owned.push((
                format!("l{i}.wk"),
                TensorDType::Q4_0,
                [kv_dim, dim],
                blocks_q4_0_to_bytes(&layer.wk),
            ));
            owned.push((
                format!("l{i}.wv"),
                TensorDType::Q4_0,
                [kv_dim, dim],
                blocks_q4_0_to_bytes(&layer.wv),
            ));
            owned.push((
                format!("l{i}.wo"),
                TensorDType::Q4_0,
                [dim, dim],
                blocks_q4_0_to_bytes(&layer.wo),
            ));
            owned.push((
                format!("l{i}.ffn_norm"),
                TensorDType::F32,
                [dim, 1],
                f32_slice_to_bytes(&layer.ffn_norm),
            ));
            owned.push((
                format!("l{i}.w_gate"),
                TensorDType::Q4_0,
                [hidden, dim],
                blocks_q4_0_to_bytes(&layer.w_gate),
            ));
            owned.push((
                format!("l{i}.w_up"),
                TensorDType::Q4_0,
                [hidden, dim],
                blocks_q4_0_to_bytes(&layer.w_up),
            ));
            owned.push((
                format!("l{i}.w_down"),
                TensorDType::Q4_0,
                [dim, hidden],
                blocks_q4_0_to_bytes(&layer.w_down),
            ));
        }

        owned.push((
            "norm_final".to_string(),
            TensorDType::F32,
            [dim, 1],
            f32_slice_to_bytes(&self.norm_final),
        ));
        owned.push((
            "lm_head".to_string(),
            TensorDType::Q4_0,
            [vocab, dim],
            blocks_q4_0_to_bytes(&self.lm_head),
        ));

        let specs: Vec<TensorSpec<'_>> = owned
            .iter()
            .map(|(name, dtype, dims, data)| TensorSpec {
                name: name.as_str(),
                dtype: *dtype,
                dims: *dims,
                data: data.as_slice(),
            })
            .collect();

        encode_pslm(&self.config, &specs)
    }

    /// Load a validated [`PslmFile`] into an executable [`LlmModel`].
    pub fn from_pslm(file: &PslmFile) -> Result<Self, FormatError> {
        let config = file.config.clone();
        config.validate()?;
        let dim = config.dim as usize;
        let kv_dim = config.kv_dim();
        let hidden = config.hidden_dim as usize;
        let vocab = config.vocab_size as usize;

        let tok_emb_blocks = vocab
            .checked_mul(dim / QK8_0)
            .ok_or(FormatError::InvalidConfig("tok_emb size overflow"))?;
        let dim_q4_blocks = dim
            .checked_mul(dim / QK4_0)
            .ok_or(FormatError::InvalidConfig("wq/wo size overflow"))?;
        let kv_q4_blocks = kv_dim
            .checked_mul(dim / QK4_0)
            .ok_or(FormatError::InvalidConfig("wk/wv size overflow"))?;
        let gate_up_blocks = hidden
            .checked_mul(dim / QK4_0)
            .ok_or(FormatError::InvalidConfig("w_gate/w_up size overflow"))?;
        let down_blocks = dim
            .checked_mul(hidden / QK4_0)
            .ok_or(FormatError::InvalidConfig("w_down size overflow"))?;
        let lm_head_blocks = vocab
            .checked_mul(dim / QK4_0)
            .ok_or(FormatError::InvalidConfig("lm_head size overflow"))?;

        let tok_embeddings = load_q8_tensor(file, "tok_emb", tok_emb_blocks)?;
        let mut layers = Vec::with_capacity(config.n_layers as usize);
        for i in 0..config.n_layers as usize {
            layers.push(LayerWeights {
                attn_norm: load_f32_tensor(file, &format!("l{i}.attn_norm"), dim)?,
                wq: load_q4_tensor(file, &format!("l{i}.wq"), dim_q4_blocks)?,
                wk: load_q4_tensor(file, &format!("l{i}.wk"), kv_q4_blocks)?,
                wv: load_q4_tensor(file, &format!("l{i}.wv"), kv_q4_blocks)?,
                wo: load_q4_tensor(file, &format!("l{i}.wo"), dim_q4_blocks)?,
                ffn_norm: load_f32_tensor(file, &format!("l{i}.ffn_norm"), dim)?,
                w_gate: load_q4_tensor(file, &format!("l{i}.w_gate"), gate_up_blocks)?,
                w_up: load_q4_tensor(file, &format!("l{i}.w_up"), gate_up_blocks)?,
                w_down: load_q4_tensor(file, &format!("l{i}.w_down"), down_blocks)?,
            });
        }
        let norm_final = load_f32_tensor(file, "norm_final", dim)?;
        let lm_head = load_q4_tensor(file, "lm_head", lm_head_blocks)?;
        let (rope_cos, rope_sin) = precompute_rope_tables(
            config.max_seq_len as usize,
            config.head_dim(),
            config.rope_theta(),
        );

        Ok(Self {
            config,
            tok_embeddings,
            layers,
            norm_final,
            lm_head,
            rope_cos,
            rope_sin,
            kernels: active_kernels(),
            lora: None,
        })
    }

    /// Run a single-token GQA decoder forward pass at sequence position `pos`.
    ///
    /// Writes output logits into `scratch.logits` and returns a slice view.
    /// Performs zero heap allocations.
    pub fn forward_token<'a>(
        &self,
        token: u32,
        pos: usize,
        kv: &mut KvCache,
        scratch: &'a mut ScratchArena,
    ) -> &'a [f32] {
        assert!(
            pos < self.config.max_seq_len as usize,
            "sequence position {pos} exceeds max_seq_len {}",
            self.config.max_seq_len
        );
        let dim = self.config.dim as usize;
        let kv_dim = self.config.kv_dim();
        let hidden = self.config.hidden_dim as usize;
        let n_heads = self.config.n_heads as usize;
        let n_kv_heads = self.config.n_kv_heads as usize;
        let head_dim = self.config.head_dim();
        let kv_mul = n_heads / n_kv_heads;
        let eps = self.config.rms_norm_eps();
        let half_dim = head_dim / 2;
        let rope_row = pos * half_dim;
        let cos_row = &self.rope_cos[rope_row..rope_row + half_dim];
        let sin_row = &self.rope_sin[rope_row..rope_row + half_dim];

        let tok_idx = (token as usize).min(self.config.vocab_size as usize - 1);
        let emb_blocks = dim / QK8_0;
        let emb_row = &self.tok_embeddings[tok_idx * emb_blocks..(tok_idx + 1) * emb_blocks];
        dequantize_row_q8_0(emb_row, &mut scratch.x);

        let inv_sqrt_hd = 1.0 / (head_dim as f32).sqrt();

        for (layer_idx, layer) in self.layers.iter().enumerate() {
            // 1. Pre-attention RMSNorm + quantize activations once for Q/K/V.
            (self.kernels.rmsnorm)(&mut scratch.xb, &scratch.x, &layer.attn_norm, eps);
            quantize_row_q8_0(&scratch.xb, &mut scratch.q8_dim);

            // 2. Q, K, V projections (+ optional LoRA deltas on Q and V).
            matvec_q4_0(
                self.kernels,
                &mut scratch.q,
                &layer.wq,
                &scratch.q8_dim,
                dim,
                dim,
            );
            matvec_q4_0(
                self.kernels,
                &mut scratch.k,
                &layer.wk,
                &scratch.q8_dim,
                kv_dim,
                dim,
            );
            matvec_q4_0(
                self.kernels,
                &mut scratch.v,
                &layer.wv,
                &scratch.q8_dim,
                kv_dim,
                dim,
            );
            if let Some(ref lora) = self.lora {
                let scale = lora.scale();
                let l_lora = &lora.layers[layer_idx];
                l_lora.w_q.forward_add(&scratch.xb, scale, &mut scratch.q);
                l_lora.w_v.forward_add(&scratch.xb, scale, &mut scratch.v);
            }

            // 3. Rotary position embeddings on Q and K.
            apply_rope(&mut scratch.q, n_heads, head_dim, cos_row, sin_row);
            apply_rope(&mut scratch.k, n_kv_heads, head_dim, cos_row, sin_row);

            // 4. Store K and V in f16 KV cache.
            kv.store_kv(layer_idx, pos, &scratch.k, &scratch.v);

            // 5. Grouped-Query Attention (causal over 0..=pos).
            scratch.xb.fill(0.0);
            let seq_len = pos + 1;
            for h in 0..n_heads {
                let q_head = &scratch.q[h * head_dim..(h + 1) * head_dim];
                let kv_h = h / kv_mul;
                let att_scores = &mut scratch.att[..seq_len];

                for (t, score_slot) in att_scores.iter_mut().enumerate() {
                    let k_t = kv.key_slice(layer_idx, t, kv_h, head_dim);
                    let mut dot = 0.0f32;
                    for d in 0..head_dim {
                        dot += q_head[d] * f16_to_f32(k_t[d]);
                    }
                    *score_slot = dot * inv_sqrt_hd;
                }

                softmax_in_place(att_scores);

                let out_head = &mut scratch.xb[h * head_dim..(h + 1) * head_dim];
                for (t, &weight) in att_scores.iter().enumerate() {
                    let v_t = kv.val_slice(layer_idx, t, kv_h, head_dim);
                    for d in 0..head_dim {
                        out_head[d] += weight * f16_to_f32(v_t[d]);
                    }
                }
            }

            // 6. Output projection (+ optional LoRA delta on w_o) + residual connection.
            quantize_row_q8_0(&scratch.xb, &mut scratch.q8_dim);
            matvec_q4_0(
                self.kernels,
                &mut scratch.xb2,
                &layer.wo,
                &scratch.q8_dim,
                dim,
                dim,
            );
            if let Some(ref lora) = self.lora {
                lora.layers[layer_idx]
                    .w_o
                    .forward_add(&scratch.xb, lora.scale(), &mut scratch.xb2);
            }
            for (xi, &o) in scratch.x.iter_mut().zip(scratch.xb2.iter()) {
                *xi += o;
            }

            // 7. Pre-FFN RMSNorm + SwiGLU FFN + residual connection.
            (self.kernels.rmsnorm)(&mut scratch.xb, &scratch.x, &layer.ffn_norm, eps);
            quantize_row_q8_0(&scratch.xb, &mut scratch.q8_dim);

            matvec_q4_0(
                self.kernels,
                &mut scratch.hb,
                &layer.w_gate,
                &scratch.q8_dim,
                hidden,
                dim,
            );
            matvec_q4_0(
                self.kernels,
                &mut scratch.hb2,
                &layer.w_up,
                &scratch.q8_dim,
                hidden,
                dim,
            );
            (self.kernels.swiglu_silu_mul)(&mut scratch.hb, &scratch.hb2);

            quantize_row_q8_0(&scratch.hb, &mut scratch.q8_hidden);
            matvec_q4_0(
                self.kernels,
                &mut scratch.xb,
                &layer.w_down,
                &scratch.q8_hidden,
                dim,
                hidden,
            );
            for (xi, &o) in scratch.x.iter_mut().zip(scratch.xb.iter()) {
                *xi += o;
            }
        }

        // Final RMSNorm + LM head projection (+ optional LoRA delta).
        (self.kernels.rmsnorm)(&mut scratch.xb, &scratch.x, &self.norm_final, eps);
        quantize_row_q8_0(&scratch.xb, &mut scratch.q8_dim);
        matvec_q4_0(
            self.kernels,
            &mut scratch.logits,
            &self.lm_head,
            &scratch.q8_dim,
            self.config.vocab_size as usize,
            dim,
        );
        if let Some(ref lora) = self.lora {
            lora.lm_head
                .forward_add(&scratch.xb, lora.scale(), &mut scratch.logits);
        }

        &scratch.logits
    }

    /// Run prefill + autoregressive decode with cooperative `&AtomicBool`
    /// cancellation.
    pub fn generate(
        &self,
        prompt_tokens: &[u32],
        cfg: &GenerateConfig,
        cancel: &AtomicBool,
    ) -> GenerateOutput {
        let mut kv = KvCache::new(&self.config);
        let mut scratch = ScratchArena::new(&self.config);
        let mut rng = SplitMix64::new(cfg.seed);

        let max_seq = self.config.max_seq_len as usize;
        let mut tokens = Vec::with_capacity(cfg.max_new_tokens);

        if prompt_tokens.is_empty() || cfg.max_new_tokens == 0 || max_seq == 0 {
            return GenerateOutput {
                tokens,
                cancelled: cancel.load(Ordering::Relaxed),
                stopped_on_eos: false,
            };
        }

        // Prefill prompt tokens, reserving budget for `max_new_tokens` by
        // keeping the prompt tail (which preserves `<|summarize|>\n`) when the
        // prompt exceeds `max_seq - max_new_tokens`.
        let prompt_budget = max_seq.saturating_sub(cfg.max_new_tokens).max(1);
        let prefill_slice = if prompt_tokens.len() > prompt_budget {
            &prompt_tokens[prompt_tokens.len() - prompt_budget..]
        } else {
            prompt_tokens
        };
        let mut pos = 0usize;
        for &tok in prefill_slice {
            if cancel.load(Ordering::Relaxed) {
                return GenerateOutput {
                    tokens,
                    cancelled: true,
                    stopped_on_eos: false,
                };
            }
            let _ = self.forward_token(tok, pos, &mut kv, &mut scratch);
            pos += 1;
        }

        // Autoregressive decode loop.
        for _ in 0..cfg.max_new_tokens {
            if cancel.load(Ordering::Relaxed) {
                return GenerateOutput {
                    tokens,
                    cancelled: true,
                    stopped_on_eos: false,
                };
            }
            let next_tok = sample_logits(&scratch.logits, cfg.temperature, cfg.top_p, &mut rng);
            if next_tok == self.config.eos_token_id {
                return GenerateOutput {
                    tokens,
                    cancelled: false,
                    stopped_on_eos: true,
                };
            }
            tokens.push(next_tok);

            if pos >= max_seq {
                break;
            }
            let _ = self.forward_token(next_tok, pos, &mut kv, &mut scratch);
            pos += 1;
        }

        GenerateOutput {
            tokens,
            cancelled: false,
            stopped_on_eos: false,
        }
    }
}

fn precompute_rope_tables(max_seq_len: usize, head_dim: usize, theta: f32) -> (Vec<f32>, Vec<f32>) {
    let half_dim = head_dim / 2;
    let hd_f = head_dim as f32;
    let inv_freqs: Vec<f32> = (0..half_dim)
        .map(|p| 1.0 / theta.powf(((p * 2) as f32) / hd_f))
        .collect();

    let total = max_seq_len
        .checked_mul(half_dim)
        .expect("RoPE table dimensions overflow usize");
    let mut cos = vec![0.0f32; total];
    let mut sin = vec![0.0f32; total];

    for pos in 0..max_seq_len {
        let pos_f = pos as f32;
        let row = pos * half_dim;
        for (p, &freq) in inv_freqs.iter().enumerate() {
            let (sin_a, cos_a) = (pos_f * freq).sin_cos();
            cos[row + p] = cos_a;
            sin[row + p] = sin_a;
        }
    }
    (cos, sin)
}

fn apply_rope(vec: &mut [f32], n_heads: usize, head_dim: usize, cos_row: &[f32], sin_row: &[f32]) {
    let half_dim = head_dim / 2;
    debug_assert_eq!(cos_row.len(), half_dim);
    debug_assert_eq!(sin_row.len(), half_dim);
    for h in 0..n_heads {
        let head = &mut vec[h * head_dim..(h + 1) * head_dim];
        for p in 0..half_dim {
            let i = p * 2;
            let cos_a = cos_row[p];
            let sin_a = sin_row[p];
            let v0 = head[i];
            let v1 = head[i + 1];
            head[i] = v0 * cos_a - v1 * sin_a;
            head[i + 1] = v0 * sin_a + v1 * cos_a;
        }
    }
}

fn softmax_in_place(x: &mut [f32]) {
    if x.is_empty() {
        return;
    }
    let mut max_val = f32::NEG_INFINITY;
    for &v in x.iter() {
        if v > max_val {
            max_val = v;
        }
    }
    let mut sum = 0.0f32;
    for v in x.iter_mut() {
        *v = (*v - max_val).exp();
        sum += *v;
    }
    let inv = if sum > 0.0 { 1.0 / sum } else { 0.0 };
    for v in x.iter_mut() {
        *v *= inv;
    }
}

fn sample_logits(logits: &[f32], temperature: f32, top_p: f32, rng: &mut SplitMix64) -> u32 {
    if !temperature.is_finite() || temperature <= 1e-6 || logits.len() <= 1 {
        let mut best_idx = 0usize;
        let mut best_val = f32::NEG_INFINITY;
        for (i, &v) in logits.iter().enumerate() {
            if v > best_val {
                best_val = v;
                best_idx = i;
            }
        }
        return best_idx as u32;
    }

    let inv_t = 1.0 / temperature;
    let mut probs: Vec<(usize, f32)> = logits
        .iter()
        .enumerate()
        .map(|(i, &v)| (i, v * inv_t))
        .collect();
    let max_v = probs
        .iter()
        .map(|&(_, v)| v)
        .fold(f32::NEG_INFINITY, f32::max);
    let mut sum = 0.0f32;
    for (_, p) in &mut probs {
        *p = (*p - max_v).exp();
        sum += *p;
    }
    let inv_sum = if sum > 0.0 { 1.0 / sum } else { 0.0 };
    for (_, p) in &mut probs {
        *p *= inv_sum;
    }

    if top_p < 1.0 {
        probs.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut cum = 0.0f32;
        let mut cutoff = probs.len();
        for (idx, &(_, p)) in probs.iter().enumerate() {
            cum += p;
            if cum >= top_p {
                cutoff = idx + 1;
                break;
            }
        }
        probs.truncate(cutoff);
        let renorm: f32 = probs.iter().map(|&(_, p)| p).sum();
        if renorm > 0.0 {
            for (_, p) in &mut probs {
                *p /= renorm;
            }
        }
    }

    let r = rng.next_f32_unit();
    let mut cdf = 0.0f32;
    for &(idx, p) in &probs {
        cdf += p;
        if r <= cdf {
            return idx as u32;
        }
    }
    probs.last().map_or(0, |&(idx, _)| idx as u32)
}

fn load_f32_tensor(
    file: &PslmFile,
    name: &str,
    expected_len: usize,
) -> Result<Vec<f32>, FormatError> {
    let (entry, bytes) = file.tensor_bytes(name)?;
    if entry.dtype != TensorDType::F32 {
        return Err(FormatError::InvalidDType(entry.dtype as u32));
    }
    let expected_bytes = expected_len
        .checked_mul(4)
        .ok_or_else(|| FormatError::TensorOutOfBounds(name.to_string()))?;
    if bytes.len() != expected_bytes {
        return Err(FormatError::TensorSizeMismatch {
            name: name.to_string(),
            expected: expected_bytes,
            actual: bytes.len(),
        });
    }
    f32_slice_from_bytes(bytes).ok_or_else(|| FormatError::TensorSizeMismatch {
        name: name.to_string(),
        expected: expected_bytes,
        actual: bytes.len(),
    })
}

fn load_q4_tensor(
    file: &PslmFile,
    name: &str,
    expected_blocks: usize,
) -> Result<Vec<BlockQ4_0>, FormatError> {
    let (entry, bytes) = file.tensor_bytes(name)?;
    if entry.dtype != TensorDType::Q4_0 {
        return Err(FormatError::InvalidDType(entry.dtype as u32));
    }
    let expected_bytes = expected_blocks
        .checked_mul(std::mem::size_of::<BlockQ4_0>())
        .ok_or_else(|| FormatError::TensorOutOfBounds(name.to_string()))?;
    if bytes.len() != expected_bytes {
        return Err(FormatError::TensorSizeMismatch {
            name: name.to_string(),
            expected: expected_bytes,
            actual: bytes.len(),
        });
    }
    blocks_q4_0_from_bytes(bytes).ok_or_else(|| FormatError::TensorSizeMismatch {
        name: name.to_string(),
        expected: expected_bytes,
        actual: bytes.len(),
    })
}

fn load_q8_tensor(
    file: &PslmFile,
    name: &str,
    expected_blocks: usize,
) -> Result<Vec<BlockQ8_0>, FormatError> {
    let (entry, bytes) = file.tensor_bytes(name)?;
    if entry.dtype != TensorDType::Q8_0 {
        return Err(FormatError::InvalidDType(entry.dtype as u32));
    }
    let expected_bytes = expected_blocks
        .checked_mul(std::mem::size_of::<BlockQ8_0>())
        .ok_or_else(|| FormatError::TensorOutOfBounds(name.to_string()))?;
    if bytes.len() != expected_bytes {
        return Err(FormatError::TensorSizeMismatch {
            name: name.to_string(),
            expected: expected_bytes,
            actual: bytes.len(),
        });
    }
    blocks_q8_0_from_bytes(bytes).ok_or_else(|| FormatError::TensorSizeMismatch {
        name: name.to_string(),
        expected: expected_bytes,
        actual: bytes.len(),
    })
}

fn synth_q4_matrix(rng: &mut SplitMix64, rows: usize, cols: usize, scale: f32) -> Vec<BlockQ4_0> {
    let blocks_per_row = cols / QK4_0;
    let mut out = vec![BlockQ4_0::default(); rows * blocks_per_row];
    let mut row_f32 = vec![0.0f32; cols];
    for r in 0..rows {
        for v in &mut row_f32 {
            *v = (rng.next_f32_unit() * 2.0 - 1.0) * scale;
        }
        quantize_row_q4_0(
            &row_f32,
            &mut out[r * blocks_per_row..(r + 1) * blocks_per_row],
        );
    }
    out
}

fn synth_q8_matrix(rng: &mut SplitMix64, rows: usize, cols: usize, scale: f32) -> Vec<BlockQ8_0> {
    let blocks_per_row = cols / QK8_0;
    let mut out = vec![BlockQ8_0::default(); rows * blocks_per_row];
    let mut row_f32 = vec![0.0f32; cols];
    for r in 0..rows {
        for v in &mut row_f32 {
            *v = (rng.next_f32_unit() * 2.0 - 1.0) * scale;
        }
        quantize_row_q8_0(
            &row_f32,
            &mut out[r * blocks_per_row..(r + 1) * blocks_per_row],
        );
    }
    out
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
        // Uniform in [0, 1).
        ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32)
    }
}
