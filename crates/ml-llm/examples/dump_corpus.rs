//! Corpus generator and `.pslm` verification CLI for `pg-plansight-ml-llm`.
//!
//! # Modes
//!
//! 1. **Corpus generation** (default or `--out <path.jsonl>`):
//!    Synthesizes a diverse, schema-disjoint corpus of PostgreSQL
//!    `EXPLAIN (ANALYZE, BUFFERS)` plans covering major `FindingType` cascades
//!    with identifier randomization across `train` / `val` / `test` splits.
//!    Each plan is parsed with `TextPlanParser`, analyzed with
//!    `AnalysisEngineBuilder::new().with_default_analyzers().build()`,
//!    serialized via `serialize_plan_prompt`, summarized via
//!    `summarize_template`, and verified via `GroundingVerifier`.
//!
//! 2. **Binary `.pslm` verification** (`--verify-pslm <path.pslm>`):
//!    Loads a `.pslm` container via `decode_pslm` + `LlmModel::from_pslm`,
//!    runs a forward + autoregressive greedy decode pass on a real serialized
//!    plan prompt, verifies finite logits and deterministic output, and prints
//!    latency and verification statistics.

use chrono::Utc;
use pg_plansight_core::analysis::AnalysisContext;
use pg_plansight_core::analysis::engine::AnalysisEngineBuilder;
use pg_plansight_core::parsing::{ParseMetadata, PlanParserCore, TextPlanParser};
use pg_plansight_ml_llm::{
    BpeTokenizer, GenerateConfig, GroundingVerifier, KvCache, LlmModel, ScratchArena, decode_pslm,
    serialize_plan_prompt, summarize_template,
};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

/// Deterministic SplitMix64 PRNG for reproducible corpus augmentation.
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

    fn range_u64(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
        if hi_inclusive <= lo {
            return lo;
        }
        let span = hi_inclusive - lo + 1;
        lo + (self.next_u64() % span)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % items.len();
        &items[idx]
    }
}

#[derive(Debug, Clone, Copy)]
enum Split {
    Train,
    Val,
    Test,
}

impl Split {
    fn as_str(self) -> &'static str {
        match self {
            Self::Train => "train",
            Self::Val => "val",
            Self::Test => "test",
        }
    }
}

/// Disjoint identifier pools per split so student LLMs must copy table/index
/// names from `[PLAN]` rather than memorizing schema identifiers.
struct SchemaDomain {
    domain_name: &'static str,
    primary_tables: &'static [&'static str],
    secondary_tables: &'static [&'static str],
    filter_cols: &'static [&'static str],
    join_cols: &'static [&'static str],
    sort_cols: &'static [&'static str],
    index_prefixes: &'static [&'static str],
}

const TRAIN_DOMAIN: SchemaDomain = SchemaDomain {
    domain_name: "commerce_ops",
    primary_tables: &[
        "orders",
        "shipments",
        "invoices",
        "line_items",
        "payments",
        "refunds",
        "cart_events",
        "fulfillments",
    ],
    secondary_tables: &[
        "customers",
        "merchants",
        "warehouses",
        "products",
        "suppliers",
        "carriers",
    ],
    filter_cols: &["status", "region_code", "channel", "tier", "currency"],
    join_cols: &["customer_id", "merchant_id", "product_id", "warehouse_id"],
    sort_cols: &["created_at", "updated_at", "total_cents", "dispatched_at"],
    index_prefixes: &["idx", "ix", "btree"],
};

const VAL_DOMAIN: SchemaDomain = SchemaDomain {
    domain_name: "telemetry_cloud",
    primary_tables: &[
        "metric_samples",
        "trace_spans",
        "log_entries",
        "alert_events",
    ],
    secondary_tables: &["clusters", "workloads", "namespaces", "hosts"],
    filter_cols: &["severity", "env_tag", "collector", "zone"],
    join_cols: &["cluster_id", "workload_id", "host_id"],
    sort_cols: &["ingested_at", "observed_at", "latency_us"],
    index_prefixes: &["val_idx", "tlm_ix"],
};

const TEST_DOMAIN: SchemaDomain = SchemaDomain {
    domain_name: "healthcare_ledger",
    primary_tables: &[
        "encounters",
        "lab_results",
        "prescriptions",
        "claims_ledger",
    ],
    secondary_tables: &["patients", "clinics", "providers", "insurers"],
    filter_cols: &["claim_state", "department", "priority_code", "ward"],
    join_cols: &["patient_id", "clinic_id", "provider_id"],
    sort_cols: &["admitted_at", "billed_at", "recorded_at"],
    index_prefixes: &["hc_idx", "med_ix"],
};

#[derive(Debug, Clone, Copy)]
enum Scenario {
    StaleStatsNestedLoopDiskSort,
    MissingIndexSeqScan,
    HashJoinMemorySpill,
    LossyBitmapHeapScan,
    IndexOnlyScanHeapFetches,
    CleanFastPlan,
}

impl Scenario {
    const ALL: [Self; 6] = [
        Self::StaleStatsNestedLoopDiskSort,
        Self::MissingIndexSeqScan,
        Self::HashJoinMemorySpill,
        Self::LossyBitmapHeapScan,
        Self::IndexOnlyScanHeapFetches,
        Self::CleanFastPlan,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::StaleStatsNestedLoopDiskSort => "stale_stats_nested_loop_disk_sort",
            Self::MissingIndexSeqScan => "missing_index_seq_scan",
            Self::HashJoinMemorySpill => "hash_join_memory_spill",
            Self::LossyBitmapHeapScan => "lossy_bitmap_heap_scan",
            Self::IndexOnlyScanHeapFetches => "index_only_scan_heap_fetches",
            Self::CleanFastPlan => "clean_fast_plan",
        }
    }
}

struct GeneratedPlan {
    plan_text: String,
    sql: String,
    exec_ms: f64,
}

fn domain_for_split(split: Split) -> &'static SchemaDomain {
    match split {
        Split::Train => &TRAIN_DOMAIN,
        Split::Val => &VAL_DOMAIN,
        Split::Test => &TEST_DOMAIN,
    }
}

fn synthesize_plan(scenario: Scenario, split: Split, rng: &mut SplitMix64) -> GeneratedPlan {
    let dom = domain_for_split(split);
    let suffix = rng.range_u64(1, 99);
    let t1 = format!("{}_{suffix}", rng.pick(dom.primary_tables));
    let t2 = format!("{}_{suffix}", rng.pick(dom.secondary_tables));
    let fcol = *rng.pick(dom.filter_cols);
    let jcol = *rng.pick(dom.join_cols);
    let scol = *rng.pick(dom.sort_cols);
    let ipfx = *rng.pick(dom.index_prefixes);

    match scenario {
        Scenario::StaleStatsNestedLoopDiskSort => {
            let est_outer = rng.range_u64(40, 200);
            let act_outer = rng.range_u64(25_000, 80_000);
            let removed = rng.range_u64(300_000, 1_500_000);
            let scan_ms = (act_outer as f64) * 0.005 + 80.0;
            let inner_ms_per_loop = 0.025 + (rng.range_u64(1, 15) as f64) * 0.001;
            let nl_ms = scan_ms + inner_ms_per_loop * (act_outer as f64);
            let sort_ms = nl_ms + 320.0 + (rng.range_u64(50, 400) as f64);
            let exec_ms = sort_ms + 2.4;
            let plan_ms = 0.35 + (rng.range_u64(1, 30) as f64) * 0.02;
            let disk_kb = rng.range_u64(12_000, 96_000);
            let shared_hit = rng.range_u64(40_000, 200_000);
            let shared_read = rng.range_u64(4_000, 28_000);
            let temp_blks = disk_kb / 8;
            let idx_t2 = format!("{ipfx}_{t2}_id");

            let plan_text = format!(
                "Sort  (cost=18420.50..18421.75 rows={est_outer} width=96) (actual time={nl_ms:.3}..{sort_ms:.3} rows={act_outer} loops=1)\n\
                 \x20\x20Sort Key: a.{scol} DESC\n\
                 \x20\x20Sort Method: external merge  Disk: {disk_kb}kB\n\
                 \x20\x20Buffers: shared hit={shared_hit} read={shared_read}, temp read={temp_blks} written={temp_blks}\n\
                 \x20\x20->  Nested Loop  (cost=0.43..18405.10 rows={est_outer} width=96) (actual time=1.150..{nl_ms:.3} rows={act_outer} loops=1)\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20Buffers: shared hit={shared_hit} read={shared_read}\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20->  Seq Scan on {t1} a  (cost=0.00..16200.00 rows={est_outer} width=48) (actual time=0.080..{scan_ms:.3} rows={act_outer} loops=1)\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20Filter: ({fcol} = 'active'::text)\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20Rows Removed by Filter: {removed}\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20Buffers: shared hit={hit1} read={read1}\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20->  Index Scan using {idx_t2} on {t2} b  (cost=0.43..4.85 rows=1 width=48) (actual time={inner_ms_per_loop:.3}..{inner_ms_per_loop:.3} rows=1 loops={act_outer})\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20Index Cond: (id = a.{jcol})\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20Buffers: shared hit={hit2} read={read2}\n\
                 Planning Time: {plan_ms:.3} ms\n\
                 Execution Time: {exec_ms:.3} ms",
                hit1 = shared_hit / 4,
                read1 = shared_read / 2,
                hit2 = shared_hit - shared_hit / 4,
                read2 = shared_read - shared_read / 2,
            );
            let sql = format!(
                "SELECT a.*, b.* FROM {t1} a JOIN {t2} b ON b.id = a.{jcol} WHERE a.{fcol} = 'active' ORDER BY a.{scol} DESC"
            );
            GeneratedPlan {
                plan_text,
                sql,
                exec_ms,
            }
        }

        Scenario::MissingIndexSeqScan => {
            let est_rows = rng.range_u64(150, 1_200);
            let act_rows = rng.range_u64(120, 1_500);
            let removed = rng.range_u64(500_000, 3_000_000);
            let total_cost = 25_000.0 + (removed as f64) * 0.025;
            let scan_ms = 220.0 + (removed as f64) * 0.00045;
            let exec_ms = scan_ms + 0.85;
            let plan_ms = 0.18 + (rng.range_u64(1, 15) as f64) * 0.01;
            let shared_hit = rng.range_u64(2_000, 12_000);
            let shared_read = rng.range_u64(18_000, 95_000);

            let plan_text = format!(
                "Seq Scan on {t1}  (cost=0.00..{total_cost:.2} rows={est_rows} width=72) (actual time=1.420..{scan_ms:.3} rows={act_rows} loops=1)\n\
                 \x20\x20Filter: ({fcol} = 'pending'::text)\n\
                 \x20\x20Rows Removed by Filter: {removed}\n\
                 \x20\x20Buffers: shared hit={shared_hit} read={shared_read}\n\
                 Planning Time: {plan_ms:.3} ms\n\
                 Execution Time: {exec_ms:.3} ms"
            );
            let sql = format!("SELECT * FROM {t1} WHERE {fcol} = 'pending'");
            GeneratedPlan {
                plan_text,
                sql,
                exec_ms,
            }
        }

        Scenario::HashJoinMemorySpill => {
            let outer_rows = rng.range_u64(120_000, 450_000);
            let inner_rows = rng.range_u64(80_000, 260_000);
            let out_rows = rng.range_u64(90_000, 320_000);
            let outer_ms = 140.0 + (outer_rows as f64) * 0.0012;
            let inner_ms = 95.0 + (inner_rows as f64) * 0.0011;
            let hash_ms = inner_ms + 85.0;
            let join_ms = outer_ms + hash_ms + 420.0;
            let exec_ms = join_ms + 3.1;
            let plan_ms = 0.55 + (rng.range_u64(1, 20) as f64) * 0.02;
            let batches = *rng.pick(&[4u64, 8, 16, 32]);
            let mem_kb = rng.range_u64(4096, 8192);
            let temp_blks = rng.range_u64(6_000, 35_000);
            let hit = rng.range_u64(15_000, 80_000);
            let read = rng.range_u64(10_000, 45_000);

            let plan_text = format!(
                "Hash Join  (cost=14500.00..89200.50 rows={out_rows} width=112) (actual time={hash_ms:.3}..{join_ms:.3} rows={out_rows} loops=1)\n\
                 \x20\x20Hash Cond: (a.{jcol} = b.id)\n\
                 \x20\x20Buffers: shared hit={hit} read={read}, temp read={temp_blks} written={temp_blks}\n\
                 \x20\x20->  Seq Scan on {t1} a  (cost=0.00..31200.00 rows={outer_rows} width=56) (actual time=0.045..{outer_ms:.3} rows={outer_rows} loops=1)\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20Buffers: shared hit={hit1} read={read1}\n\
                 \x20\x20->  Hash  (cost=11200.00..11200.00 rows={inner_rows} width=56) (actual time={hash_ms:.3}..{hash_ms:.3} rows={inner_rows} loops=1)\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20Buckets: 65536  Batches: {batches}  Memory Usage: {mem_kb}kB\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20Buffers: shared hit={hit2} read={read2}, temp written={temp_blks}\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20->  Seq Scan on {t2} b  (cost=0.00..11200.00 rows={inner_rows} width=56) (actual time=0.030..{inner_ms:.3} rows={inner_rows} loops=1)\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20Buffers: shared hit={hit2} read={read2}\n\
                 Planning Time: {plan_ms:.3} ms\n\
                 Execution Time: {exec_ms:.3} ms",
                hit1 = hit / 2,
                read1 = read / 2,
                hit2 = hit - hit / 2,
                read2 = read - read / 2,
            );
            let sql = format!("SELECT a.*, b.* FROM {t1} a JOIN {t2} b ON a.{jcol} = b.id");
            GeneratedPlan {
                plan_text,
                sql,
                exec_ms,
            }
        }

        Scenario::LossyBitmapHeapScan => {
            let est_rows = rng.range_u64(4_000, 18_000);
            let act_rows = rng.range_u64(35_000, 120_000);
            let recheck_removed = rng.range_u64(180_000, 900_000);
            let exact_blks = rng.range_u64(100, 800);
            let lossy_blks = rng.range_u64(4_000, 22_000);
            let idx_ms = 18.0 + (rng.range_u64(5, 40) as f64);
            let heap_ms = idx_ms + 280.0 + (lossy_blks as f64) * 0.04;
            let exec_ms = heap_ms + 1.5;
            let plan_ms = 0.25 + (rng.range_u64(1, 12) as f64) * 0.01;
            let idx_name = format!("{ipfx}_{t1}_{fcol}");
            let shared_hit = rng.range_u64(5_000, 25_000);
            let shared_read = rng.range_u64(8_000, 40_000);

            let plan_text = format!(
                "Bitmap Heap Scan on {t1}  (cost=420.50..32400.00 rows={est_rows} width=64) (actual time={idx_ms:.3}..{heap_ms:.3} rows={act_rows} loops=1)\n\
                 \x20\x20Recheck Cond: ({fcol} = 'queued'::text)\n\
                 \x20\x20Rows Removed by Index Recheck: {recheck_removed}\n\
                 \x20\x20Heap Blocks: exact={exact_blks} lossy={lossy_blks}\n\
                 \x20\x20Buffers: shared hit={shared_hit} read={shared_read}\n\
                 \x20\x20->  Bitmap Index Scan on {idx_name}  (cost=0.00..415.00 rows={est_rows} width=0) (actual time=1.200..{idx_ms:.3} rows={act_rows} loops=1)\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20Index Cond: ({fcol} = 'queued'::text)\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20Buffers: shared hit={idx_hit} read={idx_read}\n\
                 Planning Time: {plan_ms:.3} ms\n\
                 Execution Time: {exec_ms:.3} ms",
                idx_hit = shared_hit / 5,
                idx_read = shared_read / 10,
            );
            let sql = format!("SELECT * FROM {t1} WHERE {fcol} = 'queued'");
            GeneratedPlan {
                plan_text,
                sql,
                exec_ms,
            }
        }

        Scenario::IndexOnlyScanHeapFetches => {
            let est_rows = rng.range_u64(5_000, 25_000);
            let act_rows = rng.range_u64(15_000, 85_000);
            let heap_fetches = act_rows - rng.range_u64(0, 500);
            let scan_ms = 120.0 + (heap_fetches as f64) * 0.008;
            let exec_ms = scan_ms + 1.1;
            let plan_ms = 0.21 + (rng.range_u64(1, 10) as f64) * 0.01;
            let idx_name = format!("{ipfx}_{t1}_{scol}_cov");
            let shared_hit = rng.range_u64(12_000, 60_000);
            let shared_read = rng.range_u64(3_000, 25_000);

            let plan_text = format!(
                "Index Only Scan using {idx_name} on {t1}  (cost=0.56..14800.00 rows={est_rows} width=24) (actual time=0.220..{scan_ms:.3} rows={act_rows} loops=1)\n\
                 \x20\x20Index Cond: ({scol} >= '2026-01-01'::timestamp)\n\
                 \x20\x20Heap Fetches: {heap_fetches}\n\
                 \x20\x20Buffers: shared hit={shared_hit} read={shared_read}\n\
                 Planning Time: {plan_ms:.3} ms\n\
                 Execution Time: {exec_ms:.3} ms"
            );
            let sql = format!("SELECT {scol} FROM {t1} WHERE {scol} >= '2026-01-01'");
            GeneratedPlan {
                plan_text,
                sql,
                exec_ms,
            }
        }

        Scenario::CleanFastPlan => {
            let rows = rng.range_u64(1, 25);
            let scan_ms = 0.04 + (rng.range_u64(1, 20) as f64) * 0.01;
            let exec_ms = scan_ms + 0.03;
            let plan_ms = 0.09 + (rng.range_u64(1, 8) as f64) * 0.01;
            let idx_name = format!("{ipfx}_{t1}_{jcol}_pk");
            let shared_hit = rng.range_u64(3, 12);

            let plan_text = format!(
                "Index Only Scan using {idx_name} on {t1}  (cost=0.43..8.45 rows={rows} width=32) (actual time=0.015..{scan_ms:.3} rows={rows} loops=1)\n\
                 \x20\x20Index Cond: ({jcol} = 42)\n\
                 \x20\x20Heap Fetches: 0\n\
                 \x20\x20Buffers: shared hit={shared_hit}\n\
                 Planning Time: {plan_ms:.3} ms\n\
                 Execution Time: {exec_ms:.3} ms"
            );
            let sql = format!("SELECT {jcol} FROM {t1} WHERE {jcol} = 42");
            GeneratedPlan {
                plan_text,
                sql,
                exec_ms,
            }
        }
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn split_for_index(idx: usize, total: usize) -> Split {
    let train_end = (total * 80) / 100;
    let val_end = (total * 90) / 100;
    if idx < train_end {
        Split::Train
    } else if idx < val_end {
        Split::Val
    } else {
        Split::Test
    }
}

fn run_verify_pslm(path: &PathBuf) -> Result<(), String> {
    let raw = fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let t_load = Instant::now();
    let pslm = decode_pslm(&raw).map_err(|e| format!("decode_pslm failed: {e}"))?;
    let model =
        LlmModel::from_pslm(&pslm).map_err(|e| format!("LlmModel::from_pslm failed: {e}"))?;
    let load_ms = t_load.elapsed().as_secs_f64() * 1_000.0;

    let cfg = model.config();
    println!("=== PSLM Verification ===");
    println!("File:          {} ({} bytes)", path.display(), raw.len());
    println!("Checksum:      {:#018x} (xxh3_64 VALID)", pslm.checksum);
    println!("Tensors:       {}", pslm.entries().len());
    println!(
        "Config:        vocab={} dim={} hidden={} layers={} heads={} kv_heads={} max_seq={}",
        cfg.vocab_size,
        cfg.dim,
        cfg.hidden_dim,
        cfg.n_layers,
        cfg.n_heads,
        cfg.n_kv_heads,
        cfg.max_seq_len
    );
    println!("SIMD backend:  {}", model.kernels().name);
    println!("Load time:     {load_ms:.2} ms");

    // Build a real serialized plan prompt through the full core + ml-llm pipeline.
    let mut rng = SplitMix64::new(7);
    let sample = synthesize_plan(
        Scenario::StaleStatsNestedLoopDiskSort,
        Split::Test,
        &mut rng,
    );
    let parser = TextPlanParser::new().map_err(|e| format!("TextPlanParser::new: {e}"))?;
    let meta = ParseMetadata::new(Utc::now(), sample.exec_ms, sample.sql);
    let parsed = parser
        .parse(&sample.plan_text, meta)
        .map_err(|e| format!("plan parse failed: {e}"))?
        .parsed_plan;
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    let ctx = AnalysisContext::new().with_query_duration(sample.exec_ms);
    let combined = engine.analyze(&parsed, &ctx).combined_result;
    let prompt = serialize_plan_prompt(&parsed, &combined, None);

    let tok = BpeTokenizer::byte_level_default();
    let mut prompt_ids = tok.encode(&prompt, true);
    for id in &mut prompt_ids {
        if *id >= cfg.vocab_size {
            *id %= cfg.vocab_size;
        }
    }

    // 1. Single-token forward sanity check (verify finite logits).
    let mut kv = KvCache::new(cfg);
    let mut scratch = ScratchArena::new(cfg);
    let first_tok = prompt_ids.first().copied().unwrap_or(cfg.bos_token_id);
    let logits = model.forward_token(first_tok, 0, &mut kv, &mut scratch);
    if logits.len() != cfg.vocab_size as usize {
        return Err(format!(
            "logits len mismatch: expected {}, got {}",
            cfg.vocab_size,
            logits.len()
        ));
    }
    if let Some((idx, v)) = logits.iter().enumerate().find(|(_, v)| !v.is_finite()) {
        return Err(format!("non-finite logit at index {idx}: {v}"));
    }

    // 2. Autoregressive greedy generation + determinism check.
    let gen_cfg = GenerateConfig {
        max_new_tokens: 16,
        temperature: 0.0,
        top_p: 1.0,
        seed: 42,
    };
    let cancel = AtomicBool::new(false);

    let t_gen = Instant::now();
    let out1 = model.generate(&prompt_ids, &gen_cfg, &cancel);
    let gen_ms = t_gen.elapsed().as_secs_f64() * 1_000.0;
    let out2 = model.generate(&prompt_ids, &gen_cfg, &cancel);

    if out1.cancelled || out2.cancelled {
        return Err("generation unexpectedly cancelled".to_string());
    }
    if out1.tokens != out2.tokens {
        return Err("greedy generation was not deterministic across identical runs".to_string());
    }

    let decoded = tok.decode(&out1.tokens);
    let tok_per_sec = if gen_ms > 0.0 {
        (out1.tokens.len() as f64) / (gen_ms / 1_000.0)
    } else {
        0.0
    };

    println!("Prompt tokens: {}", prompt_ids.len());
    println!(
        "Generated:     {} tokens (stopped_on_eos={}) in {:.2} ms ({:.1} tok/s)",
        out1.tokens.len(),
        out1.stopped_on_eos,
        gen_ms,
        tok_per_sec
    );
    println!("Token IDs:     {:?}", out1.tokens);
    println!("Decoded preview: {:?}", decoded);
    println!("Status:        PASS (checksum, finite logits, deterministic decode verified)");
    Ok(())
}

fn run_dump_corpus(out_path: Option<&PathBuf>, count: usize, seed: u64) -> Result<(), String> {
    let parser = TextPlanParser::new().map_err(|e| format!("TextPlanParser::new: {e}"))?;
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    let verifier = GroundingVerifier::new();
    let mut rng = SplitMix64::new(seed);

    let mut writer: Option<BufWriter<File>> = match out_path {
        Some(p) => {
            if let Some(parent) = p.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create dir {}: {e}", parent.display()))?;
            }
            let file =
                File::create(p).map_err(|e| format!("failed to create {}: {e}", p.display()))?;
            Some(BufWriter::new(file))
        }
        None => None,
    };

    let mut split_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut scenario_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut finding_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut grounding_passes = 0usize;
    let mut grounding_failures = 0usize;
    let mut total_prompt_chars = 0usize;
    let mut total_target_chars = 0usize;
    let mut sample_pair: Option<(String, String)> = None;

    for idx in 0..count {
        let split = split_for_index(idx, count);
        let scenario = Scenario::ALL[idx % Scenario::ALL.len()];
        let dom = domain_for_split(split);
        let generated = synthesize_plan(scenario, split, &mut rng);

        let meta = ParseMetadata::new(Utc::now(), generated.exec_ms, generated.sql);
        let parsed = parser
            .parse(&generated.plan_text, meta)
            .map_err(|e| {
                format!(
                    "failed to parse generated plan #{idx} ({:?}): {e}",
                    scenario
                )
            })?
            .parsed_plan;

        let ctx = AnalysisContext::new().with_query_duration(generated.exec_ms);
        let combined = engine.analyze(&parsed, &ctx).combined_result;

        let prompt = serialize_plan_prompt(&parsed, &combined, None);
        let target = summarize_template(&parsed, &combined);
        let report = verifier.verify(&target, &parsed, &combined);

        let mut ftypes: Vec<String> = combined
            .all_findings()
            .into_iter()
            .map(|f| format!("{:?}", f.finding_type))
            .collect();
        ftypes.sort();
        ftypes.dedup();

        for ft in &ftypes {
            *finding_counts.entry(ft.clone()).or_insert(0) += 1;
        }
        *split_counts.entry(split.as_str()).or_insert(0) += 1;
        *scenario_counts.entry(scenario.as_str()).or_insert(0) += 1;
        total_prompt_chars += prompt.len();
        total_target_chars += target.len();

        if report.strict_pass {
            grounding_passes += 1;
        } else {
            grounding_failures += 1;
            eprintln!(
                "GROUNDING FAILURE on example #{idx} ({}): {:?}\nsummary: {target}",
                scenario.as_str(),
                report
            );
        }

        if sample_pair.is_none() {
            sample_pair = Some((prompt.clone(), target.clone()));
        }

        if let Some(w) = writer.as_mut() {
            let ftypes_json: Vec<String> = ftypes
                .iter()
                .map(|ft| format!("\"{}\"", json_escape(ft)))
                .collect();
            writeln!(
                w,
                "{{\"id\":{idx},\"split\":\"{}\",\"scenario\":\"{}\",\"schema_domain\":\"{}\",\"exec_time_ms\":{:.3},\"finding_types\":[{}],\"grounding_pass\":{},\"prompt\":\"{}\",\"target\":\"{}\"}}",
                split.as_str(),
                scenario.as_str(),
                dom.domain_name,
                generated.exec_ms,
                ftypes_json.join(","),
                report.strict_pass,
                json_escape(&prompt),
                json_escape(&target),
            )
            .map_err(|e| format!("failed to write jsonl record #{idx}: {e}"))?;
        }
    }

    if let Some(w) = writer.as_mut() {
        w.flush().map_err(|e| format!("flush failed: {e}"))?;
    }

    let pass_pct = if count > 0 {
        (grounding_passes as f64) * 100.0 / (count as f64)
    } else {
        100.0
    };
    let avg_prompt = total_prompt_chars.checked_div(count).unwrap_or(0);
    let avg_target = total_target_chars.checked_div(count).unwrap_or(0);

    println!("=== pg-plansight-ml-llm Corpus Summary ===");
    if let Some(p) = out_path {
        println!("Output JSONL:   {}", p.display());
    } else {
        println!("Output JSONL:   (stdout dry-run; pass --out <path.jsonl> to write)");
    }
    println!("Total records:  {count} (seed={seed})");
    println!("Grounding pass: {grounding_passes}/{count} ({pass_pct:.2}%)");
    println!("Avg lengths:    prompt={avg_prompt} chars, target={avg_target} chars");
    println!("Splits:         {split_counts:?}");
    println!("Scenarios:      {scenario_counts:?}");
    println!("Finding types:  {finding_counts:?}");

    if out_path.is_none()
        && let Some((p, t)) = sample_pair
    {
        println!("\n--- Sample Prompt ---\n{p}--- Sample Target ---\n{t}");
    }

    if grounding_failures > 0 {
        return Err(format!(
            "{grounding_failures} example(s) failed strict GroundingVerifier checks"
        ));
    }
    Ok(())
}

fn print_usage() {
    eprintln!(
        "Usage:\n\
         \x20 dump_corpus [--out <path.jsonl>] [--count <N>] [--seed <U64>]\n\
         \x20 dump_corpus --verify-pslm <path.pslm>"
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut out_path: Option<PathBuf> = None;
    let mut verify_path: Option<PathBuf> = None;
    let mut count: usize = 120;
    let mut seed: u64 = 42;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --out requires a file path");
                    process::exit(2);
                }
                out_path = Some(PathBuf::from(&args[i]));
            }
            "--verify-pslm" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --verify-pslm requires a .pslm file path");
                    process::exit(2);
                }
                verify_path = Some(PathBuf::from(&args[i]));
            }
            "--count" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --count requires an integer");
                    process::exit(2);
                }
                count = args[i].parse().unwrap_or_else(|_| {
                    eprintln!("error: invalid --count value: {}", args[i]);
                    process::exit(2);
                });
            }
            "--seed" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --seed requires a u64");
                    process::exit(2);
                }
                seed = args[i].parse().unwrap_or_else(|_| {
                    eprintln!("error: invalid --seed value: {}", args[i]);
                    process::exit(2);
                });
            }
            "-h" | "--help" => {
                print_usage();
                return;
            }
            other => {
                eprintln!("error: unknown argument: {other}");
                print_usage();
                process::exit(2);
            }
        }
        i += 1;
    }

    let result = if let Some(pslm_path) = verify_path {
        run_verify_pslm(&pslm_path)
    } else {
        run_dump_corpus(out_path.as_ref(), count, seed)
    };

    if let Err(err) = result {
        eprintln!("error: {err}");
        process::exit(1);
    }
}
