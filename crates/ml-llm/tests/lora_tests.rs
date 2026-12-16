use pg_plansight_ml_llm::{
    KvCache, LlmModel, LoraAdapter, LoraConfig, LoraError, LoraMatrix, MAX_LORA_RANK, ModelConfig,
    PSLA_HEADER_SIZE, PSLA_MAGIC, ScratchArena, TrainingExample, compute_example_loss_and_grads,
    decode_psla, encode_psla, eval_example_loss, train_lora,
};
use std::sync::atomic::{AtomicBool, Ordering};
use xxhash_rust::xxh3::Xxh3;

fn tiny_gqa_config() -> ModelConfig {
    ModelConfig {
        vocab_size: 32,
        dim: 32,
        hidden_dim: 64,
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
fn lora_zero_init_produces_identical_logits() {
    let cfg = tiny_gqa_config();
    let mut model = LlmModel::new_synthetic(cfg.clone(), 101).expect("synthetic model");
    assert!(!model.has_lora());

    let tokens = [1u32, 5, 12, 7, 19];

    // Base model forward pass.
    let mut kv_base = KvCache::new(&cfg);
    let mut scratch_base = ScratchArena::new(&cfg);
    let mut base_logits = Vec::new();
    for (pos, &tok) in tokens.iter().enumerate() {
        let logits = model.forward_token(tok, pos, &mut kv_base, &mut scratch_base);
        base_logits.push(logits.to_vec());
    }

    // Attach freshly initialized LoRA adapter (B = 0).
    let adapter = LoraAdapter::new_for_model(&cfg, 4, 8.0, 42).expect("new adapter");
    model.set_lora(Some(adapter)).expect("attach lora");
    assert!(model.has_lora());

    let mut kv_lora = KvCache::new(&cfg);
    let mut scratch_lora = ScratchArena::new(&cfg);
    let mut max_diff = 0.0f32;
    for (pos, &tok) in tokens.iter().enumerate() {
        let logits = model.forward_token(tok, pos, &mut kv_lora, &mut scratch_lora);
        for (&a, &b) in base_logits[pos].iter().zip(logits.iter()) {
            let diff = (a - b).abs();
            if diff > max_diff {
                max_diff = diff;
            }
        }
    }
    assert!(
        max_diff < 1e-6,
        "zero-init LoRA logits diverged from base model: max_diff={max_diff}"
    );

    // Detach cleanly.
    model.set_lora(None).expect("detach lora");
    assert!(!model.has_lora());
}

#[test]
fn lora_analytical_gradients_match_finite_differences() {
    let cfg = tiny_gqa_config();
    let model = LlmModel::new_synthetic(cfg.clone(), 777).expect("synthetic model");
    let mut adapter = LoraAdapter::new_for_model(&cfg, 2, 4.0, 99).expect("new adapter");

    // Initialize B matrices to small non-zero deterministic values so gradients
    // through both A and B (and across attention/RoPE/SwiGLU/RMSNorm) are
    // non-trivial and thoroughly exercised.
    let mut fill_state = 0x1234_5678_9ABC_DEF0u64;
    let mut next_small = || -> f32 {
        fill_state = fill_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let u = ((fill_state >> 40) as f32) / ((1u32 << 24) as f32);
        (u * 2.0 - 1.0) * 0.15
    };
    for layer in &mut adapter.layers {
        for v in &mut layer.w_q.b {
            *v = next_small();
        }
        for v in &mut layer.w_v.b {
            *v = next_small();
        }
        for v in &mut layer.w_o.b {
            *v = next_small();
        }
    }
    for v in &mut adapter.lm_head.b {
        *v = next_small();
    }

    let example = TrainingExample {
        prompt_tokens: vec![1, 4, 9],
        target_tokens: vec![15, 22, 6, 2],
    };

    let (_loss, grads) =
        compute_example_loss_and_grads(&model, &adapter, &example, cfg.max_seq_len as usize)
            .expect("analytical grads");

    let eps = 5e-4f32;
    let mut max_rel_err = 0.0f32;
    let mut max_abs_err = 0.0f32;

    // Helper closure to check a subset of indices in any parameter slice.
    let mut check_param = |name: &str,
                           adapter: &mut LoraAdapter,
                           analytical: f32,
                           mutate: &dyn Fn(&mut LoraAdapter, f32)| {
        mutate(adapter, eps);
        let l_plus =
            eval_example_loss(&model, adapter, &example, cfg.max_seq_len as usize).expect("loss+");
        mutate(adapter, -2.0 * eps);
        let l_minus =
            eval_example_loss(&model, adapter, &example, cfg.max_seq_len as usize).expect("loss-");
        mutate(adapter, eps); // restore

        let num_grad = (l_plus - l_minus) / (2.0 * eps);
        let abs_err = (analytical - num_grad).abs();
        let denom = analytical.abs().max(num_grad.abs()).max(1e-3);
        let rel_err = abs_err / denom;

        if abs_err > max_abs_err {
            max_abs_err = abs_err;
        }
        if rel_err > max_rel_err {
            max_rel_err = rel_err;
        }
        assert!(
            rel_err < 2e-2 || abs_err < 5e-4,
            "gradient mismatch for {name}: analytical={analytical:.6e}, numerical={num_grad:.6e}, abs_err={abs_err:.6e}, rel_err={rel_err:.6e}"
        );
    };

    // Check every LoRA tensor across both layers (layer 0 exercises full
    // backprop through layer 1 SwiGLU + RMSNorm + GQA + RoPE!) and lm_head.
    for l in 0..cfg.n_layers as usize {
        for &idx in &[0usize, 7, 19, 37] {
            let g_qa = grads.layers[l].w_q.a[idx];
            check_param(
                &format!("l{l}.w_q.a[{idx}]"),
                &mut adapter,
                g_qa,
                &|a, d| {
                    a.layers[l].w_q.a[idx] += d;
                },
            );
            let g_qb = grads.layers[l].w_q.b[idx];
            check_param(
                &format!("l{l}.w_q.b[{idx}]"),
                &mut adapter,
                g_qb,
                &|a, d| {
                    a.layers[l].w_q.b[idx] += d;
                },
            );

            let g_va = grads.layers[l].w_v.a[idx];
            check_param(
                &format!("l{l}.w_v.a[{idx}]"),
                &mut adapter,
                g_va,
                &|a, d| {
                    a.layers[l].w_v.a[idx] += d;
                },
            );
            let vb_idx = idx % adapter.layers[l].w_v.b.len();
            let g_vb = grads.layers[l].w_v.b[vb_idx];
            check_param(
                &format!("l{l}.w_v.b[{vb_idx}]"),
                &mut adapter,
                g_vb,
                &|a, d| {
                    a.layers[l].w_v.b[vb_idx] += d;
                },
            );

            let g_oa = grads.layers[l].w_o.a[idx];
            check_param(
                &format!("l{l}.w_o.a[{idx}]"),
                &mut adapter,
                g_oa,
                &|a, d| {
                    a.layers[l].w_o.a[idx] += d;
                },
            );
            let g_ob = grads.layers[l].w_o.b[idx];
            check_param(
                &format!("l{l}.w_o.b[{idx}]"),
                &mut adapter,
                g_ob,
                &|a, d| {
                    a.layers[l].w_o.b[idx] += d;
                },
            );
        }
    }
    for &idx in &[0usize, 5, 17, 41] {
        let g_lma = grads.lm_head.a[idx];
        check_param(
            &format!("lm_head.a[{idx}]"),
            &mut adapter,
            g_lma,
            &|a, d| {
                a.lm_head.a[idx] += d;
            },
        );
        let g_lmb = grads.lm_head.b[idx];
        check_param(
            &format!("lm_head.b[{idx}]"),
            &mut adapter,
            g_lmb,
            &|a, d| {
                a.lm_head.b[idx] += d;
            },
        );
    }

    eprintln!(
        "Finite-difference gradient check passed: max_abs_err={max_abs_err:.6e}, max_rel_err={max_rel_err:.6e}"
    );
}

#[test]
fn lora_training_converges_on_synthetic_pairs() {
    let cfg = tiny_gqa_config();
    let mut model = LlmModel::new_synthetic(cfg.clone(), 2026).expect("synthetic model");

    let examples = vec![
        TrainingExample {
            prompt_tokens: vec![1, 3, 4],
            target_tokens: vec![10, 11, 12, 2],
        },
        TrainingExample {
            prompt_tokens: vec![1, 5, 6],
            target_tokens: vec![13, 14, 15, 2],
        },
        TrainingExample {
            prompt_tokens: vec![1, 7, 8],
            target_tokens: vec![16, 17, 18, 2],
        },
        TrainingExample {
            prompt_tokens: vec![1, 9, 20],
            target_tokens: vec![21, 22, 23, 2],
        },
    ];

    let train_cfg = LoraConfig {
        rank: 4,
        alpha: 16.0,
        learning_rate: 1.5e-2,
        weight_decay: 0.01,
        epochs: 15,
        max_seq_len: 32,
        max_grad_norm: 1.0,
        seed: 42,
    };

    let mut progress_steps = 0usize;
    let (adapter, report) = train_lora(&model, &examples, &train_cfg, None, |_p| {
        progress_steps += 1;
    })
    .expect("train_lora");

    assert_eq!(report.epochs_completed, 15);
    assert_eq!(report.examples_used, 4);
    assert_eq!(report.epoch_losses.len(), 15);
    assert_eq!(progress_steps, 15 * 4);
    assert_eq!(report.tokens_trained, 15 * 4 * 4);
    assert_eq!(report.trainable_params, adapter.num_trainable_params());
    assert!(
        report.final_loss < report.initial_loss * 0.5,
        "expected strong loss drop: initial_loss={}, final_loss={}",
        report.initial_loss,
        report.final_loss
    );

    // Ensure trained adapter attaches cleanly to LlmModel.
    model
        .set_lora(Some(adapter))
        .expect("attach trained adapter");
    assert!(model.has_lora());
}

#[test]
fn psla_codec_roundtrip_and_corruption_rejection() {
    let cfg = tiny_gqa_config();
    let mut adapter = LoraAdapter::new_for_model(&cfg, 4, 8.0, 123).expect("new adapter");
    adapter.layers[0].w_q.b[0] = 0.25;
    adapter.lm_head.b[3] = -0.5;

    // 1. Roundtrip.
    let bytes = encode_psla(&adapter);
    let decoded = decode_psla(&bytes).expect("decode valid psla");
    assert_eq!(decoded, adapter);
    decoded
        .validate_for_model(&cfg)
        .expect("decoded adapter validates for matching config");

    // 2. Too short.
    assert_eq!(decode_psla(&bytes[..10]), Err(LoraError::TooShort));

    // 3. Bad magic.
    let mut bad_magic = bytes.clone();
    bad_magic[0] = b'X';
    assert_eq!(decode_psla(&bad_magic), Err(LoraError::BadMagic));

    // 4. Checksum mismatch (corrupted payload byte).
    let mut bad_crc = bytes.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    assert!(matches!(
        decode_psla(&bad_crc),
        Err(LoraError::ChecksumMismatch { .. })
    ));

    // 5. NaN weight with recomputed valid checksum -> rejected by is_finite().
    let mut nan_bytes = bytes.clone();
    nan_bytes[48..52].copy_from_slice(&f32::NAN.to_le_bytes());
    let mut h = Xxh3::new();
    h.update(&nan_bytes[0..40]);
    h.update(&nan_bytes[48..]);
    let recomputed = h.digest();
    nan_bytes[40..48].copy_from_slice(&recomputed.to_le_bytes());
    assert!(matches!(
        decode_psla(&nan_bytes),
        Err(LoraError::NonFiniteWeight(_))
    ));

    // 6. Mismatched base_config_hash rejected by validate_for_model & set_lora.
    let mut other_cfg = cfg.clone();
    other_cfg.vocab_size = 64;
    assert!(matches!(
        decoded.validate_for_model(&other_cfg),
        Err(LoraError::ConfigHashMismatch { .. })
    ));
    let mut other_model = LlmModel::new_synthetic(other_cfg, 1).expect("other model");
    assert!(matches!(
        other_model.set_lora(Some(decoded)),
        Err(LoraError::ConfigHashMismatch { .. })
    ));
}

#[test]
fn lora_training_respects_cooperative_cancellation() {
    let cfg = tiny_gqa_config();
    let model = LlmModel::new_synthetic(cfg, 55).expect("synthetic model");
    let examples = vec![
        TrainingExample {
            prompt_tokens: vec![1, 3, 4],
            target_tokens: vec![10, 11, 2],
        },
        TrainingExample {
            prompt_tokens: vec![1, 5, 6],
            target_tokens: vec![12, 13, 2],
        },
    ];
    let train_cfg = LoraConfig {
        epochs: 10,
        max_seq_len: 16,
        ..LoraConfig::default()
    };

    // Pre-cancelled.
    let cancel = AtomicBool::new(true);
    let res = train_lora(&model, &examples, &train_cfg, Some(&cancel), |_| {});
    assert_eq!(res, Err(LoraError::Cancelled));

    // Mid-training cancellation after step 2.
    let mid_cancel = AtomicBool::new(false);
    let mut steps_seen = 0usize;
    let res2 = train_lora(&model, &examples, &train_cfg, Some(&mid_cancel), |p| {
        steps_seen = p.step;
        if p.step >= 2 {
            mid_cancel.store(true, Ordering::Relaxed);
        }
    });
    assert_eq!(res2, Err(LoraError::Cancelled));
    assert_eq!(steps_seen, 2);
}

#[test]
fn eval_and_grads_reject_max_seq_len_below_two() {
    let cfg = tiny_gqa_config();
    let model = LlmModel::new_synthetic(cfg.clone(), 11).expect("synthetic model");
    let adapter = LoraAdapter::new_for_model(&cfg, 2, 4.0, 12).expect("new adapter");
    let example = TrainingExample {
        prompt_tokens: vec![1, 3, 4],
        target_tokens: vec![10, 11, 2],
    };

    for bad_max in [0usize, 1] {
        assert_eq!(
            eval_example_loss(&model, &adapter, &example, bad_max),
            Err(LoraError::InvalidConfig("max_seq_len must be >= 2"))
        );
        assert!(matches!(
            compute_example_loss_and_grads(&model, &adapter, &example, bad_max),
            Err(LoraError::InvalidConfig("max_seq_len must be >= 2"))
        ));
    }
}

#[test]
fn sequence_truncation_and_empty_target_handling() {
    let cfg = tiny_gqa_config();
    let model = LlmModel::new_synthetic(cfg.clone(), 21).expect("synthetic model");
    let adapter = LoraAdapter::new_for_model(&cfg, 2, 4.0, 22).expect("new adapter");

    // Empty target_tokens -> EmptyDataset.
    let empty_target = TrainingExample {
        prompt_tokens: vec![1, 3, 4, 5],
        target_tokens: vec![],
    };
    assert_eq!(
        eval_example_loss(&model, &adapter, &empty_target, 16),
        Err(LoraError::EmptyDataset)
    );
    let train_cfg = LoraConfig {
        epochs: 1,
        max_seq_len: 16,
        ..LoraConfig::default()
    };
    assert_eq!(
        train_lora(&model, &[empty_target], &train_cfg, None, |_| {}),
        Err(LoraError::EmptyDataset)
    );

    // Truncation when prompt + target > max_seq_len: keeps the tail of length max_seq_len.
    let long_example = TrainingExample {
        prompt_tokens: vec![1, 3, 4, 5, 6, 7, 8, 9],
        target_tokens: vec![10, 11, 12],
    };
    let max_seq = 6usize;
    let loss_truncated =
        eval_example_loss(&model, &adapter, &long_example, max_seq).expect("truncated eval");
    assert!(loss_truncated.is_finite());

    // Equivalent un-truncated tail: last 3 prompt tokens [7, 8, 9] + 3 target tokens [10, 11, 12].
    let equiv_tail = TrainingExample {
        prompt_tokens: vec![7, 8, 9],
        target_tokens: vec![10, 11, 12],
    };
    let loss_equiv = eval_example_loss(&model, &adapter, &equiv_tail, 16).expect("equiv eval");
    assert!(
        (loss_truncated - loss_equiv).abs() < 1e-6,
        "truncated loss {loss_truncated} != equivalent tail loss {loss_equiv}"
    );

    // Target itself longer than max_seq_len: tail of length max_seq_len has (max_seq_len - 1) target steps.
    let long_target_example = TrainingExample {
        prompt_tokens: vec![1, 3],
        target_tokens: vec![10, 11, 12, 13, 14, 15],
    };
    let trunc_cfg = LoraConfig {
        epochs: 1,
        max_seq_len: 4,
        ..LoraConfig::default()
    };
    let (_trained, report) =
        train_lora(&model, &[long_target_example], &trunc_cfg, None, |_| {}).expect("train");
    assert_eq!(report.examples_used, 1);
    assert_eq!(report.tokens_trained, 3);
    assert!(report.final_loss.is_finite());
}

#[test]
fn psla_decode_rejects_header_overflow_and_inf_weights() {
    // 1. Crafted header with overflowing dimensions + valid checksum -> Overflow.
    let mut overflow_buf = vec![0u8; PSLA_HEADER_SIZE];
    overflow_buf[0..8].copy_from_slice(&PSLA_MAGIC);
    overflow_buf[8..16].copy_from_slice(&0xDEAD_BEEFu64.to_le_bytes());
    overflow_buf[16..18].copy_from_slice(&(MAX_LORA_RANK as u16).to_le_bytes());
    overflow_buf[18..20].copy_from_slice(&0u16.to_le_bytes());
    overflow_buf[20..24].copy_from_slice(&8.0f32.to_bits().to_le_bytes());
    overflow_buf[24..28].copy_from_slice(&u32::MAX.to_le_bytes()); // n_layers
    overflow_buf[28..32].copy_from_slice(&u32::MAX.to_le_bytes()); // dim
    overflow_buf[32..36].copy_from_slice(&u32::MAX.to_le_bytes()); // kv_dim
    overflow_buf[36..40].copy_from_slice(&u32::MAX.to_le_bytes()); // vocab_size
    let mut h = Xxh3::new();
    h.update(&overflow_buf[0..40]);
    h.update(&overflow_buf[PSLA_HEADER_SIZE..]);
    overflow_buf[40..48].copy_from_slice(&h.digest().to_le_bytes());
    assert!(matches!(
        decode_psla(&overflow_buf),
        Err(LoraError::Overflow(_))
    ));

    // 2. +Inf and -Inf weights with valid checksums -> NonFiniteWeight.
    let cfg = tiny_gqa_config();
    let adapter = LoraAdapter::new_for_model(&cfg, 2, 4.0, 33).expect("new adapter");
    let valid_bytes = encode_psla(&adapter);

    for bad_val in [f32::INFINITY, f32::NEG_INFINITY] {
        let mut inf_bytes = valid_bytes.clone();
        inf_bytes[PSLA_HEADER_SIZE..PSLA_HEADER_SIZE + 4].copy_from_slice(&bad_val.to_le_bytes());
        let mut h = Xxh3::new();
        h.update(&inf_bytes[0..40]);
        h.update(&inf_bytes[PSLA_HEADER_SIZE..]);
        inf_bytes[40..48].copy_from_slice(&h.digest().to_le_bytes());
        assert!(matches!(
            decode_psla(&inf_bytes),
            Err(LoraError::NonFiniteWeight(_))
        ));
    }
}

#[test]
fn lora_config_rejects_lr_times_weight_decay_at_or_above_one() {
    let cfg = tiny_gqa_config();
    let model = LlmModel::new_synthetic(cfg, 44).expect("synthetic model");
    let examples = vec![TrainingExample {
        prompt_tokens: vec![1, 3],
        target_tokens: vec![10, 2],
    }];

    for (lr, wd) in [(0.5f32, 2.0f32), (1.0, 1.5), (f32::MAX, 2.0)] {
        let bad_cfg = LoraConfig {
            learning_rate: lr,
            weight_decay: wd,
            ..LoraConfig::default()
        };
        assert!(matches!(
            bad_cfg.validate(),
            Err(LoraError::InvalidConfig(_))
        ));
        assert!(matches!(
            train_lora(&model, &examples, &bad_cfg, None, |_| {}),
            Err(LoraError::InvalidConfig(_))
        ));
    }
}

#[test]
fn lora_matrix_forward_add_heap_fallback_above_max_rank() {
    let rank = MAX_LORA_RANK + 4;
    let in_dim = 5;
    let out_dim = 3;
    let scale = 0.5f32;

    let a: Vec<f32> = (0..rank * in_dim)
        .map(|i| ((i % 11) as f32 - 5.0) * 0.05)
        .collect();
    let b: Vec<f32> = (0..out_dim * rank)
        .map(|i| ((i % 7) as f32 - 3.0) * 0.04)
        .collect();
    let mat = LoraMatrix {
        rank,
        in_dim,
        out_dim,
        a: a.clone(),
        b: b.clone(),
    };

    let x = [0.2f32, -0.5, 1.1, 0.3, -0.8];
    let init_out = [1.0f32, -2.0, 0.5];
    let mut out = init_out;
    mat.forward_add(&x, scale, &mut out);

    // Reference computation: out[o] = init_out[o] + scale * sum_r b[o, r] * (sum_i a[r, i] * x[i])
    let mut h_ref = vec![0.0f32; rank];
    for r in 0..rank {
        let mut s = 0.0f32;
        for i in 0..in_dim {
            s += a[r * in_dim + i] * x[i];
        }
        h_ref[r] = s;
    }
    for o in 0..out_dim {
        let mut s = 0.0f32;
        for r in 0..rank {
            s += b[o * rank + r] * h_ref[r];
        }
        let expected = init_out[o] + scale * s;
        assert!(
            (out[o] - expected).abs() < 1e-5,
            "heap fallback mismatch at o={o}: got {}, expected {expected}",
            out[o]
        );
    }
}
