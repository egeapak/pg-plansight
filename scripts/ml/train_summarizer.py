#!/usr/bin/env python3
"""Root-cause plan summarizer training (PyTorch + QAT) and `.pslm` exporter.

Modes
-----
1. Zero-dependency `.pslm` exporter & parity test (Python 3.12 stdlib only):
       python3 scripts/ml/train_summarizer.py --export-test-pslm /tmp/test_tiny.pslm

   Quantizes a tiny GQA Llama model (vocab=260, dim=64, hidden=128, layers=2,
   heads=4, kv_heads=2, max_seq=256) into exact BlockQ4_0 (18 B), BlockQ8_0
   (34 B), and F32 norm tensors, computes the xxh3_64 checksum over [0..16] +
   [24..], and writes a 64-byte-aligned `.pslm` container that decodes cleanly
   in `pg-plansight-ml-llm`.

2. Full PyTorch training + Q4_0/Q8_0 QAT + `.pslm` export:
       python3 scripts/ml/train_summarizer.py \\
           --train --corpus /tmp/llm_corpus.jsonl --out model_52m.pslm

   Trains the 52.5M GQA Llama architecture (vocab=8192, dim=512, n_layers=16,
   n_heads=8, n_kv_heads=2, hidden_dim=1536, max_seq_len=512, tied embeddings,
   RoPE, RMSNorm, SwiGLU) with straight-through fake Q4_0/Q8_0 QAT and exports
   the final weights to `.pslm`.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import random
import struct
import sys
from dataclasses import dataclass
from typing import Iterable, List, Sequence, Tuple

# ---------------------------------------------------------------------------
# PSLM container constants (must match crates/ml-llm/src/format.rs)
# ---------------------------------------------------------------------------

PSLM_MAGIC = b"PSLM\x00\x00\x00\x01"
PSLM_VERSION = 1
PSLM_ALIGNMENT = 64
PSLM_HEADER_SIZE = 128
PSLM_ENTRY_SIZE = 64
PSLM_MAX_NAME_LEN = 32

DTYPE_F32 = 0
DTYPE_Q4_0 = 1
DTYPE_Q8_0 = 2

QK4_0 = 32
QK8_0 = 32


@dataclass(frozen=True)
class ModelConfig:
    vocab_size: int = 8192
    dim: int = 512
    hidden_dim: int = 1536
    n_layers: int = 16
    n_heads: int = 8
    n_kv_heads: int = 2
    max_seq_len: int = 512
    rope_theta: float = 10_000.0
    rms_norm_eps: float = 1e-5
    bos_token_id: int = 1
    eos_token_id: int = 2

    @property
    def head_dim(self) -> int:
        return self.dim // self.n_heads

    @property
    def kv_dim(self) -> int:
        return self.n_kv_heads * self.head_dim

    def validate(self) -> None:
        if self.vocab_size <= 0 or self.n_layers <= 0 or self.max_seq_len <= 0:
            raise ValueError("vocab_size, n_layers, and max_seq_len must be positive")
        if self.dim <= 0 or self.dim % 32 != 0:
            raise ValueError("dim must be a positive multiple of 32")
        if self.hidden_dim <= 0 or self.hidden_dim % 32 != 0:
            raise ValueError("hidden_dim must be a positive multiple of 32")
        if self.n_heads <= 0 or self.n_kv_heads <= 0:
            raise ValueError("n_heads and n_kv_heads must be positive")
        if self.n_heads % self.n_kv_heads != 0:
            raise ValueError("n_heads must be divisible by n_kv_heads")
        if self.dim % self.n_heads != 0:
            raise ValueError("dim must be divisible by n_heads")
        if self.head_dim % 2 != 0:
            raise ValueError("head_dim must be even for RoPE")


# ---------------------------------------------------------------------------
# Pure-Python XXH3_64bits (seed=0), matching xxhash-rust Xxh3::new()
# ---------------------------------------------------------------------------

_MASK64 = 0xFFFFFFFFFFFFFFFF
_MASK32 = 0xFFFFFFFF

_PRIME32_1 = 0x9E3779B1
_PRIME32_2 = 0x85EBCA77
_PRIME32_3 = 0xC2B2AE3D

_PRIME64_1 = 0x9E3779B185EBCA87
_PRIME64_2 = 0xC2B2AE3D27D4EB4F
_PRIME64_3 = 0x165667B19E3779F9
_PRIME64_4 = 0x85EBCA77C2B2AE63
_PRIME64_5 = 0x27D4EB2F165667C5

_PRIME_MX1 = 0x165667919E3779F9
_PRIME_MX2 = 0x9FB21C651E98DF25

_XXH3_SECRET_DEFAULT = bytes([
    0xB8, 0xFE, 0x6C, 0x39, 0x23, 0xA4, 0x4B, 0xBE, 0x7C, 0x01, 0x81, 0x2C, 0xF7, 0x21, 0xAD, 0x1C,
    0xDE, 0xD4, 0x6D, 0xE9, 0x83, 0x90, 0x97, 0xDB, 0x72, 0x40, 0xA4, 0xA4, 0xB7, 0xB3, 0x67, 0x1F,
    0xCB, 0x79, 0xE6, 0x4E, 0xCC, 0xC0, 0xE5, 0x78, 0x82, 0x5A, 0xD0, 0x7D, 0xCC, 0xFF, 0x72, 0x21,
    0xB8, 0x08, 0x46, 0x74, 0xF7, 0x43, 0x24, 0x8E, 0xE0, 0x35, 0x90, 0xE6, 0x81, 0x3A, 0x26, 0x4C,
    0x3C, 0x28, 0x52, 0xBB, 0x91, 0xC3, 0x00, 0xCB, 0x88, 0xD0, 0x65, 0x8B, 0x1B, 0x53, 0x2E, 0xA3,
    0x71, 0x64, 0x48, 0x97, 0xA2, 0x0D, 0xF9, 0x4E, 0x38, 0x19, 0xEF, 0x46, 0xA9, 0xDE, 0xAC, 0xD8,
    0xA8, 0xFA, 0x76, 0x3F, 0xE3, 0x9C, 0x34, 0x3F, 0xF9, 0xDC, 0xBB, 0xC7, 0xC7, 0x0B, 0x4F, 0x1D,
    0x8A, 0x51, 0xE0, 0x4B, 0xCD, 0xB4, 0x59, 0x31, 0xC8, 0x9F, 0x7E, 0xC9, 0xD9, 0x78, 0x73, 0x64,
    0xEA, 0xC5, 0xAC, 0x83, 0x34, 0xD3, 0xEB, 0xC3, 0xC5, 0x81, 0xA0, 0xFF, 0xFA, 0x13, 0x63, 0xEB,
    0x17, 0x0D, 0xDD, 0x51, 0xB7, 0xF0, 0xDA, 0x49, 0xD3, 0x16, 0x55, 0x26, 0x29, 0xD4, 0x68, 0x9E,
    0x2B, 0x16, 0xBE, 0x58, 0x7D, 0x47, 0xA1, 0xFC, 0x8F, 0xF8, 0xB8, 0xD1, 0x7A, 0xD0, 0x31, 0xCE,
    0x45, 0xCB, 0x3A, 0x8F, 0x95, 0x16, 0x04, 0x28, 0xAF, 0xD7, 0xFB, 0xCA, 0xBB, 0x4B, 0x40, 0x7E,
])


def _read_u32_le(buf: memoryview, off: int) -> int:
    return struct.unpack_from("<I", buf, off)[0]


def _read_u64_le(buf: memoryview, off: int) -> int:
    return struct.unpack_from("<Q", buf, off)[0]


def _rotl64(x: int, r: int) -> int:
    return ((x << r) | (x >> (64 - r))) & _MASK64


def _bswap32(x: int) -> int:
    return (
        ((x & 0x000000FF) << 24)
        | ((x & 0x0000FF00) << 8)
        | ((x & 0x00FF0000) >> 8)
        | ((x & 0xFF000000) >> 24)
    )


def _bswap64(x: int) -> int:
    return int.from_bytes(x.to_bytes(8, "little"), "big")


def _mul128_fold64(lhs: int, rhs: int) -> int:
    prod = lhs * rhs
    return (prod & _MASK64) ^ ((prod >> 64) & _MASK64)


def _avalanche_xxh64(h: int) -> int:
    h ^= h >> 33
    h = (h * _PRIME64_2) & _MASK64
    h ^= h >> 29
    h = (h * _PRIME64_3) & _MASK64
    h ^= h >> 32
    return h


def _avalanche(h: int) -> int:
    h ^= h >> 37
    h = (h * _PRIME_MX1) & _MASK64
    h ^= h >> 32
    return h


def _rrmxmx(h: int, length: int) -> int:
    h ^= _rotl64(h, 49) ^ _rotl64(h, 24)
    h = (h * _PRIME_MX2) & _MASK64
    h ^= (h >> 35) + length
    h = (h * _PRIME_MX2) & _MASK64
    return h ^ (h >> 28)


def _mix16b(data: memoryview, d_off: int, secret: memoryview, s_off: int) -> int:
    in_lo = _read_u64_le(data, d_off)
    in_hi = _read_u64_le(data, d_off + 8)
    s_lo = _read_u64_le(secret, s_off)
    s_hi = _read_u64_le(secret, s_off + 8)
    return _mul128_fold64(in_lo ^ s_lo, in_hi ^ s_hi)


def _accumulate_512(acc: List[int], data: memoryview, d_off: int, secret: memoryview, s_off: int) -> None:
    d_vals = struct.unpack_from("<8Q", data, d_off)
    s_vals = struct.unpack_from("<8Q", secret, s_off)
    for i in range(8):
        dv = d_vals[i]
        dk = dv ^ s_vals[i]
        acc[i ^ 1] = (acc[i ^ 1] + dv) & _MASK64
        acc[i] = (acc[i] + ((dk & _MASK32) * (dk >> 32))) & _MASK64


def _scramble_acc(acc: List[int], secret: memoryview, s_off: int) -> None:
    s_vals = struct.unpack_from("<8Q", secret, s_off)
    for i in range(8):
        a = acc[i] ^ (acc[i] >> 47) ^ s_vals[i]
        acc[i] = (a * _PRIME32_1) & _MASK64


def _xxh3_64_pure(data: bytes | bytearray | memoryview) -> int:
    mv = memoryview(data)
    sec = memoryview(_XXH3_SECRET_DEFAULT)
    n = len(mv)

    if n == 0:
        return _avalanche_xxh64(_read_u64_le(sec, 56) ^ _read_u64_le(sec, 64))

    if n <= 3:
        c1 = mv[0]
        c2 = mv[n >> 1]
        c3 = mv[n - 1]
        combined = (c1 << 16) | (c2 << 24) | c3 | (n << 8)
        bitflip = (_read_u32_le(sec, 0) ^ _read_u32_le(sec, 4)) & _MASK64
        return _avalanche_xxh64(bitflip ^ combined)

    if n <= 8:
        in_lo = _read_u32_le(mv, 0)
        in_hi = _read_u32_le(mv, n - 4)
        bitflip = (_read_u64_le(sec, 8) ^ _read_u64_le(sec, 16)) & _MASK64
        keyed = ((in_hi + (in_lo << 32)) & _MASK64) ^ bitflip
        return _rrmxmx(keyed, n)

    if n <= 16:
        bitflip1 = (_read_u64_le(sec, 24) ^ _read_u64_le(sec, 32)) & _MASK64
        bitflip2 = (_read_u64_le(sec, 40) ^ _read_u64_le(sec, 48)) & _MASK64
        in_lo = _read_u64_le(mv, 0) ^ bitflip1
        in_hi = _read_u64_le(mv, n - 8) ^ bitflip2
        acc = (
            n
            + _bswap64(in_lo)
            + in_hi
            + _mul128_fold64(in_lo, in_hi)
        ) & _MASK64
        return _avalanche(acc)

    if n <= 128:
        acc = (n * _PRIME64_1) & _MASK64
        if n > 32:
            if n > 64:
                if n > 96:
                    acc = (acc + _mix16b(mv, 48, sec, 96)) & _MASK64
                    acc = (acc + _mix16b(mv, n - 64, sec, 112)) & _MASK64
                acc = (acc + _mix16b(mv, 32, sec, 64)) & _MASK64
                acc = (acc + _mix16b(mv, n - 48, sec, 80)) & _MASK64
            acc = (acc + _mix16b(mv, 16, sec, 32)) & _MASK64
            acc = (acc + _mix16b(mv, n - 32, sec, 48)) & _MASK64
        acc = (acc + _mix16b(mv, 0, sec, 0)) & _MASK64
        acc = (acc + _mix16b(mv, n - 16, sec, 16)) & _MASK64
        return _avalanche(acc)

    if n <= 240:
        acc = (n * _PRIME64_1) & _MASK64
        nb_rounds = n // 16
        for i in range(8):
            acc = (acc + _mix16b(mv, 16 * i, sec, 16 * i)) & _MASK64
        acc = _avalanche(acc)
        for i in range(8, nb_rounds):
            acc = (acc + _mix16b(mv, 16 * i, sec, 16 * (i - 8) + 3)) & _MASK64
        acc = (acc + _mix16b(mv, n - 16, sec, 119)) & _MASK64
        return _avalanche(acc)

    # Long input (> 240 bytes) — always taken for valid .pslm containers.
    acc = [
        _PRIME32_3,
        _PRIME64_1,
        _PRIME64_2,
        _PRIME64_3,
        _PRIME64_4,
        _PRIME32_2,
        _PRIME64_5,
        _PRIME32_1,
    ]
    stripes_per_block = (len(sec) - 64) // 8  # 16
    block_len = 64 * stripes_per_block        # 1024
    nb_blocks = (n - 1) // block_len

    for blk in range(nb_blocks):
        blk_off = blk * block_len
        for s in range(stripes_per_block):
            _accumulate_512(acc, mv, blk_off + s * 64, sec, s * 8)
        _scramble_acc(acc, sec, len(sec) - 64)

    rem_off = nb_blocks * block_len
    nb_stripes = ((n - 1) - rem_off) // 64
    for s in range(nb_stripes):
        _accumulate_512(acc, mv, rem_off + s * 64, sec, s * 8)

    # Final stripe (may overlap previous stripe).
    _accumulate_512(acc, mv, n - 64, sec, len(sec) - 64 - 7)

    # Merge accumulators.
    result = (n * _PRIME64_1) & _MASK64
    for i in range(4):
        s0, s1 = struct.unpack_from("<QQ", sec, 11 + 16 * i)
        result = (result + _mul128_fold64(acc[2 * i] ^ s0, acc[2 * i + 1] ^ s1)) & _MASK64
    return _avalanche(result)


def xxh3_64(data: bytes | bytearray) -> int:
    """Compute xxh3_64 (seed=0), using `xxhash` if installed or pure Python."""
    try:
        import xxhash  # type: ignore[import-not-found]
        return xxhash.xxh3_64_intdigest(data)
    except ImportError:
        return _xxh3_64_pure(data)


# ---------------------------------------------------------------------------
# Block quantization (Q4_0 / Q8_0 / F32) matching crates/ml-llm/src/quant.rs
# ---------------------------------------------------------------------------


def _pack_f16(val: float) -> bytes:
    """Pack a Python float into 2-byte little-endian IEEE-754 binary16."""
    if math.isnan(val):
        return struct.pack("<H", 0x7E00)
    if val > 65504.0:
        val = 65504.0
    elif val < -65504.0:
        val = -65504.0
    return struct.pack("<e", val)


def _round_half_away_from_zero(x: float) -> int:
    if x >= 0.0:
        return math.floor(x + 0.5)
    return -math.floor(-x + 0.5)


def quantize_q4_0_bytes(values: Sequence[float]) -> bytes:
    """Quantize a flat float sequence (length % 32 == 0) into BlockQ4_0 bytes.

    Split-nibble layout: low nibbles store elements 0..16, high nibbles store
    elements 16..32, matching `crates/ml-llm/src/quant.rs::quantize_row_q4_0`.
    """
    n = len(values)
    if n % QK4_0 != 0:
        raise ValueError(f"Q4_0 input length {n} must be a multiple of {QK4_0}")

    out = bytearray((n // QK4_0) * 18)
    pos = 0
    for base in range(0, n, QK4_0):
        chunk = values[base : base + QK4_0]
        amax = 0.0
        max_val = 0.0
        for v in chunk:
            av = abs(v)
            if av > amax:
                amax = av
                max_val = v

        d = max_val / -8.0
        inv_d = (1.0 / d) if d != 0.0 else 0.0
        out[pos : pos + 2] = _pack_f16(d)
        pos += 2

        for j in range(16):
            q0 = math.floor(chunk[j] * inv_d + 8.5)
            q0 = 0 if q0 < 0 else (15 if q0 > 15 else q0)
            q1 = math.floor(chunk[j + 16] * inv_d + 8.5)
            q1 = 0 if q1 < 0 else (15 if q1 > 15 else q1)
            out[pos + j] = q0 | (q1 << 4)
        pos += 16

    return bytes(out)


def quantize_q8_0_bytes(values: Sequence[float]) -> bytes:
    """Quantize a flat float sequence (length % 32 == 0) into BlockQ8_0 bytes.

    Matches `crates/ml-llm/src/quant.rs::quantize_row_q8_0`.
    """
    n = len(values)
    if n % QK8_0 != 0:
        raise ValueError(f"Q8_0 input length {n} must be a multiple of {QK8_0}")

    out = bytearray((n // QK8_0) * 34)
    pos = 0
    for base in range(0, n, QK8_0):
        chunk = values[base : base + QK8_0]
        amax = 0.0
        for v in chunk:
            av = abs(v)
            if av > amax:
                amax = av

        d = amax / 127.0
        inv_d = (1.0 / d) if d != 0.0 else 0.0
        out[pos : pos + 2] = _pack_f16(d)
        pos += 2

        qs = [
            max(-127, min(127, _round_half_away_from_zero(v * inv_d)))
            for v in chunk
        ]
        struct.pack_into("<32b", out, pos, *qs)
        pos += 32

    return bytes(out)


def f32_to_bytes(values: Sequence[float]) -> bytes:
    """Pack a float sequence into little-endian IEEE-754 f32 bytes."""
    return struct.pack(f"<{len(values)}f", *values)


# ---------------------------------------------------------------------------
# PSLM container encoder (matching crates/ml-llm/src/format.rs::encode_pslm)
# ---------------------------------------------------------------------------


def _align_up(value: int, align: int = PSLM_ALIGNMENT) -> int:
    return (value + align - 1) & ~(align - 1)


def _f32_bits(val: float) -> int:
    return struct.unpack("<I", struct.pack("<f", val))[0]


def encode_pslm(
    config: ModelConfig,
    tensors: Sequence[Tuple[str, int, Tuple[int, int], bytes]],
) -> bytes:
    """Encode config and tensors into a 64-byte-aligned `.pslm` binary buffer.

    Checksum is `xxh3_64(buf[0..16] + buf[24..])`, stored at `[16..24]`.
    """
    config.validate()
    seen = set()
    rel_offsets: List[int] = []
    cursor = 0

    for name, _dtype, _dims, payload in tensors:
        name_bytes = name.encode("utf-8")
        if not name_bytes or len(name_bytes) > PSLM_MAX_NAME_LEN:
            raise ValueError(f"invalid tensor name length: {name!r}")
        if name in seen:
            raise ValueError(f"duplicate tensor name: {name!r}")
        seen.add(name)

        aligned = _align_up(cursor, PSLM_ALIGNMENT)
        rel_offsets.append(aligned)
        cursor = aligned + len(payload)

    dir_end = PSLM_HEADER_SIZE + len(tensors) * PSLM_ENTRY_SIZE
    data_start = _align_up(dir_end, PSLM_ALIGNMENT)
    total_size = _align_up(data_start + cursor, PSLM_ALIGNMENT)

    buf = bytearray(total_size)

    # Tensor directory and payloads.
    for i, (name, dtype, dims, payload) in enumerate(tensors):
        base = PSLM_HEADER_SIZE + i * PSLM_ENTRY_SIZE
        name_bytes = name.encode("utf-8")
        buf[base : base + len(name_bytes)] = name_bytes
        struct.pack_into(
            "<IIIIQQ",
            buf,
            base + 32,
            dtype,
            2,  # n_dims
            dims[0],
            dims[1],
            rel_offsets[i],
            len(payload),
        )
        p_start = data_start + rel_offsets[i]
        buf[p_start : p_start + len(payload)] = payload

    # Header fields (except checksum slot [16..24]).
    buf[0:8] = PSLM_MAGIC
    struct.pack_into("<II", buf, 8, PSLM_VERSION, len(tensors))
    struct.pack_into(
        "<11I",
        buf,
        24,
        config.vocab_size,
        config.dim,
        config.hidden_dim,
        config.n_layers,
        config.n_heads,
        config.n_kv_heads,
        config.max_seq_len,
        _f32_bits(config.rope_theta),
        _f32_bits(config.rms_norm_eps),
        config.bos_token_id,
        config.eos_token_id,
    )

    checksum_input = bytes(buf[0:16]) + bytes(buf[24:])
    checksum = xxh3_64(checksum_input)
    struct.pack_into("<Q", buf, 16, checksum)
    return bytes(buf)


# ---------------------------------------------------------------------------
# Mode 1: Zero-dependency synthetic tiny `.pslm` export for Rust parity test
# ---------------------------------------------------------------------------


def _rand_vec(rng: random.Random, n: int, scale: float) -> List[float]:
    return [rng.uniform(-scale, scale) for _ in range(n)]


def export_test_pslm(out_path: str, seed: int = 12345) -> None:
    """Export a tiny quantized GQA model using only Python stdlib."""
    cfg = ModelConfig(
        vocab_size=260,
        dim=64,
        hidden_dim=128,
        n_layers=2,
        n_heads=4,
        n_kv_heads=2,
        max_seq_len=256,
        rope_theta=10_000.0,
        rms_norm_eps=1e-5,
        bos_token_id=1,
        eos_token_id=2,
    )
    rng = random.Random(seed)
    dim = cfg.dim
    kv_dim = cfg.kv_dim
    hidden = cfg.hidden_dim
    vocab = cfg.vocab_size

    # Tie tok_emb (Q8_0) and lm_head (Q4_0) weights just like trained models.
    emb_f32 = _rand_vec(rng, vocab * dim, 0.05)

    tensors: List[Tuple[str, int, Tuple[int, int], bytes]] = [
        ("tok_emb", DTYPE_Q8_0, (vocab, dim), quantize_q8_0_bytes(emb_f32)),
    ]

    ones_dim = f32_to_bytes([1.0] * dim)
    for i in range(cfg.n_layers):
        tensors.extend([
            (f"l{i}.attn_norm", DTYPE_F32, (dim, 1), ones_dim),
            (f"l{i}.wq", DTYPE_Q4_0, (dim, dim), quantize_q4_0_bytes(_rand_vec(rng, dim * dim, 0.04))),
            (f"l{i}.wk", DTYPE_Q4_0, (kv_dim, dim), quantize_q4_0_bytes(_rand_vec(rng, kv_dim * dim, 0.04))),
            (f"l{i}.wv", DTYPE_Q4_0, (kv_dim, dim), quantize_q4_0_bytes(_rand_vec(rng, kv_dim * dim, 0.04))),
            (f"l{i}.wo", DTYPE_Q4_0, (dim, dim), quantize_q4_0_bytes(_rand_vec(rng, dim * dim, 0.04))),
            (f"l{i}.ffn_norm", DTYPE_F32, (dim, 1), ones_dim),
            (f"l{i}.w_gate", DTYPE_Q4_0, (hidden, dim), quantize_q4_0_bytes(_rand_vec(rng, hidden * dim, 0.04))),
            (f"l{i}.w_up", DTYPE_Q4_0, (hidden, dim), quantize_q4_0_bytes(_rand_vec(rng, hidden * dim, 0.04))),
            (f"l{i}.w_down", DTYPE_Q4_0, (dim, hidden), quantize_q4_0_bytes(_rand_vec(rng, dim * hidden, 0.04))),
        ])

    tensors.append(("norm_final", DTYPE_F32, (dim, 1), ones_dim))
    tensors.append(("lm_head", DTYPE_Q4_0, (vocab, dim), quantize_q4_0_bytes(emb_f32)))

    payload = encode_pslm(cfg, tensors)
    parent = os.path.dirname(os.path.abspath(out_path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    with open(out_path, "wb") as f:
        f.write(payload)

    checksum = struct.unpack_from("<Q", payload, 16)[0]
    print(f"Exported test .pslm: {out_path}")
    print(f"  Size:     {len(payload)} bytes (64B aligned: {len(payload) % 64 == 0})")
    print(f"  Tensors:  {len(tensors)}")
    print(f"  Checksum: {checksum:#018x} (xxh3_64)")
    print(
        f"  Config:   vocab={cfg.vocab_size} dim={cfg.dim} hidden={cfg.hidden_dim} "
        f"layers={cfg.n_layers} heads={cfg.n_heads} kv_heads={cfg.n_kv_heads} max_seq={cfg.max_seq_len}"
    )


# ---------------------------------------------------------------------------
# Mode 2: Full PyTorch Training + Fake Q4_0/Q8_0 QAT + `.pslm` Export
# ---------------------------------------------------------------------------


def _encode_byte_level(text: str, bos_id: int = 1, eos_id: int = 2, summarize_id: int = 3) -> List[int]:
    """Minimal byte-level encoder matching BpeTokenizer::byte_level_default()."""
    marker = "<|summarize|>"
    out: List[int] = []
    pos = 0
    while pos < len(text):
        idx = text.find(marker, pos)
        if idx == -1:
            out.extend(4 + b for b in text[pos:].encode("utf-8"))
            break
        if idx > pos:
            out.extend(4 + b for b in text[pos:idx].encode("utf-8"))
        out.append(summarize_id)
        pos = idx + len(marker)
    return out


def run_pytorch_training(args: argparse.Namespace) -> None:
    """Train the GQA Llama summarizer in PyTorch with Q4_0/Q8_0 QAT and export `.pslm`."""
    try:
        import torch
        import torch.nn as nn
        import torch.nn.functional as F
    except ImportError:
        print(
            "Error: PyTorch (`torch`) is required for `--train` mode.\n"
            "Install PyTorch first, e.g.:\n"
            "  pip install torch\n"
            "Or run the zero-dependency exporter parity check without PyTorch:\n"
            "  python3 scripts/ml/train_summarizer.py --export-test-pslm /tmp/test_tiny.pslm",
            file=sys.stderr,
        )
        sys.exit(1)

    if not args.corpus:
        print("Error: --corpus <path.jsonl> is required when using --train", file=sys.stderr)
        sys.exit(2)
    if not args.out:
        print("Error: --out <model.pslm> is required when using --train", file=sys.stderr)
        sys.exit(2)

    cfg = ModelConfig(
        vocab_size=args.vocab_size,
        dim=args.dim,
        hidden_dim=args.hidden_dim,
        n_layers=args.n_layers,
        n_heads=args.n_heads,
        n_kv_heads=args.n_kv_heads,
        max_seq_len=args.max_seq_len,
        rope_theta=10_000.0,
        rms_norm_eps=1e-5,
        bos_token_id=1,
        eos_token_id=2,
    )
    cfg.validate()

    torch.manual_seed(args.seed)
    device = torch.device("cuda" if torch.cuda.is_available() else "cpu")

    def fake_quant_q4_0_ste(w: "torch.Tensor") -> "torch.Tensor":
        """Straight-through fake symmetric block-32 Q4_0 quantization."""
        orig_shape = w.shape
        blocks = w.reshape(-1, QK4_0)
        idx = blocks.abs().argmax(dim=-1, keepdim=True)
        max_val = blocks.gather(-1, idx)
        d = max_val / -8.0
        inv_d = torch.where(d != 0, 1.0 / d, torch.zeros_like(d))
        q = torch.clamp(torch.floor(blocks * inv_d + 8.5), 0.0, 15.0)
        deq = ((q - 8.0) * d).reshape(orig_shape)
        return w + (deq - w).detach()

    def fake_quant_q8_0_ste(x: "torch.Tensor") -> "torch.Tensor":
        """Straight-through fake symmetric block-32 Q8_0 activation quantization."""
        orig_shape = x.shape
        blocks = x.reshape(-1, QK8_0)
        amax = blocks.abs().amax(dim=-1, keepdim=True)
        d = amax / 127.0
        inv_d = torch.where(d != 0, 1.0 / d, torch.zeros_like(d))
        q = torch.clamp(torch.round(blocks * inv_d), -127.0, 127.0)
        deq = (q * d).reshape(orig_shape)
        return x + (deq - x).detach()

    class RMSNorm(nn.Module):
        def __init__(self, dim: int, eps: float) -> None:
            super().__init__()
            self.eps = eps
            self.weight = nn.Parameter(torch.ones(dim))

        def forward(self, x: "torch.Tensor") -> "torch.Tensor":
            norm = torch.rsqrt(x.pow(2).mean(dim=-1, keepdim=True) + self.eps)
            return x * norm * self.weight

    class FakeQ4Linear(nn.Module):
        def __init__(self, in_features: int, out_features: int) -> None:
            super().__init__()
            self.weight = nn.Parameter(torch.empty(out_features, in_features))
            nn.init.normal_(self.weight, mean=0.0, std=0.02)
            self.qat_enabled = False

        def forward(self, x: "torch.Tensor") -> "torch.Tensor":
            if self.qat_enabled:
                x = fake_quant_q8_0_ste(x)
                w = fake_quant_q4_0_ste(self.weight)
                return F.linear(x, w)
            return F.linear(x, self.weight)

    def apply_rope(
        x: "torch.Tensor",
        cos: "torch.Tensor",
        sin: "torch.Tensor",
    ) -> "torch.Tensor":
        # Adjacent pair rotation (v0, v1) matching crates/ml-llm/src/model.rs::apply_rope.
        x0 = x[..., 0::2]
        x1 = x[..., 1::2]
        out0 = x0 * cos - x1 * sin
        out1 = x0 * sin + x1 * cos
        return torch.stack((out0, out1), dim=-1).flatten(-2)

    class GQAAttention(nn.Module):
        def __init__(self, c: ModelConfig) -> None:
            super().__init__()
            self.n_heads = c.n_heads
            self.n_kv_heads = c.n_kv_heads
            self.head_dim = c.head_dim
            self.kv_mul = c.n_heads // c.n_kv_heads
            self.wq = FakeQ4Linear(c.dim, c.dim)
            self.wk = FakeQ4Linear(c.dim, c.kv_dim)
            self.wv = FakeQ4Linear(c.dim, c.kv_dim)
            self.wo = FakeQ4Linear(c.dim, c.dim)

        def forward(
            self,
            x: "torch.Tensor",
            cos: "torch.Tensor",
            sin: "torch.Tensor",
            mask: "torch.Tensor",
        ) -> "torch.Tensor":
            bsz, seqlen, _ = x.shape
            q = self.wq(x).view(bsz, seqlen, self.n_heads, self.head_dim).transpose(1, 2)
            k = self.wk(x).view(bsz, seqlen, self.n_kv_heads, self.head_dim).transpose(1, 2)
            v = self.wv(x).view(bsz, seqlen, self.n_kv_heads, self.head_dim).transpose(1, 2)

            q = apply_rope(q, cos, sin)
            k = apply_rope(k, cos, sin)

            if self.kv_mul > 1:
                k = k.repeat_interleave(self.kv_mul, dim=1)
                v = v.repeat_interleave(self.kv_mul, dim=1)

            scores = torch.matmul(q, k.transpose(-2, -1)) / math.sqrt(self.head_dim)
            scores = scores + mask
            attn = F.softmax(scores, dim=-1)
            out = torch.matmul(attn, v).transpose(1, 2).contiguous().view(bsz, seqlen, -1)
            return self.wo(out)

    class SwiGLUFFN(nn.Module):
        def __init__(self, c: ModelConfig) -> None:
            super().__init__()
            self.w_gate = FakeQ4Linear(c.dim, c.hidden_dim)
            self.w_up = FakeQ4Linear(c.dim, c.hidden_dim)
            self.w_down = FakeQ4Linear(c.hidden_dim, c.dim)

        def forward(self, x: "torch.Tensor") -> "torch.Tensor":
            return self.w_down(F.silu(self.w_gate(x)) * self.w_up(x))

    class TransformerBlock(nn.Module):
        def __init__(self, c: ModelConfig) -> None:
            super().__init__()
            self.attn_norm = RMSNorm(c.dim, c.rms_norm_eps)
            self.attn = GQAAttention(c)
            self.ffn_norm = RMSNorm(c.dim, c.rms_norm_eps)
            self.ffn = SwiGLUFFN(c)

        def forward(
            self,
            x: "torch.Tensor",
            cos: "torch.Tensor",
            sin: "torch.Tensor",
            mask: "torch.Tensor",
        ) -> "torch.Tensor":
            x = x + self.attn(self.attn_norm(x), cos, sin, mask)
            x = x + self.ffn(self.ffn_norm(x))
            return x

    class PlanSightLLM(nn.Module):
        def __init__(self, c: ModelConfig) -> None:
            super().__init__()
            self.cfg = c
            self.tok_emb = nn.Embedding(c.vocab_size, c.dim)
            nn.init.normal_(self.tok_emb.weight, mean=0.0, std=0.02)
            self.layers = nn.ModuleList([TransformerBlock(c) for _ in range(c.n_layers)])
            self.norm_final = RMSNorm(c.dim, c.rms_norm_eps)
            self.qat_enabled = False

            # Precompute RoPE frequencies matching crates/ml-llm/src/model.rs.
            hd = c.head_dim
            inv_freq = 1.0 / (c.rope_theta ** (torch.arange(0, hd, 2, dtype=torch.float32) / float(hd)))
            positions = torch.arange(c.max_seq_len, dtype=torch.float32)
            angles = torch.outer(positions, inv_freq)
            self.register_buffer("rope_cos", angles.cos()[None, None, :, :], persistent=False)
            self.register_buffer("rope_sin", angles.sin()[None, None, :, :], persistent=False)

        def set_qat(self, enabled: bool) -> None:
            self.qat_enabled = enabled
            for mod in self.modules():
                if isinstance(mod, FakeQ4Linear):
                    mod.qat_enabled = enabled

        def forward(self, idx: "torch.Tensor") -> "torch.Tensor":
            _, seqlen = idx.shape
            x = self.tok_emb(idx)
            if self.qat_enabled:
                x = fake_quant_q8_0_ste(x)
            cos = self.rope_cos[:, :, :seqlen, :]
            sin = self.rope_sin[:, :, :seqlen, :]
            mask = torch.full((seqlen, seqlen), float("-inf"), device=idx.device, dtype=x.dtype)
            mask = torch.triu(mask, diagonal=1)[None, None, :, :]
            for layer in self.layers:
                x = layer(x, cos, sin, mask)
            x = self.norm_final(x)
            # Tied embedding / LM head weight (exported as Q8_0 tok_emb + Q4_0 lm_head).
            if self.qat_enabled:
                x = fake_quant_q8_0_ste(x)
                w_head = fake_quant_q4_0_ste(self.tok_emb.weight)
                return F.linear(x, w_head)
            return F.linear(x, self.tok_emb.weight)

    # Load JSONL corpus (train / val splits).
    train_examples: List[Tuple[List[int], List[int]]] = []
    val_examples: List[Tuple[List[int], List[int]]] = []
    with open(args.corpus, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            rec = json.loads(line)
            p_ids = [cfg.bos_token_id] + _encode_byte_level(rec["prompt"])
            t_ids = _encode_byte_level(rec["target"]) + [cfg.eos_token_id]
            full = (p_ids + t_ids)[: cfg.max_seq_len]
            labels = ([-100] * len(p_ids) + t_ids)[: cfg.max_seq_len]
            if len(full) < 2:
                continue
            if rec.get("split") == "val":
                val_examples.append((full, labels))
            elif rec.get("split", "train") == "train":
                train_examples.append((full, labels))

    if not train_examples:
        print(f"Error: no training examples found in {args.corpus}", file=sys.stderr)
        sys.exit(1)

    model = PlanSightLLM(cfg).to(device)
    n_params = sum(p.numel() for p in model.parameters())
    print(f"Initialized PlanSightLLM ({n_params / 1e6:.2f}M params) on {device}")
    print(f"Corpus: {len(train_examples)} train, {len(val_examples)} val examples")

    optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, weight_decay=0.01)
    total_steps = max(1, args.epochs * math.ceil(len(train_examples) / args.batch_size))
    scheduler = torch.optim.lr_scheduler.CosineAnnealingLR(optimizer, T_max=total_steps)

    def make_batch(items: List[Tuple[List[int], List[int]]]) -> Tuple["torch.Tensor", "torch.Tensor"]:
        max_len = max(len(x) for x, _ in items)
        x_buf = torch.zeros((len(items), max_len - 1), dtype=torch.long, device=device)
        y_buf = torch.full((len(items), max_len - 1), -100, dtype=torch.long, device=device)
        for row, (seq, lab) in enumerate(items):
            L = len(seq) - 1
            x_buf[row, :L] = torch.tensor(seq[:-1], dtype=torch.long)
            y_buf[row, :L] = torch.tensor(lab[1:], dtype=torch.long)
        return x_buf, y_buf

    rng = random.Random(args.seed)
    for epoch in range(1, args.epochs + 1):
        if epoch >= args.qat_start_epoch:
            model.set_qat(True)
        model.train()
        rng.shuffle(train_examples)
        running_loss = 0.0
        steps = 0
        for start in range(0, len(train_examples), args.batch_size):
            batch = train_examples[start : start + args.batch_size]
            xb, yb = make_batch(batch)
            optimizer.zero_grad(set_to_none=True)
            logits = model(xb)
            loss = F.cross_entropy(logits.reshape(-1, cfg.vocab_size), yb.reshape(-1), ignore_index=-100)
            loss.backward()
            torch.nn.utils.clip_grad_norm_(model.parameters(), 1.0)
            optimizer.step()
            scheduler.step()
            running_loss += float(loss.item())
            steps += 1
        avg_train = running_loss / max(1, steps)

        val_str = ""
        if val_examples:
            model.eval()
            with torch.no_grad():
                v_loss = 0.0
                v_steps = 0
                for start in range(0, len(val_examples), args.batch_size):
                    xb, yb = make_batch(val_examples[start : start + args.batch_size])
                    logits = model(xb)
                    loss = F.cross_entropy(logits.reshape(-1, cfg.vocab_size), yb.reshape(-1), ignore_index=-100)
                    v_loss += float(loss.item())
                    v_steps += 1
                val_str = f"  val_loss={v_loss / max(1, v_steps):.4f}"
        print(f"epoch {epoch:02d}/{args.epochs}  qat={model.qat_enabled}  train_loss={avg_train:.4f}{val_str}")

    # Export trained PyTorch model directly to `.pslm`.
    model.eval()
    def _flat(t: "torch.Tensor") -> List[float]:
        return t.detach().to("cpu", dtype=torch.float32).contiguous().view(-1).tolist()

    emb_vals = _flat(model.tok_emb.weight)
    tensors: List[Tuple[str, int, Tuple[int, int], bytes]] = [
        ("tok_emb", DTYPE_Q8_0, (cfg.vocab_size, cfg.dim), quantize_q8_0_bytes(emb_vals)),
    ]
    for i, layer in enumerate(model.layers):
        tensors.extend([
            (f"l{i}.attn_norm", DTYPE_F32, (cfg.dim, 1), f32_to_bytes(_flat(layer.attn_norm.weight))),
            (f"l{i}.wq", DTYPE_Q4_0, (cfg.dim, cfg.dim), quantize_q4_0_bytes(_flat(layer.attn.wq.weight))),
            (f"l{i}.wk", DTYPE_Q4_0, (cfg.kv_dim, cfg.dim), quantize_q4_0_bytes(_flat(layer.attn.wk.weight))),
            (f"l{i}.wv", DTYPE_Q4_0, (cfg.kv_dim, cfg.dim), quantize_q4_0_bytes(_flat(layer.attn.wv.weight))),
            (f"l{i}.wo", DTYPE_Q4_0, (cfg.dim, cfg.dim), quantize_q4_0_bytes(_flat(layer.attn.wo.weight))),
            (f"l{i}.ffn_norm", DTYPE_F32, (cfg.dim, 1), f32_to_bytes(_flat(layer.ffn_norm.weight))),
            (f"l{i}.w_gate", DTYPE_Q4_0, (cfg.hidden_dim, cfg.dim), quantize_q4_0_bytes(_flat(layer.ffn.w_gate.weight))),
            (f"l{i}.w_up", DTYPE_Q4_0, (cfg.hidden_dim, cfg.dim), quantize_q4_0_bytes(_flat(layer.ffn.w_up.weight))),
            (f"l{i}.w_down", DTYPE_Q4_0, (cfg.dim, cfg.hidden_dim), quantize_q4_0_bytes(_flat(layer.ffn.w_down.weight))),
        ])
    tensors.append(("norm_final", DTYPE_F32, (cfg.dim, 1), f32_to_bytes(_flat(model.norm_final.weight))))
    tensors.append(("lm_head", DTYPE_Q4_0, (cfg.vocab_size, cfg.dim), quantize_q4_0_bytes(emb_vals)))

    payload = encode_pslm(cfg, tensors)
    parent = os.path.dirname(os.path.abspath(args.out))
    if parent:
        os.makedirs(parent, exist_ok=True)
    with open(args.out, "wb") as f:
        f.write(payload)
    checksum = struct.unpack_from("<Q", payload, 16)[0]
    print(f"Saved trained .pslm to {args.out} ({len(payload)} bytes, xxh3_64={checksum:#018x})")


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Train the pg-plansight root-cause LLM summarizer (PyTorch + QAT) or export a zero-dependency test .pslm."
    )
    p.add_argument(
        "--export-test-pslm",
        metavar="PATH",
        help="Zero-dependency mode: export a tiny quantized GQA .pslm for Rust parity verification.",
    )
    p.add_argument("--train", action="store_true", help="Run PyTorch training + QAT and export .pslm.")
    p.add_argument("--corpus", metavar="JSONL", help="Input JSONL corpus from dump_corpus.")
    p.add_argument("--out", metavar="PSLM", help="Output .pslm file path for --train.")
    p.add_argument("--vocab-size", type=int, default=8192)
    p.add_argument("--dim", type=int, default=512)
    p.add_argument("--hidden-dim", type=int, default=1536)
    p.add_argument("--n-layers", type=int, default=16)
    p.add_argument("--n-heads", type=int, default=8)
    p.add_argument("--n-kv-heads", type=int, default=2)
    p.add_argument("--max-seq-len", type=int, default=512)
    p.add_argument("--epochs", type=int, default=5)
    p.add_argument("--qat-start-epoch", type=int, default=3)
    p.add_argument("--batch-size", type=int, default=8)
    p.add_argument("--lr", type=float, default=3e-4)
    p.add_argument("--seed", type=int, default=42)
    return p


def main(argv: Iterable[str] | None = None) -> None:
    parser = build_arg_parser()
    args = parser.parse_args(list(argv) if argv is not None else None)

    if args.export_test_pslm:
        export_test_pslm(args.export_test_pslm, seed=args.seed)
        return

    if args.train:
        run_pytorch_training(args)
        return

    parser.print_help()
    sys.exit(2)


if __name__ == "__main__":
    main()
