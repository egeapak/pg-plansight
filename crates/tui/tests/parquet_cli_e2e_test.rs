use std::fs;
use std::process::Command;
use tempfile::TempDir;

const SAMPLE_LOG_1: &str = "\
2026-06-01 12:00:01.000 UTC [100] alice@shop LOG:  duration: 15.000 ms  plan:
\tQuery Text: SELECT * FROM orders WHERE email = 'alice@example.com'
\tSeq Scan on orders  (cost=0.00..10.00 rows=100 width=32) (actual time=0.100..15.000 rows=100 loops=1)
\t  Filter: (email = 'alice@example.com'::text)
2026-06-01 12:05:01.000 UTC [101] bob@billing LOG:  duration: 50.000 ms  plan:
\tQuery Text: SELECT * FROM invoices WHERE id = 7
\tIndex Scan using invoices_pkey on invoices  (cost=0.29..8.31 rows=1 width=20) (actual time=0.050..50.000 rows=1 loops=1)
\t  Index Cond: (id = 7)
";

const SAMPLE_LOG_2: &str = "\
2026-06-01 13:00:01.000 UTC [200] alice@shop LOG:  duration: 45.000 ms  plan:
\tQuery Text: SELECT * FROM orders WHERE email = 'bob@example.com'
\tSeq Scan on orders  (cost=0.00..10.00 rows=100 width=32) (actual time=0.100..45.000 rows=100 loops=1)
\t  Filter: (email = 'bob@example.com'::text)
";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pg-plansight")
}

#[test]
fn cli_auto_detects_parquet_bundle_and_supports_query_index_and_diff() {
    let dir = TempDir::new().unwrap();
    let log1 = dir.path().join("log1.log");
    let log2 = dir.path().join("log2.log");
    fs::write(&log1, SAMPLE_LOG_1).unwrap();
    fs::write(&log2, SAMPLE_LOG_2).unwrap();

    let bundle1 = dir.path().join("run1.plansight");
    let bundle2 = dir.path().join("run2.plansight");

    // 1. Export auto-detects Parquet bundle for .plansight (with executions enabled by default)
    let out1 = Command::new(bin())
        .args([
            "--log-line-prefix",
            "%m [%p] %q%u@%d ",
            "--export",
            bundle1.to_str().unwrap(),
            log1.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "bundle1 export failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(bundle1.join("manifest.json").is_file());
    assert!(bundle1.join("statements.parquet").is_file());
    assert!(bundle1.join("histograms.parquet").is_file());
    assert!(bundle1.join("executions.parquet").is_file());
    assert!(bundle1.join("index.sqlite").is_file());

    let out2 = Command::new(bin())
        .args([
            "--log-line-prefix",
            "%m [%p] %q%u@%d ",
            "--export",
            bundle2.to_str().unwrap(),
            log2.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out2.status.success());

    // 2. `query` subcommand with FTS + db filter + JSON output
    let q_out = Command::new(bin())
        .args([
            "query",
            bundle1.to_str().unwrap(),
            "--q",
            "orders db:shop",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        q_out.status.success(),
        "query failed: {}",
        String::from_utf8_lossy(&q_out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&q_out.stdout).unwrap();
    assert_eq!(parsed.as_array().unwrap().len(), 1);
    assert_eq!(parsed[0]["database"], "shop");

    // 3. `index --rebuild` succeeds cleanly
    let idx_out = Command::new(bin())
        .args(["index", bundle1.to_str().unwrap(), "--rebuild"])
        .output()
        .unwrap();
    assert!(idx_out.status.success());

    // 4. `diff` subcommand detects +200% regression on orders query
    let diff_out = Command::new(bin())
        .args([
            "diff",
            bundle1.to_str().unwrap(),
            bundle2.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        diff_out.status.success(),
        "diff failed: {}",
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let diff_json: serde_json::Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    let arr = diff_json.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    let regressed = arr.iter().find(|r| r["database"] == "shop").unwrap();
    assert_eq!(regressed["diff_status"], "Regressed");
}
