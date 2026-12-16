//! Offline evaluation harness & worked examples for the pure-Rust multivariate drift detector.
//!
//! Run with:
//! ```bash
//! cargo run --release -p pg-plansight-core --example drift_eval
//! ```
//!
//! Evaluates 7 workload scenarios (pre-regression drift, plan flips, transient spikes,
//! diurnal cycles, bimodal multi-tenant traffic, and cold-start noise) head-to-head
//! against the existing univariate Modified Z-Score baseline in `regression.rs`, and
//! prints concrete worked examples using real parsed `EXPLAIN (ANALYZE, BUFFERS)` plans.

use std::time::Instant;

use chrono::{Duration, TimeZone, Utc};
use pg_plansight_core::ml::{
    D_PAD, DriftConfig, DriftFeature, DriftModel, FeatureVector, compute_plan_topology_hash,
    extract_features_from_parts, step_scalar, step_simd,
};
use pg_plansight_core::plan_parser::PlanParser;
use pg_plansight_core::sql_analysis::statistics::StatisticalCalculator;

const ALERT_THRESHOLD: f32 = 0.75;
const ZSCORE_THRESHOLD: f64 = 3.5;
const MINUTES_PER_STEP: i64 = 5;
const STEPS_PER_DAY: usize = 24 * 60 / (MINUTES_PER_STEP as usize); // 288

/// Deterministic splitmix64 + Box-Muller Gaussian PRNG (zero external deps).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_f64(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    fn normal(&mut self, std: f64) -> f64 {
        let u1 = self.next_f64().max(1e-12);
        let u2 = self.next_f64();
        let z0 = (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos();
        z0 * std
    }
}

struct Sample {
    fv: FeatureVector,
    mean_ms: f64,
    is_anomaly: bool,
    /// True during the early ramp-up of a gradual fault (after injection has started
    /// but before the arbitrary `is_anomaly` severity cutoff).
    fault_ramp: bool,
    slo_breached: bool,
}

struct ScenarioResult {
    name: &'static str,
    is_negative_control: bool,
    expected_features: &'static [DriftFeature],
    // DriftModel metrics
    ml_tp: usize,
    ml_fp: usize,
    ml_fn: usize,
    ml_pr_auc: f64,
    ml_lead_min: Option<i64>,
    ml_far_per_day: f64,
    ml_attr_hits: usize,
    ml_attr_total: usize,
    // Univariate Modified Z-Score baseline metrics
    base_tp: usize,
    base_fp: usize,
    base_fn: usize,
    base_lead_min: Option<i64>,
    base_far_per_day: f64,
    // Extra diagnostics
    notes: String,
}

#[allow(clippy::too_many_arguments)]
fn make_fv(
    step: usize,
    mean_ms: f64,
    p95_ms: f64,
    std_ms: f64,
    plan_cost: f64,
    row_log_err: f32,
    shared_hit_ratio: f32,
    shared_read: f64,
    temp_blocks: f64,
    heap_fetches: f64,
    rows_removed_ratio: f64,
    seq_scan_ratio: f32,
    topology_hash: u64,
) -> FeatureVector {
    let mut values = [0.0_f32; D_PAD];
    let mut mask = [0.0_f32; D_PAD];

    values[DriftFeature::LogMeanMs as usize] = (mean_ms.max(0.0) as f32).ln_1p();
    values[DriftFeature::LogP95Ms as usize] = (p95_ms.max(0.0) as f32).ln_1p();
    values[DriftFeature::LatencyCv as usize] = if mean_ms > 1e-6 {
        (std_ms / mean_ms).clamp(0.0, 10.0) as f32
    } else {
        0.0
    };
    values[DriftFeature::LogPlanCost as usize] = (plan_cost.max(0.0) as f32).ln_1p();
    values[DriftFeature::RowEstLogErr as usize] = row_log_err.clamp(-10.0, 10.0);
    values[DriftFeature::SharedHitRatio as usize] = shared_hit_ratio.clamp(0.0, 1.0);
    values[DriftFeature::LogSharedRead as usize] = (shared_read.max(0.0) as f32).ln_1p();
    values[DriftFeature::LogTempBlocks as usize] = (temp_blocks.max(0.0) as f32).ln_1p();
    values[DriftFeature::LogHeapFetches as usize] = (heap_fetches.max(0.0) as f32).ln_1p();
    values[DriftFeature::LogRowsRemovedRatio as usize] =
        (rows_removed_ratio.max(0.0) as f32).ln_1p();
    values[DriftFeature::SeqScanRatio as usize] = seq_scan_ratio.clamp(0.0, 1.0);
    values[DriftFeature::PlanFlip as usize] = 0.0;

    let hour_frac = ((step * (MINUTES_PER_STEP as usize)) % (24 * 60)) as f32 / 60.0;
    let angle = std::f32::consts::TAU * (hour_frac / 24.0);
    values[DriftFeature::DiurnalSin as usize] = angle.sin();
    values[DriftFeature::DiurnalCos as usize] = angle.cos();

    for m in mask.iter_mut().take(14) {
        *m = 1.0;
    }

    FeatureVector {
        values,
        mask,
        topology_hash,
    }
}

fn compute_pr_auc(scored: &[(f32, bool)]) -> f64 {
    let total_pos = scored.iter().filter(|(_, y)| *y).count();
    if total_pos == 0 {
        return 1.0;
    }
    let mut sorted = scored.to_vec();
    sorted.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut tp = 0usize;
    let mut fp = 0usize;
    let mut prev_recall = 0.0_f64;
    let mut auc = 0.0_f64;
    for (_, is_pos) in sorted {
        if is_pos {
            tp += 1;
        } else {
            fp += 1;
        }
        let recall = tp as f64 / total_pos as f64;
        let precision = tp as f64 / (tp + fp) as f64;
        auc += (recall - prev_recall) * precision;
        prev_recall = recall;
    }
    auc
}

fn evaluate_scenario(
    name: &'static str,
    samples: &[Sample],
    is_negative_control: bool,
    expected_features: &'static [DriftFeature],
    cfg: &DriftConfig,
    seed: u64,
) -> ScenarioResult {
    let mut model = DriftModel::new(seed);
    let mut ml_tp = 0usize;
    let mut ml_fp = 0usize;
    let mut ml_fn = 0usize;
    let mut ml_attr_hits = 0usize;
    let mut ml_attr_total = 0usize;
    let mut ml_first_alert: Option<usize> = None;

    let mut base_tp = 0usize;
    let mut base_fp = 0usize;
    let mut base_fn = 0usize;
    let mut base_first_alert: Option<usize> = None;

    let mut slo_first_breach: Option<usize> = None;
    let mut scored_pairs: Vec<(f32, bool)> = Vec::with_capacity(samples.len());
    let mut latency_history: Vec<f64> = Vec::with_capacity(samples.len());

    let mut post_warmup_healthy_steps = 0usize;
    let mut ml_false_steps = 0usize;
    let mut ml_early_ramp_alerts = 0usize;
    let mut base_false_steps = 0usize;

    let stat_calc = StatisticalCalculator::new();
    let debug = std::env::var_os("DRIFT_EVAL_DEBUG").is_some();

    for (t, s) in samples.iter().enumerate() {
        let out = model.step(&s.fv, cfg);
        latency_history.push(s.mean_ms);

        // Baseline: online sliding-window Modified Z-Score over mean_duration_ms
        let base_alert = if t >= cfg.warmup_samples as usize {
            let win_start = latency_history.len().saturating_sub(STEPS_PER_DAY);
            let window = &latency_history[win_start..];
            let anomalies = stat_calc.detect_anomalies_modified_zscore(window, ZSCORE_THRESHOLD);
            anomalies.iter().any(|a| a.index == window.len() - 1)
        } else {
            false
        };

        if s.slo_breached && slo_first_breach.is_none() {
            slo_first_breach = Some(t);
        }

        if !out.ready {
            continue;
        }
        if !s.is_anomaly && !s.fault_ramp {
            post_warmup_healthy_steps += 1;
        }
        scored_pairs.push((out.score, s.is_anomaly));

        let ml_alert = out.score >= ALERT_THRESHOLD;
        if ml_alert && s.is_anomaly && ml_first_alert.is_none() {
            ml_first_alert = Some(t);
        }
        if base_alert && s.is_anomaly && base_first_alert.is_none() {
            base_first_alert = Some(t);
        }

        match (ml_alert, s.is_anomaly) {
            (true, true) => {
                ml_tp += 1;
                ml_attr_total += 1;
                if expected_features.contains(&out.top_feature) {
                    ml_attr_hits += 1;
                } else if debug {
                    println!(
                        "  [ATTR MISS] {name} t={t}: score={:.3} z={:.2} top={} plan_flip={} res={:?}",
                        out.score,
                        out.z_score,
                        out.top_feature.as_str(),
                        out.plan_flipped,
                        &out.feature_residuals[..12]
                    );
                }
            }
            (true, false) => {
                ml_fp += 1;
                if s.fault_ramp {
                    ml_early_ramp_alerts += 1;
                } else {
                    ml_false_steps += 1;
                    if debug {
                        println!(
                            "  [FP] {name} t={t}: score={:.3} z={:.2} raw_err={:.3} ae={:.3} drift={:.3} err_mean={:.3} err_std={:.3} top={}",
                            out.score,
                            out.z_score,
                            out.raw_error,
                            out.ae_error,
                            out.ewma_drift_error,
                            model.err_mean,
                            model.err_var.sqrt(),
                            out.top_feature.as_str(),
                        );
                    }
                }
            }
            (false, true) => ml_fn += 1,
            (false, false) => {}
        }

        match (base_alert, s.is_anomaly) {
            (true, true) => base_tp += 1,
            (true, false) => {
                base_fp += 1;
                if !s.fault_ramp {
                    base_false_steps += 1;
                }
            }
            (false, true) => base_fn += 1,
            (false, false) => {}
        }
    }

    let healthy_days = (post_warmup_healthy_steps as f64 / STEPS_PER_DAY as f64).max(1e-6);
    let ml_lead_min = match (slo_first_breach, ml_first_alert) {
        (Some(slo), Some(alert)) => Some((slo as i64 - alert as i64) * MINUTES_PER_STEP),
        _ => None,
    };
    let base_lead_min = match (slo_first_breach, base_first_alert) {
        (Some(slo), Some(alert)) => Some((slo as i64 - alert as i64) * MINUTES_PER_STEP),
        _ => None,
    };

    let notes = if let Some(slo) = slo_first_breach {
        let ramp_suffix = if ml_early_ramp_alerts > 0 {
            format!(" (early-ramp detections={ml_early_ramp_alerts})")
        } else {
            String::new()
        };
        format!(
            "SLO breach @step {slo}, ML alert @{}, Z-Score @{}{ramp_suffix}",
            ml_first_alert
                .map(|x| x.to_string())
                .unwrap_or_else(|| "none".into()),
            base_first_alert
                .map(|x| x.to_string())
                .unwrap_or_else(|| "none".into())
        )
    } else {
        format!("post-warmup healthy steps={post_warmup_healthy_steps}")
    };

    ScenarioResult {
        name,
        is_negative_control,
        expected_features,
        ml_tp,
        ml_fp,
        ml_fn,
        ml_pr_auc: compute_pr_auc(&scored_pairs),
        ml_lead_min,
        ml_far_per_day: ml_false_steps as f64 / healthy_days,
        ml_attr_hits,
        ml_attr_total,
        base_tp,
        base_fp,
        base_fn,
        base_lead_min,
        base_far_per_day: base_false_steps as f64 / healthy_days,
        notes,
    }
}

fn f1(tp: usize, fp: usize, fn_: usize) -> f64 {
    let denom = 2 * tp + fp + fn_;
    if denom == 0 {
        1.0
    } else {
        (2 * tp) as f64 / denom as f64
    }
}

// ---------------------------------------------------------------------------
// 7 Synthetic Workload Scenarios
// ---------------------------------------------------------------------------

fn scenario_diurnal_cycles() -> Vec<Sample> {
    let mut rng = Rng::new(101);
    let total = 7 * STEPS_PER_DAY;
    (0..total)
        .map(|t| {
            let phase = std::f64::consts::TAU * ((t % STEPS_PER_DAY) as f64 / STEPS_PER_DAY as f64);
            let cycle = 1.0 + 0.35 * phase.sin();
            let mean = (12.0 * cycle + rng.normal(0.5)).max(1.0);
            let p95 = mean * 1.45 + rng.normal(0.4).abs();
            let std = mean * 0.12;
            let fv = make_fv(
                t,
                mean,
                p95,
                std,
                450.0,
                0.05 + rng.normal(0.02) as f32,
                0.985 + rng.normal(0.003) as f32,
                15.0 + rng.normal(2.0).abs(),
                0.0,
                5.0,
                0.05,
                0.0,
                0xAAA1,
            );
            Sample {
                fv,
                mean_ms: mean,
                is_anomaly: false,
                fault_ramp: false,
                slo_breached: false,
            }
        })
        .collect()
}

fn scenario_gradual_cache_eviction() -> Vec<Sample> {
    let mut rng = Rng::new(202);
    // 24h healthy baseline (288 steps), then 6h (72 steps) gradual cache eviction.
    // Latency stays near baseline for first 4.5h, then crosses 2x SLO at hour 5 (step 348).
    let baseline_steps = STEPS_PER_DAY;
    let drift_steps = 72;
    let total = baseline_steps + drift_steps;
    let mut out = Vec::with_capacity(total);

    for t in 0..total {
        let (mean, hit_ratio, shared_read, is_anom, fault_ramp, slo) = if t < baseline_steps {
            let m = 10.0 + rng.normal(0.4);
            (
                m,
                0.99_f32 + rng.normal(0.002) as f32,
                8.0 + rng.normal(1.5).abs(),
                false,
                false,
                false,
            )
        } else {
            let frac = (t - baseline_steps) as f64 / drift_steps as f64; // 0..1 over 6h
            let hit = (0.99 - 0.34 * frac) as f32 + rng.normal(0.004) as f32;
            let reads = 8.0 + 450.0 * frac * frac + rng.normal(5.0).abs();
            // Latency stays flat early, then curves past 2x SLO (20 ms) around frac = 0.83 (5h)
            let m = 10.0 + 2.0 * frac + 18.0 * frac.powf(4.0) + rng.normal(0.4);
            (m, hit, reads, frac >= 0.10, frac < 0.10, m >= 20.0)
        };
        let fv = make_fv(
            t,
            mean,
            mean * 1.4,
            mean * 0.1,
            320.0,
            0.05,
            hit_ratio,
            shared_read,
            0.0,
            2.0,
            0.02,
            0.0,
            0xBBB2,
        );
        out.push(Sample {
            fv,
            mean_ms: mean,
            is_anomaly: is_anom,
            fault_ramp,
            slo_breached: slo,
        });
    }
    out
}

fn scenario_visibility_map_decay() -> Vec<Sample> {
    let mut rng = Rng::new(303);
    // 24h healthy Index-Only Scan (Heap Fetches ~ 2), then 4h (48 steps) VM decay
    // where Heap Fetches climbs 2 -> 5000 while mean latency stays < 1.15x until hour 3.5.
    let baseline_steps = STEPS_PER_DAY;
    let drift_steps = 48;
    let total = baseline_steps + drift_steps;
    let mut out = Vec::with_capacity(total);

    for t in 0..total {
        let (mean, heap_fetches, is_anom, fault_ramp, slo) = if t < baseline_steps {
            (
                4.0 + rng.normal(0.2),
                2.0 + rng.normal(0.5).abs(),
                false,
                false,
                false,
            )
        } else {
            let frac = (t - baseline_steps) as f64 / drift_steps as f64;
            let hf = 2.0 + 5000.0 * frac.powf(2.0) + rng.normal(0.5 + 9.5 * frac).abs();
            let m = 4.0 + 0.5 * frac + 8.0 * frac.powf(5.0) + rng.normal(0.2);
            (m, hf, frac >= 0.08, frac < 0.08, m >= 8.0)
        };
        let fv = make_fv(
            t,
            mean,
            mean * 1.35,
            mean * 0.08,
            120.0,
            0.02,
            0.99,
            4.0,
            0.0,
            heap_fetches,
            0.01,
            0.0,
            0xCCC3,
        );
        out.push(Sample {
            fv,
            mean_ms: mean,
            is_anomaly: is_anom,
            fault_ramp,
            slo_breached: slo,
        });
    }
    out
}

fn scenario_plan_flip() -> Vec<Sample> {
    let mut rng = Rng::new(404);
    let baseline_steps = STEPS_PER_DAY;
    let flip_steps = 24;
    let total = baseline_steps + flip_steps;
    let mut out = Vec::with_capacity(total);

    for t in 0..total {
        let flipped = t >= baseline_steps;
        let (mean, cost, seq_ratio, topo, rows_rem) = if !flipped {
            (8.0 + rng.normal(0.3), 180.0, 0.0, 0xDDD4_u64, 0.05)
        } else {
            (65.0 + rng.normal(2.5), 18_500.0, 1.0, 0xDDD5_u64, 45.0)
        };
        let fv = make_fv(
            t,
            mean,
            mean * 1.3,
            mean * 0.1,
            cost,
            if flipped { 2.4 } else { 0.05 },
            if flipped { 0.72 } else { 0.99 },
            if flipped { 900.0 } else { 10.0 },
            0.0,
            0.0,
            rows_rem,
            seq_ratio,
            topo,
        );
        out.push(Sample {
            fv,
            mean_ms: mean,
            is_anomaly: flipped,
            fault_ramp: false,
            slo_breached: flipped,
        });
    }
    out
}

fn scenario_transient_spike() -> Vec<Sample> {
    let mut rng = Rng::new(505);
    let total = STEPS_PER_DAY + 40;
    let spike_start = STEPS_PER_DAY;
    let spike_end = spike_start + 4;
    let mut out = Vec::with_capacity(total);

    for t in 0..total {
        let in_spike = (spike_start..spike_end).contains(&t);
        let mean = if in_spike {
            140.0 + rng.normal(5.0)
        } else {
            9.0 + rng.normal(0.35)
        };
        let temp = if in_spike { 4000.0 } else { 0.0 };
        let fv = make_fv(
            t,
            mean,
            mean * 1.4,
            mean * 0.12,
            300.0,
            0.05,
            0.98,
            12.0,
            temp,
            0.0,
            0.05,
            0.0,
            0xEEE5,
        );
        out.push(Sample {
            fv,
            mean_ms: mean,
            is_anomaly: in_spike,
            fault_ramp: false,
            slo_breached: in_spike,
        });
    }
    out
}

fn scenario_bimodal_tenants() -> Vec<Sample> {
    let mut rng = Rng::new(606);
    let total = 3 * STEPS_PER_DAY;
    (0..total)
        .map(|t| {
            let big_tenant = (t % 10) < 3; // 30% large tenant, 70% small tenant
            let (mean, reads) = if big_tenant {
                (45.0 + rng.normal(1.2), 80.0 + rng.normal(3.0).abs())
            } else {
                (8.0 + rng.normal(0.3), 2.0 + rng.normal(0.5).abs())
            };
            let fv = make_fv(
                t,
                mean,
                mean * 1.25,
                mean * 0.1,
                if big_tenant { 900.0 } else { 150.0 },
                0.05,
                if big_tenant { 0.90 } else { 0.99 },
                reads,
                0.0,
                0.0,
                0.05,
                0.0,
                0xFFF6,
            );
            Sample {
                fv,
                mean_ms: mean,
                is_anomaly: false,
                fault_ramp: false,
                slo_breached: false,
            }
        })
        .collect()
}

fn scenario_cold_start_noise() -> Vec<Sample> {
    let mut rng = Rng::new(707);
    let total = 2 * STEPS_PER_DAY;
    (0..total)
        .map(|t| {
            let noise_scale = if t < 32 { 3.0 } else { 1.0 };
            let mean = (15.0 + rng.normal(0.6 * noise_scale)).max(1.0);
            let fv = make_fv(
                t,
                mean,
                mean * 1.35,
                mean * 0.1,
                400.0,
                0.05,
                0.985,
                10.0 + rng.normal(1.5 * noise_scale).abs(),
                0.0,
                2.0,
                0.05,
                0.0,
                0x7777,
            );
            Sample {
                fv,
                mean_ms: mean,
                is_anomaly: false,
                fault_ramp: false,
                slo_breached: false,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Worked Examples on Real Parsed EXPLAIN (ANALYZE, BUFFERS) Plans
// ---------------------------------------------------------------------------

fn run_worked_examples(cfg: &DriftConfig) {
    println!("\n======================================================================");
    println!("WORKED EXAMPLES (Real Parsed PostgreSQL EXPLAIN ANALYZE BUFFERS Plans)");
    println!("======================================================================");

    // Example 1: Visibility-map decay on Index Only Scan (caught BEFORE latency spikes)
    println!("\n--- Example 1: Silent Visibility-Map Decay on `orders` (Index Only Scan) ---");
    let parser = PlanParser::new().unwrap();
    let mut model = DriftModel::new(0x1111);
    let start = Utc.with_ymd_and_hms(2026, 12, 12, 8, 0, 0).unwrap();

    // 40 healthy cycles
    for step in 0..40 {
        let ts = start + Duration::minutes(step * 5);
        let plan_txt = format!(
            "Index Only Scan using orders_pkey on orders  (cost=0.43..14.20 rows=100 width=16) (actual time=0.02..3.80 rows=100 loops=1)\n  Index Cond: (id > 1000)\n  Heap Fetches: {}\n  Buffers: shared hit=98 read=2\n",
            2 + (step % 3)
        );
        let parsed = parser.parse_plan(&plan_txt).unwrap();
        let fv = extract_features_from_parts(
            3.8 + (step % 3) as f64 * 0.08,
            5.1,
            0.35,
            ts,
            Some(&parsed),
            model.dominant_topology,
        );
        model.step(&fv, cfg);
    }

    // Now autovacuum falls behind: Heap Fetches climbs 2 -> 180 -> 900 -> 3500
    // while mean_duration_ms is still ~4.1–4.9 ms (well under 8 ms SLO!).
    let decay_points = [
        (40, 3.9, 5, 98, 2, "healthy"),
        (42, 4.1, 180, 96, 4, "VM decay starts (latency flat)"),
        (45, 4.5, 900, 90, 10, "VM decay worsening (latency +18%)"),
        (48, 5.2, 3500, 82, 18, "severe VM decay (still < 2x SLO)"),
    ];
    println!(
        "{:<8} {:>8} {:>12} {:>10} {:>8} {:>22}  Phase",
        "Step", "Mean(ms)", "HeapFetches", "DriftScore", "Z-Score", "TopFeature"
    );
    for (step, mean_ms, hf, hit, read, label) in decay_points {
        let ts = start + Duration::minutes(step * 5);
        let plan_txt = format!(
            "Index Only Scan using orders_pkey on orders  (cost=0.43..14.20 rows=100 width=16) (actual time=0.02..{mean_ms:.2} rows=100 loops=1)\n  Index Cond: (id > 1000)\n  Heap Fetches: {hf}\n  Buffers: shared hit={hit} read={read}\n"
        );
        let parsed = parser.parse_plan(&plan_txt).unwrap();
        let fv = extract_features_from_parts(
            mean_ms,
            mean_ms * 1.35,
            0.4,
            ts,
            Some(&parsed),
            model.dominant_topology,
        );
        let out = model.step(&fv, cfg);
        println!(
            "{:<8} {:>8.2} {:>12} {:>10.3} {:>8.2} {:>22}  {}",
            step,
            mean_ms,
            hf,
            out.score,
            out.z_score,
            out.top_feature.as_str(),
            label
        );
    }

    // Example 2: Sudden Plan Flip (Index Scan -> Seq Scan after stale stats)
    println!("\n--- Example 2: Sudden Plan Flip (Index Scan -> Seq Scan on `events`) ---");
    let mut model2 = DriftModel::new(0x2222);
    let idx_plan = parser
        .parse_plan(
            "Index Scan using events_tenant_idx on events  (cost=0.43..24.50 rows=50 width=64) (actual time=0.03..6.20 rows=50 loops=1)\n  Index Cond: (tenant_id = 42)\n  Buffers: shared hit=48 read=1\n",
        )
        .unwrap();
    let seq_plan = parser
        .parse_plan(
            "Seq Scan on events  (cost=0.00..28400.00 rows=50 width=64) (actual time=0.12..94.50 rows=50 loops=1)\n  Filter: (tenant_id = 42)\n  Rows Removed by Filter: 499950\n  Buffers: shared hit=1200 read=8400\n",
        )
        .unwrap();
    let h_idx = compute_plan_topology_hash(&idx_plan);
    let h_seq = compute_plan_topology_hash(&seq_plan);
    println!("Topology hashes: IndexScan=0x{h_idx:016x}  SeqScan=0x{h_seq:016x}");

    for step in 0..40 {
        let ts = start + Duration::minutes(step * 5);
        let fv = extract_features_from_parts(
            6.2 + (step % 4) as f64 * 0.1,
            8.0,
            0.5,
            ts,
            Some(&idx_plan),
            model2.dominant_topology,
        );
        model2.step(&fv, cfg);
    }
    let normal_out = model2.step(
        &extract_features_from_parts(
            6.3,
            8.1,
            0.5,
            start + Duration::minutes(40 * 5),
            Some(&idx_plan),
            model2.dominant_topology,
        ),
        cfg,
    );
    let flip_out = model2.step(
        &extract_features_from_parts(
            94.5,
            120.0,
            8.0,
            start + Duration::minutes(41 * 5),
            Some(&seq_plan),
            model2.dominant_topology,
        ),
        cfg,
    );
    println!(
        "Before flip: score={:.3} z={:.2} plan_flipped={} top_feature={}",
        normal_out.score,
        normal_out.z_score,
        normal_out.plan_flipped,
        normal_out.top_feature.as_str()
    );
    println!(
        "After flip:  score={:.3} z={:.2} plan_flipped={} top_feature={}",
        flip_out.score,
        flip_out.z_score,
        flip_out.plan_flipped,
        flip_out.top_feature.as_str()
    );
}

fn bench_throughput(cfg: &DriftConfig) {
    let iters = 200_000u32;
    let fv = make_fv(
        10, 12.0, 18.0, 1.5, 400.0, 0.1, 0.98, 12.0, 0.0, 4.0, 0.05, 0.0, 0x1234,
    );

    let mut m_scalar = DriftModel::new(1);
    let t0 = Instant::now();
    let mut acc_s = 0.0_f32;
    for i in 0..iters {
        let mut v = fv;
        v.values[0] = 2.5 + ((i & 15) as f32) * 0.01;
        acc_s += step_scalar(&mut m_scalar, &v, cfg).score;
    }
    let dt_scalar = t0.elapsed();

    let mut m_simd = DriftModel::new(1);
    let t1 = Instant::now();
    let mut acc_v = 0.0_f32;
    for i in 0..iters {
        let mut v = fv;
        v.values[0] = 2.5 + ((i & 15) as f32) * 0.01;
        acc_v += step_simd(&mut m_simd, &v, cfg).score;
    }
    let dt_simd = t1.elapsed();

    std::hint::black_box((acc_s, acc_v));
    let ns_scalar = dt_scalar.as_nanos() as f64 / iters as f64;
    let ns_simd = dt_simd.as_nanos() as f64 / iters as f64;
    println!("\n======================================================================");
    println!("KERNEL THROUGHPUT ({iters} online score+backprop updates)");
    println!("======================================================================");
    println!(
        "Scalar oracle : {ns_scalar:7.1} ns/update  ({:.2} M updates/s)",
        1000.0 / ns_scalar
    );
    println!(
        "Fused SIMD    : {ns_simd:7.1} ns/update  ({:.2} M updates/s)",
        1000.0 / ns_simd
    );
    println!("Speedup       : {:.2}x", ns_scalar / ns_simd);
    println!(
        "Model footprint: {} bytes in RAM, {} bytes serialized",
        std::mem::size_of::<DriftModel>(),
        pg_plansight_core::ml::SERIALIZED_LEN
    );
}

fn main() {
    let cfg = DriftConfig::default();

    type ScenarioSpec = (
        &'static str,
        Vec<Sample>,
        bool,
        &'static [DriftFeature],
        u64,
    );
    let scenarios: Vec<ScenarioSpec> = vec![
        (
            "1. Diurnal Cycles (neg)",
            scenario_diurnal_cycles(),
            true,
            &[],
            11,
        ),
        (
            "2. Gradual Cache Eviction",
            scenario_gradual_cache_eviction(),
            false,
            &[DriftFeature::SharedHitRatio, DriftFeature::LogSharedRead],
            22,
        ),
        (
            "3. Visibility-Map Decay",
            scenario_visibility_map_decay(),
            false,
            &[DriftFeature::LogHeapFetches],
            33,
        ),
        (
            "4. Plan Flip (Idx->Seq)",
            scenario_plan_flip(),
            false,
            &[
                DriftFeature::PlanFlip,
                DriftFeature::SeqScanRatio,
                DriftFeature::LogPlanCost,
                DriftFeature::LogRowsRemovedRatio,
                DriftFeature::LogSharedRead,
            ],
            44,
        ),
        (
            "5. Transient Temp Spike",
            scenario_transient_spike(),
            false,
            &[
                DriftFeature::LogTempBlocks,
                DriftFeature::LogMeanMs,
                DriftFeature::LogP95Ms,
            ],
            55,
        ),
        (
            "6. Bimodal Tenants (neg)",
            scenario_bimodal_tenants(),
            true,
            &[],
            66,
        ),
        (
            "7. Cold-Start Noise (neg)",
            scenario_cold_start_noise(),
            true,
            &[],
            77,
        ),
    ];

    println!("======================================================================");
    println!("DRIFT & PRE-REGRESSION EVALUATION HARNESS (AE 14->8->14 vs Mod Z-Score)");
    println!("======================================================================");
    println!(
        "{:<26} | {:>6} {:>6} | {:>7} | {:>9} {:>9} | {:>7} {:>7} | {:>6}",
        "Scenario", "ML F1", "Z F1", "PR-AUC", "ML Lead", "Z Lead", "ML FAR", "Z FAR", "Attr%"
    );
    println!("{}", "-".repeat(106));

    for (name, samples, is_neg, expected, seed) in &scenarios {
        let r = evaluate_scenario(name, samples, *is_neg, expected, &cfg, *seed);
        let ml_f1_str = if r.is_negative_control {
            "  -   ".to_string()
        } else {
            format!("{:6.3}", f1(r.ml_tp, r.ml_fp, r.ml_fn))
        };
        let base_f1_str = if r.is_negative_control {
            "  -   ".to_string()
        } else {
            format!("{:6.3}", f1(r.base_tp, r.base_fp, r.base_fn))
        };
        let auc_str = if r.is_negative_control {
            "   -   ".to_string()
        } else {
            format!("{:7.3}", r.ml_pr_auc)
        };
        let ml_lead = r
            .ml_lead_min
            .map(|m| format!("{m:+}m"))
            .unwrap_or_else(|| "-".into());
        let base_lead = r
            .base_lead_min
            .map(|m| format!("{m:+}m"))
            .unwrap_or_else(|| "-".into());
        let attr = if r.ml_attr_total > 0 && !r.expected_features.is_empty() {
            format!(
                "{:5.1}%",
                100.0 * r.ml_attr_hits as f64 / r.ml_attr_total as f64
            )
        } else {
            "  -   ".to_string()
        };

        println!(
            "{:<26} | {} {} | {} | {:>9} {:>9} | {:>7.3} {:>7.3} | {}",
            r.name,
            ml_f1_str,
            base_f1_str,
            auc_str,
            ml_lead,
            base_lead,
            r.ml_far_per_day,
            r.base_far_per_day,
            attr
        );
        if !r.is_negative_control {
            println!("   └─ {}", r.notes);
        }
    }

    run_worked_examples(&cfg);
    bench_throughput(&cfg);
}
