/* pg_plansight 0.2.0 -> 0.3.0
 *
 * Adds incremental-pull and archival support to plansight.statements:
 *   - `updated_at` column (monotonically refreshed on every UPSERT)
 *   - `statements_updated_at_idx` for keyset-paginated incremental Parquet pulls
 *   - `statements_last_seen_idx` for inactive-statement archival scans
 *   - `plansight_prune_histogram(timestamptz)` and
 *     `plansight_prune_statements(timestamptz)` privileged pruning helpers
 */

ALTER TABLE plansight.statements
    ADD COLUMN IF NOT EXISTS updated_at timestamptz NOT NULL DEFAULT now();

CREATE INDEX IF NOT EXISTS statements_updated_at_idx
    ON plansight.statements (updated_at, database, fingerprint);

CREATE INDEX IF NOT EXISTS statements_last_seen_idx
    ON plansight.statements (last_seen);

CREATE OR REPLACE FUNCTION plansight_prune_histogram(older_than timestamptz) RETURNS bigint
    LANGUAGE plpgsql
    AS $$
    DECLARE
        deleted_count bigint;
    BEGIN
        DELETE FROM plansight.query_histogram WHERE bucket < older_than;
        GET DIAGNOSTICS deleted_count = ROW_COUNT;
        RETURN deleted_count;
    END;
    $$;

CREATE OR REPLACE FUNCTION plansight_prune_statements(inactive_before timestamptz) RETURNS bigint
    LANGUAGE plpgsql
    AS $$
    DECLARE
        deleted_count bigint;
    BEGIN
        DELETE FROM plansight.statements WHERE last_seen < inactive_before;
        GET DIAGNOSTICS deleted_count = ROW_COUNT;
        RETURN deleted_count;
    END;
    $$;

REVOKE ALL ON FUNCTION plansight_prune_histogram(timestamptz) FROM PUBLIC;
REVOKE ALL ON FUNCTION plansight_prune_statements(timestamptz) FROM PUBLIC;
