//! Safety, zero-allocation, SIMD-vs-scalar differential, codec, and end-to-end
//! ranking tests for [`pg_plansight_core::analysis::ranker`].

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use pg_plansight_core::analysis::engine::AnalysisEngine;
use pg_plansight_core::analysis::ranker::{
    BLOCK_BYTE_SIZE, FEATURE_SCHEMA_HASH, FeatureExtractor, NUM_FEATURES, NUM_LEAVES,
    ObliviousGbdtModel, ObliviousTreeBlock8, RankerCodecError, RankerFeature, RankerMode,
    TREE_DEPTH, TREES_PER_BLOCK, eval_simd, heuristic_score, score_and_rank_reports,
    score_and_rank_reports_with_model,
};
use pg_plansight_core::analysis::{
    AnalysisContext, AnalysisReport, Analyzer, Finding, FindingType, NodePath, Severity,
    WorkloadImpactContext,
};
use pg_plansight_core::{
    JoinType, NodeType, ParsedPlan, PlanActuals, PlanCost, PlanNode, ScanType, TableReference,
    UtilityType,
};

// ---------------------------------------------------------------------------
// Counting GlobalAlloc for zero-allocation hot-path verification
// ---------------------------------------------------------------------------

struct CountingAlloc;

thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
    static ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.try_with(Cell::get).unwrap_or(false) {
            let _ = ALLOC_COUNT.try_with(|c| c.set(c.get() + 1));
            let _ = ALLOC_BYTES.try_with(|c| c.set(c.get() + layout.size()));
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn next_f32_unit(state: &mut u64) -> f32 {
    ((next_u64(state) >> 40) as f32) * (1.0 / ((1u32 << 24) as f32))
}

fn make_deterministic_model(num_blocks: usize, seed: u64) -> ObliviousGbdtModel {
    let mut rng = seed;
    let mut blocks = Vec::with_capacity(num_blocks);
    for _ in 0..num_blocks {
        let mut block = ObliviousTreeBlock8::default();
        for d in 0..TREE_DEPTH {
            for lane in 0..TREES_PER_BLOCK {
                block.feat_idx[d][lane] = (next_u64(&mut rng) % (NUM_FEATURES as u64)) as u8;
                block.thresholds[d][lane] = (next_f32_unit(&mut rng) - 0.5) * 8.0;
            }
        }
        for leaf in 0..NUM_LEAVES {
            for lane in 0..TREES_PER_BLOCK {
                block.leaf_values[leaf][lane] = (next_f32_unit(&mut rng) - 0.5) * 0.25;
            }
        }
        blocks.push(block);
    }
    ObliviousGbdtModel::new(0.125, blocks)
}

fn make_two_leaf_plan() -> ParsedPlan {
    // Root Hash Join (total time 1000ms)
    //  ├── [0] Seq Scan on big_orders (900ms self time = 90%)
    //  └── [1] Index Scan on small_users (20ms self time = 2%)
    let mut seq_scan = PlanNode::new(
        NodeType::Scan(ScanType::SeqScan {
            table: TableReference {
                schema: Some("public".to_string()),
                name: "big_orders".to_string(),
                alias: None,
            },
        }),
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: 0.0,
            max_total_cost: 90_000.0,
            estimated_rows: 500_000,
            estimated_width: 64,
        },
        "Seq Scan on big_orders".to_string(),
    );
    seq_scan.set_actuals(PlanActuals {
        actual_time_ms: Some(900.0),
        actual_rows: Some(500_000),
        actual_loops: Some(1),
    });
    seq_scan.set_property(
        "Buffers".to_string(),
        "shared hit=1200 read=48800".to_string(),
    );

    let mut idx_scan = PlanNode::new(
        NodeType::Scan(ScanType::IndexScan {
            table: TableReference {
                schema: Some("public".to_string()),
                name: "small_users".to_string(),
                alias: None,
            },
            index: None,
            backward: false,
            only: false,
        }),
        PlanCost {
            startup_cost: 0.42,
            min_total_cost: 0.42,
            max_total_cost: 2_000.0,
            estimated_rows: 500,
            estimated_width: 32,
        },
        "Index Scan on small_users".to_string(),
    );
    idx_scan.set_actuals(PlanActuals {
        actual_time_ms: Some(20.0),
        actual_rows: Some(500),
        actual_loops: Some(1),
    });

    let mut root = PlanNode::new(
        NodeType::Join(JoinType::HashJoin {
            hash_condition: Some("(big_orders.user_id = small_users.id)".to_string()),
            hash_buckets: Some(1024),
        }),
        PlanCost {
            startup_cost: 2_000.0,
            min_total_cost: 2_000.0,
            max_total_cost: 100_000.0,
            estimated_rows: 500_000,
            estimated_width: 96,
        },
        "Hash Join".to_string(),
    );
    root.set_actuals(PlanActuals {
        actual_time_ms: Some(1000.0),
        actual_rows: Some(500_000),
        actual_loops: Some(1),
    });
    root.add_child(seq_scan);
    root.add_child(idx_scan);

    let mut plan = ParsedPlan::new(root);
    plan.execution_time_ms = Some(1000.0);
    plan
}

#[test]
fn oblivious_block_layout_invariants() {
    assert_eq!(std::mem::size_of::<ObliviousTreeBlock8>(), BLOCK_BYTE_SIZE);
    assert_eq!(std::mem::size_of::<ObliviousTreeBlock8>(), 2304);
    assert_eq!(std::mem::align_of::<ObliviousTreeBlock8>(), 32);

    let model = make_deterministic_model(16, 42);
    assert_eq!(model.num_trees(), 128);
    assert_eq!(model.blocks_byte_size(), 36_864);
}

#[test]
fn zero_allocations_on_hot_path() {
    let model = make_deterministic_model(16, 0xA110_C001);
    let plan = make_two_leaf_plan();
    let context = AnalysisContext::new().with_workload_context(WorkloadImpactContext {
        execution_count: 500,
        mean_duration_ms: 950.0,
        p95_duration_ms: 1400.0,
        total_time_share: 0.35,
    });
    let extractor = FeatureExtractor::new(&plan, &context);
    let finding = Finding::new(
        FindingType::MissingIndex,
        Severity::Medium,
        "Missing index on big_orders".to_string(),
        "Full scan over 500k rows".to_string(),
        "CREATE INDEX ...".to_string(),
    )
    .with_node(NodePath::root().child_of(0, "Seq Scan on big_orders".to_string()))
    .with_evidence("rows_removed", 450_000.0)
    .with_evidence("selectivity", 0.1);

    // Prime OnceLock<Level> before enabling allocation tracking.
    let fv0 = extractor.extract(&finding);
    let _ = eval_simd(&model, &fv0);
    let _ = heuristic_score(&fv0);

    ALLOC_COUNT.with(|c| c.set(0));
    ALLOC_BYTES.with(|c| c.set(0));
    TRACKING.with(|c| c.set(true));

    for i in 0..5_000u32 {
        let mut fv = extractor.extract(&finding);
        fv[6] = ((i % 100) as f32) * 0.01;
        let s_gbdt = eval_simd(&model, &fv);
        let s_heur = heuristic_score(&fv);
        std::hint::black_box((s_gbdt, s_heur));
    }

    TRACKING.with(|c| c.set(false));
    assert_eq!(
        ALLOC_COUNT.with(Cell::get),
        0,
        "FeatureExtractor::extract + eval_simd + heuristic_score must perform zero heap allocations"
    );
    assert_eq!(ALLOC_BYTES.with(Cell::get), 0);
}

#[test]
fn simd_matches_scalar_oracle_differentially() {
    let model = make_deterministic_model(16, 0x51AD_5CA1);
    let mut rng = 0xDEAD_BEEF_CAFE_0001u64;
    let mut max_diff = 0.0_f32;

    for step in 0..10_000u32 {
        let mut fv = [0.0_f32; NUM_FEATURES];
        for (i, slot) in fv.iter_mut().enumerate() {
            let u = next_f32_unit(&mut rng);
            *slot = match (step as usize + i) % 101 {
                0 => f32::NAN,
                1 => f32::INFINITY,
                2 => f32::NEG_INFINITY,
                3 => f32::MIN_POSITIVE * 0.5,  // positive subnormal
                4 => -f32::MIN_POSITIVE * 0.5, // negative subnormal
                5 => 0.0,
                6 => -0.0,
                _ => (u - 0.5) * 16.0,
            };
        }

        let s_simd = eval_simd(&model, &fv);
        let s_scalar = model.eval_scalar(&fv);

        assert!(
            s_simd.is_finite(),
            "step {step}: eval_simd produced non-finite {s_simd}"
        );
        assert!(
            s_scalar.is_finite(),
            "step {step}: eval_scalar produced non-finite {s_scalar}"
        );

        let diff = (s_simd - s_scalar).abs();
        max_diff = max_diff.max(diff);
        assert!(
            diff < 1e-5,
            "step {step}: simd={s_simd} scalar={s_scalar} diff={diff} exceeded 1e-5"
        );
    }

    eprintln!("ranker SIMD vs scalar max abs diff over 10,000 vectors: {max_diff:.3e}");
}

#[test]
fn pgrk_binary_codec_roundtrip_and_rejection() {
    let model = make_deterministic_model(4, 0xB1A5_7001);
    let encoded = model.encode();
    let decoded = ObliviousGbdtModel::decode(&encoded).expect("valid PGRK blob must decode");
    assert_eq!(model, decoded);

    // 1. Corrupt a payload byte -> ChecksumMismatch
    let mut corrupted = encoded.clone();
    let mid = corrupted.len() / 2;
    corrupted[mid] ^= 0xFF;
    assert_eq!(
        ObliviousGbdtModel::decode(&corrupted),
        Err(RankerCodecError::ChecksumMismatch)
    );

    // 2. Bad magic
    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert_eq!(
        ObliviousGbdtModel::decode(&bad_magic),
        Err(RankerCodecError::BadMagic)
    );

    // 3. Truncated buffer
    assert_eq!(
        ObliviousGbdtModel::decode(&encoded[..10]),
        Err(RankerCodecError::Truncated)
    );

    // 4. Schema hash mismatch (re-checksummed via encode)
    let mut wrong_schema_model = model.clone();
    wrong_schema_model.feature_schema_hash = FEATURE_SCHEMA_HASH ^ 0x1;
    let wrong_schema_bytes = wrong_schema_model.encode();
    assert_eq!(
        ObliviousGbdtModel::decode(&wrong_schema_bytes),
        Err(RankerCodecError::SchemaHashMismatch {
            expected: FEATURE_SCHEMA_HASH,
            actual: FEATURE_SCHEMA_HASH ^ 0x1,
        })
    );

    // 5. Invalid feature index (>= 32) with valid checksum -> InvalidFeatureIndex
    let mut bad_feat_model = model.clone();
    bad_feat_model.blocks[1].feat_idx[3][5] = 32;
    let bad_feat_bytes = bad_feat_model.encode();
    assert_eq!(
        ObliviousGbdtModel::decode(&bad_feat_bytes),
        Err(RankerCodecError::InvalidFeatureIndex {
            block: 1,
            depth: 3,
            lane: 5,
            index: 32,
        })
    );

    // 6. Non-finite weight with valid checksum -> NonFiniteWeight
    let mut nan_model = model.clone();
    nan_model.blocks[0].leaf_values[12][2] = f32::NAN;
    let nan_bytes = nan_model.encode();
    assert_eq!(
        ObliviousGbdtModel::decode(&nan_bytes),
        Err(RankerCodecError::NonFiniteWeight)
    );
}

#[test]
fn high_impact_seqscan_missing_index_outranks_low_impact_high_severity_leaf() {
    struct SyntheticCompetingAnalyzer;

    impl Analyzer for SyntheticCompetingAnalyzer {
        fn analyze(&self, _plan: &ParsedPlan, _context: &AnalysisContext) -> AnalysisReport {
            let low_impact_high_sev = Finding::new(
                FindingType::ExpensiveOperation,
                Severity::High,
                "High severity finding on 2%-time leaf".to_string(),
                "Minor leaf node".to_string(),
                "Low payoff tweak".to_string(),
            )
            .with_node(NodePath::root().child_of(1, "Index Scan on small_users".to_string()));

            let high_impact_med_sev = Finding::new(
                FindingType::MissingIndex,
                Severity::Medium,
                "MissingIndex on 90%-time SeqScan".to_string(),
                "Dominant sequential scan".to_string(),
                "CREATE INDEX ON big_orders(user_id)".to_string(),
            )
            .with_node(NodePath::root().child_of(0, "Seq Scan on big_orders".to_string()));

            AnalysisReport::new("SyntheticCompeting".to_string())
                .add_finding(low_impact_high_sev)
                .add_finding(high_impact_med_sev)
        }

        fn name(&self) -> &'static str {
            "SyntheticCompeting"
        }

        fn description(&self) -> &'static str {
            "Emits competing low-impact High and high-impact Medium findings"
        }
    }

    let plan = make_two_leaf_plan();
    let context = AnalysisContext::new();

    let mut engine = AnalysisEngine::new();
    engine.add_analyzer(SyntheticCompetingAnalyzer);
    let result = engine.analyze(&plan, &context);

    let ranked = result.combined_result.ranked_findings();
    assert_eq!(ranked.len(), 2);

    // The 90%-time MissingIndex (Medium) MUST outrank the 2%-time High finding.
    assert_eq!(ranked[0].finding_type, FindingType::MissingIndex);
    assert_eq!(ranked[0].impact_rank, Some(1));
    assert_eq!(ranked[1].finding_type, FindingType::ExpensiveOperation);
    assert_eq!(ranked[1].impact_rank, Some(2));
    assert!(
        ranked[0].impact_score.unwrap() > ranked[1].impact_score.unwrap() * 5.0,
        "expected 90%-time MissingIndex score ({:?}) to strongly exceed 2%-time High finding ({:?})",
        ranked[0].impact_score,
        ranked[1].impact_score
    );

    // summary.top_issues must reflect the same ranking.
    assert_eq!(
        result.combined_result.summary.top_issues[0].finding_type,
        FindingType::MissingIndex
    );

    // Direct score_and_rank_reports in SeverityOnly mode preserves legacy severity ordering.
    let mut sev_reports = result.combined_result.reports.clone();
    score_and_rank_reports(&plan, &context, &mut sev_reports, RankerMode::SeverityOnly);
    let sev_combined = pg_plansight_core::analysis::CombinedAnalysisResult::new(sev_reports);
    assert_eq!(
        sev_combined.ranked_findings()[0].finding_type,
        FindingType::ExpensiveOperation
    );
}

#[test]
fn nested_loop_only_amplifies_inner_child_not_outer_child() {
    let mut outer = PlanNode::new(
        NodeType::Scan(ScanType::SeqScan {
            table: TableReference {
                schema: None,
                name: "outer_tbl".to_string(),
                alias: None,
            },
        }),
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: 0.0,
            max_total_cost: 100.0,
            estimated_rows: 10_000,
            estimated_width: 16,
        },
        "Seq Scan on outer_tbl".to_string(),
    );
    outer.set_actuals(PlanActuals {
        actual_time_ms: Some(10.0),
        actual_rows: Some(10_000),
        actual_loops: Some(1),
    });

    let mut inner = PlanNode::new(
        NodeType::Scan(ScanType::IndexScan {
            table: TableReference {
                schema: None,
                name: "inner_tbl".to_string(),
                alias: None,
            },
            index: None,
            backward: false,
            only: false,
        }),
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: 0.0,
            max_total_cost: 500.0,
            estimated_rows: 1,
            estimated_width: 16,
        },
        "Index Scan on inner_tbl".to_string(),
    );
    inner.set_actuals(PlanActuals {
        actual_time_ms: Some(0.05),
        actual_rows: Some(1),
        actual_loops: Some(10_000),
    });

    let mut nl = PlanNode::new(
        NodeType::Join(JoinType::NestedLoop {
            inner_unique: false,
        }),
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: 0.0,
            max_total_cost: 1000.0,
            estimated_rows: 10_000,
            estimated_width: 32,
        },
        "Nested Loop".to_string(),
    );
    nl.set_actuals(PlanActuals {
        actual_time_ms: Some(520.0),
        actual_rows: Some(10_000),
        actual_loops: Some(1),
    });
    nl.add_child(outer);
    nl.add_child(inner);

    let plan = ParsedPlan::new(nl);
    let ctx = AnalysisContext::new();
    let extractor = FeatureExtractor::new(&plan, &ctx);

    let outer_finding = Finding::new(
        FindingType::LargeSequentialScan,
        Severity::Medium,
        "Outer scan".to_string(),
        String::new(),
        String::new(),
    )
    .with_node(NodePath::root().child_of(0, "outer".to_string()));
    let inner_finding = Finding::new(
        FindingType::PoorIndexSelectivity,
        Severity::Medium,
        "Inner scan".to_string(),
        String::new(),
        String::new(),
    )
    .with_node(NodePath::root().child_of(1, "inner".to_string()));

    let fv_outer = extractor.extract(&outer_finding);
    let fv_inner = extractor.extract(&inner_finding);

    assert_eq!(fv_outer[RankerFeature::UnderNestedLoop as usize], 0.0);
    assert_eq!(
        fv_outer[RankerFeature::NestedLoopAncestorLoopsLog as usize],
        0.0
    );
    assert_eq!(fv_inner[RankerFeature::UnderNestedLoop as usize], 1.0);
    assert!(
        fv_inner[RankerFeature::NestedLoopAncestorLoopsLog as usize] > 8.0,
        "expected inner child to see ~ln(10001), got {}",
        fv_inner[RankerFeature::NestedLoopAncestorLoopsLog as usize]
    );
}

#[test]
fn actual_loops_zero_yields_zero_time_and_rows() {
    let mut plan = make_two_leaf_plan();
    // Mark child[1] as never executed (loops = Some(0)).
    plan.root.children[1].set_actuals(PlanActuals {
        actual_time_ms: Some(20.0),
        actual_rows: Some(500),
        actual_loops: Some(0),
    });

    let ctx = AnalysisContext::new();
    let extractor = FeatureExtractor::new(&plan, &ctx);
    let finding = Finding::new(
        FindingType::ExpensiveOperation,
        Severity::Low,
        "Never executed".to_string(),
        String::new(),
        String::new(),
    )
    .with_node(NodePath::root().child_of(1, "never_exec".to_string()));

    let fv = extractor.extract(&finding);
    assert_eq!(fv[RankerFeature::LogActualLoops as usize], 0.0);
    assert_eq!(fv[RankerFeature::LogActualRows as usize], 0.0);
    assert_eq!(fv[RankerFeature::NodeSelfTimeShare as usize], 0.0);
    assert_eq!(fv[RankerFeature::NodeInclusiveTimeShare as usize], 0.0);
}

#[test]
fn non_finite_and_overflowing_costs_never_leak_nan_or_inf() {
    let mut plan = make_two_leaf_plan();
    plan.root.cost.max_total_cost = f64::INFINITY;
    plan.root.children[0].cost.max_total_cost = f64::NAN;
    plan.root.children[0].set_actuals(PlanActuals {
        actual_time_ms: Some(1e308),
        actual_rows: Some(100),
        actual_loops: Some(100),
    });

    let ctx = AnalysisContext::new().with_workload_context(WorkloadImpactContext {
        execution_count: 10,
        mean_duration_ms: 1e308,
        p95_duration_ms: f64::INFINITY,
        total_time_share: f64::NAN,
    });
    let extractor = FeatureExtractor::new(&plan, &ctx);
    let finding = Finding::new(
        FindingType::MemorySpill,
        Severity::High,
        "Overflow test".to_string(),
        String::new(),
        String::new(),
    )
    .with_node(NodePath::root().child_of(0, "bad_node".to_string()))
    .with_evidence("rows_removed", 1e308)
    .with_evidence("temp_blocks", 1e308)
    .with_evidence("temp_mb", f64::INFINITY)
    .with_evidence("selectivity", f64::NAN);

    let fv = extractor.extract(&finding);
    for (idx, v) in fv.iter().enumerate() {
        assert!(
            v.is_finite(),
            "feature index {idx} leaked non-finite value {v}"
        );
    }
    assert!(heuristic_score(&fv).is_finite());
}

#[test]
fn cost_only_plan_sets_has_actuals_to_zero_even_with_query_duration() {
    let root = PlanNode::new(
        NodeType::Scan(ScanType::SeqScan {
            table: TableReference {
                schema: None,
                name: "cost_only_tbl".to_string(),
                alias: None,
            },
        }),
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: 0.0,
            max_total_cost: 5_000.0,
            estimated_rows: 10_000,
            estimated_width: 32,
        },
        "Seq Scan on cost_only_tbl".to_string(),
    );
    let plan = ParsedPlan::new(root);
    let ctx = AnalysisContext::new().with_query_duration(250.0);
    let extractor = FeatureExtractor::new(&plan, &ctx);

    let finding = Finding::new(
        FindingType::LargeSequentialScan,
        Severity::Medium,
        "Cost only".to_string(),
        String::new(),
        String::new(),
    )
    .with_node(NodePath::root());

    let fv = extractor.extract(&finding);
    assert_eq!(fv[RankerFeature::HasActuals as usize], 0.0);
}

#[test]
fn multi_node_finding_selects_highest_self_time_valid_node() {
    let plan = make_two_leaf_plan();
    let ctx = AnalysisContext::new();
    let extractor = FeatureExtractor::new(&plan, &ctx);

    // Put an invalid path first, then the 2%-time child[1], then the 90%-time child[0].
    let finding = Finding::new(
        FindingType::MissingIndex,
        Severity::Medium,
        "Multi-node finding".to_string(),
        String::new(),
        String::new(),
    )
    .with_node(NodePath::root().child_of(99, "invalid".to_string()))
    .with_node(NodePath::root().child_of(1, "small_users (20ms)".to_string()))
    .with_node(NodePath::root().child_of(0, "big_orders (900ms)".to_string()));

    let fv = extractor.extract(&finding);
    assert_eq!(fv[RankerFeature::HasNode as usize], 1.0);
    assert!(
        (fv[RankerFeature::NodeSelfTimeShare as usize] - 0.90).abs() < 1e-3,
        "expected multi-node finding to select 90%-time child[0], got share={}",
        fv[RankerFeature::NodeSelfTimeShare as usize]
    );
}

#[test]
fn gbdt_schema_mismatch_falls_back_to_heuristic_and_validate_catches_errors() {
    let plan = make_two_leaf_plan();
    let ctx = AnalysisContext::new();
    let mut bad_model = make_deterministic_model(2, 0x1234);
    assert!(bad_model.validate().is_ok());

    bad_model.feature_schema_hash ^= 0xFF;
    assert!(matches!(
        bad_model.validate(),
        Err(RankerCodecError::SchemaHashMismatch { .. })
    ));

    let finding = Finding::new(
        FindingType::MissingIndex,
        Severity::Medium,
        "Test".to_string(),
        String::new(),
        String::new(),
    )
    .with_node(NodePath::root().child_of(0, "big_orders".to_string()));

    let mut r_bad = vec![AnalysisReport::new("T".to_string()).add_finding(finding.clone())];
    let mut r_heur = vec![AnalysisReport::new("T".to_string()).add_finding(finding)];

    score_and_rank_reports_with_model(&plan, &ctx, &mut r_bad, RankerMode::Auto, Some(&bad_model));
    score_and_rank_reports(&plan, &ctx, &mut r_heur, RankerMode::Heuristic);

    assert_eq!(
        r_bad[0].findings[0].impact_score,
        r_heur[0].findings[0].impact_score
    );
}

#[test]
fn sort_space_used_temp_evidence_and_gather_worker_scaling() {
    // Gather Merge (total 100ms, 3 workers launched -> 4 participants)
    //  └── Sort (320ms inclusive, Sort Space Used: 64MB)
    // Scaled child time = 320 / (3 + 1) = 80ms -> Gather Merge self time = 20ms (20%).
    let mut sort = PlanNode::new(
        NodeType::Utility(UtilityType::Sort {
            sort_keys: vec![],
            sort_method: Some("external merge".to_string()),
        }),
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: 0.0,
            max_total_cost: 1000.0,
            estimated_rows: 100_000,
            estimated_width: 64,
        },
        "Sort".to_string(),
    );
    sort.set_actuals(PlanActuals {
        actual_time_ms: Some(80.0),
        actual_rows: Some(25_000),
        actual_loops: Some(4),
    });
    sort.set_property("Sort Space Used".to_string(), "64MB".to_string());

    let mut gather = PlanNode::new(
        NodeType::Utility(UtilityType::GatherMerge {
            workers_planned: Some(3),
            workers_launched: Some(3),
        }),
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: 0.0,
            max_total_cost: 1200.0,
            estimated_rows: 100_000,
            estimated_width: 64,
        },
        "Gather Merge".to_string(),
    );
    gather.set_actuals(PlanActuals {
        actual_time_ms: Some(100.0),
        actual_rows: Some(100_000),
        actual_loops: Some(1),
    });
    gather.add_child(sort);

    let mut plan = ParsedPlan::new(gather);
    plan.execution_time_ms = Some(100.0);
    let ctx = AnalysisContext::new();
    let extractor = FeatureExtractor::new(&plan, &ctx);

    let gather_finding = Finding::new(
        FindingType::InefficientParallelism,
        Severity::Medium,
        "Gather".to_string(),
        String::new(),
        String::new(),
    )
    .with_node(NodePath::root());
    let fv_gather = extractor.extract(&gather_finding);
    assert!(
        (fv_gather[RankerFeature::NodeSelfTimeShare as usize] - 0.20).abs() < 1e-3,
        "expected GatherMerge self time share 0.20 after 1/(w+1) scaling, got {}",
        fv_gather[RankerFeature::NodeSelfTimeShare as usize]
    );

    let sort_finding = Finding::new(
        FindingType::LargeSort,
        Severity::High,
        "Sort spill".to_string(),
        String::new(),
        String::new(),
    )
    .with_node(NodePath::root().child_of(0, "Sort".to_string()))
    .with_evidence("temp_blocks", 100.0);
    let fv_sort = extractor.extract(&sort_finding);
    // 64MB = 65536 KB > 100 * 8 = 800 KB.
    let expected_log_kb = 65_536.0_f32.ln_1p();
    assert!((fv_sort[RankerFeature::LogSpillMagnitudeKb as usize] - expected_log_kb).abs() < 1e-3);
    assert_eq!(fv_sort[RankerFeature::SpillIndicator as usize], 1.0);
}
