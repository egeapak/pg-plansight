//! The root-cause summary: the local model, with a template as the fallback.

use crate::ui::app::LlmConfig;
use crate::ui::state::query_detail_view::{
    QueryDetailView, RootCauseSummary, SummarySource, SummaryStatus,
};
use hashbrown::HashMap;
use pg_plansight_core::ProcessedQuery;
use pg_plansight_core::analysis::engine::EngineResult;
use pg_plansight_ml_llm::{BpeTokenizer, LlmModel, decode_psla, decode_pslm};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

struct LoadedLlm {
    model: LlmModel,
    tokenizer: BpeTokenizer,
    lora_notice: Option<String>,
}

static LOADED_MODEL: OnceLock<Result<Arc<LoadedLlm>, String>> = OnceLock::new();
static LLM_POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();

/// Run `f` inside a lazily-created bounded Rayon thread pool sized to `num_threads`.
fn run_in_llm_pool<R: Send>(num_threads: usize, f: impl FnOnce() -> R + Send) -> R {
    let pool = LLM_POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(num_threads.max(1))
            .thread_name(|idx| format!("plansight-llm-{idx}"))
            .build()
            .ok()
    });
    if let Some(pool) = pool {
        pool.install(f)
    } else {
        f()
    }
}

/// Returns whether the already-loaded base model currently has a LoRA adapter attached.
pub(super) fn loaded_model_has_lora() -> bool {
    LOADED_MODEL
        .get()
        .and_then(|res| res.as_ref().ok())
        .is_some_and(|loaded| loaded.model.has_lora())
}

/// Lazy-load the `.pslm` model (and optional `.psla` LoRA adapter) once on first use
/// so TUI startup incurs 0 ms overhead.
fn load_model_once(
    path: &Path,
    lora_path: Option<&Path>,
    explicit_lora: bool,
) -> Result<Arc<LoadedLlm>, String> {
    LOADED_MODEL
        .get_or_init(|| load_model_from_path(path, lora_path, explicit_lora))
        .clone()
}

fn load_model_from_path(
    path: &Path,
    lora_path: Option<&Path>,
    explicit_lora: bool,
) -> Result<Arc<LoadedLlm>, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("Failed to read model {}: {e}", path.display()))?;
    let pslm = decode_pslm(&bytes)
        .map_err(|e| format!("Failed to decode .pslm {}: {e}", path.display()))?;
    let mut model = LlmModel::from_pslm(&pslm)
        .map_err(|e| format!("Failed to load LlmModel {}: {e}", path.display()))?;
    let lora_notice = attach_lora_if_present(&mut model, lora_path, explicit_lora);
    let tokenizer = BpeTokenizer::byte_level_default();
    Ok(Arc::new(LoadedLlm {
        model,
        tokenizer,
        lora_notice,
    }))
}

fn attach_lora_if_present(
    model: &mut LlmModel,
    lora_path: Option<&Path>,
    explicit_lora: bool,
) -> Option<String> {
    let path = lora_path?;
    if !path.is_file() {
        return if explicit_lora {
            Some(format!(
                "Configured --lora-path not found ({}); running base model without LoRA.",
                path.display()
            ))
        } else {
            None
        };
    }
    let label = if explicit_lora {
        "--lora-path"
    } else {
        "cached LoRA adapter"
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            return Some(format!(
                "Failed to read {label} {} ({err}); running base model without LoRA.",
                path.display()
            ));
        }
    };
    let adapter = match decode_psla(&bytes) {
        Ok(adapter) => adapter,
        Err(err) => {
            return Some(format!(
                "Failed to decode {label} {} ({err}); running base model without LoRA.",
                path.display()
            ));
        }
    };
    if let Err(err) = model.set_lora(Some(adapter)) {
        return Some(format!(
            "LoRA adapter {} incompatible with base model ({err}); running base model without LoRA.",
            path.display()
        ));
    }
    None
}

pub(super) fn start_summary(
    detail_view: &mut QueryDetailView,
    query_fingerprint: &str,
    query: &ProcessedQuery,
    plan_analysis: &EngineResult,
    llm_config: &LlmConfig,
    summary_cache: &mut HashMap<String, RootCauseSummary>,
) {
    if let Some(cached) = summary_cache.get(query_fingerprint) {
        detail_view.summary_status = SummaryStatus::Completed(cached.clone());
        return;
    }

    let maybe_model_path = llm_config
        .resolve_model_path()
        .filter(|path| path.is_file());

    let fallback_notice = if !llm_config.no_llm {
        if let Some(missing_model) = llm_config
            .model_path
            .as_ref()
            .filter(|path| !path.is_file())
        {
            Some(format!(
                "Configured --model-path not found ({}); falling back to causal template.",
                missing_model.display()
            ))
        } else if maybe_model_path.is_none() {
            llm_config.lora_path.as_ref().map(|lora_path| {
                format!(
                    "Configured --lora-path ({}) requires a base .pslm model (via --model-path or default cache path); falling back to [Causal Template].",
                    lora_path.display()
                )
            })
        } else {
            None
        }
    } else {
        None
    };

    if let Some(model_path) = maybe_model_path {
        let parsed_plan = query.representative_plan.parsed.clone();
        let combined_result = plan_analysis.combined_result.clone();
        let stats = query.statistics.clone();
        let llm_threads = llm_config.llm_threads;
        let has_explicit_path = llm_config.model_path.is_some();
        let resolved_lora_path = llm_config.resolve_lora_path();
        let has_explicit_lora = llm_config.lora_path.is_some();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);

        let run_llm = move || -> Option<RootCauseSummary> {
            let template_fallback = |notice: Option<String>| RootCauseSummary {
                text: pg_plansight_ml_llm::template_baseline::summarize_template(
                    &parsed_plan,
                    &combined_result,
                ),
                source: SummarySource::CausalTemplate,
                notice,
            };

            let loaded = match load_model_once(
                &model_path,
                resolved_lora_path.as_deref(),
                has_explicit_lora,
            ) {
                Ok(loaded) => loaded,
                Err(err) => {
                    let notice = if has_explicit_path {
                        Some(format!(
                            "Failed to load --model-path ({err}); falling back to causal template."
                        ))
                    } else if has_explicit_lora {
                        Some(format!(
                            "Failed to load base model for --lora-path ({err}); falling back to [Causal Template]."
                        ))
                    } else {
                        None
                    };
                    return Some(template_fallback(notice));
                }
            };

            let prompt = pg_plansight_ml_llm::serialize_plan_prompt(
                &parsed_plan,
                &combined_result,
                Some(&stats),
            );
            let prompt_tokens = loaded.tokenizer.encode(&prompt, true);
            let cfg = pg_plansight_ml_llm::GenerateConfig::default();
            let output = run_in_llm_pool(llm_threads, || {
                loaded.model.generate(&prompt_tokens, &cfg, &cancel_worker)
            });
            if output.cancelled {
                return None;
            }

            let decoded = loaded.tokenizer.decode(&output.tokens).trim().to_string();
            if decoded.is_empty() {
                return Some(template_fallback(loaded.lora_notice.clone()));
            }

            let report = pg_plansight_ml_llm::GroundingVerifier::new().verify(
                &decoded,
                &parsed_plan,
                &combined_result,
            );
            if !report.strict_pass {
                let grounding_msg =
                    "LLM output failed grounding check; falling back to causal template.";
                let notice = match &loaded.lora_notice {
                    Some(lora_msg) => format!("{lora_msg} {grounding_msg}"),
                    None => grounding_msg.to_string(),
                };
                return Some(template_fallback(Some(notice)));
            }

            let source = if loaded.model.has_lora() {
                SummarySource::LocalLlmLora
            } else {
                SummarySource::LocalLlm
            };

            Some(RootCauseSummary {
                text: decoded,
                source,
                notice: loaded.lora_notice.clone(),
            })
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            detail_view.summary_cancel = Some(cancel);
            detail_view.summary_receiver = Some(rx);
            detail_view.summary_status = SummaryStatus::Generating;
            handle.spawn_blocking(move || {
                if let Some(summary) = run_llm() {
                    let _ = tx.send(Ok(summary));
                }
            });
        } else if let Some(summary) = run_llm() {
            summary_cache.insert(query_fingerprint.to_string(), summary.clone());
            detail_view.summary_status = SummaryStatus::Completed(summary);
        }
        return;
    }

    // No .pslm model present or --no-llm set: deterministic causal-chain template.
    let text = pg_plansight_ml_llm::template_baseline::summarize_template(
        &query.representative_plan.parsed,
        &plan_analysis.combined_result,
    );
    let summary = RootCauseSummary {
        text,
        source: SummarySource::CausalTemplate,
        notice: fallback_notice,
    };
    summary_cache.insert(query_fingerprint.to_string(), summary.clone());
    detail_view.summary_status = SummaryStatus::Completed(summary);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_model_from_path_attaches_lora_and_surfaces_mismatch_notice() {
        use pg_plansight_ml_llm::{LlmModel, LoraAdapter, ModelConfig, encode_psla};

        let dir = tempfile::tempdir().unwrap();
        let cfg = ModelConfig {
            vocab_size: 260,
            dim: 64,
            hidden_dim: 128,
            n_layers: 2,
            n_heads: 4,
            n_kv_heads: 2,
            max_seq_len: 128,
            rope_theta_bits: 10_000.0f32.to_bits(),
            rms_norm_eps_bits: 1e-5f32.to_bits(),
            bos_token_id: 1,
            eos_token_id: 2,
        };
        let model = LlmModel::new_synthetic(cfg.clone(), 7).unwrap();
        let pslm_path = dir.path().join("tiny.pslm");
        std::fs::write(&pslm_path, model.to_pslm().unwrap().as_slice()).unwrap();

        let adapter = LoraAdapter::new_for_model(&cfg, 4, 8.0, 1).unwrap();
        let psla_path = dir.path().join("adapter.psla");
        std::fs::write(&psla_path, encode_psla(&adapter)).unwrap();

        let loaded = load_model_from_path(&pslm_path, Some(&psla_path), true).unwrap();
        assert!(loaded.model.has_lora());
        assert!(loaded.lora_notice.is_none());
        assert_eq!(SummarySource::LocalLlmLora.tag(), "[Local 52M LLM + LoRA]");

        // Mismatched adapter with explicit --lora-path surfaces a clear notice and keeps base model.
        let mut wrong_cfg = cfg;
        wrong_cfg.n_layers = 4;
        let wrong_adapter = LoraAdapter::new_for_model(&wrong_cfg, 4, 8.0, 2).unwrap();
        let wrong_psla_path = dir.path().join("wrong.psla");
        std::fs::write(&wrong_psla_path, encode_psla(&wrong_adapter)).unwrap();

        let loaded_wrong = load_model_from_path(&pslm_path, Some(&wrong_psla_path), true).unwrap();
        assert!(!loaded_wrong.model.has_lora());
        let notice = loaded_wrong
            .lora_notice
            .as_deref()
            .expect("explicit mismatched --lora-path must surface a notice");
        assert!(
            notice.contains("incompatible"),
            "unexpected notice: {notice}"
        );

        // Auto-discovered missing default adapter stays silent.
        let missing_psla = dir.path().join("does-not-exist.psla");
        let loaded_missing = load_model_from_path(&pslm_path, Some(&missing_psla), false).unwrap();
        assert!(!loaded_missing.model.has_lora());
        assert!(loaded_missing.lora_notice.is_none());

        // Auto-discovered corrupt or incompatible adapter surfaces a notice.
        let corrupt_psla = dir.path().join("corrupt.psla");
        std::fs::write(&corrupt_psla, b"not-a-valid-psla").unwrap();
        let loaded_corrupt = load_model_from_path(&pslm_path, Some(&corrupt_psla), false).unwrap();
        assert!(!loaded_corrupt.model.has_lora());
        let corrupt_notice = loaded_corrupt
            .lora_notice
            .as_deref()
            .expect("corrupt auto-discovered .psla must surface a notice");
        assert!(
            corrupt_notice.contains("cached LoRA adapter"),
            "unexpected notice: {corrupt_notice}"
        );

        let loaded_auto_wrong =
            load_model_from_path(&pslm_path, Some(&wrong_psla_path), false).unwrap();
        assert!(!loaded_auto_wrong.model.has_lora());
        let auto_wrong_notice = loaded_auto_wrong
            .lora_notice
            .as_deref()
            .expect("incompatible auto-discovered .psla must surface a notice");
        assert!(
            auto_wrong_notice.contains("incompatible"),
            "unexpected notice: {auto_wrong_notice}"
        );
    }
}
