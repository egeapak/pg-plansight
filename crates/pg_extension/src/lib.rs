//! `pg_plansight` — a PostgreSQL extension that captures cumulative
//! auto_explain query statistics and exposes them via SQL.
//!
//! Phase 1 (this module) provides the SQL-queryable surface and a manual
//! ingest entry point: `plansight_ingest(text)` parses a chunk of
//! auto_explain log output with the shared core parser, groups it by query
//! fingerprint, and folds the per-group aggregates into the cumulative
//! `plansight.statements` table. Later phases add automatic in-process
//! capture (an `ExecutorEnd` hook + background-worker flush).

use pgrx::guc::{GucContext, GucFlags, GucSetting};
use pgrx::prelude::*;

#[cfg(not(feature = "pg12"))]
::pgrx::pg_module_magic!(name, version);
#[cfg(feature = "pg12")]
::pgrx::pg_module_magic!();

// Ship the schema (tables + views) as part of the extension, before any
// function that references it.
extension_sql_file!("../sql/schema.sql", name = "plansight_schema", bootstrap);

// Lock privileged/mutating functions down (REVOKE EXECUTE FROM PUBLIC). Marked
// `finalize` so it is emitted AFTER pgrx has generated every CREATE FUNCTION,
// which the REVOKEs reference by name.
extension_sql_file!(
    "../sql/privileges.sql",
    name = "plansight_privileges",
    finalize
);

mod aggregate;
mod bgworker;
mod compat;
mod hook;
mod ring;

use compat::{string_guc, StringGuc};

use aggregate::StatRow;

// ---- GUCs (configuration), all reloadable on SIGHUP ------------------------

/// Capture source for the background worker.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureMode {
    /// No automatic capture (manual `plansight_ingest` still works).
    Off,
    /// Phase 2a: tail the auto_explain log file (`plansight.log_path`).
    Log,
    /// Phase 2b: in-process executor hook → shmem ring, drained by the worker.
    Hook,
}

impl CaptureMode {
    fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "log" => CaptureMode::Log,
            "hook" => CaptureMode::Hook,
            _ => CaptureMode::Off,
        }
    }
}

/// How the worker captures statistics: `off`, `log` (tail auto_explain log), or
/// `hook` (in-process executor hook — Phase 2b). The two capture sources are
/// mutually exclusive to avoid double-counting the same execution.
pub(crate) static GUC_CAPTURE_MODE: StringGuc = string_guc(Some(c"off"));
/// Absolute path to the auto_explain log file the worker tails (`log` mode).
pub(crate) static GUC_LOG_PATH: StringGuc = string_guc(None);
/// Database the worker connects to (must have the extension installed).
pub(crate) static GUC_DATABASE: StringGuc = string_guc(Some(c"postgres"));
/// How often (seconds) the worker drains new content.
pub(crate) static GUC_FLUSH_INTERVAL: GucSetting<i32> = GucSetting::<i32>::new(10);
/// Minutes of per-minute history kept in `plansight.metrics_window`.
pub(crate) static GUC_METRICS_WINDOW_MINUTES: GucSetting<i32> = GucSetting::<i32>::new(15);
/// Most rows the worker keeps in `plansight.statements`; the least recently seen
/// ones are removed first. 0 = no limit.
pub(crate) static GUC_MAX_STATEMENTS: GucSetting<i32> = GucSetting::<i32>::new(10_000);
/// Days of hourly history the worker keeps in `plansight.query_histogram`.
/// 0 = no limit.
pub(crate) static GUC_HISTOGRAM_RETENTION_DAYS: GucSetting<i32> = GucSetting::<i32>::new(90);
/// In `hook` mode, skip capturing executions faster than this (milliseconds).
///
/// Defaults to 1 ms rather than 0. At 0 every statement is captured, including
/// the sub-millisecond point queries that dominate OLTP traffic and where the
/// capture overhead is proportionally largest — while the shared-memory ring
/// (`RING_CAP` records per `flush_interval`) can only carry a small fraction of
/// them, so the render cost is paid and the record then dropped. 1 ms keeps the
/// queries worth analysing and sheds the bulk of the volume. Set 0 to capture
/// everything.
pub(crate) static GUC_MIN_DURATION_MS: GucSetting<f64> = GucSetting::<f64>::new(1.0);
/// Executions whose duration exceeds this (ms) are counted as SLO breaches in
/// StatRow.slo_breaches. 0 (default) disables breach counting.
pub(crate) static GUC_SLO_THRESHOLD_MS: GucSetting<f64> = GucSetting::<f64>::new(0.0);
/// In `hook` mode, UPSERT synchronously in the backend instead of via the
/// shared-memory ring + worker. Heavy on the hot path; for tests/debug only.
pub(crate) static GUC_SYNCHRONOUS: GucSetting<bool> = GucSetting::<bool>::new(false);
/// In `hook` mode, fraction of executions to capture (0.0–1.0). Decided in
/// ExecutorStart, so unsampled queries skip timing instrumentation entirely.
///
/// Defaults to 0.8, not 1.0: the decision is made before instrumentation is
/// installed, so an unsampled execution costs a single branch rather than a
/// full EXPLAIN ANALYZE. Combined with the `min_duration_ms` gate this keeps
/// aggregate statistics representative while leaving headroom on the hot path
/// and in the capture ring. Raise to 1.0 for exhaustive capture on a workload
/// you know is low-volume.
pub(crate) static GUC_SAMPLE_RATE: GucSetting<f64> = GucSetting::<f64>::new(0.8);
/// In `hook` mode, also capture per-node buffer and WAL usage in the plan, which
/// the BufferWal analyzer turns into temp-spill / cache-miss / WAL findings. On
/// by default; set off to shed the executor accounting overhead.
pub(crate) static GUC_TRACK_IO: GucSetting<bool> = GucSetting::<bool>::new(true);
/// In `hook` mode, also capture queries nested inside functions/triggers. Off by
/// default (top-level only, like pg_stat_statements) to avoid double-counting.
pub(crate) static GUC_TRACK_NESTED: GucSetting<bool> = GucSetting::<bool>::new(false);
/// When on, accumulate per-phase hot-path timings (see `plansight_capture_timings`).
/// A few ns/capture when on; a single branch when off.
pub(crate) static GUC_PROFILE: GucSetting<bool> = GucSetting::<bool>::new(false);
/// In `hook` mode, include non-default planner GUCs (EXPLAIN SETTINGS) in the
/// plan. On by default; `get_explain_guc_options` scans all GUCs per render, so
/// set off to shave that from the render hot path.
pub(crate) static GUC_TRACK_SETTINGS: GucSetting<bool> = GucSetting::<bool>::new(true);
/// In `hook` mode, include per-node *timing* (`INSTRUMENT_TIMER`) in the plan.
/// On by default. Off drops the per-node `gettimeofday` accounting during
/// execution — the dominant EXPLAIN-ANALYZE overhead — and the per-node time in
/// the render, while still recording per-node row counts; whole-query duration
/// is always measured (so the `min_duration_ms` gate is unaffected).
pub(crate) static GUC_TRACK_TIMING: GucSetting<bool> = GucSetting::<bool>::new(true);
/// In `hook` mode, include the estimated cost columns (EXPLAIN `COSTS`) in the
/// rendered plan. On by default; render-only (no execution cost).
pub(crate) static GUC_TRACK_COSTS: GucSetting<bool> = GucSetting::<bool>::new(true);
/// In `hook` mode, render with EXPLAIN `VERBOSE` (output columns, schema-
/// qualified names). Off by default; render-only.
pub(crate) static GUC_TRACK_VERBOSE: GucSetting<bool> = GucSetting::<bool>::new(false);
/// In `hook` mode, render and store the query plan. On by default. Off =
/// *stats-only*: skip the EXPLAIN render **and** all per-node instrumentation,
/// recording only timing/calls aggregates (no plan, no plan analysis) at minimal
/// hot-path cost. Whole-query duration is still measured for the gate.
pub(crate) static GUC_CAPTURE_PLAN: GucSetting<bool> = GucSetting::<bool>::new(true);
/// In `hook` mode, sampling strategy. `random` decides each execution
/// independently; `query_id` is stratified — the first execution of each
/// `queryId` is always captured and the rest sampled at `sample_rate`, so a
/// rarely-run query shape is not starved by a very frequent one. Falls back to
/// `random` when the queryId is unavailable (PG12/PG13, or compute_query_id off).
pub(crate) static GUC_SAMPLE_BY: StringGuc = string_guc(Some(c"random"));
/// Enable online multivariate drift detection (`plansight.query_drift`) during
/// background-worker, manual-ingest, and synchronous hook-mode persistence. On by default.
pub(crate) static GUC_DRIFT_ENABLED: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Sampling strategy parsed from `plansight.sample_by`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SampleBy {
    Random,
    QueryId,
}

/// Current sampling strategy, parsed from the GUC (anything but `query_id` is
/// treated as `random`).
pub(crate) fn sample_by() -> SampleBy {
    let is_qid = GUC_SAMPLE_BY
        .get()
        .and_then(|c| {
            c.to_str()
                .ok()
                .map(|s| s.trim().eq_ignore_ascii_case("query_id"))
        })
        .unwrap_or(false);
    if is_qid {
        SampleBy::QueryId
    } else {
        SampleBy::Random
    }
}

/// Current capture mode, parsed from the GUC.
pub(crate) fn capture_mode() -> CaptureMode {
    GUC_CAPTURE_MODE
        .get()
        .and_then(|c| c.to_str().ok().map(CaptureMode::parse))
        .unwrap_or(CaptureMode::Off)
}

#[pg_guard]
pub extern "C-unwind" fn _PG_init() {
    compat::define_string_guc(
        c"plansight.capture_mode",
        c"Automatic capture source: off, log (tail auto_explain log), or hook (in-process).",
        c"log and hook are mutually exclusive. Manual plansight_ingest always works. \
          Superuser-settable per session (e.g. SET plansight.capture_mode='hook').",
        &GUC_CAPTURE_MODE,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_string_guc(
        c"plansight.log_path",
        c"Absolute path to the auto_explain log file to tail (log mode).",
        c"Empty disables log-mode capture. Requires auto_explain text logging.",
        &GUC_LOG_PATH,
        GucContext::Sighup,
        GucFlags::default(),
    );
    compat::define_string_guc(
        c"plansight.database",
        c"Database the background worker connects to (must have the extension).",
        c"The worker writes cumulative stats into this database. Sighup rather than \
          Postmaster so CREATE EXTENSION without shared_preload_libraries does not \
          FATAL the backend; the worker reads it once at startup, so changing it \
          requires restarting the worker (or the server).",
        &GUC_DATABASE,
        GucContext::Sighup,
        GucFlags::default(),
    );
    compat::define_int_guc(
        c"plansight.flush_interval",
        c"Seconds between background flushes.",
        c"",
        &GUC_FLUSH_INTERVAL,
        1,
        3600,
        GucContext::Sighup,
        GucFlags::default(),
    );
    compat::define_int_guc(
        c"plansight.metrics_window_minutes",
        c"Minutes of per-minute history kept for the plansight.metrics_recent view.",
        c"Older rows are purged on each flush. The window is short-lived by design; \
          the cumulative plansight.metrics views are unaffected.",
        &GUC_METRICS_WINDOW_MINUTES,
        1,
        1440,
        GucContext::Sighup,
        GucFlags::default(),
    );
    compat::define_int_guc(
        c"plansight.max_statements",
        c"Most rows the background worker keeps in plansight.statements; 0 = no limit.",
        c"The least recently seen statements are removed first, with their histogram \
          and drift rows. Checked about once a minute, so the table can be larger \
          for a short time.",
        &GUC_MAX_STATEMENTS,
        0,
        i32::MAX,
        GucContext::Sighup,
        GucFlags::default(),
    );
    compat::define_int_guc(
        c"plansight.histogram_retention_days",
        c"Days of hourly history the worker keeps in plansight.query_histogram; 0 = no limit.",
        c"Checked about once a minute while statistics are being stored.",
        &GUC_HISTOGRAM_RETENTION_DAYS,
        0,
        36_500,
        GucContext::Sighup,
        GucFlags::default(),
    );
    compat::define_float_guc(
        c"plansight.min_duration_ms",
        c"In hook mode, skip capturing executions faster than this (milliseconds).",
        c"Superuser-settable per session.",
        &GUC_MIN_DURATION_MS,
        0.0,
        f64::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_float_guc(
        c"plansight.slo_threshold_ms",
        c"Executions slower than this (ms) are counted as SLO breaches; 0 disables.",
        c"Applied at aggregation time against the current threshold (not retroactive). \
          Superuser-settable per session.",
        &GUC_SLO_THRESHOLD_MS,
        0.0,
        f64::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_float_guc(
        c"plansight.sample_rate",
        c"In hook mode, fraction of executions to capture (0.0-1.0).",
        c"Decided in ExecutorStart so unsampled queries skip timing entirely. \
          Superuser-settable per session.",
        &GUC_SAMPLE_RATE,
        0.0,
        1.0,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.synchronous",
        c"In hook mode, UPSERT synchronously in the backend (tests/debug only).",
        c"Default off uses the shared-memory ring drained by the worker.",
        &GUC_SYNCHRONOUS,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.track_io",
        c"In hook mode, capture per-node buffer and WAL usage in the plan.",
        c"On by default (feeds the buffer/WAL analyzer); set off to drop the \
          executor accounting overhead. Superuser-settable per session.",
        &GUC_TRACK_IO,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.track_nested",
        c"In hook mode, also capture queries nested in functions/triggers.",
        c"Off by default (top-level only, like pg_stat_statements). \
          Superuser-settable per session.",
        &GUC_TRACK_NESTED,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.profile",
        c"Accumulate per-phase hot-path timings for plansight_capture_timings().",
        c"For benchmarking; a few ns/capture when on. Superuser-settable per session.",
        &GUC_PROFILE,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.track_settings",
        c"In hook mode, include non-default planner GUCs (EXPLAIN SETTINGS) in the plan.",
        c"On by default; set off to skip the per-render GUC scan. Superuser-settable.",
        &GUC_TRACK_SETTINGS,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.track_timing",
        c"In hook mode, capture per-node timing (EXPLAIN ANALYZE timing).",
        c"On by default. Off drops the per-node gettimeofday accounting (the main \
          ANALYZE overhead) and per-node times, keeping row counts; whole-query \
          duration is still measured. Superuser-settable per session.",
        &GUC_TRACK_TIMING,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.track_costs",
        c"In hook mode, include estimated cost columns (EXPLAIN COSTS) in the plan.",
        c"On by default; render-only. Superuser-settable per session.",
        &GUC_TRACK_COSTS,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.track_verbose",
        c"In hook mode, render with EXPLAIN VERBOSE (output columns, qualified names).",
        c"Off by default; render-only. Superuser-settable per session.",
        &GUC_TRACK_VERBOSE,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.capture_plan",
        c"In hook mode, render and store the plan. Off = stats-only (numbers, no plan).",
        c"On by default. Off skips the EXPLAIN render and per-node instrumentation \
          entirely, recording only timing/calls aggregates at minimal overhead. \
          Superuser-settable per session.",
        &GUC_CAPTURE_PLAN,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_string_guc(
        c"plansight.sample_by",
        c"In hook mode, sampling strategy: random or query_id.",
        c"random samples each execution independently; query_id is stratified \
          (first execution of each queryId always captured, the rest sampled at \
          sample_rate) so rare query shapes are not starved. Superuser-settable.",
        &GUC_SAMPLE_BY,
        GucContext::Suset,
        GucFlags::default(),
    );
    compat::define_bool_guc(
        c"plansight.drift_enabled",
        c"Enable online multivariate drift detection during persistence.",
        c"On by default. Updates per-query autoencoder drift models in \
          plansight.query_drift. In hook mode with plansight.synchronous on, this \
          adds a model read and upsert per captured query at ExecutorEnd.",
        &GUC_DRIFT_ENABLED,
        GucContext::Sighup,
        GucFlags::default(),
    );

    // The background worker, the executor hooks, and the shared-memory ring can
    // only be set up from a library loaded via shared_preload_libraries
    // (postmaster startup). When the extension is merely CREATE EXTENSION'd, skip
    // them; manual ingest and all SQL functions still work.
    if unsafe { pg_sys::process_shared_preload_libraries_in_progress } {
        ring::init_shmem();
        bgworker::register();
        hook::install();
        // Ask core to compute queryId so hook mode can record it.
        // EnableQueryId() exists since PG14 (added together with
        // compute_query_id; pg_stat_statements calls it there too); PG12 and
        // PG13 have no core queryId computation at all.
        #[cfg(not(any(feature = "pg12", feature = "pg13")))]
        unsafe {
            pg_sys::EnableQueryId();
        }
    }
}

/// UPSERT that folds one batch's per-group aggregate into the running totals.
/// Timing counters are additive (or a min/max); the representative plan and its
/// analysis are replaced whenever a batch's slowest execution is at least as
/// slow as the stored representative.
const UPSERT_SQL: &str = r#"
INSERT INTO plansight.statements
    (fingerprint, normalized_query, representative_sql, representative_plan, calls,
     total_time_ms, sum_sq_time_ms, min_time_ms, max_time_ms, first_seen, last_seen,
     complexity, metadata, plan_analysis, query_id, slo_breaches, database, latency_buckets)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, to_timestamp($10), to_timestamp($11),
        $12, $13, $14, $15, $16, COALESCE($17, current_database()::text), $18)
ON CONFLICT (fingerprint, database) DO UPDATE SET
    calls          = plansight.statements.calls + EXCLUDED.calls,
    total_time_ms  = plansight.statements.total_time_ms + EXCLUDED.total_time_ms,
    sum_sq_time_ms = plansight.statements.sum_sq_time_ms + EXCLUDED.sum_sq_time_ms,
    slo_breaches   = plansight.statements.slo_breaches + EXCLUDED.slo_breaches,
    latency_buckets = plansight.add_bucket_arrays(plansight.statements.latency_buckets,
                                                  EXCLUDED.latency_buckets),
    min_time_ms    = LEAST(plansight.statements.min_time_ms, EXCLUDED.min_time_ms),
    max_time_ms    = GREATEST(plansight.statements.max_time_ms, EXCLUDED.max_time_ms),
    first_seen     = LEAST(plansight.statements.first_seen, EXCLUDED.first_seen),
    last_seen      = GREATEST(plansight.statements.last_seen, EXCLUDED.last_seen),
    -- Refresh the representative + its analysis only when this batch's slowest
    -- execution is at least as slow as the stored one.
    representative_sql  = CASE WHEN EXCLUDED.max_time_ms >= plansight.statements.max_time_ms
                              THEN EXCLUDED.representative_sql  ELSE plansight.statements.representative_sql  END,
    representative_plan = CASE WHEN EXCLUDED.max_time_ms >= plansight.statements.max_time_ms
                              THEN EXCLUDED.representative_plan ELSE plansight.statements.representative_plan END,
    complexity          = CASE WHEN EXCLUDED.max_time_ms >= plansight.statements.max_time_ms
                              THEN EXCLUDED.complexity          ELSE plansight.statements.complexity          END,
    metadata            = CASE WHEN EXCLUDED.max_time_ms >= plansight.statements.max_time_ms
                              THEN EXCLUDED.metadata            ELSE plansight.statements.metadata            END,
    plan_analysis       = CASE WHEN EXCLUDED.max_time_ms >= plansight.statements.max_time_ms
                              THEN EXCLUDED.plan_analysis       ELSE plansight.statements.plan_analysis       END,
    -- Keep the representative's queryId; never overwrite a known id with NULL.
    query_id            = CASE WHEN EXCLUDED.max_time_ms >= plansight.statements.max_time_ms
                              THEN COALESCE(EXCLUDED.query_id, plansight.statements.query_id)
                              ELSE COALESCE(plansight.statements.query_id, EXCLUDED.query_id) END
"#;

/// UPSERT for one (fingerprint, database, hour-bucket) histogram row. Additive.
const HISTOGRAM_UPSERT_SQL: &str = r#"
INSERT INTO plansight.query_histogram
    (fingerprint, bucket, calls, total_time_ms, min_time_ms, max_time_ms, database)
VALUES ($1, to_timestamp($2), $3, $4, $5, $6, COALESCE($7, current_database()::text))
ON CONFLICT (fingerprint, database, bucket) DO UPDATE SET
    calls         = plansight.query_histogram.calls + EXCLUDED.calls,
    total_time_ms = plansight.query_histogram.total_time_ms + EXCLUDED.total_time_ms,
    min_time_ms   = LEAST(plansight.query_histogram.min_time_ms, EXCLUDED.min_time_ms),
    max_time_ms   = GREATEST(plansight.query_histogram.max_time_ms, EXCLUDED.max_time_ms)
"#;

/// UPSERT for one (fingerprint, database, minute) metrics-window row. Additive.
const WINDOW_UPSERT_SQL: &str = r#"
INSERT INTO plansight.metrics_window
    (database, fingerprint, minute, calls, total_time_ms, latency_buckets)
VALUES (COALESCE($1, current_database()::text), $2, to_timestamp($3), $4, $5, $6)
ON CONFLICT (database, fingerprint, minute) DO UPDATE SET
    calls           = plansight.metrics_window.calls + EXCLUDED.calls,
    total_time_ms   = plansight.metrics_window.total_time_ms + EXCLUDED.total_time_ms,
    latency_buckets = plansight.add_bucket_arrays(plansight.metrics_window.latency_buckets,
                                                  EXCLUDED.latency_buckets)
"#;

/// Parse a chunk of auto_explain log output and fold its query statistics into
/// the cumulative `plansight.statements` table. Returns the number of distinct
/// query groups written.
///
/// This is the manual ingest path: useful for importing existing logs and for
/// testing. Automatic in-process capture arrives in a later phase.
#[pg_extern]
fn plansight_ingest(log_text: &str) -> i64 {
    let rows = aggregate::aggregate_log(
        log_text,
        GUC_SLO_THRESHOLD_MS.get(),
        server_log_line_prefix(),
    );
    if rows.is_empty() {
        return 0;
    }
    Spi::connect_mut(|client| persist_rows(client, &rows))
        .unwrap_or_else(|e| error!("plansight_ingest: failed to persist statistics: {e}"))
}

/// The server's own `log_line_prefix`, used to read databases out of log text.
/// An unparseable setting falls back to PostgreSQL's default (no database);
/// `plansight_check()` reports it.
pub(crate) fn server_log_line_prefix() -> pg_plansight_core::LogLinePrefix {
    pg_plansight_core::LogLinePrefix::parse(&server_log_line_format()).unwrap_or_default()
}

fn shared_preload_libraries() -> String {
    // SAFETY: shared_preload_libraries_string is either null or a NUL-terminated
    // GUC string that lives for the process.
    unsafe {
        let ptr = pg_sys::shared_preload_libraries_string;
        if ptr.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

fn server_log_line_format() -> String {
    // SAFETY: Log_line_prefix is either null or a NUL-terminated GUC string that
    // lives for the process.
    unsafe {
        let ptr = pg_sys::Log_line_prefix;
        if ptr.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

/// Fold a batch of aggregated rows into the cumulative tables on an open SPI
/// connection. Shared by the manual ingest function and synchronous hook mode;
/// bypasses the worker-local drift model cache so caller-level rollbacks and
/// concurrent sessions stay transaction-safe.
/// Returns the number of distinct query groups written.
pub(crate) fn persist_rows(
    client: &mut pgrx::spi::SpiClient<'_>,
    rows: &[StatRow],
) -> Result<i64, spi::Error> {
    let mut staged = Vec::new();
    persist_rows_with_drift_cache(client, rows, false, &mut staged)
}

/// Fold a batch of aggregated rows into the cumulative tables on an open SPI
/// connection. When `use_cache` is true (background worker flush), updated
/// [`pg_plansight_core::ml::DriftModel`]s are appended to `staged` rather than
/// mutating the worker-local cache mid-transaction; the caller must commit
/// `staged` only after the surrounding transaction commits.
pub(crate) fn persist_rows_with_drift_cache(
    client: &mut pgrx::spi::SpiClient<'_>,
    rows: &[StatRow],
    use_cache: bool,
    staged: &mut bgworker::StagedDrift,
) -> Result<i64, spi::Error> {
    // Lock rows in a deterministic (fingerprint-sorted) order. The input order
    // is HashMap-nondeterministic, so two concurrent writers — e.g. a
    // synchronous-mode backend and the background worker draining the ring —
    // could otherwise UPSERT the same conflicting fingerprints in opposite
    // orders and deadlock on plansight.statements. A consistent lock order makes
    // that impossible (one writer simply waits for the other).
    let mut ordered: Vec<&StatRow> = rows.iter().collect();
    ordered
        .sort_unstable_by(|a, b| (&a.fingerprint, &a.database).cmp(&(&b.fingerprint, &b.database)));

    // Minutes older than the retention window would be purged right away.
    let window_cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
        - f64::from(GUC_METRICS_WINDOW_MINUTES.get()) * 60.0;
    // Skip drift when the table is missing: the binary can be newer than the
    // installed extension SQL (shared library upgraded, ALTER EXTENSION UPDATE
    // not run yet). Failing here would abort the whole persist and stop
    // statistics ingestion, not only drift.
    let drift_enabled = GUC_DRIFT_ENABLED.get()
        && ordered.iter().any(|r| r.drift_features.is_some())
        && client
            .select(
                "SELECT to_regclass('plansight.query_drift') IS NOT NULL",
                Some(1),
                &[],
            )?
            .first()
            .get::<bool>(1)?
            .unwrap_or(false);
    // Resolve `database = None` (hook captures) to the actual current database
    // once per flush so hook and log/ingest captures share the same drift cache key.
    let current_db: Option<String> = if drift_enabled
        && ordered
            .iter()
            .any(|r| r.drift_features.is_some() && r.database.is_none())
    {
        client
            .select("SELECT current_database()::text", Some(1), &[])?
            .first()
            .get::<String>(1)?
    } else {
        None
    };
    let mut written = 0i64;
    for row in ordered {
        // Statement row first so the histogram's and query_drift's FKs are
        // satisfied within the same transaction.
        client.update(
            UPSERT_SQL,
            None,
            &[
                row.fingerprint.as_str().into(),
                row.normalized_query.as_str().into(),
                row.representative_sql.as_str().into(),
                row.representative_plan.as_str().into(),
                row.calls.into(),
                row.total_time_ms.into(),
                row.sum_sq_time_ms.into(),
                row.min_time_ms.into(),
                row.max_time_ms.into(),
                row.first_seen_epoch.into(),
                row.last_seen_epoch.into(),
                row.complexity.clone().map(pgrx::JsonB).into(),
                row.metadata.clone().map(pgrx::JsonB).into(),
                row.plan_analysis.clone().map(pgrx::JsonB).into(),
                row.query_id.into(),
                row.slo_breaches.into(),
                row.database.as_deref().into(),
                row.latency_buckets.clone().into(),
            ],
        )?;

        // Write this row's window buckets in deterministic minute order so
        // concurrent writers never deadlock on metrics_window rows.
        let mut window: Vec<&_> = row
            .window
            .iter()
            .filter(|w| w.minute_epoch >= window_cutoff)
            .collect();
        window.sort_unstable_by(|a, b| a.minute_epoch.total_cmp(&b.minute_epoch));
        for w in window {
            client.update(
                WINDOW_UPSERT_SQL,
                None,
                &[
                    row.database.as_deref().into(),
                    row.fingerprint.as_str().into(),
                    w.minute_epoch.into(),
                    w.calls.into(),
                    w.total_time_ms.into(),
                    w.latency_buckets.clone().into(),
                ],
            )?;
        }

        // Same rationale: write this row's buckets in a stable bucket order.
        let mut buckets: Vec<&_> = row.histogram.iter().collect();
        buckets.sort_unstable_by(|a, b| {
            a.bucket_epoch
                .partial_cmp(&b.bucket_epoch)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for b in buckets {
            client.update(
                HISTOGRAM_UPSERT_SQL,
                None,
                &[
                    row.fingerprint.as_str().into(),
                    b.bucket_epoch.into(),
                    b.calls.into(),
                    b.total_time_ms.into(),
                    b.min_time_ms.into(),
                    b.max_time_ms.into(),
                    row.database.as_deref().into(),
                ],
            )?;
        }

        if drift_enabled {
            if let Some(ref fv) = row.drift_features {
                bgworker::update_and_persist_drift(
                    client,
                    &row.fingerprint,
                    row.database.as_deref(),
                    current_db.as_deref(),
                    fv,
                    use_cache,
                    staged,
                )?;
            }
        }
        written += 1;
    }
    client.update(
        "DELETE FROM plansight.metrics_window \
         WHERE minute < now() - make_interval(mins => $1)",
        None,
        &[GUC_METRICS_WINDOW_MINUTES.get().into()],
    )?;
    Ok(written)
}

/// Most statements that one [`enforce_retention`] call removes.
pub(crate) const RETENTION_BATCH: usize = 10_000;

/// Apply `plansight.max_statements` and `plansight.histogram_retention_days`.
/// Returns how many statements and histogram rows were removed. Call it again
/// while it removes [`RETENTION_BATCH`] statements.
pub(crate) fn enforce_retention(
    client: &mut pgrx::spi::SpiClient<'_>,
    max_statements: i32,
    histogram_days: i32,
) -> Result<(usize, usize), spi::Error> {
    let mut removed = (0, 0);
    // Count first: that needs no sort, and most runs have nothing to remove.
    let excess = if max_statements > 0 {
        client
            .select("SELECT count(*) FROM plansight.statements", Some(1), &[])?
            .first()
            .get::<i64>(1)?
            .unwrap_or(0)
            - i64::from(max_statements)
    } else {
        0
    };
    if excess > 0 {
        // The histogram and drift rows go with it (ON DELETE CASCADE).
        removed.0 = client
            .update(
                "DELETE FROM plansight.statements s USING ( \
                     SELECT fingerprint, database FROM plansight.statements \
                     ORDER BY last_seen, fingerprint, database LIMIT $1 \
                 ) old \
                 WHERE s.fingerprint = old.fingerprint AND s.database = old.database",
                None,
                &[excess.min(RETENTION_BATCH as i64).into()],
            )?
            .len();
    }
    if histogram_days > 0 {
        removed.1 = client
            .update(
                "DELETE FROM plansight.query_histogram \
                 WHERE bucket < now() - make_interval(days => $1)",
                None,
                &[histogram_days.into()],
            )?
            .len();
    }
    Ok(removed)
}

/// Pretty-print a SQL statement using the same formatter the analyzer/TUI uses.
/// We store only the raw `representative_sql`; callers format on demand, e.g.
/// `SELECT plansight_format(representative_sql) FROM plansight.statements`.
#[pg_extern(immutable, parallel_safe)]
fn plansight_format(sql: &str) -> String {
    pg_plansight_core::format_sql_query(sql)
}

/// The grouping fingerprint of a statement: the id stored in
/// `plansight.statements.fingerprint`, reported by the CLI export as
/// `query_hash` and used by the exporter as `normalized_query_hash`.
#[pg_extern(immutable, parallel_safe)]
fn plansight_fingerprint(sql: &str) -> String {
    pg_plansight_core::calculate_query_fingerprint(sql).unwrap_or_default()
}

/// Discard all accumulated statistics, like `pg_stat_statements_reset()`.
/// CASCADE also clears the dependent `query_histogram` and `query_drift`;
/// the worker's tailing offset is intentionally left intact so reset does not
/// re-ingest the log.
#[pg_extern]
fn plansight_reset() {
    Spi::run("TRUNCATE plansight.statements, plansight.metrics_window CASCADE")
        .unwrap_or_else(|e| error!("plansight_reset: {e}"));
    ring::bump_drift_reset_gen();
    bgworker::clear_drift_cache();
}

/// Observability for `hook` mode: current config, shared-ring counters, and the
/// extension's own per-query overhead (the latency it adds at ExecutorEnd —
/// render + ring push / sync persist, *excluding* per-node execution
/// instrumentation). `overhead_calls` is how many captures ran; the µs columns
/// show how cheap (or not) capture is. `dropped_total` rising means the ring
/// overflows between worker drains. `foreign_total` counts captures from
/// databases other than `plansight.database`, which are discarded. The overhead counters reset with
/// `plansight_reset_stats()`.
/// Raise a clean PostgreSQL error when the shared-memory ring is unavailable
/// (library not in shared_preload_libraries). Without this, touching the ring
/// panics inside pgrx's lock with an opaque "PgLwLock was not initialized".
fn require_preloaded() {
    if !ring::is_available() {
        error!(
            "pg_plansight is not loaded via shared_preload_libraries; \
             in-process capture and ring statistics are unavailable. \
             Add 'pg_plansight' to shared_preload_libraries and restart PostgreSQL."
        );
    }
}

#[pg_extern]
#[allow(clippy::type_complexity)] // pgrx needs the literal TableIterator type here
fn plansight_capture_stats() -> TableIterator<
    'static,
    (
        name!(capture_mode, String),
        name!(sample_rate, f64),
        name!(min_duration_ms, f64),
        name!(synchronous, bool),
        name!(ring_capacity, i64),
        name!(ring_pending, i64),
        name!(captured_total, i64),
        name!(dropped_total, i64),
        name!(last_drain_epoch, f64),
        name!(overhead_calls, i64),
        name!(overhead_mean_us, f64),
        name!(overhead_min_us, f64),
        name!(overhead_max_us, f64),
        name!(overhead_stddev_us, f64),
        name!(foreign_total, i64),
    ),
> {
    require_preloaded();
    let mode = match capture_mode() {
        CaptureMode::Off => "off",
        CaptureMode::Log => "log",
        CaptureMode::Hook => "hook",
    };
    let (pending, captured, dropped, last_drain_epoch) = ring::stats();
    let (oc, osum, osumsq, omin, omax) = ring::overhead_stats();
    let (mean_us, min_us, max_us, stddev_us) = if oc == 0 {
        (0.0, 0.0, 0.0, 0.0)
    } else {
        let n = oc as f64;
        let mean_ns = osum as f64 / n;
        let var_ns2 = (osumsq as f64 / n - mean_ns * mean_ns).max(0.0);
        (
            mean_ns / 1000.0,
            omin as f64 / 1000.0,
            omax as f64 / 1000.0,
            var_ns2.sqrt() / 1000.0,
        )
    };
    TableIterator::once((
        mode.to_string(),
        GUC_SAMPLE_RATE.get(),
        GUC_MIN_DURATION_MS.get(),
        GUC_SYNCHRONOUS.get(),
        ring::capacity() as i64,
        pending as i64,
        captured as i64,
        dropped as i64,
        last_drain_epoch,
        oc as i64,
        mean_us,
        min_us,
        max_us,
        stddev_us,
        ring::foreign_total() as i64,
    ))
}

/// Reset the self-overhead accumulator surfaced by `plansight_capture_stats()`
/// (the `overhead_*` columns). Independent of `plansight_reset()`, which clears
/// the cumulative `plansight.statements` data; the lifetime ring counters
/// (`captured_total`/`dropped_total`) are left intact.
#[pg_extern]
fn plansight_reset_stats() {
    require_preloaded();
    ring::reset_overhead();
}

/// First column of the first row, `None` on NULL, no row or an `spi::Error`.
/// Unlike `Spi::get_one` this runs read-only, so it also works on a standby.
fn read_one<T: FromDatum + IntoDatum>(sql: &str) -> Option<T> {
    Spi::connect(|client| client.select(sql, Some(1), &[])?.first().get::<T>(1))
        .ok()
        .flatten()
}

/// Configuration doctor: report inconsistencies between the `plansight.*`
/// settings, `shared_preload_libraries`, the active database, and (for log mode)
/// the co-loaded `auto_explain` GUCs. Each row is `(severity, category, message)`
/// where severity is `error` (capture won't work), `warning` (works, but likely
/// not as intended), `info` (a benign interaction), or `ok` (nothing found).
/// Run `SELECT * FROM plansight_check();` after configuring the extension.
#[pg_extern]
#[allow(clippy::type_complexity)]
fn plansight_check() -> TableIterator<
    'static,
    (
        name!(severity, String),
        name!(code, String),
        name!(category, String),
        name!(message, String),
    ),
> {
    let mut out: Vec<(String, String, String, String)> = Vec::new();
    macro_rules! add {
        ($sev:expr, $code:expr, $cat:expr, $msg:expr) => {
            out.push((
                $sev.to_string(),
                $code.to_string(),
                $cat.to_string(),
                $msg.to_string(),
            ))
        };
    }
    // Read a (possibly foreign / possibly unset) GUC; None if it doesn't exist.
    let get = |name: &str| -> Option<String> {
        read_one::<String>(&format!("SELECT current_setting('{name}', true)"))
            .filter(|s| !s.is_empty())
    };
    let our_guc = |g: &StringGuc| -> String {
        g.get()
            .and_then(|c| c.to_str().ok().map(|s| s.to_string()))
            .unwrap_or_default()
    };

    // Read from the server variable: the GUC is superuser-only, and plansight_check()
    // must work for pg_read_all_stats roles.
    fn normalize_preload_entry(entry: &str) -> &str {
        let trimmed = entry.trim().trim_matches('"');
        trimmed.strip_prefix("$libdir/").unwrap_or(trimmed)
    }
    let preload_list = shared_preload_libraries();
    let preloaded = preload_list
        .split(',')
        .any(|s| normalize_preload_entry(s) == "pg_plansight");
    let mode = capture_mode();

    if !preloaded {
        match mode {
            CaptureMode::Off => add!(
                "info",
                "preload.not_loaded_off",
                "preload",
                "pg_plansight is not in shared_preload_libraries; only manual \
                 plansight_ingest() works (no background worker or executor hooks)."
            ),
            _ => add!(
                "error",
                "preload.not_loaded",
                "preload",
                "capture_mode is set but pg_plansight is not in \
                 shared_preload_libraries — the background worker and executor hooks \
                 are NOT running. Add it to shared_preload_libraries and restart."
            ),
        }
    }

    let want_db = our_guc(&GUC_DATABASE);
    // current_database() is of SQL type `name`; cast to text so get_one::<String>
    // doesn't silently fail (which would falsely look like a DB mismatch).
    let cur_db = read_one::<String>("SELECT current_database()::text").unwrap_or_default();
    if !want_db.is_empty() && want_db != cur_db {
        // An error, not a warning, whenever capture is actually enabled: the
        // worker filters drained records to its own database and *discards* the
        // rest, so a mismatch means 100% of captures are dropped. The default
        // (`postgres`) is wrong for the normal deployment — extension created
        // in the application database — so this is the failure most installs
        // hit first, and it is otherwise silent apart from a periodic
        // "foreign records dropped" line.
        // In log mode the worker ingests every database's lines into
        // plansight.database, so an extension elsewhere only loses its local
        // helpers; only hook capture is really discarded.
        let severity = if mode == CaptureMode::Hook {
            "error"
        } else {
            "warning"
        };
        add!(
            severity,
            "database.mismatch",
            "database",
            format!(
                "the background worker writes to database '{want_db}' \
                 (plansight.database), but this extension is in '{cur_db}'. Every \
                 capture made here is discarded — set plansight.database = '{cur_db}' \
                 (and reload), or create the extension in '{want_db}'."
            )
        );
    }

    // A parameter set in postgresql.conf exists even when the library that owns
    // it is not loaded. pg_settings lists only parameters that a library defined.
    let auto_explain_loaded = read_one::<bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_settings WHERE name = 'auto_explain.log_min_duration')",
    )
    .unwrap_or(false);

    match mode {
        CaptureMode::Log => {
            if our_guc(&GUC_LOG_PATH).trim().is_empty() {
                add!(
                    "error",
                    "log.path_empty",
                    "log",
                    "capture_mode=log but plansight.log_path is empty — nothing is tailed."
                );
            }
            if !auto_explain_loaded {
                add!(
                    "error",
                    "log.auto_explain_missing",
                    "log",
                    "capture_mode=log needs auto_explain loaded (shared_preload_libraries) \
                     to write plans to the log."
                );
            } else {
                for finding in
                    pg_plansight_core::checks::check_log_line_prefix(&server_log_line_format())
                {
                    let finding = finding.capped(pg_plansight_core::checks::Severity::Warn);
                    add!(
                        finding.severity.as_str(),
                        finding.code,
                        finding.category,
                        finding.message
                    );
                }
                let settings = pg_plansight_core::checks::AutoExplainSettings {
                    log_min_duration: get("auto_explain.log_min_duration"),
                    log_analyze: get("auto_explain.log_analyze"),
                    log_format: get("auto_explain.log_format"),
                };
                for finding in pg_plansight_core::checks::check_auto_explain(&settings) {
                    add!(
                        finding.severity.as_str(),
                        finding.code,
                        finding.category,
                        finding.message
                    );
                }
            }
        }
        CaptureMode::Hook => {
            if GUC_SAMPLE_RATE.get() <= 0.0 {
                add!(
                    "warning",
                    "hook.sample_rate_zero",
                    "hook",
                    "sample_rate=0 — hook mode captures nothing."
                );
            }
            if GUC_SAMPLE_RATE.get() > 0.0 && GUC_SAMPLE_RATE.get() < 1.0 {
                add!(
                    "info",
                    "hook.sampled",
                    "hook",
                    format!(
                        "sample_rate={}: calls, total times and histograms count only the \
                         sampled executions and are not scaled up. Set sample_rate = 1 for \
                         full counts.",
                        GUC_SAMPLE_RATE.get()
                    )
                );
            }
            if unsafe { pg_sys::RecoveryInProgress() } {
                add!(
                    "warning",
                    "hook.standby",
                    "hook",
                    "this server is a standby: hook mode captures nothing here until it \
                     is promoted."
                );
            }
            // Co-loading auto_explain ahead of pg_plansight silently disables
            // hook capture: auto_explain's ExecutorStart allocates
            // queryDesc->totaltime first, so we never take ownership of the
            // instrumentation and never record a sample. There is no error and
            // no warning at runtime — capture just returns nothing — so surface
            // it here. Preload order is what matters, not mere co-existence.
            if auto_explain_loaded
                && get("auto_explain.log_min_duration").is_some_and(|v| v.trim() != "-1")
            {
                let position_of = |needle: &str| {
                    preload_list
                        .split(',')
                        .map(normalize_preload_entry)
                        .position(|entry| entry == needle)
                };
                // Only an explicit "auto_explain before pg_plansight" ordering
                // is a problem; anything else (either absent from the list) is
                // reported as informational rather than an error.
                let ours_first = match (position_of("pg_plansight"), position_of("auto_explain")) {
                    (Some(us), Some(them)) => us < them,
                    _ => true,
                };

                if !ours_first {
                    add!(
                        "error",
                        "hook.auto_explain_first",
                        "hook",
                        "auto_explain is preloaded BEFORE pg_plansight and is actively \
                         instrumenting queries (auto_explain.log_min_duration >= 0). It \
                         claims queryDesc->totaltime first, so hook mode captures nothing \
                         at all. Reorder shared_preload_libraries to list pg_plansight \
                         before auto_explain and restart, or set \
                         auto_explain.log_min_duration = -1."
                    );
                } else {
                    add!(
                        "info",
                        "hook.auto_explain_also",
                        "hook",
                        "auto_explain is also active. pg_plansight is preloaded first so \
                         hook capture works, but both are instrumenting every matching \
                         execution — consider disabling one to halve the overhead."
                    );
                }
            }
            if GUC_SYNCHRONOUS.get() {
                add!(
                    "warning",
                    "hook.synchronous",
                    "hook",
                    "synchronous=on UPSERTs inline on the query hot path — for tests/debug \
                     only; leave off in production (the worker drains the ring)."
                );
            }
            if sample_by() == SampleBy::QueryId {
                let qid_ok = if cfg!(any(feature = "pg12", feature = "pg13")) {
                    false
                } else {
                    get("compute_query_id").map(|v| v != "off").unwrap_or(false)
                };
                if !qid_ok {
                    add!(
                        "info",
                        "hook.no_query_id",
                        "hook",
                        "sample_by=query_id but no core queryId is available (PG12/13, or \
                         compute_query_id=off) — sampling falls back to random."
                    );
                }
            }
            if !GUC_CAPTURE_PLAN.get()
                && (GUC_TRACK_IO.get() || GUC_TRACK_SETTINGS.get() || GUC_TRACK_VERBOSE.get())
            {
                add!(
                    "info",
                    "hook.no_plan_effects",
                    "hook",
                    "capture_plan=off (stats-only) — track_io/track_settings/track_verbose \
                     have no effect (no plan is rendered)."
                );
            }
        }
        CaptureMode::Off => add!(
            "info",
            "capture.off",
            "capture",
            "capture_mode=off — no automatic capture; only manual plansight_ingest()."
        ),
    }

    if preloaded && !ring::is_available() {
        add!(
            "error",
            "preload.ring_unavailable",
            "preload",
            "pg_plansight is listed in shared_preload_libraries but the capture ring is \
             not initialised — restart PostgreSQL."
        );
    }
    let dropped = if ring::is_available() {
        ring::stats().2
    } else {
        0
    };
    if dropped > 0 {
        add!(
            "warning",
            "ring.overflow",
            "ring",
            format!(
                "the capture ring has overflowed {dropped} times (lifetime) — lower \
                 sample_rate, raise min_duration_ms, or shorten flush_interval so the \
                 worker drains more often."
            )
        );
    }

    let foreign = if ring::is_available() {
        ring::foreign_total()
    } else {
        0
    };
    if foreign > 0 {
        add!(
            "warning",
            "ring.foreign_captures",
            "ring",
            format!(
                "{foreign} capture(s) from other databases were discarded since the server \
                 started: hook mode stores only '{want_db}' (plansight.database). Set \
                 plansight.database to the database whose queries you want, and create the \
                 extension there."
            )
        );
    }

    if out.is_empty() {
        add!(
            "ok",
            "config.ok",
            "config",
            "no configuration inconsistencies detected."
        );
    }
    TableIterator::new(out)
}

/// Create (or replace) `plansight.statements_with_pgss`, a view joining the
/// cumulative stats to `pg_stat_statements` on the shared `queryid`. Call this
/// after installing pg_stat_statements (the join can't be shipped in the schema
/// because pgss may not be present at `CREATE EXTENSION` time). Returns false (and
/// warns) if pg_stat_statements isn't installed.
#[pg_extern]
fn plansight_pgss_view() -> bool {
    let has_pgss = Spi::get_one::<bool>("SELECT to_regclass('pg_stat_statements') IS NOT NULL")
        .ok()
        .flatten()
        .unwrap_or(false);
    if !has_pgss {
        warning!("pg_stat_statements is not installed; plansight.statements_with_pgss not created");
        return false;
    }
    // PG13 renamed pg_stat_statements' total_time/mean_time to *_exec_time.
    let (total_ms, mean_ms) = if cfg!(feature = "pg12") {
        ("total_time", "mean_time")
    } else {
        ("total_exec_time", "mean_exec_time")
    };
    Spi::run(&format!(
        "CREATE OR REPLACE VIEW plansight.statements_with_pgss AS \
         SELECT s.fingerprint, s.query_id, s.normalized_query, s.representative_sql, \
                s.calls AS plansight_calls, \
                s.total_time_ms / NULLIF(s.calls, 0) AS plansight_mean_ms, \
                p.calls AS pgss_calls, p.{total_ms} AS pgss_total_exec_ms, \
                p.{mean_ms} AS pgss_mean_ms, p.rows AS pgss_rows, \
                p.shared_blks_hit AS pgss_shared_hit, p.shared_blks_read AS pgss_shared_read \
         FROM plansight.statements s \
         JOIN pg_stat_statements p ON p.queryid = s.query_id"
    ))
    .unwrap_or_else(|e| error!("plansight_pgss_view: {e}"));
    // Membership makes a plain DROP EXTENSION remove the view instead of failing
    // on the dependency; it is a no-op when the view is already a member.
    let is_member = Spi::get_one::<bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_depend d \
         WHERE d.classid = 'pg_class'::regclass \
           AND d.objid = 'plansight.statements_with_pgss'::regclass \
           AND d.deptype = 'e')",
    )
    .ok()
    .flatten()
    .unwrap_or(false);
    if !is_member {
        Spi::run("ALTER EXTENSION pg_plansight ADD VIEW plansight.statements_with_pgss")
            .unwrap_or_else(|e| error!("plansight_pgss_view: {e}"));
    }
    true
}

/// Test-only: synchronously drain the capture ring and persist it in the
/// caller's transaction — i.e. do what the background worker does on its timer,
/// so async-path tests don't have to wait for the worker.
#[cfg(any(test, feature = "pg_test"))]
#[pg_extern]
fn plansight_drain_now() -> i64 {
    let (captures, _dropped, _foreign) = ring::drain();
    if captures.is_empty() {
        return 0;
    }
    let rows = aggregate::aggregate_captures(captures, GUC_SLO_THRESHOLD_MS.get());
    if rows.is_empty() {
        return 0;
    }
    Spi::connect_mut(|client| persist_rows(client, &rows)).unwrap_or(0)
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use pgrx::prelude::*;

    const SAMPLE_LOG: &str = "2025-06-25 00:03:51.601 UTC [1] LOG:  duration: 10.5 ms  plan:\n\
         Query Text: SELECT * FROM orders WHERE id = 1\n\
         Seq Scan on orders  (cost=0.00..1.10 rows=10 width=4)\n\
         2025-06-25 00:03:52.601 UTC [1] LOG:  duration: 20.5 ms  plan:\n\
         Query Text: SELECT * FROM orders WHERE id = 2\n\
         Seq Scan on orders  (cost=0.00..1.10 rows=10 width=4)\n";

    #[pg_test]
    fn failed_store_takes_the_parse_marker_back() {
        use crate::bgworker::{load_offset, mark_attempt, unmarked, StoredOffset};
        let marked = StoredOffset {
            byte_offset: 100,
            attempt_end: Some(800),
            attempt_entry_end: Some(200),
        };
        Spi::connect_mut(|client| {
            for position in [marked, unmarked(100)] {
                mark_attempt(client, "/marker-test.log", position).unwrap();
                let stored = load_offset(client, "/marker-test.log", true).unwrap();
                assert_eq!(stored, position);
            }
        });
    }

    #[pg_test]
    fn ingest_then_query_summary() {
        // Two executions of the same normalized query => one group, calls = 2.
        let written = crate::plansight_ingest(SAMPLE_LOG);
        assert_eq!(written, 1, "two literals normalize to one group");

        let calls = Spi::get_one::<i64>("SELECT calls FROM plansight.statements")
            .expect("query failed")
            .expect("a row");
        assert_eq!(calls, 2);

        let total = Spi::get_one::<f64>("SELECT total_time_ms FROM plansight.statements")
            .expect("query failed")
            .expect("a row");
        assert!(
            (total - 31.0).abs() < 1e-6,
            "10.5 + 20.5 = 31.0, got {total}"
        );

        let max = Spi::get_one::<f64>("SELECT max_time_ms FROM plansight.statements_summary")
            .expect("query failed")
            .expect("a row");
        assert!((max - 20.5).abs() < 1e-6);
    }

    #[pg_test]
    fn ingest_is_cumulative_across_calls() {
        crate::plansight_ingest(SAMPLE_LOG);
        crate::plansight_ingest(SAMPLE_LOG);

        let calls = Spi::get_one::<i64>("SELECT calls FROM plansight.statements")
            .expect("query failed")
            .expect("a row");
        assert_eq!(calls, 4, "two ingests of two executions each");
    }

    #[pg_test]
    fn reset_clears_statistics() {
        // Isolate: shared instance, and the assertion counts all rows.
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();
        crate::plansight_ingest(SAMPLE_LOG);
        crate::plansight_reset();
        let count = Spi::get_one::<i64>("SELECT count(*) FROM plansight.statements")
            .expect("query failed")
            .expect("a row");
        assert_eq!(count, 0);
    }

    #[pg_test]
    fn empty_input_writes_nothing() {
        assert_eq!(crate::plansight_ingest(""), 0);
    }

    #[pg_test]
    fn check_returns_rows_without_panicking() {
        // The doctor must always yield at least one row and never error.
        let n = Spi::get_one::<i64>("SELECT count(*) FROM plansight_check()")
            .expect("query failed")
            .expect("a row");
        assert!(n >= 1, "plansight_check() should report at least one row");
        // Severities are from the documented set.
        let bad = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight_check() \
             WHERE severity NOT IN ('error','warning','info','ok')",
        )
        .expect("query failed")
        .expect("a row");
        assert_eq!(bad, 0, "unexpected severity value");
        let uncoded = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight_check() WHERE code IS NULL OR code = ''",
        )
        .expect("query failed")
        .expect("a row");
        assert_eq!(uncoded, 0, "every finding needs a stable code");
    }

    #[pg_test]
    fn capture_stats_overhead_columns_and_reset() {
        // The overhead columns exist and reset_stats is callable.
        let calls = Spi::get_one::<i64>("SELECT overhead_calls FROM plansight_capture_stats()")
            .expect("query failed")
            .expect("a row");
        assert!(calls >= 0);
        crate::plansight_reset_stats();
        let after = Spi::get_one::<i64>("SELECT overhead_calls FROM plansight_capture_stats()")
            .expect("query failed")
            .expect("a row");
        // After a reset the counter is at most the handful of captures the read
        // itself may incur (0 when hooks aren't active in the test instance).
        assert!(after <= calls + 1);
    }

    /// Regression test for the executor error path.
    ///
    /// A Rust frame on that path cannot carry a PostgreSQL error intact:
    /// `#[pg_guard]` re-raises from a `CopyErrorData` snapshot, which drops
    /// `constraint_name`, `table_name`, `schema_name` and `cursorpos`. When
    /// ExecutorRun/ExecutorFinish were hooked from Rust, merely preloading this
    /// library stripped those fields from *every* error in the cluster —
    /// silently breaking every driver that dispatches on constraint name
    /// (Rails `RecordNotUnique#constraint`, SQLAlchemy, sqlx, node-pg).
    ///
    /// `GET STACKED DIAGNOSTICS` reads the fields straight out of `ErrorData`,
    /// so this fails if the hooks ever move back into Rust.
    #[pg_test]
    fn executor_errors_keep_their_structured_fields() {
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        Spi::run("CREATE TABLE errfields(i int PRIMARY KEY)").unwrap();
        Spi::run("INSERT INTO errfields VALUES (1)").unwrap();

        let diagnostics = Spi::get_one::<String>(
            "DO $$
             DECLARE
                 c text; t text; s text;
             BEGIN
                 INSERT INTO errfields VALUES (1);
             EXCEPTION WHEN unique_violation THEN
                 GET STACKED DIAGNOSTICS
                     c = CONSTRAINT_NAME,
                     t = TABLE_NAME,
                     s = SCHEMA_NAME;
                 CREATE TEMP TABLE errfields_diag AS
                     SELECT c AS constraint_name, t AS table_name, s AS schema_name;
             END $$;
             SELECT coalesce(constraint_name, '<null>') || '|' ||
                    coalesce(table_name, '<null>')      || '|' ||
                    coalesce(schema_name, '<null>')
             FROM errfields_diag",
        )
        .expect("diagnostics query failed")
        .expect("a row");

        assert_eq!(
            diagnostics, "errfields_pkey|errfields|public",
            "executor error lost structured fields: got {diagnostics:?}. \
             ExecutorRun/ExecutorFinish must stay in nesting.c — a Rust frame \
             on the error path re-raises from a CopyErrorData snapshot."
        );
    }

    #[pg_test]
    fn rich_analysis_is_persisted() {
        // Isolate: #[pg_test]s share one instance, and this reads
        // plansight.statements unscoped, so rows left by an earlier test would
        // decide the assertion below.
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();
        crate::plansight_ingest(SAMPLE_LOG);
        // The representative plan text and the analyzer outputs are stored.
        let has_plan = Spi::get_one::<bool>(
            "SELECT bool_or(representative_plan LIKE '%Seq Scan%') FROM plansight.statements",
        )
        .expect("query failed")
        .expect("a row");
        assert!(has_plan, "representative plan text should be stored");

        let analysis_present = Spi::get_one::<bool>(
            "SELECT plan_analysis IS NOT NULL AND complexity IS NOT NULL \
             FROM plansight.statements",
        )
        .expect("query failed")
        .expect("a row");
        assert!(
            analysis_present,
            "complexity + plan_analysis should be populated"
        );
    }

    #[pg_test]
    fn histogram_is_populated_and_additive() {
        crate::plansight_ingest(SAMPLE_LOG);
        let buckets = Spi::get_one::<i64>("SELECT count(*) FROM plansight.query_histogram")
            .expect("query failed")
            .expect("a row");
        assert!(buckets >= 1, "at least one hour bucket expected");

        // sum(bigint) is numeric in PostgreSQL, so cast back to bigint for i64.
        let total_calls = Spi::get_one::<i64>(
            "SELECT coalesce(sum(calls),0)::bigint FROM plansight.query_histogram",
        )
        .expect("query failed")
        .expect("a row");
        assert_eq!(total_calls, 2, "histogram calls match the 2 executions");

        // Re-ingest: histogram folds additively, not a new row per ingest.
        crate::plansight_ingest(SAMPLE_LOG);
        let total_calls2 = Spi::get_one::<i64>(
            "SELECT coalesce(sum(calls),0)::bigint FROM plansight.query_histogram",
        )
        .expect("query failed")
        .expect("a row");
        assert_eq!(total_calls2, 4);
    }

    #[pg_test]
    fn format_function_pretty_prints() {
        let formatted = crate::plansight_format("select a,b from t where x=1");
        // sqlparser uppercases keywords when pretty-printing.
        assert!(
            formatted.contains("SELECT") && formatted.contains("FROM"),
            "expected pretty-printed SQL, got: {formatted}"
        );
    }

    #[pg_test]
    fn check_ignores_auto_explain_settings_without_the_library() {
        Spi::run("SET LOCAL plansight.capture_mode = 'hook'").unwrap();
        Spi::run("SET LOCAL plansight.sample_rate = 0.5").unwrap();
        // A placeholder, as left by a line in postgresql.conf.
        Spi::run("SET LOCAL auto_explain.log_min_duration = 0").unwrap();
        let codes = Spi::get_one::<String>(
            "SELECT string_agg(code, ',') FROM plansight_check() WHERE category = 'hook'",
        )
        .unwrap()
        .unwrap();
        assert!(!codes.contains("auto_explain"), "not loaded, got {codes}");
        assert!(codes.contains("hook.sampled"), "got {codes}");
    }

    /// A cancel during capture must reach the user's statement.
    #[pg_test(error = "canceling statement due to user request")]
    fn cancel_during_capture_is_not_swallowed() {
        for setting in [
            "capture_mode = 'hook'",
            "sample_rate = 1.0",
            "min_duration_ms = 0",
            "synchronous = off",
            "track_nested = on",
        ] {
            Spi::run(&format!("SET LOCAL plansight.{setting}")).unwrap();
        }
        // Set the flags that the signal handler sets, right before the CLOSE
        // that runs ExecutorEnd and with it the capture.
        Spi::run("DECLARE cancel_probe CURSOR FOR SELECT count(*) FROM pg_class").unwrap();
        Spi::run("FETCH ALL FROM cancel_probe").unwrap();
        unsafe {
            pg_sys::QueryCancelPending = 1;
            pg_sys::InterruptPending = 1;
        }
        Spi::run("CLOSE cancel_probe").unwrap();
        Spi::run("SELECT 1").unwrap();
    }

    #[pg_test]
    fn retention_removes_the_oldest_statements_and_buckets() {
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();
        // q1 is the most recently seen. Each has one bucket per day of its age.
        Spi::run(
            "INSERT INTO plansight.statements \
                 (fingerprint, normalized_query, representative_sql, representative_plan, \
                  min_time_ms, max_time_ms, database, last_seen) \
             SELECT 'q' || i, '', '', '', 1, 1, 'db', now() - make_interval(days => i) \
             FROM generate_series(1, 5) i; \
             INSERT INTO plansight.query_histogram \
             SELECT fingerprint, last_seen, 1, 1, 1, 1, database FROM plansight.statements",
        )
        .unwrap();
        let retain = |max, days| {
            Spi::connect_mut(|client| crate::enforce_retention(client, max, days)).unwrap()
        };
        let kept = |table: &str| {
            Spi::get_one::<String>(&format!(
                "SELECT string_agg(fingerprint, ',' ORDER BY fingerprint) FROM plansight.{table}"
            ))
            .unwrap()
            .unwrap_or_default()
        };

        assert_eq!(retain(0, 0), (0, 0), "0 means no limit");
        assert_eq!(retain(5, 90), (0, 0), "nothing is over the limits");
        assert_eq!(retain(3, 0), (2, 0));
        assert_eq!(kept("statements"), "q1,q2,q3");
        assert_eq!(kept("query_histogram"), "q1,q2,q3", "removed by cascade");
        assert_eq!(retain(0, 2), (0, 1), "a bucket at the cutoff is kept");
        assert_eq!(kept("query_histogram"), "q1,q2");
        assert_eq!(kept("statements"), "q1,q2,q3");
    }

    #[pg_test]
    fn full_ring_drops_are_counted_without_instrumenting() {
        use std::time::Instant;
        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        let _ = crate::ring::drain();
        let my_db = unsafe { pg_sys::MyDatabaseId };
        while !crate::ring::is_full() {
            crate::ring::push(1.0, 5.0, 1, my_db, b"select 1", b"", Instant::now());
        }
        let dropped = || crate::ring::stats().2;
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.synchronous = off").unwrap();
        Spi::run("SET plansight.track_nested = on").unwrap();

        // Below the duration gate: would never have been captured, so no drop.
        Spi::run("SET plansight.min_duration_ms = 60000").unwrap();
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        let before = dropped();
        Spi::run("SELECT count(*) FROM pg_class").unwrap();
        assert_eq!(dropped(), before);

        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        let before = dropped();
        Spi::run("SELECT count(*) FROM pg_class").unwrap();
        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        assert!(dropped() > before, "the skipped capture must be counted");

        let (captures, _, _) = crate::ring::drain();
        assert_eq!(captures.len(), crate::ring::capacity());
        assert!(!crate::ring::is_full(), "a drain makes room again");
        Spi::run("SET plansight.track_nested = off").unwrap();
    }

    #[pg_test]
    fn public_cannot_run_the_parser_functions() {
        for signature in ["plansight_format(text)", "plansight_fingerprint(text)"] {
            let allowed = Spi::get_one::<bool>(&format!(
                "SELECT has_function_privilege('pg_monitor', '{signature}', 'EXECUTE')"
            ))
            .unwrap();
            assert_eq!(allowed, Some(false), "{signature} must not be public");
        }
    }

    #[pg_test]
    fn pgss_view_is_an_extension_member() {
        Spi::run("CREATE EXTENSION IF NOT EXISTS pg_stat_statements").unwrap();
        assert!(crate::plansight_pgss_view());
        assert!(crate::plansight_pgss_view(), "second call must be a no-op");
        let member = Spi::get_one::<bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_depend \
             WHERE classid = 'pg_class'::regclass \
               AND objid = 'plansight.statements_with_pgss'::regclass AND deptype = 'e')",
        )
        .unwrap()
        .unwrap();
        assert!(member, "the pgss join view must belong to the extension");
    }

    #[pg_test]
    fn hook_mode_captures_in_process() {
        // capture_mode is superuser-settable, so we can enable hook capture for
        // just this session. synchronous=on makes the capture land immediately
        // (no waiting for the worker to drain the ring).
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        // Pin the sample rate: the default is < 1.0, so leaving it unset
        // makes any capture assertion below randomly flaky.
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        Spi::run("SET plansight.synchronous = on").unwrap();
        // The pgrx harness invokes each test as `SELECT "tests"."<fn>"()`, so the
        // probe below runs one level down (via SPI). Opt into nested capture so
        // the hook sees it; product default remains top-level-only.
        Spi::run("SET plansight.track_nested = on").unwrap();

        // A distinctive query that goes through the executor.
        let _ = Spi::get_one::<i64>(
            "SELECT count(*) FROM pg_class WHERE relname = 'hook_probe_marker'",
        )
        .unwrap();

        let captured = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight.statements \
             WHERE representative_sql LIKE '%hook_probe_marker%'",
        )
        .expect("query failed")
        .unwrap_or(0);

        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        Spi::run("SET plansight.track_nested = off").unwrap();
        assert!(captured >= 1, "hook mode should capture the executed query");
    }

    /// Parallel workers must not make their own capture decision.
    ///
    /// A worker that adds instrumentation the leader did not ask for looks up
    /// shared-memory entries the leader never allocated, and the user's query
    /// fails with "could not find key N in shm TOC". The probe runs nested, so
    /// with `track_nested = off` the leader never samples it, while a worker is
    /// always at nesting level 0: the two disagree on every run, not at random.
    #[pg_test]
    fn parallel_workers_do_not_instrument_on_their_own() {
        Spi::run("CREATE TABLE parallel_probe AS SELECT g AS id FROM generate_series(1, 20000) g")
            .unwrap();
        Spi::run("ANALYZE parallel_probe").unwrap();
        for setting in [
            "parallel_setup_cost = 0",
            "parallel_tuple_cost = 0",
            "min_parallel_table_scan_size = 0",
            "max_parallel_workers_per_gather = 2",
            "enable_mergejoin = off",
            "enable_nestloop = off",
            "plansight.min_duration_ms = 0",
            "plansight.sample_rate = 1.0",
            "plansight.track_nested = off",
            "plansight.capture_mode = 'hook'",
        ] {
            Spi::run(&format!("SET LOCAL {setting}")).unwrap();
        }
        const PROBE: &str =
            "SELECT count(*) FROM parallel_probe a JOIN parallel_probe b USING (id)";

        // No row limit on either statement: PostgreSQL runs a limited execution
        // (which is what `Spi::get_one` asks for) without parallel workers.
        let plan = Spi::connect(|client| {
            client
                .select(&format!("EXPLAIN (ANALYZE, COSTS OFF) {PROBE}"), None, &[])
                .unwrap()
                .filter_map(|row| row.get::<String>(1).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
        });
        assert!(
            plan.contains("Hash")
                && plan.contains("Workers Launched: ")
                && !plan.contains("Workers Launched: 0"),
            "the probe must be a hash join that gets parallel workers, got:\n{plan}"
        );
        for _ in 0..5 {
            let count = Spi::connect(|client| {
                client
                    .select(PROBE, None, &[])
                    .expect("parallel query failed")
                    .first()
                    .get::<i64>(1)
                    .unwrap()
            });
            assert_eq!(count, Some(20000));
        }
    }

    #[pg_test]
    fn metrics_views_report_cumulative_buckets() {
        crate::plansight_ingest(SAMPLE_LOG);
        let one = |sql: &str| {
            Spi::get_one::<i64>(sql)
                .expect("query failed")
                .expect("a row")
        };
        let calls = one("SELECT sum(calls)::bigint FROM plansight.metrics");
        assert_eq!(calls, 2);
        // 10.5 ms and 20.5 ms are both within the 100 ms bound and above 10 ms.
        assert_eq!(
            one(
                "SELECT sum(count)::bigint FROM plansight.metrics_latency_buckets WHERE le = 0.001"
            ),
            0
        );
        assert_eq!(
            one("SELECT sum(count)::bigint FROM plansight.metrics_latency_buckets WHERE le = 0.01"),
            0
        );
        assert_eq!(
            one("SELECT sum(count)::bigint FROM plansight.metrics_latency_buckets WHERE le = 0.1"),
            2
        );
        assert_eq!(
            one(
                "SELECT sum(count)::bigint FROM plansight.metrics_latency_buckets \
                 WHERE le = 'Infinity'"
            ),
            calls,
            "the +Inf bucket must equal the call count"
        );
        assert_eq!(
            one("SELECT array_length(plansight.latency_bucket_bounds(), 1)::bigint"),
            pg_plansight_core::LATENCY_BUCKET_BOUNDS_SECONDS.len() as i64,
        );
    }

    #[pg_test]
    fn metrics_recent_reports_the_window_and_reset_clears_it() {
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        Spi::run("SET plansight.synchronous = on").unwrap();
        Spi::run("SET plansight.track_nested = on").unwrap();
        let _ = Spi::get_one::<i64>(
            "SELECT count(*) FROM pg_class WHERE relname = 'window_probe_marker'",
        )
        .unwrap();
        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        Spi::run("SET plansight.track_nested = off").unwrap();

        let recent = Spi::get_one::<i64>(
            "SELECT sum(r.calls)::bigint FROM plansight.metrics_recent r \
             JOIN plansight.statements s USING (database, fingerprint) \
             WHERE s.representative_sql LIKE '%window_probe_marker%'",
        )
        .expect("query failed")
        .unwrap_or(0);
        assert!(recent >= 1, "the window must hold the captured execution");
        // The exporter reads these as float8; numeric would fail to deserialize.
        let rate =
            Spi::get_one::<f64>("SELECT max(calls_per_second) FROM plansight.metrics_recent")
                .expect("calls_per_second must be double precision")
                .expect("a row");
        assert!(rate > 0.0);
        let first_seen =
            Spi::get_one::<f64>("SELECT max(first_seen_seconds) FROM plansight.metrics")
                .expect("first_seen_seconds must be double precision")
                .expect("a row");
        assert!(first_seen > 0.0);

        crate::plansight_reset();
        let left = Spi::get_one::<i64>("SELECT count(*) FROM plansight.metrics_window")
            .expect("query failed")
            .expect("a row");
        assert_eq!(left, 0, "reset must clear the window too");
    }

    #[pg_test]
    fn hook_captures_interleaved_cursors() {
        // Cursor portals pair ExecutorStart (DECLARE) with ExecutorEnd (CLOSE)
        // in arbitrary order. With LIFO bookkeeping, closing c1 before c2
        // consumed c2's entry, losing captures and misattributing
        // instrumentation ownership; the QueryDesc-keyed map pairs correctly.
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        // Pin the sample rate: the default is < 1.0, so leaving it unset
        // makes any capture assertion below randomly flaky.
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        Spi::run("SET plansight.synchronous = on").unwrap();
        Spi::run("SET plansight.track_nested = on").unwrap();
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();

        Spi::run(
            "DECLARE cursor_probe_one CURSOR WITH HOLD FOR \
             SELECT count(*) FROM pg_class WHERE relname = 'cursor_marker_one'",
        )
        .unwrap();
        Spi::run(
            "DECLARE cursor_probe_two CURSOR WITH HOLD FOR \
             SELECT count(*) FROM pg_class WHERE relname = 'cursor_marker_two'",
        )
        .unwrap();
        Spi::run("FETCH ALL FROM cursor_probe_one").unwrap();
        Spi::run("FETCH ALL FROM cursor_probe_two").unwrap();
        // Non-LIFO close order: c1 first.
        Spi::run("CLOSE cursor_probe_one").unwrap();
        Spi::run("CLOSE cursor_probe_two").unwrap();

        let captured = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight.statements \
             WHERE representative_sql LIKE '%cursor_marker_%'",
        )
        .expect("query failed")
        .unwrap_or(0);

        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        Spi::run("SET plansight.track_nested = off").unwrap();
        assert!(
            captured >= 2,
            "both cursor queries must be captured despite non-LIFO close order, got {captured}"
        );
    }

    #[pg_test]
    fn hook_sample_rate_zero_captures_nothing() {
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        Spi::run("SET plansight.synchronous = on").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        Spi::run("SET plansight.sample_rate = 0.0").unwrap();

        let _ =
            Spi::get_one::<i64>("SELECT count(*) FROM pg_class WHERE relname = 'unsampled_marker'")
                .unwrap();

        let captured = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight.statements \
             WHERE representative_sql LIKE '%unsampled_marker%'",
        )
        .expect("query failed")
        .unwrap_or(0);

        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        assert_eq!(captured, 0, "sample_rate=0 must capture nothing");
    }

    #[pg_test]
    fn capture_stats_reports_config() {
        // The shared ring is initialized at preload, so the stats function works.
        let mode = Spi::get_one::<String>("SELECT capture_mode FROM plansight_capture_stats()")
            .expect("query failed");
        assert!(mode.is_some(), "capture_stats should return a row");
        let cap = Spi::get_one::<i64>("SELECT ring_capacity FROM plansight_capture_stats()")
            .expect("query failed")
            .unwrap_or(0);
        assert!(cap > 0, "ring_capacity should be positive");
    }

    #[pg_test]
    fn track_io_produces_memory_spill_finding() {
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        // Pin the sample rate: the default is < 1.0, so leaving it unset
        // makes any capture assertion below randomly flaky.
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.synchronous = on").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        Spi::run("SET plansight.track_io = on").unwrap();
        // Probe runs nested under the harness's `SELECT "tests"."<fn>"()`.
        Spi::run("SET plansight.track_nested = on").unwrap();
        Spi::run("SET work_mem = '64kB'").unwrap();
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();

        // A sort over 200k rows with tiny work_mem spills to temp files.
        let _ = Spi::get_one::<i64>(
            "SELECT count(*) FROM (SELECT g FROM generate_series(1, 200000) g ORDER BY g) z",
        )
        .unwrap();

        let spills = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight.statements, \
             LATERAL jsonb_array_elements(plan_analysis->'reports') r, \
             LATERAL jsonb_array_elements(r->'findings') f \
             WHERE f->>'finding_type' = 'MemorySpill'",
        )
        .expect("query failed")
        .unwrap_or(0);

        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        Spi::run("SET plansight.track_nested = off").unwrap();
        assert!(
            spills >= 1,
            "track_io should yield a MemorySpill finding for a spilling sort"
        );
    }

    #[pg_test]
    fn async_ring_capture_drains_into_statements() {
        // Default async path: hook pushes to the shared ring; drive the drain
        // the worker would normally do on its timer.
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        // Pin the sample rate: the default is < 1.0, so leaving it unset
        // makes any capture assertion below randomly flaky.
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.synchronous = off").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        // Probe runs nested under the harness's `SELECT "tests"."<fn>"()`.
        Spi::run("SET plansight.track_nested = on").unwrap();
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();

        let _ =
            Spi::get_one::<i64>("SELECT count(*) FROM pg_class WHERE relname = 'ring_e2e_marker'")
                .unwrap();

        let persisted = super::plansight_drain_now();
        let captured = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight.statements \
             WHERE representative_sql LIKE '%ring_e2e_marker%'",
        )
        .expect("query failed")
        .unwrap_or(0);

        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        Spi::run("SET plansight.track_nested = off").unwrap();
        assert!(persisted >= 1, "drain should persist at least one group");
        assert!(
            captured >= 1,
            "the async-captured query should be in statements"
        );
    }

    #[pg_test]
    fn m5_drain_persists_only_current_database() {
        // M5: the capture ring is process-global, so backends in different
        // databases share it; `drain()` must return only records stamped with
        // the draining backend's `MyDatabaseId`, so one database's SQL/plan
        // text is never persisted into another database's plansight.statements.
        use std::time::Instant;

        // No automatic capture during this test, and clear any records a prior
        // test left in the shared ring (same-database residue drains out here).
        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        let _ = crate::ring::drain();

        let my_db = unsafe { pg_sys::MyDatabaseId };
        // One record captured in THIS database, and one "captured" in another
        // database. `Oid::INVALID` stands in for the foreign database oid: it is
        // never a real database's oid and, crucially, is != `my_db`.
        crate::ring::push(
            1.0,
            5.0,
            101,
            my_db,
            b"select /*mine*/ 1",
            b"Seq Scan",
            Instant::now(),
        );
        crate::ring::push(
            1.0,
            5.0,
            202,
            pg_sys::Oid::INVALID,
            b"select /*foreign*/ 2",
            b"Index Scan",
            Instant::now(),
        );

        let (captures, _dropped, foreign) = crate::ring::drain();
        assert_eq!(
            captures.len(),
            1,
            "only the current-database record should be drained"
        );
        assert_eq!(
            captures[0].query_id, 101,
            "and it must be the current-database record, not the foreign one"
        );
        assert!(
            Spi::get_one::<i64>("SELECT foreign_total FROM plansight_capture_stats()")
                .unwrap()
                .unwrap()
                >= 1
        );
        let reported = Spi::get_one::<bool>(
            "SELECT EXISTS (SELECT 1 FROM plansight_check() WHERE code = 'ring.foreign_captures')",
        )
        .unwrap();
        assert_eq!(reported, Some(true));
        assert_eq!(
            foreign, 1,
            "the other-database record must be counted as foreign and dropped"
        );
    }

    #[pg_test]
    fn explain_only_not_captured() {
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        // Pin the sample rate: the default is < 1.0, so leaving it unset
        // makes any capture assertion below randomly flaky.
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.synchronous = on").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();

        Spi::run("EXPLAIN SELECT count(*) FROM pg_class WHERE relname = 'exonly_marker'").unwrap();

        let n = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight.statements \
             WHERE representative_sql LIKE '%exonly_marker%'",
        )
        .expect("query failed")
        .unwrap_or(0);

        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        assert_eq!(n, 0, "a bare EXPLAIN (no ANALYZE) must not be captured");
    }

    #[pg_test]
    fn nested_query_not_captured_by_default() {
        Spi::run(
            "CREATE OR REPLACE FUNCTION nest_fn() RETURNS void LANGUAGE plpgsql AS $$ \
             BEGIN PERFORM count(*) FROM pg_class WHERE relname = 'nested_inner_marker'; END $$",
        )
        .unwrap();
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        // Pin the sample rate: the default is < 1.0, so leaving it unset
        // makes any capture assertion below randomly flaky.
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.synchronous = on").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();

        let _ = Spi::run("SELECT nest_fn()");

        let inner = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight.statements \
             WHERE representative_sql LIKE '%nested_inner_marker%'",
        )
        .expect("query failed")
        .unwrap_or(0);

        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        assert_eq!(
            inner, 0,
            "a nested function query must not be captured by default"
        );
    }

    #[pg_test]
    fn queryid_captured() {
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        // Pin the sample rate: the default is < 1.0, so leaving it unset
        // makes any capture assertion below randomly flaky.
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.synchronous = on").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        // Probe runs nested under the harness's `SELECT "tests"."<fn>"()`.
        Spi::run("SET plansight.track_nested = on").unwrap();
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();

        let _ = Spi::get_one::<i64>("SELECT count(*) FROM pg_class WHERE relname = 'qid_marker'")
            .unwrap();

        let has_qid = Spi::get_one::<bool>(
            "SELECT bool_or(query_id IS NOT NULL) FROM plansight.statements \
             WHERE representative_sql LIKE '%qid_marker%'",
        )
        .ok()
        .flatten()
        .unwrap_or(false);

        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        Spi::run("SET plansight.track_nested = off").unwrap();

        // PG14+ get queryId via EnableQueryId() (called at preload). PG12/13 have
        // no in-core queryId computation at all, so capture legitimately records
        // none — assert the fallback rather than failing the version.
        #[cfg(not(any(feature = "pg12", feature = "pg13")))]
        assert!(
            has_qid,
            "queryId should be captured on PG14+ (EnableQueryId)"
        );
        #[cfg(any(feature = "pg12", feature = "pg13"))]
        assert!(
            !has_qid,
            "PG12/13 have no in-core queryId computation, so none should be captured"
        );
    }

    #[pg_test]
    fn min_duration_gates_fast_queries() {
        Spi::run("SET plansight.capture_mode = 'hook'").unwrap();
        // Pin the sample rate: the default is < 1.0, so leaving it unset
        // makes any capture assertion below randomly flaky.
        Spi::run("SET plansight.sample_rate = 1.0").unwrap();
        Spi::run("SET plansight.synchronous = on").unwrap();
        // 10s threshold — a trivial query is far below it.
        Spi::run("SET plansight.min_duration_ms = 10000").unwrap();
        Spi::run("TRUNCATE plansight.statements CASCADE").unwrap();

        let _ = Spi::get_one::<i64>("SELECT count(*) FROM pg_class WHERE relname = 'fast_marker'")
            .unwrap();

        let n = Spi::get_one::<i64>(
            "SELECT count(*) FROM plansight.statements \
             WHERE representative_sql LIKE '%fast_marker%'",
        )
        .expect("query failed")
        .unwrap_or(0);

        Spi::run("SET plansight.capture_mode = 'off'").unwrap();
        Spi::run("SET plansight.min_duration_ms = 0").unwrap();
        assert_eq!(
            n, 0,
            "a fast query below min_duration_ms must not be captured"
        );
    }

    #[pg_test]
    fn summary_exposes_cv_and_stddev() {
        // calls=2, total=31.0, sum_sq=530.5; mean=15.5,
        // var = 530.5/2 - 15.5^2 = 265.25 - 240.25 = 25.0, stddev=5.0.
        crate::plansight_ingest(SAMPLE_LOG);
        let stddev = Spi::get_one::<f64>("SELECT stddev_time_ms FROM plansight.statements_summary")
            .expect("query failed")
            .expect("a row");
        assert!((stddev - 5.0).abs() < 1e-6, "stddev = 5.0, got {stddev}");
        let cv = Spi::get_one::<f64>("SELECT cv FROM plansight.statements_summary")
            .expect("query failed")
            .expect("a row");
        assert!((cv - 5.0 / 15.5).abs() < 1e-6, "cv = stddev/mean, got {cv}");
    }

    #[pg_test]
    fn slo_breaches_counted_and_surfaced() {
        Spi::run("SET plansight.slo_threshold_ms = 15").unwrap();
        // durations 10.5, 20.5 → 1 breach (>15).
        crate::plansight_ingest(SAMPLE_LOG);
        let breaches = Spi::get_one::<i64>("SELECT slo_breaches FROM plansight.statements")
            .expect("query failed")
            .expect("a row");
        assert_eq!(breaches, 1);
        let pct = Spi::get_one::<f64>("SELECT slo_breach_pct FROM plansight.statements_summary")
            .expect("query failed")
            .expect("a row");
        assert!((pct - 0.5).abs() < 1e-6, "1 of 2 calls breached");
        Spi::run("SET plansight.slo_threshold_ms = 0").unwrap();
    }

    #[pg_test]
    fn slo_breaches_additive_across_ingests() {
        Spi::run("SET plansight.slo_threshold_ms = 15").unwrap();
        crate::plansight_ingest(SAMPLE_LOG);
        crate::plansight_ingest(SAMPLE_LOG);
        let breaches = Spi::get_one::<i64>("SELECT slo_breaches FROM plansight.statements")
            .expect("query failed")
            .expect("a row");
        assert_eq!(breaches, 2, "1 breach per ingest, summed");
        Spi::run("SET plansight.slo_threshold_ms = 0").unwrap();
    }

    #[pg_test]
    fn slo_threshold_zero_counts_no_breaches() {
        Spi::run("SET plansight.slo_threshold_ms = 0").unwrap();
        crate::plansight_ingest(SAMPLE_LOG);
        let breaches = Spi::get_one::<i64>("SELECT slo_breaches FROM plansight.statements")
            .expect("query failed")
            .expect("a row");
        assert_eq!(breaches, 0, "disabled SLO never counts");
    }
}

/// Required by `cargo pgrx test`.
#[cfg(test)]
pub mod pg_test {
    pub fn setup(_options: Vec<&str>) {}

    #[must_use]
    pub fn postgresql_conf_options() -> Vec<&'static str> {
        // Load the library at startup so the test server exercises _PG_init and
        // the background-worker registration path. The worker idles because
        // plansight.log_path is unset, so it does not interfere with tests.
        vec!["shared_preload_libraries = 'pg_plansight'"]
    }
}
