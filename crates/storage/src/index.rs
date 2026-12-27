//! SQLite FTS5 + B-tree searchable index builder for `.plansight` bundles.

use crate::bundle::{BundleReader, StatementRecord, deserialize_plan_analysis};
use crate::manifest::INDEX_FILENAME;
use crate::plan_shape::extract_plan_facets;
use anyhow::{Context, Result};
use pg_plansight_core::analysis::Severity;
use pg_plansight_core::sql_analysis::QueryMetadata;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

/// Schema version stored in `PRAGMA user_version` of `index.sqlite`.
pub const INDEX_SCHEMA_VERSION: i32 = 1;

const SCHEMA_SQL: &str = r#"
CREATE TABLE snapshots (
    snapshot_id       INTEGER PRIMARY KEY,
    name              TEXT NOT NULL,
    source_path       TEXT NOT NULL,
    format_ver        INTEGER NOT NULL,
    content_signature TEXT NOT NULL,
    period_start      INTEGER NOT NULL,
    period_end        INTEGER NOT NULL,
    query_count       INTEGER NOT NULL,
    exec_count        INTEGER NOT NULL,
    redacted          INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE query_groups (
    id                 INTEGER PRIMARY KEY,
    snapshot_id        INTEGER NOT NULL REFERENCES snapshots(snapshot_id),
    group_key          TEXT NOT NULL,
    fingerprint        TEXT NOT NULL,
    database           TEXT NOT NULL,
    operation          TEXT,
    classification     TEXT,
    normalized_preview TEXT NOT NULL,
    plan_shape_hash    INTEGER NOT NULL,
    calls              INTEGER NOT NULL,
    total_ms           REAL NOT NULL,
    min_ms             REAL NOT NULL,
    mean_ms            REAL NOT NULL,
    max_ms             REAL NOT NULL,
    std_dev_ms         REAL NOT NULL,
    p50_ms             REAL NOT NULL,
    p95_ms             REAL NOT NULL,
    p99_ms             REAL NOT NULL,
    slo_breaches       INTEGER NOT NULL DEFAULT 0,
    min_ts             INTEGER NOT NULL,
    max_ts             INTEGER NOT NULL,
    complexity_score   REAL,
    complexity_class   TEXT,
    regression_status  TEXT,
    highest_severity   INTEGER NOT NULL DEFAULT 0,
    finding_count      INTEGER NOT NULL DEFAULT 0,
    pq_row_group       INTEGER NOT NULL,
    pq_row_offset      INTEGER NOT NULL,
    UNIQUE(snapshot_id, group_key)
);

CREATE INDEX idx_qg_snap_calls   ON query_groups(snapshot_id, calls DESC, id);
CREATE INDEX idx_qg_snap_mean    ON query_groups(snapshot_id, mean_ms DESC, id);
CREATE INDEX idx_qg_snap_total   ON query_groups(snapshot_id, total_ms DESC, id);
CREATE INDEX idx_qg_snap_p99     ON query_groups(snapshot_id, p99_ms DESC, id);
CREATE INDEX idx_qg_snap_max     ON query_groups(snapshot_id, max_ms DESC, id);
CREATE INDEX idx_qg_snap_min     ON query_groups(snapshot_id, min_ms DESC, id);
CREATE INDEX idx_qg_snap_stddev  ON query_groups(snapshot_id, std_dev_ms DESC, id);
CREATE INDEX idx_qg_snap_slo     ON query_groups(snapshot_id, slo_breaches DESC, id);
CREATE INDEX idx_qg_snap_db_mean ON query_groups(snapshot_id, database, mean_ms DESC);
CREATE INDEX idx_qg_snap_sev     ON query_groups(snapshot_id, highest_severity DESC, mean_ms DESC);
CREATE INDEX idx_qg_snap_fp      ON query_groups(snapshot_id, database, fingerprint);
CREATE INDEX idx_qg_snap_time    ON query_groups(snapshot_id, min_ts, max_ts);

CREATE TABLE query_tables (
    query_id    INTEGER NOT NULL REFERENCES query_groups(id),
    schema_name TEXT NOT NULL DEFAULT '',
    table_name  TEXT NOT NULL,
    access_type TEXT NOT NULL
);
CREATE INDEX idx_qt_table ON query_tables(table_name, query_id);

CREATE TABLE query_indexes (
    query_id   INTEGER NOT NULL REFERENCES query_groups(id),
    index_name TEXT NOT NULL
);
CREATE INDEX idx_qi_index ON query_indexes(index_name, query_id);

CREATE TABLE query_plan_nodes (
    query_id  INTEGER NOT NULL REFERENCES query_groups(id),
    node_type TEXT NOT NULL
);
CREATE INDEX idx_qpn_node ON query_plan_nodes(node_type, query_id);

CREATE TABLE query_findings (
    query_id     INTEGER NOT NULL REFERENCES query_groups(id),
    analyzer     TEXT NOT NULL,
    finding_type TEXT NOT NULL,
    severity     INTEGER NOT NULL
);
CREATE INDEX idx_qf_type_sev ON query_findings(finding_type, severity, query_id);

CREATE TABLE hourly_rollups (
    query_id  INTEGER NOT NULL REFERENCES query_groups(id),
    hour_ts   INTEGER NOT NULL,
    calls     INTEGER NOT NULL,
    total_ms  REAL NOT NULL,
    min_ms    REAL NOT NULL,
    max_ms    REAL NOT NULL,
    PRIMARY KEY (query_id, hour_ts)
) WITHOUT ROWID;
CREATE INDEX idx_hr_hour ON hourly_rollups(hour_ts, query_id);

CREATE VIRTUAL TABLE query_fts USING fts5(
    normalized_query,
    raw_query,
    tables_text,
    indexes_text,
    plan_nodes_text,
    findings_text,
    database,
    fingerprint,
    tokenize = "unicode61 tokenchars '_$'"
);
"#;

/// Map core analysis [`Severity`] to a numeric rank for fast SQLite filtering.
///
/// 0 = None, 1 = Info, 2 = Low, 3 = Medium, 4 = High, 5 = Critical.
pub fn severity_rank(sev: &Severity) -> u8 {
    match sev {
        Severity::Low => 2,
        Severity::Medium => 3,
        Severity::High => 4,
        Severity::Critical => 5,
    }
}

/// Parse a user-facing severity label (e.g. `critical`, `high`, `warn`, `info`)
/// into its numeric rank.
pub fn parse_severity_rank(s: &str) -> Option<u8> {
    match s.trim().to_ascii_lowercase().as_str() {
        "info" => Some(1),
        "low" => Some(2),
        "medium" | "med" | "warn" | "warning" => Some(3),
        "high" => Some(4),
        "critical" | "crit" | "error" => Some(5),
        _ => None,
    }
}

/// Human-readable label for a severity rank.
pub fn severity_label(rank: u8) -> &'static str {
    match rank {
        5 => "Critical",
        4 => "High",
        3 => "Medium",
        2 => "Low",
        1 => "Info",
        _ => "None",
    }
}

/// Ensure `index.sqlite` exists inside `bundle.dir()` and matches the current
/// bundle content signature, rebuilding it atomically if absent, stale, or
/// when `force_rebuild` is true.
pub fn ensure_index(bundle: &BundleReader, force_rebuild: bool) -> Result<PathBuf> {
    let idx_path = bundle.dir().join(INDEX_FILENAME);
    let expected_sig = bundle.manifest().content_signature();

    if !force_rebuild && idx_path.is_file() && is_index_fresh(&idx_path, &expected_sig) {
        return Ok(idx_path);
    }

    build_index(bundle, &idx_path)?;
    Ok(idx_path)
}

fn is_index_fresh(idx_path: &Path, expected_sig: &str) -> bool {
    let Ok(conn) = Connection::open(idx_path) else {
        return false;
    };
    let ver: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    if ver != INDEX_SCHEMA_VERSION {
        return false;
    }
    let sig: Option<String> = conn
        .query_row(
            "SELECT content_signature FROM snapshots WHERE snapshot_id = 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    sig.as_deref() == Some(expected_sig)
}

/// Build `index.sqlite` atomically from the canonical Parquet files in `bundle`.
pub fn build_index(bundle: &BundleReader, target_path: &Path) -> Result<()> {
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_path = target_path.with_extension(format!("sqlite.tmp-{}-{seq}", std::process::id()));
    if tmp_path.exists() {
        let _ = fs::remove_file(&tmp_path);
    }

    let build_res = (|| -> Result<()> {
        let mut conn = Connection::open(&tmp_path)
            .with_context(|| format!("creating temp index {}", tmp_path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = OFF;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;",
        )?;
        conn.execute_batch(SCHEMA_SQL)
            .context("initializing index.sqlite schema (ensure SQLite FTS5 is enabled)")?;

        let manifest = bundle.manifest();
        let statements = bundle.read_statements_with_locators()?;
        let histograms = bundle.read_histograms()?;

        let tx = conn.transaction()?;

        let snap_name = bundle
            .dir()
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("snapshot");
        tx.execute(
            "INSERT INTO snapshots (
                snapshot_id, name, source_path, format_ver, content_signature,
                period_start, period_end, query_count, exec_count, redacted
            ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                snap_name,
                // The path can name a person or a customer.
                if manifest.redacted {
                    String::new()
                } else {
                    bundle.dir().display().to_string()
                },
                manifest.format_version as i64,
                manifest.content_signature(),
                manifest.analysis_period.start.timestamp_micros(),
                manifest.analysis_period.end.timestamp_micros(),
                manifest.query_count as i64,
                manifest.execution_count as i64,
                i64::from(manifest.redacted),
            ],
        )?;

        let mut insert_qg = tx.prepare_cached(
            "INSERT INTO query_groups (
                snapshot_id, group_key, fingerprint, database, operation, classification,
                normalized_preview, plan_shape_hash,
                calls, total_ms, min_ms, mean_ms, max_ms, std_dev_ms,
                p50_ms, p95_ms, p99_ms, slo_breaches, min_ts, max_ts,
                complexity_score, complexity_class, regression_status,
                highest_severity, finding_count, pq_row_group, pq_row_offset
            ) VALUES (
                1, ?1, ?2, ?3, ?4, ?5,
                ?6, ?7,
                ?8, ?9, ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18, ?19,
                ?20, ?21, ?22,
                ?23, ?24, ?25, ?26
            )",
        )?;
        let mut insert_table = tx.prepare_cached(
            "INSERT INTO query_tables (query_id, schema_name, table_name, access_type)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut insert_index =
            tx.prepare_cached("INSERT INTO query_indexes (query_id, index_name) VALUES (?1, ?2)")?;
        let mut insert_node = tx
            .prepare_cached("INSERT INTO query_plan_nodes (query_id, node_type) VALUES (?1, ?2)")?;
        let mut insert_finding = tx.prepare_cached(
            "INSERT INTO query_findings (query_id, analyzer, finding_type, severity)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut insert_fts = tx.prepare_cached(
            "INSERT INTO query_fts (
                rowid, normalized_query, raw_query, tables_text, indexes_text,
                plan_nodes_text, findings_text, database, fingerprint
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;

        let mut id_by_key: HashMap<(String, String), i64> =
            HashMap::with_capacity(statements.len());

        for (rec, rg, offset) in &statements {
            let db_str = rec.database.as_deref().unwrap_or("");
            let gk = rec.group_key();

            let norm_text = rec.normalized_query.as_deref().unwrap_or("");
            let preview_src = if !norm_text.is_empty() {
                norm_text
            } else if !manifest.redacted {
                rec.original_query.as_deref().unwrap_or(&rec.fingerprint)
            } else {
                &rec.fingerprint
            };
            let preview = make_preview(preview_src);

            // Extract facets from metadata JSON, plan_analysis JSON, and plan tree.
            let facets = extract_record_facets(rec, manifest.redacted);

            insert_qg.execute(params![
                gk,
                rec.fingerprint,
                db_str,
                rec.operation.as_deref(),
                rec.workload_type.as_deref(),
                preview,
                rec.plan_shape_hash as i64,
                rec.count as i64,
                rec.total_duration_ms,
                rec.min_duration_ms,
                rec.mean_duration_ms,
                rec.max_duration_ms,
                rec.std_dev_ms,
                rec.p50_ms.unwrap_or(rec.mean_duration_ms),
                rec.p95_ms.unwrap_or(rec.max_duration_ms),
                rec.p99_ms.unwrap_or(rec.max_duration_ms),
                rec.slo_breaches.unwrap_or(0),
                rec.min_timestamp.timestamp_micros(),
                rec.max_timestamp.timestamp_micros(),
                rec.complexity_score,
                rec.complexity_class.as_deref(),
                rec.regression_status.as_deref(),
                i64::from(facets.highest_severity),
                facets.finding_count as i64,
                *rg as i64,
                *offset as i64,
            ])?;
            let qid = tx.last_insert_rowid();
            id_by_key.insert((rec.fingerprint.clone(), db_str.to_string()), qid);

            for (schema_name, table_name, access_type) in &facets.tables {
                insert_table.execute(params![qid, schema_name, table_name, access_type])?;
            }
            for idx_name in &facets.indexes {
                insert_index.execute(params![qid, idx_name])?;
            }
            for node_type in &facets.plan_nodes {
                insert_node.execute(params![qid, node_type])?;
            }
            for (analyzer, ftype, sev) in &facets.findings {
                insert_finding.execute(params![qid, analyzer, ftype, i64::from(*sev)])?;
            }

            let raw_fts = if manifest.redacted {
                ""
            } else {
                rec.original_query.as_deref().unwrap_or("")
            };
            insert_fts.execute(params![
                qid,
                norm_text,
                raw_fts,
                facets.tables_text,
                facets.indexes_text,
                facets.plan_nodes_text,
                facets.findings_text,
                db_str,
                rec.fingerprint,
            ])?;
        }

        drop(insert_qg);
        drop(insert_table);
        drop(insert_index);
        drop(insert_node);
        drop(insert_finding);
        drop(insert_fts);

        let mut insert_hr = tx.prepare_cached(
            "INSERT INTO hourly_rollups (query_id, hour_ts, calls, total_ms, min_ms, max_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(query_id, hour_ts) DO UPDATE SET
                calls = calls + excluded.calls,
                total_ms = total_ms + excluded.total_ms,
                min_ms = MIN(min_ms, excluded.min_ms),
                max_ms = MAX(max_ms, excluded.max_ms)",
        )?;

        for h in &histograms {
            let db_str = h.database.as_deref().unwrap_or("");
            if let Some(&qid) = id_by_key.get(&(h.fingerprint.clone(), db_str.to_string())) {
                insert_hr.execute(params![
                    qid,
                    h.bucket_start.timestamp_micros(),
                    h.count as i64,
                    h.total_duration_ms,
                    h.min_duration_ms,
                    h.max_duration_ms,
                ])?;
            }
        }
        drop(insert_hr);

        tx.execute_batch(&format!("PRAGMA user_version = {INDEX_SCHEMA_VERSION};"))?;
        tx.commit()?;
        conn.execute_batch("PRAGMA optimize;")?;
        Ok(())
    })();

    match build_res {
        Ok(()) => {
            fs::rename(&tmp_path, target_path).with_context(|| {
                format!(
                    "renaming temp index {} to {}",
                    tmp_path.display(),
                    target_path.display()
                )
            })?;
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

struct ExtractedFacets {
    tables: Vec<(String, String, String)>,
    indexes: BTreeSet<String>,
    plan_nodes: BTreeSet<String>,
    findings: Vec<(String, String, u8)>,
    highest_severity: u8,
    finding_count: u32,
    tables_text: String,
    indexes_text: String,
    plan_nodes_text: String,
    findings_text: String,
}

fn extract_record_facets(rec: &StatementRecord, redacted: bool) -> ExtractedFacets {
    let mut table_set: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut table_names_fts: BTreeSet<String> = BTreeSet::new();
    let mut indexes: BTreeSet<String> = BTreeSet::new();
    let mut plan_nodes: BTreeSet<String> = BTreeSet::new();
    let mut findings: Vec<(String, String, u8)> = Vec::new();
    let mut findings_fts_terms: BTreeSet<String> = BTreeSet::new();

    if let Some(meta_json) = &rec.metadata_json
        && let Ok(meta) = serde_json::from_str::<QueryMetadata>(meta_json)
    {
        for tr in &meta.table_references {
            let schema = tr.schema.clone().unwrap_or_default();
            let access = format!("{:?}", tr.access_type);
            if !schema.is_empty() {
                table_names_fts.insert(format!("{schema}.{}", tr.table));
            }
            table_names_fts.insert(tr.table.clone());
            table_set.insert((schema, tr.table.clone(), access));
        }
    }

    if !redacted
        && let Some(plan_text) = &rec.plan
        && !plan_text.trim().is_empty()
    {
        let pq = rec.to_processed_query(&[], Vec::new());
        let pf = extract_plan_facets(pq.parsed_plan());
        for t in pf.tables {
            table_names_fts.insert(t.clone());
            table_set.insert((String::new(), t, "PlanScan".to_string()));
        }
        indexes.extend(pf.indexes);
        plan_nodes.extend(pf.node_types);
    }

    let mut highest_severity = 0u8;
    let mut finding_count = rec.total_findings.unwrap_or(0);
    if rec.critical_findings.unwrap_or(0) > 0 {
        highest_severity = 5;
    } else if rec.high_findings.unwrap_or(0) > 0 {
        highest_severity = 4;
    }

    if let Some(pa_json) = &rec.plan_analysis_json
        && let Some(engine_res) = deserialize_plan_analysis(pa_json)
    {
        let mut count = 0u32;
        for report in &engine_res.combined_result.reports {
            for f in &report.findings {
                let rank = severity_rank(&f.severity);
                highest_severity = highest_severity.max(rank);
                count += 1;
                let ftype = format!("{:?}", f.finding_type);
                findings_fts_terms.insert(ftype.clone());
                if !redacted {
                    findings_fts_terms.insert(f.title.clone());
                }
                findings.push((report.analyzer_name.clone(), ftype, rank));
            }
        }
        if count > 0 {
            finding_count = count;
        }
    }

    let tables_text = table_names_fts.into_iter().collect::<Vec<_>>().join(" ");
    let indexes_text = indexes.iter().cloned().collect::<Vec<_>>().join(" ");
    let plan_nodes_text = plan_nodes.iter().cloned().collect::<Vec<_>>().join(" ");
    let findings_text = findings_fts_terms.into_iter().collect::<Vec<_>>().join(" ");

    ExtractedFacets {
        tables: table_set.into_iter().collect(),
        indexes,
        plan_nodes,
        findings,
        highest_severity,
        finding_count,
        tables_text,
        indexes_text,
        plan_nodes_text,
        findings_text,
    }
}

fn make_preview(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len().min(240));
    let mut prev_ws = false;
    for ch in sql.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
        if out.len() >= 240 {
            break;
        }
    }
    out.trim_end().to_string()
}

/// Sanitize a free-text query string into an FTS5 `MATCH` expression so arbitrary
/// user punctuation (`:`, `"`, `-`, `(`, `*`) never causes an FTS5 syntax error.
pub fn build_fts5_match(terms: &[String]) -> Option<String> {
    let parts: Vec<String> = terms
        .iter()
        .filter_map(|t| {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                return None;
            }
            let escaped = trimmed.replace('"', "\"\"");
            Some(format!("\"{escaped}\"*"))
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" AND "))
    }
}
