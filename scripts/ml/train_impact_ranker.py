#!/usr/bin/env python3
"""Train an oblivious depth-6 GBDT finding impact ranker and export a `PGRK` binary.

Supports two backends:
  1. `catboost`: uses `catboost.CatBoostRanker(loss_function="YetiRank", depth=6)` when installed.
  2. `pure`: zero-dependency pure-Python 3.12 histogram-based Oblivious Depth-6 Pairwise
     LambdaRank GBDT trainer (runs out of the box with only the Python standard library).

Exports the canonical little-endian `PGRK` binary format with an exact `xxh3_64` checksum
matching `crates/core/src/analysis/ranker/model.rs` byte-for-byte.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import random
import struct
import tempfile
import time
from collections import defaultdict
from typing import Any

# Canonical 32-element feature layout (must match crates/core/src/analysis/ranker/features.rs)
FEATURE_NAMES: tuple[str, ...] = (
    "has_actuals",
    "has_node",
    "has_buffers",
    "has_workload",
    "finding_type_code",
    "severity_ordinal",
    "node_self_time_share",
    "node_inclusive_time_share",
    "node_self_cost_share",
    "node_inclusive_cost_share",
    "log_node_self_time_ms",
    "log_plan_total_time_ms",
    "log_estimated_rows",
    "log_actual_rows",
    "log_q_error",
    "log_actual_loops",
    "node_kind_code",
    "node_depth_norm",
    "under_nested_loop",
    "nested_loop_ancestor_loops_log",
    "affected_node_count_log",
    "plan_node_count_log",
    "log_rows_removed",
    "filter_selectivity",
    "spill_indicator",
    "log_spill_magnitude_kb",
    "memory_pressure_ratio",
    "shared_buffer_read_ratio",
    "log_workload_exec_count",
    "log_workload_mean_ms",
    "workload_tail_ratio",
    "workload_time_share",
)

NUM_FEATURES = 32
TREE_DEPTH = 6
NUM_LEAVES = 1 << TREE_DEPTH
TREES_PER_BLOCK = 8
PGRK_MAGIC = b"PGRK"
PGRK_VERSION = 1

MASK64 = 0xFFFF_FFFF_FFFF_FFFF
MASK32 = 0xFFFF_FFFF


def compute_feature_schema_hash() -> int:
    """Exact FNV-1a 64-bit schema hash matching `compute_schema_hash()` in Rust."""
    h = 0xCBF2_9CE4_8422_2325
    prime = 0x0100_0000_01B3
    for b in b"pgrk:v1:":
        h = ((h ^ b) * prime) & MASK64
    for name in FEATURE_NAMES:
        for b in name.encode("ascii"):
            h = ((h ^ b) * prime) & MASK64
        h = ((h ^ ord(",")) * prime) & MASK64
    return h


# ============================================================================
# Pure-Python XXH3_64bits (seed=0) matching xxhash-rust::xxh3::xxh3_64
# ============================================================================

_XXH3_KSECRET = bytes([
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


def _u64_le(buf: bytes, off: int) -> int:
    return struct.unpack_from("<Q", buf, off)[0]


def _u32_le(buf: bytes, off: int) -> int:
    return struct.unpack_from("<I", buf, off)[0]


def _mul128_fold64(lhs: int, rhs: int) -> int:
    prod = lhs * rhs
    return ((prod & MASK64) ^ ((prod >> 64) & MASK64)) & MASK64


def _xxh3_avalanche(h: int) -> int:
    h ^= h >> 37
    h = (h * _PRIME_MX1) & MASK64
    h ^= h >> 32
    return h


def _xxh64_avalanche(h: int) -> int:
    h ^= h >> 33
    h = (h * _PRIME64_2) & MASK64
    h ^= h >> 29
    h = (h * _PRIME64_3) & MASK64
    h ^= h >> 32
    return h


def _rrmxmx(h: int, length: int) -> int:
    rot49 = ((h << 49) | (h >> 15)) & MASK64
    rot24 = ((h << 24) | (h >> 40)) & MASK64
    h ^= rot49 ^ rot24
    h = (h * _PRIME_MX2) & MASK64
    h ^= ((h >> 35) + length) & MASK64
    h = (h * _PRIME_MX2) & MASK64
    return h ^ (h >> 28)


def _mix16b(data: bytes, d_off: int, secret: bytes, s_off: int) -> int:
    lo = _u64_le(data, d_off) ^ _u64_le(secret, s_off)
    hi = _u64_le(data, d_off + 8) ^ _u64_le(secret, s_off + 8)
    return _mul128_fold64(lo, hi)


def _accumulate_512(acc: list[int], data: bytes, d_off: int, secret: bytes, s_off: int) -> None:
    for i in range(8):
        data_val = _u64_le(data, d_off + i * 8)
        data_key = data_val ^ _u64_le(secret, s_off + i * 8)
        acc[i ^ 1] = (acc[i ^ 1] + data_val) & MASK64
        acc[i] = (acc[i] + (data_key & MASK32) * (data_key >> 32)) & MASK64


def _scramble_acc(acc: list[int], secret: bytes, s_off: int) -> None:
    for i in range(8):
        key64 = _u64_le(secret, s_off + i * 8)
        v = acc[i] ^ (acc[i] >> 47) ^ key64
        acc[i] = (v * _PRIME32_1) & MASK64


def xxh3_64(data: bytes) -> int:
    """Compute exact XXH3_64bits (seed=0) matching `xxhash_rust::xxh3::xxh3_64`."""
    secret = _XXH3_KSECRET
    n = len(data)
    if n == 0:
        return _xxh64_avalanche(_u64_le(secret, 56) ^ _u64_le(secret, 64))
    if n <= 3:
        c1 = data[0]
        c2 = data[n >> 1]
        c3 = data[n - 1]
        combined = (c1 << 16) | (c2 << 24) | c3 | (n << 8)
        bitflip = (_u32_le(secret, 0) ^ _u32_le(secret, 4)) & MASK32
        return _xxh64_avalanche((combined ^ bitflip) & MASK64)
    if n <= 8:
        bitflip = (_u64_le(secret, 8) ^ _u64_le(secret, 16)) & MASK64
        input_lo = _u32_le(data, 0)
        input_hi = _u32_le(data, n - 4)
        input64 = (input_hi + (input_lo << 32)) & MASK64
        keyed = input64 ^ bitflip
        return _rrmxmx(keyed, n)
    if n <= 16:
        bitflip1 = (_u64_le(secret, 24) ^ _u64_le(secret, 32)) & MASK64
        bitflip2 = (_u64_le(secret, 40) ^ _u64_le(secret, 48)) & MASK64
        lo = _u64_le(data, 0) ^ bitflip1
        hi = _u64_le(data, n - 8) ^ bitflip2
        bswap_lo = int.from_bytes(lo.to_bytes(8, "little"), "big")
        acc = (n + bswap_lo + hi + _mul128_fold64(lo, hi)) & MASK64
        return _xxh3_avalanche(acc)
    if n <= 128:
        acc = (n * _PRIME64_1) & MASK64
        if n > 32:
            if n > 64:
                if n > 96:
                    acc = (acc + _mix16b(data, 48, secret, 96)) & MASK64
                    acc = (acc + _mix16b(data, n - 64, secret, 112)) & MASK64
                acc = (acc + _mix16b(data, 32, secret, 64)) & MASK64
                acc = (acc + _mix16b(data, n - 48, secret, 80)) & MASK64
            acc = (acc + _mix16b(data, 16, secret, 32)) & MASK64
            acc = (acc + _mix16b(data, n - 32, secret, 48)) & MASK64
        acc = (acc + _mix16b(data, 0, secret, 0)) & MASK64
        acc = (acc + _mix16b(data, n - 16, secret, 16)) & MASK64
        return _xxh3_avalanche(acc)
    if n <= 240:
        acc = (n * _PRIME64_1) & MASK64
        nb_rounds = n // 16
        for i in range(8):
            acc = (acc + _mix16b(data, 16 * i, secret, 16 * i)) & MASK64
        acc = _xxh3_avalanche(acc)
        for i in range(8, nb_rounds):
            acc = (acc + _mix16b(data, 16 * i, secret, 16 * (i - 8) + 3)) & MASK64
        acc = (acc + _mix16b(data, n - 16, secret, 136 - 17)) & MASK64
        return _xxh3_avalanche(acc)

    # Long path (n > 240) - used by all PGRK model payloads.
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
    nb_stripes_per_block = (len(secret) - 64) // 8  # 16
    block_len = 64 * nb_stripes_per_block  # 1024
    nb_blocks = (n - 1) // block_len

    for b in range(nb_blocks):
        base = b * block_len
        for s in range(nb_stripes_per_block):
            _accumulate_512(acc, data, base + s * 64, secret, s * 8)
        _scramble_acc(acc, secret, len(secret) - 64)

    nb_stripes = ((n - 1) - (block_len * nb_blocks)) // 64
    base = nb_blocks * block_len
    for s in range(nb_stripes):
        _accumulate_512(acc, data, base + s * 64, secret, s * 8)
    _accumulate_512(acc, data, n - 64, secret, len(secret) - 64 - 7)

    result = (n * _PRIME64_1) & MASK64
    for i in range(4):
        s_off = 11 + 16 * i
        lhs = acc[2 * i] ^ _u64_le(secret, s_off)
        rhs = acc[2 * i + 1] ^ _u64_le(secret, s_off + 8)
        result = (result + _mul128_fold64(lhs, rhs)) & MASK64
    return _xxh3_avalanche(result)


# ============================================================================
# Oblivious tree representation & PGRK binary encoder
# ============================================================================

class ObliviousTree:
    """Single depth-6 symmetric (oblivious) decision tree."""

    __slots__ = ("feat_idx", "thresholds", "leaf_values")

    def __init__(
        self,
        feat_idx: list[int],
        thresholds: list[float],
        leaf_values: list[float],
    ) -> None:
        assert len(feat_idx) == TREE_DEPTH
        assert len(thresholds) == TREE_DEPTH
        assert len(leaf_values) == NUM_LEAVES
        self.feat_idx = feat_idx
        self.thresholds = thresholds
        self.leaf_values = leaf_values

    def eval_one(self, features: list[float]) -> float:
        leaf = 0
        for d in range(TREE_DEPTH):
            x = features[self.feat_idx[d]]
            bit = 1 if x >= self.thresholds[d] else 0
            leaf = (leaf << 1) | bit
        return self.leaf_values[leaf]


def encode_pgrk(bias: float, trees: list[ObliviousTree]) -> bytes:
    """Encode an oblivious GBDT ensemble into the canonical `PGRK` binary format."""
    if not trees or len(trees) % TREES_PER_BLOCK != 0:
        raise ValueError(f"tree count must be a positive multiple of {TREES_PER_BLOCK}, got {len(trees)}")

    num_blocks = len(trees) // TREES_PER_BLOCK
    schema_hash = compute_feature_schema_hash()

    buf = bytearray()
    buf.extend(PGRK_MAGIC)
    buf.extend(struct.pack("<HHIfQ", PGRK_VERSION, TREE_DEPTH, num_blocks, float(bias), schema_hash))

    for b in range(num_blocks):
        block_trees = trees[b * TREES_PER_BLOCK : (b + 1) * TREES_PER_BLOCK]
        # thresholds: [depth][lane] as f32
        for d in range(TREE_DEPTH):
            for lane in range(TREES_PER_BLOCK):
                buf.extend(struct.pack("<f", float(block_trees[lane].thresholds[d])))
        # leaf_values: [leaf_idx][lane] as f32
        for leaf in range(NUM_LEAVES):
            for lane in range(TREES_PER_BLOCK):
                buf.extend(struct.pack("<f", float(block_trees[lane].leaf_values[leaf])))
        # feat_idx: [depth][lane] as u8
        for d in range(TREE_DEPTH):
            for lane in range(TREES_PER_BLOCK):
                buf.append(block_trees[lane].feat_idx[d] & 0xFF)

    checksum = xxh3_64(bytes(buf))
    buf.extend(struct.pack("<Q", checksum))
    return bytes(buf)


def eval_ensemble(bias: float, trees: list[ObliviousTree], features: list[float]) -> float:
    total = bias
    for t in trees:
        total += t.eval_one(features)
    return total


# ============================================================================
# Ranking metrics (NDCG@k, Top-1 Regret)
# ============================================================================

def compute_metrics(
    rows: list[dict[str, Any]],
    scores: list[float],
) -> dict[str, float]:
    groups: dict[str, list[tuple[float, int, int]]] = defaultdict(list)
    for idx, (row, sc) in enumerate(zip(rows, scores)):
        groups[row["query_id"]].append((sc, int(row["label"]), idx))

    sum_ndcg = {1: 0.0, 3: 0.0, 5: 0.0}
    sum_regret = 0.0
    n_groups = 0

    for items in groups.values():
        max_rel = max(r for _, r, _ in items)
        if max_rel == 0 or len(items) < 2:
            continue
        ranked = sorted(items, key=lambda t: (-t[0], t[2]))
        ideal = sorted((r for _, r, _ in items), reverse=True)
        for k in (1, 3, 5):
            dcg = sum(((1 << rel) - 1) / math.log2(i + 2) for i, (_, rel, _) in enumerate(ranked[:k]))
            idcg = sum(((1 << rel) - 1) / math.log2(i + 2) for i, rel in enumerate(ideal[:k]))
            sum_ndcg[k] += (dcg / idcg) if idcg > 0.0 else 1.0
        sum_regret += (max_rel - ranked[0][1]) / max_rel
        n_groups += 1

    if n_groups == 0:
        return {"ndcg1": 0.0, "ndcg3": 0.0, "ndcg5": 0.0, "regret": 0.0, "groups": 0}
    return {
        "ndcg1": sum_ndcg[1] / n_groups,
        "ndcg3": sum_ndcg[3] / n_groups,
        "ndcg5": sum_ndcg[5] / n_groups,
        "regret": sum_regret / n_groups,
        "groups": n_groups,
    }


# ============================================================================
# Backend 1: CatBoost YetiRank (optional)
# ============================================================================

def train_catboost(
    train_rows: list[dict[str, Any]],
    val_rows: list[dict[str, Any]],
    num_trees: int,
    lr: float,
    l2: float,
    seed: int,
) -> tuple[float, list[ObliviousTree]]:
    from catboost import CatBoostRanker, Pool  # type: ignore

    def make_pool(rows: list[dict[str, Any]]) -> Any:
        # CatBoost requires rows to be contiguous by group_id.
        ordered = sorted(rows, key=lambda r: r["query_id"])
        x = [r["features"] for r in ordered]
        y = [float(r["label"]) for r in ordered]
        g = [r["query_id"] for r in ordered]
        return Pool(data=x, label=y, group_id=g)

    train_pool = make_pool(train_rows)
    eval_pool = make_pool(val_rows) if val_rows else None

    model = CatBoostRanker(
        loss_function="YetiRank",
        depth=TREE_DEPTH,
        iterations=num_trees,
        learning_rate=lr,
        l2_leaf_reg=l2,
        random_seed=seed,
        verbose=False,
    )
    model.fit(train_pool, eval_set=eval_pool, use_best_model=False)

    with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
        tmp_path = tf.name
    try:
        model.save_model(tmp_path, format="json")
        with open(tmp_path, "r", encoding="utf-8") as fh:
            cb_json = json.load(fh)
    finally:
        if os.path.exists(tmp_path):
            os.remove(tmp_path)

    scale_bias = cb_json.get("scale_and_bias", [1.0, [0.0]])
    scale = float(scale_bias[0]) if isinstance(scale_bias[0], (int, float)) else 1.0
    raw_bias = scale_bias[1][0] if isinstance(scale_bias[1], list) else float(scale_bias[1])

    trees: list[ObliviousTree] = []
    for ob in cb_json["oblivious_trees"]:
        splits = ob["splits"]
        # Pad if CatBoost built a shallower tree.
        feat_idx: list[int] = []
        thresholds: list[float] = []
        for s in splits:
            feat_idx.append(int(s["float_feature_index"]))
            # CatBoost evaluates `x > border`, while our SIMD kernel evaluates `x >= threshold`.
            b32 = struct.unpack("<f", struct.pack("<f", float(s["border"])))[0]
            thresholds.append(math.nextafter(b32, math.inf))
        orig_depth = len(splits)
        while len(feat_idx) < TREE_DEPTH:
            feat_idx.append(0)
            thresholds.append(0.0)

        # CatBoost indexes leaves with split[0] as LSB; our kernel shifts left so split[0] is MSB.
        cb_leaves = [float(v) * scale for v in ob["leaf_values"]]
        reordered = [0.0] * NUM_LEAVES
        for our_idx in range(NUM_LEAVES):
            cb_idx = 0
            for d in range(orig_depth):
                bit = (our_idx >> (TREE_DEPTH - 1 - d)) & 1
                cb_idx |= bit << d
            reordered[our_idx] = cb_leaves[cb_idx]
        trees.append(ObliviousTree(feat_idx, thresholds, reordered))

    while len(trees) % TREES_PER_BLOCK != 0:
        trees.append(ObliviousTree([0] * TREE_DEPTH, [0.0] * TREE_DEPTH, [0.0] * NUM_LEAVES))
    return float(raw_bias), trees


# ============================================================================
# Backend 2: Zero-dependency pure-Python Oblivious Depth-6 Pairwise LambdaRank
# ============================================================================

def _build_feature_bins(
    x_mat: list[list[float]],
    max_bins: int = 16,
) -> tuple[list[list[int]], list[list[float]]]:
    """Quantile-bin each of the 32 features into <= `max_bins` bins for fast histogram splits."""
    n = len(x_mat)
    binned: list[list[int]] = []
    thresholds_per_feat: list[list[float]] = []

    for f in range(NUM_FEATURES):
        vals = sorted({x_mat[i][f] for i in range(n)})
        if len(vals) <= 1:
            binned.append([0] * n)
            thresholds_per_feat.append([])
            continue
        if len(vals) <= max_bins:
            # Midpoint thresholds between distinct sorted values.
            cuts = [0.5 * (vals[k] + vals[k + 1]) for k in range(len(vals) - 1)]
        else:
            # Evenly spaced quantile indices.
            cuts = []
            for b in range(1, max_bins):
                pos = int(round(b * (len(vals) - 1) / max_bins))
                cut = 0.5 * (vals[pos - 1] + vals[pos]) if pos > 0 else vals[0]
                if not cuts or cut > cuts[-1]:
                    cuts.append(cut)
        # Convert cuts to f32 precision so training splits match Rust f32 evaluation exactly!
        cuts_f32: list[float] = []
        for c in cuts:
            c32 = struct.unpack("<f", struct.pack("<f", float(c)))[0]
            if not cuts_f32 or c32 > cuts_f32[-1]:
                cuts_f32.append(c32)

        num_cuts = len(cuts_f32)
        col_bins = [0] * n
        for i in range(n):
            v = x_mat[i][f]
            # Binary search for first cut > v (so v >= cuts_f32[b-1] => bin >= b)
            lo = 0
            hi = num_cuts
            while lo < hi:
                mid = (lo + hi) >> 1
                if v >= cuts_f32[mid]:
                    lo = mid + 1
                else:
                    hi = mid
            col_bins[i] = lo
        binned.append(col_bins)
        thresholds_per_feat.append(cuts_f32)

    return binned, thresholds_per_feat


def _compute_lambdarank_gradients(
    groups: list[list[int]],
    labels: list[int],
    scores: list[float],
    sigma: float = 1.0,
) -> tuple[list[float], list[float]]:
    """Compute exact pairwise LambdaRank first/second derivatives (grad, hess)."""
    n = len(scores)
    grad = [0.0] * n
    hess = [0.0] * n

    for idxs in groups:
        m = len(idxs)
        if m < 2:
            continue
        # Current ranking by score descending.
        ranked = sorted(idxs, key=lambda idx: -scores[idx])
        rank_of: dict[int, int] = {}
        for pos, idx in enumerate(ranked):
            rank_of[idx] = pos

        ideal_rels = sorted((labels[idx] for idx in idxs), reverse=True)
        idcg = sum(((1 << r) - 1) / math.log2(pos + 2) for pos, r in enumerate(ideal_rels))
        if idcg <= 0.0:
            continue
        inv_idcg = 1.0 / idcg

        for a in range(m):
            i = idxs[a]
            yi = labels[i]
            ri = rank_of[i]
            disc_i = 1.0 / math.log2(ri + 2)
            gain_i = (1 << yi) - 1
            si = scores[i]
            for b in range(m):
                j = idxs[b]
                yj = labels[j]
                if yi <= yj:
                    continue
                rj = rank_of[j]
                disc_j = 1.0 / math.log2(rj + 2)
                gain_j = (1 << yj) - 1
                delta_ndcg = abs((gain_i - gain_j) * (disc_i - disc_j)) * inv_idcg
                if delta_ndcg < 1e-12:
                    continue
                diff = sigma * (si - scores[j])
                if diff > 35.0:
                    p_ij = 0.0
                elif diff < -35.0:
                    p_ij = 1.0
                else:
                    p_ij = 1.0 / (1.0 + math.exp(diff))
                lam = -sigma * delta_ndcg * p_ij
                w = sigma * sigma * delta_ndcg * p_ij * (1.0 - p_ij)
                grad[i] += lam
                grad[j] -= lam
                hess[i] += w
                hess[j] += w

    return grad, hess


def train_pure_python(
    train_rows: list[dict[str, Any]],
    num_trees: int,
    lr: float,
    l2: float,
    seed: int,
) -> tuple[float, list[ObliviousTree]]:
    """Train an oblivious depth-6 pairwise LambdaRank GBDT in pure Python 3.12."""
    rng = random.Random(seed)
    n = len(train_rows)
    x_mat = [r["features"] for r in train_rows]
    labels = [int(r["label"]) for r in train_rows]

    group_map: dict[str, list[int]] = defaultdict(list)
    for i, r in enumerate(train_rows):
        group_map[r["query_id"]].append(i)
    groups = list(group_map.values())

    binned, cuts_per_feat = _build_feature_bins(x_mat, max_bins=16)
    active_feats = [f for f in range(NUM_FEATURES) if cuts_per_feat[f]]

    scores = [0.0] * n
    trees: list[ObliviousTree] = []

    for _tree_idx in range(num_trees):
        grad, hess = _compute_lambdarank_gradients(groups, labels, scores, sigma=1.0)
        leaf_ids = [0] * n
        tree_feats: list[int] = []
        tree_thresh: list[float] = []

        # Subsample 80% of features per depth level for slight regularization & diversity.
        for depth in range(TREE_DEPTH):
            num_cur_leaves = 1 << depth
            best_gain = -1.0
            best_feat = active_feats[0] if active_feats else 0
            best_cut = 0.0

            cand_feats = active_feats
            if len(active_feats) > 12:
                k_sub = max(12, int(len(active_feats) * 0.85))
                cand_feats = rng.sample(active_feats, k_sub)

            for f in cand_feats:
                cuts = cuts_per_feat[f]
                num_bins = len(cuts) + 1
                col = binned[f]

                # Accumulate per-(leaf, bin) gradient and hessian histograms.
                size = num_cur_leaves * num_bins
                g_hist = [0.0] * size
                h_hist = [0.0] * size
                for i in range(n):
                    slot = leaf_ids[i] * num_bins + col[i]
                    g_hist[slot] += grad[i]
                    h_hist[slot] += hess[i]

                # Evaluate all candidate thresholds for feature `f` simultaneously across all leaves.
                # For cut index `c` (0..len(cuts)-1), left = bins 0..=c, right = bins c+1..num_bins-1.
                tot_g = [0.0] * num_cur_leaves
                tot_h = [0.0] * num_cur_leaves
                for lf in range(num_cur_leaves):
                    base = lf * num_bins
                    sg = 0.0
                    sh = 0.0
                    for b in range(num_bins):
                        sg += g_hist[base + b]
                        sh += h_hist[base + b]
                    tot_g[lf] = sg
                    tot_h[lf] = sh

                left_g = [0.0] * num_cur_leaves
                left_h = [0.0] * num_cur_leaves
                for c in range(len(cuts)):
                    gain = 0.0
                    for lf in range(num_cur_leaves):
                        slot = lf * num_bins + c
                        lg = left_g[lf] + g_hist[slot]
                        lh = left_h[lf] + h_hist[slot]
                        left_g[lf] = lg
                        left_h[lf] = lh
                        rg = tot_g[lf] - lg
                        rh = tot_h[lf] - lh
                        gain += (lg * lg) / (lh + l2) + (rg * rg) / (rh + l2)
                    if gain > best_gain:
                        best_gain = gain
                        best_feat = f
                        best_cut = cuts[c]

            tree_feats.append(best_feat)
            tree_thresh.append(best_cut)

            # Advance leaf assignments identically to Rust: `leaf_idx = (leaf_idx << 1) | (x >= thresh)`.
            for i in range(n):
                bit = 1 if x_mat[i][best_feat] >= best_cut else 0
                leaf_ids[i] = (leaf_ids[i] << 1) | bit

        # Compute optimal regularized Newton leaf values.
        leaf_g = [0.0] * NUM_LEAVES
        leaf_h = [0.0] * NUM_LEAVES
        for i in range(n):
            lf = leaf_ids[i]
            leaf_g[lf] += grad[i]
            leaf_h[lf] += hess[i]

        leaf_vals = [0.0] * NUM_LEAVES
        for lf in range(NUM_LEAVES):
            if leaf_h[lf] > 1e-12 or abs(leaf_g[lf]) > 1e-12:
                step = -lr * leaf_g[lf] / (leaf_h[lf] + l2)
                leaf_vals[lf] = max(-5.0, min(5.0, step))

        for i in range(n):
            scores[i] += leaf_vals[leaf_ids[i]]

        trees.append(ObliviousTree(tree_feats, tree_thresh, leaf_vals))

    return 0.0, trees


# ============================================================================
# CLI entrypoint
# ============================================================================

def load_dataset(path: str) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    with open(path, "r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            rows.append(json.loads(line))
    return rows


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Train a depth-6 oblivious GBDT impact ranker and export PGRK binary."
    )
    parser.add_argument("--dataset", required=True, help="Path to JSONL dataset from remediation_eval")
    parser.add_argument("--out", required=True, help="Output path for trained .pgrk model")
    parser.add_argument("--trees", type=int, default=64, help="Number of trees (multiple of 8, default 64)")
    parser.add_argument("--lr", type=float, default=0.18, help="Learning rate (default 0.18)")
    parser.add_argument("--l2", type=float, default=1.0, help="L2 leaf regularization (default 1.0)")
    parser.add_argument("--seed", type=int, default=42, help="Random seed (default 42)")
    parser.add_argument(
        "--backend",
        choices=("auto", "catboost", "pure"),
        default="auto",
        help="Training backend (default: auto -> catboost if installed, else pure-Python LambdaRank)",
    )
    args = parser.parse_args()

    if args.trees <= 0 or args.trees % TREES_PER_BLOCK != 0:
        raise SystemExit(f"--trees must be a positive multiple of {TREES_PER_BLOCK}, got {args.trees}")

    rows = load_dataset(args.dataset)
    if not rows:
        raise SystemExit(f"Dataset {args.dataset} is empty")

    train_rows = [r for r in rows if r.get("split") == "train"]
    val_rows = [r for r in rows if r.get("split") == "val"]
    test_rows = [r for r in rows if r.get("split") == "test"]
    if not train_rows:
        train_rows = rows

    use_catboost = False
    if args.backend == "catboost":
        use_catboost = True
    elif args.backend == "auto":
        try:
            import catboost  # noqa: F401
            use_catboost = True
        except ImportError:
            use_catboost = False

    backend_name = "catboost (YetiRank)" if use_catboost else "pure-python (Oblivious LambdaRank)"
    print(
        f"Training impact ranker: backend={backend_name}, trees={args.trees}, "
        f"depth={TREE_DEPTH}, train={len(train_rows)}, val={len(val_rows)}, test={len(test_rows)}"
    )

    t0 = time.perf_counter()
    if use_catboost:
        bias, trees = train_catboost(train_rows, val_rows, args.trees, args.lr, args.l2, args.seed)
    else:
        bias, trees = train_pure_python(train_rows, args.trees, args.lr, args.l2, args.seed)
    train_secs = time.perf_counter() - t0

    pgrk_bytes = encode_pgrk(bias, trees)
    out_dir = os.path.dirname(os.path.abspath(args.out))
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
    with open(args.out, "wb") as fh:
        fh.write(pgrk_bytes)

    schema_hash = compute_feature_schema_hash()
    print(
        f"Exported PGRK model to {args.out}: {len(pgrk_bytes)} bytes "
        f"({len(trees)} trees, schema_hash=0x{schema_hash:016x}, train_time={train_secs:.2f}s)"
    )
    print()

    # Evaluate train / val / test splits.
    print(f"{'Split':<8} {'Ranker':<14} {'NDCG@1':>8} {'NDCG@3':>8} {'NDCG@5':>8} {'Regret':>8}")
    print("-" * 58)
    gate_summary: dict[str, dict[str, float]] = {}
    for split_name, split_rows in (("train", train_rows), ("val", val_rows), ("test", test_rows)):
        if not split_rows:
            continue
        gbdt_scores = [eval_ensemble(bias, trees, r["features"]) for r in split_rows]
        heur_scores = [float(r["heuristic_score"]) for r in split_rows]
        sev_scores = [float(r["severity_ord"]) for r in split_rows]

        m_gbdt = compute_metrics(split_rows, gbdt_scores)
        m_heur = compute_metrics(split_rows, heur_scores)
        m_sev = compute_metrics(split_rows, sev_scores)

        print(
            f"{split_name:<8} {'GBDT':<14} {m_gbdt['ndcg1']:>8.4f} {m_gbdt['ndcg3']:>8.4f} "
            f"{m_gbdt['ndcg5']:>8.4f} {m_gbdt['regret']:>8.4f}"
        )
        print(
            f"{split_name:<8} {'Heuristic':<14} {m_heur['ndcg1']:>8.4f} {m_heur['ndcg3']:>8.4f} "
            f"{m_heur['ndcg5']:>8.4f} {m_heur['regret']:>8.4f}"
        )
        print(
            f"{split_name:<8} {'SeverityOnly':<14} {m_sev['ndcg1']:>8.4f} {m_sev['ndcg3']:>8.4f} "
            f"{m_sev['ndcg5']:>8.4f} {m_sev['regret']:>8.4f}"
        )
        if split_name == "test":
            gate_summary = {"gbdt": m_gbdt, "heur": m_heur}

    if gate_summary:
        g = gate_summary["gbdt"]
        h = gate_summary["heur"]
        ok = (
            g["ndcg1"] >= h["ndcg1"]
            and g["ndcg3"] >= h["ndcg3"]
            and g["regret"] <= h["regret"]
        )
        print()
        print(
            f"Go/No-Go Gate (held-out test): {'GO' if ok else 'NO-GO'} "
            f"(NDCG@1 {g['ndcg1']:.4f} vs {h['ndcg1']:.4f}, "
            f"NDCG@3 {g['ndcg3']:.4f} vs {h['ndcg3']:.4f}, "
            f"Regret {g['regret']:.4f} vs {h['regret']:.4f})"
        )


if __name__ == "__main__":
    main()
