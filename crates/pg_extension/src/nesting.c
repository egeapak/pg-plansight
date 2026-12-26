/*
 * The executor hooks, in C: nesting tracking and the frames around capture.
 *
 * WHY THIS IS NOT RUST
 * --------------------
 * These hooks sit directly on the executor's error path: every ERROR a
 * statement raises (unique violation, check constraint, division by zero, ...)
 * unwinds through ExecutorRun, and an error while a plan starts or shuts down
 * unwinds through ExecutorStart or ExecutorEnd. For those two, the capture work
 * itself is Rust, called before or after the chained hook but never around it.
 *
 * pgrx cannot carry a PostgreSQL error across a Rust frame without losing
 * information. `#[pg_guard]` expands to `pgrx_extern_c_guard`, which catches
 * the longjmp-turned-panic and re-raises it with `do_ereport`; the payload it
 * re-raises from was produced by `CopyErrorData`, which preserves only
 * elevel, sqlerrcode, message, domain, detail, hint, funcname, filename and
 * lineno. Everything else in ErrorData is dropped — including
 * `constraint_name`, `table_name`, `schema_name`, `column_name`,
 * `datatype_name` and `cursorpos`.
 *
 * Measured on PostgreSQL 16 with the extension merely present in
 * shared_preload_libraries (capture_mode did not matter):
 *
 *   without pg_plansight            with pg_plansight (Rust hooks)
 *   ---------------------------     ------------------------------
 *   ERROR:  23505: duplicate key    ERROR:  23505: duplicate key
 *   DETAIL: Key (i)=(1) exists.     DETAIL: Key (i)=(1) exists.
 *   SCHEMA NAME:  public            (absent)
 *   TABLE NAME:   t                 (absent)
 *   CONSTRAINT NAME: t_pkey         (absent)
 *
 * Every driver and ORM that dispatches on constraint name (Rails
 * ActiveRecord::RecordNotUnique#constraint, SQLAlchemy, sqlx, node-pg
 * err.constraint) silently falls into its generic branch — cluster-wide, for
 * every database, whether or not anything is being captured.
 *
 * PG_TRY/PG_CATCH here does what pg_stat_statements does: on error the CATCH
 * block runs and PG_RE_THROW() resumes the *original* longjmp with the original
 * ErrorData untouched. No copy, no loss. (CATCH + rethrow rather than
 * PG_FINALLY, which PostgreSQL 12 lacks.)
 *
 * The counter is deliberately kept here too, rather than in a Rust
 * thread_local, so that decrementing it is part of the same PG_TRY and
 * cannot be skipped.
 */

#include "postgres.h"
#include "executor/executor.h"
#include "executor/instrument.h"

static int plansight_nesting_level = 0;

/* The capture work, in hook.rs. */
typedef uint32 (*plansight_start_before_fn) (QueryDesc *queryDesc, int eflags);
typedef void (*plansight_start_after_fn) (QueryDesc *queryDesc, uint32 decision);
typedef void (*plansight_end_before_fn) (QueryDesc *queryDesc);

static plansight_start_before_fn plansight_start_before = NULL;
static plansight_start_after_fn plansight_start_after = NULL;
static plansight_end_before_fn plansight_end_before = NULL;

static ExecutorStart_hook_type plansight_prev_ExecutorStart = NULL;
static ExecutorEnd_hook_type plansight_prev_ExecutorEnd = NULL;

static ExecutorRun_hook_type plansight_prev_ExecutorRun = NULL;
static ExecutorFinish_hook_type plansight_prev_ExecutorFinish = NULL;

static void
plansight_ExecutorStart(QueryDesc *queryDesc, int eflags)
{
	/* On the C stack, so statements that start in between cannot mix it up. */
	uint32		decision = plansight_start_before(queryDesc, eflags);

	if (plansight_prev_ExecutorStart)
		plansight_prev_ExecutorStart(queryDesc, eflags);
	else
		standard_ExecutorStart(queryDesc, eflags);

	plansight_start_after(queryDesc, decision);
}

static void
plansight_ExecutorEnd(QueryDesc *queryDesc)
{
	plansight_end_before(queryDesc);

	if (plansight_prev_ExecutorEnd)
		plansight_prev_ExecutorEnd(queryDesc);
	else
		standard_ExecutorEnd(queryDesc);
}

/*
 * PostgreSQL 18 dropped ExecutorRun's `execute_once` parameter.
 */
#if PG_VERSION_NUM >= 180000
static void
plansight_ExecutorRun(QueryDesc *queryDesc, ScanDirection direction, uint64 count)
{
	plansight_nesting_level++;
	PG_TRY();
	{
		if (plansight_prev_ExecutorRun)
			plansight_prev_ExecutorRun(queryDesc, direction, count);
		else
			standard_ExecutorRun(queryDesc, direction, count);
	}
	PG_CATCH();
	{
		plansight_nesting_level--;
		PG_RE_THROW();
	}
	PG_END_TRY();
	plansight_nesting_level--;
}
#else
static void
plansight_ExecutorRun(QueryDesc *queryDesc, ScanDirection direction, uint64 count,
					  bool execute_once)
{
	plansight_nesting_level++;
	PG_TRY();
	{
		if (plansight_prev_ExecutorRun)
			plansight_prev_ExecutorRun(queryDesc, direction, count, execute_once);
		else
			standard_ExecutorRun(queryDesc, direction, count, execute_once);
	}
	PG_CATCH();
	{
		plansight_nesting_level--;
		PG_RE_THROW();
	}
	PG_END_TRY();
	plansight_nesting_level--;
}
#endif

/*
 * Triggers and deferred constraint checks fire during ExecutorFinish and can
 * execute nested queries, so it counts as nesting too.
 */
static void
plansight_ExecutorFinish(QueryDesc *queryDesc)
{
	plansight_nesting_level++;
	PG_TRY();
	{
		if (plansight_prev_ExecutorFinish)
			plansight_prev_ExecutorFinish(queryDesc);
		else
			standard_ExecutorFinish(queryDesc);
	}
	PG_CATCH();
	{
		plansight_nesting_level--;
		PG_RE_THROW();
	}
	PG_END_TRY();
	plansight_nesting_level--;
}

/*
 * Chain the executor hooks. Called from _PG_init (Rust) while
 * shared_preload_libraries is being processed, so no locking is needed.
 */
void
plansight_install_executor_hooks(plansight_start_before_fn start_before,
								 plansight_start_after_fn start_after,
								 plansight_end_before_fn end_before)
{
	plansight_start_before = start_before;
	plansight_start_after = start_after;
	plansight_end_before = end_before;

	plansight_prev_ExecutorStart = ExecutorStart_hook;
	ExecutorStart_hook = plansight_ExecutorStart;

	plansight_prev_ExecutorEnd = ExecutorEnd_hook;
	ExecutorEnd_hook = plansight_ExecutorEnd;

	plansight_prev_ExecutorRun = ExecutorRun_hook;
	ExecutorRun_hook = plansight_ExecutorRun;

	plansight_prev_ExecutorFinish = ExecutorFinish_hook;
	ExecutorFinish_hook = plansight_ExecutorFinish;
}

int
plansight_nesting_level_get(void)
{
	return plansight_nesting_level;
}

/*
 * Belt-and-braces reset at transaction end. The CATCH block already balances the
 * counter on the error path; this covers a longjmp that escapes the executor
 * entirely (e.g. from a co-loaded hook that does not restore it).
 */
void
plansight_nesting_level_reset(void)
{
	plansight_nesting_level = 0;
}

#if PG_VERSION_NUM >= 190000
/*
 * PostgreSQL 19 replaced QueryDesc->totaltime (double seconds) with
 * QueryDesc->query_instr->total (instr_time platform ticks). Convert via the
 * server's own INSTR_TIME_GET_MILLISEC macro so platform tick scaling (e.g.
 * TSC on x86_64) is always exact.
 */
double
plansight_query_instr_ms(const QueryDesc *queryDesc)
{
	if (queryDesc == NULL || queryDesc->query_instr == NULL)
		return 0.0;
	return INSTR_TIME_GET_MILLISEC(queryDesc->query_instr->total);
}
#endif
