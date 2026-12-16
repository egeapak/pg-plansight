//! End-to-end tests for `pg-plansight train` driving the real binary via `CARGO_BIN_EXE`.

use std::path::PathBuf;
use std::process::Command;

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_pg-plansight"))
}

fn synthetic_auto_explain_log(dir: &std::path::Path) -> PathBuf {
    let log = "\
2025-01-15 10:00:00.000 UTC [101] LOG:  duration: 420.500 ms  plan:
\tQuery Text: SELECT * FROM orders WHERE status = 'pending'
\tSeq Scan on orders  (cost=0.00..15000.00 rows=250000 width=64) (actual time=0.120..418.200 rows=250000 loops=1)
\t  Filter: (status = 'pending'::text)
\t  Rows Removed by Filter: 750000
2025-01-15 10:01:00.000 UTC [102] LOG:  duration: 185.200 ms  plan:
\tQuery Text: SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer_id ORDER BY o.created_at DESC LIMIT 50
\tLimit  (cost=4200.00..4200.12 rows=50 width=48) (actual time=184.500..184.900 rows=50 loops=1)
\t  ->  Sort  (cost=4200.00..4325.00 rows=50000 width=48) (actual time=184.490..184.800 rows=50 loops=1)
\t        Sort Key: o.created_at DESC
\t        Sort Method: external merge  Disk: 4096kB
\t        ->  Seq Scan on orders o  (cost=0.00..2100.00 rows=50000 width=48) (actual time=0.050..80.000 rows=50000 loops=1)
2025-01-15 10:02:00.000 UTC [102] LOG:  done
";
    let path = dir.join("workload.log");
    std::fs::write(&path, log).expect("write synthetic auto_explain log");
    path
}

#[cfg(feature = "llm-summary")]
#[test]
fn train_lora_from_exported_analysis_json_produces_valid_psla() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = synthetic_auto_explain_log(dir.path());
    let export_path = dir.path().join("analysis.json");
    let adapter_path = dir.path().join("nested").join("adapter.psla");
    let base_model_path = dir.path().join("tiny-base.pslm");

    // 1. Export synthetic auto_explain log via `pg-plansight --export`.
    let export_out = binary()
        .arg(&log_path)
        .arg("--export")
        .arg(&export_path)
        .output()
        .expect("export binary must run");
    assert!(
        export_out.status.success(),
        "export failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&export_out.stdout),
        String::from_utf8_lossy(&export_out.stderr)
    );
    assert!(export_path.is_file(), "analysis.json must be written");

    // 2. Train LoRA adapter from the exported analysis.json with --init-tiny.
    let train_out = binary()
        .args(["train", "--input"])
        .arg(&export_path)
        .args([
            "--init-tiny",
            "--epochs",
            "3",
            "--rank",
            "4",
            "--threads",
            "2",
        ])
        .arg("--save-base-model")
        .arg(&base_model_path)
        .arg("--out")
        .arg(&adapter_path)
        .output()
        .expect("train binary must run");

    let stdout = String::from_utf8_lossy(&train_out.stdout);
    let stderr = String::from_utf8_lossy(&train_out.stderr);
    assert!(
        train_out.status.success(),
        "train command failed:\nstdout: {stdout}\nstderr: {stderr}"
    );

    // 3. Verify output reports per-epoch loss and summary.
    assert!(
        stdout.contains("Epoch 1/3:") && stdout.contains("Epoch 3/3:"),
        "expected per-epoch loss output, got:\n{stdout}"
    );
    assert!(
        stdout.contains("Loss:") && stdout.contains("->"),
        "expected initial -> final loss summary, got:\n{stdout}"
    );
    assert!(
        stdout.contains("pg-plansight --model-path") && stdout.contains("--lora-path"),
        "expected usage hint with --model-path and --lora-path in stdout, got:\n{stdout}"
    );

    // 4. Verify .psla exists, decodes cleanly, and attaches to the saved base .pslm.
    assert!(adapter_path.is_file(), "adapter.psla must exist");
    let psla_bytes = std::fs::read(&adapter_path).expect("read adapter.psla");
    let adapter = pg_plansight_ml_llm::lora::decode_psla(&psla_bytes)
        .expect("adapter.psla must decode cleanly");
    assert_eq!(adapter.rank, 4);
    assert!(adapter.num_trainable_params() > 0);

    let pslm_bytes = std::fs::read(&base_model_path).expect("read tiny-base.pslm");
    let pslm = pg_plansight_ml_llm::decode_pslm(&pslm_bytes).expect("decode tiny-base.pslm");
    let mut model = pg_plansight_ml_llm::LlmModel::from_pslm(&pslm).expect("load tiny LlmModel");
    model
        .set_lora(Some(adapter))
        .expect("trained adapter must validate and attach to base model");
    assert!(model.has_lora());
}

#[cfg(feature = "llm-summary")]
#[test]
fn train_lora_from_raw_log_file_produces_valid_psla() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = synthetic_auto_explain_log(dir.path());
    let adapter_path = dir.path().join("raw-log-adapter.psla");

    let train_out = binary()
        .args(["train", "--input"])
        .arg(&log_path)
        .args([
            "--init-tiny",
            "--epochs",
            "2",
            "--rank",
            "4",
            "--threads",
            "2",
        ])
        .arg("--out")
        .arg(&adapter_path)
        .output()
        .expect("train binary must run");

    assert!(
        train_out.status.success(),
        "train on raw log failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&train_out.stdout),
        String::from_utf8_lossy(&train_out.stderr)
    );

    let psla_bytes = std::fs::read(&adapter_path).expect("read raw-log-adapter.psla");
    let adapter = pg_plansight_ml_llm::lora::decode_psla(&psla_bytes)
        .expect("raw-log-adapter.psla must decode cleanly");
    assert_eq!(adapter.rank, 4);
}

#[cfg(feature = "llm-summary")]
#[test]
fn train_succeeds_with_model_and_lora_env_vars_set() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = synthetic_auto_explain_log(dir.path());
    let base_model_path = dir.path().join("env-base.pslm");
    let adapter_init_path = dir.path().join("env-init.psla");
    let adapter_env_path = dir.path().join("env-from-base.psla");

    // 1. Even with PG_PLANSIGHT_MODEL_PATH and PG_PLANSIGHT_LORA_PATH set in the
    //    environment, `pg-plansight train` must not fail with a clap conflict.
    let first = binary()
        .env(
            "PG_PLANSIGHT_MODEL_PATH",
            "/nonexistent/ignored-by-init-tiny.pslm",
        )
        .env("PG_PLANSIGHT_LORA_PATH", "/nonexistent/ignored-lora.psla")
        .args(["train", "--input"])
        .arg(&log_path)
        .args([
            "--init-tiny",
            "--epochs",
            "1",
            "--rank",
            "4",
            "--threads",
            "1",
        ])
        .arg("--save-base-model")
        .arg(&base_model_path)
        .arg("--out")
        .arg(&adapter_init_path)
        .output()
        .expect("train binary must run");
    assert!(
        first.status.success(),
        "train with env vars + --init-tiny failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(base_model_path.is_file());

    // 2. PG_PLANSIGHT_MODEL_PATH also feeds TrainArgs::base_model directly.
    let second = binary()
        .env("PG_PLANSIGHT_MODEL_PATH", &base_model_path)
        .env("PG_PLANSIGHT_LORA_PATH", &adapter_init_path)
        .args(["train", "--input"])
        .arg(&log_path)
        .args(["--epochs", "1", "--rank", "4", "--threads", "1"])
        .arg("--out")
        .arg(&adapter_env_path)
        .output()
        .expect("train binary must run");
    assert!(
        second.status.success(),
        "train using PG_PLANSIGHT_MODEL_PATH failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(adapter_env_path.is_file());
}

#[cfg(feature = "llm-summary")]
#[test]
fn train_rejects_invalid_cli_args_upfront() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = synthetic_auto_explain_log(dir.path());
    let save_base_path = dir.path().join("should-not-be-created.pslm");
    let existing_dir_out = dir.path().join("out-is-a-dir");
    std::fs::create_dir(&existing_dir_out).unwrap();

    let cases: &[(&[&str], &str)] = &[
        (&["--rank", "0"], "--rank"),
        (&["--alpha", "NaN"], "--alpha"),
        (&["--max-queries", "0"], "--max-queries"),
        (&["--threads", "0"], "--threads"),
        (&["--epochs", "0"], "--epochs"),
    ];

    for (extra_args, expected_flag) in cases {
        let out = binary()
            .args(["train", "--input"])
            .arg(&log_path)
            .arg("--init-tiny")
            .arg("--save-base-model")
            .arg(&save_base_path)
            .args(*extra_args)
            .output()
            .expect("train binary must run");
        assert!(
            !out.status.success(),
            "expected failure for args {extra_args:?}, got success"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_flag),
            "expected stderr to mention {expected_flag}, got: {stderr}"
        );
        assert!(
            !save_base_path.exists(),
            "--save-base-model must not be written when args {extra_args:?} are invalid"
        );
    }

    // Also reject --out pointing to an existing directory.
    let dir_out = binary()
        .args(["train", "--input"])
        .arg(&log_path)
        .arg("--init-tiny")
        .arg("--out")
        .arg(&existing_dir_out)
        .output()
        .expect("train binary must run");
    assert!(!dir_out.status.success());
    let stderr = String::from_utf8_lossy(&dir_out.stderr);
    assert!(
        stderr.contains("directory"),
        "expected directory error for --out, got: {stderr}"
    );
}

#[cfg(feature = "llm-summary")]
#[test]
fn train_rejects_redacted_analysis_json_export() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = synthetic_auto_explain_log(dir.path());
    let redacted_path = dir.path().join("redacted.json");
    let adapter_path = dir.path().join("redacted.psla");

    let export_out = binary()
        .arg(&log_path)
        .arg("--export")
        .arg(&redacted_path)
        .arg("--redact")
        .output()
        .expect("export --redact binary must run");
    assert!(
        export_out.status.success(),
        "export --redact failed:\nstderr: {}",
        String::from_utf8_lossy(&export_out.stderr)
    );

    let train_out = binary()
        .args(["train", "--input"])
        .arg(&redacted_path)
        .args(["--init-tiny", "--epochs", "1", "--threads", "1"])
        .arg("--out")
        .arg(&adapter_path)
        .output()
        .expect("train binary must run");
    assert!(!train_out.status.success());
    let stderr = String::from_utf8_lossy(&train_out.stderr);
    assert!(
        stderr.contains(
            "Redacted analysis.json exports omit execution plans and cannot be used for LoRA training"
        ),
        "expected clear redacted-export error, got: {stderr}"
    );
    assert!(!adapter_path.exists());
}

#[cfg(feature = "llm-summary")]
#[test]
fn train_deduplicates_queries_across_multiple_inputs_and_mixed_directory() {
    let dir = tempfile::tempdir().unwrap();
    let inputs_dir = dir.path().join("mixed_inputs");
    std::fs::create_dir(&inputs_dir).unwrap();

    let log_path = synthetic_auto_explain_log(&inputs_dir);
    let export_path = inputs_dir.join("analysis.json");
    let adapter_path = dir.path().join("dedup.psla");

    let export_out = binary()
        .arg(&log_path)
        .arg("--export")
        .arg(&export_path)
        .output()
        .expect("export binary must run");
    assert!(export_out.status.success());

    // Pass the directory containing BOTH workload.log and analysis.json (same 2 queries).
    let train_out = binary()
        .args(["train", "--input"])
        .arg(&inputs_dir)
        .args([
            "--init-tiny",
            "--epochs",
            "1",
            "--rank",
            "4",
            "--threads",
            "1",
        ])
        .arg("--out")
        .arg(&adapter_path)
        .output()
        .expect("train binary must run");

    let stdout = String::from_utf8_lossy(&train_out.stdout);
    let stderr = String::from_utf8_lossy(&train_out.stderr);
    assert!(
        train_out.status.success(),
        "train on mixed directory failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("Examples used:    2"),
        "expected deduplicated count of 2 unique queries, got:\n{stdout}"
    );
}

#[cfg(not(feature = "llm-summary"))]
#[test]
fn train_subcommand_reports_missing_llm_summary_feature() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = synthetic_auto_explain_log(dir.path());

    let output = binary()
        .args(["train", "--input"])
        .arg(&log_path)
        .arg("--init-tiny")
        .output()
        .expect("binary must run");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("llm-summary"),
        "expected helpful llm-summary feature error, got: {stderr}"
    );
}
