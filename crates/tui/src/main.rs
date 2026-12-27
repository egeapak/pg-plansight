use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::{Path, PathBuf};
use tokio::io::{self};

use pg_plansight::dsn;
use pg_plansight::log_inputs::{LogInputs, NoPlansReason};
use pg_plansight::pg_bridge::{PullOptions, archive_history, pull_snapshot};
use pg_plansight::train::{TrainArgs, run_train};
use pg_plansight::ui::{App, LlmConfig};
use pg_plansight_core::checks::{Severity, check_log_line_prefix, check_log_timezone, highest};
use pg_plansight_core::{
    DEFAULT_LOG_LINE_PREFIX, DateFilter, LogFormat, LogLinePrefix, TimezoneResolver,
    parse_relative_date,
};
use pg_plansight_storage::{
    BundleReader, BundleWriteOptions, BundleWriter, DiffQueryStore, ExportFormat,
    IndexedParquetStore, QueryFilter, QueryStore, SortColumn, SortSpec, ensure_index,
    is_bundle_dir, parse_severity_rank,
};

fn parse_date_arg(s: &str) -> Result<DateTime<Utc>, String> {
    parse_relative_date(s).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliExportFormat {
    Auto,
    Parquet,
    Json,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    Table,
    Json,
    Csv,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliSortColumn {
    Count,
    Mean,
    Min,
    Max,
    Stddev,
    P99,
    Total,
    Slo,
    Delta,
}

impl CliSortColumn {
    fn to_sort_column(self) -> SortColumn {
        match self {
            CliSortColumn::Count => SortColumn::Count,
            CliSortColumn::Mean => SortColumn::Mean,
            CliSortColumn::Min => SortColumn::Min,
            CliSortColumn::Max => SortColumn::Max,
            CliSortColumn::Stddev => SortColumn::StdDev,
            CliSortColumn::P99 => SortColumn::P99,
            CliSortColumn::Total => SortColumn::TotalTime,
            CliSortColumn::Slo => SortColumn::SloBreaches,
            CliSortColumn::Delta => SortColumn::RegressionDelta,
        }
    }
}

#[derive(Parser)]
#[command(name = "pg-plansight")]
#[command(
    about = "A TUI and analytics CLI for PostgreSQL auto_explain logs and pg_plansight extension"
)]
#[command(version)]
#[command(args_conflicts_with_subcommands = true)]
#[command(arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[arg(help = "Path(s) to the PostgreSQL log file(s)")]
    log_files: Vec<PathBuf>,

    #[arg(long, value_parser = parse_date_arg, help = "Only include logs from this time onwards (e.g., 2h, 3d, 1w, 2024-01-01T10:30:00)")]
    since: Option<DateTime<Utc>>,

    #[arg(long, value_parser = parse_date_arg, help = "Only include logs up to this time (e.g., 1h, 2d, 2024-01-01T15:00:00)")]
    until: Option<DateTime<Utc>>,

    #[arg(
        long,
        help = "Import analysis from a previously exported Parquet bundle (.plansight) or JSON file",
        conflicts_with_all = ["export", "log_files", "since", "until", "pg_dsn"]
    )]
    import: Option<PathBuf>,

    #[arg(
        long,
        value_name = "DSN",
        num_args = 0..=1,
        help = "Connect directly to a PostgreSQL database with pg_plansight installed and open the \
                TUI. Without a value, the connection string comes from PG_PLANSIGHT_DSN. Put the \
                password in PGPASSWORD or PG_PLANSIGHT_DSN: other local users can see command-line \
                arguments.",
        conflicts_with_all = ["export", "log_files", "import"]
    )]
    pg_dsn: Option<Option<String>>,

    #[arg(
        long,
        help = "Parse logs and export without opening TUI (auto-detects JSON for .json, Parquet bundle otherwise)"
    )]
    export: Option<PathBuf>,

    #[arg(
        long,
        value_enum,
        default_value_t = CliExportFormat::Auto,
        requires = "export",
        help = "Export format: auto (.json -> JSON, otherwise Parquet bundle), parquet, or json"
    )]
    format: CliExportFormat,

    #[arg(
        long,
        requires = "export",
        help = "Omit executions.parquet from Parquet bundle exports (executions are included by default)"
    )]
    no_executions: bool,

    #[arg(
        long,
        requires = "export",
        help = "Also write flattened plan_nodes.parquet for SQL analytics over plan trees"
    )]
    include_plan_nodes: bool,

    #[arg(
        long,
        default_value = DEFAULT_LOG_LINE_PREFIX,
        conflicts_with = "import",
        help = "The server's log_line_prefix. Include %d (e.g. '%m [%p] %q%u@%d ') to group \
                queries per database; without it every query is attributed to \"unknown\"."
    )]
    log_line_prefix: String,

    #[arg(
        long,
        value_name = "NAME=OFFSET",
        conflicts_with_all = ["import", "pg_dsn"],
        help = "Meaning of a time zone abbreviation in the log, e.g. CST=+08:00 for China. Without \
                it, CST is US Central Time, IST is India and BST is British Summer Time. Separate \
                several with commas."
    )]
    log_timezone: Option<TimezoneResolver>,

    #[arg(
        long,
        requires = "export",
        help = "Omit query text and plan text from the export. Query text and plan text both \
                embed literal values (emails, tokens, IDs); use this when the export leaves \
                the host. Databases are renamed to database_1, database_2 and so on. Statistics \
                and fingerprints are retained."
    )]
    redact: bool,

    #[arg(
        long,
        help = "Path to a local .pslm model file for Root-Cause Summary generation [env: PG_PLANSIGHT_MODEL_PATH]"
    )]
    model_path: Option<PathBuf>,

    #[arg(
        long,
        help = "Path to a local .psla LoRA adapter file for Root-Cause Summary generation [env: PG_PLANSIGHT_LORA_PATH]"
    )]
    lora_path: Option<PathBuf>,

    #[arg(
        long,
        help = "Disable local LLM inference and use the deterministic causal-chain template"
    )]
    no_llm: bool,

    #[arg(
        long,
        default_value_t = 4,
        help = "Number of CPU threads to use for local LLM summary generation"
    )]
    llm_threads: usize,
}

#[derive(Subcommand)]
enum Commands {
    /// Fine-tune a local LoRA adapter (.psla) on saved analysis exports or raw PostgreSQL logs
    Train(TrainArgs),

    /// Search and filter queries in an indexed .plansight Parquet bundle
    #[command(alias = "search")]
    Query {
        /// Path to the .plansight bundle directory
        archive: PathBuf,
        /// Full-text search and/or inline filter tokens (e.g. 'orders db:shop p99>100')
        #[arg(short, long)]
        q: Option<String>,
        /// Only queries of this database. Repeat the option to match any of several names
        #[arg(long, value_name = "NAME")]
        db: Vec<String>,
        /// Only queries that read or write this table (name without schema). Repeat the option to match any of several names
        #[arg(long, value_name = "NAME")]
        table: Vec<String>,
        /// Only queries whose plan uses this index. Repeat the option to match any of several names
        #[arg(long, value_name = "NAME")]
        index: Vec<String>,
        /// Only queries whose plan has this node type (e.g. "Seq Scan"). Repeat the option to match any of several names
        #[arg(long, value_name = "TYPE")]
        node: Vec<String>,
        /// Only queries with a finding of this severity or higher: info, low, medium, high, critical
        #[arg(long, value_name = "LEVEL")]
        severity: Option<String>,
        /// Only queries with a mean duration of at least this many milliseconds
        #[arg(long, value_name = "MS")]
        min_mean: Option<f64>,
        /// Only queries with a p99 duration of at least this many milliseconds
        #[arg(long, value_name = "MS")]
        min_p99: Option<f64>,
        /// Only queries with at least this many executions
        #[arg(long, value_name = "COUNT")]
        min_calls: Option<u64>,
        /// Only queries with executions slower than the bundle's latency objective (SLO)
        #[arg(long)]
        slo_only: bool,
        /// Only executions from this time onwards (e.g., 2h, 3d, 2024-01-01T10:30:00)
        #[arg(long, value_parser = parse_date_arg)]
        since: Option<DateTime<Utc>>,
        /// Only executions up to this time (e.g., 1h, 2024-01-01T15:00:00)
        #[arg(long, value_parser = parse_date_arg)]
        until: Option<DateTime<Utc>>,
        /// Column to sort by, highest value first
        #[arg(long, value_enum, default_value_t = CliSortColumn::Mean)]
        sort: CliSortColumn,
        /// Sort by lowest value first
        #[arg(long)]
        asc: bool,
        /// Maximum number of queries to print
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
        format: OutputFormat,
    },

    /// Compare two .plansight Parquet bundles for latency regressions and plan changes
    Diff {
        /// Baseline .plansight bundle directory
        baseline: PathBuf,
        /// Target .plansight bundle directory
        target: PathBuf,
        /// Minimum percentage change in mean latency to flag as Regressed/Improved
        #[arg(long, default_value_t = 20.0)]
        threshold_pct: f64,
        /// Only show queries whose execution plan shape changed
        #[arg(long)]
        plan_changed_only: bool,
        /// Open the diff interactively in the TUI
        #[arg(long)]
        tui: bool,
        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
        format: OutputFormat,
    },

    /// Build or rebuild the SQLite FTS5 search index for a .plansight Parquet bundle
    Index {
        /// Path to the .plansight bundle directory
        archive: PathBuf,
        /// Force rebuilding index.sqlite even if up to date
        #[arg(long)]
        rebuild: bool,
    },

    /// Pull a consistent snapshot from PostgreSQL plansight.* tables into a .plansight Parquet bundle
    Pull {
        /// PostgreSQL connection string (default: PG_PLANSIGHT_DSN). Put the password in
        /// PGPASSWORD or PG_PLANSIGHT_DSN: other local users can see command-line arguments
        #[arg(long, value_name = "DSN")]
        pg_dsn: Option<String>,
        /// Output .plansight bundle directory
        #[arg(short, long)]
        out: PathBuf,
        /// Optional database filter
        #[arg(long)]
        database: Option<String>,
        /// Only statements last seen at or after this time (e.g., 2h, 3d, 2024-01-01T10:30:00)
        #[arg(long, value_parser = parse_date_arg)]
        since: Option<DateTime<Utc>>,
        /// Only statements first seen at or before this time (e.g., 1h, 2024-01-01T15:00:00)
        #[arg(long, value_parser = parse_date_arg)]
        until: Option<DateTime<Utc>>,
        /// Omit raw query text, plan text, host metadata and database names
        #[arg(long)]
        redact: bool,
    },

    /// Archive old plansight.query_histogram (and optional inactive statements) to Parquet, then prune PG
    Archive {
        /// PostgreSQL connection string (default: PG_PLANSIGHT_DSN). Put the password in
        /// PGPASSWORD or PG_PLANSIGHT_DSN: other local users can see command-line arguments
        #[arg(long, value_name = "DSN")]
        pg_dsn: Option<String>,
        /// Output .plansight bundle directory (must not exist yet; use a new path per run)
        #[arg(short, long)]
        out: PathBuf,
        /// Archive and prune histogram buckets older than this time (e.g., 30d or RFC3339)
        #[arg(long, value_parser = parse_date_arg)]
        histogram_older_than: DateTime<Utc>,
        /// Also archive and prune inactive statements whose last_seen is older than this time
        #[arg(long, value_parser = parse_date_arg)]
        prune_inactive_statements: Option<DateTime<Utc>>,
        /// Omit raw query text, plan text and database names from the archive
        #[arg(long)]
        redact: bool,
        /// Write and verify the Parquet archive without deleting rows from PostgreSQL
        #[arg(long)]
        dry_run: bool,
    },
}

/// Fail before a long parse when the export cannot be written afterwards.
fn check_export_target(path: &Path, format: ExportFormat) -> anyhow::Result<()> {
    use anyhow::Context as _;

    let refuse = || format!("cannot export to {}", path.display());
    match format {
        ExportFormat::Json if path.exists() => {
            // Append mode checks the permission and keeps the present content.
            std::fs::OpenOptions::new()
                .append(true)
                .open(path)
                .with_context(refuse)?;
        }
        ExportFormat::Json => {
            let parent = match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            tempfile::tempfile_in(parent).with_context(refuse)?;
        }
        ExportFormat::Parquet => {
            if path.exists() && !is_bundle_dir(path) {
                anyhow::bail!("{}: it exists and is not a .plansight bundle", refuse());
            }
            // The bundle writer creates missing parents, so check the nearest
            // directory that exists.
            let absolute = std::path::absolute(path).with_context(refuse)?;
            if let Some(parent) = absolute.ancestors().skip(1).find(|p| p.exists()) {
                tempfile::tempdir_in(parent).with_context(refuse)?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn non_interactive_export(
    log_files: Vec<PathBuf>,
    date_filter: DateFilter,
    log_format: LogFormat,
    export_path: PathBuf,
    cli_format: CliExportFormat,
    include_executions: bool,
    include_plan_nodes: bool,
    redact: bool,
) -> io::Result<()> {
    use pg_plansight_core::{AnalysisExport, ParseProgress, PostgreSQLLogParser};

    let resolved_format = match cli_format {
        CliExportFormat::Auto => ExportFormat::detect_from_path(&export_path),
        CliExportFormat::Parquet => ExportFormat::Parquet,
        CliExportFormat::Json => ExportFormat::Json,
    };
    check_export_target(&export_path, resolved_format).map_err(io::Error::other)?;

    println!("Parsing logs in non-interactive mode...");

    let LogInputs {
        files: expanded_files,
        errors: input_errors,
    } = LogInputs::expand(&log_files);
    for error in &input_errors {
        eprintln!("error: {error}");
    }
    if expanded_files.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No log files found to parse",
        ));
    }

    println!("Found {} log file(s) to process", expanded_files.len());

    let rx = PostgreSQLLogParser::parse_multiple_files_with_format_async(
        expanded_files.clone(),
        date_filter.clone(),
        log_format,
    );

    let mut queries_per_file = vec![0usize; expanded_files.len()];
    let mut failed_files = 0usize;
    let plans = loop {
        match rx.recv() {
            Ok(ParseProgress::Progress {
                file_index,
                file_path,
                progress,
                queries_parsed,
            }) => {
                queries_per_file[file_index] += queries_parsed;
                println!(
                    "  Processing {}: {:.1}% ({} queries total)",
                    file_path.file_name().unwrap_or_default().to_string_lossy(),
                    progress * 100.0,
                    queries_per_file.iter().sum::<usize>()
                );
            }
            Ok(ParseProgress::Error {
                file_index,
                file_path,
                error,
            }) => {
                // The parser drops everything it read from a failed file.
                queries_per_file[file_index] = 0;
                failed_files += 1;
                eprintln!("error: cannot read {}: {error}", file_path.display());
            }
            Ok(ParseProgress::Complete { result }) => {
                break result.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            }
            Err(_) => {
                return Err(io::Error::other("Parse channel closed unexpectedly"));
            }
        }
    };

    if failed_files == expanded_files.len() {
        return Err(io::Error::other(
            "none of the log files could be read; nothing was exported",
        ));
    }
    let unreadable = failed_files + input_errors.len();

    println!("Parsed {} query plans", plans.plan_count);
    if plans.plan_count == 0 {
        let date_filtered = date_filter.since.is_some() || date_filter.until.is_some();
        let reason = NoPlansReason::diagnose(&expanded_files, date_filtered);
        if reason == NoPlansReason::NotPostgresLog {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("nothing was exported. {}", reason.message()),
            ));
        }
        // A quiet period is not a failure, so a scheduled export still succeeds.
        eprintln!("warning: no query plans found. {}", reason.message());
    }
    let processed_queries = plans.groups;
    println!("Grouped into {} unique queries", processed_queries.len());

    let source_files: Vec<String> = expanded_files
        .iter()
        .map(|p| p.display().to_string())
        .collect();

    let outcome = if unreadable == 0 {
        "Successfully exported"
    } else {
        "Exported a partial"
    };

    match resolved_format {
        ExportFormat::Parquet => {
            let opts = BundleWriteOptions {
                redact,
                include_executions,
                include_plan_nodes,
                source_files,
                ..Default::default()
            };
            let manifest =
                BundleWriter::write_processed_queries(&export_path, &processed_queries, &opts)
                    .map_err(io::Error::other)?;
            let reader = BundleReader::open(&export_path).map_err(io::Error::other)?;
            ensure_index(&reader, true).map_err(io::Error::other)?;
            if redact {
                println!("Redaction enabled: query text and plan text omitted from the bundle");
            }
            println!(
                "{outcome} Parquet bundle + FTS5 index to: {}",
                export_path.display()
            );
            println!("  - Query groups: {}", manifest.query_count);
            println!("  - Total executions: {}", manifest.execution_count);
        }
        ExportFormat::Json => {
            let std_queries: std::collections::HashMap<_, _> =
                processed_queries.into_iter().collect();
            let mut export = AnalysisExport::from_processed_queries(std_queries, source_files);
            if redact {
                export.redact();
                println!("Redaction enabled: query text and plan text omitted from the export");
            }
            export.to_file(&export_path).map_err(io::Error::other)?;
            println!("{outcome} analysis to: {}", export_path.display());
            println!("  - Query groups: {}", export.query_count);
            println!("  - Total executions: {}", export.execution_count);
        }
    }

    if unreadable > 0 {
        return Err(io::Error::other(format!(
            "{unreadable} log path(s) could not be read; the export has only the other files"
        )));
    }
    Ok(())
}

fn print_query_items(
    items: &[pg_plansight_storage::QueryListItem],
    format: OutputFormat,
    is_diff: bool,
) -> io::Result<()> {
    match format {
        OutputFormat::Json => {
            let json = serde_json::to_string_pretty(items).map_err(io::Error::other)?;
            println!("{json}");
        }
        OutputFormat::Csv => {
            let csv_escape = |s: &str| s.replace(['\r', '\n'], " ").replace('"', "\"\"");
            if is_diff {
                println!(
                    "fingerprint,database,status,plan_changed,baseline_mean_ms,mean_ms,delta_pct,calls,p99_ms,query"
                );
                for it in items {
                    let status = it.diff_status.map(|s| format!("{s:?}")).unwrap_or_default();
                    println!(
                        "{},{},{},{},{:.2},{:.2},{:.2},{},{:.2},\"{}\"",
                        it.fingerprint,
                        it.database.as_deref().unwrap_or(""),
                        status,
                        it.plan_changed,
                        it.baseline_mean_ms.unwrap_or(0.0),
                        it.mean_ms,
                        it.diff_delta_mean_pct.unwrap_or(0.0),
                        it.count,
                        it.p99_ms,
                        csv_escape(&it.normalized_preview)
                    );
                }
            } else {
                println!("fingerprint,database,calls,mean_ms,p99_ms,max_ms,total_ms,query");
                for it in items {
                    println!(
                        "{},{},{},{:.2},{:.2},{:.2},{:.2},\"{}\"",
                        it.fingerprint,
                        it.database.as_deref().unwrap_or(""),
                        it.count,
                        it.mean_ms,
                        it.p99_ms,
                        it.max_ms,
                        it.total_ms,
                        csv_escape(&it.normalized_preview)
                    );
                }
            }
        }
        OutputFormat::Table => {
            if is_diff {
                println!(
                    "{:<16}  {:<12}  {:<10}  {:>9}  {:>9}  {:>8}  {:>4}  QUERY",
                    "FINGERPRINT", "DATABASE", "STATUS", "BASE(ms)", "TARG(ms)", "DELTA%", "PLAN"
                );
                for it in items {
                    let status = it
                        .diff_status
                        .map(|s| format!("{s:?}"))
                        .unwrap_or_else(|| "-".to_string());
                    let delta = it
                        .diff_delta_mean_pct
                        .map(|d| format!("{d:+.1}%"))
                        .unwrap_or_else(|| "NEW".to_string());
                    let plan_flag = if it.plan_changed { "CHG" } else { "-" };
                    let preview: String = it.normalized_preview.chars().take(60).collect();
                    println!(
                        "{:<16}  {:<12}  {:<10}  {:>9.2}  {:>9.2}  {:>8}  {:>4}  {}",
                        it.fingerprint,
                        it.database.as_deref().unwrap_or("-"),
                        status,
                        it.baseline_mean_ms.unwrap_or(0.0),
                        it.mean_ms,
                        delta,
                        plan_flag,
                        preview
                    );
                }
            } else {
                println!(
                    "{:<16}  {:<12}  {:>8}  {:>9}  {:>9}  {:>9}  QUERY",
                    "FINGERPRINT", "DATABASE", "CALLS", "MEAN(ms)", "P99(ms)", "MAX(ms)"
                );
                for it in items {
                    let preview: String = it.normalized_preview.chars().take(60).collect();
                    println!(
                        "{:<16}  {:<12}  {:>8}  {:>9.2}  {:>9.2}  {:>9.2}  {}",
                        it.fingerprint,
                        it.database.as_deref().unwrap_or("-"),
                        it.count,
                        it.mean_ms,
                        it.p99_ms,
                        it.max_ms,
                        preview
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

async fn run() -> io::Result<()> {
    let cli = Cli::parse();

    if let Some(cmd) = cli.command {
        return run_subcommand(cmd).await;
    }

    if let (Some(since), Some(until)) = (cli.since, cli.until)
        && since > until
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("--since ({since}) must be earlier than or equal to --until ({until})"),
        ));
    }

    let non_empty_env_path = |key: &str| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let llm_config = LlmConfig {
        model_path: cli
            .model_path
            .or_else(|| non_empty_env_path("PG_PLANSIGHT_MODEL_PATH")),
        lora_path: cli
            .lora_path
            .or_else(|| non_empty_env_path("PG_PLANSIGHT_LORA_PATH")),
        no_llm: cli.no_llm,
        llm_threads: cli.llm_threads.max(1),
    };

    // Live PostgreSQL TUI mode: pull into a temporary indexed Parquet bundle and open TUI.
    if let Some(dsn) = cli.pg_dsn {
        let dsn = dsn::resolve(dsn).map_err(io::Error::other)?;
        let warnings: Vec<String> = dsn::plaintext_warning(&dsn).into_iter().collect();
        // Print it before the connection, which can fail or wait. The TUI then
        // covers the terminal, so it shows the warning too.
        for warning in &warnings {
            eprintln!("warning: {warning}");
        }
        let tmp = tempfile::TempDir::new()?;
        let bundle_dir = tmp.path().join("live.plansight");
        let opts = PullOptions {
            database: None,
            since: cli.since,
            until: cli.until,
            write_options: BundleWriteOptions {
                include_executions: false,
                ..Default::default()
            },
        };
        pull_snapshot(&dsn, &bundle_dir, &opts)
            .await
            .map_err(io::Error::other)?;
        let store = IndexedParquetStore::open(&bundle_dir).map_err(io::Error::other)?;
        let app = App::with_llm_config(llm_config);
        let res = app.start_from_store(Box::new(store), warnings).await;
        drop(tmp);
        return res;
    }

    let date_filter = DateFilter::new(cli.since, cli.until);

    let mut warnings = Vec::new();
    let log_line_prefix = if cli.import.is_none() {
        let mut findings = check_log_line_prefix(&cli.log_line_prefix);
        if let Some(timezone) = &cli.log_timezone {
            findings.extend(check_log_timezone(timezone));
        }
        let invalid = highest(&findings) == Some(Severity::Error);
        for finding in findings {
            if invalid || cli.export.is_some() {
                eprintln!("{}: {}", finding.severity.as_str(), finding.message);
            } else {
                // The TUI covers the terminal, so stderr would not be seen.
                warnings.push(finding.message);
            }
        }
        if invalid {
            std::process::exit(2);
        }
        LogLinePrefix::parse(&cli.log_line_prefix).map_err(io::Error::other)?
    } else {
        LogLinePrefix::default()
    };
    let log_format = LogFormat {
        prefix: log_line_prefix,
        timezone: cli.log_timezone.unwrap_or_default(),
    };

    // Check for non-interactive export mode
    if let Some(export_path) = cli.export {
        if cli.log_files.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "No log files specified for export",
            ));
        }
        return non_interactive_export(
            cli.log_files,
            date_filter,
            log_format,
            export_path,
            cli.format,
            !cli.no_executions,
            cli.include_plan_nodes,
            cli.redact,
        )
        .await;
    }

    let app = App::with_llm_config(llm_config);

    if let Some(import_path) = cli.import {
        app.start_from_import(import_path).await
    } else {
        if cli.log_files.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "No log files specified (provide log file paths, --import <path>, --pg-dsn <dsn>, or a subcommand)",
            ));
        }
        app.start(cli.log_files, date_filter, log_format, warnings)
            .await
    }
}

async fn run_subcommand(cmd: Commands) -> io::Result<()> {
    match cmd {
        Commands::Train(train_args) => run_train(train_args),
        Commands::Query {
            archive,
            q,
            db,
            table,
            index,
            node,
            severity,
            min_mean,
            min_p99,
            min_calls,
            slo_only,
            since,
            until,
            sort,
            asc,
            limit,
            format,
        } => {
            if let (Some(s), Some(u)) = (since, until)
                && s > u
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("--since ({s}) must be earlier than or equal to --until ({u})"),
                ));
            }
            if !is_bundle_dir(&archive) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{} is not a .plansight Parquet bundle directory",
                        archive.display()
                    ),
                ));
            }
            let store = IndexedParquetStore::open(&archive).map_err(io::Error::other)?;
            let mut filter = q
                .as_deref()
                .map(QueryFilter::parse_search_bar)
                .unwrap_or_default();
            filter.databases.extend(db);
            filter.tables.extend(table);
            filter.indexes.extend(index);
            filter.plan_nodes.extend(node);
            if let Some(sev) = severity {
                let rank = parse_severity_rank(&sev).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "invalid --severity '{sev}' (expected info, low, medium, high, or critical)"
                        ),
                    )
                })?;
                filter.min_severity = Some(rank);
            }
            if min_mean.is_some() {
                filter.min_mean_ms = min_mean;
            }
            if min_p99.is_some() {
                filter.min_p99_ms = min_p99;
            }
            if min_calls.is_some() {
                filter.min_calls = min_calls;
            }
            if slo_only {
                filter.only_slo_breaches = true;
            }
            if since.is_some() || until.is_some() {
                let meta = store.metadata();
                let start = since
                    .or(meta.date_range_start)
                    .unwrap_or_else(|| DateTime::from_timestamp(0, 0).unwrap());
                let end = until.or(meta.date_range_end).unwrap_or_else(Utc::now);
                filter.time_window = Some((start, end));
            }

            let spec = SortSpec {
                column: sort.to_sort_column(),
                ascending: asc,
            };
            let page = store
                .query_page(&filter, &spec, 0, limit)
                .map_err(io::Error::other)?;
            print_query_items(&page.items, format, false)?;
            Ok(())
        }
        Commands::Diff {
            baseline,
            target,
            threshold_pct,
            plan_changed_only,
            tui,
            format,
        } => {
            let store = DiffQueryStore::open(&baseline, &target, threshold_pct)
                .map_err(io::Error::other)?;
            if store.redacted_databases_differ() {
                eprintln!(
                    "warning: a bundle is redacted and the two bundles have different databases. \
                     The same database can have another name in each, so this comparison can be wrong"
                );
            }
            if tui {
                let app = App::new();
                return app.start_from_store(Box::new(store), Vec::new()).await;
            }
            let filter = QueryFilter {
                only_plan_changed: plan_changed_only,
                ..Default::default()
            };
            let page = store
                .query_page(
                    &filter,
                    &SortSpec {
                        column: SortColumn::RegressionDelta,
                        ascending: false,
                    },
                    0,
                    200,
                )
                .map_err(io::Error::other)?;
            print_query_items(&page.items, format, true)?;
            Ok(())
        }
        Commands::Index { archive, rebuild } => {
            let reader = BundleReader::open(&archive).map_err(io::Error::other)?;
            let idx = ensure_index(&reader, rebuild).map_err(io::Error::other)?;
            println!("Index ready: {}", idx.display());
            Ok(())
        }
        Commands::Pull {
            pg_dsn,
            out,
            database,
            since,
            until,
            redact,
        } => {
            if let (Some(s), Some(u)) = (since, until)
                && s > u
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("--since ({s}) must be earlier than or equal to --until ({u})"),
                ));
            }
            let opts = PullOptions {
                database,
                since,
                until,
                write_options: BundleWriteOptions {
                    redact,
                    include_executions: false,
                    ..Default::default()
                },
            };
            let pg_dsn = dsn::resolve(pg_dsn).map_err(io::Error::other)?;
            if let Some(warning) = dsn::plaintext_warning(&pg_dsn) {
                eprintln!("warning: {warning}");
            }
            let manifest = pull_snapshot(&pg_dsn, &out, &opts)
                .await
                .map_err(io::Error::other)?;
            println!(
                "Pulled PostgreSQL snapshot to {}: {} queries, {} executions",
                out.display(),
                manifest.query_count,
                manifest.execution_count
            );
            Ok(())
        }
        Commands::Archive {
            pg_dsn,
            out,
            histogram_older_than,
            prune_inactive_statements,
            redact,
            dry_run,
        } => {
            let pg_dsn = dsn::resolve(pg_dsn).map_err(io::Error::other)?;
            if let Some(warning) = dsn::plaintext_warning(&pg_dsn) {
                eprintln!("warning: {warning}");
            }
            let summary = archive_history(
                &pg_dsn,
                &out,
                histogram_older_than,
                prune_inactive_statements,
                redact,
                dry_run,
            )
            .await
            .map_err(io::Error::other)?;
            println!(
                "Archive complete ({}): archived {} statements / {} histograms; pruned {} statements / {} histograms",
                out.display(),
                summary.statements_archived,
                summary.histograms_archived,
                summary.statements_pruned,
                summary.histograms_pruned
            );
            Ok(())
        }
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // `{:#}` on an anyhow error prints every cause, not only the context.
            eprintln!("error: {:#}", anyhow::Error::from(e));
            std::process::ExitCode::FAILURE
        }
    }
}
