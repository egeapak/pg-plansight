//! Safety, zero-allocation, codec, feature-extraction, and SIMD-vs-scalar differential
//! tests for [`pg_plansight_core::ml`].

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{TimeZone, Utc};
use pg_plansight_core::ml::{
    D_ACTIVE, D_PAD, DecodeError, DriftConfig, DriftFeature, DriftModel, DriftOutput,
    FeatureVector, SERIALIZED_LEN, compute_plan_topology_hash, extract_features_from_parts,
    step_scalar, step_simd,
};
use pg_plansight_core::plan_parser::PlanParser;

// ---------------------------------------------------------------------------
// Counting GlobalAlloc for zero-allocation hot-path verification
// ---------------------------------------------------------------------------

use std::cell::Cell;

struct CountingAlloc;

thread_local! {
    static TRACK_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
}
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn next_rand_f32(state: &mut u64) -> f32 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    ((z >> 40) as f32) * (1.0 / ((1u32 << 24) as f32))
}

#[test]
fn model_layout_and_size_invariants() {
    assert_eq!(std::mem::align_of::<DriftModel>(), 32);
    assert_eq!(std::mem::size_of::<DriftModel>(), 1344);
    assert_eq!(SERIALIZED_LEN, 1364);
}

#[test]
fn zero_allocations_on_hot_path() {
    let cfg = DriftConfig::default();
    let mut model = DriftModel::new(42);
    let mut buf = [0u8; SERIALIZED_LEN];

    let mut fv = FeatureVector {
        values: [0.0; D_PAD],
        mask: [0.0; D_PAD],
        topology_hash: 0xDEAD_BEEF,
    };
    for i in 0..D_ACTIVE {
        fv.values[i] = 0.5 + (i as f32) * 0.1;
        fv.mask[i] = 1.0;
    }

    // Prime OnceLock<Level> before tracking allocations.
    let _ = step_simd(&mut model, &fv, &cfg);

    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    TRACK_THIS_THREAD.with(|c| c.set(true));

    for step in 0..10_000u32 {
        fv.values[0] = 2.0 + ((step % 17) as f32) * 0.01;
        let out = step_simd(&mut model, &fv, &cfg);
        std::hint::black_box(out);
        model.encode(&mut buf);
        std::hint::black_box(&buf);
    }

    TRACK_THIS_THREAD.with(|c| c.set(false));
    assert_eq!(
        ALLOC_COUNT.load(Ordering::SeqCst),
        0,
        "step_simd + encode must perform zero heap allocations"
    );
    assert_eq!(ALLOC_BYTES.load(Ordering::SeqCst), 0);
}

#[test]
fn simd_matches_scalar_oracle_differentially() {
    let cfg = DriftConfig::default();
    let mut m_simd = DriftModel::new(0x1234_5678);
    let mut m_scalar = DriftModel::new(0x1234_5678);
    let mut rng = 0xCAFE_BABE_1337_0001u64;

    let mut max_score_diff = 0.0_f32;
    let mut max_err_diff = 0.0_f32;

    for step in 0..10_000u32 {
        let mut fv = FeatureVector {
            topology_hash: if step % 250 == 0 { 2 } else { 1 },
            ..Default::default()
        };
        for i in 0..D_ACTIVE {
            let u = next_rand_f32(&mut rng);
            // Exercise sparse masks and adversarial NaN/Inf/subnormal inputs.
            if step % 97 == 0 && i == 5 {
                fv.values[i] = f32::NAN;
                fv.mask[i] = 1.0;
            } else if step % 131 == 0 && i == 6 {
                fv.values[i] = f32::INFINITY;
                fv.mask[i] = 1.0;
            } else if step % 173 == 0 && i == 7 {
                fv.values[i] = f32::MIN_POSITIVE * 0.5; // subnormal
                fv.mask[i] = 1.0;
            } else if i < 12 {
                fv.values[i] = (u - 0.5) * 4.0;
                fv.mask[i] = if step % 19 == 0 && (i == 5 || i == 8) {
                    0.0
                } else {
                    1.0
                };
            } else {
                fv.values[i] = (u * 2.0) - 1.0;
                fv.mask[i] = 1.0;
            }
        }

        let o_simd = step_simd(&mut m_simd, &fv, &cfg);
        let o_scalar = step_scalar(&mut m_scalar, &fv, &cfg);

        assert!(o_simd.score.is_finite());
        assert!(o_simd.raw_error.is_finite());
        assert_eq!(o_simd.ready, o_scalar.ready);
        assert_eq!(o_simd.plan_flipped, o_scalar.plan_flipped);

        let sd = (o_simd.score - o_scalar.score).abs();
        let ed = (o_simd.raw_error - o_scalar.raw_error).abs();
        max_score_diff = max_score_diff.max(sd);
        max_err_diff = max_err_diff.max(ed);

        // Allow small accumulated FMA rounding over 10,000 online steps.
        assert!(
            sd < 5e-4,
            "step {step}: score diverged: simd={} scalar={} diff={sd}",
            o_simd.score,
            o_scalar.score
        );
        assert!(
            ed < 5e-4,
            "step {step}: raw_error diverged: simd={} scalar={} diff={ed}",
            o_simd.raw_error,
            o_scalar.raw_error
        );
    }

    // Also verify single-step tight equivalence (< 1e-6) from identical state.
    let mut a = m_simd.clone();
    let mut b = m_simd.clone();
    let mut fv = FeatureVector {
        values: [0.0; D_PAD],
        mask: [1.0; D_PAD],
        topology_hash: 1,
    };
    for (i, v) in fv.values.iter_mut().take(D_ACTIVE).enumerate() {
        *v = 1.25 - (i as f32) * 0.15;
    }
    let oa = step_simd(&mut a, &fv, &cfg);
    let ob = step_scalar(&mut b, &fv, &cfg);
    assert!(
        (oa.score - ob.score).abs() < 1e-6,
        "single-step score diff: {}",
        (oa.score - ob.score).abs()
    );
    assert!(
        (oa.raw_error - ob.raw_error).abs() < 1e-6,
        "single-step error diff: {}",
        (oa.raw_error - ob.raw_error).abs()
    );
    assert_eq!(oa.top_feature, ob.top_feature);
}

#[test]
fn codec_roundtrip_and_corruption_rejection() {
    let cfg = DriftConfig::default();
    let mut model = DriftModel::new(999);
    let mut fv = FeatureVector {
        values: [0.0; D_PAD],
        mask: [1.0; D_PAD],
        topology_hash: 0xABCD,
    };
    for (i, v) in fv.values.iter_mut().take(D_ACTIVE).enumerate() {
        *v = (i as f32) * 0.2;
    }
    for _ in 0..40 {
        model.step(&fv, &cfg);
    }

    let mut bytes = [0u8; SERIALIZED_LEN];
    model.encode(&mut bytes);
    let decoded = DriftModel::decode(&bytes).expect("valid blob must decode");
    assert_eq!(model, decoded);

    // Wrong length
    assert_eq!(
        DriftModel::decode(&bytes[..100]),
        Err(DecodeError::InvalidLength(100))
    );

    // Bad magic
    let mut bad_magic = bytes;
    bad_magic[0] = b'X';
    assert_eq!(DriftModel::decode(&bad_magic), Err(DecodeError::BadMagic));

    // Bit flip in payload triggers checksum mismatch
    let mut flipped = bytes;
    flipped[64] ^= 0x01;
    assert_eq!(
        DriftModel::decode(&flipped),
        Err(DecodeError::ChecksumMismatch)
    );

    // Non-finite weight with recomputed checksum is still rejected
    let mut nan_model = model.clone();
    nan_model.w1[0][0] = f32::NAN;
    let mut nan_bytes = [0u8; SERIALIZED_LEN];
    nan_model.encode(&mut nan_bytes);
    assert_eq!(
        DriftModel::decode(&nan_bytes),
        Err(DecodeError::NonFiniteWeight)
    );
}

#[test]
fn feature_extraction_from_real_explain_plans() {
    let index_only_plan = "\
Index Only Scan using orders_pkey on orders  (cost=0.43..12.45 rows=100 width=16) (actual time=0.02..0.45 rows=100 loops=1)
  Index Cond: (id > 10)
  Heap Fetches: 12
  Buffers: shared hit=98 read=2
";
    let seq_scan_plan = "\
Seq Scan on orders  (cost=0.00..25000.00 rows=100 width=16) (actual time=0.05..145.20 rows=100 loops=1)
  Filter: (id > 10)
  Rows Removed by Filter: 999900
  Buffers: shared hit=100 read=12000
";

    let parser = PlanParser::new().unwrap();
    let p1 = parser
        .parse_plan(index_only_plan)
        .expect("parse index-only plan");
    let p2 = parser
        .parse_plan(seq_scan_plan)
        .expect("parse seq-scan plan");
    let h1 = compute_plan_topology_hash(&p1);
    let h2 = compute_plan_topology_hash(&p2);
    assert_ne!(h1, 0);
    assert_ne!(h2, 0);
    assert_ne!(
        h1, h2,
        "different scan types must have distinct topology hashes"
    );

    let ts = Utc.with_ymd_and_hms(2026, 12, 12, 14, 30, 0).unwrap();
    let fv1 = extract_features_from_parts(0.45, 0.80, 0.05, ts, Some(&p1), h1);
    assert_eq!(fv1.mask[DriftFeature::SharedHitRatio as usize], 1.0);
    assert!((fv1.values[DriftFeature::SharedHitRatio as usize] - 0.98).abs() < 1e-3);
    assert_eq!(fv1.mask[DriftFeature::LogHeapFetches as usize], 1.0);
    assert!((fv1.values[DriftFeature::LogHeapFetches as usize] - 12.0_f32.ln_1p()).abs() < 1e-4);
    assert_eq!(fv1.values[DriftFeature::SeqScanRatio as usize], 0.0);
    assert_eq!(fv1.values[DriftFeature::PlanFlip as usize], 0.0);

    let fv2 = extract_features_from_parts(145.2, 180.0, 10.0, ts, Some(&p2), h1);
    assert_eq!(fv2.values[DriftFeature::SeqScanRatio as usize], 1.0);
    assert_eq!(fv2.values[DriftFeature::PlanFlip as usize], 1.0);
    assert!(fv2.values[DriftFeature::LogRowsRemovedRatio as usize] > 8.0);
}

#[test]
fn attribution_preserves_dominant_feature_under_z_saturation() {
    let cfg = DriftConfig::default();
    let mut model = DriftModel::new(44);
    let mut base = FeatureVector {
        values: [0.0; D_PAD],
        mask: [1.0; D_PAD],
        topology_hash: 0xAAA1,
    };
    base.mask[14] = 0.0;
    base.mask[15] = 0.0;

    // Warm up on a stable baseline.
    for t in 0..80u32 {
        let jitter = ((t % 5) as f32 - 2.0) * 0.02;
        base.values[DriftFeature::LogMeanMs as usize] = 2.2 + jitter;
        base.values[DriftFeature::LogP95Ms as usize] = 2.5 + jitter;
        base.values[DriftFeature::LogPlanCost as usize] = 5.2;
        base.values[DriftFeature::SharedHitRatio as usize] = 0.99;
        model.step(&base, &cfg);
    }

    // Inject a massive plan cost jump alongside smaller latency saturation:
    // both exceed Z_CLAMP=6.0, so attribution must still pick LogPlanCost.
    let mut flipped = base;
    flipped.topology_hash = 0xBBB2;
    flipped.values[DriftFeature::LogMeanMs as usize] = 2.6; // ~10 sigma
    flipped.values[DriftFeature::LogP95Ms as usize] = 2.9; // ~10 sigma
    flipped.values[DriftFeature::LogPlanCost as usize] = 10.0; // ~480 sigma
    let out = model.step(&flipped, &cfg);
    assert!(out.ready);
    assert!(out.score >= 0.75);
    assert!(out.plan_flipped);
    assert_eq!(out.top_feature, DriftFeature::LogPlanCost);
}

#[test]
fn transient_spike_recovers_crisply_on_first_healthy_step() {
    let cfg = DriftConfig::default();
    let mut model = DriftModel::new(505);
    let mut healthy = FeatureVector {
        values: [0.0; D_PAD],
        mask: [1.0; D_PAD],
        topology_hash: 0xEEE5,
    };
    healthy.mask[14] = 0.0;
    healthy.mask[15] = 0.0;

    for t in 0..100u32 {
        let jitter = ((t % 7) as f32 - 3.0) * 0.015;
        healthy.values[DriftFeature::LogMeanMs as usize] = 2.3 + jitter;
        healthy.values[DriftFeature::LogP95Ms as usize] = 2.6 + jitter;
        healthy.values[DriftFeature::SharedHitRatio as usize] = 0.98;
        model.step(&healthy, &cfg);
    }

    // 4-step severe temp-block + latency spike.
    let mut spike = healthy;
    spike.values[DriftFeature::LogMeanMs as usize] = 5.0;
    spike.values[DriftFeature::LogP95Ms as usize] = 5.3;
    spike.values[DriftFeature::LogTempBlocks as usize] = 8.3;
    for _ in 0..4 {
        let out = model.step(&spike, &cfg);
        assert!(out.score >= 0.95, "spike must alert cleanly");
        assert_eq!(out.top_feature, DriftFeature::LogTempBlocks);
    }

    // First step back at baseline must NOT false-alert from stale fast EWMA.
    healthy.values[DriftFeature::LogMeanMs as usize] = 2.3;
    healthy.values[DriftFeature::LogP95Ms as usize] = 2.6;
    let recovered = model.step(&healthy, &cfg);
    assert!(
        recovered.score < 0.5,
        "expected crisp recovery after transient spike, got score={}",
        recovered.score
    );
}

#[test]
fn sustained_level_shift_rebaselines_instead_of_freezing_forever() {
    let cfg = DriftConfig::default();
    let run = |stepper: fn(&mut DriftModel, &FeatureVector, &DriftConfig) -> DriftOutput| {
        let mut model = DriftModel::new(606);
        let mut fv = FeatureVector {
            values: [0.0; D_PAD],
            mask: [1.0; D_PAD],
            topology_hash: 0xAAA1,
        };
        fv.mask[14] = 0.0;
        fv.mask[15] = 0.0;
        let set = |fv: &mut FeatureVector, t: u32, base: f32| {
            let jitter = ((t % 7) as f32 - 3.0) * 0.015;
            fv.values[DriftFeature::LogMeanMs as usize] = base + jitter;
            fv.values[DriftFeature::LogP95Ms as usize] = base + 0.3 + jitter;
            fv.values[DriftFeature::SharedHitRatio as usize] = 0.98;
        };
        for t in 0..100u32 {
            set(&mut fv, t, 2.3);
            stepper(&mut model, &fv, &cfg);
        }

        // Permanent shift: the table grew and the query is now ~15x slower, with a new plan.
        fv.topology_hash = 0xBBB2;
        let mut first_shift_score = 0.0f32;
        let mut last = None;
        for t in 0..1_000u32 {
            set(&mut fv, t, 5.0);
            let out = stepper(&mut model, &fv, &cfg);
            if t == 0 {
                first_shift_score = out.score;
            }
            last = Some(out);
        }
        (first_shift_score, last.unwrap(), model)
    };

    for (name, stepper) in [
        (
            "simd",
            step_simd as fn(&mut DriftModel, &FeatureVector, &DriftConfig) -> DriftOutput,
        ),
        ("scalar", step_scalar),
    ] {
        let (first, last, model) = run(stepper);
        assert!(first >= 0.95, "{name}: shift must alert first, got {first}");
        assert!(
            last.score < 0.5,
            "{name}: a sustained shift must re-baseline, still scoring {}",
            last.score
        );
        assert!(
            !last.plan_flipped,
            "{name}: new plan must become the baseline"
        );
        assert_eq!(model.dominant_topology, 0xBBB2, "{name}");
        assert_eq!(model.frozen_streak, 0, "{name}");
    }
}

#[test]
fn off_to_on_log_buffers_toggle_does_not_lock_in_alert() {
    let cfg = DriftConfig::default();
    let mut m_simd = DriftModel::new(707);
    let mut m_scalar = DriftModel::new(707);

    // Warm up with log_buffers OFF (lanes 5..8 masked out).
    let mut no_buf = FeatureVector {
        values: [0.0; D_PAD],
        mask: [0.0; D_PAD],
        topology_hash: 0x1111,
    };
    no_buf.values[DriftFeature::LogMeanMs as usize] = 2.5;
    no_buf.mask[DriftFeature::LogMeanMs as usize] = 1.0;
    no_buf.values[DriftFeature::LogP95Ms as usize] = 2.9;
    no_buf.mask[DriftFeature::LogP95Ms as usize] = 1.0;
    no_buf.values[DriftFeature::LogPlanCost as usize] = 6.0;
    no_buf.mask[DriftFeature::LogPlanCost as usize] = 1.0;
    no_buf.values[DriftFeature::DiurnalSin as usize] = 0.5;
    no_buf.mask[DriftFeature::DiurnalSin as usize] = 1.0;
    no_buf.values[DriftFeature::DiurnalCos as usize] = 0.866;
    no_buf.mask[DriftFeature::DiurnalCos as usize] = 1.0;

    for t in 0..80u32 {
        let jitter = ((t % 5) as f32 - 2.0) * 0.01;
        no_buf.values[DriftFeature::LogMeanMs as usize] = 2.5 + jitter;
        no_buf.values[DriftFeature::LogP95Ms as usize] = 2.9 + jitter;
        let _ = step_simd(&mut m_simd, &no_buf, &cfg);
        let _ = step_scalar(&mut m_scalar, &no_buf, &cfg);
    }

    // Toggle log_buffers ON with realistic non-zero values far from 0.0.
    let mut with_buf = no_buf;
    with_buf.values[DriftFeature::SharedHitRatio as usize] = 0.99;
    with_buf.mask[DriftFeature::SharedHitRatio as usize] = 1.0;
    with_buf.values[DriftFeature::LogSharedRead as usize] = 8.5;
    with_buf.mask[DriftFeature::LogSharedRead as usize] = 1.0;
    with_buf.values[DriftFeature::LogTempBlocks as usize] = 3.0;
    with_buf.mask[DriftFeature::LogTempBlocks as usize] = 1.0;

    for step in 0..10u32 {
        let os = step_simd(&mut m_simd, &with_buf, &cfg);
        let oc = step_scalar(&mut m_scalar, &with_buf, &cfg);
        assert!(os.ready);
        assert!(
            os.score < 0.5,
            "step {step}: OFF->ON buffer toggle must not lock in alert, got score={}",
            os.score
        );
        assert!((os.score - oc.score).abs() < 1e-4);
    }
    assert_ne!(
        m_simd.seen_mask & (1 << DriftFeature::SharedHitRatio as u16),
        0
    );
    assert_ne!(
        m_simd.seen_mask & (1 << DriftFeature::LogSharedRead as u16),
        0
    );
    assert_ne!(
        m_simd.seen_mask & (1 << DriftFeature::LogTempBlocks as u16),
        0
    );
}

#[test]
fn all_masked_input_returns_neutral_without_mutating_model() {
    let cfg = DriftConfig::default();
    let mut model = DriftModel::new(808);
    let mut fv = FeatureVector {
        values: [0.0; D_PAD],
        mask: [0.0; D_PAD],
        topology_hash: 0x2222,
    };
    fv.values[DriftFeature::LogMeanMs as usize] = 1.5;
    fv.mask[DriftFeature::LogMeanMs as usize] = 1.0;

    for _ in 0..40 {
        model.step(&fv, &cfg);
    }

    let snapshot = model.clone();
    let empty = FeatureVector::default();
    let out_simd = step_simd(&mut model, &empty, &cfg);
    assert_eq!(out_simd.score, 0.0);
    assert!(out_simd.ready);
    assert_eq!(
        model, snapshot,
        "all-masked SIMD step must not mutate model"
    );

    // Also test diurnal-only (0 performance lanes observed).
    let mut diurnal_only = FeatureVector::default();
    diurnal_only.values[DriftFeature::DiurnalSin as usize] = 0.5;
    diurnal_only.mask[DriftFeature::DiurnalSin as usize] = 1.0;
    let out_scalar = step_scalar(&mut model, &diurnal_only, &cfg);
    assert_eq!(out_scalar.score, 0.0);
    assert!(out_scalar.ready);
    assert_eq!(
        model, snapshot,
        "diurnal-only scalar step must not mutate model"
    );
}

#[test]
fn nan_durations_and_costs_are_masked_out() {
    let parser = PlanParser::new().unwrap();
    let mut plan = parser
        .parse_plan("Seq Scan on t  (cost=0.00..10.00 rows=10 width=4)")
        .expect("parse simple plan");
    plan.root.cost.max_total_cost = f64::NAN;

    let ts = Utc.with_ymd_and_hms(2026, 12, 12, 12, 0, 0).unwrap();
    let fv = extract_features_from_parts(f64::NAN, f64::INFINITY, f64::NAN, ts, Some(&plan), 0);

    assert_eq!(fv.mask[DriftFeature::LogMeanMs as usize], 0.0);
    assert_eq!(fv.mask[DriftFeature::LogP95Ms as usize], 0.0);
    assert_eq!(fv.mask[DriftFeature::LatencyCv as usize], 0.0);
    assert_eq!(fv.mask[DriftFeature::LogPlanCost as usize], 0.0);
    for v in fv.values {
        assert!(v.is_finite(), "extracted feature value must be finite");
    }
}

#[test]
fn looped_rows_removed_by_filter_is_scaled_by_loops() {
    let plan_text = "\
Seq Scan on items  (cost=0.00..500.00 rows=10 width=16) (actual time=0.01..0.50 rows=10 loops=50)
  Filter: (status = 'active')
  Rows Removed by Filter: 100
";
    let parser = PlanParser::new().unwrap();
    let plan = parser.parse_plan(plan_text).expect("parse looped plan");
    let ts = Utc.with_ymd_and_hms(2026, 12, 12, 12, 0, 0).unwrap();
    let fv = extract_features_from_parts(25.0, 30.0, 2.0, ts, Some(&plan), 0);

    // Total rows removed = 100 * 50 = 5000; total actual rows = 10 * 50 = 500; ratio = 10.0.
    let expected = 10.0_f32.ln_1p();
    let actual = fv.values[DriftFeature::LogRowsRemovedRatio as usize];
    assert!(
        (actual - expected).abs() < 1e-4,
        "expected looped LogRowsRemovedRatio {expected}, got {actual}"
    );
}

#[test]
fn codec_rejects_negative_variance_and_zeroes_padding_lanes() {
    let model = DriftModel::new(909);

    // Negative var_slow must be rejected.
    let mut neg_var = model.clone();
    neg_var.var_slow[0] = -0.05;
    let mut buf = [0u8; SERIALIZED_LEN];
    neg_var.encode(&mut buf);
    assert_eq!(DriftModel::decode(&buf), Err(DecodeError::InvalidStatistic));

    // Negative err_var must be rejected.
    let mut neg_err_var = model.clone();
    neg_err_var.err_var = -1.0;
    neg_err_var.encode(&mut buf);
    assert_eq!(DriftModel::decode(&buf), Err(DecodeError::InvalidStatistic));

    // Non-zero padding lanes 14..16 are forced to 0.0 on decode.
    let mut dirty_pad = model.clone();
    dirty_pad.w1[0][14] = 42.0;
    dirty_pad.w2[0][15] = -7.0;
    dirty_pad.b2[14] = 3.5;
    dirty_pad.mean_slow[15] = 9.0;
    dirty_pad.var_slow[14] = 2.0;
    dirty_pad.mean_fast[15] = 1.0;
    dirty_pad.encode(&mut buf);
    let decoded = DriftModel::decode(&buf).expect("dirty padding lanes should decode and zero");
    assert_eq!(decoded.w1[0][14], 0.0);
    assert_eq!(decoded.w2[0][15], 0.0);
    assert_eq!(decoded.b2[14], 0.0);
    assert_eq!(decoded.mean_slow[15], 0.0);
    assert_eq!(decoded.var_slow[14], 0.0);
    assert_eq!(decoded.mean_fast[15], 0.0);
}

#[test]
fn topology_hash_covers_table_and_index_names() {
    let hash = |line: &str| {
        let plan = format!("{line}  (cost=0.43..12.45 rows=100 width=16)\n");
        compute_plan_topology_hash(&PlanParser::new().unwrap().parse_plan(&plan).unwrap())
    };
    let base = hash("Index Scan using orders_date_idx on orders");
    assert_eq!(base, hash("Index Scan using orders_date_idx on orders o"));
    assert_eq!(
        base,
        hash("Index Scan using orders_date_idx on public.orders")
    );
    for other in [
        "Index Scan using orders_customer_idx on orders",
        "Index Scan using orders_date_idx on orders_old",
        "Index Scan using orders on orders_date_idx",
    ] {
        assert_ne!(base, hash(other), "{other}");
    }
    assert_ne!(hash("Seq Scan on orders"), hash("Seq Scan on customers"));
    assert_ne!(
        hash("Bitmap Index Scan on orders_date_idx"),
        hash("Bitmap Index Scan on orders_customer_idx")
    );
}

/// Models of 0.3.0 and older hold a topology hash without names. They must not report a
/// plan flip only because the program was upgraded.
#[test]
fn a_version_1_model_keeps_its_training_and_learns_the_plan_again() {
    let cfg = DriftConfig::default();
    let mut fv = FeatureVector {
        values: [0.5; D_PAD],
        mask: [1.0; D_PAD],
        topology_hash: 0xAAA1,
    };
    let mut model = DriftModel::new(7);
    for _ in 0..50 {
        model.step(&fv, &cfg);
    }
    let mut blob = [0u8; SERIALIZED_LEN];
    model.encode(&mut blob);

    let current = DriftModel::decode(&blob).unwrap();
    assert_eq!(current.dominant_topology, 0xAAA1);
    assert!(current.topology_votes > 1);

    blob[4..6].copy_from_slice(&1u16.to_le_bytes());
    let checksum = xxhash_rust::xxh3::xxh3_64(&blob[..1352]);
    blob[1352..1360].copy_from_slice(&checksum.to_le_bytes());
    let mut old = DriftModel::decode(&blob).unwrap();
    assert_eq!((old.dominant_topology, old.topology_votes), (0, 0));
    assert_eq!(old.n_updates, model.n_updates);
    assert_eq!(old.w1, model.w1);

    fv.topology_hash = 0xBBB2;
    assert!(!old.step(&fv, &cfg).plan_flipped);
    assert_eq!(old.dominant_topology, 0xBBB2);
    fv.topology_hash = 0xCCC3;
    assert!(old.step(&fv, &cfg).plan_flipped);
}
