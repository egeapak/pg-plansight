/* pg_plansight 0.2.0 -> 0.3.0
 *
 * Adds online multivariate drift detection: `plansight.query_drift` table,
 * `query_drift_score_idx` index, and `plansight.drifting_queries` view.
 * Adds the parse markers to `plansight.ingest_offset`, and stops PUBLIC from
 * calling `plansight_format` and `plansight_fingerprint`.
 * Adds `foreign_total` to `plansight_capture_stats()` and `plansight.metrics_capture`.
 * Runs the install-time configuration check, as every update does.
 */

-- ---------------------------------------------------------------------------
-- Online multivariate drift detection: per-(fingerprint, database) autoencoder
-- state and latest calibrated drift score, updated outside the executor hot
-- path during background-worker and manual-ingest persistence.
-- ---------------------------------------------------------------------------

CREATE TABLE plansight.query_drift (
    fingerprint text             NOT NULL,
    database    text             NOT NULL,
    drift_score double precision NOT NULL DEFAULT 0.0,
    top_feature text             NOT NULL DEFAULT 'log_mean_ms',
    n_updates   bigint           NOT NULL DEFAULT 0,
    model_blob  bytea            NOT NULL,
    updated_at  timestamptz      NOT NULL DEFAULT now(),
    PRIMARY KEY (fingerprint, database),
    CONSTRAINT query_drift_fingerprint_fkey
        FOREIGN KEY (fingerprint, database)
        REFERENCES plansight.statements (fingerprint, database) ON DELETE CASCADE
);

CREATE INDEX query_drift_score_idx ON plansight.query_drift (drift_score DESC);

-- Queries ranked by online multivariate drift score (highest drift first),
-- joining per-query summary statistics with the latest autoencoder drift state.
CREATE VIEW plansight.drifting_queries AS
SELECT
    s.fingerprint,
    s.database,
    s.query_id,
    s.normalized_query,
    s.calls,
    s.mean_time_ms,
    s.max_time_ms,
    s.stddev_time_ms,
    s.cv,
    s.slo_breach_pct,
    d.drift_score,
    d.top_feature,
    d.n_updates,
    d.updated_at AS drift_updated_at,
    s.last_seen,
    s.plan_analysis
FROM plansight.statements_summary s
JOIN plansight.query_drift d
  ON d.fingerprint = s.fingerprint AND d.database = s.database
ORDER BY d.drift_score DESC;

-- Set while the worker parses, cleared with the result. A worker that starts
-- and finds them knows that the previous one died there.
ALTER TABLE plansight.ingest_offset
    ADD COLUMN attempt_end       bigint,
    ADD COLUMN attempt_entry_end bigint;

-- These run the SQL parser on arbitrary input inside the server process.
REVOKE ALL ON FUNCTION plansight_format(text) FROM PUBLIC;
REVOKE ALL ON FUNCTION plansight_fingerprint(text) FROM PUBLIC;

-- plansight_capture_stats() gains foreign_total. The result type of a function
-- cannot change in place, and plansight.metrics_capture depends on it.
DROP VIEW plansight.metrics_capture;
DROP FUNCTION plansight_capture_stats();
CREATE FUNCTION plansight_capture_stats() RETURNS TABLE (
    capture_mode       text,
    sample_rate        double precision,
    min_duration_ms    double precision,
    synchronous        boolean,
    ring_capacity      bigint,
    ring_pending       bigint,
    captured_total     bigint,
    dropped_total      bigint,
    last_drain_epoch   double precision,
    overhead_calls     bigint,
    overhead_mean_us   double precision,
    overhead_min_us    double precision,
    overhead_max_us    double precision,
    overhead_stddev_us double precision,
    foreign_total      bigint
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'plansight_capture_stats_wrapper';
CREATE VIEW plansight.metrics_capture AS
SELECT * FROM plansight_capture_stats();
GRANT SELECT ON plansight.metrics_capture TO pg_read_all_stats;

-- Install-time configuration check (CREATE EXTENSION and ALTER EXTENSION UPDATE):
-- findings reach the client as WARNING or NOTICE. They never fail the statement: a
-- setting can be fixed afterwards, but a failed CREATE EXTENSION breaks a restore
-- into another database. The same findings are available from plansight_check().
DO $plansight_check$
DECLARE
    finding record;
BEGIN
    FOR finding IN SELECT severity, category, message FROM plansight_check() LOOP
        IF finding.severity IN ('error', 'warning') THEN
            RAISE WARNING 'pg_plansight: %: %', finding.category, finding.message;
        ELSIF finding.severity = 'info' THEN
            RAISE NOTICE 'pg_plansight: %: %', finding.category, finding.message;
        END IF;
    END LOOP;
END
$plansight_check$;
