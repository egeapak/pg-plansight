//! Phase 2a: automatic capture via a background worker that incrementally tails
//! the auto_explain log file and feeds the (validated) Phase 1 pipeline.
//!
//! The worker reads only newly-appended bytes each tick, advancing a durable
//! byte offset so restarts never double-count. To avoid splitting a log entry
//! across two reads it only consumes up to the start of the *last* log line in
//! the new content (the trailing, possibly-incomplete entry is deferred to the
//! next tick).
//!
//! A crash of this process restarts the whole server, so the worker must never
//! crash twice on the same input. Before it parses a chunk it commits a marker
//! with the chunk's position. A worker that starts and finds a marker knows that
//! the previous one died there: it re-reads that chunk one entry at a time, and
//! an entry that brings the server down again is skipped (see [`resume`]).

use crate::aggregate::aggregate_captures;
use crate::{
    capture_mode, ring, CaptureMode, GUC_DATABASE, GUC_FLUSH_INTERVAL,
    GUC_HISTOGRAM_RETENTION_DAYS, GUC_LOG_PATH, GUC_MAX_STATEMENTS,
};
use pg_plansight_core::ml::{
    DriftConfig, DriftModel, FeatureVector, SERIALIZED_LEN as DRIFT_MODEL_SERIALIZED_LEN,
};
use pgrx::bgworkers::{BackgroundWorker, BackgroundWorkerBuilder, SignalWakeFlags};
use pgrx::pg_sys::panic::CaughtError;
use pgrx::pg_sys::pg_try::PgTryBuilder;
use pgrx::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};

/// Never hold more than this many bytes of the log in memory, to bound the
/// worker's transient memory: a failed Rust allocation aborts the process, which
/// restarts the server. A larger backlog is read as a series of windows.
const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;

/// First window tried when reading one entry at a time.
const SINGLE_ENTRY_READ_BYTES: u64 = 256 * 1024;

/// Longest time one tick spends on a log backlog before it returns to draining
/// the capture ring.
const MAX_TAIL_TIME: Duration = Duration::from_secs(10);

/// How often the worker applies the retention settings.
const RETENTION_INTERVAL: Duration = Duration::from_secs(60);

/// Maximum number of per-query [`DriftModel`]s cached in worker-local memory
/// (~5.5 MB max at 1,344 bytes/model). Evicted models reload cleanly from
/// `plansight.query_drift.model_blob` on next observation.
pub(crate) const MAX_DRIFT_CACHE: usize = 4096;

/// Register the worker. Only valid from `_PG_init` during
/// `shared_preload_libraries` processing.
pub(crate) fn register() {
    BackgroundWorkerBuilder::new("pg_plansight flusher")
        .set_function("plansight_bgworker_main")
        .set_library("pg_plansight")
        .enable_spi_access()
        .set_restart_time(Some(Duration::from_secs(10)))
        .load();
}

#[pg_guard]
#[no_mangle]
pub extern "C-unwind" fn plansight_bgworker_main(_arg: pg_sys::Datum) {
    crate::hook::disable_in_this_process();
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGHUP | SignalWakeFlags::SIGTERM);

    let db = GUC_DATABASE
        .get()
        .and_then(|c| c.to_str().ok().map(str::to_owned))
        .unwrap_or_else(|| "postgres".to_string());
    // Log the target *before* connecting: a database that does not exist makes
    // connect_worker_to_spi raise FATAL, and with a restart time set the
    // postmaster respawns the worker forever. Without this line the only
    // symptom is an unexplained FATAL every restart interval.
    log!("pg_plansight background worker connecting to database={db} (plansight.database)");
    BackgroundWorker::connect_worker_to_spi(Some(&db), None);

    log!("pg_plansight background worker started (database={db})");

    let mut drain = DrainState {
        // The counter is cumulative in shared memory; only report drops from now on.
        last_dropped: ring::stats().2,
        waiting_for_extension: false,
    };
    let mut tail = TailState::default();
    let mut last_retention: Option<Instant> = None;
    ring::set_early_wake(true);

    while BackgroundWorker::wait_latch(Some(Duration::from_secs(
        GUC_FLUSH_INTERVAL.get().max(1) as u64
    ))) {
        // Apply a pending SIGHUP config reload so GUC changes (e.g. switching
        // capture_mode or log_path at runtime) actually reach this worker; GUC
        // values are only refreshed by ProcessConfigFile.
        if BackgroundWorker::sighup_received() {
            unsafe { pg_sys::ProcessConfigFile(pg_sys::GucContext::PGC_SIGHUP) };
        }

        let log_path = (capture_mode() == CaptureMode::Log)
            .then(|| GUC_LOG_PATH.get())
            .flatten()
            .and_then(|c| c.to_str().ok().map(str::to_owned))
            .filter(|path| !path.is_empty());

        // Not tied to what this worker stored: sessions also write on their own
        // (plansight.synchronous, plansight_ingest()).
        let retention_due = (GUC_MAX_STATEMENTS.get() > 0
            || GUC_HISTOGRAM_RETENTION_DAYS.get() > 0)
            && last_retention.is_none_or(|at| at.elapsed() >= RETENTION_INTERVAL);

        // Without the tables there is nowhere to persist to. Leave the captures
        // in the ring: they are stored once the extension is created.
        let mut has_attempt_columns = false;
        let has_input = log_path.is_some() || ring::stats().0 > 0;
        if has_input || retention_due {
            if has_input {
                // Off until the tables are known to be there.
                ring::set_early_wake(false);
            }
            let Ok(schema) = guarded_transaction("schema check", installed_schema) else {
                continue;
            };
            if !schema.has_tables {
                if has_input && !drain.waiting_for_extension {
                    warning!(
                        "pg_plansight: the extension is not installed in database {db}; \
                         nothing is stored until CREATE EXTENSION pg_plansight runs there"
                    );
                }
                drain.waiting_for_extension |= has_input;
                continue;
            }
            drain.waiting_for_extension = false;
            ring::set_early_wake(true);
            has_attempt_columns = schema.has_attempt_columns;
        }

        // Always drain the in-process capture ring. A backend can enable hook
        // capture for just its session (capture_mode is Suset), filling the ring
        // even when the worker's own capture_mode is still off — so draining must
        // not be gated on the worker's view of capture_mode.
        drain_hook_ring(&mut drain);

        // Beyond that, only log mode has worker-side work (tailing the file).
        if let Some(path) = log_path {
            if tail_log(&path, &mut tail, has_attempt_columns) == Tail::Shutdown {
                break;
            }
        }

        if retention_due {
            last_retention = Some(Instant::now());
            apply_retention();
        }
    }

    log!("pg_plansight background worker exiting");
    // The postmaster never restarts a worker that exits with 0, so capture would
    // stop until the next server start after a pg_terminate_backend().
    unsafe { pg_sys::proc_exit(1) };
}

fn apply_retention() {
    let max_statements = GUC_MAX_STATEMENTS.get();
    let days = GUC_HISTOGRAM_RETENTION_DAYS.get();
    let (mut statements, mut buckets) = (0, 0);
    // A first run can have a lot to remove, so commit after each batch.
    while !BackgroundWorker::sigterm_received() {
        let Ok((batch, old)) = guarded_transaction("removing old statistics", |client| {
            crate::enforce_retention(client, max_statements, days)
        }) else {
            break;
        };
        statements += batch;
        buckets += old;
        if batch < crate::RETENTION_BATCH {
            break;
        }
    }
    if statements > 0 {
        log!(
            "pg_plansight: removed {statements} least recently seen statement(s) \
             (plansight.max_statements = {max_statements})"
        );
    }
    if buckets > 0 {
        log!(
            "pg_plansight: removed {buckets} histogram row(s) older than {days} day(s) \
             (plansight.histogram_retention_days)"
        );
    }
}

/// What the ring drain remembers between ticks.
struct DrainState {
    /// Cumulative dropped count seen last tick, to log only the new drops.
    last_dropped: u64,
    /// The missing-extension warning was logged and still applies.
    waiting_for_extension: bool,
}

/// What the connected database offers. The module can be newer than the
/// installed SQL (`ALTER EXTENSION UPDATE` not run yet) or have no SQL at all.
struct InstalledSchema {
    has_tables: bool,
    /// `plansight.ingest_offset` has the `attempt_*` columns.
    has_attempt_columns: bool,
}

fn installed_schema(client: &mut spi::SpiClient<'_>) -> Result<InstalledSchema, spi::Error> {
    let row = client
        .select(
            "SELECT to_regclass('plansight.statements') IS NOT NULL, \
                    EXISTS (SELECT 1 FROM pg_attribute \
                            WHERE attrelid = to_regclass('plansight.ingest_offset') \
                              AND attname = 'attempt_entry_end' AND NOT attisdropped)",
            Some(1),
            &[],
        )?
        .first();
    Ok(InstalledSchema {
        has_tables: row.get::<bool>(1)?.unwrap_or(false),
        has_attempt_columns: row.get::<bool>(2)?.unwrap_or(false),
    })
}

/// Why a transaction failed, as far as the worker acts on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    /// The values being stored are the cause. The same input fails every time.
    BadInput,
    /// The installed SQL objects do not match this module.
    Schema,
    /// Anything else, for example a full disk or a lock timeout. The same input
    /// can work later.
    Other,
}

impl Failure {
    /// Classify by SQLSTATE class, which PostgreSQL packs into the low 12 bits.
    fn from_sqlstate(code: PgSqlErrorCode) -> Self {
        const CLASS_MASK: i32 = 0xFFF;
        let class = code as i32 & CLASS_MASK;
        let class_of = |code: PgSqlErrorCode| code as i32 & CLASS_MASK;
        if class == class_of(PgSqlErrorCode::ERRCODE_DATA_EXCEPTION)
            || class == class_of(PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED)
        {
            Failure::BadInput
        } else if class == class_of(PgSqlErrorCode::ERRCODE_SYNTAX_ERROR_OR_ACCESS_RULE_VIOLATION)
            || class == class_of(PgSqlErrorCode::ERRCODE_INVALID_SCHEMA_NAME)
        {
            Failure::Schema
        } else {
            Failure::Other
        }
    }
}

/// Run `body` in its own transaction. Any failure (a PostgreSQL ERROR, a panic,
/// or an `spi::Error`) rolls the transaction back, logs a warning and returns the
/// kind of failure. Without this an ERROR ends the worker process, and the postmaster
/// starts a new one that runs into the same error.
fn guarded_transaction<R>(
    what: &str,
    body: impl FnOnce(&mut spi::SpiClient<'_>) -> Result<R, spi::Error>,
) -> Result<R, Failure> {
    PgTryBuilder::new(AssertUnwindSafe(|| {
        Ok(BackgroundWorker::transaction(AssertUnwindSafe(|| {
            // Raise, so that a soft error rolls back like any other.
            Spi::connect_mut(body).unwrap_or_else(|e| error!("{e}"))
        })))
    }))
    .catch_others(|error| {
        // SAFETY: ends whatever transaction the failed body left open; it is a
        // no-op when none was started.
        unsafe {
            pg_sys::AbortCurrentTransaction();
            pg_sys::MemoryContextSwitchTo(pg_sys::TopMemoryContext);
        }
        let (CaughtError::PostgresError(report)
        | CaughtError::ErrorReport(report)
        | CaughtError::RustPanic {
            ereport: report, ..
        }) = &error;
        let failure = Failure::from_sqlstate(report.sql_error_code());
        let hint = if failure == Failure::Schema {
            " (if the module was upgraded, run ALTER EXTENSION pg_plansight UPDATE)"
        } else {
            ""
        };
        warning!("pg_plansight: {what} failed: {}{hint}", report.message());
        Err(failure)
    })
    .execute()
}

/// Drain the in-process capture ring (hook mode): aggregate off the hot path,
/// then persist in a transaction.
fn drain_hook_ring(state: &mut DrainState) {
    let (captures, dropped_total, foreign) = ring::drain();
    let new_drops = dropped_total.saturating_sub(state.last_dropped);
    state.last_dropped = dropped_total;
    if new_drops > 0 {
        warning!(
            "pg_plansight: capture ring full, dropped {new_drops} execution(s) \
             (lower plansight.flush_interval or sample_rate, or raise min_duration_ms)"
        );
    }
    if foreign > 0 {
        warning!(
            "pg_plansight: dropped {foreign} hook capture(s) from other databases: \
             hook mode stores one database per server; set plansight.database to \
             the database you want to capture, and create the extension there"
        );
    }
    if captures.is_empty() {
        return;
    }
    // Heavy parse/analysis happens here, outside the transaction and off the
    // query hot path. It runs over captured (possibly truncated/odd) plan text,
    // so isolate it: a panic in the parser/analyzers degrades to a dropped batch
    // and a warning, never a worker FATAL/restart.
    let rows =
        PgTryBuilder::new(|| aggregate_captures(captures, crate::GUC_SLO_THRESHOLD_MS.get()))
            .catch_others(|_| {
                warning!("pg_plansight: analysis failed on a captured batch; dropping it");
                Vec::new()
            })
            .execute();
    if rows.is_empty() {
        return;
    }
    let stored = match store_captures(&rows) {
        // One bad row must not cost the others: store each on its own.
        Err(Failure::BadInput) if rows.len() > 1 => rows
            .chunks(1)
            .filter_map(|row| {
                store_captures(row)
                    .inspect_err(|_| {
                        warning!(
                            "pg_plansight: dropped the captured statistics of query {}",
                            row[0].fingerprint
                        );
                    })
                    .ok()
            })
            .sum(),
        result => result.unwrap_or(0),
    };
    if stored > 0 {
        log!("pg_plansight: captured {stored} query group(s) via hook");
    }
}

fn store_captures(rows: &[crate::aggregate::StatRow]) -> Result<i64, Failure> {
    let start_gen = ring::drift_reset_gen();
    let (n, staged) = guarded_transaction("storing captured statistics", |client| {
        let mut staged = Vec::new();
        let n = crate::persist_rows_with_drift_cache(client, rows, true, &mut staged)?;
        Ok((n, staged))
    })?;
    commit_staged_drift(staged, start_gen);
    Ok(n)
}

// ---- Log tailing -----------------------------------------------------------

/// How a [`tail_log`] call ended.
#[derive(PartialEq, Eq)]
enum Tail {
    /// Caught up, out of time, or failed: try again next tick.
    Idle,
    /// SIGTERM arrived; the worker must exit.
    Shutdown,
}

/// What the worker remembers about the log it tails between ticks.
#[derive(Default)]
struct TailState {
    /// The file whose stored position was already checked for a crash marker.
    path: Option<String>,
    /// Read one entry at a time up to this file position, because the worker
    /// died or panicked on something before it. 0 when not needed.
    careful_until: u64,
}

/// The stored position of one log file (`plansight.ingest_offset`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StoredOffset {
    pub(crate) byte_offset: u64,
    /// Set while a parse is running: the end of the chunk being worked through.
    pub(crate) attempt_end: Option<u64>,
    /// Set as well when that parse covers a single entry: the end of the entry.
    pub(crate) attempt_entry_end: Option<u64>,
}

/// Where to continue after a worker start.
#[derive(Debug, PartialEq, Eq)]
struct Resume {
    offset: u64,
    careful_until: u64,
    /// An entry was skipped because the previous worker died on it.
    skipped: bool,
}

/// Decide where a new worker continues. A marker left in the table means that
/// the previous worker did not survive the parse. If it was reading a whole
/// chunk, read that chunk again one entry at a time; if it was reading a single
/// entry, that entry is the cause, so skip it and stay careful for the rest.
fn resume(stored: StoredOffset, file_size: u64) -> Resume {
    let clean = Resume {
        offset: stored.byte_offset,
        careful_until: 0,
        skipped: false,
    };
    match (stored.attempt_end, stored.attempt_entry_end) {
        // The file was rotated since: the marker describes the old content.
        (Some(end), _) if end > file_size => clean,
        (Some(end), Some(entry_end)) => Resume {
            offset: entry_end,
            careful_until: end,
            skipped: true,
        },
        (Some(end), None) => Resume {
            careful_until: end,
            ..clean
        },
        (None, _) => clean,
    }
}

/// Read and store everything new in the log, window by window.
fn tail_log(path: &str, state: &mut TailState, has_attempt_columns: bool) -> Tail {
    let started = Instant::now();
    let mut ingested = 0i64;
    let outcome = loop {
        if BackgroundWorker::sigterm_received() {
            break Tail::Shutdown;
        }
        if started.elapsed() >= MAX_TAIL_TIME {
            break Tail::Idle;
        }
        match tail_step(path, state, has_attempt_columns) {
            Some(n) => ingested += n,
            None => break Tail::Idle,
        }
    };
    if ingested > 0 {
        log!("pg_plansight: ingested {ingested} query group(s) from {path}");
    }
    outcome
}

/// Process one window. Returns the number of query groups written, or `None`
/// when there is nothing more to do in this tick.
fn tail_step(path: &str, state: &mut TailState, has_attempt_columns: bool) -> Option<i64> {
    let stored = guarded_transaction("reading the log position", |client| {
        load_offset(client, path, has_attempt_columns)
    })
    .ok()?;
    let mut offset = stored.byte_offset;
    if state.path.as_deref() != Some(path) {
        let size = match std::fs::metadata(path) {
            Ok(meta) => meta.len(),
            Err(e) => {
                warning!("pg_plansight: cannot read {path}: {e}");
                return None;
            }
        };
        let resumed = resume(stored, size);
        if resumed.skipped {
            warning!(
                "pg_plansight: skipping the log entry at bytes {offset}..{} of {path}: \
                 the worker stopped while it was parsing that entry",
                resumed.offset
            );
            guarded_transaction("storing the log position", |client| {
                store_offset(client, path, resumed.offset, has_attempt_columns)
            })
            .ok()?;
        } else if resumed.careful_until > 0 {
            warning!(
                "pg_plansight: the worker stopped while it was parsing {path}; reading \
                 bytes {offset}..{} again, one entry at a time",
                resumed.careful_until
            );
        }
        offset = resumed.offset;
        state.careful_until = resumed.careful_until;
        state.path = Some(path.to_owned());
    }

    let single = offset < state.careful_until;
    let window = match read_window(path, offset, single) {
        Ok(window) => window,
        Err(e) => {
            warning!("pg_plansight: cannot read {path}: {e}");
            return None;
        }
    };
    if window.start < offset {
        // Rotated: the careful range belonged to the old content.
        state.careful_until = 0;
    }
    let next = window.start + window.chunk.next as u64;
    if window.chunk.skipped {
        warning!(
            "pg_plansight: skipping {} bytes of {path} at offset {}: no complete log \
             entry in that range (an oversized entry, or lines without a leading \
             timestamp)",
            window.chunk.next,
            window.start
        );
    }
    let bytes = &window.bytes[window.chunk.parse.clone()];
    if bytes.is_empty() {
        if next == offset {
            return None;
        }
        guarded_transaction("storing the log position", |client| {
            store_offset(client, path, next, has_attempt_columns)
        })
        .ok()?;
        return Some(0);
    }

    if has_attempt_columns {
        let attempt = StoredOffset {
            byte_offset: window.start,
            attempt_end: Some(if single { state.careful_until } else { next }),
            attempt_entry_end: single.then_some(next),
        };
        guarded_transaction("marking the log position", |client| {
            mark_attempt(client, path, attempt)
        })
        .ok()?;
    }

    // Outside any transaction: this is pure computation, and it can be slow.
    let rows = PgTryBuilder::new(AssertUnwindSafe(|| {
        Some(crate::aggregate::aggregate_log(
            &String::from_utf8_lossy(bytes),
            crate::GUC_SLO_THRESHOLD_MS.get(),
            crate::server_log_line_prefix(),
        ))
    }))
    .catch_others(|_| None)
    .execute();
    let rows = match rows {
        Some(rows) => rows,
        None if single => {
            warning!(
                "pg_plansight: cannot analyze the log entry at bytes {}..{next} of {path}; \
                 skipping it",
                window.start
            );
            Vec::new()
        }
        None => {
            state.careful_until = next;
            return Some(0);
        }
    };

    let start_gen = ring::drift_reset_gen();
    let result = guarded_transaction("storing log statistics", |client| {
        let mut staged = Vec::new();
        let n = crate::persist_rows_with_drift_cache(client, &rows, true, &mut staged)?;
        store_offset(client, path, next, has_attempt_columns)?;
        Ok((n, staged))
    });
    match result {
        Ok((n, staged)) => {
            commit_staged_drift(staged, start_gen);
            Some(n)
        }
        // Trying again cannot help. Find the entry, then pass over it.
        Err(Failure::BadInput) if !single => {
            state.careful_until = next;
            Some(0)
        }
        Err(Failure::BadInput) => {
            warning!(
                "pg_plansight: skipping the log entry at bytes {}..{next} of {path}: \
                 its statistics cannot be stored",
                window.start
            );
            guarded_transaction("storing the log position", |client| {
                store_offset(client, path, next, has_attempt_columns)
            })
            .ok()?;
            Some(0)
        }
        // Keep the position and try again at the next tick. The parse itself
        // succeeded, so take the marker back: a restart before the next try
        // would read it as a crash and skip a valid entry.
        Err(_) => {
            if has_attempt_columns {
                let _ = guarded_transaction("clearing the log position marker", |client| {
                    mark_attempt(client, path, unmarked(window.start))
                });
            }
            None
        }
    }
}

/// A stored position without a crash marker.
pub(crate) fn unmarked(byte_offset: u64) -> StoredOffset {
    StoredOffset {
        byte_offset,
        ..StoredOffset::default()
    }
}

pub(crate) fn load_offset(
    client: &mut spi::SpiClient<'_>,
    path: &str,
    has_attempt_columns: bool,
) -> Result<StoredOffset, spi::Error> {
    let sql = if has_attempt_columns {
        "SELECT byte_offset, attempt_end, attempt_entry_end \
         FROM plansight.ingest_offset WHERE log_path = $1"
    } else {
        "SELECT byte_offset, NULL::bigint, NULL::bigint \
         FROM plansight.ingest_offset WHERE log_path = $1"
    };
    let table = client.select(sql, Some(1), &[path.into()])?;
    if table.is_empty() {
        return Ok(StoredOffset::default());
    }
    let row = table.first();
    let position = |column: usize| -> Result<Option<u64>, spi::Error> {
        Ok(row.get::<i64>(column)?.map(|v| v.max(0) as u64))
    };
    Ok(StoredOffset {
        byte_offset: position(1)?.unwrap_or(0),
        attempt_end: position(2)?,
        attempt_entry_end: position(3)?,
    })
}

/// Advance the stored position and clear the parse marker.
fn store_offset(
    client: &mut spi::SpiClient<'_>,
    path: &str,
    offset: u64,
    has_attempt_columns: bool,
) -> Result<(), spi::Error> {
    let sql = if has_attempt_columns {
        "INSERT INTO plansight.ingest_offset (log_path, byte_offset, updated_at) \
         VALUES ($1, $2, now()) \
         ON CONFLICT (log_path) DO UPDATE SET byte_offset = EXCLUDED.byte_offset, \
             updated_at = now(), attempt_end = NULL, attempt_entry_end = NULL"
    } else {
        "INSERT INTO plansight.ingest_offset (log_path, byte_offset, updated_at) \
         VALUES ($1, $2, now()) \
         ON CONFLICT (log_path) DO UPDATE SET byte_offset = EXCLUDED.byte_offset, \
             updated_at = now()"
    };
    client.update(sql, None, &[path.into(), (offset as i64).into()])?;
    Ok(())
}

/// Record that a parse is about to start. The marker must survive a crash that
/// follows at once, so its commit waits for the local disk even when the server
/// runs with `synchronous_commit = off`.
pub(crate) fn mark_attempt(
    client: &mut spi::SpiClient<'_>,
    path: &str,
    attempt: StoredOffset,
) -> Result<(), spi::Error> {
    client.update("SET LOCAL synchronous_commit = local", None, &[])?;
    client.update(
        "INSERT INTO plansight.ingest_offset \
             (log_path, byte_offset, updated_at, attempt_end, attempt_entry_end) \
         VALUES ($1, $2, now(), $3, $4) \
         ON CONFLICT (log_path) DO UPDATE SET byte_offset = EXCLUDED.byte_offset, \
             updated_at = now(), attempt_end = EXCLUDED.attempt_end, \
             attempt_entry_end = EXCLUDED.attempt_entry_end",
        None,
        &[
            path.into(),
            (attempt.byte_offset as i64).into(),
            attempt.attempt_end.map(|v| v as i64).into(),
            attempt.attempt_entry_end.map(|v| v as i64).into(),
        ],
    )?;
    Ok(())
}

/// The part of a window to parse, and how far it advances the position. All
/// positions are RAW byte offsets into the window: the durable offset must be a
/// file position, and indexing into lossily-decoded text would drift whenever
/// invalid UTF-8 is replaced (U+FFFD is 3 bytes standing in for 1-3 raw bytes).
#[derive(Debug, PartialEq, Eq)]
struct Chunk {
    parse: std::ops::Range<usize>,
    next: usize,
    /// The window held no complete entry, and was passed over.
    skipped: bool,
}

struct Window {
    bytes: Vec<u8>,
    /// File position of `bytes[0]`; 0 after a rotation.
    start: u64,
    chunk: Chunk,
}

/// Read the next window of `path` from `offset`. Handles rotation (file shorter
/// than the stored offset → restart at 0).
fn read_window(path: &str, offset: u64, single: bool) -> std::io::Result<Window> {
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    let start = if size < offset { 0 } else { offset };
    let mut limit = if single {
        SINGLE_ENTRY_READ_BYTES
    } else {
        MAX_READ_BYTES
    };
    loop {
        f.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::with_capacity((size - start).min(limit) as usize);
        (&mut f).take(limit).read_to_end(&mut bytes)?;
        let full = bytes.len() as u64 == limit;
        let chunk = next_chunk(&bytes, single, full && limit == MAX_READ_BYTES);
        if full && chunk.next == 0 && limit < MAX_READ_BYTES {
            limit = MAX_READ_BYTES;
            continue;
        }
        return Ok(Window {
            bytes,
            start,
            chunk,
        });
    }
}

/// Find the complete log entries at the start of `bytes`. An entry is complete
/// once another log line starts after it, so the trailing one is always
/// deferred. With `single`, stop after the first plan entry.
///
/// `at_limit` says that `bytes` is as large as a window can get. If it still
/// holds no complete entry then waiting cannot help, and the window is skipped;
/// otherwise the worker would read the same bytes forever.
fn next_chunk(bytes: &[u8], single: bool, at_limit: bool) -> Chunk {
    let mut first = None;
    let mut last = 0usize;
    let mut plan_entry = None;
    let mut pos = 0usize;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if pg_plansight_core::parser_utils::is_log_line_start(line) {
            if let Some(entry) = plan_entry {
                return Chunk {
                    parse: entry..pos,
                    next: pos,
                    skipped: false,
                };
            }
            if single && is_entry_header(line) {
                plan_entry = Some(pos);
            }
            first.get_or_insert(pos);
            last = pos;
        }
        pos += line.len();
    }
    if last > 0 {
        // With `single` there is no complete plan entry before `last`.
        let from = if single { last } else { first.unwrap_or(last) };
        return Chunk {
            parse: from..last,
            next: last,
            skipped: false,
        };
    }
    let next = if at_limit {
        bytes
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(bytes.len(), |newline| newline + 1)
    } else {
        0
    };
    Chunk {
        parse: 0..0,
        next,
        skipped: at_limit,
    }
}

/// True if `line` begins an auto_explain plan entry, i.e. a `YYYY-MM-DD HH:MM:SS`
/// timestamped log line carrying `duration: ... plan:`. The timestamp shape
/// check is shared with the parser (core's is_log_line_start) so the durable
/// offset and the parser agree on what starts a line.
fn is_entry_header(line: &[u8]) -> bool {
    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }
    pg_plansight_core::parser_utils::is_log_line_start(line)
        && contains(line, b"duration:")
        && contains(line, b"plan:")
}

// ---- Worker-local bounded DriftModel cache & persistence -------------------

/// Drift models updated in the current transaction, keyed by
/// `(fingerprint, resolved_database)`; committed to the cache after the commit.
pub(crate) type StagedDrift = Vec<((String, String), DriftModel)>;

const DRIFT_SELECT_SQL: &str = r#"
SELECT model_blob
FROM plansight.query_drift
WHERE fingerprint = $1
  AND database = COALESCE($2, current_database()::text)
"#;

const DRIFT_UPSERT_SQL: &str = r#"
INSERT INTO plansight.query_drift
    (fingerprint, database, drift_score, top_feature, n_updates, model_blob, updated_at)
VALUES ($1, COALESCE($2, current_database()::text), $3, $4, $5, $6, now())
ON CONFLICT (fingerprint, database) DO UPDATE SET
    drift_score = EXCLUDED.drift_score,
    top_feature = EXCLUDED.top_feature,
    n_updates   = EXCLUDED.n_updates,
    model_blob  = EXCLUDED.model_blob,
    updated_at  = now()
WHERE plansight.query_drift.n_updates = $7
RETURNING 1
"#;

/// Bounded FIFO cache of per-query [`DriftModel`]s, keyed by
/// `(fingerprint, resolved_database)`. Tracks the shared-memory reset
/// generation (`local_gen`) so a cross-process `plansight_reset()` invalidates
/// this worker's cache before the next read or write.
struct DriftModelCache {
    max_entries: usize,
    local_gen: u64,
    entries: HashMap<(String, String), DriftModel>,
    order: VecDeque<(String, String)>,
}

impl DriftModelCache {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            local_gen: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn sync_generation(&mut self, current_gen: u64) {
        if self.local_gen != current_gen {
            self.clear();
            self.local_gen = current_gen;
        }
    }

    fn get(&self, key: &(String, String)) -> Option<&DriftModel> {
        self.entries.get(key)
    }

    fn insert(&mut self, key: (String, String), model: DriftModel) {
        if let Some(slot) = self.entries.get_mut(&key) {
            *slot = model;
            return;
        }
        while self.entries.len() >= self.max_entries {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, model);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

thread_local! {
    static DRIFT_CACHE: RefCell<DriftModelCache> =
        RefCell::new(DriftModelCache::new(MAX_DRIFT_CACHE));
}

/// Clear the process-local drift model cache (called by `plansight_reset`).
pub(crate) fn clear_drift_cache() {
    let current_gen = ring::drift_reset_gen();
    DRIFT_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        cache.clear();
        cache.local_gen = current_gen;
    });
}

/// Commit staged drift models into the worker-local cache AFTER the surrounding
/// `BackgroundWorker::transaction` commits. If a cross-process
/// `plansight_reset()` bumped the generation while the transaction was in
/// flight, the cache is invalidated and the pre-reset staged entries are
/// discarded.
pub(crate) fn commit_staged_drift(staged: StagedDrift, start_gen: u64) {
    commit_staged_drift_with_gen(staged, start_gen, ring::drift_reset_gen());
}

fn commit_staged_drift_with_gen(staged: StagedDrift, start_gen: u64, current_gen: u64) {
    if staged.is_empty() {
        return;
    }
    DRIFT_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        cache.sync_generation(current_gen);
        if current_gen == start_gen {
            for (key, model) in staged {
                cache.insert(key, model);
            }
        }
    });
}

/// Resolve `database = None` (hook captures) to the actual `current_database()`
/// name so hook captures and log/ingest captures for the same database share
/// the same cache key.
fn resolve_cache_database<'a>(
    database: Option<&'a str>,
    current_database: Option<&'a str>,
) -> &'a str {
    database.or(current_database).unwrap_or("")
}

/// Load a persisted [`DriftModel`] from `plansight.query_drift`, falling back
/// to a fresh deterministically-seeded model on miss or corrupt/incompatible blob.
fn load_or_init_drift_model(
    client: &mut spi::SpiClient<'_>,
    fingerprint: &str,
    database: Option<&str>,
) -> Result<DriftModel, spi::Error> {
    let table = client.select(
        DRIFT_SELECT_SQL,
        Some(1),
        &[fingerprint.into(), database.into()],
    )?;
    if let Ok(Some(bytes)) = table.first().get::<Vec<u8>>(1) {
        if let Ok(model) = DriftModel::decode(&bytes) {
            return Ok(model);
        }
    }
    let seed = u64::from_str_radix(fingerprint, 16).unwrap_or(0);
    Ok(DriftModel::new(seed))
}

/// Step the online drift detector for `(fingerprint, database)` and upsert the
/// updated score and serialized model blob into `plansight.query_drift`.
///
/// Runs inside `persist_rows_with_drift_cache` (deterministic
/// `(fingerprint, database)` order). That is outside the executor hooks for the
/// background worker and `plansight_ingest`, but inside ExecutorEnd in
/// synchronous capture mode. Uses a stack-allocated buffer for zero-allocation serialization. Never mutates
/// `DRIFT_CACHE` mid-transaction: when `use_cache` is true, updated models are
/// pushed to `staged` so the caller can commit them only after the transaction
/// succeeds. When `use_cache` is false (manual `plansight_ingest` / synchronous
/// mode), models are always loaded directly from PostgreSQL.
pub(crate) fn update_and_persist_drift(
    client: &mut spi::SpiClient<'_>,
    fingerprint: &str,
    database: Option<&str>,
    current_database: Option<&str>,
    fv: &FeatureVector,
    use_cache: bool,
    staged: &mut StagedDrift,
) -> Result<(), spi::Error> {
    let resolved_db = resolve_cache_database(database, current_database);
    let cache_key = (fingerprint.to_string(), resolved_db.to_string());
    let mut model = if use_cache {
        if let Some((_, m)) = staged.iter().rev().find(|(k, _)| k == &cache_key) {
            m.clone()
        } else {
            let current_gen = ring::drift_reset_gen();
            let cached = DRIFT_CACHE.with(|c| {
                let mut cache = c.borrow_mut();
                cache.sync_generation(current_gen);
                cache.get(&cache_key).cloned()
            });
            match cached {
                Some(m) => m,
                None => load_or_init_drift_model(client, fingerprint, database)?,
            }
        }
    } else {
        load_or_init_drift_model(client, fingerprint, database)?
    };

    // Optimistic concurrency: `plansight_ingest` and synchronous-mode backends
    // write the same rows as the worker, so a model from the worker's cache (or
    // one read before a concurrent writer committed) can be stale. The upsert
    // only overwrites the row it was derived from (same `n_updates`). On a
    // mismatch, reload the current model from the table and step that instead,
    // so no other writer's update is lost.
    let mut reloaded = false;
    loop {
        let expected_updates = i64::from(model.n_updates);
        let mut next = model.clone();
        let out = next.step(fv, &DriftConfig::default());
        let mut blob = [0u8; DRIFT_MODEL_SERIALIZED_LEN];
        next.encode(&mut blob);

        let written = client.update(
            DRIFT_UPSERT_SQL,
            None,
            &[
                fingerprint.into(),
                database.into(),
                f64::from(out.score).into(),
                out.top_feature.as_str().into(),
                i64::from(next.n_updates).into(),
                blob.as_slice().into(),
                expected_updates.into(),
            ],
        )?;

        if written.is_empty() && !reloaded {
            // Another writer advanced the row. The INSERT .. ON CONFLICT took
            // the row lock, so this read sees the committed winner.
            model = load_or_init_drift_model(client, fingerprint, database)?;
            reloaded = true;
            continue;
        }
        if written.is_empty() {
            // Lost the race twice in one transaction: skip this observation
            // rather than overwrite the other writer. Nothing is staged, so the
            // worker cache reloads this row next time.
            return Ok(());
        }

        if use_cache {
            staged.push((cache_key, next));
        }
        return Ok(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H1: &str = "2025-06-25 00:03:51.601 UTC [1] LOG:  duration: 10.0 ms  plan:\n";
    const BODY: &str =
        "\tQuery Text: SELECT 1\n\tSeq Scan on t  (cost=0.00..1.10 rows=1 width=4)\n";

    const OTHER: &str = "2025-06-25 00:03:52.000 UTC [1] LOG:  statement: SELECT 1\n";

    fn chunk(parse: std::ops::Range<usize>, next: usize) -> Chunk {
        Chunk {
            parse,
            next,
            skipped: false,
        }
    }

    #[test]
    fn trailing_entry_is_deferred() {
        let entry = format!("{H1}{BODY}");
        assert_eq!(next_chunk(entry.as_bytes(), false, false), chunk(0..0, 0));
        assert_eq!(next_chunk(entry.as_bytes(), true, false), chunk(0..0, 0));

        let n = entry.len();
        let two = format!("{entry}{entry}");
        assert_eq!(next_chunk(two.as_bytes(), false, false), chunk(0..n, n));
    }

    #[test]
    fn any_log_line_completes_an_entry() {
        // A log with few plans between many other lines must still advance.
        let entry = format!("{H1}{BODY}");
        let text = format!("{entry}{OTHER}{OTHER}");
        let last = entry.len() + OTHER.len();
        assert_eq!(
            next_chunk(text.as_bytes(), false, false),
            chunk(0..last, last)
        );
    }

    #[test]
    fn single_mode_takes_one_plan_entry() {
        let entry = format!("{H1}{BODY}");
        let text = format!("{OTHER}{entry}{entry}{OTHER}");
        let (from, to) = (OTHER.len(), OTHER.len() + entry.len());
        assert_eq!(
            next_chunk(text.as_bytes(), true, false),
            chunk(from..to, to)
        );
        // No plan entry at all: pass over the lines without parsing them.
        let text = format!("{OTHER}{OTHER}");
        let last = OTHER.len();
        assert_eq!(
            next_chunk(text.as_bytes(), true, false),
            chunk(last..last, last)
        );
    }

    #[test]
    fn full_window_without_a_complete_entry_is_skipped() {
        let entry = format!("{H1}{BODY}\tcut off");
        let skipped = next_chunk(entry.as_bytes(), false, true);
        assert!(skipped.skipped && skipped.parse.is_empty());
        assert_eq!(skipped.next, entry.len() - "\tcut off".len());
        // One line without a newline still moves the position.
        assert_eq!(next_chunk(b"xxxx", false, true).next, 4);
    }

    #[test]
    fn leftover_continuation_lines_are_not_parsed() {
        let entry = format!("{H1}{BODY}");
        let text = format!("{BODY}{entry}{OTHER}");
        let to = BODY.len() + entry.len();
        assert_eq!(
            next_chunk(text.as_bytes(), false, false),
            chunk(BODY.len()..to, to)
        );
    }

    #[test]
    fn only_errors_caused_by_the_input_are_skipped() {
        use PgSqlErrorCode::*;
        // "unsupported Unicode escape sequence", and U+FFFD in a LATIN1 database.
        for code in [
            ERRCODE_UNTRANSLATABLE_CHARACTER,
            ERRCODE_CHARACTER_NOT_IN_REPERTOIRE,
            ERRCODE_PROGRAM_LIMIT_EXCEEDED,
        ] {
            assert_eq!(Failure::from_sqlstate(code), Failure::BadInput);
        }
        for code in [ERRCODE_UNDEFINED_COLUMN, ERRCODE_UNDEFINED_TABLE] {
            assert_eq!(Failure::from_sqlstate(code), Failure::Schema);
        }
        // These must be retried, or good entries would be lost.
        for code in [
            ERRCODE_DISK_FULL,
            ERRCODE_LOCK_NOT_AVAILABLE,
            ERRCODE_T_R_DEADLOCK_DETECTED,
            ERRCODE_READ_ONLY_SQL_TRANSACTION,
            ERRCODE_INTERNAL_ERROR,
        ] {
            assert_eq!(Failure::from_sqlstate(code), Failure::Other);
        }
    }

    #[test]
    fn resume_narrows_a_crash_down_to_one_entry() {
        let stored = |attempt_end, attempt_entry_end| StoredOffset {
            byte_offset: 100,
            attempt_end,
            attempt_entry_end,
        };
        let resumed = |offset, careful_until, skipped| Resume {
            offset,
            careful_until,
            skipped,
        };
        // Clean stop.
        assert_eq!(resume(stored(None, None), 900), resumed(100, 0, false));
        // Died in a chunk: same place, one entry at a time.
        assert_eq!(
            resume(stored(Some(800), None), 900),
            resumed(100, 800, false)
        );
        // Died in a single entry: skip it, stay careful for the rest.
        assert_eq!(
            resume(stored(Some(800), Some(200)), 900),
            resumed(200, 800, true)
        );
        // The file is shorter than the marker: it was rotated.
        assert_eq!(
            resume(stored(Some(800), Some(200)), 500),
            resumed(100, 0, false)
        );
    }

    #[test]
    fn ignores_non_header_lines() {
        assert!(!is_entry_header(b"\tIndex Cond: (a = 1)\n"));
        assert!(!is_entry_header(
            b"2025-06-25 00:03:51.601 UTC [1] LOG:  statement: SELECT 1\n"
        ));
        assert!(is_entry_header(H1.as_bytes()));
    }

    #[test]
    fn boundary_is_a_raw_byte_offset_despite_invalid_utf8() {
        // A LATIN1 'é' (0xE9) inside the first entry: the boundary must count
        // raw bytes, not positions in a lossy-decoded string (U+FFFD is 3
        // bytes where the raw input had 1).
        let mut first = Vec::new();
        first.extend_from_slice(H1.as_bytes());
        first.extend_from_slice(
            b"\tQuery Text: SELECT 'caf\xE9'\n\tSeq Scan on t  (cost=0.00..1.10 rows=1 width=4)\n",
        );
        let mut text = first.clone();
        text.extend_from_slice(H1.as_bytes());
        text.extend_from_slice(BODY.as_bytes());

        assert_eq!(
            next_chunk(&text, false, false),
            chunk(0..first.len(), first.len())
        );
    }

    #[test]
    fn drift_cache_evicts_oldest_when_bounded() {
        let mut cache = DriftModelCache::new(2);
        let k1 = ("fp1".to_string(), "db".to_string());
        let k2 = ("fp2".to_string(), "db".to_string());
        let k3 = ("fp3".to_string(), "db".to_string());

        cache.insert(k1.clone(), DriftModel::new(1));
        cache.insert(k2.clone(), DriftModel::new(2));
        // Updating an existing key must not grow or evict.
        let mut m1 = DriftModel::new(1);
        m1.n_updates = 7;
        cache.insert(k1.clone(), m1);
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.get(&k1).unwrap().n_updates, 7);

        // Inserting a third key evicts k1 (oldest).
        cache.insert(k3.clone(), DriftModel::new(3));
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.get(&k1).is_none());
        assert!(cache.get(&k2).is_some());
        assert!(cache.get(&k3).is_some());

        cache.clear();
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn drift_cache_invalidates_on_generation_change() {
        let mut cache = DriftModelCache::new(4);
        let k = ("fp1".to_string(), "postgres".to_string());
        cache.insert(k.clone(), DriftModel::new(1));
        assert_eq!(cache.local_gen, 0);

        // Same generation keeps entries intact.
        cache.sync_generation(0);
        assert!(cache.get(&k).is_some());

        // Bumped generation clears cache and advances local_gen.
        cache.sync_generation(1);
        assert!(cache.entries.is_empty());
        assert_eq!(cache.local_gen, 1);
    }

    #[test]
    fn resolve_cache_database_unifies_none_with_current_database() {
        assert_eq!(resolve_cache_database(None, Some("appdb")), "appdb");
        assert_eq!(
            resolve_cache_database(Some("appdb"), Some("appdb")),
            "appdb"
        );
        assert_eq!(
            resolve_cache_database(Some("other"), Some("appdb")),
            "other"
        );
        assert_eq!(resolve_cache_database(None, None), "");
    }

    #[test]
    fn commit_staged_drift_only_inserts_when_generation_matches() {
        DRIFT_CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            cache.clear();
            cache.local_gen = 0;
        });
        let k = ("fp_stage".to_string(), "postgres".to_string());
        let mut m = DriftModel::new(42);
        m.n_updates = 3;

        // A mismatched start_gen (simulating a reset during the tx) must
        // invalidate the cache and discard pre-reset staged entries.
        commit_staged_drift_with_gen(vec![(k.clone(), m.clone())], 0, 1);
        DRIFT_CACHE.with(|c| {
            let cache = c.borrow();
            assert!(cache.get(&k).is_none());
            assert_eq!(cache.local_gen, 1);
        });

        // Matching start_gen == current_gen commits staged entries into DRIFT_CACHE.
        commit_staged_drift_with_gen(vec![(k.clone(), m)], 1, 1);
        DRIFT_CACHE.with(|c| {
            let cache = c.borrow();
            assert_eq!(cache.get(&k).unwrap().n_updates, 3);
        });
        DRIFT_CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            cache.clear();
            cache.local_gen = 0;
        });
    }
}
