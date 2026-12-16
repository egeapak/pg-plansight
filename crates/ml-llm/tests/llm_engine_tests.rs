//! Integration and differential test suite for `pg-plansight-ml-llm`.

use chrono::Utc;
use pg_plansight_core::analysis::engine::AnalysisEngineBuilder;
use pg_plansight_core::analysis::{
    AnalysisContext, AnalysisReport, CombinedAnalysisResult, Finding, FindingType, NodePath,
    Severity,
};
use pg_plansight_core::parsing::{ParseMetadata, PlanParserCore, TextPlanParser};
use pg_plansight_ml_llm::{
    AlignedBuf, BlockQ4_0, BlockQ8_0, BpeTokenizer, FormatError, GenerateConfig, GroundingVerifier,
    KvCache, LlmModel, ModelConfig, PSLM_MAGIC, ScratchArena, TensorDType, TensorSpec,
    active_kernels, decode_pslm, encode_pslm, f16_to_f32, f32_to_f16, portable_kernels,
    quantize_row_q4_0, quantize_row_q8_0, serialize_plan_prompt, summarize_template,
};
use std::sync::atomic::AtomicBool;

struct TestRng(u64);

impl TestRng {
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

    fn next_f32_signed(&mut self, scale: f32) -> f32 {
        let u = ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32);
        (u * 2.0 - 1.0) * scale
    }
}

fn tiny_config() -> ModelConfig {
    ModelConfig {
        vocab_size: 260,
        dim: 64,
        hidden_dim: 128,
        n_layers: 2,
        n_heads: 4,
        n_kv_heads: 2,
        max_seq_len: 32,
        rope_theta_bits: 10_000.0f32.to_bits(),
        rms_norm_eps_bits: 1e-5f32.to_bits(),
        bos_token_id: 1,
        eos_token_id: 2,
    }
}

#[test]
fn test_f16_roundtrip_edge_cases() {
    for &v in &[0.0f32, -0.0, 1.0, -1.0, 0.5, -0.25, 3.140625, 65504.0, 1e-4] {
        let h = f32_to_f16(v);
        let back = f16_to_f32(h);
        if v == 0.0 {
            assert_eq!(back, 0.0);
        } else {
            let rel = (back - v).abs() / v.abs();
            assert!(rel < 1e-3, "f16 roundtrip failed for {v}: got {back}");
        }
    }
    assert!(f16_to_f32(f32_to_f16(f32::INFINITY)).is_infinite());
    assert!(f16_to_f32(f32_to_f16(f32::NAN)).is_nan());
}

#[test]
fn test_simd_differential_1000_randomized_rows() {
    let simd = active_kernels();
    let scalar = portable_kernels();
    let mut rng = TestRng::new(0xDEAD_BEEF_CAFE_BABE);

    let mut max_err_q4 = 0.0f32;
    let mut max_err_q8 = 0.0f32;

    for row_idx in 0..1000usize {
        // Test varied block counts (including odd counts: 1, 3, 5, 16, 48).
        let n_blocks = match row_idx % 5 {
            0 => 1,
            1 => 3,
            2 => 5,
            3 => 16,
            _ => 48,
        };
        let n_elems = n_blocks * 32;

        let mut a_f32 = vec![0.0f32; n_elems];
        let mut b_f32 = vec![0.0f32; n_elems];
        for i in 0..n_elems {
            a_f32[i] = rng.next_f32_signed(2.0);
            b_f32[i] = rng.next_f32_signed(2.0);
        }

        let mut a_q4 = vec![BlockQ4_0::default(); n_blocks];
        let mut a_q8 = vec![BlockQ8_0::default(); n_blocks];
        let mut b_q8 = vec![BlockQ8_0::default(); n_blocks];
        quantize_row_q4_0(&a_f32, &mut a_q4);
        quantize_row_q8_0(&a_f32, &mut a_q8);
        quantize_row_q8_0(&b_f32, &mut b_q8);

        // Inject i8::MIN edge cases every 50 rows to verify overflow-free math.
        if row_idx % 50 == 0 {
            b_q8[0].qs[0] = i8::MIN;
            b_q8[0].qs[17] = i8::MIN;
            a_q8[0].qs[0] = i8::MIN;
        }

        let ref_q4 = (scalar.dot_q4_0_q8_0)(&a_q4, &b_q8);
        let got_q4 = (simd.dot_q4_0_q8_0)(&a_q4, &b_q8);
        let err_q4 = (ref_q4 - got_q4).abs();
        max_err_q4 = max_err_q4.max(err_q4);
        assert!(
            err_q4 < 1e-3,
            "Q4_0xQ8_0 mismatch on row {row_idx} ({n_blocks} blocks): ref={ref_q4} got={got_q4} err={err_q4}"
        );

        let ref_q8 = (scalar.dot_q8_0_q8_0)(&a_q8, &b_q8);
        let got_q8 = (simd.dot_q8_0_q8_0)(&a_q8, &b_q8);
        let err_q8 = (ref_q8 - got_q8).abs();
        max_err_q8 = max_err_q8.max(err_q8);
        assert!(
            err_q8 < 1e-3,
            "Q8_0xQ8_0 mismatch on row {row_idx} ({n_blocks} blocks): ref={ref_q8} got={got_q8} err={err_q8}"
        );
    }

    assert!(max_err_q4 < 1e-3);
    assert!(max_err_q8 < 1e-3);
}

#[test]
fn test_pslm_roundtrip_and_corruption_detection() {
    let cfg = tiny_config();
    let payload_a = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
    let payload_b = vec![42u8; 72];
    let specs = [
        TensorSpec {
            name: "alpha",
            dtype: TensorDType::F32,
            dims: [2, 1],
            data: &payload_a,
        },
        TensorSpec {
            name: "beta",
            dtype: TensorDType::Q4_0,
            dims: [4, 32],
            data: &payload_b,
        },
    ];

    let encoded = encode_pslm(&cfg, &specs).expect("encode_pslm should succeed");
    assert_eq!(
        encoded.as_ptr() as usize % 64,
        0,
        "AlignedBuf must be 64B aligned"
    );
    assert_eq!(&encoded.as_slice()[0..8], &PSLM_MAGIC);

    let decoded = decode_pslm(encoded.as_slice()).expect("decode_pslm should succeed");
    assert_eq!(decoded.config, cfg);
    let (entry_a, bytes_a) = decoded.tensor_bytes("alpha").unwrap();
    assert_eq!(entry_a.dtype, TensorDType::F32);
    assert_eq!(bytes_a, payload_a.as_slice());
    let (entry_b, bytes_b) = decoded.tensor_bytes("beta").unwrap();
    assert_eq!(entry_b.dtype, TensorDType::Q4_0);
    assert_eq!(bytes_b, payload_b.as_slice());
    assert_eq!(
        bytes_b.as_ptr() as usize % 64,
        0,
        "tensor slice must be 64B aligned"
    );

    // 1. Truncated buffer
    assert_eq!(
        decode_pslm(&encoded.as_slice()[..16]).unwrap_err(),
        FormatError::TooShort
    );

    // 2. Bad magic
    let mut bad_magic = encoded.as_slice().to_vec();
    bad_magic[0] = b'X';
    assert_eq!(decode_pslm(&bad_magic).unwrap_err(), FormatError::BadMagic);

    // 3. Corrupted payload bit -> checksum mismatch
    let mut bad_crc = encoded.as_slice().to_vec();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    assert!(matches!(
        decode_pslm(&bad_crc).unwrap_err(),
        FormatError::ChecksumMismatch { .. }
    ));

    // 3b. Tampering with n_tensors (bytes 12..16) -> checksum mismatch
    let mut bad_ntensors = encoded.as_slice().to_vec();
    bad_ntensors[12] ^= 1;
    assert!(matches!(
        decode_pslm(&bad_ntensors).unwrap_err(),
        FormatError::ChecksumMismatch { .. }
    ));

    // 4. Out-of-bounds tensor length with recomputed valid checksum
    let mut oob = encoded.as_slice().to_vec();
    // Entry 0 is at offset 128; byte_len is at +56 (offset 184).
    oob[128 + 56..128 + 64].copy_from_slice(&(10_000_000u64).to_le_bytes());
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    hasher.update(&oob[0..16]);
    hasher.update(&oob[24..]);
    let new_crc = hasher.digest();
    oob[16..24].copy_from_slice(&new_crc.to_le_bytes());
    assert!(matches!(
        decode_pslm(&oob).unwrap_err(),
        FormatError::TensorOutOfBounds(_)
    ));
}

#[test]
fn test_tiny_gqa_model_end_to_end_pslm_and_cancellation() {
    let cfg = tiny_config();
    let model = LlmModel::new_synthetic(cfg.clone(), 12345).expect("synthetic model");

    // Roundtrip full model through .pslm binary container.
    let buf = model.to_pslm().expect("to_pslm");
    let file = decode_pslm(buf.as_slice()).expect("decode_pslm");
    let reloaded = LlmModel::from_pslm(&file).expect("from_pslm");

    // Compare single-step logits between original, reloaded, and scalar oracle.
    let mut kv1 = KvCache::new(&cfg);
    let mut sc1 = ScratchArena::new(&cfg);
    let logits1 = model.forward_token(1, 0, &mut kv1, &mut sc1).to_vec();

    let mut kv2 = KvCache::new(&cfg);
    let mut sc2 = ScratchArena::new(&cfg);
    let logits2 = reloaded.forward_token(1, 0, &mut kv2, &mut sc2).to_vec();

    let scalar_model = LlmModel::from_pslm(&file)
        .unwrap()
        .with_kernels(portable_kernels());
    let mut kv3 = KvCache::new(&cfg);
    let mut sc3 = ScratchArena::new(&cfg);
    let logits3 = scalar_model
        .forward_token(1, 0, &mut kv3, &mut sc3)
        .to_vec();

    for i in 0..logits1.len() {
        assert!(logits1[i].is_finite(), "non-finite logit at {i}");
        assert_eq!(logits1[i], logits2[i], "pslm reload mismatch at {i}");
        assert!(
            (logits1[i] - logits3[i]).abs() < 1e-3,
            "SIMD vs scalar forward mismatch at {i}: {} vs {}",
            logits1[i],
            logits3[i]
        );
    }

    // Greedy generation determinism + tokenizer roundtrip.
    let tok = BpeTokenizer::byte_level_default();
    let prompt_ids = tok.encode("[PLAN]\nn0 Seq Scan\n<|summarize|>\n", true);
    assert!(
        prompt_ids.contains(&3),
        "special token <|summarize|> must be encoded"
    );

    let gen_cfg = GenerateConfig {
        max_new_tokens: 6,
        temperature: 0.0,
        top_p: 1.0,
        seed: 7,
    };
    let cancel = AtomicBool::new(false);
    let out_a = reloaded.generate(&prompt_ids, &gen_cfg, &cancel);
    let out_b = reloaded.generate(&prompt_ids, &gen_cfg, &cancel);
    assert!(!out_a.cancelled);
    assert_eq!(
        out_a.tokens, out_b.tokens,
        "greedy decoding must be deterministic"
    );
    assert!(!out_a.tokens.is_empty() || out_a.stopped_on_eos);

    // Cooperative cancellation before decode starts.
    let cancelled_flag = AtomicBool::new(true);
    let out_c = reloaded.generate(&prompt_ids, &gen_cfg, &cancelled_flag);
    assert!(out_c.cancelled);
    assert!(out_c.tokens.is_empty());
}

#[test]
fn test_prompt_template_and_grounding_on_real_parsed_pg_plan() {
    let plan_text = r#"Nested Loop  (cost=0.43..482150.25 rows=50 width=64) (actual time=1.250..1842.600 rows=45000 loops=1)
  ->  Seq Scan on orders o  (cost=0.00..15200.00 rows=100 width=32) (actual time=0.050..320.400 rows=45000 loops=1)
        Filter: (status = 'pending'::text)
        Rows Removed by Filter: 955000
  ->  Index Scan using idx_customers_id on customers c  (cost=0.43..4.67 rows=1 width=32) (actual time=0.030..0.032 rows=1 loops=45000)
        Index Cond: (id = o.customer_id)
Planning Time: 0.420 ms
Execution Time: 1845.100 ms"#;

    let parser = TextPlanParser::new().expect("TextPlanParser::new");
    let meta = ParseMetadata::new(
        Utc::now(),
        1845.1,
        "SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.status = 'pending'".to_string(),
    );
    let parsed = parser
        .parse(plan_text, meta)
        .expect("plan should parse")
        .parsed_plan;

    // Run real pg-plansight-core AnalysisEngine + enrich with explicit causal-chain findings.
    let engine = AnalysisEngineBuilder::new()
        .with_default_analyzers()
        .build();
    let ctx = AnalysisContext::new().with_query_duration(1845.1);
    let mut reports = engine.analyze(&parsed, &ctx).combined_result.reports;

    let causal_report = AnalysisReport::new("CausalChainTest".to_string())
        .add_finding(
            Finding::new(
                FindingType::RowEstimationError,
                Severity::Critical,
                "Severe row underestimation on orders".to_string(),
                "Estimated 100 rows vs actual 45000 rows on orders".to_string(),
                "Run ANALYZE on orders and add an index on orders(status)".to_string(),
            )
            .with_node(NodePath::root().child_of(0, "Seq Scan on orders".to_string()))
            .with_evidence("estimated_rows", 100.0)
            .with_evidence("actual_rows", 45000.0),
        )
        .add_finding(
            Finding::new(
                FindingType::LargeNestedLoop,
                Severity::High,
                "Large Nested Loop join".to_string(),
                "Nested Loop executed 45000 inner loops".to_string(),
                "Update statistics so the planner considers a Hash Join".to_string(),
            )
            .with_node(NodePath::root())
            .with_evidence("actual_rows", 45000.0),
        );
    reports.push(causal_report);
    let combined = CombinedAnalysisResult::new(reports);

    // 1. Prompt serializer determinism and structure.
    let prompt_1 = serialize_plan_prompt(&parsed, &combined, None);
    let prompt_2 = serialize_plan_prompt(&parsed, &combined, None);
    assert_eq!(
        prompt_1, prompt_2,
        "prompt serialization must be deterministic"
    );
    assert!(prompt_1.contains("[STATS]"));
    assert!(prompt_1.contains("[PLAN]"));
    assert!(prompt_1.contains("n1->n0"));
    assert!(prompt_1.contains("Seq Scan on orders"));
    assert!(prompt_1.contains("[FINDINGS]"));
    assert!(prompt_1.ends_with("<|summarize|>\n"));

    // 2. Template baseline causal chain + strict grounding pass.
    let summary = summarize_template(&parsed, &combined);
    assert!(
        summary.contains("Root cause:") && summary.contains("triggers downstream"),
        "expected causal chain in template summary, got: {summary}"
    );
    assert!(summary.contains("orders"));
    assert!(summary.contains("Nested Loop"));

    let verifier = GroundingVerifier::new();
    let good_report = verifier.verify(&summary, &parsed, &combined);
    assert!(
        good_report.strict_pass,
        "template baseline summary must pass grounding 100%, got violations: {good_report:?}\nsummary: {summary}"
    );

    // 3. Hallucinated table, operator, and number must all be caught!
    let hallucinated =
        "Root cause: Hash Join on non_existent_payments scanned 9999999 rows in 42000 ms.";
    let bad_report = verifier.verify(hallucinated, &parsed, &combined);
    assert!(!bad_report.strict_pass);
    assert!(
        bad_report
            .table_violations
            .contains(&"non_existent_payments".to_string()),
        "expected hallucinated table violation, got: {bad_report:?}"
    );
    assert!(
        bad_report
            .operator_violations
            .contains(&"Hash Join".to_string()),
        "expected hallucinated operator violation, got: {bad_report:?}"
    );
    assert!(
        !bad_report.numeric_violations.is_empty(),
        "expected hallucinated numeric violations, got: {bad_report:?}"
    );
}

#[test]
fn test_regression_dot_q4_0_q8_0_mismatched_slice_lengths() {
    let simd = active_kernels();
    let scalar = portable_kernels();

    let a_vals = vec![0.5f32; 4 * 32];
    let b_vals = vec![1.0f32; 2 * 32];
    let mut a_q4 = vec![BlockQ4_0::default(); 4];
    let mut b_q8 = vec![BlockQ8_0::default(); 2];
    quantize_row_q4_0(&a_vals, &mut a_q4);
    quantize_row_q8_0(&b_vals, &mut b_q8);

    // a.len() > b.len(): must safely bound to min(a.len(), b.len()) without OOB read
    let expected = (scalar.dot_q4_0_q8_0)(&a_q4[..2], &b_q8);
    let got_a_longer = (simd.dot_q4_0_q8_0)(&a_q4, &b_q8);
    assert!(
        (got_a_longer - expected).abs() < 1e-3,
        "a.len() > b.len() mismatch: expected={expected}, got={got_a_longer}"
    );

    // a.len() < b.len()
    let got_b_longer = (simd.dot_q4_0_q8_0)(&a_q4[..1], &b_q8);
    let expected_1 = (scalar.dot_q4_0_q8_0)(&a_q4[..1], &b_q8[..1]);
    assert!(
        (got_b_longer - expected_1).abs() < 1e-3,
        "a.len() < b.len() mismatch: expected={expected_1}, got={got_b_longer}"
    );
}

#[test]
fn test_regression_aligned_buf_zeroed_empty_is_64b_aligned() {
    let buf = AlignedBuf::zeroed(0);
    assert!(buf.is_empty());
    assert_eq!(buf.len(), 0);
    assert_eq!(
        buf.as_ptr() as usize % 64,
        0,
        "AlignedBuf::zeroed(0) must be 64-byte aligned"
    );
    assert!(buf.as_slice().is_empty());
}

#[test]
fn test_regression_tokenizer_empty_special_token_and_decode_skips_specials() {
    let mut vocab = vec![
        b"<|pad|>".to_vec(),
        b"<|bos|>".to_vec(),
        b"<|eos|>".to_vec(),
        b"<|summarize|>".to_vec(),
    ];
    for b in 0u8..=255 {
        vocab.push(vec![b]);
    }
    let tok = BpeTokenizer::from_vocab_and_merges(
        vocab,
        &[],
        vec![
            ("".to_string(), 0), // empty special token must be filtered out
            ("<|pad|>".to_string(), 0),
            ("<|bos|>".to_string(), 1),
            ("<|eos|>".to_string(), 2),
            ("<|summarize|>".to_string(), 3),
        ],
        1,
        2,
    );

    // Encoding must terminate (no infinite loop on empty special token).
    let ids = tok.encode("hello<|summarize|>world", true);
    assert!(ids.contains(&1));
    assert!(ids.contains(&3));

    // Decoding must omit <|pad|>, <|bos|>, <|eos|>, and <|summarize|>.
    let mut with_specials = vec![0, 1];
    with_specials.extend_from_slice(&ids);
    with_specials.push(2);
    assert_eq!(tok.decode(&with_specials), "helloworld");
}

#[test]
fn test_regression_sample_logits_nan_and_tiny_temperature_fallback_to_greedy() {
    let cfg = tiny_config();
    let model = LlmModel::new_synthetic(cfg, 999).expect("synthetic model");
    let tok = BpeTokenizer::byte_level_default();
    let prompt_ids = tok.encode("[PLAN]\nn0 Seq Scan\n<|summarize|>\n", true);
    let cancel = AtomicBool::new(false);

    let greedy = model.generate(
        &prompt_ids,
        &GenerateConfig {
            max_new_tokens: 5,
            temperature: 0.0,
            top_p: 1.0,
            seed: 42,
        },
        &cancel,
    );
    let nan_temp = model.generate(
        &prompt_ids,
        &GenerateConfig {
            max_new_tokens: 5,
            temperature: f32::NAN,
            top_p: 0.9,
            seed: 42,
        },
        &cancel,
    );
    let tiny_temp = model.generate(
        &prompt_ids,
        &GenerateConfig {
            max_new_tokens: 5,
            temperature: 1e-9,
            top_p: 0.9,
            seed: 42,
        },
        &cancel,
    );

    assert_eq!(nan_temp.tokens, greedy.tokens);
    assert_eq!(tiny_temp.tokens, greedy.tokens);
}

#[test]
fn test_regression_prompt_redacts_sql_string_literals_in_filter() {
    let plan_text = r#"Seq Scan on users  (cost=0.00..1200.00 rows=1 width=64) (actual time=0.100..25.000 rows=1 loops=1)
  Filter: ((email = 'alice.secret@example.com'::text) AND (name = 'O''Brien'::text))
  Rows Removed by Filter: 50000
Execution Time: 25.100 ms"#;

    let parser = TextPlanParser::new().expect("TextPlanParser::new");
    let meta = ParseMetadata::new(
        Utc::now(),
        25.1,
        "SELECT * FROM users WHERE email = 'alice.secret@example.com'".to_string(),
    );
    let parsed = parser.parse(plan_text, meta).expect("parse").parsed_plan;
    let combined = CombinedAnalysisResult::new(vec![]);

    let prompt = serialize_plan_prompt(&parsed, &combined, None);
    assert!(
        !prompt.contains("alice.secret@example.com"),
        "PII string literal must be redacted from prompt: {prompt}"
    );
    assert!(
        !prompt.contains("O''Brien"),
        "escaped SQL string literal must be redacted from prompt: {prompt}"
    );
    assert!(
        prompt.contains("'?'"),
        "redacted placeholder '?' expected in prompt: {prompt}"
    );
}

#[test]
fn test_regression_grounding_verifier_ignores_fix_create_index_and_uses_earliest_marker() {
    let plan_text = r#"Seq Scan on orders  (cost=0.00..15200.00 rows=100 width=32) (actual time=0.050..320.400 rows=45000 loops=1)
  Filter: (status = 'pending'::text)
Execution Time: 320.500 ms"#;

    let parser = TextPlanParser::new().expect("TextPlanParser::new");
    let meta = ParseMetadata::new(
        Utc::now(),
        320.5,
        "SELECT * FROM orders WHERE status = 'pending'".to_string(),
    );
    let parsed = parser.parse(plan_text, meta).expect("parse").parsed_plan;
    let combined = CombinedAnalysisResult::new(vec![]);
    let verifier = GroundingVerifier::new();

    // Recommended new index name after `Fix:` must NOT trigger a false positive.
    let summary_with_fix = "Root cause: Seq Scan on orders took 320.40 ms. \
        Fix: CREATE INDEX idx_new_orders_status ON orders(status).";
    let report = verifier.verify(summary_with_fix, &parsed, &combined);
    assert!(
        report.strict_pass,
        "Fix: CREATE INDEX should not fail grounding, got: {report:?}"
    );

    // Earliest marker (`Recommendation:` before `Fix:`) must bound the diagnostic section.
    let summary_earliest = "Root cause: Seq Scan on orders took 320.40 ms. \
        Recommendation: switch to Index Scan using idx_orders_status. \
        Fix: CREATE INDEX idx_orders_status ON orders(status).";
    let report_earliest = verifier.verify(summary_earliest, &parsed, &combined);
    assert!(
        report_earliest.strict_pass,
        "Earliest marker (Recommendation:) should bound diagnostic checks, got: {report_earliest:?}"
    );
}
