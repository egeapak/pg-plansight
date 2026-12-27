use clap::Args;
use pg_plansight_core::DEFAULT_LOG_LINE_PREFIX;
use std::io;
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct TrainArgs {
    #[arg(
        long,
        required = true,
        num_args = 1..,
        help = "One or more saved analysis.json export files or raw PostgreSQL log files (.log, .gz, .bz2)"
    )]
    pub input: Vec<PathBuf>,

    #[arg(
        long,
        help = "Output path for the trained .psla LoRA adapter (defaults to $XDG_CACHE_HOME/pg-plansight/models/plansight-lora.psla)"
    )]
    pub out: Option<PathBuf>,

    #[arg(
        long,
        env = "PG_PLANSIGHT_MODEL_PATH",
        help = "Path to the base .pslm model file (defaults to $XDG_CACHE_HOME/pg-plansight/models/plansight-summary-v1.pslm)"
    )]
    pub base_model: Option<PathBuf>,

    #[arg(
        long,
        help = "Initialize a tiny synthetic base model in memory for testing/CI without downloading a .pslm file"
    )]
    pub init_tiny: bool,

    #[arg(
        long,
        requires = "init_tiny",
        help = "Optionally save the initialized tiny synthetic base model to this .pslm path"
    )]
    pub save_base_model: Option<PathBuf>,

    #[arg(long, default_value_t = 4, help = "LoRA adapter rank r")]
    pub rank: usize,

    #[arg(long, default_value_t = 8.0, help = "LoRA scaling factor alpha")]
    pub alpha: f32,

    #[arg(long, default_value_t = 3, help = "Number of training epochs")]
    pub epochs: usize,

    #[arg(long, default_value_t = 3e-4, help = "Peak learning rate for AdamW")]
    pub lr: f32,

    #[arg(
        long,
        default_value_t = 256,
        help = "Maximum sequence length in tokens"
    )]
    pub max_seq_len: usize,

    #[arg(
        long,
        help = "Maximum number of unique queries to include in the training dataset"
    )]
    pub max_queries: Option<usize>,

    #[arg(
        long,
        default_value_t = 4,
        help = "Number of CPU threads to use for LoRA training"
    )]
    pub threads: usize,

    #[arg(
        long,
        default_value = DEFAULT_LOG_LINE_PREFIX,
        help = "PostgreSQL log_line_prefix used when parsing raw log files"
    )]
    pub log_line_prefix: String,

    #[arg(
        long,
        value_name = "NAME=OFFSET",
        help = "Meaning of a time zone abbreviation in raw log files, e.g. CST=+08:00"
    )]
    pub log_timezone: Option<pg_plansight_core::TimezoneResolver>,
}

#[cfg(not(feature = "llm-summary"))]
pub fn run_train(_args: TrainArgs) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "The `train` subcommand requires the `llm-summary` feature (enabled by default). \
         Rebuild with `--features llm-summary` (or default features).",
    ))
}

#[cfg(feature = "llm-summary")]
pub fn run_train(args: TrainArgs) -> io::Result<()> {
    imp::run_train(args)
}

#[cfg(feature = "llm-summary")]
mod imp {
    use super::TrainArgs;
    use crate::ui::LlmConfig;
    use pg_plansight_core::analysis::{
        AnalysisContext, WorkloadImpactContext, engine::AnalysisEngineBuilder,
    };
    use pg_plansight_core::checks::check_log_timezone;
    use pg_plansight_core::{
        AnalysisExport, DateFilter, LogFormat, LogLinePrefix, NodeType, ParseProgress,
        PostgreSQLLogParser, ProcessedQuery, TimezoneResolver, expand_files,
    };
    use pg_plansight_ml_llm::{
        BpeTokenizer, GroundingVerifier, LlmModel, LoraConfig, ModelConfig, TrainingExample,
        decode_pslm, encode_psla, serialize_plan_prompt, summarize_template, train_lora,
    };
    use std::collections::HashMap;
    use std::io::{self, Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn validate_train_args(args: &TrainArgs, out_path: &Path) -> io::Result<()> {
        if !(1..=64).contains(&args.rank) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--rank must be between 1 and 64 (got {})", args.rank),
            ));
        }
        if !args.alpha.is_finite() || args.alpha <= 0.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--alpha must be a finite number > 0.0 (got {})", args.alpha),
            ));
        }
        if !args.lr.is_finite() || args.lr <= 0.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--lr must be a finite number > 0.0 (got {})", args.lr),
            ));
        }
        if args.epochs < 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--epochs must be at least 1",
            ));
        }
        if args.threads < 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--threads must be at least 1",
            ));
        }
        if args.max_queries == Some(0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--max-queries must be at least 1",
            ));
        }
        if !(2..=16384).contains(&args.max_seq_len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "--max-seq-len must be between 2 and 16384 (got {})",
                    args.max_seq_len
                ),
            ));
        }
        if out_path.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--out path {} is an existing directory", out_path.display()),
            ));
        }
        if let Some(save_base) = &args.save_base_model
            && save_base.is_dir()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "--save-base-model path {} is an existing directory",
                    save_base.display()
                ),
            ));
        }
        Ok(())
    }

    fn looks_like_json_export(path: &Path) -> bool {
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            return true;
        }
        if path.extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("log")
                || ext.eq_ignore_ascii_case("gz")
                || ext.eq_ignore_ascii_case("bz2")
        }) {
            return false;
        }
        if let Ok(mut file) = std::fs::File::open(path) {
            let mut buf = [0u8; 64];
            if let Ok(n) = file.read(&mut buf)
                && let Some(&first) = buf[..n].iter().find(|b| !b.is_ascii_whitespace())
            {
                return first == b'{';
            }
        }
        false
    }

    fn merge_deduped_query(
        deduped: &mut HashMap<String, ProcessedQuery>,
        fingerprint: String,
        candidate: ProcessedQuery,
    ) {
        match deduped.entry(fingerprint) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(candidate);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let existing = slot.get();
                let candidate_better = candidate.statistics.count > existing.statistics.count
                    || (candidate.statistics.count == existing.statistics.count
                        && candidate.statistics.total_duration_ms
                            > existing.statistics.total_duration_ms);
                if candidate_better {
                    slot.insert(candidate);
                }
            }
        }
    }

    fn load_queries(
        inputs: &[PathBuf],
        log_line_prefix_str: &str,
        timezone: TimezoneResolver,
    ) -> io::Result<Vec<ProcessedQuery>> {
        for path in inputs {
            if !path.exists() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Input path not found: {}", path.display()),
                ));
            }
        }

        let mut expanded_inputs = expand_files(inputs);
        expanded_inputs.sort();
        if expanded_inputs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No input files found matching the provided --input path(s)",
            ));
        }

        let mut json_paths: Vec<PathBuf> = Vec::new();
        let mut raw_log_paths: Vec<PathBuf> = Vec::new();
        for path in expanded_inputs {
            if looks_like_json_export(&path) {
                json_paths.push(path);
            } else {
                raw_log_paths.push(path);
            }
        }

        let mut deduped: HashMap<String, ProcessedQuery> = HashMap::new();
        let mut total_skipped_redacted = 0usize;

        for path in &json_paths {
            let mut export = AnalysisExport::from_file(path).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Failed to load analysis export {}: {e}", path.display()),
                )
            })?;

            let mut skipped_redacted = 0usize;
            export.queries.retain(|q| {
                if q.plan.trim().is_empty() {
                    skipped_redacted += 1;
                    false
                } else {
                    true
                }
            });
            total_skipped_redacted += skipped_redacted;

            let mut loaded = export.to_processed_queries();
            let mut skipped_unparseable = 0usize;
            loaded.retain(|_, query| {
                let is_parse_fallback = matches!(
                    &query.representative_plan.parsed.root.node_type,
                    NodeType::Unknown(msg) if msg.contains("Failed to parse")
                );
                if is_parse_fallback {
                    skipped_unparseable += 1;
                    false
                } else {
                    true
                }
            });

            let skipped_total = skipped_redacted + skipped_unparseable;
            if skipped_total > 0 {
                eprintln!(
                    "Warning: skipped {} redacted/unparseable plan(s) in {} ({} redacted/empty, {} unparseable)",
                    skipped_total,
                    path.display(),
                    skipped_redacted,
                    skipped_unparseable
                );
            }

            println!(
                "Loaded {} unique query group(s) from {}",
                loaded.len(),
                path.display()
            );
            for (fp, query) in loaded {
                merge_deduped_query(&mut deduped, fp, query);
            }
        }

        if !raw_log_paths.is_empty() {
            let log_format = LogFormat {
                prefix: LogLinePrefix::parse(log_line_prefix_str)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?,
                timezone,
            };
            println!(
                "Parsing {} raw PostgreSQL log file(s)...",
                raw_log_paths.len()
            );
            let rx = PostgreSQLLogParser::parse_multiple_files_with_format_async(
                raw_log_paths,
                DateFilter::new(None, None),
                log_format,
            );
            let plans = loop {
                match rx.recv() {
                    Ok(ParseProgress::Progress { .. }) => {}
                    Ok(ParseProgress::Error {
                        file_path, error, ..
                    }) => {
                        eprintln!("  Error parsing {}: {}", file_path.display(), error);
                    }
                    Ok(ParseProgress::Complete { result }) => {
                        break result.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    }
                    Err(_) => {
                        return Err(io::Error::other("Parse channel closed unexpectedly"));
                    }
                }
            };
            println!(
                "Parsed {} plan(s) into {} unique query group(s)",
                plans.plan_count,
                plans.groups.len()
            );
            for (fp, query) in plans.groups {
                merge_deduped_query(&mut deduped, fp, query);
            }
        }

        if deduped.is_empty() && total_skipped_redacted > 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Redacted analysis.json exports omit execution plans and cannot be used for LoRA training",
            ));
        }

        let mut queries: Vec<ProcessedQuery> = deduped.into_values().collect();

        // Deterministic ordering: highest total DB time first.
        queries.sort_by(|a, b| {
            b.statistics
                .total_duration_ms
                .total_cmp(&a.statistics.total_duration_ms)
                .then_with(|| a.normalized_query().cmp(b.normalized_query()))
        });

        Ok(queries)
    }

    fn build_tiny_model(tokenizer: &BpeTokenizer, max_seq_len: usize) -> io::Result<LlmModel> {
        let cfg = ModelConfig {
            vocab_size: tokenizer.vocab_size() as u32,
            dim: 64,
            hidden_dim: 128,
            n_layers: 2,
            n_heads: 4,
            n_kv_heads: 2,
            max_seq_len: max_seq_len.max(256) as u32,
            rope_theta_bits: 10_000.0f32.to_bits(),
            rms_norm_eps_bits: 1e-5f32.to_bits(),
            bos_token_id: tokenizer.bos_id(),
            eos_token_id: tokenizer.eos_id(),
        };
        LlmModel::new_synthetic(cfg, 42).map_err(|e| {
            io::Error::other(format!(
                "Failed to initialize tiny synthetic base model: {e}"
            ))
        })
    }

    fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
        static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "plansight-lora.psla".to_string());
        let pid = std::process::id();

        let (tmp_path, mut file) = loop {
            let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".{file_name}.tmp.{pid}.{seq}");
            let candidate = match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
                _ => PathBuf::from(tmp_name),
            };
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => break (candidate, file),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        };

        let write_result = (|| -> io::Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }

    pub fn run_train(args: TrainArgs) -> io::Result<()> {
        let out_path = args
            .out
            .clone()
            .or_else(|| LlmConfig::default().resolve_lora_path())
            .unwrap_or_else(|| PathBuf::from("plansight-lora.psla"));

        validate_train_args(&args, &out_path)?;
        if let Some(timezone) = &args.log_timezone {
            for finding in check_log_timezone(timezone) {
                eprintln!("{}: {}", finding.severity.as_str(), finding.message);
            }
        }

        let mut queries = load_queries(
            &args.input,
            &args.log_line_prefix,
            args.log_timezone.clone().unwrap_or_default(),
        )?;
        if queries.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "No query plans found in the provided --input file(s)",
            ));
        }

        let total_db_time_ms: f64 = queries
            .iter()
            .map(|q| q.statistics.total_duration_ms)
            .filter(|t| t.is_finite() && *t > 0.0)
            .sum();

        if let Some(max_q) = args.max_queries {
            queries.truncate(max_q);
        }

        let engine = AnalysisEngineBuilder::new()
            .with_default_analyzers()
            .build();
        let verifier = GroundingVerifier::new();
        let tokenizer = BpeTokenizer::byte_level_default();

        let mut examples: Vec<TrainingExample> = Vec::with_capacity(queries.len());
        let mut skipped_ungrounded = 0usize;

        for query in &queries {
            let query_total = query.statistics.total_duration_ms;
            let total_time_share = if total_db_time_ms.is_finite()
                && total_db_time_ms > 0.0
                && query_total.is_finite()
            {
                (query_total / total_db_time_ms).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let workload_ctx = WorkloadImpactContext {
                execution_count: query.statistics.count as u64,
                mean_duration_ms: query.statistics.mean_duration_ms,
                p95_duration_ms: query.statistics.percentiles.p95,
                total_time_share,
            };
            let context = AnalysisContext::new()
                .with_query_duration(query.representative_plan.duration_ms)
                .with_workload_context(workload_ctx);
            let engine_result = engine.analyze(&query.representative_plan.parsed, &context);

            let prompt = serialize_plan_prompt(
                &query.representative_plan.parsed,
                &engine_result.combined_result,
                Some(&query.statistics),
            );
            let target = summarize_template(
                &query.representative_plan.parsed,
                &engine_result.combined_result,
            );
            let grounding = verifier.verify(
                &target,
                &query.representative_plan.parsed,
                &engine_result.combined_result,
            );
            if !grounding.strict_pass {
                skipped_ungrounded += 1;
                continue;
            }

            let prompt_tokens = tokenizer.encode(&prompt, true);
            let mut target_tokens = tokenizer.encode(&target, false);
            target_tokens.push(tokenizer.eos_id());
            examples.push(TrainingExample {
                prompt_tokens,
                target_tokens,
            });
        }

        if examples.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "No grounded training examples could be built ({} skipped by grounding verifier)",
                    skipped_ungrounded
                ),
            ));
        }

        println!(
            "Prepared {} grounded training example(s) ({} skipped)",
            examples.len(),
            skipped_ungrounded
        );

        let mut hint_base_model: Option<PathBuf> = None;
        let model = if args.init_tiny {
            println!("Initializing tiny synthetic base model in memory...");
            let m = build_tiny_model(&tokenizer, args.max_seq_len)?;
            if let Some(save_path) = &args.save_base_model {
                let pslm_buf = m
                    .to_pslm()
                    .map_err(|e| io::Error::other(format!("Failed to encode .pslm: {e}")))?;
                atomic_write(save_path, pslm_buf.as_slice())?;
                println!(
                    "Saved tiny base model to {} ({} bytes)",
                    save_path.display(),
                    pslm_buf.len()
                );
                hint_base_model = Some(save_path.clone());
            }
            m
        } else {
            let model_path = args
                .base_model
                .clone()
                .or_else(|| LlmConfig::default().resolve_model_path())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "Could not resolve base .pslm model path; pass --base-model <PATH> or --init-tiny",
                    )
                })?;
            if !model_path.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "Base model file not found at {}. Pass --base-model <PATH> or use --init-tiny for testing.",
                        model_path.display()
                    ),
                ));
            }
            if let Some(explicit_base) = &args.base_model {
                hint_base_model = Some(explicit_base.clone());
            }
            println!("Loading base model from {}...", model_path.display());
            let bytes = std::fs::read(&model_path)?;
            let pslm = decode_pslm(&bytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Failed to decode .pslm {}: {e}", model_path.display()),
                )
            })?;
            LlmModel::from_pslm(&pslm).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Failed to load LlmModel {}: {e}", model_path.display()),
                )
            })?
        };

        let lora_cfg = LoraConfig {
            rank: args.rank,
            alpha: args.alpha,
            learning_rate: args.lr,
            epochs: args.epochs,
            max_seq_len: args.max_seq_len,
            ..LoraConfig::default()
        };

        let threads = args.threads;
        println!(
            "Training LoRA adapter (rank={}, alpha={}, epochs={}, lr={}, max_seq_len={}, threads={})...",
            lora_cfg.rank,
            lora_cfg.alpha,
            lora_cfg.epochs,
            lora_cfg.learning_rate,
            lora_cfg.max_seq_len,
            threads
        );

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|idx| format!("plansight-train-{idx}"))
            .build()
            .map_err(|e| io::Error::other(format!("Failed to build training thread pool: {e}")))?;

        let (adapter, report) = pool
            .install(|| {
                let mut epoch_loss_sum = 0.0f64;
                let mut epoch_steps = 0usize;
                train_lora(&model, &examples, &lora_cfg, None, |progress| {
                    epoch_loss_sum += progress.loss as f64;
                    epoch_steps += 1;
                    let steps_per_epoch =
                        (progress.total_steps / progress.total_epochs.max(1)).max(1);
                    if progress.step.is_multiple_of(steps_per_epoch) {
                        println!(
                            "  Epoch {}/{}: loss={:.4}, lr={:.6}",
                            progress.epoch + 1,
                            progress.total_epochs,
                            epoch_loss_sum / (epoch_steps as f64),
                            progress.learning_rate
                        );
                        epoch_loss_sum = 0.0;
                        epoch_steps = 0;
                    }
                })
            })
            .map_err(|e| io::Error::other(format!("LoRA training failed: {e}")))?;

        let psla_bytes = encode_psla(&adapter);
        atomic_write(&out_path, &psla_bytes)?;

        println!("LoRA training complete:");
        println!("  - Examples used:    {}", report.examples_used);
        println!("  - Trainable params: {}", report.trainable_params);
        println!(
            "  - Loss:             {:.4} -> {:.4}",
            report.initial_loss, report.final_loss
        );
        println!(
            "  - Adapter saved:    {} ({} bytes)",
            out_path.display(),
            psla_bytes.len()
        );
        if let Some(base_path) = hint_base_model {
            println!(
                "Use with: pg-plansight --model-path {} --lora-path {}",
                base_path.display(),
                out_path.display()
            );
        } else {
            println!("Use with: pg-plansight --lora-path {}", out_path.display());
        }

        Ok(())
    }
}
