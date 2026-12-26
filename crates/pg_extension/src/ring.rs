//! Phase 2b (T4): a fixed-size shared-memory ring of captured plans.
//!
//! In async hook mode the executor hook renders the plan and pushes a compact,
//! fixed-size record here under a brief LWLock — no parse, no analysis, no SPI
//! on the query hot path. The background worker drains the ring on its timer and
//! runs the heavy `aggregate_captures` + `persist_rows` off the hot path. This
//! is the `pg_stat_statements` hot/cold split adapted for variable plan text
//! (truncated to fixed capacity).

use crate::aggregate::Capture;
use pgrx::prelude::*;
#[cfg(feature = "pg12")]
use pgrx::PgSharedMemoryInitialization;
use pgrx::{PGRXSharedMemory, PgAtomic, PgLwLock};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

/// Max stored bytes of query text per record (truncated beyond this).
const SQL_CAP: usize = 1024;
/// Max stored bytes of plan text per record (truncated beyond this).
const PLAN_CAP: usize = 4096;
/// Ring slot count. Bursts beyond this between two drains are dropped (we are a
/// sampler, not a ledger). ~256 * 5 KiB ≈ 1.3 MiB of shared memory.
const RING_CAP: usize = 256;
/// Fill level at which a push wakes the worker instead of waiting for its timer.
const WAKE_AT: u32 = (RING_CAP / 2) as u32;
/// Shortest time between a drain and an early wake-up. Bounds the work the
/// worker does on a busy server to one full ring per second.
const MIN_WAKE_INTERVAL_MS: u64 = 1000;

#[derive(Clone, Copy)]
#[repr(C)]
struct Rec {
    epoch_secs: f64,
    duration_ms: f64,
    query_id: i64,
    /// Source database OID at capture time (`MyDatabaseId`). The ring is
    /// process-global, so backends in different databases share it; the drainer
    /// persists only records stamped with its own database (see `drain`) so one
    /// database's SQL/plan text is never written into another's tables.
    db_oid: pg_sys::Oid,
    sql_len: u32,
    plan_len: u32,
    sql: [u8; SQL_CAP],
    plan: [u8; PLAN_CAP],
}

const REC_ZEROED: Rec = Rec {
    epoch_secs: 0.0,
    duration_ms: 0.0,
    query_id: 0,
    db_oid: pg_sys::Oid::INVALID,
    sql_len: 0,
    plan_len: 0,
    sql: [0; SQL_CAP],
    plan: [0; PLAN_CAP],
};

/// Fixed-size, pointer-free ring — safe to place in shared memory.
#[repr(C)]
pub struct Ring {
    /// Pending records not yet drained.
    len: u32,
    /// Cumulative records dropped because the ring was full (never reset).
    dropped_total: u64,
    /// Cumulative records accepted into the ring (never reset).
    captured_total: u64,
    /// Unix epoch seconds of the last drain (0.0 = never). Lets operators tell
    /// "nothing matched" from "the worker isn't draining".
    last_drain_epoch: f64,
    /// Cross-process generation counter bumped by `plansight_reset()` so the
    /// background worker invalidates its process-local drift model cache.
    drift_reset_gen: AtomicU64,
    // --- Self-overhead accounting (resettable via plansight_reset_stats). The
    // nanoseconds spent in the ExecutorEnd capture body (gate + render + ring
    // push / sync persist) — i.e. the latency we add to a captured query. Does
    // not include per-node execution instrumentation (the track_timing cost).
    /// Number of captures whose overhead was recorded.
    ovh_count: u64,
    /// Sum of recorded overheads (ns); with `ovh_count` gives the mean.
    ovh_sum_ns: u64,
    /// Sum of squared overheads (ns², wide to avoid overflow) for stddev.
    ovh_sumsq_ns: u128,
    /// Min / max recorded overhead (ns); `ovh_min_ns` is `u64::MAX` when empty.
    ovh_min_ns: u64,
    ovh_max_ns: u64,
    recs: [Rec; RING_CAP],
}

impl Default for Ring {
    fn default() -> Self {
        Ring {
            len: 0,
            dropped_total: 0,
            captured_total: 0,
            last_drain_epoch: 0.0,
            drift_reset_gen: AtomicU64::new(0),
            ovh_count: 0,
            ovh_sum_ns: 0,
            ovh_sumsq_ns: 0,
            ovh_min_ns: u64::MAX,
            ovh_max_ns: 0,
            recs: [REC_ZEROED; RING_CAP],
        }
    }
}

// SAFETY: `Ring` is `repr(C)`, fixed-size, and contains no pointers or heap
// allocations, so it is sound to store in the shared-memory segment.
unsafe impl PGRXSharedMemory for Ring {}

#[cfg(not(feature = "pg12"))]
pub static RING: PgLwLock<Ring> = unsafe { PgLwLock::new(c"pg_plansight_ring") };
// pgrx 0.13 (PG12) names the lock itself.
#[cfg(feature = "pg12")]
pub static RING: PgLwLock<Ring> = PgLwLock::new();

// Read on the query hot path, so kept outside the lock. They are separate
// atomics because pgrx 0.13 (PG12) supports no other type here.
/// Copy of `Ring::len`, written under the ring lock.
#[cfg(not(feature = "pg12"))]
static PENDING: PgAtomic<AtomicU32> = unsafe { PgAtomic::new(c"pg_plansight_pending") };
/// Executions dropped without taking the lock, because the ring was full.
#[cfg(not(feature = "pg12"))]
static DROPPED_EARLY: PgAtomic<AtomicU64> = unsafe { PgAtomic::new(c"pg_plansight_dropped_early") };
/// Address of the worker's latch, or 0 when an early wake-up is of no use.
#[cfg(not(feature = "pg12"))]
static WORKER_LATCH: PgAtomic<AtomicUsize> = unsafe { PgAtomic::new(c"pg_plansight_worker_latch") };
/// Captures discarded because they came from a database the worker does not
/// write to.
#[cfg(not(feature = "pg12"))]
static FOREIGN: PgAtomic<AtomicU64> = unsafe { PgAtomic::new(c"pg_plansight_foreign") };
#[cfg(feature = "pg12")]
static FOREIGN: PgAtomic<AtomicU64> = PgAtomic::new();
/// Unix epoch milliseconds of the last drain.
#[cfg(not(feature = "pg12"))]
static LAST_DRAIN_MS: PgAtomic<AtomicU64> = unsafe { PgAtomic::new(c"pg_plansight_last_drain_ms") };
#[cfg(feature = "pg12")]
static LAST_DRAIN_MS: PgAtomic<AtomicU64> = PgAtomic::new();
#[cfg(feature = "pg12")]
static PENDING: PgAtomic<AtomicU32> = PgAtomic::new();
#[cfg(feature = "pg12")]
static DROPPED_EARLY: PgAtomic<AtomicU64> = PgAtomic::new();
#[cfg(feature = "pg12")]
static WORKER_LATCH: PgAtomic<AtomicUsize> = PgAtomic::new();

/// Whether `init_shmem` ran (i.e. the library was loaded via
/// `shared_preload_libraries`). Touching `RING` without it panics inside
/// pgrx's lock ("PgLwLock was not initialized"), so SQL functions must check
/// this first and raise a proper PostgreSQL error instead.
static SHMEM_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// True when the shared-memory ring is available (library preloaded).
pub fn is_available() -> bool {
    SHMEM_INITIALIZED.load(Ordering::Relaxed)
}

/// Register the ring in shared memory. Call from `_PG_init` during
/// `shared_preload_libraries` processing (the macro installs the shmem hooks).
pub fn init_shmem() {
    pgrx::pg_shmem_init!(RING);
    pgrx::pg_shmem_init!(PENDING);
    pgrx::pg_shmem_init!(DROPPED_EARLY);
    pgrx::pg_shmem_init!(WORKER_LATCH);
    pgrx::pg_shmem_init!(LAST_DRAIN_MS);
    pgrx::pg_shmem_init!(FOREIGN);
    SHMEM_INITIALIZED.store(true, Ordering::Relaxed);
}

/// True when a push would be dropped now. Lock-free: the hook asks before it
/// pays for instrumentation and for the plan render.
pub fn is_full() -> bool {
    PENDING.get().load(Ordering::Relaxed) as usize >= RING_CAP
}

/// Count an execution that was given up because the ring was full. Lock-free.
pub fn count_dropped() {
    DROPPED_EARLY.get().fetch_add(1, Ordering::Relaxed);
    wake_worker_if_due();
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

/// Whether the worker should drain now instead of at its next timer tick.
fn early_drain_due(pending: u32, now_ms: u64, last_drain_ms: u64) -> bool {
    pending >= WAKE_AT && now_ms.saturating_sub(last_drain_ms) >= MIN_WAKE_INTERVAL_MS
}

/// Wake the worker if the ring is filling up. Called on drops as well as on
/// pushes: nothing is pushed to a full ring, so a push alone could not end it.
fn wake_worker_if_due() {
    let pending = PENDING.get().load(Ordering::Relaxed);
    if pending < WAKE_AT {
        return;
    }
    let latch = WORKER_LATCH.get().load(Ordering::Acquire);
    if latch != 0
        && early_drain_due(
            pending,
            now_ms(),
            LAST_DRAIN_MS.get().load(Ordering::Relaxed),
        )
    {
        // SAFETY: a PGPROC latch (see `set_early_wake`), valid for the life of
        // the server. If the worker has exited, the latch can belong to another
        // process by now, which only sees a spurious wake-up.
        unsafe { pg_sys::SetLatch(latch as *mut pg_sys::Latch) };
    }
}

/// Let `push` wake the calling process when the ring fills up, or stop that.
/// Only the background worker calls this. It must turn it off while it cannot
/// drain, or every push would wake it for nothing.
pub fn set_early_wake(enabled: bool) {
    let latch = if enabled {
        // SAFETY: reading the process's own latch pointer. It points into
        // PGPROC, which is in shared memory at the same address in every backend.
        unsafe { pg_sys::MyLatch as usize }
    } else {
        0
    };
    WORKER_LATCH.get().store(latch, Ordering::Release);
}

/// Bump the shared-memory drift reset generation counter (called by
/// `plansight_reset()`). No-op if shared memory was not initialized.
pub fn bump_drift_reset_gen() {
    if is_available() {
        RING.share().drift_reset_gen.fetch_add(1, Ordering::AcqRel);
    }
}

/// Read the current shared-memory drift reset generation counter. Returns `0`
/// if shared memory was not initialized.
pub fn drift_reset_gen() -> u64 {
    if is_available() {
        RING.share().drift_reset_gen.load(Ordering::Acquire)
    } else {
        0
    }
}

fn copy_truncated(dst: &mut [u8], src: &[u8]) -> u32 {
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
    n as u32
}

/// Push a capture into the ring (hot path) directly from borrowed bytes — no
/// intermediate heap `String`. The query text and rendered plan are copied
/// straight from their source buffers into the fixed shared slot, capped at
/// `SQL_CAP`/`PLAN_CAP`. Drops and counts if full. Builds the record in place,
/// so there is no large stack temporary.
///
/// The capture's ExecutorEnd overhead is folded into this same locked section
/// (measured from `t_overhead`, whose interval covers render + this push): the
/// async path takes the single global ring LWLock ONCE per capture instead of
/// once for the push and again for a separate overhead update.
pub fn push(
    epoch_secs: f64,
    duration_ms: f64,
    query_id: i64,
    db_oid: pg_sys::Oid,
    sql: &[u8],
    plan: &[u8],
    t_overhead: Instant,
) {
    let mut ring = RING.exclusive();
    ring.push_rec(epoch_secs, duration_ms, query_id, db_oid, sql, plan);
    PENDING.get().store(ring.len, Ordering::Relaxed);
    // Read the clock while still holding the lock so the recorded overhead
    // includes this push (and any lock-wait), matching the previous behavior
    // where the elapsed interval spanned the whole capture body.
    ring.record_overhead(t_overhead.elapsed().as_nanos() as u64);
    drop(ring);
    wake_worker_if_due();
}

impl Ring {
    /// Append one record, or drop (and count) if full. Pure logic, no locking —
    /// the public `push` holds the LWLock around this. Unit-testable.
    fn push_rec(
        &mut self,
        epoch_secs: f64,
        duration_ms: f64,
        query_id: i64,
        db_oid: pg_sys::Oid,
        sql: &[u8],
        plan: &[u8],
    ) {
        let idx = self.len as usize;
        if idx >= RING_CAP {
            self.dropped_total += 1;
            return;
        }
        let slot = &mut self.recs[idx];
        slot.epoch_secs = epoch_secs;
        slot.duration_ms = duration_ms;
        slot.query_id = query_id;
        slot.db_oid = db_oid;
        slot.sql_len = copy_truncated(&mut slot.sql, sql);
        slot.plan_len = copy_truncated(&mut slot.plan, plan);
        self.len += 1;
        self.captured_total += 1;
    }

    /// Take the populated records out and reset `len`; returns them plus the
    /// cumulative dropped count. Pure logic, no locking. Unit-testable.
    /// Copy the populated records into `out`, which the caller must have
    /// already reserved capacity in.
    ///
    /// Takes a caller-owned buffer rather than returning a fresh `Vec`: the
    /// previous `to_vec()` performed a ~1.3 MiB allocation *inside* the
    /// exclusive lock, so every capturing backend blocked on a malloc during
    /// each drain — and an allocation failure in Rust aborts, which from the
    /// postmaster's point of view is a background-worker crash and a
    /// cluster-wide restart.
    fn take_recs_into(&mut self, out: &mut Vec<Rec>) -> u64 {
        let n = self.len as usize;
        debug_assert!(out.capacity() >= n, "caller must reserve before locking");
        out.clear();
        out.extend_from_slice(&self.recs[..n]);
        self.len = 0;
        self.last_drain_epoch = chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0;
        self.dropped_total
    }

    /// Fold one capture's overhead (ns) into the accumulator. Saturating so a
    /// pathological outlier can never wrap the sums. Pure logic, no locking.
    fn record_overhead(&mut self, ns: u64) {
        self.ovh_count += 1;
        self.ovh_sum_ns = self.ovh_sum_ns.saturating_add(ns);
        self.ovh_sumsq_ns = self
            .ovh_sumsq_ns
            .saturating_add((ns as u128) * (ns as u128));
        if ns < self.ovh_min_ns {
            self.ovh_min_ns = ns;
        }
        if ns > self.ovh_max_ns {
            self.ovh_max_ns = ns;
        }
    }

    /// Clear the overhead accumulator. Pure logic, no locking.
    fn reset_overhead(&mut self) {
        self.ovh_count = 0;
        self.ovh_sum_ns = 0;
        self.ovh_sumsq_ns = 0;
        self.ovh_min_ns = u64::MAX;
        self.ovh_max_ns = 0;
    }

    /// `(count, sum_ns, sumsq_ns, min_ns, max_ns)` — `min_ns` is 0 when empty.
    fn overhead_snapshot(&self) -> (u64, u64, u128, u64, u64) {
        let min = if self.ovh_count == 0 {
            0
        } else {
            self.ovh_min_ns
        };
        (
            self.ovh_count,
            self.ovh_sum_ns,
            self.ovh_sumsq_ns,
            min,
            self.ovh_max_ns,
        )
    }
}

/// Record one capture's ExecutorEnd overhead (ns) — hot path, brief lock.
pub fn record_overhead(ns: u64) {
    RING.exclusive().record_overhead(ns);
}

/// Reset just the self-overhead accumulator (leaves the cumulative ring counters).
pub fn reset_overhead() {
    RING.exclusive().reset_overhead();
}

/// Snapshot of the overhead accumulator: `(count, sum_ns, sumsq_ns, min_ns, max_ns)`.
pub fn overhead_stats() -> (u64, u64, u128, u64, u64) {
    RING.share().overhead_snapshot()
}

/// Capacity of the ring (slots).
pub const fn capacity() -> usize {
    RING_CAP
}

/// Snapshot of the ring counters:
/// (pending, captured_total, dropped_total, last_drain_epoch).
pub fn stats() -> (u32, u64, u64, f64) {
    let ring = RING.share();
    (
        ring.len,
        ring.captured_total,
        ring.dropped_total + DROPPED_EARLY.get().load(Ordering::Relaxed),
        ring.last_drain_epoch,
    )
}

/// Cumulative captures discarded because they came from another database.
pub fn foreign_total() -> u64 {
    FOREIGN.get().load(Ordering::Relaxed)
}

/// Drain the pending records that belong to the CALLER's database (cold path,
/// in the worker). Returns the captures for `MyDatabaseId`, the cumulative
/// dropped count (the worker computes the per-cycle delta), and the number of
/// records skipped because they were captured in a different database.
///
/// The ring is process-global and `plansight.capture_mode` is superuser-settable
/// per session, so backends in any database can push here; the drainer can only
/// persist into the one database it is connected to (and where the extension is
/// installed). Filtering on `db_oid == MyDatabaseId` keeps one database's SQL /
/// plan text from being written into another's `plansight.statements`
/// (cross-tenant leak) and avoids a whole batch being lost when the extension is
/// absent in the drainer's database. Foreign-database records cannot be
/// persisted by this single worker, so they are dropped (and counted) rather
/// than requeued — requeuing would let them accumulate and overflow the ring.
pub fn drain() -> (Vec<Capture>, u64, u64) {
    // Hold the exclusive lock only long enough to memcpy the populated records
    // out; build the owned `Capture`s (heap allocation + UTF-8 decode) after
    // releasing it, so a drain never blocks the hot-path `push`.
    //
    // The destination buffer is allocated (and reserved) *before* the lock is
    // taken, so the critical section contains no allocator call at all.
    let mut recs: Vec<Rec> = Vec::with_capacity(RING_CAP);
    let dropped = {
        let mut ring = RING.exclusive();
        let dropped = ring.take_recs_into(&mut recs);
        PENDING.get().store(0, Ordering::Relaxed);
        LAST_DRAIN_MS.get().store(now_ms(), Ordering::Relaxed);
        dropped + DROPPED_EARLY.get().load(Ordering::Relaxed)
    };
    // SAFETY: reading the `MyDatabaseId` global. Valid once this backend/worker
    // is connected to a database (the worker connects before its first drain).
    let my_db = unsafe { pg_sys::MyDatabaseId };
    let mut foreign = 0u64;
    let out = recs
        .iter()
        .filter(|r| {
            let keep = r.db_oid == my_db;
            if !keep {
                foreign += 1;
            }
            keep
        })
        .map(|r| Capture {
            timestamp: epoch_to_utc(r.epoch_secs),
            duration_ms: r.duration_ms,
            query_text: String::from_utf8_lossy(&r.sql[..r.sql_len as usize]).into_owned(),
            plan_text: String::from_utf8_lossy(&r.plan[..r.plan_len as usize]).into_owned(),
            query_id: r.query_id,
        })
        .collect();
    FOREIGN.get().fetch_add(foreign, Ordering::Relaxed);
    (out, dropped, foreign)
}

fn epoch_to_utc(secs: f64) -> chrono::DateTime<chrono::Utc> {
    let micros = (secs * 1_000_000.0) as i64;
    chrono::DateTime::from_timestamp_micros(micros).unwrap_or_else(chrono::Utc::now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_ring() -> Box<Ring> {
        // `Ring` is ~1.3 MiB (a big fixed Rec array), so `Box::new(Ring::default())`
        // builds it as a stack temporary that can overflow a test thread's stack.
        // Allocate zeroed on the heap instead — an all-zero Ring matches Default
        // except `ovh_min_ns`, which we set explicitly.
        let mut r = unsafe { Box::<Ring>::new_zeroed().assume_init() };
        r.ovh_min_ns = u64::MAX;
        r
    }

    // A stand-in database OID for the pure-logic push_rec/take_recs tests, which
    // never exercise the `MyDatabaseId` filtering in `drain`.
    const TEST_DB: pg_sys::Oid = pg_sys::Oid::INVALID;

    #[test]
    fn push_then_take_round_trips() {
        let mut r = empty_ring();
        r.push_rec(1.5, 2.0, 42, TEST_DB, b"select 1", b"Seq Scan");
        r.push_rec(3.0, 4.0, 0, TEST_DB, b"select 2", b"Index Scan");
        let mut recs = Vec::with_capacity(RING_CAP);
        let dropped = r.take_recs_into(&mut recs);
        assert_eq!(dropped, 0);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].query_id, 42);
        assert_eq!(recs[0].db_oid, TEST_DB);
        assert_eq!(&recs[0].sql[..recs[0].sql_len as usize], b"select 1");
        assert_eq!(&recs[1].plan[..recs[1].plan_len as usize], b"Index Scan");
        // Draining resets length.
        r.take_recs_into(&mut recs);
        assert_eq!(recs.len(), 0);
    }

    #[test]
    fn overflow_drops_and_counts() {
        let mut r = empty_ring();
        for _ in 0..(RING_CAP + 10) {
            r.push_rec(0.0, 0.0, 0, TEST_DB, b"q", b"p");
        }
        let mut recs = Vec::with_capacity(RING_CAP);
        let dropped = r.take_recs_into(&mut recs);
        assert_eq!(recs.len(), RING_CAP, "ring holds at most RING_CAP records");
        assert_eq!(dropped, 10, "excess pushes are counted as drops");
    }

    #[test]
    fn early_drain_needs_a_half_full_ring_and_a_pause() {
        assert!(!early_drain_due(WAKE_AT - 1, 200_000, 100_000));
        assert!(early_drain_due(WAKE_AT, 200_000, 100_000));
        assert!(!early_drain_due(WAKE_AT, 100_500, 100_000), "too soon");
        assert!(
            !early_drain_due(WAKE_AT, 99_000, 100_000),
            "clock went back"
        );
    }

    #[test]
    fn overhead_accumulates_and_resets() {
        let mut r = empty_ring();
        assert_eq!(r.overhead_snapshot(), (0, 0, 0, 0, 0));
        r.record_overhead(100);
        r.record_overhead(300);
        let (count, sum, sumsq, min, max) = r.overhead_snapshot();
        assert_eq!((count, sum, min, max), (2, 400, 100, 300));
        assert_eq!(sumsq, 100u128 * 100 + 300 * 300); // for stddev
        r.reset_overhead();
        assert_eq!(r.overhead_snapshot(), (0, 0, 0, 0, 0), "reset clears it");
    }

    #[test]
    fn truncates_oversized_text_to_caps() {
        let mut r = empty_ring();
        let big_sql = vec![b'x'; SQL_CAP + 500];
        let big_plan = vec![b'y'; PLAN_CAP + 500];
        r.push_rec(0.0, 0.0, 0, TEST_DB, &big_sql, &big_plan);
        let mut recs = Vec::with_capacity(RING_CAP);
        let _ = r.take_recs_into(&mut recs);
        assert_eq!(recs[0].sql_len as usize, SQL_CAP);
        assert_eq!(recs[0].plan_len as usize, PLAN_CAP);
    }

    #[test]
    fn drift_reset_gen_increments_atomically() {
        assert!(!is_available());
        let r = empty_ring();
        assert_eq!(r.drift_reset_gen.load(Ordering::Acquire), 0);
        r.drift_reset_gen.fetch_add(1, Ordering::AcqRel);
        assert_eq!(r.drift_reset_gen.load(Ordering::Acquire), 1);
    }
}
