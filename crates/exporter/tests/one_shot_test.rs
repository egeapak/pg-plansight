//! `process` and `process-rest` must not mark logs as read unless their metrics
//! were delivered. These tests run the real binary.

use std::path::Path;
use std::process::Command;

const LOG: &str = "2025-01-15 10:00:00.000 UTC [1] LOG:  duration: 10.0 ms  plan:\n\
    \tQuery Text: SELECT 1\n\
    \tResult  (cost=0.00..0.01 rows=1 width=4)\n\
    2025-01-15 10:00:01.000 UTC [1] LOG:  checkpoint starting: time\n";

/// A one-shot command on a fresh log and state database in `dir`.
fn one_shot(dir: &Path, command: &str, metrics: &str) -> Command {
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_pg-plansight-exporter"));
    child
        .arg("--config")
        .arg(&config)
        .args([command, "--logs"])
        .arg(&log);
    child
}

#[cfg(feature = "opentelemetry")]
fn otel(address: impl std::fmt::Display) -> String {
    format!(
        "backends = [\"opentelemetry\"]\n[metrics.opentelemetry]\n\
         endpoint = \"http://{address}\""
    )
}

#[cfg(feature = "opentelemetry")]
fn assert_logs_unread(dir: &Path, command: &str) {
    let state = pg_plansight_exporter::StateManager::new(dir.join("state.db"));
    let files = state.get_all_file_states().unwrap();
    assert!(files.is_empty(), "{command} marked logs as read: {files:?}");

    let conn = rusqlite::Connection::open(dir.join("state.db")).unwrap();
    let hashes: i64 = conn
        .query_row("SELECT count(*) FROM query_hashes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(hashes, 0, "{command} saved query hashes of a failed run");
}

#[test]
fn prometheus_only_is_refused_before_the_state_database_exists() {
    for command in ["process", "process-rest"] {
        let dir = tempfile::tempdir().unwrap();
        let output = one_shot(dir.path(), command, "backends = [\"prometheus\"]")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{command} must fail");
        assert!(!dir.path().join("state.db").exists(), "{command}");
    }
}

#[cfg(feature = "opentelemetry")]
#[test]
fn an_unreachable_collector_leaves_the_logs_unread() {
    for command in ["process", "process-rest"] {
        let dir = tempfile::tempdir().unwrap();
        // Nothing listens on port 1, so the connection is refused.
        let output = one_shot(dir.path(), command, &otel("127.0.0.1:1"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{command} must fail: {stderr}");
        assert!(stderr.contains("not delivered"), "{command}: {stderr}");
        assert_logs_unread(dir.path(), command);
    }
}

/// The export starts after all logs are read. A command killed at that point
/// must not have marked them as read.
#[cfg(feature = "opentelemetry")]
#[test]
fn a_command_killed_during_the_export_leaves_the_logs_unread() {
    for command in ["process", "process-rest"] {
        let dir = tempfile::tempdir().unwrap();
        let collector = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let metrics = otel(collector.local_addr().unwrap());
        let mut child = one_shot(dir.path(), command, &metrics).spawn().unwrap();

        // Accept the export connection and never answer it.
        collector.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let connection = loop {
            match collector.accept() {
                Ok(connection) => break connection,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => panic!("{command} did not connect to the collector: {e}"),
            }
        };
        child.kill().unwrap();
        child.wait().unwrap();
        drop(connection);
        assert_logs_unread(dir.path(), command);
    }
}
