//! End-to-end tests that drive the actual `pg-plansight` binary (via
//! CARGO_BIN_EXE), so main.rs's argument parsing, date-filter wiring, and the
//! non-interactive export path are exercised as shipped — not reimplemented in
//! test helpers that can drift from the real code.

use std::path::PathBuf;
use std::process::Command;

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_pg-plansight"))
}

fn fixture_log(dir: &std::path::Path) -> PathBuf {
    let log = "2025-01-15 10:00:00.000 UTC [1] LOG:  duration: 10.0 ms  plan:\n\tQuery Text: SELECT 1\n\tResult  (cost=0.00..0.01 rows=1 width=4)\n2025-01-15 11:00:00.000 UTC [1] LOG:  duration: 20.0 ms  plan:\n\tQuery Text: SELECT 2\n\tResult  (cost=0.00..0.02 rows=1 width=4)\n2025-01-15 11:00:01.000 UTC [1] LOG:  done\n";
    let path = dir.join("e2e.log");
    std::fs::write(&path, log).unwrap();
    path
}

#[test]
fn export_mode_writes_valid_export_json() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = fixture_log(dir.path());
    let out_path = dir.path().join("analysis.json");

    let output = binary()
        .arg(&log_path)
        .arg("--export")
        .arg(&out_path)
        .output()
        .expect("binary must run");

    assert!(
        output.status.success(),
        "export run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let exported: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap())
            .expect("export must be valid JSON");
    // SELECT 1 / SELECT 2 normalize to the same shape: one group, two runs.
    assert_eq!(exported["query_count"], 1);
    assert_eq!(exported["execution_count"], 2);
}

#[test]
fn export_with_since_filter_limits_entries() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = fixture_log(dir.path());
    let out_path = dir.path().join("filtered.json");

    let output = binary()
        .arg(&log_path)
        .arg("--since")
        .arg("2025-01-15T10:30:00")
        .arg("--export")
        .arg(&out_path)
        .output()
        .expect("binary must run");

    assert!(output.status.success());
    let exported: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
    assert_eq!(
        exported["execution_count"], 1,
        "--since must exclude the earlier entry"
    );
}

#[test]
fn export_without_log_files_fails() {
    let output = binary()
        .arg("--export")
        .arg("/tmp/x.json")
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[test]
fn import_conflicts_with_log_files() {
    let output = binary()
        .arg("some.log")
        .arg("--import")
        .arg("analysis.json")
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "--import combined with log files must be rejected"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be used with") || stderr.contains("conflicts"),
        "expected a clap conflict error, got: {stderr}"
    );
}

#[test]
fn import_conflicts_with_export() {
    let output = binary()
        .arg("--import")
        .arg("a.json")
        .arg("--export")
        .arg("b.json")
        .output()
        .unwrap();
    assert!(!output.status.success());
}

fn database_log(dir: &std::path::Path) -> PathBuf {
    let log = "2025-01-15 10:00:00.000 UTC [1] alice@shop LOG:  duration: 10.0 ms  plan:\n\tQuery Text: SELECT * FROM t WHERE id = 1\n\tResult  (cost=0.00..0.01 rows=1 width=4)\n2025-01-15 10:00:01.000 UTC [2] bob@crm LOG:  duration: 20.0 ms  plan:\n\tQuery Text: SELECT * FROM t WHERE id = 2\n\tResult  (cost=0.00..0.01 rows=1 width=4)\n2025-01-15 10:00:02.000 UTC [2] bob@crm LOG:  done\n";
    let path = dir.join("db.log");
    std::fs::write(&path, log).unwrap();
    path
}

#[test]
fn log_line_prefix_with_database_splits_the_export_per_database() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = database_log(dir.path());
    let out_path = dir.path().join("per-db.json");

    let output = binary()
        .arg(&log_path)
        .args(["--log-line-prefix", "%m [%p] %q%u@%d "])
        .arg("--export")
        .arg(&out_path)
        .output()
        .expect("binary must run");

    assert!(output.status.success());
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("warning"),
        "a prefix with %d must not warn"
    );
    let exported: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
    let queries = exported["queries"].as_array().unwrap();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0]["query_hash"], queries[1]["query_hash"]);
    let mut databases: Vec<_> = queries
        .iter()
        .map(|q| q["database"].as_str().unwrap().to_string())
        .collect();
    databases.sort();
    assert_eq!(databases, ["crm", "shop"]);
}

#[test]
fn log_timezone_sets_the_meaning_of_an_abbreviation() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("china.log");
    let log = std::fs::read_to_string(database_log(dir.path())).unwrap();
    std::fs::write(&log_path, log.replace("UTC", "CST")).unwrap();
    let out_path = dir.path().join("china.json");
    let run = |args: &[&str]| {
        binary()
            .arg(&log_path)
            .args(args)
            .arg("--export")
            .arg(&out_path)
            .output()
            .expect("binary must run")
    };
    let first_execution = || {
        let text = std::fs::read_to_string(&out_path).unwrap();
        let exported: serde_json::Value = serde_json::from_str(&text).unwrap();
        exported["analysis_period"]["start"].clone()
    };

    assert!(run(&[]).status.success());
    assert_eq!(first_execution(), "2025-01-15T16:00:00Z");

    assert!(run(&["--log-timezone", "CST=+08:00"]).status.success());
    assert_eq!(first_execution(), "2025-01-15T02:00:00Z");

    // The time filter uses the corrected times.
    let since = [
        "--log-timezone",
        "CST=+08:00",
        "--since",
        "2025-01-15 12:00:00",
    ];
    assert!(run(&since).status.success());
    let text = std::fs::read_to_string(&out_path).unwrap();
    let exported: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(exported["query_count"], 0);

    // `GMT=+00:00` in the documented example is correct, `UTC=+03:00` rarely is.
    let output = run(&["--log-timezone", "GMT=+00:00,IST=+01:00"]);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("times marked"));
    let output = run(&["--log-timezone", "UTC=+03:00"]);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("times marked UTC"));

    let output = run(&["--log-timezone", "Asia/Shanghai"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("CST=+08:00"));

    // The extension stores times in UTC, so the option has no effect there.
    let output = binary()
        .args([
            "--pg-dsn",
            "host=/nonexistent",
            "--log-timezone",
            "CST=+08:00",
        ])
        .output()
        .expect("binary must run");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
}

#[test]
fn default_prefix_warns_that_databases_are_unknown_and_keeps_one_group() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = database_log(dir.path());
    let out_path = dir.path().join("no-db.json");

    let output = binary()
        .arg(&log_path)
        .arg("--export")
        .arg(&out_path)
        .output()
        .expect("binary must run");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("warning: log_line_prefix"));
    let exported: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
    assert_eq!(exported["query_count"], 1);
    assert!(exported["queries"][0].get("database").is_none());
}

#[test]
fn a_prefix_without_a_leading_timestamp_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = database_log(dir.path());
    let output = binary()
        .arg(&log_path)
        .args(["--log-line-prefix", "%p %m %d "])
        .arg("--export")
        .arg(dir.path().join("x.json"))
        .output()
        .expect("binary must run");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("error:"));
}

fn stderr_of(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn an_unreadable_input_fails_the_export_but_keeps_the_readable_files() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = fixture_log(dir.path());
    // A truncated gzip stream opens and then fails while it is read. (A
    // permission error cannot be tested as root.)
    let broken = dir.path().join("broken.log.gz");
    std::fs::write(&broken, [0x1f, 0x8b, 0x08, 0x00, 0x00]).unwrap();
    let missing = dir.path().join("missing.log");
    let out_path = dir.path().join("partial.json");

    let output = binary()
        .args([&log_path, &broken, &missing])
        .arg("--export")
        .arg(&out_path)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = stderr_of(&output);
    assert!(stderr.contains("broken.log.gz"), "{stderr}");
    assert!(stderr.contains("missing.log"), "{stderr}");
    assert!(
        stderr.contains("2 log path(s) could not be read"),
        "{stderr}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Successfully"));
    let exported: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
    assert_eq!(exported["execution_count"], 2);
}

#[test]
fn nothing_is_exported_when_no_file_can_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let broken = dir.path().join("broken.log.gz");
    std::fs::write(&broken, [0x1f, 0x8b, 0x08, 0x00, 0x00]).unwrap();
    let out_path = dir.path().join("none.json");
    let output = binary()
        .arg(&broken)
        .arg("--export")
        .arg(&out_path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!out_path.exists());
}

#[test]
fn a_file_that_is_not_a_postgres_log_fails_and_a_quiet_log_warns() {
    let dir = tempfile::tempdir().unwrap();
    let export = |content: &str| {
        let log = dir.path().join("in.log");
        std::fs::write(&log, content).unwrap();
        binary()
            .arg(&log)
            .arg("--export")
            .arg(dir.path().join("out.json"))
            .output()
            .unwrap()
    };

    let output = export("[1] LOG:  duration: 1.0 ms  plan:\n");
    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("does not look like a PostgreSQL log"));

    let output = export("2025-01-15 10:00:00.000 UTC [1] LOG:  ready\n");
    assert!(output.status.success());
    assert!(stderr_of(&output).contains("no auto_explain plans"));
}

#[test]
fn an_unusable_export_target_is_reported_with_its_cause_before_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = fixture_log(dir.path());
    let not_a_bundle = dir.path().join("backups");
    std::fs::create_dir(&not_a_bundle).unwrap();
    for (target, cause) in [
        (dir.path().join("missing/a.json"), "No such file"),
        (not_a_bundle, "not a .plansight bundle"),
    ] {
        let output = binary()
            .arg(&log_path)
            .arg("--export")
            .arg(&target)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = stderr_of(&output);
        assert!(stderr.contains(cause), "{stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("Parsing"));
    }
}

#[test]
fn the_last_progress_line_counts_every_plan() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = fixture_log(dir.path());
    let output = binary()
        .arg(&log_path)
        .arg("--export")
        .arg(dir.path().join("a.json"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("(2 queries total)"), "{stdout}");
    assert!(stdout.contains("Parsed 2 query plans"), "{stdout}");
}

#[test]
fn importing_a_log_file_points_to_the_right_option() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = fixture_log(dir.path());
    let output = binary().arg("--import").arg(&log_path).output().unwrap();
    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("without --import"));
}

#[test]
fn a_missing_log_file_is_an_error_without_export_too() {
    let output = binary().arg("/nonexistent/pg.log").output().unwrap();
    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("cannot read /nonexistent/pg.log"));
}

#[test]
fn a_connection_error_names_its_cause_and_the_dsn_can_come_from_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let output = binary()
        .args(["pull", "--out"])
        .arg(dir.path().join("x.plansight"))
        // Port 1 is reserved, so nothing listens there.
        .env(
            "PG_PLANSIGHT_DSN",
            "host=127.0.0.1 port=1 user=me sslmode=disable",
        )
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("cannot connect to PostgreSQL: "),
        "{stderr}"
    );
    assert!(stderr.contains("refused"), "{stderr}");
}

#[test]
fn every_query_and_diff_option_has_help_text() {
    for subcommand in ["query", "diff"] {
        let output = binary().args([subcommand, "-h"]).output().unwrap();
        let help = String::from_utf8_lossy(&output.stdout).into_owned();
        for line in help.lines().filter(|l| l.trim_start().starts_with("--")) {
            // clap separates an option from its text with two or more spaces.
            let text = line.trim_start().split_once("  ").map(|(_, t)| t.trim());
            assert!(text.is_some_and(|t| t.len() > 5), "no help: {line}");
        }
    }
}

#[test]
fn version_prints_the_name_of_the_binary() {
    let output = binary().arg("--version").output().unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("pg-plansight "));
}

#[test]
fn a_connection_that_can_be_unencrypted_warns_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let pull = |dsn: &str| {
        let output = binary()
            .args(["pull", "--pg-dsn", dsn, "--out"])
            .arg(dir.path().join("x.plansight"))
            .output()
            .unwrap();
        stderr_of(&output)
    };
    // 0.0.0.0 is not a loopback address, but it reaches this machine, so the
    // connection is refused at once.
    let stderr = pull("host=0.0.0.0 port=1 user=me sslmode=disable");
    assert!(
        stderr.contains("warning: The connection to 0.0.0.0 can be unencrypted"),
        "{stderr}"
    );
    let stderr = pull("host=127.0.0.1 port=1 user=me sslmode=disable");
    assert!(!stderr.contains("unencrypted"), "{stderr}");
}
