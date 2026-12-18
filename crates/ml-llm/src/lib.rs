//! Framework-free pure-Rust quantized LLM engine and root-cause plan summarizer
//! for `pg-plansight`.
//!
//! Provides:
//! - Deterministic prompt serialization ([`prompt::serialize_plan_prompt`])
//! - Deterministic causal-chain template baseline ([`template_baseline::summarize_template`])
//! - Automated grounding verification ([`eval::GroundingVerifier`])
//! - `Q4_0`/`Q8_0` quantization and IEEE-754 `f16` primitives ([`quant`])
//! - 64-byte-aligned `.pslm` container format with `xxh3_64` checksums ([`format`])
//! - Runtime-dispatched SIMD kernels (`AVX2+FMA`, `NEON`, scalar fallback) ([`kernels`])
//! - Minimal pure-Rust byte-level BPE tokenizer ([`tokenizer::BpeTokenizer`])
//! - Complete GQA Llama-style quantized decoder with `f16` KV cache and
//!   zero-allocation decode arena ([`model::LlmModel`])

pub mod eval;
pub mod format;
pub mod kernels;
pub mod lora;
pub mod model;
pub mod prompt;
pub mod quant;
pub mod template_baseline;
pub mod tokenizer;

pub use eval::{GroundingReport, GroundingVerifier};
pub use format::{
    AlignedBuf, FormatError, ModelConfig, PSLM_MAGIC, PslmFile, TensorDType, TensorEntry,
    TensorSpec, decode_pslm, encode_pslm,
};
pub use kernels::{KernelTable, active_kernels, matvec_q4_0, matvec_q8_0, portable_kernels};
pub use lora::{
    LayerLora, LayerLoraGrad, LoraAdapter, LoraConfig, LoraError, LoraGrads, LoraMatrix,
    LoraMatrixGrad, MAX_LORA_RANK, PSLA_HEADER_SIZE, PSLA_MAGIC, TrainProgress, TrainReport,
    TrainingExample, compute_example_loss_and_grads, decode_psla, encode_psla, eval_example_loss,
    model_config_hash, train_lora,
};
pub use model::{GenerateConfig, GenerateOutput, KvCache, LayerWeights, LlmModel, ScratchArena};
pub use prompt::{MAX_PROMPT_FINDINGS, MAX_PROMPT_NODES, serialize_plan_prompt};
pub use quant::{
    BlockQ4_0, BlockQ8_0, QK4_0, QK8_0, dequantize_row_q4_0, dequantize_row_q8_0, f16_to_f32,
    f32_to_f16, quantize_row_q4_0, quantize_row_q8_0,
};
pub use template_baseline::summarize_template;
pub use tokenizer::BpeTokenizer;
