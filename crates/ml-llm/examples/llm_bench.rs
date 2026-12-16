//! Benchmark comparing scalar vs fused SIMD `Q4_0 × Q8_0` GEMV at exact 52.5M
//! parameter dimensions (`d=512, d_ff=1536, 16 layers, GQA 8/4, vocab=8192`),
//! plus a live `serialize_plan_prompt` + `summarize_template` +
//! `GroundingVerifier` demonstration.

use chrono::Utc;
use pg_plansight_core::analysis::engine::AnalysisEngineBuilder;
use pg_plansight_core::analysis::{
    AnalysisContext, AnalysisReport, CombinedAnalysisResult, Finding, FindingType, NodePath,
    Severity,
};
use pg_plansight_core::parsing::{ParseMetadata, PlanParserCore, TextPlanParser};
use pg_plansight_ml_llm::{
    BlockQ4_0, BlockQ8_0, GroundingVerifier, ModelConfig, QK4_0, QK8_0, active_kernels,
    matvec_q4_0, portable_kernels, quantize_row_q4_0, quantize_row_q8_0, serialize_plan_prompt,
    summarize_template,
};
use std::hint::black_box;
use std::time::Instant;

struct BenchRng(u64);

impl BenchRng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_f32(&mut self) -> f32 {
        let mut z = self.0;
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let u = ((z ^ (z >> 31)) >> 40) as f32 / ((1u32 << 24) as f32);
        u * 2.0 - 1.0
    }
}

fn make_q4_matrix(rng: &mut BenchRng, rows: usize, cols: usize) -> Vec<BlockQ4_0> {
    let bpr = cols / QK4_0;
    let mut out = vec![BlockQ4_0::default(); rows * bpr];
    let mut row = vec![0.0f32; cols];
    for r in 0..rows {
        for v in &mut row {
            *v = rng.next_f32() * 0.05;
        }
        quantize_row_q4_0(&row, &mut out[r * bpr..(r + 1) * bpr]);
    }
    out
}

fn make_q8_vec(rng: &mut BenchRng, cols: usize) -> Vec<BlockQ8_0> {
    let mut f = vec![0.0f32; cols];
    for v in &mut f {
        *v = rng.next_f32();
    }
    let mut out = vec![BlockQ8_0::default(); cols / QK8_0];
    quantize_row_q8_0(&f, &mut out);
    out
}

/// Time all Q4_0×Q8_0 GEMV projections of one full 52.5M decode token
/// (16 layers of Q/K/V/O + gate/up/down + LM head).
fn bench_52m_decode_gemv(
    label: &str,
    kernels: &pg_plansight_ml_llm::KernelTable,
    cfg: &ModelConfig,
    iters: usize,
) -> f64 {
    let dim = cfg.dim as usize;
    let kv_dim = cfg.kv_dim();
    let hidden = cfg.hidden_dim as usize;
    let vocab = cfg.vocab_size as usize;
    let n_layers = cfg.n_layers as usize;

    let mut rng = BenchRng::new(2026);
    // Reuse representative layer weight matrices sized identically to a real
    // layer, plus the full [vocab, dim] LM head.
    let wq = make_q4_matrix(&mut rng, dim, dim);
    let wk = make_q4_matrix(&mut rng, kv_dim, dim);
    let wv = make_q4_matrix(&mut rng, kv_dim, dim);
    let wo = make_q4_matrix(&mut rng, dim, dim);
    let w_gate = make_q4_matrix(&mut rng, hidden, dim);
    let w_up = make_q4_matrix(&mut rng, hidden, dim);
    let w_down = make_q4_matrix(&mut rng, dim, hidden);
    let lm_head = make_q4_matrix(&mut rng, vocab, dim);

    let x_dim = make_q8_vec(&mut rng, dim);
    let x_hid = make_q8_vec(&mut rng, hidden);

    let mut out_dim = vec![0.0f32; dim];
    let mut out_kv = vec![0.0f32; kv_dim];
    let mut out_hid = vec![0.0f32; hidden];
    let mut out_vocab = vec![0.0f32; vocab];

    // Warmup
    matvec_q4_0(kernels, &mut out_dim, &wq, &x_dim, dim, dim);

    let t0 = Instant::now();
    for _ in 0..iters {
        for _ in 0..n_layers {
            matvec_q4_0(kernels, &mut out_dim, &wq, &x_dim, dim, dim);
            matvec_q4_0(kernels, &mut out_kv, &wk, &x_dim, kv_dim, dim);
            matvec_q4_0(kernels, &mut out_kv, &wv, &x_dim, kv_dim, dim);
            matvec_q4_0(kernels, &mut out_dim, &wo, &x_dim, dim, dim);
            matvec_q4_0(kernels, &mut out_hid, &w_gate, &x_dim, hidden, dim);
            matvec_q4_0(kernels, &mut out_hid, &w_up, &x_dim, hidden, dim);
            matvec_q4_0(kernels, &mut out_dim, &w_down, &x_hid, dim, hidden);
        }
        matvec_q4_0(kernels, &mut out_vocab, &lm_head, &x_dim, vocab, dim);
        black_box(&out_vocab);
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let ms_per_tok = (elapsed * 1000.0) / (iters as f64);
    let tok_per_s = (iters as f64) / elapsed;
    println!(
        "[{label:16}] kernel={:16} | {ms_per_tok:7.2} ms/tok | {tok_per_s:7.1} tok/s",
        kernels.name
    );
    tok_per_s
}

fn main() {
    let cfg = ModelConfig::config_52m();
    println!(
        "=== pg-plansight-ml-llm 52.5M Q4_0×Q8_0 Decode Benchmark (d={}, d_ff={}, layers={}, heads={}/{}, vocab={}) ===",
        cfg.dim, cfg.hidden_dim, cfg.n_layers, cfg.n_heads, cfg.n_kv_heads, cfg.vocab_size
    );

    let iters = 20;
    let scalar_tps = bench_52m_decode_gemv("scalar-oracle", portable_kernels(), &cfg, iters);
    let simd_tps = bench_52m_decode_gemv("active-simd", active_kernels(), &cfg, iters);
    println!("Speedup (SIMD / scalar): {:.2}x\n", simd_tps / scalar_tps);

    // Live prompt + template baseline + grounding verifier demonstration
    let plan_text = r#"Sort  (cost=98540.12..98652.62 rows=45000 width=64) (actual time=1920.400..2105.800 rows=45000 loops=1)
  Sort Key: o.created_at DESC
  Sort Method: external merge  Disk: 18432kB
  ->  Nested Loop  (cost=0.43..85210.00 rows=45000 width=64) (actual time=0.800..1540.200 rows=45000 loops=1)
        ->  Seq Scan on orders o  (cost=0.00..15200.00 rows=100 width=32) (actual time=0.050..320.400 rows=45000 loops=1)
              Filter: (status = 'pending'::text)
              Rows Removed by Filter: 955000
        ->  Index Scan using idx_customers_id on customers c  (cost=0.43..1.55 rows=1 width=32) (actual time=0.025..0.026 rows=1 loops=45000)
              Index Cond: (id = o.customer_id)
Planning Time: 0.480 ms
Execution Time: 2112.500 ms"#;

    let parser = TextPlanParser::new().expect("parser");
    let meta = ParseMetadata::new(
        Utc::now(),
        2112.5,
        "SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.status = 'pending' ORDER BY o.created_at DESC".to_string(),
    );
    let parsed = parser
        .parse(plan_text, meta)
        .expect("parse plan")
        .parsed_plan;

    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    let ctx = AnalysisContext::new().with_query_duration(2112.5);
    let mut reports = engine.analyze(&parsed, &ctx).combined_result.reports;
    reports.push(
        AnalysisReport::new("DemoCausalFindings".to_string())
            .add_finding(
                Finding::new(
                    FindingType::RowEstimationError,
                    Severity::Critical,
                    "Severe row underestimation on orders".to_string(),
                    "Estimated 100 rows vs actual 45000 rows on orders".to_string(),
                    "Run ANALYZE on orders and create an index on orders(status, created_at)"
                        .to_string(),
                )
                .with_node(
                    NodePath::root()
                        .child_of(0, "Nested Loop".to_string())
                        .child_of(0, "Seq Scan on orders".to_string()),
                )
                .with_evidence("estimated_rows", 100.0)
                .with_evidence("actual_rows", 45000.0),
            )
            .add_finding(
                Finding::new(
                    FindingType::MemorySpill,
                    Severity::High,
                    "External disk sort spill".to_string(),
                    "Sort spilled 18432kB to disk".to_string(),
                    "Increase work_mem or support ORDER BY with an index".to_string(),
                )
                .with_node(NodePath::root())
                .with_evidence("disk_kb", 18432.0),
            ),
    );
    let combined = CombinedAnalysisResult::new(reports);

    let prompt = serialize_plan_prompt(&parsed, &combined, None);
    let summary = summarize_template(&parsed, &combined);
    let report = GroundingVerifier::new().verify(&summary, &parsed, &combined);

    println!("=== Serialized Prompt ===\n{prompt}");
    println!("=== Template Baseline Summary ===\n{summary}\n");
    println!("=== GroundingVerifier Report ===\n{report:#?}");
}
