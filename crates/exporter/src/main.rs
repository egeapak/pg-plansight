use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use pg_plansight_exporter::{Config, ConfigReloader, LogCollector, Scheduler, StateManager};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::signal;
use tracing::{error, info, warn};

/// Environment override for the state database path.
///
/// Named as a constant so the shipped systemd unit and this binary cannot
/// drift apart; the unit previously set `PG_PLANSIGHT_STATE_DB`, which nothing
/// read, making the override silently inert.
const STATE_DB_ENV_VAR: &str = "PG_EXPORTER_STATE_DB";

/// Build the tracing filter, defaulting to `info` when `RUST_LOG` is unset.
///
/// `EnvFilter::from_default_env()` with no `RUST_LOG` yields zero directives,
/// whose effective level is ERROR — so a hand-run daemon printed nothing at
/// all, not even "Starting". The shipped systemd unit sets `RUST_LOG=info`, so
/// only non-systemd runs (containers, manual troubleshooting) were affected —
/// which is exactly when you need the output. `from_env_lossy` additionally
/// keeps a typo in `RUST_LOG` from silently zeroing the filter.
fn log_filter() -> tracing_subscriber::EnvFilter {
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::filter::LevelFilter;

    EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy()
}

#[derive(Parser)]
#[command(name = "pg-plansight-exporter")]
#[command(about = "Prometheus exporter for PostgreSQL auto_explain logs")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    // `global = true` so these are accepted on either side of the subcommand.
    // The shipped systemd unit and config/example.toml use
    // `daemon --config <path>`, while the crate README documents
    // `--config <path> daemon`; without this, only the latter parsed and every
    // packaged install failed to start with a clap usage error.
    #[arg(long, short, global = true, help = "Configuration file path")]
    config: Option<PathBuf>,

    #[arg(long, global = true, help = "Override state database path")]
    state_db: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the exporter daemon
    Daemon,
    /// Initialize or reset the state database
    State {
        #[command(subcommand)]
        action: StateAction,
    },
    /// Process log files once, for example to backfill old logs.
    ///
    /// Needs the opentelemetry backend: Prometheus metrics exist only while the
    /// daemon runs.
    Process {
        #[arg(long, help = "Log file paths or patterns")]
        logs: Vec<String>,
    },
    /// Load and validate the configuration file, then exit.
    ///
    /// Runs offline by default (safe for package installs and CI). Pass
    /// `--check-db` to also connect to PostgreSQL and run `plansight_check()`
    /// when `[postgres]` is configured.
    CheckConfig {
        #[arg(
            long,
            help = "Connect to PostgreSQL and run plansight_check() when [postgres] is configured"
        )]
        check_db: bool,
    },
    /// Process remaining unread content from last checkpoint to end of files
    ///
    /// Needs the opentelemetry backend, like `process`.
    ProcessRest {
        #[arg(
            long,
            help = "Log file paths or patterns (optional, uses config if not specified)"
        )]
        logs: Option<Vec<String>>,
    },
}

#[derive(Subcommand)]
enum StateAction {
    /// Initialize the state database
    Init,
    /// Show current state information
    Show,
    /// Reset all state (clear database)
    Reset,
}

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .init();

    let cli = Cli::parse();

    // Load configuration
    let config_path = cli.config.clone();
    let config = if let Some(ref path) = config_path {
        Config::load_from_file(path)
            .with_context(|| format!("Failed to load config from {}", path.display()))?
    } else {
        Config::default()
    };

    // Override state database path if provided
    let mut config = config;
    if let Some(state_db_path) = cli.state_db {
        config.state.database_path = state_db_path;
    } else if let Ok(env_path) = std::env::var(STATE_DB_ENV_VAR) {
        config.state.database_path = env_path;
    }

    let state_manager = StateManager::new(&config.state.database_path);

    match cli.command {
        Commands::CheckConfig { check_db } => {
            // Reaching here means load_from_file (and Config::validate) already
            // succeeded, or we fell back to the built-in defaults.
            match &config_path {
                Some(path) => println!("Configuration at {} is valid.", path.display()),
                None => println!(
                    "No --config given; built-in defaults are valid. \
                     Pass --config <path> to check a specific file."
                ),
            }
            println!("  bind_address:  {}", config.server.bind_address);
            println!("  metrics_path:  {}", config.server.metrics_path);
            println!("  log_paths:     {:?}", config.log_parsing.log_paths);
            println!("  poll_interval: {}", config.log_parsing.poll_interval);
            println!("  backends:      {:?}", config.metrics.backends);
            println!("  state db:      {}", config.state.database_path);
            println!("  log_line_prefix: {}", config.log_parsing.log_line_prefix);
            if let Some(timezone) = &config.log_parsing.log_timezone {
                println!("  log_timezone:  {timezone}");
            }

            let mut findings = pg_plansight_core::checks::check_log_line_prefix(
                &config.log_parsing.log_line_prefix,
            );
            findings.extend(pg_plansight_core::checks::check_log_timezone(
                &config.log_parsing.log_format()?.timezone,
            ));
            #[cfg(feature = "postgres-source")]
            if let Some(postgres) = &config.postgres {
                findings.extend(
                    pg_plansight_exporter::postgres_source::check_connection_security(postgres),
                );
                if check_db {
                    println!("  postgres:      {}", postgres.poll_interval);
                    findings.extend(pg_plansight_exporter::postgres_source::check(postgres).await);
                } else {
                    println!(
                        "  postgres:      {} (offline check; pass --check-db to verify connectivity)",
                        postgres.poll_interval
                    );
                }
            }
            #[cfg(not(feature = "postgres-source"))]
            let _ = check_db;
            for finding in &findings {
                println!("{}: {}", finding.severity.as_str(), finding.message);
            }
            if pg_plansight_core::checks::highest(&findings)
                == Some(pg_plansight_core::checks::Severity::Error)
            {
                anyhow::bail!("configuration has errors");
            }
            Ok(())
        }
        Commands::Daemon => run_daemon(config, state_manager, config_path).await,
        Commands::State { action } => run_state_command(action, state_manager).await,
        Commands::Process { logs } => run_process_command(config, state_manager, logs).await,
        Commands::ProcessRest { logs } => {
            run_process_rest_command(config, state_manager, logs).await
        }
    }
}

async fn run_daemon(
    config: Config,
    state_manager: StateManager,
    config_path: Option<PathBuf>,
) -> Result<()> {
    info!("Starting pg-plansight-exporter daemon");
    if config_path.is_none() {
        warn!(
            "No --config given; the daemon runs with built-in defaults: log_paths={:?}, \
             bind_address={}, state database={}. Pass --config <path> to use a file.",
            config.log_parsing.log_paths, config.server.bind_address, config.state.database_path
        );
    }

    // Initialize state database
    state_manager
        .initialize()
        .context("Failed to initialize state database")?;

    let metrics = pg_plansight_exporter::metrics::from_config(&config.metrics)?;

    // Health/readiness state, shared with the collector.
    //
    // Three poll intervals of no successful cycle is "not ready"; a floor of
    // 60s keeps a very short interval from flapping.
    let poll_interval = config.poll_interval_duration()?;
    let staleness = (poll_interval.as_secs().saturating_mul(3)).max(60);
    let health = Arc::new(pg_plansight_exporter::server::HealthState::new(staleness));

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // Start the HTTP server. This is no longer conditional on the Prometheus
    // backend being configured: /health and /ready must exist for a probe even
    // when metrics go to OTLP only.
    #[cfg(feature = "prometheus")]
    let (mut server_handle, mut postgres_handle) = {
        use pg_plansight_exporter::metrics::{CompositeBackend, PrometheusBackend};

        // Locate a Prometheus registry if one exists; None just means /metrics
        // is not served.
        let registry = if let Some(prom) = metrics.as_any().downcast_ref::<PrometheusBackend>() {
            Some(Arc::new(prom.registry.clone()))
        } else if let Some(composite) = metrics.as_any().downcast_ref::<CompositeBackend>() {
            composite
                .backends()
                .iter()
                .find_map(|b| b.as_any().downcast_ref::<PrometheusBackend>())
                .map(|prom| Arc::new(prom.registry.clone()))
        } else {
            None
        };

        #[cfg(feature = "postgres-source")]
        let postgres_handle = if let Some(postgres) = config.postgres.clone() {
            match &registry {
                Some(registry) => Some(
                    pg_plansight_exporter::postgres_source::PostgresSource::spawn(
                        postgres,
                        &config.metrics.namespace,
                        registry,
                    )?,
                ),
                None => {
                    error!("[postgres] needs the prometheus backend; the source is disabled");
                    None
                }
            }
        } else {
            None
        };
        #[cfg(not(feature = "postgres-source"))]
        let postgres_handle: Option<tokio::task::JoinHandle<()>> = None;

        // Bind before spawning so a port conflict is reported here, not inside
        // a task whose failure used to be logged and then swallowed.
        let listener =
            pg_plansight_exporter::server::bind_metrics_listener(&config.server.bind_address)
                .await
                .with_context(|| {
                    format!(
                        "Failed to bind metrics server on {}",
                        config.server.bind_address
                    )
                })?;

        let metrics_path = config.server.metrics_path.clone();
        let health_for_server = health.clone();
        let mut server_shutdown_rx = shutdown_rx.clone();
        let server_handle = Some(tokio::spawn(async move {
            pg_plansight_exporter::server::serve_metrics_with_shutdown(
                listener,
                metrics_path,
                registry,
                health_for_server,
                async move {
                    while !*server_shutdown_rx.borrow() {
                        if server_shutdown_rx.changed().await.is_err() {
                            break;
                        }
                    }
                },
            )
            .await
        }));
        (server_handle, postgres_handle)
    };

    // Set up config reloader if config file is provided
    let config_rx = if let Some(ref path) = config_path {
        info!("Config reload enabled via SIGHUP signal");
        info!("Config file: {}", path.display());
        info!(
            "To reload: kill -HUP {} or systemctl reload pg-plansight-exporter",
            std::process::id()
        );

        let (reloader, rx) = ConfigReloader::new(path.clone(), config.clone());

        // Start SIGHUP handler in background
        tokio::spawn(async move {
            if let Err(e) = reloader.run().await {
                error!("Config reloader failed: {}", e);
            }
        });

        Some(rx)
    } else {
        info!("Config reload disabled (no config file specified)");
        None
    };

    // Keep a handle for the shutdown flush below; the other clone moves into
    // the collector.
    let metrics_for_shutdown = metrics.clone();

    // Create collector and scheduler
    let collector = LogCollector::new(config.clone(), state_manager, metrics)?;
    let poll_interval = config.poll_interval_duration()?;

    let collector = collector.with_health(health.clone());

    let mut scheduler = if let Some(rx) = config_rx {
        Scheduler::with_hot_reload(collector, poll_interval, rx)
    } else {
        Scheduler::new(collector, poll_interval)
    }
    .with_shutdown(shutdown_rx);

    // Start scheduler
    let mut scheduler_handle = tokio::spawn(async move { scheduler.start().await });

    // Wait for a shutdown signal or for a supervised task to die.
    #[cfg(feature = "prometheus")]
    let exit = tokio::select! {
        sig = shutdown_signal() => ExitReason::Signalled(sig),
        res = async {
            match server_handle.as_mut() {
                Some(h) => h.await,
                None => std::future::pending().await,
            }
        } => {
            server_handle = None;
            ExitReason::from_task("metrics server", res)
        }
        res = async {
            match postgres_handle.as_mut() {
                Some(h) => h.await,
                None => std::future::pending().await,
            }
        } => {
            postgres_handle = None;
            ExitReason::from_task("postgres source", res.map(Ok))
        }
        res = &mut scheduler_handle => ExitReason::from_task("scheduler", res),
    };

    #[cfg(not(feature = "prometheus"))]
    let exit = tokio::select! {
        sig = shutdown_signal() => ExitReason::Signalled(sig),
        res = &mut scheduler_handle => ExitReason::from_task("scheduler", res),
    };

    info!("Shutting down");
    let _ = shutdown_tx.send(true);
    let drain_timeout = std::time::Duration::from_secs(5);
    if matches!(exit, ExitReason::Signalled(_)) {
        #[cfg(feature = "prometheus")]
        if let Some(server) = server_handle {
            let _ = tokio::time::timeout(drain_timeout, server).await;
        }
        #[cfg(feature = "prometheus")]
        if let Some(pg) = postgres_handle {
            pg.abort();
        }
        let _ = tokio::time::timeout(drain_timeout, scheduler_handle).await;
    }

    // Flush metric pipelines: the OTel periodic reader buffers up to a full
    // export interval of samples that are lost unless shutdown() is called.
    // This runs on every exit path, including the failure ones below.
    if let Err(e) = metrics_for_shutdown.shutdown() {
        error!("Failed to shut down metrics backends cleanly: {}", e);
    }

    match exit {
        ExitReason::Signalled(sig) => {
            info!("Exited cleanly after {sig}");
            Ok(())
        }
        // A supervised task ending on its own is always a failure: the daemon
        // is supposed to run until signalled. Returning Ok(()) here (the old
        // behaviour) meant an unusable exporter — e.g. one whose metrics port
        // was already bound — exited 0, which every supervisor reads as an
        // intentional stop.
        ExitReason::TaskDied { what, source } => Err(source.context(format!("{what} exited"))),
    }
}

/// Why `run_daemon` stopped.
enum ExitReason {
    Signalled(&'static str),
    TaskDied {
        what: &'static str,
        source: anyhow::Error,
    },
}

impl ExitReason {
    /// Collapse a joined task's outcome into a failure reason. A task that
    /// returned `Ok(())` still counts as a failure — the daemon's tasks are
    /// not supposed to finish on their own.
    fn from_task(
        what: &'static str,
        res: Result<anyhow::Result<()>, tokio::task::JoinError>,
    ) -> Self {
        let source = match res {
            Err(join_err) if join_err.is_panic() => anyhow::anyhow!("task panicked: {join_err}"),
            Err(join_err) => anyhow::anyhow!("task failed to join: {join_err}"),
            Ok(Err(e)) => e,
            Ok(Ok(())) => anyhow::anyhow!("task returned unexpectedly"),
        };
        ExitReason::TaskDied { what, source }
    }
}

/// Resolve when the process is asked to stop, returning the signal name.
///
/// `tokio::signal::ctrl_c()` is SIGINT only. systemd's default `KillSignal` is
/// SIGTERM, for which no handler was installed — so `systemctl stop` killed the
/// process outright and the metric flush below never ran, silently dropping up
/// to a full OTel export interval on every restart.
async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to register SIGTERM handler: {e}");
                let _ = signal::ctrl_c().await;
                return "SIGINT";
            }
        };

        tokio::select! {
            _ = signal::ctrl_c() => "SIGINT",
            _ = sigterm.recv() => "SIGTERM",
        }
    }

    #[cfg(not(unix))]
    {
        let _ = signal::ctrl_c().await;
        "ctrl-c"
    }
}

async fn run_state_command(action: StateAction, state_manager: StateManager) -> Result<()> {
    match action {
        StateAction::Init => {
            info!("Initializing state database");
            state_manager.initialize()?;
            info!("State database initialized successfully");
        }
        StateAction::Show => {
            state_manager.initialize()?;
            let states = state_manager.get_all_file_states()?;

            if states.is_empty() {
                println!("No processed files in state database");
            } else {
                println!("Processed files:");
                for (path, state) in states {
                    println!(
                        "  {}: position={}, size={}, last_processed={}",
                        path.display(),
                        state.last_position,
                        state.file_size,
                        state.last_processed_at
                    );
                }
            }
        }
        StateAction::Reset => {
            info!("Resetting state database");
            state_manager.initialize()?;
            state_manager.reset_state()?;
            info!("State database reset successfully");
        }
    }

    Ok(())
}

/// Send the metrics of a one-shot run, then mark the logs as read.
///
/// This order matters: the metrics exist only in this process, so if it fails
/// or is killed before the collector has them, the logs must stay unread.
fn finish_one_shot(
    collector: &mut LogCollector,
    metrics: &dyn pg_plansight_exporter::metrics::MetricsBackend,
) -> Result<()> {
    metrics.shutdown().context(
        "The metrics were not delivered. The logs are not marked as read, \
         so you can run the same command again",
    )?;
    collector
        .commit_deferred_state()
        .context("The metrics were delivered, but the logs could not be marked as read")
}

async fn run_process_command(
    config: Config,
    state_manager: StateManager,
    log_patterns: Vec<String>,
) -> Result<()> {
    pg_plansight_exporter::metrics::ensure_one_shot_export(&config.metrics, "process")?;
    info!("Processing log files: {:?}", log_patterns);

    state_manager.initialize()?;

    // Initialize metrics backends
    let metrics = pg_plansight_exporter::metrics::from_config(&config.metrics)?;
    let metrics_for_shutdown = metrics.clone();

    // Override log paths with provided patterns
    let mut process_config = config;
    process_config.log_parsing.log_paths = log_patterns;

    let mut collector =
        LogCollector::new(process_config, state_manager, metrics)?.with_deferred_state();
    let result = collector.collect_metrics().await;
    finish_one_shot(&mut collector, metrics_for_shutdown.as_ref())?;
    result?;

    info!("Processing completed successfully");

    Ok(())
}

async fn run_process_rest_command(
    config: Config,
    state_manager: StateManager,
    log_patterns: Option<Vec<String>>,
) -> Result<()> {
    pg_plansight_exporter::metrics::ensure_one_shot_export(&config.metrics, "process-rest")?;
    info!("Processing remaining unread content from files");

    state_manager.initialize()?;

    // Initialize metrics backends (same as other commands)
    let metrics = pg_plansight_exporter::metrics::from_config(&config.metrics)?;
    let metrics_for_shutdown = metrics.clone();

    // Use provided patterns or fall back to config
    let mut process_config = config;
    if let Some(patterns) = log_patterns {
        process_config.log_parsing.log_paths = patterns;
    }

    let mut collector =
        LogCollector::new(process_config, state_manager, metrics)?.with_deferred_state();

    // Process only the remaining content (from last checkpoint to end)
    let result = collector.collect_remaining_metrics().await;
    finish_one_shot(&mut collector, metrics_for_shutdown.as_ref())?;
    result?;

    info!("Processing remaining content completed successfully");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// Extract the argv of the `ExecStart=` line from the shipped systemd unit.
    fn shipped_execstart_argv() -> Vec<String> {
        let unit = include_str!("../systemd/pg-plansight-exporter.service");
        let line = unit
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("ExecStart="))
            .expect("shipped unit has no ExecStart= line");
        line.trim_start_matches("ExecStart=")
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    /// The unit file is executed by systemd, never by `cargo`, so nothing else
    /// in the test suite would catch a `clap` usage error in it. Regression
    /// test for `daemon --config X` being rejected because `--config` was
    /// declared on the parent command without `global = true`.
    #[test]
    fn shipped_systemd_execstart_parses() {
        let argv = shipped_execstart_argv();
        assert!(
            argv.iter().any(|a| a == "--config"),
            "unit's ExecStart no longer passes --config; update this test"
        );

        let parsed = Cli::try_parse_from(&argv);
        assert!(
            parsed.is_ok(),
            "shipped systemd ExecStart is not parseable by the CLI: {}\nargv: {argv:?}",
            parsed.err().unwrap()
        );
    }

    /// `--config` must be accepted on *both* sides of the subcommand: the unit
    /// file and `config/example.toml` document one order, the crate README the
    /// other. Both must keep working.
    #[test]
    fn config_flag_accepted_before_and_after_subcommand() {
        let after = Cli::try_parse_from(["pg-plansight-exporter", "daemon", "--config", "/tmp/c"]);
        assert!(
            after.is_ok(),
            "--config rejected after subcommand: {}",
            after.err().unwrap()
        );

        let before = Cli::try_parse_from(["pg-plansight-exporter", "--config", "/tmp/c", "daemon"]);
        assert!(
            before.is_ok(),
            "--config rejected before subcommand: {}",
            before.err().unwrap()
        );
    }

    /// Parse the shipped unit into (section, key, value) triples.
    fn shipped_unit_entries() -> Vec<(String, String, String)> {
        let unit = include_str!("../systemd/pg-plansight-exporter.service");
        let mut section = String::new();
        let mut entries = Vec::new();

        for line in unit.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.to_string();
            } else if let Some((key, value)) = line.split_once('=') {
                entries.push((
                    section.clone(),
                    key.trim().to_string(),
                    value.trim().to_string(),
                ));
            }
        }
        entries
    }

    /// `StartLimitIntervalSec`/`StartLimitBurst` moved to `[Unit]` in systemd
    /// v230. Left in `[Service]`, systemd logs "Unknown key name ... ignoring"
    /// and the crash-loop brake silently does not apply — so a daemon that
    /// fails at startup restarts forever under `Restart=always`.
    #[test]
    fn start_limit_directives_are_in_the_unit_section() {
        for (section, key, _) in shipped_unit_entries() {
            if key.starts_with("StartLimit") {
                assert_eq!(
                    section, "Unit",
                    "{key} must be in [Unit], not [{section}]; systemd ignores it there"
                );
            }
        }
    }

    /// Resolving an OTLP or pushgateway hostname goes through a local AF_UNIX
    /// socket on hosts using systemd-resolved/nscd, and glibc's resolver uses
    /// AF_NETLINK to enumerate interfaces.
    #[test]
    fn restrict_address_families_allows_local_resolution() {
        let families = shipped_unit_entries()
            .into_iter()
            .find(|(_, k, _)| k == "RestrictAddressFamilies")
            .map(|(_, _, v)| v)
            .expect("unit does not set RestrictAddressFamilies");

        for required in ["AF_UNIX", "AF_NETLINK", "AF_INET"] {
            assert!(
                families.split_whitespace().any(|f| f == required),
                "RestrictAddressFamilies is missing {required}: {families:?}"
            );
        }
    }

    /// PostgreSQL logs live elsewhere on RHEL-family distros. Without a leading
    /// `-`, systemd fails namespace setup on a nonexistent path and the unit
    /// refuses to start at all.
    #[test]
    fn optional_read_only_paths_tolerate_absence() {
        for (_, key, value) in shipped_unit_entries() {
            if key == "ReadOnlyPaths" && value.contains("/var/log/postgresql") {
                assert!(
                    value.starts_with('-'),
                    "ReadOnlyPaths={value} must be prefixed with `-`; the path does \
                     not exist on RHEL/Rocky/Alma and the unit would fail to start"
                );
            }
        }
    }

    /// The unit's `Environment=` must name the variable `main()` actually reads,
    /// otherwise the override is silently inert.
    #[test]
    fn state_db_env_var_matches_the_one_the_binary_reads() {
        let env_vars: Vec<String> = shipped_unit_entries()
            .into_iter()
            .filter(|(_, k, _)| k == "Environment")
            .map(|(_, _, v)| v)
            .collect();

        let state_db_vars: Vec<&String> = env_vars
            .iter()
            .filter(|v| v.contains("STATE_DB") || v.contains("state_db"))
            .collect();

        for var in state_db_vars {
            assert!(
                var.starts_with(STATE_DB_ENV_VAR),
                "unit sets {var}, but the binary reads {STATE_DB_ENV_VAR}"
            );
        }
    }

    #[test]
    fn state_db_flag_accepted_after_subcommand() {
        let parsed =
            Cli::try_parse_from(["pg-plansight-exporter", "daemon", "--state-db", "/tmp/s.db"]);
        assert!(
            parsed.is_ok(),
            "--state-db rejected after subcommand: {}",
            parsed.err().unwrap()
        );
    }

    #[test]
    fn check_config_defaults_offline_and_accepts_check_db() {
        let offline = Cli::try_parse_from([
            "pg-plansight-exporter",
            "--config",
            "/tmp/c.toml",
            "check-config",
        ])
        .expect("check-config without --check-db should parse");
        assert!(matches!(
            offline.command,
            Commands::CheckConfig { check_db: false }
        ));

        let online = Cli::try_parse_from([
            "pg-plansight-exporter",
            "--config",
            "/tmp/c.toml",
            "check-config",
            "--check-db",
        ])
        .expect("check-config --check-db should parse");
        assert!(matches!(
            online.command,
            Commands::CheckConfig { check_db: true }
        ));
    }
}
