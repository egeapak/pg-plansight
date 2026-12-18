/* pg_plansight 0.2.0 -> 0.3.0
 *
 * Adds online multivariate drift detection: `plansight.query_drift` table,
 * `query_drift_score_idx` index, and `plansight.drifting_queries` view.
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

-- Install-time configuration check (CREATE EXTENSION and ALTER EXTENSION UPDATE):
-- warnings and info reach the client as WARNING / NOTICE, and an error-level
-- finding (capture is enabled but cannot work) aborts the statement. The same
-- findings are available later from plansight_check().
DO $plansight_check$
DECLARE
    finding record;
    problems text := '';
BEGIN
    FOR finding IN SELECT severity, category, message FROM plansight_check() LOOP
        IF finding.severity = 'error' THEN
            problems := problems || E'\n  - ' || finding.category || ': ' || finding.message;
        ELSIF finding.severity = 'warning' THEN
            RAISE WARNING 'pg_plansight: %: %', finding.category, finding.message;
        ELSIF finding.severity = 'info' THEN
            RAISE NOTICE 'pg_plansight: %: %', finding.category, finding.message;
        END IF;
    END LOOP;
    IF problems <> '' THEN
        RAISE EXCEPTION 'pg_plansight: configuration errors:%', problems
            USING HINT = 'Fix the settings above (see plansight_check()) and retry.';
    END IF;
END
$plansight_check$;
