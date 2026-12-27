//! Storage-backed `QueryStore` abstraction for TUI and CLI analytics.
//!
//! Provides three backends:
//! - [`InMemoryQueryStore`]: wraps `HashMap<String, ProcessedQuery>` for live log
//!   parsing and legacy JSON imports.
//! - [`IndexedParquetStore`]: queries `index.sqlite` (FTS5 + B-tree) in <2 ms and
//!   hydrates individual plans lazily from `statements.parquet` (single row group).
//! - [`DiffQueryStore`]: attaches baseline and target `index.sqlite` databases to
//!   compute cross-snapshot latency regressions and plan-shape diffs.

use crate::bundle::{
    BundleReader, BundleWriteOptions, BundleWriter, ExportFormat, HistogramRecord,
};
use crate::index::{build_fts5_match, ensure_index, parse_severity_rank, severity_rank};
use crate::plan_shape::extract_plan_facets;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeZone, Utc};
use pg_plansight_core::{AnalysisExport, ProcessedQuery};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::warn;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryFilter {
    /// Free-text search terms (executed via FTS5 in SQLite or substring match in memory).
    pub fts_terms: Vec<String>,
    pub databases: Vec<String>,
    pub tables: Vec<String>,
    pub indexes: Vec<String>,
    pub plan_nodes: Vec<String>,
    pub min_severity: Option<u8>,
    pub min_mean_ms: Option<f64>,
    pub min_p99_ms: Option<f64>,
    pub min_calls: Option<u64>,
    pub only_slo_breaches: bool,
    pub only_plan_changed: bool,
    pub min_delta_mean_pct: Option<f64>,
    pub time_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

impl QueryFilter {
    pub fn is_empty(&self) -> bool {
        self.fts_terms.is_empty()
            && self.databases.is_empty()
            && self.tables.is_empty()
            && self.indexes.is_empty()
            && self.plan_nodes.is_empty()
            && self.min_severity.is_none()
            && self.min_mean_ms.is_none()
            && self.min_p99_ms.is_none()
            && self.min_calls.is_none()
            && !self.only_slo_breaches
            && !self.only_plan_changed
            && self.min_delta_mean_pct.is_none()
            && self.time_window.is_none()
    }

    /// Parse interactive search bar text containing free-text terms and structured
    /// tokens such as `db:shop`, `table:orders`, `idx:users_pkey`,
    /// `node:"Seq Scan"`, `sev:critical`, `mean>100`, `p99>500`, `calls>1000`,
    /// `slo:true`, `changed:true`.
    pub fn parse_search_bar(input: &str) -> Self {
        let mut filter = Self::default();
        for token in split_shell_tokens(input) {
            if let Some(val) = token.strip_prefix("db:") {
                if !val.is_empty() {
                    filter.databases.push(val.to_string());
                }
            } else if let Some(val) = token.strip_prefix("table:") {
                if !val.is_empty() {
                    filter.tables.push(val.to_string());
                }
            } else if let Some(val) = token
                .strip_prefix("idx:")
                .or_else(|| token.strip_prefix("index:"))
            {
                if !val.is_empty() {
                    filter.indexes.push(val.to_string());
                }
            } else if let Some(val) = token.strip_prefix("node:") {
                if !val.is_empty() {
                    filter.plan_nodes.push(val.to_string());
                }
            } else if let Some(val) = token
                .strip_prefix("sev:")
                .or_else(|| token.strip_prefix("severity:"))
            {
                if let Some(rank) = parse_severity_rank(val) {
                    filter.min_severity = Some(rank);
                }
            } else if let Some(val) = token.strip_prefix("mean>") {
                if let Ok(ms) = val.parse::<f64>()
                    && ms.is_finite()
                {
                    filter.min_mean_ms = Some(ms);
                }
            } else if let Some(val) = token.strip_prefix("p99>") {
                if let Ok(ms) = val.parse::<f64>()
                    && ms.is_finite()
                {
                    filter.min_p99_ms = Some(ms);
                }
            } else if let Some(val) = token.strip_prefix("calls>") {
                if let Ok(n) = val.parse::<u64>() {
                    filter.min_calls = Some(n);
                }
            } else if token.eq_ignore_ascii_case("slo:true") || token.eq_ignore_ascii_case("slo:1")
            {
                filter.only_slo_breaches = true;
            } else if token.eq_ignore_ascii_case("changed:true")
                || token.eq_ignore_ascii_case("plan_changed:true")
            {
                filter.only_plan_changed = true;
            } else if !token.is_empty() {
                filter.fts_terms.push(token);
            }
        }
        filter
    }
}

fn split_shell_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    Count,
    Mean,
    Min,
    Max,
    StdDev,
    P99,
    TotalTime,
    SloBreaches,
    RegressionDelta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortSpec {
    pub column: SortColumn,
    pub ascending: bool,
}

impl Default for SortSpec {
    fn default() -> Self {
        Self {
            column: SortColumn::Mean,
            ascending: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffStatus {
    Regressed,
    Improved,
    New,
    Removed,
    Unchanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryListItem {
    pub group_key: String,
    pub fingerprint: String,
    pub database: Option<String>,
    pub normalized_preview: String,
    pub count: u64,
    pub total_ms: f64,
    pub mean_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub std_dev_ms: f64,
    pub p99_ms: f64,
    pub highest_severity: u8,
    pub finding_count: u32,
    pub slo_breaches: u64,
    pub diff_status: Option<DiffStatus>,
    pub baseline_mean_ms: Option<f64>,
    pub diff_delta_mean_pct: Option<f64>,
    pub plan_changed: bool,
}

#[derive(Debug, Clone)]
pub struct QueryPage {
    pub total_matches: usize,
    pub items: Vec<QueryListItem>,
}

#[derive(Debug, Clone)]
pub struct StoreMetadata {
    pub total_queries: usize,
    pub total_executions: u64,
    /// Sum of every group's total execution time (ms): the workload total that
    /// per-query impact (share of database time) is measured against.
    pub total_time_ms: f64,
    pub date_range_start: Option<DateTime<Utc>>,
    pub date_range_end: Option<DateTime<Utc>>,
    pub distinct_databases: Vec<String>,
    pub max_database_width: u16,
    pub is_diff_mode: bool,
    pub redacted: bool,
}

#[derive(Debug, Clone, Default)]
pub struct FacetSummary {
    pub databases: Vec<String>,
    pub tables: Vec<String>,
    pub plan_nodes: Vec<String>,
    pub severities: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ExportOutcome {
    pub query_count: usize,
    pub execution_count: u64,
    pub format: ExportFormat,
}

/// Unified read/query interface backing both the interactive TUI and CLI `query`/`diff`.
pub trait QueryStore: Send + Sync {
    fn metadata(&self) -> StoreMetadata;

    fn query_page(
        &self,
        filter: &QueryFilter,
        sort: &SortSpec,
        offset: usize,
        limit: usize,
    ) -> Result<QueryPage>;

    fn hydrate_detail(
        &self,
        group_key: &str,
        time_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<Arc<ProcessedQuery>>;

    fn facet_values(&self, filter: &QueryFilter) -> Result<FacetSummary>;

    fn export_all(
        &self,
        path: &Path,
        format: ExportFormat,
        options: &BundleWriteOptions,
    ) -> Result<ExportOutcome>;
}

// ---------------------------------------------------------------------------
// 1. InMemoryQueryStore
// ---------------------------------------------------------------------------

struct InMemoryEntry {
    group_key: String,
    fingerprint: String,
    database: Option<String>,
    normalized_preview: String,
    search_blob: String,
    tables: BTreeSet<String>,
    indexes: BTreeSet<String>,
    plan_nodes: BTreeSet<String>,
    highest_severity: u8,
    finding_count: u32,
    query: Arc<ProcessedQuery>,
}

pub struct InMemoryQueryStore {
    entries: HashMap<String, InMemoryEntry>,
    keys: Vec<String>,
    meta: StoreMetadata,
}

impl InMemoryQueryStore {
    pub fn new(
        queries: hashbrown::HashMap<String, ProcessedQuery>,
        date_range_start: Option<DateTime<Utc>>,
        date_range_end: Option<DateTime<Utc>>,
    ) -> Self {
        let mut entries = HashMap::with_capacity(queries.len());
        let mut keys = Vec::with_capacity(queries.len());
        let mut dbs: BTreeSet<String> = BTreeSet::new();
        let mut total_execs = 0u64;
        let mut total_time_ms = 0.0f64;
        let mut min_ts = date_range_start;
        let mut max_ts = date_range_end;

        for (k, pq) in queries {
            total_execs += pq.statistics.count as u64;
            let t = pq.statistics.total_duration_ms;
            if t.is_finite() && t > 0.0 {
                total_time_ms += t;
            }
            if min_ts.is_none_or(|t| pq.statistics.min_timestamp < t) {
                min_ts = Some(pq.statistics.min_timestamp);
            }
            if max_ts.is_none_or(|t| pq.statistics.max_timestamp > t) {
                max_ts = Some(pq.statistics.max_timestamp);
            }

            let fp = pq.fingerprint();
            let db = pq.database().map(str::to_string);
            if let Some(d) = &db
                && !d.is_empty()
            {
                dbs.insert(d.clone());
            }

            let pf = extract_plan_facets(pq.parsed_plan());
            let mut tables = pf.tables;
            if let Some(m) = &pq.metadata {
                for t in &m.table_references {
                    tables.insert(t.table.clone());
                }
            }

            let mut highest_severity = 0u8;
            let mut finding_count = 0u32;
            let mut finding_terms = String::new();
            if let Some(pa) = &pq.plan_analysis {
                for r in &pa.combined_result.reports {
                    for f in &r.findings {
                        highest_severity = highest_severity.max(severity_rank(&f.severity));
                        finding_count += 1;
                        finding_terms.push(' ');
                        finding_terms.push_str(&format!("{:?} {}", f.finding_type, f.title));
                    }
                }
            }

            let norm = pq.normalized_query();
            let preview_src = if norm.is_empty() {
                pq.original_query()
            } else {
                norm
            };
            let normalized_preview: String = preview_src
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(240)
                .collect();

            let mut search_blob = format!(
                "{} {} {} {} {}",
                norm,
                pq.original_query(),
                db.as_deref().unwrap_or(""),
                fp,
                finding_terms
            );
            for t in &tables {
                search_blob.push(' ');
                search_blob.push_str(t);
            }
            for i in &pf.indexes {
                search_blob.push(' ');
                search_blob.push_str(i);
            }
            for n in &pf.node_types {
                search_blob.push(' ');
                search_blob.push_str(n);
            }
            let search_blob = search_blob.to_lowercase();

            keys.push(k.clone());
            entries.insert(
                k.clone(),
                InMemoryEntry {
                    group_key: k,
                    fingerprint: fp,
                    database: db,
                    normalized_preview,
                    search_blob,
                    tables,
                    indexes: pf.indexes,
                    plan_nodes: pf.node_types,
                    highest_severity,
                    finding_count,
                    query: Arc::new(pq),
                },
            );
        }

        let distinct_databases: Vec<String> = dbs.into_iter().collect();
        let max_database_width = distinct_databases
            .iter()
            .map(|d| d.chars().count())
            .max()
            .map(|w| w.clamp(8, 24) as u16)
            .unwrap_or(0);

        let meta = StoreMetadata {
            total_queries: entries.len(),
            total_executions: total_execs,
            total_time_ms,
            date_range_start: min_ts,
            date_range_end: max_ts,
            distinct_databases,
            max_database_width,
            is_diff_mode: false,
            redacted: false,
        };

        Self {
            entries,
            keys,
            meta,
        }
    }

    fn entry_to_item(
        e: &InMemoryEntry,
        time_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Option<QueryListItem> {
        let stats = &e.query.statistics;
        let (count, total_ms, min_ms, max_ms, mean_ms) = if let Some((start, end)) = time_window {
            let mut c = 0usize;
            let mut tot = 0.0f64;
            let mut mn = f64::INFINITY;
            let mut mx = f64::NEG_INFINITY;
            for (bucket, m) in &stats.hourly_histogram {
                if *bucket >= start && *bucket <= end {
                    c += m.count;
                    tot += m.total_duration_ms;
                    mn = mn.min(m.min_duration_ms);
                    mx = mx.max(m.max_duration_ms);
                }
            }
            if c == 0 {
                return None;
            }
            (c as u64, tot, mn, mx, tot / c as f64)
        } else {
            (
                stats.count as u64,
                stats.total_duration_ms,
                stats.min_duration_ms,
                stats.max_duration_ms,
                stats.mean_duration_ms,
            )
        };

        Some(QueryListItem {
            group_key: e.group_key.clone(),
            fingerprint: e.fingerprint.clone(),
            database: e.database.clone(),
            normalized_preview: e.normalized_preview.clone(),
            count,
            total_ms,
            mean_ms,
            min_ms,
            max_ms,
            std_dev_ms: stats.std_dev_ms,
            p99_ms: stats.percentiles.p99,
            highest_severity: e.highest_severity,
            finding_count: e.finding_count,
            slo_breaches: 0,
            diff_status: None,
            baseline_mean_ms: None,
            diff_delta_mean_pct: None,
            plan_changed: false,
        })
    }

    fn matches_filter(
        &self,
        e: &InMemoryEntry,
        item: &QueryListItem,
        filter: &QueryFilter,
    ) -> bool {
        if !filter.databases.is_empty() {
            let db = e.database.as_deref().unwrap_or("");
            if !filter.databases.iter().any(|d| d.eq_ignore_ascii_case(db)) {
                return false;
            }
        }
        if !filter.tables.is_empty()
            && !filter
                .tables
                .iter()
                .any(|t| e.tables.iter().any(|et| et.eq_ignore_ascii_case(t)))
        {
            return false;
        }
        if !filter.indexes.is_empty()
            && !filter
                .indexes
                .iter()
                .any(|i| e.indexes.iter().any(|ei| ei.eq_ignore_ascii_case(i)))
        {
            return false;
        }
        if !filter.plan_nodes.is_empty()
            && !filter
                .plan_nodes
                .iter()
                .any(|n| e.plan_nodes.iter().any(|en| en.eq_ignore_ascii_case(n)))
        {
            return false;
        }
        if let Some(min_sev) = filter.min_severity
            && item.highest_severity < min_sev
        {
            return false;
        }
        if let Some(min_mean) = filter.min_mean_ms
            && item.mean_ms < min_mean
        {
            return false;
        }
        if let Some(min_p99) = filter.min_p99_ms
            && item.p99_ms < min_p99
        {
            return false;
        }
        if let Some(min_calls) = filter.min_calls
            && item.count < min_calls
        {
            return false;
        }
        if filter.only_slo_breaches && item.slo_breaches == 0 {
            return false;
        }
        for term in &filter.fts_terms {
            if !e.search_blob.contains(&term.to_lowercase()) {
                return false;
            }
        }
        true
    }
}

impl QueryStore for InMemoryQueryStore {
    fn metadata(&self) -> StoreMetadata {
        self.meta.clone()
    }

    fn query_page(
        &self,
        filter: &QueryFilter,
        sort: &SortSpec,
        offset: usize,
        limit: usize,
    ) -> Result<QueryPage> {
        let mut items: Vec<QueryListItem> = self
            .keys
            .iter()
            .filter_map(|k| {
                let e = self.entries.get(k)?;
                let item = Self::entry_to_item(e, filter.time_window)?;
                if self.matches_filter(e, &item, filter) {
                    Some(item)
                } else {
                    None
                }
            })
            .collect();

        sort_items(&mut items, *sort);
        let total_matches = items.len();
        let page_items = items.into_iter().skip(offset).take(limit).collect();

        Ok(QueryPage {
            total_matches,
            items: page_items,
        })
    }

    fn hydrate_detail(
        &self,
        group_key: &str,
        time_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<Arc<ProcessedQuery>> {
        let entry = self
            .entries
            .get(group_key)
            .with_context(|| format!("query not found: {group_key}"))?;
        if let Some((start, end)) = time_window {
            let mut cloned = (*entry.query).clone();
            cloned
                .statistics
                .hourly_histogram
                .retain(|b, _| *b >= start && *b <= end);
            cloned
                .statistics
                .executions
                .retain(|ex| ex.timestamp >= start && ex.timestamp <= end);
            Ok(Arc::new(cloned))
        } else {
            Ok(Arc::clone(&entry.query))
        }
    }

    fn facet_values(&self, _filter: &QueryFilter) -> Result<FacetSummary> {
        let mut tables = BTreeSet::new();
        let mut nodes = BTreeSet::new();
        let mut severities = BTreeSet::new();
        for e in self.entries.values() {
            tables.extend(e.tables.iter().cloned());
            nodes.extend(e.plan_nodes.iter().cloned());
            if e.highest_severity > 0 {
                severities.insert(e.highest_severity);
            }
        }
        Ok(FacetSummary {
            databases: self.meta.distinct_databases.clone(),
            tables: tables.into_iter().take(100).collect(),
            plan_nodes: nodes.into_iter().collect(),
            severities: severities.into_iter().rev().collect(),
        })
    }

    fn export_all(
        &self,
        path: &Path,
        format: ExportFormat,
        options: &BundleWriteOptions,
    ) -> Result<ExportOutcome> {
        let mut map: hashbrown::HashMap<String, ProcessedQuery> =
            hashbrown::HashMap::with_capacity(self.entries.len());
        for (k, e) in &self.entries {
            map.insert(k.clone(), (*e.query).clone());
        }
        match format {
            ExportFormat::Parquet => {
                let manifest = BundleWriter::write_processed_queries(path, &map, options)?;
                // Build index sidecar immediately so the exported bundle opens instantaneously.
                let reader = BundleReader::open(path)?;
                let _ = ensure_index(&reader, true)?;
                Ok(ExportOutcome {
                    query_count: manifest.query_count as usize,
                    execution_count: manifest.execution_count,
                    format,
                })
            }
            ExportFormat::Json => {
                let std_map: HashMap<String, ProcessedQuery> = map.into_iter().collect();
                let mut export =
                    AnalysisExport::from_processed_queries(std_map, options.source_files.clone());
                if options.redact {
                    export.redact();
                }
                export.to_file(path)?;
                Ok(ExportOutcome {
                    query_count: export.query_count,
                    execution_count: export.execution_count as u64,
                    format,
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 2. IndexedParquetStore
// ---------------------------------------------------------------------------

pub struct IndexedParquetStore {
    bundle: BundleReader,
    conn: Mutex<Connection>,
    meta: StoreMetadata,
}

impl IndexedParquetStore {
    /// Open a `.plansight` bundle directory, building or refreshing `index.sqlite`
    /// if missing or stale.
    pub fn open<P: AsRef<Path>>(bundle_dir: P) -> Result<Self> {
        Self::open_with_rebuild(bundle_dir, false)
    }

    pub fn open_with_rebuild<P: AsRef<Path>>(bundle_dir: P, force_rebuild: bool) -> Result<Self> {
        let bundle = BundleReader::open(bundle_dir)?;
        let idx_path = ensure_index(&bundle, force_rebuild)?;
        let conn = Connection::open_with_flags(
            &idx_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening index {}", idx_path.display()))?;
        conn.execute_batch(
            "PRAGMA cache_size = -8000;
             PRAGMA temp_store = MEMORY;
             PRAGMA query_only = ON;",
        )?;

        let mut stmt = conn.prepare(
            "SELECT DISTINCT database FROM query_groups WHERE database != '' ORDER BY database",
        )?;
        let distinct_databases: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);

        let max_database_width = distinct_databases
            .iter()
            .map(|d| d.chars().count())
            .max()
            .map(|w| w.clamp(8, 24) as u16)
            .unwrap_or(0);

        let total_time_ms: f64 = conn.query_row(
            "SELECT COALESCE(SUM(total_ms), 0.0) FROM query_groups \
             WHERE snapshot_id = 1 AND total_ms > 0",
            [],
            |r| r.get(0),
        )?;

        let manifest = bundle.manifest();
        let meta = StoreMetadata {
            total_queries: manifest.query_count as usize,
            total_executions: manifest.execution_count,
            total_time_ms,
            date_range_start: Some(manifest.analysis_period.start),
            date_range_end: Some(manifest.analysis_period.end),
            distinct_databases,
            max_database_width,
            is_diff_mode: false,
            redacted: manifest.redacted,
        };

        Ok(Self {
            bundle,
            conn: Mutex::new(conn),
            meta,
        })
    }

    pub fn bundle(&self) -> &BundleReader {
        &self.bundle
    }
}

impl QueryStore for IndexedParquetStore {
    fn metadata(&self) -> StoreMetadata {
        self.meta.clone()
    }

    fn query_page(
        &self,
        filter: &QueryFilter,
        sort: &SortSpec,
        offset: usize,
        limit: usize,
    ) -> Result<QueryPage> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut where_clauses: Vec<String> = vec!["qg.snapshot_id = 1".to_string()];
        let mut bind_vals: Vec<SqlValue> = Vec::new();

        if let Some(fts) = build_fts5_match(&filter.fts_terms) {
            where_clauses
                .push("qg.id IN (SELECT rowid FROM query_fts WHERE query_fts MATCH ?)".to_string());
            bind_vals.push(SqlValue::Text(fts));
        }

        if !filter.databases.is_empty() {
            let ph = placeholders(filter.databases.len());
            where_clauses.push(format!("LOWER(qg.database) IN ({ph})"));
            for d in &filter.databases {
                bind_vals.push(SqlValue::Text(d.to_lowercase()));
            }
        }

        if !filter.tables.is_empty() {
            let ph = placeholders(filter.tables.len());
            where_clauses.push(format!(
                "qg.id IN (SELECT query_id FROM query_tables WHERE LOWER(table_name) IN ({ph}))"
            ));
            for t in &filter.tables {
                bind_vals.push(SqlValue::Text(t.to_lowercase()));
            }
        }

        if !filter.indexes.is_empty() {
            let ph = placeholders(filter.indexes.len());
            where_clauses.push(format!(
                "qg.id IN (SELECT query_id FROM query_indexes WHERE LOWER(index_name) IN ({ph}))"
            ));
            for i in &filter.indexes {
                bind_vals.push(SqlValue::Text(i.to_lowercase()));
            }
        }

        if !filter.plan_nodes.is_empty() {
            let ph = placeholders(filter.plan_nodes.len());
            where_clauses.push(format!(
                "qg.id IN (SELECT query_id FROM query_plan_nodes WHERE LOWER(node_type) IN ({ph}))"
            ));
            for n in &filter.plan_nodes {
                bind_vals.push(SqlValue::Text(n.to_lowercase()));
            }
        }

        if let Some(min_sev) = filter.min_severity {
            where_clauses.push("qg.highest_severity >= ?".to_string());
            bind_vals.push(SqlValue::Integer(i64::from(min_sev)));
        }

        if let Some(min_p99) = filter.min_p99_ms {
            where_clauses.push("qg.p99_ms >= ?".to_string());
            bind_vals.push(SqlValue::Real(min_p99));
        }

        if filter.only_slo_breaches {
            where_clauses.push("qg.slo_breaches > 0".to_string());
        }

        let dir = if sort.ascending { "ASC" } else { "DESC" };

        if let Some((start, end)) = filter.time_window {
            // Re-aggregate over hourly_rollups within [start, end].
            let mut win_params = vec![
                SqlValue::Integer(start.timestamp_micros()),
                SqlValue::Integer(end.timestamp_micros()),
            ];
            win_params.extend(bind_vals.clone());

            let mut having = Vec::new();
            if let Some(min_mean) = filter.min_mean_ms {
                having.push("(w.total_ms / w.calls) >= ?".to_string());
                win_params.push(SqlValue::Real(min_mean));
            }
            if let Some(min_calls) = filter.min_calls {
                having.push("w.calls >= ?".to_string());
                win_params.push(SqlValue::Integer(min_calls as i64));
            }
            let where_sql = where_clauses.join(" AND ");
            let extra_where = if having.is_empty() {
                String::new()
            } else {
                format!(" AND {}", having.join(" AND "))
            };

            let order_expr = match sort.column {
                SortColumn::Count => "w.calls",
                SortColumn::Mean => "(w.total_ms / w.calls)",
                SortColumn::Min => "w.min_ms",
                SortColumn::Max => "w.max_ms",
                SortColumn::StdDev => "qg.std_dev_ms",
                SortColumn::P99 => "qg.p99_ms",
                SortColumn::TotalTime => "w.total_ms",
                SortColumn::SloBreaches => "qg.slo_breaches",
                SortColumn::RegressionDelta => "(w.total_ms / w.calls)",
            };

            let cte = "WITH w AS (
                    SELECT query_id,
                           SUM(calls) AS calls,
                           SUM(total_ms) AS total_ms,
                           MIN(min_ms) AS min_ms,
                           MAX(max_ms) AS max_ms
                    FROM hourly_rollups
                    WHERE hour_ts BETWEEN ? AND ?
                    GROUP BY query_id
                    HAVING SUM(calls) > 0
                )";

            let count_sql = format!(
                "{cte} SELECT COUNT(*) FROM query_groups qg JOIN w ON w.query_id = qg.id WHERE {where_sql}{extra_where}"
            );
            let total_matches: i64 = conn.query_row(
                &count_sql,
                rusqlite::params_from_iter(win_params.iter()),
                |r| r.get(0),
            )?;

            let mut page_params = win_params;
            page_params.push(SqlValue::Integer(limit as i64));
            page_params.push(SqlValue::Integer(offset as i64));

            let page_sql = format!(
                "{cte}
                SELECT qg.group_key, qg.fingerprint, qg.database, qg.normalized_preview,
                       w.calls, w.total_ms, (w.total_ms / w.calls) AS mean_ms,
                       w.min_ms, w.max_ms, qg.std_dev_ms, qg.p99_ms,
                       qg.highest_severity, qg.finding_count, qg.slo_breaches
                FROM query_groups qg
                JOIN w ON w.query_id = qg.id
                WHERE {where_sql}{extra_where}
                ORDER BY {order_expr} {dir}, qg.id ASC
                LIMIT ? OFFSET ?"
            );

            let mut stmt = conn.prepare(&page_sql)?;
            let items = stmt
                .query_map(
                    rusqlite::params_from_iter(page_params.iter()),
                    row_to_list_item,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            return Ok(QueryPage {
                total_matches: total_matches.max(0) as usize,
                items,
            });
        }

        if let Some(min_mean) = filter.min_mean_ms {
            where_clauses.push("qg.mean_ms >= ?".to_string());
            bind_vals.push(SqlValue::Real(min_mean));
        }
        if let Some(min_calls) = filter.min_calls {
            where_clauses.push("qg.calls >= ?".to_string());
            bind_vals.push(SqlValue::Integer(min_calls as i64));
        }

        let where_sql = where_clauses.join(" AND ");
        let order_col = match sort.column {
            SortColumn::Count => "qg.calls",
            SortColumn::Mean => "qg.mean_ms",
            SortColumn::Min => "qg.min_ms",
            SortColumn::Max => "qg.max_ms",
            SortColumn::StdDev => "qg.std_dev_ms",
            SortColumn::P99 => "qg.p99_ms",
            SortColumn::TotalTime => "qg.total_ms",
            SortColumn::SloBreaches => "qg.slo_breaches",
            SortColumn::RegressionDelta => "qg.mean_ms",
        };

        let count_sql = format!("SELECT COUNT(*) FROM query_groups qg WHERE {where_sql}");
        let total_matches: i64 = conn.query_row(
            &count_sql,
            rusqlite::params_from_iter(bind_vals.iter()),
            |r| r.get(0),
        )?;

        let mut page_params = bind_vals;
        page_params.push(SqlValue::Integer(limit as i64));
        page_params.push(SqlValue::Integer(offset as i64));

        let page_sql = format!(
            "SELECT qg.group_key, qg.fingerprint, qg.database, qg.normalized_preview,
                    qg.calls, qg.total_ms, qg.mean_ms,
                    qg.min_ms, qg.max_ms, qg.std_dev_ms, qg.p99_ms,
                    qg.highest_severity, qg.finding_count, qg.slo_breaches
             FROM query_groups qg
             WHERE {where_sql}
             ORDER BY {order_col} {dir}, qg.id ASC
             LIMIT ? OFFSET ?"
        );

        let mut stmt = conn.prepare(&page_sql)?;
        let items = stmt
            .query_map(
                rusqlite::params_from_iter(page_params.iter()),
                row_to_list_item,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        Ok(QueryPage {
            total_matches: total_matches.max(0) as usize,
            items,
        })
    }

    fn hydrate_detail(
        &self,
        group_key: &str,
        time_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<Arc<ProcessedQuery>> {
        let (qid, rg, offset, fp, db) = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.query_row(
                "SELECT id, pq_row_group, pq_row_offset, fingerprint, database
                 FROM query_groups
                 WHERE snapshot_id = 1 AND group_key = ?1",
                [group_key],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)? as usize,
                        r.get::<_, i64>(2)? as usize,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )
            .with_context(|| format!("looking up group_key '{group_key}' in index.sqlite"))?
        };

        // Read hourly rollups from SQLite (tiny indexed lookup).
        let histograms = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let db_opt = if db.is_empty() {
                None
            } else {
                Some(db.clone())
            };
            let mut out = Vec::new();
            if let Some((start, end)) = time_window {
                let mut stmt = conn.prepare(
                    "SELECT hour_ts, calls, total_ms, min_ms, max_ms
                     FROM hourly_rollups
                     WHERE query_id = ?1 AND hour_ts BETWEEN ?2 AND ?3
                     ORDER BY hour_ts",
                )?;
                let rows = stmt.query_map(
                    rusqlite::params![qid, start.timestamp_micros(), end.timestamp_micros()],
                    |r| {
                        let ts_us: i64 = r.get(0)?;
                        let calls: i64 = r.get(1)?;
                        let tot: f64 = r.get(2)?;
                        let mn: f64 = r.get(3)?;
                        let mx: f64 = r.get(4)?;
                        Ok((ts_us, calls, tot, mn, mx))
                    },
                )?;
                for row in rows {
                    let (ts_us, calls, tot, mn, mx) = row?;
                    out.push(HistogramRecord {
                        fingerprint: fp.clone(),
                        database: db_opt.clone(),
                        bucket_start: Utc
                            .timestamp_micros(ts_us)
                            .single()
                            .unwrap_or_else(Utc::now),
                        count: calls.max(0) as u64,
                        total_duration_ms: tot,
                        min_duration_ms: mn,
                        max_duration_ms: mx,
                        mean_duration_ms: if calls > 0 { tot / calls as f64 } else { 0.0 },
                    });
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT hour_ts, calls, total_ms, min_ms, max_ms
                     FROM hourly_rollups
                     WHERE query_id = ?1
                     ORDER BY hour_ts",
                )?;
                let rows = stmt.query_map([qid], |r| {
                    let ts_us: i64 = r.get(0)?;
                    let calls: i64 = r.get(1)?;
                    let tot: f64 = r.get(2)?;
                    let mn: f64 = r.get(3)?;
                    let mx: f64 = r.get(4)?;
                    Ok((ts_us, calls, tot, mn, mx))
                })?;
                for row in rows {
                    let (ts_us, calls, tot, mn, mx) = row?;
                    out.push(HistogramRecord {
                        fingerprint: fp.clone(),
                        database: db_opt.clone(),
                        bucket_start: Utc
                            .timestamp_micros(ts_us)
                            .single()
                            .unwrap_or_else(Utc::now),
                        count: calls.max(0) as u64,
                        total_duration_ms: tot,
                        min_duration_ms: mn,
                        max_duration_ms: mx,
                        mean_duration_ms: if calls > 0 { tot / calls as f64 } else { 0.0 },
                    });
                }
            }
            out
        };

        // Hydrate full SQL, plan, and analysis JSON from only the single target Parquet row group.
        let stmt_rec = self.bundle.read_statement_at(rg, offset)?;
        let db_opt = if db.is_empty() {
            None
        } else {
            Some(db.as_str())
        };
        let executions = self
            .bundle
            .read_executions_for(&fp, db_opt, time_window)
            .unwrap_or_else(|e| {
                warn!(error = %e, fingerprint = %fp, "Failed to read executions from the bundle");
                Vec::new()
            });

        Ok(Arc::new(
            stmt_rec.to_processed_query(&histograms, executions),
        ))
    }

    fn facet_values(&self, _filter: &QueryFilter) -> Result<FacetSummary> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tables: Vec<String> = conn
            .prepare("SELECT DISTINCT table_name FROM query_tables ORDER BY table_name LIMIT 100")?
            .query_map([], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        let plan_nodes: Vec<String> = conn
            .prepare("SELECT DISTINCT node_type FROM query_plan_nodes ORDER BY node_type")?
            .query_map([], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        let severities: Vec<u8> = conn
            .prepare(
                "SELECT DISTINCT highest_severity FROM query_groups WHERE highest_severity > 0 ORDER BY highest_severity DESC",
            )?
            .query_map([], |r| r.get::<_, i64>(0).map(|v| v as u8))?
            .filter_map(Result::ok)
            .collect();

        Ok(FacetSummary {
            databases: self.meta.distinct_databases.clone(),
            tables,
            plan_nodes,
            severities,
        })
    }

    fn export_all(
        &self,
        path: &Path,
        format: ExportFormat,
        options: &BundleWriteOptions,
    ) -> Result<ExportOutcome> {
        match format {
            ExportFormat::Parquet => {
                let queries = self.bundle.to_processed_queries()?;
                let manifest = BundleWriter::write_processed_queries(path, &queries, options)?;
                let reader = BundleReader::open(path)?;
                let _ = ensure_index(&reader, true)?;
                Ok(ExportOutcome {
                    query_count: manifest.query_count as usize,
                    execution_count: manifest.execution_count,
                    format,
                })
            }
            ExportFormat::Json => {
                let mut export = self.bundle.to_analysis_export()?;
                if options.redact {
                    export.redact();
                }
                export.to_file(path)?;
                Ok(ExportOutcome {
                    query_count: export.query_count,
                    execution_count: export.execution_count as u64,
                    format,
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. DiffQueryStore (Cross-Snapshot Regression & Plan-Change Diff)
// ---------------------------------------------------------------------------

pub struct DiffQueryStore {
    baseline: IndexedParquetStore,
    target: IndexedParquetStore,
    diff_conn: Mutex<Connection>,
    threshold_pct: f64,
    meta: StoreMetadata,
}

impl DiffQueryStore {
    /// Whether the two sides number their databases differently. A redacted bundle
    /// has `database_1`, `database_2` and so on, and the same name is the same
    /// database only when both bundles contain the same databases.
    pub fn redacted_databases_differ(&self) -> bool {
        self.meta.redacted
            && self.baseline.meta.distinct_databases != self.target.meta.distinct_databases
    }

    /// Open two `.plansight` bundles and prepare a SQLite `ATTACH`-backed diff store.
    pub fn open<P: AsRef<Path>, Q: AsRef<Path>>(
        baseline_dir: P,
        target_dir: Q,
        threshold_pct: f64,
    ) -> Result<Self> {
        let baseline = IndexedParquetStore::open(baseline_dir)?;
        let target = IndexedParquetStore::open(target_dir)?;

        let base_idx = baseline
            .bundle()
            .dir()
            .join(crate::manifest::INDEX_FILENAME);
        let targ_idx = target.bundle().dir().join(crate::manifest::INDEX_FILENAME);

        let conn = Connection::open_in_memory()?;
        conn.execute(
            "ATTACH DATABASE ?1 AS base",
            [base_idx.to_string_lossy().as_ref()],
        )?;
        conn.execute(
            "ATTACH DATABASE ?1 AS targ",
            [targ_idx.to_string_lossy().as_ref()],
        )?;

        let mut dbs: BTreeSet<String> = baseline.meta.distinct_databases.iter().cloned().collect();
        dbs.extend(target.meta.distinct_databases.iter().cloned());
        let distinct_databases: Vec<String> = dbs.into_iter().collect();
        let max_database_width = distinct_databases
            .iter()
            .map(|d| d.chars().count())
            .max()
            .map(|w| w.clamp(8, 24) as u16)
            .unwrap_or(0);

        let meta = StoreMetadata {
            total_queries: target.meta.total_queries,
            total_executions: target.meta.total_executions,
            total_time_ms: target.meta.total_time_ms,
            date_range_start: target.meta.date_range_start,
            date_range_end: target.meta.date_range_end,
            distinct_databases,
            max_database_width,
            is_diff_mode: true,
            redacted: baseline.meta.redacted || target.meta.redacted,
        };

        Ok(Self {
            baseline,
            target,
            diff_conn: Mutex::new(conn),
            threshold_pct,
            meta,
        })
    }

    /// Hydrate both baseline and target details for side-by-side comparison.
    pub fn hydrate_pair(
        &self,
        group_key: &str,
    ) -> (Option<Arc<ProcessedQuery>>, Option<Arc<ProcessedQuery>>) {
        (
            self.baseline.hydrate_detail(group_key, None).ok(),
            self.target.hydrate_detail(group_key, None).ok(),
        )
    }
}

impl QueryStore for DiffQueryStore {
    fn metadata(&self) -> StoreMetadata {
        self.meta.clone()
    }

    fn query_page(
        &self,
        filter: &QueryFilter,
        sort: &SortSpec,
        offset: usize,
        limit: usize,
    ) -> Result<QueryPage> {
        let conn = self.diff_conn.lock().unwrap_or_else(|e| e.into_inner());
        let thresh = filter.min_delta_mean_pct.unwrap_or(self.threshold_pct);

        // Full outer join emulated via target LEFT JOIN base UNION ALL base-only rows.
        let sql = "
            SELECT t.group_key, t.fingerprint, t.database, t.normalized_preview,
                   t.calls, t.total_ms, t.mean_ms, t.min_ms, t.max_ms,
                   t.std_dev_ms, t.p99_ms, t.highest_severity, t.finding_count, t.slo_breaches,
                   b.mean_ms AS base_mean_ms,
                   CASE WHEN b.id IS NULL THEN NULL
                        WHEN b.mean_ms > 0 THEN ((t.mean_ms - b.mean_ms) / b.mean_ms) * 100.0
                        ELSE 0.0 END AS delta_pct,
                   CASE WHEN b.id IS NOT NULL AND t.plan_shape_hash != b.plan_shape_hash THEN 1 ELSE 0 END AS plan_changed,
                   CASE WHEN b.id IS NULL THEN 'new' ELSE 'both' END AS presence
            FROM targ.query_groups t
            LEFT JOIN base.query_groups b
              ON b.database = t.database AND b.fingerprint = t.fingerprint
            UNION ALL
            SELECT b.group_key, b.fingerprint, b.database, b.normalized_preview,
                   0 AS calls, 0.0 AS total_ms, 0.0 AS mean_ms, 0.0 AS min_ms, 0.0 AS max_ms,
                   0.0 AS std_dev_ms, 0.0 AS p99_ms, b.highest_severity, b.finding_count, 0 AS slo_breaches,
                   b.mean_ms AS base_mean_ms,
                   -100.0 AS delta_pct,
                   0 AS plan_changed,
                   'removed' AS presence
            FROM base.query_groups b
            LEFT JOIN targ.query_groups t
              ON t.database = b.database AND t.fingerprint = b.fingerprint
            WHERE t.id IS NULL
        ";

        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            let db: String = r.get(2)?;
            let presence: String = r.get(17)?;
            let base_mean: Option<f64> = r.get(14)?;
            let delta_pct: Option<f64> = r.get(15)?;
            let plan_changed: i64 = r.get(16)?;

            let diff_status = match presence.as_str() {
                "new" => DiffStatus::New,
                "removed" => DiffStatus::Removed,
                _ => match delta_pct {
                    Some(d) if d >= thresh => DiffStatus::Regressed,
                    Some(d) if d <= -thresh => DiffStatus::Improved,
                    _ => DiffStatus::Unchanged,
                },
            };

            Ok(QueryListItem {
                group_key: r.get(0)?,
                fingerprint: r.get(1)?,
                database: if db.is_empty() { None } else { Some(db) },
                normalized_preview: r.get(3)?,
                count: r.get::<_, i64>(4)?.max(0) as u64,
                total_ms: r.get(5)?,
                mean_ms: r.get(6)?,
                min_ms: r.get(7)?,
                max_ms: r.get(8)?,
                std_dev_ms: r.get(9)?,
                p99_ms: r.get(10)?,
                highest_severity: r.get::<_, i64>(11)?.max(0) as u8,
                finding_count: r.get::<_, i64>(12)?.max(0) as u32,
                slo_breaches: r.get::<_, i64>(13)?.max(0) as u64,
                diff_status: Some(diff_status),
                baseline_mean_ms: base_mean,
                diff_delta_mean_pct: delta_pct,
                plan_changed: plan_changed != 0,
            })
        })?;

        let mut items: Vec<QueryListItem> = rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|item| {
                if filter.only_plan_changed && !item.plan_changed {
                    return false;
                }
                if !filter.databases.is_empty() {
                    let db = item.database.as_deref().unwrap_or("");
                    if !filter.databases.iter().any(|d| d.eq_ignore_ascii_case(db)) {
                        return false;
                    }
                }
                if let Some(min_sev) = filter.min_severity
                    && item.highest_severity < min_sev
                {
                    return false;
                }
                if let Some(min_mean) = filter.min_mean_ms
                    && item.mean_ms < min_mean
                {
                    return false;
                }
                if let Some(min_p99) = filter.min_p99_ms
                    && item.p99_ms < min_p99
                {
                    return false;
                }
                if let Some(min_calls) = filter.min_calls
                    && item.count < min_calls
                {
                    return false;
                }
                if filter.only_slo_breaches && item.slo_breaches == 0 {
                    return false;
                }
                if !filter.fts_terms.is_empty() {
                    let hay = format!(
                        "{} {} {}",
                        item.normalized_preview,
                        item.fingerprint,
                        item.database.as_deref().unwrap_or("")
                    )
                    .to_lowercase();
                    if !filter
                        .fts_terms
                        .iter()
                        .all(|t| hay.contains(&t.to_lowercase()))
                    {
                        return false;
                    }
                }
                true
            })
            .collect();

        sort_items(&mut items, *sort);
        let total_matches = items.len();
        let page_items = items.into_iter().skip(offset).take(limit).collect();

        Ok(QueryPage {
            total_matches,
            items: page_items,
        })
    }

    fn hydrate_detail(
        &self,
        group_key: &str,
        time_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<Arc<ProcessedQuery>> {
        self.target
            .hydrate_detail(group_key, time_window)
            .or_else(|_| self.baseline.hydrate_detail(group_key, time_window))
    }

    fn facet_values(&self, filter: &QueryFilter) -> Result<FacetSummary> {
        self.target.facet_values(filter)
    }

    fn export_all(
        &self,
        _path: &Path,
        _format: ExportFormat,
        _options: &BundleWriteOptions,
    ) -> Result<ExportOutcome> {
        bail!("exporting from diff mode is not supported; export baseline or target directly")
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn row_to_list_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<QueryListItem> {
    let db: String = r.get(2)?;
    Ok(QueryListItem {
        group_key: r.get(0)?,
        fingerprint: r.get(1)?,
        database: if db.is_empty() { None } else { Some(db) },
        normalized_preview: r.get(3)?,
        count: r.get::<_, i64>(4)?.max(0) as u64,
        total_ms: r.get(5)?,
        mean_ms: r.get(6)?,
        min_ms: r.get(7)?,
        max_ms: r.get(8)?,
        std_dev_ms: r.get(9)?,
        p99_ms: r.get(10)?,
        highest_severity: r.get::<_, i64>(11)?.max(0) as u8,
        finding_count: r.get::<_, i64>(12)?.max(0) as u32,
        slo_breaches: r.get::<_, i64>(13)?.max(0) as u64,
        diff_status: None,
        baseline_mean_ms: None,
        diff_delta_mean_pct: None,
        plan_changed: false,
    })
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

fn sort_items(items: &mut [QueryListItem], sort: SortSpec) {
    items.sort_by(|a, b| {
        let ord = match sort.column {
            SortColumn::Count => a.count.cmp(&b.count),
            SortColumn::Mean => a.mean_ms.total_cmp(&b.mean_ms),
            SortColumn::Min => a.min_ms.total_cmp(&b.min_ms),
            SortColumn::Max => a.max_ms.total_cmp(&b.max_ms),
            SortColumn::StdDev => a.std_dev_ms.total_cmp(&b.std_dev_ms),
            SortColumn::P99 => a.p99_ms.total_cmp(&b.p99_ms),
            SortColumn::TotalTime => a.total_ms.total_cmp(&b.total_ms),
            SortColumn::SloBreaches => a.slo_breaches.cmp(&b.slo_breaches),
            SortColumn::RegressionDelta => a
                .diff_delta_mean_pct
                .unwrap_or(f64::NEG_INFINITY)
                .total_cmp(&b.diff_delta_mean_pct.unwrap_or(f64::NEG_INFINITY)),
        };
        let ordered = if sort.ascending { ord } else { ord.reverse() };
        ordered.then_with(|| a.group_key.cmp(&b.group_key))
    });
}
