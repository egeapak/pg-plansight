# `pg-plansight` ML Training & Export Pipelines

This directory contains offline training, quantization, and binary export scripts for `pg-plansight`'s pure-Rust inference engines. All production inference runs framework-free inside Rust with zero Python/ONNX runtime dependencies.

## Pipelines Overview

| Pipeline | Script | Rust Runtime | Binary / Weight Format | Purpose |
| --- | --- | --- | --- | --- |
| **Impact Ranker & Drift Detector** | `scripts/ml/train_impact_ranker.py` | `crates/core/src/ml` | Compact fixed-layout `f32` weights / GBDT thresholds | Ranks query-group findings by expected latency impact and powers 14-feature (`D_PAD=16`) multivariate pre-regression drift detection. |
| **Root-Cause LLM Summarizer** | `scripts/ml/train_summarizer.py` | `crates/ml-llm` | `.pslm` (64B-aligned `Q4_0`/`Q8_0`/`F32` + `xxh3_64` checksum) | 52.5M GQA Llama decoder (`vocab=8192, dim=512, hidden=1536, layers=16, heads=8, kv_heads=2, max_seq=512`) synthesizing grounded causal-chain root-cause summaries from `[STATS]`/`[PLAN]`/`[FINDINGS]` prompts. |

---

## 1. Impact Ranker Pipeline (`train_impact_ranker.py`)

Generates training features from query-group telemetry and plan findings, trains the impact ranking model, and exports deterministic weights for `pg-plansight-core`.

```bash
# Train & export impact ranker weights
python3 scripts/ml/train_impact_ranker.py --dataset /tmp/impact_dataset.jsonl --out impact_ranker.bin
```

---

## 2. Root-Cause LLM Summarizer Pipeline (`train_summarizer.py`)

### Step A: Generate a Schema-Disjoint Grounded Corpus

`dump_corpus` synthesizes PostgreSQL `EXPLAIN (ANALYZE, BUFFERS)` plans covering all major `FindingType` cascades (stale stats → Nested Loop → external disk Sort, missing-index Seq Scan, Hash Join memory spill, lossy Bitmap Heap Scan, Index Only Scan heap fetches, and clean fast plans) with **identifier randomization** across disjoint `train` / `val` / `test` schema domains so the student model copies table/index names from `[PLAN]` instead of memorizing them.

```bash
# Write JSONL corpus and print grounding / finding statistics
cargo run --release -p pg-plansight-ml-llm --example dump_corpus -- \
  --out /tmp/llm_corpus.jsonl --count 120 --seed 42
```

### Step B: Train with Q4_0/Q8_0 QAT and Export `.pslm`

Requires PyTorch (`pip install torch`):

```bash
python3 scripts/ml/train_summarizer.py \
  --train \
  --corpus /tmp/llm_corpus.jsonl \
  --out model_52m.pslm \
  --epochs 5 \
  --qat-start-epoch 3
```

### Step C: Zero-Dependency Python → Rust `.pslm` Parity Check

You can verify exact binary container layout (`PSLM\0\0\0\x01`, 64-byte alignment, `BlockQ4_0` 18 B / `BlockQ8_0` 34 B quantization, and `xxh3_64` checksum over `[0..16] + [24..]`) using only Python 3.12 stdlib (no `torch` or `xxhash` needed):

```bash
python3 scripts/ml/train_summarizer.py --export-test-pslm /tmp/test_tiny.pslm
```

### Step D: Verify Exported `.pslm` Weights in Rust

Load the `.pslm` file through `decode_pslm` + `LlmModel::from_pslm`, run a real serialized plan prompt through prefill + greedy autoregressive decode, and verify checksum, finite logits, determinism, and throughput:

```bash
cargo run --release -p pg-plansight-ml-llm --example dump_corpus -- \
  --verify-pslm /tmp/test_tiny.pslm
```

---

## Go / No-Go Release Gates

Before shipping trained weights to `pg-plansight`:

1. **Strict Grounding (100% required)**: Every emitted summary on the held-out schema-disjoint `test` split must pass `GroundingVerifier::new().verify(...)` with zero table/index, operator, or numeric (±5%) hallucinations.
2. **Binary Container Integrity**: `decode_pslm` must validate magic bytes, version, `xxh3_64` checksum, 64-byte payload alignment, and exact tensor shapes/dtypes (`tok_emb` `Q8_0`, projections + `lm_head` `Q4_0`, norms `F32`).
3. **Determinism & Stability**: Greedy decoding (`temperature = 0.0`) must produce bit-identical token sequences across repeated runs and SIMD vs. scalar backends (`portable_kernels()`), with zero non-finite logits.
4. **Latency & Memory Budget**: Single-query root-cause summarization must fit within the `f16` KV cache and zero-allocation `ScratchArena` without exceeding interactive TUI budgets, with cooperative `AtomicBool` cancellation respected.
5. **Impact Ranker Calibration**: Held-out ranking NDCG@3 and drift false-positive rate must meet or beat the deterministic severity-sorted baseline before replacing default weights.
