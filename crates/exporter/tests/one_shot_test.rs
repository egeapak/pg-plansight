//! `process` and `process-rest` must not mark logs as read unless their metrics
//! were delivered. These tests run the real binary.

use pg_plansight_exporter::StateManager;
use std::path::Path;
use std::process::{Command, Output};

const LOG: &str = "2025-01-15 10:00:00.000 UTC [1] LOG:  duration: 10.0 ms  plan:\n\
    \tQuery Text: SELECT 1\n\
    \tResult  (cost=0.00..0.01 rows=1 width=4)\n\
    2025-01-15 10:00:01.000 UTC [1] LOG:  checkpoint starting: time\n";

/// Run a one-shot command on a fresh log and state database in `dir`.
fn run(dir: &Path, command: &str, metrics: &str) -> Output {
    let log = dir.join("pg.log");
    std::fs::write(&log, LOG).unwrap();
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\n[log_parsing]\nlog_paths = []\n[metrics]\n{metrics}\n\
             [state]\ndatabase_path = {:?}\n",
            dir.join("state.db")
        ),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_pg-plansight-exporter"))
        .arg("--config")
        .arg(&config)
        .args([command, "--logs"])
        .arg(&log)
        .output()
        .unwrap()
}

#[test]
fn prometheus_only_is_refused_before_the_state_database_exists() {
    for command in ["process", "process-rest"] {
        let dir = tempfile::tempdir().unwrap();
        let output = run(dir.path(), command, "backends = [\"prometheus\"]");
        assert!(!output.status.success(), "{command} must fail");
        assert!(!dir.path().join("state.db").exists(), "{command}");
    }
}

#[cfg(feature = "opentelemetry")]
#[test]
fn an_unreachable_collector_leaves_the_logs_unread() {
    // A port that was free a moment ago refuses the connection.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let metrics = format!(
        "backends = [\"opentelemetry\"]\n[metrics.opentelemetry]\n\
         endpoint = \"http://127.0.0.1:{port}\""
    );
    for command in ["process", "process-rest"] {
        let dir = tempfile::tempdir().unwrap();
        let output = run(dir.path(), command, &metrics);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{command} must fail: {stderr}");
        assert!(stderr.contains("not delivered"), "{command}: {stderr}");

        let state = StateManager::new(dir.path().join("state.db"));
        let files = state.get_all_file_states().unwrap();
        assert!(files.is_empty(), "{command} marked logs as read: {files:?}");
    }
}
