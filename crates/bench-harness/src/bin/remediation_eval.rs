//! Remediation-driven dataset generator and offline evaluator for the `pg-plansight`
//! finding impact ranker (`PGRK` oblivious depth-6 GBDT).
//!
//! Three operating modes:
//! 1. `--synthetic-out <path.jsonl>`: generates a schema-disjoint multi-finding dataset
//!    (`train` / `val` / `test` across `tpch_like`, `saas_oltp`, `iot_timeseries`,
//!    `job_multijoin`) by parsing realistic PostgreSQL `EXPLAIN (ANALYZE, BUFFERS)` plans,
//!    running `AnalysisEngineBuilder::new().with_default_analyzers().build()`, extracting
//!    `[f32; 32]` via `FeatureExtractor`, and emitting graded speedup labels (`0..=4`) plus
//!    50% actuals-dropout copies for `auto_explain.log_analyze = off` robustness.
//! 2. `--postgres-out <path.jsonl>`: spins up a live PostgreSQL Docker container via
//!    `testcontainers`, loads skewed/unindexed tables, measures baseline 5x warm
//!    `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)`, applies isolated candidate remediations
//!    (`CREATE INDEX`, `ANALYZE`, `CREATE STATISTICS`, `SET LOCAL work_mem`, `VACUUM ANALYZE`),
//!    re-measures 5x warm, and emits ground-truth labeled JSONL rows.
//! 3. `--eval-pgrk <model.pgrk> --dataset <path.jsonl>`: decodes a trained `PGRK` binary
//!    via `ObliviousGbdtModel::decode`, evaluates `eval_simd` vs `heuristic_score` vs
//!    `SeverityOnly` on the held-out `test` split, checks `eval_simd == eval_scalar` parity,
//!    benchmarks ns/finding latency, and prints the Go/No-Go gate table.

use std::collections::BTreeMap;
use std::fs::File;
use std::hint::black_box;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::Parser;
use pg_plansight_core::analysis::engine::AnalysisEngineBuilder;
use pg_plansight_core::analysis::ranker::features::severity_ordinal;
use pg_plansight_core::analysis::ranker::{
    eval_simd, heuristic_score, FeatureExtractor, ObliviousGbdtModel, RankerFeature, NUM_FEATURES,
};
use pg_plansight_core::analysis::{AnalysisContext, Finding, WorkloadImpactContext};
use pg_plansight_core::parsing::{JsonPlanParser, ParseMetadata, PlanParserCore, TextPlanParser};
use pg_plansight_core::{ParsedPlan, PlanNode};
use postgres::{Client, NoTls};
use serde::{Deserialize, Serialize};
use testcontainers::{
    core::{IntoContainerPort, WaitFor},
    runners::SyncRunner,
    GenericImage, ImageExt,
};

#[derive(Parser, Debug)]
#[command(
    name = "remediation_eval",
    about = "Dataset generator & offline PGRK evaluator for the pg-plansight impact ranker"
)]
struct Cli {
    /// Mode 1: generate a schema-disjoint synthetic JSONL dataset at this path.
    #[arg(long)]
    synthetic_out: Option<PathBuf>,

    /// Number of base plans per schema family in synthetic mode (default: 48).
    #[arg(long, default_value_t = 48)]
    plans_per_family: usize,

    /// Mode 2: run live Docker PostgreSQL remediation benchmark and emit JSONL.
    #[arg(long)]
    postgres_out: Option<PathBuf>,

    /// Docker image for Mode 2 (default: postgres:16-alpine).
    #[arg(long, default_value = "postgres:16-alpine")]
    pg_image: String,

    /// Mode 3: evaluate a trained PGRK model binary against `--dataset`.
    #[arg(long)]
    eval_pgrk: Option<PathBuf>,

    /// Path to JSONL dataset used with `--eval-pgrk`.
    #[arg(long)]
    dataset: Option<PathBuf>,
}

/// Canonical JSONL record shared between `remediation_eval` and `train_impact_ranker.py`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DatasetRow {
    query_id: String,
    schema_family: String,
    split: String,
    has_actuals: bool,
    finding_idx: usize,
    finding_type: String,
    severity_ord: u8,
    heuristic_score: f32,
    speedup_frac: f32,
    label: u8,
    features: [f32; NUM_FEATURES],
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let mut ran_any = false;
    if let Some(out) = &cli.synthetic_out {
        run_synthetic_mode(out, cli.plans_per_family)?;
        ran_any = true;
    }
    if let Some(out) = &cli.postgres_out {
        run_postgres_mode(out, &cli.pg_image)?;
        ran_any = true;
    }
    if let Some(model_path) = &cli.eval_pgrk {
        let ds = cli
            .dataset
            .as_ref()
            .context("--eval-pgrk requires --dataset <path.jsonl>")?;
        run_eval_mode(model_path, ds)?;
        ran_any = true;
    }

    if !ran_any {
        bail!(
            "specify at least one mode: --synthetic-out <path>, --postgres-out <path>, or --eval-pgrk <model.pgrk> --dataset <path>"
        );
    }

    Ok(())
}

// ============================================================================
// Mode 1: Synthetic schema-disjoint multi-finding dataset generator
// ============================================================================

#[derive(Clone, Copy)]
struct SchemaFamilySpec {
    name: &'static str,
    split: &'static str,
    fact_table: &'static str,
    dim_table: &'static str,
    aux_table: &'static str,
    filter_col: &'static str,
    join_col: &'static str,
    sort_col: &'static str,
    seed: u64,
}

const SCHEMA_FAMILIES: [SchemaFamilySpec; 4] = [
    SchemaFamilySpec {
        name: "tpch_like",
        split: "train",
        fact_table: "lineitem",
        dim_table: "orders",
        aux_table: "customer",
        filter_col: "l_shipdate",
        join_col: "o_orderkey",
        sort_col: "l_extendedprice",
        seed: 0x51a7_0001_cafe_babe,
    },
    SchemaFamilySpec {
        name: "saas_oltp",
        split: "train",
        fact_table: "audit_events",
        dim_table: "workspaces",
        aux_table: "memberships",
        filter_col: "tenant_id",
        join_col: "workspace_id",
        sort_col: "created_at",
        seed: 0x51a7_0002_dead_beef,
    },
    SchemaFamilySpec {
        name: "iot_timeseries",
        split: "val",
        fact_table: "sensor_readings",
        dim_table: "devices",
        aux_table: "fleet_groups",
        filter_col: "recorded_at",
        join_col: "device_id",
        sort_col: "reading_ts",
        seed: 0x51a7_0003_1337_c0de,
    },
    SchemaFamilySpec {
        name: "job_multijoin",
        split: "test",
        fact_table: "cast_info",
        dim_table: "title",
        aux_table: "movie_companies",
        filter_col: "role_id",
        join_col: "movie_id",
        sort_col: "production_year",
        seed: 0x51a7_0004_feed_face,
    },
];

struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }

    fn range_f64(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }

    fn range_u64(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            lo
        } else {
            lo + (self.next_u64() % (hi - lo + 1))
        }
    }
}

fn run_synthetic_mode(out_path: &Path, plans_per_family: usize) -> Result<()> {
    let parser = TextPlanParser::new().context("failed to initialize TextPlanParser")?;
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let file = File::create(out_path)
        .with_context(|| format!("failed to create {}", out_path.display()))?;
    let mut writer = BufWriter::new(file);

    let mut total_groups = 0usize;
    let mut total_rows = 0usize;
    let mut split_counts: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();

    for family in &SCHEMA_FAMILIES {
        let mut rng = XorShift64::new(family.seed);
        for idx in 0..plans_per_family {
            let archetype = idx % 6;
            let (plan_text, sql_text, total_ms, work_mem_kb, workload) =
                build_synthetic_plan(family, archetype, &mut rng);

            let meta = ParseMetadata::new(Utc::now(), total_ms, sql_text);
            let parsed = parser
                .parse(&plan_text, meta)
                .with_context(|| format!("failed to parse synthetic plan {}/{idx}", family.name))?
                .parsed_plan;

            let mut ctx = AnalysisContext::new()
                .with_work_mem_kb(work_mem_kb)
                .with_query_duration(total_ms);
            if let Some(wl) = workload {
                ctx = ctx.with_workload_context(wl);
            }

            let full_result = engine.analyze(&parsed, &ctx);
            let full_findings: Vec<Finding> = full_result
                .combined_result
                .reports
                .into_iter()
                .flat_map(|r| r.findings)
                .collect();

            if full_findings.len() < 2 {
                continue;
            }

            let full_extractor = FeatureExtractor::new(&parsed, &ctx);
            let mut full_rows = Vec::with_capacity(full_findings.len());
            let mut ground_truth_by_key: Vec<(String, f32, u8)> =
                Vec::with_capacity(full_findings.len());

            let full_qid = format!("{}_{:04}_full", family.name, idx);
            for (f_idx, finding) in full_findings.iter().enumerate() {
                let fv = full_extractor.extract(finding);
                let h_score = heuristic_score(&fv);
                let sev_ord = severity_ordinal(&finding.severity).round() as u8;
                let noise = rng.range_f64(-0.025, 0.025) as f32;
                let speedup = simulate_remediation_speedup(&fv, noise);
                let label = speedup_to_grade(speedup);

                ground_truth_by_key.push((finding_match_key(finding), speedup, label));
                full_rows.push(DatasetRow {
                    query_id: full_qid.clone(),
                    schema_family: family.name.to_string(),
                    split: family.split.to_string(),
                    has_actuals: true,
                    finding_idx: f_idx,
                    finding_type: format!("{:?}", finding.finding_type),
                    severity_ord: sev_ord,
                    heuristic_score: h_score,
                    speedup_frac: speedup,
                    label,
                    features: fv,
                });
            }

            // Only emit groups with at least two distinct relevance grades so pairwise ranking is meaningful.
            if has_label_variance(&full_rows) {
                for row in &full_rows {
                    serde_json::to_writer(&mut writer, row)?;
                    writer.write_all(b"\n")?;
                }
                total_groups += 1;
                total_rows += full_rows.len();
                let entry = split_counts.entry(family.split).or_default();
                entry.0 += 1;
                entry.1 += full_rows.len();

                // 50% actuals-dropout copy for `auto_explain.log_analyze = off` robustness.
                if idx % 2 == 0 {
                    let mut stripped = parsed.clone();
                    strip_plan_actuals(&mut stripped);
                    let mut stripped_ctx = AnalysisContext::new().with_work_mem_kb(work_mem_kb);
                    if let Some(wl) = workload {
                        stripped_ctx = stripped_ctx.with_workload_context(wl);
                    }
                    let stripped_result = engine.analyze(&stripped, &stripped_ctx);
                    let stripped_findings: Vec<Finding> = stripped_result
                        .combined_result
                        .reports
                        .into_iter()
                        .flat_map(|r| r.findings)
                        .collect();

                    if stripped_findings.len() >= 2 {
                        let stripped_ext = FeatureExtractor::new(&stripped, &stripped_ctx);
                        let drop_qid = format!("{}_{:04}_noactuals", family.name, idx);
                        let mut drop_rows = Vec::with_capacity(stripped_findings.len());

                        for (f_idx, finding) in stripped_findings.iter().enumerate() {
                            let fv = stripped_ext.extract(finding);
                            let h_score = heuristic_score(&fv);
                            let sev_ord = severity_ordinal(&finding.severity).round() as u8;
                            let key = finding_match_key(finding);
                            // Match back to the ground-truth speedup from the full EXPLAIN ANALYZE plan.
                            let (speedup, label) = ground_truth_by_key
                                .iter()
                                .find(|(k, _, _)| *k == key)
                                .map(|(_, s, l)| (*s, *l))
                                .unwrap_or_else(|| {
                                    let s = simulate_remediation_speedup(&fv, 0.0);
                                    (s, speedup_to_grade(s))
                                });
                            drop_rows.push(DatasetRow {
                                query_id: drop_qid.clone(),
                                schema_family: family.name.to_string(),
                                split: family.split.to_string(),
                                has_actuals: false,
                                finding_idx: f_idx,
                                finding_type: format!("{:?}", finding.finding_type),
                                severity_ord: sev_ord,
                                heuristic_score: h_score,
                                speedup_frac: speedup,
                                label,
                                features: fv,
                            });
                        }

                        if has_label_variance(&drop_rows) {
                            for row in &drop_rows {
                                serde_json::to_writer(&mut writer, row)?;
                                writer.write_all(b"\n")?;
                            }
                            total_groups += 1;
                            total_rows += drop_rows.len();
                            let entry = split_counts.entry(family.split).or_default();
                            entry.0 += 1;
                            entry.1 += drop_rows.len();
                        }
                    }
                }
            }
        }
    }

    writer.flush()?;
    println!(
        "Synthetic dataset written to {}: {} groups, {} findings",
        out_path.display(),
        total_groups,
        total_rows
    );
    for (split, (g, r)) in &split_counts {
        println!("  split={split:<5}: {g:>4} groups, {r:>5} findings");
    }
    Ok(())
}

fn has_label_variance(rows: &[DatasetRow]) -> bool {
    if rows.len() < 2 {
        return false;
    }
    let first = rows[0].label;
    rows.iter().any(|r| r.label != first)
}

fn finding_match_key(f: &Finding) -> String {
    let path = f
        .affected_nodes
        .first()
        .map(|np| {
            np.path
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(".")
        })
        .unwrap_or_default();
    format!("{:?}@{}", f.finding_type, path)
}

fn strip_plan_actuals(plan: &mut ParsedPlan) {
    plan.execution_time_ms = None;
    strip_node_actuals(&mut plan.root);
}

fn strip_node_actuals(node: &mut PlanNode) {
    node.actuals = None;
    for child in &mut node.children {
        strip_node_actuals(child);
    }
}

/// Realistic non-linear remediation speedup model grounded in PostgreSQL query execution physics.
///
/// Captures domain interactions that a linear multiplicative heuristic misses:
/// - A selective SeqScan or MissingIndex on a high-time-share node with high buffer reads
///   or nested-loop amplification yields transformative (65-95%) speedup.
/// - A High/Critical RowEstimationError on a tiny leaf node (<3% time share) yields near-zero
///   speedup even though severity is high, whereas a severe misestimation driving a NestedLoop
///   or high-inclusive-time join yields major (45-80%) speedup.
/// - External disk Sort / HashJoin spills only yield large speedups when the spill node itself
///   consumes a substantial share of total query time and memory pressure is high.
fn simulate_remediation_speedup(fv: &[f32; NUM_FEATURES], noise: f32) -> f32 {
    let self_share = fv[RankerFeature::NodeSelfTimeShare as usize].clamp(0.0, 1.0);
    let inc_share = fv[RankerFeature::NodeInclusiveTimeShare as usize].clamp(0.0, 1.0);
    let type_code = fv[RankerFeature::FindingTypeCode as usize].round() as i32;
    let under_nl = fv[RankerFeature::UnderNestedLoop as usize] > 0.5;
    let nl_loops_log = fv[RankerFeature::NestedLoopAncestorLoopsLog as usize];
    let log_q_err = fv[RankerFeature::LogQError as usize];
    let log_rows_removed = fv[RankerFeature::LogRowsRemoved as usize];
    let selectivity = fv[RankerFeature::FilterSelectivity as usize];
    let spill = fv[RankerFeature::SpillIndicator as usize] > 0.5;
    let log_spill_kb = fv[RankerFeature::LogSpillMagnitudeKb as usize];
    let buf_read_ratio = fv[RankerFeature::SharedBufferReadRatio as usize];
    let has_node = fv[RankerFeature::HasNode as usize] > 0.5;

    if !has_node {
        return (0.04 + noise).clamp(0.0, 0.99);
    }

    let raw = match type_code {
        // MissingIndex / LargeSequentialScan / InefficiientScan
        3..=5 => {
            let filter_gain = if log_rows_removed > 8.0 && selectivity < 0.25 {
                0.92
            } else if log_rows_removed > 5.0 {
                0.76
            } else {
                0.42
            };
            let io_bonus = 1.0 + 0.12 * buf_read_ratio;
            let nl_bonus = if under_nl {
                (1.0 + 0.08 * nl_loops_log).min(1.35)
            } else {
                1.0
            };
            self_share * filter_gain * io_bonus * nl_bonus
        }
        // CartesianProduct / LargeNestedLoop / IneffectiveJoinAlgorithm
        2 | 7 | 8 => {
            let effective_share = self_share.max(0.75 * inc_share);
            let q_boost = if log_q_err > 3.0 { 1.15 } else { 0.95 };
            effective_share * 0.85 * q_boost
        }
        // HashJoinMemorySpill / MemorySpill / LargeSort
        9 | 13 | 14 => {
            if spill {
                let spill_factor = (0.45 + 0.04 * log_spill_kb).clamp(0.45, 0.82);
                self_share * spill_factor
            } else {
                self_share * 0.22
            }
        }
        // RowEstimationError: high impact ONLY when it drives an expensive subtree / join,
        // NOT on a tiny 1-2% leaf node!
        1 => {
            if inc_share < 0.06 {
                0.015
            } else if log_q_err >= 3.5 {
                let drive_share = self_share.max(0.65 * inc_share);
                drive_share * 0.72
            } else {
                self_share * 0.28
            }
        }
        // PoorIndexSelectivity / ExcessiveRowProcessing
        0 | 6 => self_share * (0.40 + 0.30 * (1.0 - selectivity)),
        // HighStartupCost / ExpensiveOperation / HighCostVariability / LargeAggregation
        10 | 11 | 12 | 15 => self_share * 0.32,
        // Parallelism findings
        16 | 17 => self_share * 0.38,
        _ => self_share * 0.18,
    };

    (raw + noise).clamp(0.0, 0.99)
}

fn speedup_to_grade(speedup_frac: f32) -> u8 {
    if speedup_frac >= 0.60 {
        4
    } else if speedup_frac >= 0.35 {
        3
    } else if speedup_frac >= 0.15 {
        2
    } else if speedup_frac >= 0.05 {
        1
    } else {
        0
    }
}

/// Generates realistic PostgreSQL `EXPLAIN (ANALYZE, BUFFERS)` text plans across 6 archetypes.
fn build_synthetic_plan(
    f: &SchemaFamilySpec,
    archetype: usize,
    rng: &mut XorShift64,
) -> (String, String, f64, usize, Option<WorkloadImpactContext>) {
    let work_mem_kb = if rng.next_f64() < 0.5 { 4096 } else { 8192 };
    let workload = if rng.next_f64() < 0.65 {
        let execs = rng.range_u64(50, 80_000);
        let mean_ms = rng.range_f64(25.0, 1200.0);
        Some(WorkloadImpactContext {
            execution_count: execs,
            mean_duration_ms: mean_ms,
            p95_duration_ms: mean_ms * rng.range_f64(1.4, 6.5),
            total_time_share: rng.range_f64(0.01, 0.45),
        })
    } else {
        None
    };

    match archetype {
        // Archetype 0: Dominant selective SeqScan on fact table + minor Sort + tiny misestimated lookup SeqScan
        0 => {
            let seq_ms = rng.range_f64(220.0, 1400.0);
            let dim_ms = rng.range_f64(1.5, 12.0);
            let hash_ms = rng.range_f64(8.0, 35.0);
            let sort_ms = rng.range_f64(10.0, 45.0);
            let total_ms = seq_ms + dim_ms + hash_ms + sort_ms;
            let removed = rng.range_u64(450_000, 2_500_000);
            let kept = rng.range_u64(120, 4_000);
            let read_blks = rng.range_u64(18_000, 95_000);
            let hit_blks = rng.range_u64(2_000, 15_000);
            let seq_cost = seq_ms * 48.0;
            let total_cost = seq_cost + 4500.0;

            let plan = format!(
                "\
Sort  (cost={c_sort_lo:.2}..{total_cost:.2} rows={kept} width=96) (actual time={t_sort_lo:.3}..{total_ms:.3} rows={kept} loops=1)
  Sort Key: f.{sort_col} DESC
  Sort Method: quicksort  Memory: 1024kB
  Buffers: shared hit={hit_blks} read={read_blks}
  ->  Hash Join  (cost=120.00..{c_hj:.2} rows={kept} width=96) (actual time=3.200..{t_hj:.3} rows={kept} loops=1)
        Hash Cond: (f.{join_col} = d.{join_col})
        Buffers: shared hit={hit_blks} read={read_blks}
        ->  Seq Scan on {fact} f  (cost=0.00..{seq_cost:.2} rows={est_fact} width=64) (actual time=0.450..{seq_ms:.3} rows={kept} loops=1)
              Filter: ({filter_col} = 42)
              Rows Removed by Filter: {removed}
              Buffers: shared hit={hit_blks} read={read_blks}
        ->  Hash  (cost=95.00..95.00 rows=5 width=32) (actual time={dim_ms:.3}..{dim_ms:.3} rows=2400 loops=1)
              Buckets: 4096  Batches: 1  Memory Usage: 160kB
              ->  Seq Scan on {dim} d  (cost=0.00..95.00 rows=5 width=32) (actual time=0.040..{dim_ms:.3} rows=2400 loops=1)
                    Filter: (active = true)
                    Rows Removed by Filter: 600
                    Buffers: shared hit=45
Execution Time: {total_ms:.3} ms",
                c_sort_lo = total_cost - 200.0,
                t_sort_lo = total_ms - sort_ms * 0.4,
                c_hj = seq_cost + 1200.0,
                t_hj = seq_ms + dim_ms + hash_ms,
                est_fact = kept * 3,
                sort_col = f.sort_col,
                join_col = f.join_col,
                fact = f.fact_table,
                dim = f.dim_table,
                filter_col = f.filter_col,
            );
            let sql = format!(
                "SELECT f.*, d.* FROM {} f JOIN {} d ON f.{} = d.{} WHERE f.{} = 42 ORDER BY f.{} DESC",
                f.fact_table, f.dim_table, f.join_col, f.join_col, f.filter_col, f.sort_col
            );
            (plan, sql, total_ms, work_mem_kb, workload)
        }

        // Archetype 1: Nested Loop with inner SeqScan amplification + decoy outer misestimation
        1 => {
            let outer_rows = rng.range_u64(800, 4500);
            let inner_per_loop_ms = rng.range_f64(0.18, 0.75);
            let inner_total_ms = inner_per_loop_ms * outer_rows as f64;
            let outer_ms = rng.range_f64(3.0, 18.0);
            let nl_ms = outer_ms + inner_total_ms + rng.range_f64(5.0, 20.0);
            let agg_ms = rng.range_f64(2.0, 12.0);
            let total_ms = nl_ms + agg_ms;
            let inner_removed = rng.range_u64(8_000, 45_000);
            let inner_cost = inner_total_ms * 12.0;
            let total_cost = inner_cost + 8000.0;

            let plan = format!(
                "\
Aggregate  (cost={c_agg:.2}..{total_cost:.2} rows=1 width=16) (actual time={total_ms:.3}..{total_ms:.3} rows=1 loops=1)
  Buffers: shared hit=120000 read=42000
  ->  Nested Loop  (cost=0.43..{c_nl:.2} rows=120 width=48) (actual time=1.200..{nl_ms:.3} rows={nl_rows} loops=1)
        Join Filter: (d.{join_col} = f.{join_col})
        Rows Removed by Join Filter: {join_rem}
        Buffers: shared hit=120000 read=42000
        ->  Seq Scan on {dim} d  (cost=0.00..210.00 rows=12 width=24) (actual time=0.050..{outer_ms:.3} rows={outer_rows} loops=1)
              Filter: (status = 'open')
              Rows Removed by Filter: 1800
              Buffers: shared hit=90
        ->  Seq Scan on {fact} f  (cost=0.00..{inner_cost:.2} rows=150 width=24) (actual time=0.020..{inner_per_loop_ms:.3} rows=2 loops={outer_rows})
              Filter: ({filter_col} > 100)
              Rows Removed by Filter: {inner_removed}
              Buffers: shared hit=119900 read=42000
Execution Time: {total_ms:.3} ms",
                c_agg = total_cost - 50.0,
                c_nl = total_cost - 250.0,
                nl_rows = outer_rows * 2,
                join_rem = outer_rows * 15,
                join_col = f.join_col,
                dim = f.dim_table,
                fact = f.fact_table,
                filter_col = f.filter_col,
            );
            let sql = format!(
                "SELECT count(*) FROM {} d JOIN {} f ON d.{} = f.{} WHERE d.status = 'open' AND f.{} > 100",
                f.dim_table, f.fact_table, f.join_col, f.join_col, f.filter_col
            );
            (plan, sql, total_ms, work_mem_kb, workload)
        }

        // Archetype 2: Massive external disk Sort spill + minor SeqScan
        2 => {
            let scan_ms = rng.range_f64(35.0, 120.0);
            let sort_self_ms = rng.range_f64(280.0, 1100.0);
            let total_ms = scan_ms + sort_self_ms;
            let disk_kb = rng.range_u64(24_576, 196_608);
            let rows = rng.range_u64(180_000, 650_000);
            let temp_blks = disk_kb / 8;
            let scan_cost = scan_ms * 40.0;
            let sort_cost = scan_cost + sort_self_ms * 65.0;

            let plan = format!(
                "\
Sort  (cost={c_lo:.2}..{sort_cost:.2} rows={rows} width=128) (actual time={t_lo:.3}..{total_ms:.3} rows={rows} loops=1)
  Sort Key: {sort_col} DESC, {join_col}
  Sort Method: external merge  Disk: {disk_kb}kB
  Buffers: shared hit=8400 read=4200, temp read={temp_blks} written={temp_blks}
  ->  Seq Scan on {fact}  (cost=0.00..{scan_cost:.2} rows={rows} width=128) (actual time=0.120..{scan_ms:.3} rows={rows} loops=1)
        Filter: ({filter_col} IS NOT NULL)
        Rows Removed by Filter: 12000
        Buffers: shared hit=8400 read=4200
Execution Time: {total_ms:.3} ms",
                c_lo = sort_cost - 4000.0,
                t_lo = scan_ms + sort_self_ms * 0.65,
                sort_col = f.sort_col,
                join_col = f.join_col,
                fact = f.fact_table,
                filter_col = f.filter_col,
            );
            let sql = format!(
                "SELECT * FROM {} WHERE {} IS NOT NULL ORDER BY {} DESC, {}",
                f.fact_table, f.filter_col, f.sort_col, f.join_col
            );
            (plan, sql, total_ms, work_mem_kb, workload)
        }

        // Archetype 3: Multi-batch Hash Join disk spill + decoy low-time Index Scan / Seq Scan
        3 => {
            let probe_ms = rng.range_f64(30.0, 90.0);
            let build_ms = rng.range_f64(25.0, 80.0);
            let hj_self_ms = rng.range_f64(250.0, 950.0);
            let total_ms = probe_ms + build_ms + hj_self_ms;
            let batches = 1u64 << rng.range_u64(3, 5); // 8, 16, or 32 batches
            let temp_blks = batches * rng.range_u64(800, 2400);
            let probe_rows = rng.range_u64(120_000, 450_000);
            let build_rows = rng.range_u64(80_000, 250_000);
            let total_cost = total_ms * 55.0;

            let plan = format!(
                "\
Hash Join  (cost=4800.00..{total_cost:.2} rows={est_out} width=112) (actual time=48.000..{total_ms:.3} rows={probe_rows} loops=1)
  Hash Cond: (f.{join_col} = a.{join_col})
  Buffers: shared hit=12500 read=9800, temp read={temp_blks} written={temp_blks}
  ->  Seq Scan on {fact} f  (cost=0.00..{c_probe:.2} rows={probe_rows} width=64) (actual time=0.110..{probe_ms:.3} rows={probe_rows} loops=1)
        Filter: ({filter_col} >= 1)
        Rows Removed by Filter: 8500
        Buffers: shared hit=7500 read=5200
  ->  Hash  (cost=3200.00..3200.00 rows=400 width=48) (actual time={build_ms:.3}..{build_ms:.3} rows={build_rows} loops=1)
        Buckets: 32768  Batches: {batches}  Memory Usage: 4096kB
        Buffers: shared hit=5000 read=4600, temp written={temp_blks}
        ->  Seq Scan on {aux} a  (cost=0.00..3200.00 rows=400 width=48) (actual time=0.080..{aux_ms:.3} rows={build_rows} loops=1)
              Buffers: shared hit=5000 read=4600
Execution Time: {total_ms:.3} ms",
                est_out = probe_rows / 4,
                c_probe = probe_ms * 35.0,
                aux_ms = build_ms * 0.7,
                join_col = f.join_col,
                fact = f.fact_table,
                filter_col = f.filter_col,
                aux = f.aux_table,
            );
            let sql = format!(
                "SELECT f.*, a.* FROM {} f JOIN {} a ON f.{} = a.{} WHERE f.{} >= 1",
                f.fact_table, f.aux_table, f.join_col, f.join_col, f.filter_col
            );
            (plan, sql, total_ms, work_mem_kb, workload)
        }

        // Archetype 4: Severe cardinality misestimation driving a 3-way join + decoy tiny SeqScan
        4 => {
            let outer_ms = rng.range_f64(20.0, 75.0);
            let inner_ms = rng.range_f64(260.0, 900.0);
            let aux_ms = rng.range_f64(2.0, 8.0);
            let nl_ms = outer_ms + inner_ms + 25.0;
            let total_ms = nl_ms + aux_ms + 15.0;
            let outer_actual = rng.range_u64(35_000, 140_000);
            let per_loop = inner_ms / outer_actual as f64;
            let total_cost = total_ms * 30.0;

            let plan = format!(
                "\
Hash Join  (cost=45.00..{total_cost:.2} rows=50 width=88) (actual time=18.500..{total_ms:.3} rows={outer_actual} loops=1)
  Hash Cond: (f.{join_col} = a.{join_col})
  Buffers: shared hit=95000 read=28000
  ->  Nested Loop  (cost=0.43..{c_nl:.2} rows=25 width=64) (actual time=0.800..{nl_ms:.3} rows={outer_actual} loops=1)
        Buffers: shared hit=94800 read=28000
        ->  Seq Scan on {fact} f  (cost=0.00..1850.00 rows=15 width=40) (actual time=0.200..{outer_ms:.3} rows={outer_actual} loops=1)
              Filter: ({filter_col} = 7 AND region = 'eu')
              Rows Removed by Filter: 210000
              Buffers: shared hit=4800 read=3200
        ->  Index Scan using {dim}_pkey on {dim} d  (cost=0.43..2.15 rows=1 width=24) (actual time=0.002..{per_loop:.4} rows=1 loops={outer_actual})
              Index Cond: ({join_col} = f.{join_col})
              Buffers: shared hit=90000 read=24800
  ->  Hash  (cost=32.00..32.00 rows=100 width=24) (actual time={aux_ms:.3}..{aux_ms:.3} rows=900 loops=1)
        Buckets: 1024  Batches: 1  Memory Usage: 52kB
        ->  Seq Scan on {aux} a  (cost=0.00..32.00 rows=100 width=24) (actual time=0.020..{aux_ms:.3} rows=900 loops=1)
              Filter: (enabled = true)
              Rows Removed by Filter: 400
              Buffers: shared hit=200
Execution Time: {total_ms:.3} ms",
                c_nl = total_cost - 400.0,
                join_col = f.join_col,
                fact = f.fact_table,
                filter_col = f.filter_col,
                dim = f.dim_table,
                aux = f.aux_table,
            );
            let sql = format!(
                "SELECT f.*, d.*, a.* FROM {} f JOIN {} d ON f.{} = d.{} JOIN {} a ON f.{} = a.{} WHERE f.{} = 7 AND f.region = 'eu'",
                f.fact_table, f.dim_table, f.join_col, f.join_col, f.aux_table, f.join_col, f.join_col, f.filter_col
            );
            (plan, sql, total_ms, work_mem_kb, workload)
        }

        // Archetype 5: Heavy HashAggregate + Selective SeqScan + External Sort combo
        _ => {
            let seq_ms = rng.range_f64(180.0, 820.0);
            let agg_self_ms = rng.range_f64(45.0, 160.0);
            let sort_self_ms = rng.range_f64(90.0, 340.0);
            let agg_ms = seq_ms + agg_self_ms;
            let total_ms = agg_ms + sort_self_ms;
            let removed = rng.range_u64(600_000, 3_000_000);
            let kept = rng.range_u64(8_000, 40_000);
            let disk_kb = rng.range_u64(8192, 49152);
            let temp_blks = disk_kb / 8;
            let seq_cost = seq_ms * 50.0;
            let agg_cost = seq_cost + agg_self_ms * 30.0;
            let total_cost = agg_cost + sort_self_ms * 45.0;

            let plan = format!(
                "\
Sort  (cost={c_sort_lo:.2}..{total_cost:.2} rows={groups} width=40) (actual time={t_sort_lo:.3}..{total_ms:.3} rows={groups} loops=1)
  Sort Key: (count(*)) DESC
  Sort Method: external merge  Disk: {disk_kb}kB
  Buffers: shared hit=11000 read=48000, temp read={temp_blks} written={temp_blks}
  ->  HashAggregate  (cost={c_agg_lo:.2}..{agg_cost:.2} rows={groups} width=40) (actual time={t_agg_lo:.3}..{agg_ms:.3} rows={groups} loops=1)
        Group Key: {join_col}
        Buffers: shared hit=11000 read=48000
        ->  Seq Scan on {fact}  (cost=0.00..{seq_cost:.2} rows={kept} width=16) (actual time=0.250..{seq_ms:.3} rows={kept} loops=1)
              Filter: ({filter_col} >= 2025)
              Rows Removed by Filter: {removed}
              Buffers: shared hit=11000 read=48000
Execution Time: {total_ms:.3} ms",
                c_sort_lo = total_cost - 1500.0,
                t_sort_lo = agg_ms + sort_self_ms * 0.6,
                c_agg_lo = agg_cost - 500.0,
                t_agg_lo = seq_ms + agg_self_ms * 0.5,
                groups = kept / 2,
                join_col = f.join_col,
                fact = f.fact_table,
                filter_col = f.filter_col,
            );
            let sql = format!(
                "SELECT {}, count(*) FROM {} WHERE {} >= 2025 GROUP BY {} ORDER BY count(*) DESC",
                f.join_col, f.fact_table, f.filter_col, f.join_col
            );
            (plan, sql, total_ms, work_mem_kb, workload)
        }
    }
}

// ============================================================================
// Mode 2: Live Docker PostgreSQL remediation benchmark
// ============================================================================

struct PgRemediationScenario {
    id: &'static str,
    split: &'static str,
    query: &'static str,
    fixes: &'static [PgCandidateFix],
}

struct PgCandidateFix {
    name: &'static str,
    target_finding_types: &'static [&'static str],
    apply_sql: &'static str,
    revert_sql: &'static str,
    /// Optional session-scoped SQL run right before EXPLAIN (e.g. SET work_mem).
    session_sql: Option<&'static str>,
}

const PG_SCENARIOS: &[PgRemediationScenario] = &[
    PgRemediationScenario {
        id: "pg_missing_index_orders",
        split: "train",
        query: "SELECT o.id, o.amount, c.tier FROM orders o JOIN customers c ON o.customer_id = c.id WHERE o.status = 'disputed' AND o.region = 'apac' ORDER BY o.created_at DESC",
        fixes: &[
            PgCandidateFix {
                name: "create_index_orders_status_region",
                target_finding_types: &[
                    "LargeSequentialScan",
                    "MissingIndex",
                    "ExcessiveRowProcessing",
                    "InefficiientScan",
                ],
                apply_sql: "CREATE INDEX idx_orders_status_region ON orders (status, region); ANALYZE orders;",
                revert_sql: "DROP INDEX IF EXISTS idx_orders_status_region;",
                session_sql: None,
            },
            PgCandidateFix {
                name: "create_statistics_orders",
                target_finding_types: &["RowEstimationError"],
                apply_sql: "CREATE STATISTICS st_orders_sr (dependencies, ndistinct) ON status, region FROM orders; ANALYZE orders;",
                revert_sql: "DROP STATISTICS IF EXISTS st_orders_sr; ANALYZE orders;",
                session_sql: None,
            },
            PgCandidateFix {
                name: "bump_work_mem_64mb",
                target_finding_types: &["MemorySpill", "LargeSort", "HashJoinMemorySpill"],
                apply_sql: "",
                revert_sql: "RESET work_mem;",
                session_sql: Some("SET work_mem = '64MB';"),
            },
        ],
    },
    PgRemediationScenario {
        id: "pg_sort_spill_events",
        split: "val",
        query: "SELECT id, tenant_id, payload, created_at FROM events WHERE severity >= 2 ORDER BY created_at DESC, payload",
        fixes: &[
            PgCandidateFix {
                name: "bump_work_mem_128mb",
                target_finding_types: &["MemorySpill", "LargeSort"],
                apply_sql: "",
                revert_sql: "RESET work_mem;",
                session_sql: Some("SET work_mem = '128MB';"),
            },
            PgCandidateFix {
                name: "create_index_events_sev_ts",
                target_finding_types: &["LargeSequentialScan", "MissingIndex", "LargeSort"],
                apply_sql: "CREATE INDEX idx_events_sev_ts ON events (severity, created_at DESC); ANALYZE events;",
                revert_sql: "DROP INDEX IF EXISTS idx_events_sev_ts;",
                session_sql: None,
            },
            PgCandidateFix {
                name: "vacuum_analyze_events",
                target_finding_types: &["RowEstimationError", "ExpensiveOperation"],
                apply_sql: "VACUUM ANALYZE events;",
                revert_sql: "",
                session_sql: None,
            },
        ],
    },
    PgRemediationScenario {
        id: "pg_correlated_join_line_items",
        split: "test",
        query: "SELECT li.order_id, count(*), sum(li.price) FROM line_items li JOIN orders o ON li.order_id = o.id WHERE o.status = 'disputed' AND li.category = 'hardware' GROUP BY li.order_id ORDER BY sum(li.price) DESC",
        fixes: &[
            PgCandidateFix {
                name: "create_index_li_cat_order",
                target_finding_types: &[
                    "LargeSequentialScan",
                    "MissingIndex",
                    "ExcessiveRowProcessing",
                ],
                apply_sql: "CREATE INDEX idx_li_cat_order ON line_items (category, order_id); ANALYZE line_items;",
                revert_sql: "DROP INDEX IF EXISTS idx_li_cat_order;",
                session_sql: None,
            },
            PgCandidateFix {
                name: "analyze_all",
                target_finding_types: &["RowEstimationError"],
                apply_sql: "ANALYZE orders; ANALYZE line_items;",
                revert_sql: "",
                session_sql: None,
            },
            PgCandidateFix {
                name: "bump_work_mem_64mb",
                target_finding_types: &["MemorySpill", "HashJoinMemorySpill", "LargeSort"],
                apply_sql: "",
                revert_sql: "RESET work_mem;",
                session_sql: Some("SET work_mem = '64MB';"),
            },
        ],
    },
];

fn run_postgres_mode(out_path: &Path, image_ref: &str) -> Result<()> {
    let (name, tag) = image_ref
        .split_once(':')
        .unwrap_or((image_ref, "16-alpine"));

    eprintln!("[remediation_eval] starting PostgreSQL container {name}:{tag} …");
    let container = GenericImage::new(name, tag)
        .with_exposed_port(5432.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .start()
        .context("failed to start PostgreSQL container (is Docker running?)")?;

    let port = container.get_host_port_ipv4(5432.tcp())?;
    let conn = format!("host=127.0.0.1 port={port} user=postgres dbname=postgres");
    let mut client = connect_retry(&conn, Duration::from_secs(60))?;

    eprintln!("[remediation_eval] loading skewed benchmark tables …");
    setup_pg_eval_schema(&mut client)?;

    let json_parser = JsonPlanParser::new();
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = File::create(out_path)?;
    let mut writer = BufWriter::new(file);
    let mut total_rows = 0usize;

    for scenario in PG_SCENARIOS {
        client.batch_execute("SET work_mem = '4MB';")?;
        let (base_ms, base_json) = measure_explain_json_warm5(&mut client, scenario.query)?;
        eprintln!(
            "[remediation_eval] scenario={} baseline median={base_ms:.2}ms",
            scenario.id
        );

        let meta = ParseMetadata::new(Utc::now(), base_ms, scenario.query.to_string());
        let parsed = json_parser
            .parse(&base_json, meta)
            .with_context(|| format!("failed to parse JSON plan for {}", scenario.id))?
            .parsed_plan;

        let ctx = AnalysisContext::new()
            .with_work_mem_kb(4096)
            .with_query_duration(base_ms);
        let analysis = engine.analyze(&parsed, &ctx);
        let findings: Vec<Finding> = analysis
            .combined_result
            .reports
            .into_iter()
            .flat_map(|r| r.findings)
            .collect();

        // Measure each isolated candidate fix 5x warm.
        let mut fix_speedups: Vec<(&PgCandidateFix, f32)> = Vec::new();
        for fix in scenario.fixes {
            if !fix.apply_sql.is_empty() {
                client.batch_execute(fix.apply_sql)?;
            }
            if let Some(sess) = fix.session_sql {
                client.batch_execute(sess)?;
            }
            let (fixed_ms, _) = measure_explain_json_warm5(&mut client, scenario.query)?;
            let speedup = if base_ms > 1e-6 {
                ((base_ms - fixed_ms) / base_ms).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            eprintln!(
                "  fix={:<34} fixed={fixed_ms:.2}ms speedup={:.1}%",
                fix.name,
                speedup * 100.0
            );
            fix_speedups.push((fix, speedup));
            if !fix.revert_sql.is_empty() {
                client.batch_execute(fix.revert_sql)?;
            }
        }

        let extractor = FeatureExtractor::new(&parsed, &ctx);
        for (f_idx, finding) in findings.iter().enumerate() {
            let fv = extractor.extract(finding);
            let ft_str = format!("{:?}", finding.finding_type);
            let measured_speedup = fix_speedups
                .iter()
                .filter(|(fix, _)| fix.target_finding_types.contains(&ft_str.as_str()))
                .map(|(_, s)| *s)
                .fold(0.0_f32, f32::max);

            let row = DatasetRow {
                query_id: scenario.id.to_string(),
                schema_family: "live_postgres".to_string(),
                split: scenario.split.to_string(),
                has_actuals: true,
                finding_idx: f_idx,
                finding_type: ft_str,
                severity_ord: severity_ordinal(&finding.severity).round() as u8,
                heuristic_score: heuristic_score(&fv),
                speedup_frac: measured_speedup,
                label: speedup_to_grade(measured_speedup),
                features: fv,
            };
            serde_json::to_writer(&mut writer, &row)?;
            writer.write_all(b"\n")?;
            total_rows += 1;
        }
    }

    writer.flush()?;
    println!(
        "Live PostgreSQL remediation dataset written to {}: {} findings",
        out_path.display(),
        total_rows
    );
    Ok(())
}

fn setup_pg_eval_schema(client: &mut Client) -> Result<()> {
    client.batch_execute(
        "CREATE TABLE customers (
             id serial PRIMARY KEY,
             tier text NOT NULL
         );
         INSERT INTO customers (tier)
         SELECT CASE WHEN g % 10 = 0 THEN 'enterprise' ELSE 'standard' END
         FROM generate_series(1, 5000) g;

         CREATE TABLE orders (
             id serial PRIMARY KEY,
             customer_id int NOT NULL,
             status text NOT NULL,
             region text NOT NULL,
             amount numeric(10,2) NOT NULL,
             created_at timestamptz NOT NULL
         );
         INSERT INTO orders (customer_id, status, region, amount, created_at)
         SELECT
             (g % 5000) + 1,
             CASE WHEN g % 200 = 0 THEN 'disputed' ELSE 'completed' END,
             CASE WHEN g % 200 = 0 THEN 'apac'
                  WHEN g % 3 = 0 THEN 'emea'
                  ELSE 'amer' END,
             (random() * 500)::numeric(10,2),
             now() - (g || ' seconds')::interval
         FROM generate_series(1, 100000) g;

         CREATE TABLE events (
             id serial PRIMARY KEY,
             tenant_id int NOT NULL,
             severity int NOT NULL,
             payload text NOT NULL,
             created_at timestamptz NOT NULL
         );
         INSERT INTO events (tenant_id, severity, payload, created_at)
         SELECT
             (g % 500) + 1,
             CASE WHEN g % 4 = 0 THEN 3 WHEN g % 2 = 0 THEN 2 ELSE 1 END,
             repeat('x', 180) || g::text,
             now() - (g || ' seconds')::interval
         FROM generate_series(1, 60000) g;

         CREATE TABLE line_items (
             id serial PRIMARY KEY,
             order_id int NOT NULL,
             category text NOT NULL,
             price numeric(10,2) NOT NULL
         );
         INSERT INTO line_items (order_id, category, price)
         SELECT
             (g % 100000) + 1,
             CASE WHEN g % 50 = 0 THEN 'hardware' ELSE 'software' END,
             (random() * 250)::numeric(10,2)
         FROM generate_series(1, 150000) g;

         ANALYZE customers;
         ANALYZE orders;
         ANALYZE events;
         ANALYZE line_items;",
    )?;
    Ok(())
}

/// Runs `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)` 1x warmup + 5x timed and returns
/// `(median_exec_ms, median_json_plan)`.
fn measure_explain_json_warm5(client: &mut Client, query: &str) -> Result<(f64, String)> {
    let explain_sql = format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {query}");
    // 1 warmup run to populate shared buffers.
    let _ = run_explain_json_once(client, &explain_sql)?;

    let mut samples: Vec<(f64, String)> = Vec::with_capacity(5);
    for _ in 0..5 {
        let json_text = run_explain_json_once(client, &explain_sql)?;
        let json_val: serde_json::Value = serde_json::from_str(&json_text)
            .context("failed to parse EXPLAIN FORMAT JSON output")?;
        let exec_ms = json_val
            .get(0)
            .and_then(|v| v.get("Execution Time"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        samples.push((exec_ms, json_text));
    }
    samples.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(samples[2].clone())
}

fn run_explain_json_once(client: &mut Client, explain_sql: &str) -> Result<String> {
    let mut out = String::new();
    for msg in client.simple_query(explain_sql)? {
        if let postgres::SimpleQueryMessage::Row(row) = msg {
            if let Some(col) = row.get(0) {
                out.push_str(col);
            }
        }
    }
    if out.is_empty() {
        bail!("EXPLAIN returned empty output");
    }
    Ok(out)
}

fn connect_retry(conn: &str, timeout: Duration) -> Result<Client> {
    let deadline = Instant::now() + timeout;
    let mut last_err = None;
    while Instant::now() < deadline {
        match Client::connect(conn, NoTls) {
            Ok(c) => return Ok(c),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    Err(anyhow::anyhow!(
        "could not connect within {timeout:?}: {last_err:?}"
    ))
}

// ============================================================================
// Mode 3: Offline PGRK evaluation & Go/No-Go gate table
// ============================================================================

#[derive(Default)]
struct RankMetrics {
    ndcg1: f64,
    ndcg3: f64,
    ndcg5: f64,
    top1_regret: f64,
    groups: usize,
}

fn run_eval_mode(model_path: &Path, dataset_path: &Path) -> Result<()> {
    let bytes = std::fs::read(model_path)
        .with_context(|| format!("failed to read PGRK model {}", model_path.display()))?;
    let model = ObliviousGbdtModel::decode(&bytes)
        .map_err(|e| anyhow::anyhow!("PGRK decode failed: {e}"))?;

    let file = File::open(dataset_path)
        .with_context(|| format!("failed to open dataset {}", dataset_path.display()))?;
    let reader = BufReader::new(file);
    let mut all_rows = Vec::new();
    for (line_no, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let row: DatasetRow = serde_json::from_str(&line)
            .with_context(|| format!("invalid JSONL on line {}", line_no + 1))?;
        all_rows.push(row);
    }

    if all_rows.is_empty() {
        bail!("dataset {} is empty", dataset_path.display());
    }

    // Verify eval_simd == eval_scalar parity across every row in the dataset.
    let mut max_abs_diff = 0.0_f32;
    for row in &all_rows {
        let simd_v = eval_simd(&model, &row.features);
        let scalar_v = model.eval_scalar(&row.features);
        let diff = (simd_v - scalar_v).abs();
        if diff > max_abs_diff {
            max_abs_diff = diff;
        }
    }
    let parity_ok = max_abs_diff <= 1e-5;

    // Benchmark eval_simd latency in ns/finding.
    let bench_iters = (200_000 / all_rows.len().max(1)).max(20);
    let t0 = Instant::now();
    let mut sink = 0.0_f32;
    for _ in 0..bench_iters {
        for row in &all_rows {
            sink += eval_simd(black_box(&model), black_box(&row.features));
        }
    }
    let elapsed = t0.elapsed();
    black_box(sink);
    let total_evals = (bench_iters * all_rows.len()) as f64;
    let ns_per_finding = elapsed.as_secs_f64() * 1e9 / total_evals;

    // Select held-out `test` split (fall back to all rows if dataset has no `test` split).
    let has_test = all_rows.iter().any(|r| r.split == "test");
    let eval_rows: Vec<&DatasetRow> = if has_test {
        all_rows.iter().filter(|r| r.split == "test").collect()
    } else {
        all_rows.iter().collect()
    };
    let split_label = if has_test { "test" } else { "all" };

    let mut groups: BTreeMap<&str, Vec<&DatasetRow>> = BTreeMap::new();
    for row in &eval_rows {
        groups.entry(row.query_id.as_str()).or_default().push(*row);
    }

    let gbdt_m = evaluate_groups(&groups, |r| eval_simd(&model, &r.features));
    let heur_m = evaluate_groups(&groups, |r| r.heuristic_score);
    let sev_m = evaluate_groups(&groups, |r| f32::from(r.severity_ord));

    let ndcg1_ok = gbdt_m.ndcg1 >= heur_m.ndcg1;
    let ndcg3_ok = gbdt_m.ndcg3 >= heur_m.ndcg3;
    let regret_ok = gbdt_m.top1_regret <= heur_m.top1_regret;
    let latency_ok = ns_per_finding < 500.0;
    let all_pass = parity_ok && ndcg1_ok && ndcg3_ok && regret_ok && latency_ok;

    println!(
        "=== PGRK Offline Evaluation (split={split_label}, groups={}, findings={}, trees={}, bytes={}) ===",
        gbdt_m.groups,
        eval_rows.len(),
        model.num_trees(),
        bytes.len()
    );
    println!(
        "{:<18} {:>9} {:>9} {:>9} {:>13}",
        "Ranker", "NDCG@1", "NDCG@3", "NDCG@5", "Top-1 Regret"
    );
    println!("{}", "-".repeat(62));
    println!(
        "{:<18} {:>9.4} {:>9.4} {:>9.4} {:>13.4}",
        "GBDT (eval_simd)", gbdt_m.ndcg1, gbdt_m.ndcg3, gbdt_m.ndcg5, gbdt_m.top1_regret
    );
    println!(
        "{:<18} {:>9.4} {:>9.4} {:>9.4} {:>13.4}",
        "Heuristic", heur_m.ndcg1, heur_m.ndcg3, heur_m.ndcg5, heur_m.top1_regret
    );
    println!(
        "{:<18} {:>9.4} {:>9.4} {:>9.4} {:>13.4}",
        "SeverityOnly", sev_m.ndcg1, sev_m.ndcg3, sev_m.ndcg5, sev_m.top1_regret
    );
    println!();
    println!("Go/No-Go Gates:");
    println!(
        "  [{}] SIMD/Scalar parity : max_abs_diff={:.2e} (<= 1.00e-5)",
        pass_fail(parity_ok),
        max_abs_diff
    );
    println!(
        "  [{}] NDCG@1 vs Heuristic: {:.4} vs {:.4} ({:+.4})",
        pass_fail(ndcg1_ok),
        gbdt_m.ndcg1,
        heur_m.ndcg1,
        gbdt_m.ndcg1 - heur_m.ndcg1
    );
    println!(
        "  [{}] NDCG@3 vs Heuristic: {:.4} vs {:.4} ({:+.4})",
        pass_fail(ndcg3_ok),
        gbdt_m.ndcg3,
        heur_m.ndcg3,
        gbdt_m.ndcg3 - heur_m.ndcg3
    );
    println!(
        "  [{}] Top-1 Regret       : {:.4} vs {:.4} ({:+.4})",
        pass_fail(regret_ok),
        gbdt_m.top1_regret,
        heur_m.top1_regret,
        gbdt_m.top1_regret - heur_m.top1_regret
    );
    println!(
        "  [{}] eval_simd latency  : {:.1} ns/finding (< 500.0 ns)",
        pass_fail(latency_ok),
        ns_per_finding
    );
    println!(
        "Verdict: {}",
        if all_pass {
            "GO (all gates passed)"
        } else {
            "NO-GO (one or more gates failed)"
        }
    );

    Ok(())
}

fn pass_fail(ok: bool) -> &'static str {
    if ok {
        "PASS"
    } else {
        "FAIL"
    }
}

fn evaluate_groups<F>(groups: &BTreeMap<&str, Vec<&DatasetRow>>, scorer: F) -> RankMetrics
where
    F: Fn(&DatasetRow) -> f32,
{
    let mut sum_ndcg1 = 0.0;
    let mut sum_ndcg3 = 0.0;
    let mut sum_ndcg5 = 0.0;
    let mut sum_regret = 0.0;
    let mut n_groups = 0usize;

    for items in groups.values() {
        let max_label = items.iter().map(|r| r.label).max().unwrap_or(0);
        if max_label == 0 || items.len() < 2 {
            continue;
        }
        let mut scored: Vec<(f32, u8, usize)> = items
            .iter()
            .enumerate()
            .map(|(i, r)| (scorer(r), r.label, i))
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.2.cmp(&b.2)));

        let mut ideal: Vec<u8> = items.iter().map(|r| r.label).collect();
        ideal.sort_by(|a, b| b.cmp(a));

        sum_ndcg1 += ndcg_at_k(&scored, &ideal, 1);
        sum_ndcg3 += ndcg_at_k(&scored, &ideal, 3);
        sum_ndcg5 += ndcg_at_k(&scored, &ideal, 5);

        let top1_label = scored[0].1 as f64;
        sum_regret += (f64::from(max_label) - top1_label) / f64::from(max_label);
        n_groups += 1;
    }

    if n_groups == 0 {
        return RankMetrics::default();
    }
    let denom = n_groups as f64;
    RankMetrics {
        ndcg1: sum_ndcg1 / denom,
        ndcg3: sum_ndcg3 / denom,
        ndcg5: sum_ndcg5 / denom,
        top1_regret: sum_regret / denom,
        groups: n_groups,
    }
}

fn ndcg_at_k(scored: &[(f32, u8, usize)], ideal: &[u8], k: usize) -> f64 {
    let dcg: f64 = scored
        .iter()
        .take(k)
        .enumerate()
        .map(|(i, &(_, rel, _))| ((1u64 << rel) - 1) as f64 / (i as f64 + 2.0).log2())
        .sum();
    let idcg: f64 = ideal
        .iter()
        .take(k)
        .enumerate()
        .map(|(i, &rel)| ((1u64 << rel) - 1) as f64 / (i as f64 + 2.0).log2())
        .sum();
    if idcg <= 0.0 {
        1.0
    } else {
        dcg / idcg
    }
}
