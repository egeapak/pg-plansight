/* pg_plansight 0.2.0 -> 0.3.0
 *
 * Adds online multivariate drift detection: `plansight.query_drift` table,
 * `query_drift_score_idx` index, and `plansight.drifting_queries` view.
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
