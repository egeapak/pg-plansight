//! Phase 2a: automatic capture via a background worker that incrementally tails
//! the auto_explain log file and feeds the (validated) Phase 1 pipeline.
//!
//! The worker reads only newly-appended bytes each tick, advancing a durable
//! byte offset so restarts never double-count. To avoid splitting a log entry
//! across two reads it only consumes up to the start of the *last* entry header
//! in the new content (the trailing, possibly-incomplete entry is deferred to
//! the next tick).

use crate::aggregate::aggregate_captures;
use crate::{capture_mode, ring, CaptureMode, GUC_DATABASE, GUC_FLUSH_INTERVAL, GUC_LOG_PATH};
use pg_plansight_core::ml::{
    DriftConfig, DriftModel, FeatureVector, SERIALIZED_LEN as DRIFT_MODEL_SERIALIZED_LEN,
};
use pgrx::bgworkers::{BackgroundWorker, BackgroundWorkerBuilder, SignalWakeFlags};
use pgrx::pg_sys::pg_try::PgTryBuilder;
use pgrx::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::time::Duration;

/// Never read more than this many bytes from the log in a single tick, to bound
/// the worker's transient memory. Larger backlogs drain over multiple ticks.
const MAX_READ_BYTES: u64 = 128 * 1024 * 1024;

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

    while BackgroundWorker::wait_latch(Some(Duration::from_secs(
        GUC_FLUSH_INTERVAL.get().max(1) as u64
    ))) {
        // Apply a pending SIGHUP config reload so GUC changes (e.g. switching
        // capture_mode or log_path at runtime) actually reach this worker; GUC
        // values are only refreshed by ProcessConfigFile.
        if BackgroundWorker::sighup_received() {
            unsafe { pg_sys::ProcessConfigFile(pg_sys::GucContext::PGC_SIGHUP) };
        }

        // Always drain the in-process capture ring. A backend can enable hook
        // capture for just its session (capture_mode is Suset), filling the ring
        // even when the worker's own capture_mode is still off — so draining must
        // not be gated on the worker's view of capture_mode.
        drain_hook_ring();

        // Beyond that, only log mode has worker-side work (tailing the file).
        if capture_mode() != CaptureMode::Log {
            continue;
        }

        let Some(path) = GUC_LOG_PATH
            .get()
            .and_then(|c| c.to_str().ok().map(str::to_owned))
        else {
            continue;
        };
        if path.is_empty() {
            continue;
        }

        // Each cycle is its own transaction: the offset advances iff the stats
        // it produced committed. A hard PG error aborts the transaction and the
        // worker restarts (set_restart_time); a soft spi::Error is logged.
        let start_gen = ring::drift_reset_gen();
        match BackgroundWorker::transaction(|| flush_cycle(&path)) {
            Ok((n, staged)) => {
                commit_staged_drift(staged, start_gen);
                if n > 0 {
                    log!("pg_plansight: ingested {n} query group(s) from {path}");
                }
            }
            Err(e) => warning!("pg_plansight: flush failed: {e}"),
        }
    }

    log!("pg_plansight background worker exiting");
}

/// Drain the in-process capture ring (hook mode): aggregate off the hot path,
/// then persist in a transaction.
fn drain_hook_ring() {
    // Cumulative dropped count seen last cycle, to log only the new drops.
    thread_local! {
        static LAST_DROPPED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    let (captures, dropped_total, foreign) = ring::drain();
    let new_drops = dropped_total.saturating_sub(LAST_DROPPED.with(std::cell::Cell::get));
    LAST_DROPPED.with(|c| c.set(dropped_total));
    if new_drops > 0 {
        warning!(
            "pg_plansight: capture ring full, dropped {new_drops} execution(s) \
             (raise plansight.flush_interval frequency or lower sample_rate)"
        );
    }
    if foreign > 0 {
        warning!(
            "pg_plansight: dropped {foreign} hook capture(s) from other databases \
             (the worker persists only into plansight.database); install the \
             extension there and run a worker for it, or capture in this database"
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
    let start_gen = ring::drift_reset_gen();
    match BackgroundWorker::transaction(move || {
        let mut staged = Vec::new();
        let written = Spi::connect_mut(|client| {
            crate::persist_rows_with_drift_cache(client, &rows, true, &mut staged)
        })?;
        Ok::<_, spi::Error>((written, staged))
    }) {
        Ok((n, staged)) => {
            commit_staged_drift(staged, start_gen);
            if n > 0 {
                log!("pg_plansight: captured {n} query group(s) via hook");
            }
        }
        Err(e) => warning!("pg_plansight: hook persist failed: {e}"),
    }
}

/// One flush: read new complete log entries, aggregate, persist, advance offset.
/// All SPI work runs in the surrounding `BackgroundWorker::transaction`.
fn flush_cycle(path: &str) -> Result<(i64, StagedDrift), spi::Error> {
    Spi::connect_mut(|client| {
        let offset = current_offset(client, path)?;
        let (text, new_offset) = match read_new_complete(path, offset) {
            Ok(v) => v,
            Err(e) => {
                warning!("pg_plansight: cannot read {path}: {e}");
                return Ok((0, Vec::new()));
            }
        };
        if text.is_empty() {
            // Nothing complete yet; still record the (possibly rotation-reset)
            // offset so a truncated file is handled.
            if new_offset != offset {
                store_offset(client, path, new_offset)?;
            }
            return Ok((0, Vec::new()));
        }

        let rows = crate::aggregate::aggregate_log(
            &text,
            crate::GUC_SLO_THRESHOLD_MS.get(),
            crate::server_log_line_prefix(),
        );
        let mut staged = Vec::new();
        let written = crate::persist_rows_with_drift_cache(client, &rows, true, &mut staged)?;
        store_offset(client, path, new_offset)?;
        Ok((written, staged))
    })
}

fn current_offset(client: &mut spi::SpiClient<'_>, path: &str) -> Result<u64, spi::Error> {
    let table = client.select(
        "SELECT byte_offset FROM plansight.ingest_offset WHERE log_path = $1",
        Some(1),
        &[path.into()],
    )?;
    let off = match table.first().get::<i64>(1) {
        Ok(Some(v)) => v.max(0) as u64,
        _ => 0,
    };
    Ok(off)
}

fn store_offset(
    client: &mut spi::SpiClient<'_>,
    path: &str,
    offset: u64,
) -> Result<(), spi::Error> {
    client.update(
        "INSERT INTO plansight.ingest_offset (log_path, byte_offset, updated_at) \
         VALUES ($1, $2, now()) \
         ON CONFLICT (log_path) DO UPDATE SET byte_offset = EXCLUDED.byte_offset, updated_at = now()",
        None,
        &[path.into(), (offset as i64).into()],
    )?;
    Ok(())
}

/// Read newly-appended bytes from `path` starting at `offset`, returning the
/// text up to the last complete entry boundary and the offset to resume from.
/// Handles rotation (file shorter than the stored offset → restart at 0).
fn read_new_complete(path: &str, offset: u64) -> std::io::Result<(String, u64)> {
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    let start = if size < offset { 0 } else { offset };
    if size <= start {
        return Ok((String::new(), start));
    }
    let to_read = (size - start).min(MAX_READ_BYTES);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; to_read as usize];
    f.read_exact(&mut buf)?;

    // Compute the boundary on the RAW bytes: the durable offset must be a
    // file position. Decoding first and indexing into the lossy string would
    // drift whenever invalid UTF-8 is replaced (U+FFFD is 3 bytes standing in
    // for 1-3 raw bytes), skipping or re-reading log content forever after.
    let boundary = last_complete_boundary(&buf);
    let text = String::from_utf8_lossy(&buf[..boundary]).into_owned();
    Ok((text, start + boundary as u64))
}

/// Byte offset of the last auto_explain entry header in `bytes`. Entries before
/// it are complete (each ends where the next begins); the trailing entry is
/// deferred. Returns 0 when fewer than two entries are present.
fn last_complete_boundary(bytes: &[u8]) -> usize {
    let mut last_header: Option<usize> = None;
    let mut header_count = 0usize;
    let mut pos = 0usize;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if is_entry_header(line) {
            header_count += 1;
            last_header = Some(pos);
        }
        pos += line.len();
    }
    if header_count < 2 {
        0
    } else {
        last_header.unwrap_or(0)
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

    #[test]
    fn no_boundary_for_single_entry() {
        let text = format!("{H1}{BODY}");
        assert_eq!(last_complete_boundary(text.as_bytes()), 0);
    }

    #[test]
    fn boundary_at_last_header_for_two_entries() {
        let first = format!("{H1}{BODY}");
        let text = format!("{first}{H1}{BODY}");
        assert_eq!(last_complete_boundary(text.as_bytes()), first.len());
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

        assert_eq!(last_complete_boundary(&text), first.len());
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
