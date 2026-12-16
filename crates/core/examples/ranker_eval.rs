//! Evaluation & microbenchmark for the finding impact ranker:
//!
//! 1. Compares `RankerMode::SeverityOnly` vs `RankerMode::Heuristic` on diverse parsed
//!    PostgreSQL `EXPLAIN (ANALYZE, BUFFERS)` plans with competing findings, reporting
//!    NDCG@1, NDCG@3, NDCG@5, and Top-1 Regret.
//! 2. Benchmarks scalar vs `fearless_simd` GBDT inference throughput (ns/finding) for
//!    a 128-tree (16-block = 36.9 KB) `ObliviousGbdtModel`.

use std::time::Instant;

use pg_plansight_core::analysis::engine::{AnalysisEngineBuilder, EngineConfig};
use pg_plansight_core::analysis::ranker::{
    FEATURE_SCHEMA_HASH, FeatureExtractor, NUM_FEATURES, NUM_LEAVES, ObliviousGbdtModel,
    ObliviousTreeBlock8, RankerFeature, RankerMode, TREE_DEPTH, TREES_PER_BLOCK, eval_simd,
};
use pg_plansight_core::analysis::{AnalysisContext, Finding, WorkloadImpactContext};
use pg_plansight_core::plan_parser::PlanParser;

struct EvalScenario {
    name: &'static str,
    plan_text: &'static str,
    workload: WorkloadImpactContext,
}

fn scenarios() -> Vec<EvalScenario> {
    vec![
        EvalScenario {
            name: "hash_join_90pct_seqscan_vs_tiny_leaf",
            plan_text: "\
Hash Join  (cost=12.50..95400.00 rows=50000 width=96) (actual time=1.200..980.000 rows=50000 loops=1)
  Hash Cond: (o.customer_id = c.id)
  ->  Seq Scan on orders o  (cost=0.00..88000.00 rows=500000 width=64) (actual time=0.050..910.000 rows=500000 loops=1)
        Filter: (o.status = 'open'::text)
        Rows Removed by Filter: 450000
        Buffers: shared hit=500 read=48500
  ->  Hash  (cost=10.00..10.00 rows=200 width=32) (actual time=1.000..1.000 rows=20000 loops=1)
        Buckets: 32768  Batches: 1  Memory Usage: 1200kB
        ->  Seq Scan on customers c  (cost=0.00..10.00 rows=200 width=32) (actual time=0.020..0.800 rows=20000 loops=1)
Planning Time: 0.450 ms
Execution Time: 985.000 ms",
            workload: WorkloadImpactContext {
                execution_count: 1200,
                mean_duration_ms: 950.0,
                p95_duration_ms: 1450.0,
                total_time_share: 0.42,
            },
        },
        EvalScenario {
            name: "external_disk_sort_dominating_index_scan",
            plan_text: "\
Sort  (cost=45000.00..46250.00 rows=500000 width=128) (actual time=820.000..1180.000 rows=500000 loops=1)
  Sort Key: e.created_at DESC
  Sort Method: external merge  Disk: 72000kB
  Buffers: shared hit=12000 read=3000, temp read=9000 written=9020
  ->  Index Scan using idx_events_tenant on events e  (cost=0.43..12000.00 rows=500000 width=128) (actual time=0.080..140.000 rows=500000 loops=1)
        Index Cond: (e.tenant_id = 42)
        Filter: (e.kind <> 'heartbeat'::text)
        Rows Removed by Filter: 12000
        Buffers: shared hit=12000 read=3000
Planning Time: 0.300 ms
Execution Time: 1200.000 ms",
            workload: WorkloadImpactContext {
                execution_count: 450,
                mean_duration_ms: 1150.0,
                p95_duration_ms: 2100.0,
                total_time_share: 0.25,
            },
        },
        EvalScenario {
            name: "nested_loop_amplified_inner_seqscan",
            plan_text: "\
Nested Loop  (cost=0.00..120000.00 rows=10000 width=96) (actual time=0.500..1450.000 rows=10000 loops=1)
  ->  Seq Scan on accounts a  (cost=0.00..45.00 rows=500 width=32) (actual time=0.020..1.500 rows=500 loops=1)
        Filter: (a.active = true)
        Rows Removed by Filter: 2500
  ->  Seq Scan on ledger_entries l  (cost=0.00..235.00 rows=20 width=64) (actual time=0.010..2.850 rows=20 loops=500)
        Filter: (l.account_id = a.id)
        Rows Removed by Filter: 9980
        Buffers: shared hit=25000 read=15000
Planning Time: 0.220 ms
Execution Time: 1455.000 ms",
            workload: WorkloadImpactContext {
                execution_count: 800,
                mean_duration_ms: 1400.0,
                p95_duration_ms: 1900.0,
                total_time_share: 0.30,
            },
        },
        EvalScenario {
            name: "hash_join_spill_vs_small_sort",
            plan_text: "\
Sort  (cost=85000.00..85100.00 rows=40000 width=128) (actual time=1580.000..1620.000 rows=40000 loops=1)
  Sort Key: i.amount DESC
  Sort Method: quicksort  Memory: 3100kB
  ->  Hash Join  (cost=32000.00..82000.00 rows=40000 width=128) (actual time=240.000..1540.000 rows=40000 loops=1)
        Hash Cond: (i.payment_id = p.id)
        Buffers: shared hit=8000 read=12000, temp read=14000 written=14000
        ->  Seq Scan on invoices i  (cost=0.00..24000.00 rows=400000 width=64) (actual time=0.040..180.000 rows=400000 loops=1)
              Buffers: shared hit=5000 read=6000
        ->  Hash  (cost=22000.00..22000.00 rows=350000 width=64) (actual time=220.000..220.000 rows=350000 loops=1)
              Buckets: 65536  Batches: 16  Memory Usage: 18000kB
              ->  Seq Scan on payments p  (cost=0.00..22000.00 rows=350000 width=64) (actual time=0.030..110.000 rows=350000 loops=1)
                    Buffers: shared hit=3000 read=6000
Planning Time: 0.510 ms
Execution Time: 1630.000 ms",
            workload: WorkloadImpactContext {
                execution_count: 300,
                mean_duration_ms: 1600.0,
                p95_duration_ms: 2800.0,
                total_time_share: 0.18,
            },
        },
        EvalScenario {
            name: "selective_filter_seqscan_under_aggregate",
            plan_text: "\
Aggregate  (cost=75000.00..75000.01 rows=1 width=8) (actual time=780.000..780.010 rows=1 loops=1)
  ->  Hash Join  (cost=15.00..74500.00 rows=12000 width=16) (actual time=0.900..772.000 rows=12000 loops=1)
        Hash Cond: (s.region_id = r.id)
        ->  Seq Scan on shipments s  (cost=0.00..72000.00 rows=12000 width=24) (actual time=0.050..745.000 rows=12000 loops=1)
              Filter: ((s.shipped_at > '2026-01-01'::date) AND (s.carrier = 'fast'::text))
              Rows Removed by Filter: 988000
              Buffers: shared hit=200 read=42000
        ->  Hash  (cost=12.00..12.00 rows=50 width=8) (actual time=0.500..0.500 rows=5000 loops=1)
              ->  Seq Scan on regions r  (cost=0.00..12.00 rows=50 width=8) (actual time=0.010..0.400 rows=5000 loops=1)
Planning Time: 0.350 ms
Execution Time: 785.000 ms",
            workload: WorkloadImpactContext {
                execution_count: 2500,
                mean_duration_ms: 780.0,
                p95_duration_ms: 1100.0,
                total_time_share: 0.55,
            },
        },
    ]
}

/// Oracle relevance for offline evaluation: true exclusive time share of the finding's node
/// (plus spill bonus if the node itself spills to disk), so fixing the highest-relevance
/// finding yields the largest real wall-clock reduction.
fn oracle_relevance(extractor: &FeatureExtractor<'_>, finding: &Finding) -> f64 {
    let f = extractor.extract(finding);
    let has_node = f[RankerFeature::HasNode as usize] > 0.5;
    let self_share = f[RankerFeature::NodeSelfTimeShare as usize] as f64;
    let spill = f[RankerFeature::SpillIndicator as usize] as f64;
    if has_node {
        self_share * (1.0 + 0.25 * spill)
    } else {
        0.05
    }
}

fn dcg_at_k(relevances: &[f64], k: usize) -> f64 {
    relevances
        .iter()
        .take(k)
        .enumerate()
        .map(|(i, &rel)| (2.0_f64.powf(rel) - 1.0) / ((i as f64) + 2.0).log2())
        .sum()
}

fn ndcg_at_k(ranked_relevances: &[f64], k: usize) -> f64 {
    if ranked_relevances.is_empty() {
        return 1.0;
    }
    let mut ideal = ranked_relevances.to_vec();
    ideal.sort_by(|a, b| b.total_cmp(a));
    let idcg = dcg_at_k(&ideal, k);
    if idcg <= 1e-12 {
        return 1.0;
    }
    dcg_at_k(ranked_relevances, k) / idcg
}

fn top1_regret(ranked_relevances: &[f64]) -> f64 {
    if ranked_relevances.is_empty() {
        return 0.0;
    }
    let best = ranked_relevances.iter().copied().fold(0.0_f64, f64::max);
    (best - ranked_relevances[0]).max(0.0)
}

fn evaluate_mode(mode: RankerMode, scenarios: &[EvalScenario]) -> (f64, f64, f64, f64, usize) {
    let parser = PlanParser::new().expect("init PlanParser");
    let cfg = EngineConfig {
        ranker_mode: mode,
        ..Default::default()
    };
    let engine = AnalysisEngineBuilder::with_config(cfg)
        .with_default_analyzers()
        .build();

    let mut sum_ndcg1 = 0.0;
    let mut sum_ndcg3 = 0.0;
    let mut sum_ndcg5 = 0.0;
    let mut sum_regret = 0.0;
    let mut total_findings = 0usize;

    for sc in scenarios {
        let plan = parser
            .parse_plan(sc.plan_text)
            .unwrap_or_else(|e| panic!("failed to parse scenario {}: {e}", sc.name));
        let context = AnalysisContext::new()
            .with_work_mem_kb(4096)
            .with_workload_context(sc.workload);

        let res = engine.analyze(&plan, &context);
        let ranked = res.combined_result.ranked_findings();
        total_findings += ranked.len();

        let extractor = FeatureExtractor::new(&plan, &context);
        let rels: Vec<f64> = ranked
            .iter()
            .map(|f| oracle_relevance(&extractor, f))
            .collect();

        sum_ndcg1 += ndcg_at_k(&rels, 1);
        sum_ndcg3 += ndcg_at_k(&rels, 3);
        sum_ndcg5 += ndcg_at_k(&rels, 5);
        sum_regret += top1_regret(&rels);
    }

    let n = scenarios.len() as f64;
    (
        sum_ndcg1 / n,
        sum_ndcg3 / n,
        sum_ndcg5 / n,
        sum_regret / n,
        total_findings,
    )
}

fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn next_f32(state: &mut u64) -> f32 {
    ((next_u64(state) >> 40) as f32) * (1.0 / ((1u32 << 24) as f32))
}

fn build_128_tree_model() -> ObliviousGbdtModel {
    let mut rng = 0x5EED_0128_ABCD_EF01u64;
    let mut blocks = Vec::with_capacity(16);
    for _ in 0..16 {
        let mut block = ObliviousTreeBlock8::default();
        for d in 0..TREE_DEPTH {
            for lane in 0..TREES_PER_BLOCK {
                block.feat_idx[d][lane] = (next_u64(&mut rng) % (NUM_FEATURES as u64)) as u8;
                block.thresholds[d][lane] = (next_f32(&mut rng) - 0.5) * 4.0;
            }
        }
        for leaf in 0..NUM_LEAVES {
            for lane in 0..TREES_PER_BLOCK {
                block.leaf_values[leaf][lane] = (next_f32(&mut rng) - 0.5) * 0.2;
            }
        }
        blocks.push(block);
    }
    ObliviousGbdtModel {
        bias: 0.0,
        feature_schema_hash: FEATURE_SCHEMA_HASH,
        blocks,
    }
}

fn main() {
    let sc = scenarios();
    println!(
        "=== Finding Impact Ranker Evaluation ({} parsed PG plans) ===",
        sc.len()
    );

    let (s_n1, s_n3, s_n5, s_reg, total_f) = evaluate_mode(RankerMode::SeverityOnly, &sc);
    let (h_n1, h_n3, h_n5, h_reg, _) = evaluate_mode(RankerMode::Heuristic, &sc);

    println!("Total competing findings across plans: {total_f}");
    println!(
        "{:<16} | {:>8} | {:>8} | {:>8} | {:>12}",
        "Mode", "NDCG@1", "NDCG@3", "NDCG@5", "Top-1 Regret"
    );
    println!(
        "{:-<16}-+-{:-<8}-+-{:-<8}-+-{:-<8}-+-{:-<12}",
        "", "", "", "", ""
    );
    println!(
        "{:<16} | {:>8.4} | {:>8.4} | {:>8.4} | {:>12.4}",
        "SeverityOnly", s_n1, s_n3, s_n5, s_reg
    );
    println!(
        "{:<16} | {:>8.4} | {:>8.4} | {:>8.4} | {:>12.4}",
        "Heuristic", h_n1, h_n3, h_n5, h_reg
    );

    // GBDT Inference Microbenchmark: 128 trees = 16 blocks = 36.9 KB
    let model = build_128_tree_model();
    let mut rng = 0x1234_5678_9ABC_DEF0u64;
    let mut samples = Vec::with_capacity(1024);
    for _ in 0..1024 {
        let mut fv = [0.0_f32; NUM_FEATURES];
        for slot in &mut fv {
            *slot = (next_f32(&mut rng) - 0.5) * 6.0;
        }
        samples.push(fv);
    }

    // Warmup
    let mut sink = 0.0_f32;
    for fv in &samples {
        sink += model.eval_scalar(fv) + eval_simd(&model, fv);
    }
    std::hint::black_box(sink);

    let iters = 200_000usize;

    let t0 = Instant::now();
    let mut acc_scalar = 0.0_f32;
    for i in 0..iters {
        acc_scalar += model.eval_scalar(&samples[i & 1023]);
    }
    let dt_scalar = t0.elapsed();
    std::hint::black_box(acc_scalar);

    let t1 = Instant::now();
    let mut acc_simd = 0.0_f32;
    for i in 0..iters {
        acc_simd += eval_simd(&model, &samples[i & 1023]);
    }
    let dt_simd = t1.elapsed();
    std::hint::black_box(acc_simd);

    let ns_scalar = dt_scalar.as_nanos() as f64 / iters as f64;
    let ns_simd = dt_simd.as_nanos() as f64 / iters as f64;
    let speedup = ns_scalar / ns_simd.max(1e-9);

    println!();
    println!(
        "=== Oblivious GBDT Inference Throughput ({} trees, {:.1} KB) ===",
        model.num_trees(),
        model.blocks_byte_size() as f64 / 1000.0
    );
    println!(
        "Scalar eval_scalar : {ns_scalar:8.2} ns/finding ({:.2}M findings/sec)",
        1000.0 / ns_scalar
    );
    println!(
        "SIMD   eval_simd   : {ns_simd:8.2} ns/finding ({:.2}M findings/sec)",
        1000.0 / ns_simd
    );
    println!("SIMD speedup       : {speedup:8.2}x");
}
