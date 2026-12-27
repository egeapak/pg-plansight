//! Streaming Parquet/Arrow bundle writer and reader for `.plansight` directories.

use crate::manifest::{
    BUNDLE_FORMAT_VERSION, BundleManifest, BundleTables, MANIFEST_FILENAME, TableManifest,
};
use crate::plan_shape::{FlattenedPlanNode, flatten_plan_nodes, plan_shape_hash};
use crate::schema::{executions_schema, histograms_schema, plan_nodes_schema, statements_schema};
use anyhow::{Context, Result, bail};
use arrow_array::builder::{
    BooleanBuilder, FixedSizeListBuilder, Float64Builder, Int64Builder, StringBuilder,
    StringDictionaryBuilder, TimestampMicrosecondBuilder, UInt16Builder, UInt32Builder,
    UInt64Builder,
};
use arrow_array::cast::AsArray;
use arrow_array::types::{Int32Type, Int64Type, TimestampMicrosecondType};
use arrow_array::{Array, ArrayRef, RecordBatch};
use arrow_schema::Schema;
use chrono::{DateTime, TimeZone, Timelike, Utc};
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::{
    ArrowReaderOptions, ParquetRecordBatchReaderBuilder, RowSelection, RowSelector,
};
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::{PageIndexPolicy, ParquetMetaData};
use parquet::file::page_index::column_index::ColumnIndexMetaData;
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use parquet::schema::types::ColumnPath;
use pg_plansight_core::analysis::engine::EngineResult;
use pg_plansight_core::analysis::{AnalysisContext, CombinedAnalysisResult, Severity};
use pg_plansight_core::models::PlanSourceFormat;
use pg_plansight_core::parsing::{
    JsonPlanParser, ParseMetadata, PlanFactory, PlanParserCore, TextPlanBuilder,
};
use pg_plansight_core::sql_analysis::{
    QueryMetadata, database_aliases, redact_metadata, redact_normalized_sql,
};
use pg_plansight_core::{
    AnalysisExport, AnalysisPeriod, ExecutionRecord, ExportedPlanFormat, HourlyMetrics,
    LATENCY_BUCKET_COUNT, NodeType, ParsedPlan, PerformancePercentiles, PlanCost, PlanNode,
    PlanProperties, PlanSource, ProcessedQuery, QueryGroupStatistics, QueryPlan, format_sql_query,
    grouping::group_key, latency_bucket_index,
};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::warn;

/// Row group size for `statements.parquet` (small enough for fast single-row
/// TUI hydration via `(row_group, row_offset)` while keeping Zstd compression high).
pub const STATEMENTS_ROW_GROUP_ROWS: usize = 512;
pub const HISTOGRAMS_ROW_GROUP_ROWS: usize = 65_536;
pub const EXECUTIONS_ROW_GROUP_ROWS: usize = 524_288;
pub const PLAN_NODES_ROW_GROUP_ROWS: usize = 65_536;

/// Column positions in [`executions_schema`].
const EXECUTIONS_FINGERPRINT_COL: usize = 0;
const EXECUTIONS_EXECUTED_AT_COL: usize = 2;

/// Options controlling how a `.plansight` Parquet bundle is written.
#[derive(Debug, Clone)]
pub struct BundleWriteOptions {
    /// Omit query text, plan text, plan nodes, plan analysis JSON, and host metadata.
    pub redact: bool,
    /// Write `executions.parquet` when raw execution records are available (default: true).
    pub include_executions: bool,
    /// Write flattened `plan_nodes.parquet` (default: false; always skipped when `redact` is true).
    pub include_plan_nodes: bool,
    /// Zstd compression level (1..=22, default: 3).
    pub compression_level: i32,
    /// Optional SLO threshold (ms) used to compute `slo_breaches` from executions.
    pub slo_threshold_ms: Option<f64>,
    /// Source log file names recorded in `manifest.json` (cleared on redaction).
    pub source_files: Vec<String>,
}

impl Default for BundleWriteOptions {
    fn default() -> Self {
        Self {
            redact: false,
            include_executions: true,
            include_plan_nodes: false,
            compression_level: 3,
            slo_threshold_ms: None,
            source_files: Vec::new(),
        }
    }
}

/// Canonical flat record corresponding to one row of `statements.parquet`.
///
/// Can be produced either from an in-memory [`ProcessedQuery`] or directly from
/// PostgreSQL's `plansight.statements` table.
#[derive(Debug, Clone)]
pub struct StatementRecord {
    pub fingerprint: String,
    pub database: Option<String>,
    pub query_id: Option<i64>,
    pub plan_shape_hash: u64,
    pub original_query: Option<String>,
    pub normalized_query: Option<String>,
    pub formatted_query: Option<String>,
    pub plan: Option<String>,
    pub plan_format: Option<String>,
    pub planning_time_ms: Option<f64>,
    pub execution_time_ms: Option<f64>,
    pub count: u64,
    pub total_duration_ms: f64,
    pub sum_sq_duration_ms: Option<f64>,
    pub min_duration_ms: f64,
    pub max_duration_ms: f64,
    pub mean_duration_ms: f64,
    pub std_dev_ms: f64,
    pub min_timestamp: DateTime<Utc>,
    pub max_timestamp: DateTime<Utc>,
    pub p25_ms: Option<f64>,
    pub p50_ms: Option<f64>,
    pub p90_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub percentiles_estimated: bool,
    pub slo_breaches: Option<i64>,
    pub latency_buckets: Option<[i64; LATENCY_BUCKET_COUNT]>,
    pub complexity_score: Option<f64>,
    pub complexity_class: Option<String>,
    pub operation: Option<String>,
    pub workload_type: Option<String>,
    pub regression_status: Option<String>,
    pub plan_assessment: Option<String>,
    pub total_findings: Option<u32>,
    pub critical_findings: Option<u32>,
    pub high_findings: Option<u32>,
    pub complexity_json: Option<String>,
    pub metadata_json: Option<String>,
    pub plan_analysis_json: Option<String>,
    pub regression_analysis_json: Option<String>,
    /// When the execution that `plan` belongs to ran. `None` for rows pulled from
    /// PostgreSQL and for bundles written before this column existed.
    pub plan_timestamp: Option<DateTime<Utc>>,
}

/// One row of `histograms.parquet`.
#[derive(Debug, Clone)]
pub struct HistogramRecord {
    pub fingerprint: String,
    pub database: Option<String>,
    pub bucket_start: DateTime<Utc>,
    pub count: u64,
    pub total_duration_ms: f64,
    pub min_duration_ms: f64,
    pub max_duration_ms: f64,
    pub mean_duration_ms: f64,
}

/// One row of `executions.parquet`.
#[derive(Debug, Clone)]
pub struct ExecutionRow {
    pub fingerprint: String,
    pub database: Option<String>,
    pub executed_at: DateTime<Utc>,
    pub duration_ms: f64,
}

impl StatementRecord {
    /// Group key matching `crates/core/src/grouping.rs::group_key`.
    pub fn group_key(&self) -> String {
        match &self.database {
            Some(db) if !db.is_empty() => group_key(&self.fingerprint, db),
            _ => self.fingerprint.clone(),
        }
    }

    /// Build a [`StatementRecord`] from a [`ProcessedQuery`].
    pub fn from_processed_query(
        pq: &ProcessedQuery,
        slo_threshold_ms: Option<f64>,
        redact: bool,
    ) -> Self {
        let stats = &pq.statistics;
        let fingerprint = pq.fingerprint();
        let database = pq.database().map(str::to_string);
        let shape_hash = plan_shape_hash(pq.parsed_plan());

        let plan_format_str = match pq.representative_plan.source_format() {
            PlanSourceFormat::Json => "json",
            PlanSourceFormat::Text => "text",
        };

        let (sum_sq, slo_breaches, latency_buckets) = if !stats.executions.is_empty() {
            let mut sq = 0.0f64;
            let mut breaches = 0i64;
            let mut buckets = [0i64; LATENCY_BUCKET_COUNT];
            for ex in &stats.executions {
                sq += ex.duration_ms * ex.duration_ms;
                if let Some(thresh) = slo_threshold_ms
                    && thresh > 0.0
                    && ex.duration_ms > thresh
                {
                    breaches += 1;
                }
                buckets[latency_bucket_index(ex.duration_ms)] += 1;
            }
            (
                Some(sq),
                slo_threshold_ms.filter(|&t| t > 0.0).map(|_| breaches),
                Some(buckets),
            )
        } else {
            (None, None, None)
        };

        let complexity_score = pq.complexity_score.as_ref().map(|c| c.total_score);
        let complexity_class = pq
            .complexity_score
            .as_ref()
            .map(|c| format!("{:?}", c.classification));
        let operation = pq.metadata.as_ref().map(|m| format!("{:?}", m.operation));
        let workload_type = pq
            .metadata
            .as_ref()
            .map(|m| format!("{:?}", m.classification.workload_type));
        let regression_status = pq
            .regression_analysis
            .as_ref()
            .map(|r| format!("{:?}", r.status));

        let (plan_assessment, total_findings, critical_findings, high_findings) =
            if let Some(pa) = &pq.plan_analysis {
                let sum = &pa.combined_result.summary;
                let crit = *sum.severity_counts.get(&Severity::Critical).unwrap_or(&0) as u32;
                let high = *sum.severity_counts.get(&Severity::High).unwrap_or(&0) as u32;
                (
                    Some(format!("{:?}", sum.performance_assessment)),
                    Some(sum.total_findings as u32),
                    Some(crit),
                    Some(high),
                )
            } else {
                (None, None, None, None)
            };

        let complexity_json = pq
            .complexity_score
            .as_ref()
            .and_then(|c| serde_json::to_string(c).ok());
        let metadata_json = pq
            .metadata
            .as_ref()
            .and_then(|m| serde_json::to_string(m).ok());
        let regression_analysis_json = pq
            .regression_analysis
            .as_ref()
            .and_then(|r| serde_json::to_string(r).ok());

        let (
            original_query,
            normalized_query,
            formatted_query,
            plan,
            plan_format,
            plan_analysis_json,
        ) = {
            let raw_plan = pq.raw_plan();
            let plan_opt = if raw_plan.is_empty() {
                None
            } else {
                Some(raw_plan.to_string())
            };
            let pa_json = pq
                .plan_analysis
                .as_ref()
                .and_then(|pa| serde_json::to_string(pa).ok());
            (
                Some(pq.original_query().to_string()),
                Some(pq.normalized_query().to_string()),
                Some(pq.formatted_query().to_string()),
                plan_opt,
                Some(plan_format_str.to_string()),
                pa_json,
            )
        };

        let mut record = Self {
            fingerprint,
            database,
            query_id: None,
            plan_shape_hash: shape_hash,
            original_query,
            normalized_query,
            formatted_query,
            plan,
            plan_format,
            planning_time_ms: pq.parsed_plan().planning_time_ms,
            execution_time_ms: pq.parsed_plan().execution_time_ms,
            count: stats.count as u64,
            total_duration_ms: stats.total_duration_ms,
            sum_sq_duration_ms: sum_sq,
            min_duration_ms: stats.min_duration_ms,
            max_duration_ms: stats.max_duration_ms,
            mean_duration_ms: stats.mean_duration_ms,
            std_dev_ms: stats.std_dev_ms,
            min_timestamp: stats.min_timestamp,
            max_timestamp: stats.max_timestamp,
            p25_ms: Some(stats.percentiles.p25),
            p50_ms: Some(stats.percentiles.p50),
            p90_ms: Some(stats.percentiles.p90),
            p95_ms: Some(stats.percentiles.p95),
            p99_ms: Some(stats.percentiles.p99),
            percentiles_estimated: false,
            slo_breaches,
            latency_buckets,
            complexity_score,
            complexity_class,
            operation,
            workload_type,
            regression_status,
            plan_assessment,
            total_findings,
            critical_findings,
            high_findings,
            complexity_json,
            metadata_json,
            plan_analysis_json,
            regression_analysis_json,
            plan_timestamp: Some(pq.representative_plan.timestamp),
        };
        if redact {
            record.redact();
        }
        record
    }

    /// Remove everything that can carry literal values. The fingerprint, the
    /// statistics and the normalized query without its literals stay.
    ///
    /// The database name stays too: [`BundleWriter::write_records`] replaces it in
    /// all tables together.
    pub fn redact(&mut self) {
        let original = self.original_query.take().unwrap_or_default();
        let had_text = self.normalized_query.is_some();
        self.normalized_query = self
            .normalized_query
            .as_deref()
            .and_then(|normalized| redact_normalized_sql(normalized, &original));
        if had_text && self.normalized_query.is_none() {
            // The names in these two come from the same text.
            self.metadata_json = None;
            self.complexity_json = None;
        }
        self.formatted_query = None;
        self.plan = None;
        self.plan_format = None;
        self.plan_analysis_json = None;
        self.metadata_json = self.metadata_json.take().and_then(|json| {
            let mut metadata: QueryMetadata = serde_json::from_str(&json).ok()?;
            redact_metadata(&mut metadata);
            serde_json::to_string(&metadata).ok()
        });
    }

    /// Reconstruct a [`ProcessedQuery`] from this statement record plus its
    /// hourly histogram and (optional) execution records.
    pub fn to_processed_query(
        &self,
        histograms: &[HistogramRecord],
        executions: Vec<ExecutionRecord>,
    ) -> ProcessedQuery {
        let original_query = self.original_query.clone().unwrap_or_default();
        let normalized_query = self.normalized_query.clone().unwrap_or_default();
        let formatted_query = self.formatted_query.clone().unwrap_or_else(|| {
            if original_query.is_empty() {
                if normalized_query.is_empty() {
                    String::new()
                } else {
                    format_sql_query(&normalized_query)
                }
            } else {
                format_sql_query(&original_query)
            }
        });
        let raw_plan = self.plan.clone().unwrap_or_default();

        let is_json = match self.plan_format.as_deref() {
            Some("json") => true,
            Some("text") => false,
            _ => pg_plansight_core::parsing::format_detection::looks_like_json_start(&raw_plan),
        };

        let plan_timestamp = self.plan_timestamp.unwrap_or(self.max_timestamp);

        let representative_plan = if raw_plan.trim().is_empty() {
            minimal_query_plan(
                self.database.as_deref(),
                plan_timestamp,
                self.max_duration_ms,
                original_query,
                normalized_query,
                formatted_query,
                raw_plan,
                self.planning_time_ms,
                self.execution_time_ms,
                "(plan not captured)",
            )
        } else {
            let parse_result = if is_json {
                let metadata = ParseMetadata::new(
                    plan_timestamp,
                    self.max_duration_ms,
                    original_query.clone(),
                );
                PlanParserCore::parse(&JsonPlanParser::new(), &raw_plan, metadata).and_then(
                    |parsed| {
                        PlanFactory::create_query_plan_from_parsed(
                            plan_timestamp,
                            self.max_duration_ms,
                            original_query.clone(),
                            raw_plan.clone(),
                            parsed,
                        )
                    },
                )
            } else {
                TextPlanBuilder {
                    timestamp: plan_timestamp,
                    duration_ms: self.max_duration_ms,
                    query_text: original_query.clone(),
                    content_lines: raw_plan.lines().map(str::to_string).collect(),
                }
                .finalize()
            };

            match parse_result {
                Ok(mut plan) => {
                    plan.normalized_query = normalized_query;
                    plan.formatted_query = formatted_query;
                    plan.database = self.database.as_deref().map(Arc::from);
                    if plan.parsed.planning_time_ms.is_none() {
                        plan.parsed.planning_time_ms = self.planning_time_ms;
                    }
                    if plan.parsed.execution_time_ms.is_none() {
                        plan.parsed.execution_time_ms = self.execution_time_ms;
                    }
                    plan
                }
                Err(e) => {
                    warn!(error = %e, fingerprint = %self.fingerprint, "Failed to parse plan from Parquet bundle, creating minimal plan");
                    minimal_query_plan(
                        self.database.as_deref(),
                        plan_timestamp,
                        self.max_duration_ms,
                        original_query,
                        normalized_query,
                        formatted_query,
                        raw_plan,
                        self.planning_time_ms,
                        self.execution_time_ms,
                        "Failed to parse during import",
                    )
                }
            }
        };

        let mut hourly_histogram: HashMap<DateTime<Utc>, HourlyMetrics> =
            HashMap::with_capacity(histograms.len());
        for h in histograms {
            let hour_key = truncate_to_hour(h.bucket_start);
            hourly_histogram
                .entry(hour_key)
                .and_modify(|existing| {
                    existing.count += h.count as usize;
                    existing.total_duration_ms += h.total_duration_ms;
                    existing.min_duration_ms = existing.min_duration_ms.min(h.min_duration_ms);
                    existing.max_duration_ms = existing.max_duration_ms.max(h.max_duration_ms);
                    if existing.count > 0 {
                        existing.mean_duration_ms =
                            existing.total_duration_ms / existing.count as f64;
                    }
                })
                .or_insert(HourlyMetrics {
                    count: h.count as usize,
                    total_duration_ms: h.total_duration_ms,
                    min_duration_ms: h.min_duration_ms,
                    max_duration_ms: h.max_duration_ms,
                    mean_duration_ms: h.mean_duration_ms,
                });
        }

        let complexity_score = self
            .complexity_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        let metadata = self
            .metadata_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        let regression_analysis = self
            .regression_analysis_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        let plan_analysis = self
            .plan_analysis_json
            .as_deref()
            .and_then(deserialize_plan_analysis);

        ProcessedQuery {
            representative_plan,
            statistics: QueryGroupStatistics {
                count: self.count as usize,
                total_duration_ms: self.total_duration_ms,
                min_duration_ms: self.min_duration_ms,
                max_duration_ms: self.max_duration_ms,
                mean_duration_ms: self.mean_duration_ms,
                std_dev_ms: self.std_dev_ms,
                min_timestamp: self.min_timestamp,
                max_timestamp: self.max_timestamp,
                percentiles: PerformancePercentiles {
                    p25: self.p25_ms.unwrap_or(self.mean_duration_ms),
                    p50: self.p50_ms.unwrap_or(self.mean_duration_ms),
                    p90: self.p90_ms.unwrap_or(self.max_duration_ms),
                    p95: self.p95_ms.unwrap_or(self.max_duration_ms),
                    p99: self.p99_ms.unwrap_or(self.max_duration_ms),
                },
                hourly_histogram,
                executions,
            },
            complexity_score,
            metadata,
            regression_analysis,
            plan_analysis,
            // Redaction always clears the original text.
            imported_fingerprint: self
                .original_query
                .as_deref()
                .unwrap_or_default()
                .is_empty()
                .then(|| self.fingerprint.clone()),
        }
    }
}

/// Deserialize `plan_analysis_json`, supporting both full [`EngineResult`] and
/// PostgreSQL extension's bare [`CombinedAnalysisResult`].
pub fn deserialize_plan_analysis(json: &str) -> Option<EngineResult> {
    if let Ok(engine_result) = serde_json::from_str::<EngineResult>(json) {
        return Some(engine_result);
    }
    if let Ok(combined) = serde_json::from_str::<CombinedAnalysisResult>(json) {
        return Some(EngineResult {
            combined_result: combined,
            analyzer_results: Vec::new(),
            total_duration: Duration::ZERO,
            context: AnalysisContext::default(),
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn minimal_query_plan(
    database: Option<&str>,
    timestamp: DateTime<Utc>,
    duration_ms: f64,
    query_text: String,
    normalized_query: String,
    formatted_query: String,
    raw_plan: String,
    planning_time_ms: Option<f64>,
    execution_time_ms: Option<f64>,
    label: &str,
) -> QueryPlan {
    QueryPlan {
        database: database.map(Arc::from),
        timestamp,
        duration_ms,
        query_text,
        normalized_query,
        formatted_query,
        source: PlanSource::Text {
            raw_text: raw_plan,
            plan_lines: Vec::new(),
        },
        parsed: ParsedPlan {
            root: PlanNode {
                node_type: NodeType::Unknown(label.to_string()),
                original_text: label.to_string(),
                properties: PlanProperties::default(),
                actuals: None,
                cost: PlanCost {
                    startup_cost: 0.0,
                    min_total_cost: 0.0,
                    max_total_cost: 0.0,
                    estimated_rows: 0,
                    estimated_width: 0,
                },
                children: Vec::new(),
            },
            planning_time_ms,
            execution_time_ms,
        },
    }
}

fn truncate_to_hour(dt: DateTime<Utc>) -> DateTime<Utc> {
    dt.with_minute(0)
        .and_then(|d| d.with_second(0))
        .and_then(|d| d.with_nanosecond(0))
        .unwrap_or(dt)
}

/// Writes `.plansight` Parquet bundles atomically.
pub struct BundleWriter;

impl BundleWriter {
    /// Write a `.plansight` bundle from a map of [`ProcessedQuery`] groups.
    pub fn write_processed_queries<P: AsRef<Path>>(
        target_dir: P,
        queries: &hashbrown::HashMap<String, ProcessedQuery>,
        options: &BundleWriteOptions,
    ) -> Result<BundleManifest> {
        let mut statements = Vec::with_capacity(queries.len());
        let mut histograms = Vec::new();
        let mut executions = Vec::new();
        let mut plan_nodes = Vec::new();

        for pq in queries.values() {
            let stmt =
                StatementRecord::from_processed_query(pq, options.slo_threshold_ms, options.redact);
            let fp = stmt.fingerprint.clone();
            let db = stmt.database.clone();

            for (bucket, m) in &pq.statistics.hourly_histogram {
                histograms.push(HistogramRecord {
                    fingerprint: fp.clone(),
                    database: db.clone(),
                    bucket_start: truncate_to_hour(*bucket),
                    count: m.count as u64,
                    total_duration_ms: m.total_duration_ms,
                    min_duration_ms: m.min_duration_ms,
                    max_duration_ms: m.max_duration_ms,
                    mean_duration_ms: m.mean_duration_ms,
                });
            }

            if options.include_executions {
                for ex in &pq.statistics.executions {
                    executions.push(ExecutionRow {
                        fingerprint: fp.clone(),
                        database: db.clone(),
                        executed_at: ex.timestamp,
                        duration_ms: ex.duration_ms,
                    });
                }
            }

            if options.include_plan_nodes && !options.redact && !pq.raw_plan().trim().is_empty() {
                plan_nodes.extend(flatten_plan_nodes(&fp, db.as_deref(), pq.parsed_plan()));
            }

            statements.push(stmt);
        }

        Self::write_records(
            target_dir, statements, histograms, executions, plan_nodes, options,
        )
    }

    /// Upgrade an existing JSON v1–v3 [`AnalysisExport`] into a `.plansight` Parquet bundle.
    pub fn write_from_analysis_export<P: AsRef<Path>>(
        target_dir: P,
        export: &AnalysisExport,
        options: &BundleWriteOptions,
    ) -> Result<BundleManifest> {
        let std_queries = export.to_processed_queries();
        let hb_queries: hashbrown::HashMap<String, ProcessedQuery> =
            std_queries.into_iter().collect();
        let mut opts = options.clone();
        if opts.source_files.is_empty() {
            opts.source_files = export.metadata.source_files.clone();
        }
        Self::write_processed_queries(target_dir, &hb_queries, &opts)
    }

    /// Write raw flat records (from logs or PostgreSQL extension tables) atomically
    /// to a `.plansight` bundle directory.
    pub fn write_records<P: AsRef<Path>>(
        target_dir: P,
        mut statements: Vec<StatementRecord>,
        mut histograms: Vec<HistogramRecord>,
        mut executions: Vec<ExecutionRow>,
        mut plan_nodes: Vec<FlattenedPlanNode>,
        options: &BundleWriteOptions,
    ) -> Result<BundleManifest> {
        let target_dir = target_dir.as_ref();

        // Only ever replace an existing `.plansight` bundle. Anything else at the
        // target path (a regular file, or a directory such as `~/backups`) would be
        // deleted by the atomic swap below, so refuse instead.
        if target_dir.exists() && !crate::manifest::is_bundle_dir(target_dir) {
            anyhow::bail!(
                "refusing to overwrite {}: it exists and is not a .plansight bundle",
                target_dir.display()
            );
        }

        // Normalize empty database strings to None across all tables, and enforce
        // redaction even when callers invoke write_records directly.
        for s in &mut statements {
            if s.database.as_deref() == Some("") {
                s.database = None;
            }
            if options.redact {
                s.redact();
            }
        }
        for h in &mut histograms {
            if h.database.as_deref() == Some("") {
                h.database = None;
            }
        }
        for e in &mut executions {
            if e.database.as_deref() == Some("") {
                e.database = None;
            }
        }
        for n in &mut plan_nodes {
            if n.database.as_deref() == Some("") {
                n.database = None;
            }
        }

        if options.redact {
            let aliases = database_aliases(
                (statements.iter().map(|s| &s.database))
                    .chain(histograms.iter().map(|h| &h.database))
                    .chain(executions.iter().map(|e| &e.database))
                    .filter_map(|database| database.as_deref()),
            );
            for database in (statements.iter_mut().map(|s| &mut s.database))
                .chain(histograms.iter_mut().map(|h| &mut h.database))
                .chain(executions.iter_mut().map(|e| &mut e.database))
                .flatten()
            {
                if let Some(alias) = aliases.get(database) {
                    database.clone_from(alias);
                }
            }
        }

        // Deterministic sort orders for reproducible diffs & optimal row-group pruning.
        statements.sort_by(|a, b| {
            a.database
                .cmp(&b.database)
                .then_with(|| b.total_duration_ms.total_cmp(&a.total_duration_ms))
                .then_with(|| a.fingerprint.cmp(&b.fingerprint))
        });
        histograms.sort_by(|a, b| {
            a.database
                .cmp(&b.database)
                .then_with(|| a.fingerprint.cmp(&b.fingerprint))
                .then_with(|| a.bucket_start.cmp(&b.bucket_start))
        });
        executions.sort_by(|a, b| {
            a.database
                .cmp(&b.database)
                .then_with(|| a.fingerprint.cmp(&b.fingerprint))
                .then_with(|| a.executed_at.cmp(&b.executed_at))
        });
        plan_nodes.sort_by(|a, b| {
            a.database
                .cmp(&b.database)
                .then_with(|| a.fingerprint.cmp(&b.fingerprint))
                .then_with(|| a.node_ordinal.cmp(&b.node_ordinal))
        });

        let now = Utc::now();
        let min_ts = statements
            .iter()
            .map(|s| s.min_timestamp)
            .min()
            .unwrap_or(now);
        let max_ts = statements
            .iter()
            .map(|s| s.max_timestamp)
            .max()
            .unwrap_or(now);
        let query_count = statements.len() as u64;
        let execution_count: u64 = statements.iter().map(|s| s.count).sum();

        // Create sibling staging directory on the same filesystem for atomic swap.
        let parent = target_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("creating parent directory {}", parent.display()))?;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let staging_dir = parent.join(format!(
            ".{}.tmp-{}-{}",
            target_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("plansight"),
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&staging_dir)
            .with_context(|| format!("creating staging directory {}", staging_dir.display()))?;

        let write_result = (|| -> Result<BundleManifest> {
            let zstd_level = ZstdLevel::try_new(options.compression_level)
                .context("invalid Zstd compression level")?;

            // 1. statements.parquet
            let stmts_path = staging_dir.join("statements.parquet");
            write_statements_parquet(&stmts_path, &statements, zstd_level)?;
            let stmts_manifest = TableManifest {
                files: vec!["statements.parquet".to_string()],
                rows: statements.len() as u64,
                checksum_xxh3: Some(file_xxh3_hex(&stmts_path)?),
            };

            // 2. histograms.parquet
            let hists_path = staging_dir.join("histograms.parquet");
            write_histograms_parquet(&hists_path, &histograms, zstd_level)?;
            let hists_manifest = TableManifest {
                files: vec!["histograms.parquet".to_string()],
                rows: histograms.len() as u64,
                checksum_xxh3: Some(file_xxh3_hex(&hists_path)?),
            };

            // 3. executions.parquet (optional, auto-enabled by default)
            let execs_manifest = if options.include_executions && !executions.is_empty() {
                let execs_path = staging_dir.join("executions.parquet");
                write_executions_parquet(&execs_path, &executions, zstd_level)?;
                Some(TableManifest {
                    files: vec!["executions.parquet".to_string()],
                    rows: executions.len() as u64,
                    checksum_xxh3: Some(file_xxh3_hex(&execs_path)?),
                })
            } else {
                None
            };

            // 4. plan_nodes.parquet (optional, never written on redact)
            let nodes_manifest =
                if options.include_plan_nodes && !options.redact && !plan_nodes.is_empty() {
                    let nodes_path = staging_dir.join("plan_nodes.parquet");
                    write_plan_nodes_parquet(&nodes_path, &plan_nodes, zstd_level)?;
                    Some(TableManifest {
                        files: vec!["plan_nodes.parquet".to_string()],
                        rows: plan_nodes.len() as u64,
                        checksum_xxh3: Some(file_xxh3_hex(&nodes_path)?),
                    })
                } else {
                    None
                };

            let manifest = BundleManifest::new(
                AnalysisPeriod {
                    start: min_ts,
                    end: max_ts,
                },
                query_count,
                execution_count,
                options.redact,
                options.slo_threshold_ms,
                BundleTables {
                    statements: stmts_manifest,
                    histograms: hists_manifest,
                    executions: execs_manifest,
                    plan_nodes: nodes_manifest,
                },
                options.source_files.clone(),
            );

            let manifest_path = staging_dir.join(MANIFEST_FILENAME);
            let manifest_file = File::create(&manifest_path)?;
            serde_json::to_writer_pretty(&manifest_file, &manifest)?;
            manifest_file.sync_all()?;

            Ok(manifest)
        })();

        match write_result {
            Ok(manifest) => {
                // Crash-safe swap: move any existing target to a sibling backup
                // first so a rename failure never leaves both old and new missing.
                let backup_dir = if target_dir.exists() {
                    let bak = parent.join(format!(
                        ".{}.bak-{}-{}",
                        target_dir
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("plansight"),
                        std::process::id(),
                        nanos
                    ));
                    fs::rename(target_dir, &bak).with_context(|| {
                        format!(
                            "moving existing bundle {} to backup {}",
                            target_dir.display(),
                            bak.display()
                        )
                    })?;
                    Some(bak)
                } else {
                    None
                };

                if let Err(e) = fs::rename(&staging_dir, target_dir) {
                    if let Some(bak) = &backup_dir {
                        let _ = fs::rename(bak, target_dir);
                    }
                    let _ = fs::remove_dir_all(&staging_dir);
                    return Err(e).with_context(|| {
                        format!(
                            "renaming staging dir {} to {}",
                            staging_dir.display(),
                            target_dir.display()
                        )
                    });
                }

                if let Some(bak) = backup_dir {
                    if bak.is_dir() {
                        let _ = fs::remove_dir_all(&bak);
                    } else {
                        let _ = fs::remove_file(&bak);
                    }
                }
                Ok(manifest)
            }
            Err(e) => {
                let _ = fs::remove_dir_all(&staging_dir);
                Err(e)
            }
        }
    }
}

/// Reader for `.plansight` Parquet bundles.
#[derive(Debug, Clone)]
pub struct BundleReader {
    dir: PathBuf,
    manifest: BundleManifest,
}

impl BundleReader {
    /// Open and validate an existing `.plansight` bundle directory.
    pub fn open<P: AsRef<Path>>(dir: P) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let manifest_path = dir.join(MANIFEST_FILENAME);
        let file = File::open(&manifest_path)
            .with_context(|| format!("opening bundle manifest {}", manifest_path.display()))?;
        let manifest: BundleManifest = serde_json::from_reader(file)
            .with_context(|| format!("parsing bundle manifest {}", manifest_path.display()))?;

        if manifest.format != crate::manifest::BUNDLE_FORMAT_NAME {
            bail!(
                "Invalid bundle manifest format {:?} (expected {:?})",
                manifest.format,
                crate::manifest::BUNDLE_FORMAT_NAME
            );
        }
        if manifest.format_version == 0 || manifest.format_version > BUNDLE_FORMAT_VERSION {
            bail!(
                "Bundle format v{} is not supported by this build (supports v1..=v{}; \
                 file written by pg-plansight {}); upgrade pg-plansight to read it",
                manifest.format_version,
                BUNDLE_FORMAT_VERSION,
                manifest.plansight_version
            );
        }

        // Bundles are shared between people, so the manifest is untrusted.
        manifest.tables.check_file_names()?;

        Ok(Self { dir, manifest })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn manifest(&self) -> &BundleManifest {
        &self.manifest
    }

    /// Re-hash every table file that has a recorded `checksum_xxh3` and fail if
    /// any file does not match the manifest.
    pub fn verify_checksums(&self) -> Result<()> {
        let tables = &self.manifest.tables;
        let all = [
            ("statements", Some(&tables.statements)),
            ("histograms", Some(&tables.histograms)),
            ("executions", tables.executions.as_ref()),
            ("plan_nodes", tables.plan_nodes.as_ref()),
        ];
        for (name, table) in all {
            let Some(table) = table else { continue };
            let Some(expected) = table.checksum_xxh3.as_deref() else {
                continue;
            };
            let [file] = table.files.as_slice() else {
                bail!(
                    "{name} table lists {} files but has a single checksum",
                    table.files.len()
                );
            };
            let actual = file_xxh3_hex(&self.dir.join(file))
                .with_context(|| format!("hashing {name} file {file}"))?;
            if actual != expected {
                bail!("{name} file {file} checksum mismatch (expected {expected}, got {actual})");
            }
        }
        Ok(())
    }

    /// Read all rows from `statements.parquet` along with their `(row_group, row_offset)`
    /// locators for index building.
    pub fn read_statements_with_locators(&self) -> Result<Vec<(StatementRecord, usize, usize)>> {
        let mut out = Vec::with_capacity(initial_capacity(&self.manifest.tables.statements));
        for rel in &self.manifest.tables.statements.files {
            let path = self.dir.join(rel);
            let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
            let builder = open_table(file, &statements_schema())?;
            let num_row_groups = builder.metadata().num_row_groups();
            drop(builder);

            for rg in 0..num_row_groups {
                let file = File::open(&path)?;
                let reader = open_table(file, &statements_schema())?
                    .with_row_groups(vec![rg])
                    .build()?;
                let mut offset_in_rg = 0usize;
                for batch in reader {
                    let batch = batch?;
                    let rows = decode_statements_batch(&batch)?;
                    for rec in rows {
                        out.push((rec, rg, offset_in_rg));
                        offset_in_rg += 1;
                    }
                }
            }
        }
        Ok(out)
    }

    /// Read all statement records from `statements.parquet`.
    pub fn read_statements(&self) -> Result<Vec<StatementRecord>> {
        Ok(self
            .read_statements_with_locators()?
            .into_iter()
            .map(|(rec, _, _)| rec)
            .collect())
    }

    /// Hydrate a single [`StatementRecord`] by its exact `(row_group, row_offset)`
    /// locator stored in `index.sqlite` — reads only that one row group.
    pub fn read_statement_at(
        &self,
        row_group: usize,
        row_offset: usize,
    ) -> Result<StatementRecord> {
        let rel = self
            .manifest
            .tables
            .statements
            .files
            .first()
            .context("bundle has no statements.parquet file")?;
        let path = self.dir.join(rel);
        let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
        let reader = open_table(file, &statements_schema())?
            .with_row_groups(vec![row_group])
            .with_offset(row_offset)
            .with_limit(1)
            .build()?;

        for batch in reader {
            let batch = batch?;
            if batch.num_rows() > 0 {
                return decode_statement_row(&batch, 0);
            }
        }
        bail!(
            "statement locator (rg={row_group}, offset={row_offset}) out of bounds in {}",
            path.display()
        )
    }

    /// Read all rows from `histograms.parquet`.
    pub fn read_histograms(&self) -> Result<Vec<HistogramRecord>> {
        let mut out = Vec::with_capacity(initial_capacity(&self.manifest.tables.histograms));
        for rel in &self.manifest.tables.histograms.files {
            let path = self.dir.join(rel);
            let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
            let reader = open_table(file, &histograms_schema())?.build()?;
            for batch in reader {
                let batch = batch?;
                out.extend(decode_histograms_batch(&batch)?);
            }
        }
        Ok(out)
    }

    /// Read raw execution records for a specific `(fingerprint, database)`,
    /// optionally filtered to `time_window`. Reads only the Parquet pages whose
    /// min/max values can contain a match; `executions.parquet` is sorted by
    /// database and fingerprint, so those are the pages of this one query.
    pub fn read_executions_for(
        &self,
        fingerprint: &str,
        database: Option<&str>,
        time_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<Vec<ExecutionRecord>> {
        let Some(exec_manifest) = &self.manifest.tables.executions else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for rel in &exec_manifest.files {
            let path = self.dir.join(rel);
            let read = |page_index| {
                read_executions_file(&path, page_index, fingerprint, database, time_window)
            };
            // The page index only saves time, so a damaged one must not hide rows.
            let rows = read(PageIndexPolicy::Optional).or_else(|error| {
                warn!(%error, path = %path.display(), "Reading executions without the page index");
                read(PageIndexPolicy::Skip)
            })?;
            out.extend(rows);
        }
        Ok(out)
    }

    /// Load the entire bundle into a `HashMap<String, ProcessedQuery>` (lossless
    /// restoration of stats, histograms, executions, and precomputed analyses).
    pub fn to_processed_queries(&self) -> Result<hashbrown::HashMap<String, ProcessedQuery>> {
        let statements = self.read_statements()?;
        let histograms = self.read_histograms()?;

        let mut hist_by_key: HashMap<(String, Option<String>), Vec<HistogramRecord>> =
            HashMap::new();
        for h in histograms {
            hist_by_key
                .entry((h.fingerprint.clone(), h.database.clone()))
                .or_default()
                .push(h);
        }

        let mut exec_by_key: HashMap<(String, Option<String>), Vec<ExecutionRecord>> =
            HashMap::new();
        if let Some(exec_manifest) = &self.manifest.tables.executions {
            for rel in &exec_manifest.files {
                let path = self.dir.join(rel);
                let file = File::open(&path)?;
                let reader = open_executions(file, ArrowReaderOptions::new())?.build()?;
                for batch in reader {
                    let batch = batch?;
                    let fp_col = batch.column(0).as_string::<i32>();
                    let db_col = batch.column(1).as_dictionary::<Int32Type>();
                    let db_vals = db_col.values().as_string::<i32>();
                    let ts_col = batch.column(2).as_primitive::<TimestampMicrosecondType>();
                    let dur_col = batch
                        .column(3)
                        .as_primitive::<arrow_array::types::Float64Type>();
                    for i in 0..batch.num_rows() {
                        let fp = fp_col.value(i).to_string();
                        let db = if db_col.is_null(i) {
                            None
                        } else {
                            Some(db_vals.value(db_col.keys().value(i) as usize).to_string())
                        };
                        let ts = Utc
                            .timestamp_micros(ts_col.value(i))
                            .single()
                            .unwrap_or_else(Utc::now);
                        exec_by_key
                            .entry((fp, db))
                            .or_default()
                            .push(ExecutionRecord {
                                timestamp: ts,
                                duration_ms: dur_col.value(i),
                            });
                    }
                }
            }
        }

        let mut queries = hashbrown::HashMap::with_capacity(statements.len());
        for stmt in statements {
            let key = stmt.group_key();
            let lookup = (stmt.fingerprint.clone(), stmt.database.clone());
            let hists = hist_by_key.remove(&lookup).unwrap_or_default();
            let execs = exec_by_key.remove(&lookup).unwrap_or_default();
            queries.insert(key, stmt.to_processed_query(&hists, execs));
        }

        Ok(queries)
    }

    /// Downward conversion from a Parquet bundle to a legacy JSON v3 [`AnalysisExport`].
    pub fn to_analysis_export(&self) -> Result<AnalysisExport> {
        let queries = self.to_processed_queries()?;
        let std_map: HashMap<String, ProcessedQuery> = queries.into_iter().collect();
        let mut export = AnalysisExport::from_processed_queries(
            std_map,
            self.manifest.metadata.source_files.clone(),
        );
        if self.manifest.redacted {
            export.redact();
        }
        Ok(export)
    }
}

// ---------------------------------------------------------------------------
// Parquet page pruning
// ---------------------------------------------------------------------------

fn read_executions_file(
    path: &Path,
    page_index: PageIndexPolicy,
    fingerprint: &str,
    database: Option<&str>,
    time_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Result<Vec<ExecutionRecord>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let builder = open_executions(
        file,
        ArrowReaderOptions::new().with_page_index_policy(page_index),
    )?;
    let mut out = Vec::new();
    let (row_groups, selection) =
        select_execution_pages(builder.metadata(), fingerprint, time_window);
    if row_groups.is_empty() {
        return Ok(out);
    }

    let reader = builder
        .with_row_groups(row_groups)
        .with_row_selection(selection)
        .build()?;
    for batch in reader {
        let batch = batch?;
        let fp_col = batch.column(0).as_string::<i32>();
        let db_col = batch.column(1).as_dictionary::<Int32Type>();
        let db_vals = db_col.values().as_string::<i32>();
        let ts_col = batch.column(2).as_primitive::<TimestampMicrosecondType>();
        let dur_col = batch
            .column(3)
            .as_primitive::<arrow_array::types::Float64Type>();

        for i in 0..batch.num_rows() {
            if fp_col.value(i) != fingerprint {
                continue;
            }
            let row_db = if db_col.is_null(i) {
                None
            } else {
                Some(db_vals.value(db_col.keys().value(i) as usize))
            };
            if row_db != database {
                continue;
            }
            let ts = Utc
                .timestamp_micros(ts_col.value(i))
                .single()
                .unwrap_or_else(Utc::now);
            if let Some((start, end)) = time_window
                && (ts < start || ts > end)
            {
                continue;
            }
            out.push(ExecutionRecord {
                timestamp: ts,
                duration_ms: dur_col.value(i),
            });
        }
    }
    Ok(out)
}

/// Row groups of `executions.parquet` that can hold rows of `fingerprint` inside
/// `time_window`, and the rows to read in them. A row group without a usable page
/// index is read whole.
fn select_execution_pages(
    meta: &ParquetMetaData,
    fingerprint: &str,
    time_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> (Vec<usize>, RowSelection) {
    let fingerprint = fingerprint.as_bytes();
    let window = time_window.map(|(start, end)| (start.timestamp_micros(), end.timestamp_micros()));

    let mut row_groups = Vec::new();
    let mut selectors = Vec::new();
    for rg in 0..meta.num_row_groups() {
        let rows = meta.row_group(rg).num_rows().max(0) as usize;
        let mut selection = RowSelection::from(vec![RowSelector::select(rows)]);

        if let Some(pages) = select_pages(meta, rg, EXECUTIONS_FINGERPRINT_COL, |index, page| {
            let ColumnIndexMetaData::BYTE_ARRAY(index) = index else {
                return true;
            };
            index.min_value(page).is_none_or(|min| min <= fingerprint)
                && index.max_value(page).is_none_or(|max| max >= fingerprint)
        }) {
            selection = selection.intersection(&pages);
        }
        if let Some((start, end)) = window
            && let Some(pages) =
                select_pages(meta, rg, EXECUTIONS_EXECUTED_AT_COL, |index, page| {
                    let ColumnIndexMetaData::INT64(index) = index else {
                        return true;
                    };
                    index.min_value(page).is_none_or(|min| *min <= end)
                        && index.max_value(page).is_none_or(|max| *max >= start)
                })
        {
            selection = selection.intersection(&pages);
        }

        if selection.selects_any() {
            row_groups.push(rg);
            selectors.extend(Vec::<RowSelector>::from(selection));
        }
    }
    (row_groups, selectors.into())
}

/// Rows of the pages of one column chunk for which `keep` is true. `None` when
/// the file has no page index for the column, or one that does not describe it:
/// bundles are shared between people, so the index is untrusted.
fn select_pages(
    meta: &ParquetMetaData,
    row_group: usize,
    column: usize,
    keep: impl Fn(&ColumnIndexMetaData, usize) -> bool,
) -> Option<RowSelection> {
    let rows = usize::try_from(meta.row_group(row_group).num_rows()).ok()?;
    let index = meta.page_index_for_row_group(row_group);
    let column_index = index.column_index(column)?;
    let starts: Vec<usize> = index
        .offset_index(column)?
        .page_locations()
        .iter()
        .map(|page| usize::try_from(page.first_row_index).ok())
        .collect::<Option<_>>()?;
    let is_consistent = column_index.num_pages() == starts.len() as u64
        && starts.first() == Some(&0)
        && starts.is_sorted()
        && starts.last().is_some_and(|&last| last <= rows);
    if !is_consistent {
        return None;
    }

    let ends = starts.iter().skip(1).copied().chain([rows]);
    Some(
        starts
            .iter()
            .zip(ends)
            .enumerate()
            .map(|(page, (&start, end))| {
                if keep(column_index, page) {
                    RowSelector::select(end - start)
                } else {
                    RowSelector::skip(end - start)
                }
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Parquet writing helpers
// ---------------------------------------------------------------------------

fn write_statements_parquet(
    path: &Path,
    rows: &[StatementRecord],
    zstd_level: ZstdLevel,
) -> Result<()> {
    let schema = statements_schema();
    let mut props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(zstd_level))
        .set_max_row_group_row_count(Some(STATEMENTS_ROW_GROUP_ROWS))
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_column_bloom_filter_enabled(ColumnPath::from("fingerprint"), true)
        .set_column_bloom_filter_fpp(ColumnPath::from("fingerprint"), 0.01)
        .set_column_bloom_filter_enabled(ColumnPath::from("query_id"), true)
        .set_column_bloom_filter_fpp(ColumnPath::from("query_id"), 0.01);

    // Disable min/max stats on large text/JSON columns to keep footers compact.
    for col in [
        "original_query",
        "normalized_query",
        "formatted_query",
        "plan",
        "complexity_json",
        "metadata_json",
        "plan_analysis_json",
        "regression_analysis_json",
    ] {
        props = props.set_column_statistics_enabled(ColumnPath::from(col), EnabledStatistics::None);
    }

    let file = File::create(path)?;
    let mut writer = ArrowWriter::try_new(file, schema.clone(), Some(props.build()))?;

    for chunk in rows.chunks(STATEMENTS_ROW_GROUP_ROWS) {
        let batch = build_statements_batch(schema.clone(), chunk)?;
        writer.write(&batch)?;
        writer.flush()?;
    }

    let file = writer.into_inner()?;
    file.sync_all()?;
    Ok(())
}

fn build_statements_batch(
    schema: arrow_schema::SchemaRef,
    rows: &[StatementRecord],
) -> Result<RecordBatch> {
    let n = rows.len();
    let mut fingerprint = StringBuilder::with_capacity(n, n * 16);
    let mut database = StringDictionaryBuilder::<Int32Type>::new();
    let mut query_id = Int64Builder::with_capacity(n);
    let mut plan_shape_hash = UInt64Builder::with_capacity(n);
    let mut original_query = StringBuilder::new();
    let mut normalized_query = StringBuilder::new();
    let mut formatted_query = StringBuilder::new();
    let mut plan = StringBuilder::new();
    let mut plan_format = StringDictionaryBuilder::<Int32Type>::new();
    let mut planning_time_ms = Float64Builder::with_capacity(n);
    let mut execution_time_ms = Float64Builder::with_capacity(n);
    let mut count = UInt64Builder::with_capacity(n);
    let mut total_duration_ms = Float64Builder::with_capacity(n);
    let mut sum_sq_duration_ms = Float64Builder::with_capacity(n);
    let mut min_duration_ms = Float64Builder::with_capacity(n);
    let mut max_duration_ms = Float64Builder::with_capacity(n);
    let mut mean_duration_ms = Float64Builder::with_capacity(n);
    let mut std_dev_ms = Float64Builder::with_capacity(n);
    let mut min_timestamp = TimestampMicrosecondBuilder::with_capacity(n).with_timezone("UTC");
    let mut max_timestamp = TimestampMicrosecondBuilder::with_capacity(n).with_timezone("UTC");
    let mut p25_ms = Float64Builder::with_capacity(n);
    let mut p50_ms = Float64Builder::with_capacity(n);
    let mut p90_ms = Float64Builder::with_capacity(n);
    let mut p95_ms = Float64Builder::with_capacity(n);
    let mut p99_ms = Float64Builder::with_capacity(n);
    let mut percentiles_estimated = BooleanBuilder::with_capacity(n);
    let mut slo_breaches = Int64Builder::with_capacity(n);
    let mut latency_buckets = FixedSizeListBuilder::new(
        Int64Builder::with_capacity(n * LATENCY_BUCKET_COUNT),
        LATENCY_BUCKET_COUNT as i32,
    );
    let mut complexity_score = Float64Builder::with_capacity(n);
    let mut complexity_class = StringDictionaryBuilder::<Int32Type>::new();
    let mut operation = StringDictionaryBuilder::<Int32Type>::new();
    let mut workload_type = StringDictionaryBuilder::<Int32Type>::new();
    let mut regression_status = StringDictionaryBuilder::<Int32Type>::new();
    let mut plan_assessment = StringDictionaryBuilder::<Int32Type>::new();
    let mut total_findings = UInt32Builder::with_capacity(n);
    let mut critical_findings = UInt32Builder::with_capacity(n);
    let mut high_findings = UInt32Builder::with_capacity(n);
    let mut complexity_json = StringBuilder::new();
    let mut metadata_json = StringBuilder::new();
    let mut plan_analysis_json = StringBuilder::new();
    let mut regression_analysis_json = StringBuilder::new();
    let mut plan_timestamp = TimestampMicrosecondBuilder::with_capacity(n).with_timezone("UTC");

    for r in rows {
        fingerprint.append_value(&r.fingerprint);
        database.append_option(r.database.as_deref());
        query_id.append_option(r.query_id);
        plan_shape_hash.append_value(r.plan_shape_hash);
        original_query.append_option(r.original_query.as_deref());
        normalized_query.append_option(r.normalized_query.as_deref());
        formatted_query.append_option(r.formatted_query.as_deref());
        plan.append_option(r.plan.as_deref());
        plan_format.append_option(r.plan_format.as_deref());
        planning_time_ms.append_option(r.planning_time_ms);
        execution_time_ms.append_option(r.execution_time_ms);
        count.append_value(r.count);
        total_duration_ms.append_value(r.total_duration_ms);
        sum_sq_duration_ms.append_option(r.sum_sq_duration_ms);
        min_duration_ms.append_value(r.min_duration_ms);
        max_duration_ms.append_value(r.max_duration_ms);
        mean_duration_ms.append_value(r.mean_duration_ms);
        std_dev_ms.append_value(r.std_dev_ms);
        min_timestamp.append_value(r.min_timestamp.timestamp_micros());
        max_timestamp.append_value(r.max_timestamp.timestamp_micros());
        p25_ms.append_option(r.p25_ms);
        p50_ms.append_option(r.p50_ms);
        p90_ms.append_option(r.p90_ms);
        p95_ms.append_option(r.p95_ms);
        p99_ms.append_option(r.p99_ms);
        percentiles_estimated.append_value(r.percentiles_estimated);
        slo_breaches.append_option(r.slo_breaches);
        match &r.latency_buckets {
            Some(buckets) => {
                for &b in buckets {
                    latency_buckets.values().append_value(b);
                }
                latency_buckets.append(true);
            }
            None => {
                for _ in 0..LATENCY_BUCKET_COUNT {
                    latency_buckets.values().append_value(0);
                }
                latency_buckets.append(false);
            }
        }
        complexity_score.append_option(r.complexity_score);
        complexity_class.append_option(r.complexity_class.as_deref());
        operation.append_option(r.operation.as_deref());
        workload_type.append_option(r.workload_type.as_deref());
        regression_status.append_option(r.regression_status.as_deref());
        plan_assessment.append_option(r.plan_assessment.as_deref());
        total_findings.append_option(r.total_findings);
        critical_findings.append_option(r.critical_findings);
        high_findings.append_option(r.high_findings);
        complexity_json.append_option(r.complexity_json.as_deref());
        metadata_json.append_option(r.metadata_json.as_deref());
        plan_analysis_json.append_option(r.plan_analysis_json.as_deref());
        regression_analysis_json.append_option(r.regression_analysis_json.as_deref());
        plan_timestamp.append_option(r.plan_timestamp.map(|t| t.timestamp_micros()));
    }

    let columns: Vec<ArrayRef> = vec![
        Arc::new(fingerprint.finish()),
        Arc::new(database.finish()),
        Arc::new(query_id.finish()),
        Arc::new(plan_shape_hash.finish()),
        Arc::new(original_query.finish()),
        Arc::new(normalized_query.finish()),
        Arc::new(formatted_query.finish()),
        Arc::new(plan.finish()),
        Arc::new(plan_format.finish()),
        Arc::new(planning_time_ms.finish()),
        Arc::new(execution_time_ms.finish()),
        Arc::new(count.finish()),
        Arc::new(total_duration_ms.finish()),
        Arc::new(sum_sq_duration_ms.finish()),
        Arc::new(min_duration_ms.finish()),
        Arc::new(max_duration_ms.finish()),
        Arc::new(mean_duration_ms.finish()),
        Arc::new(std_dev_ms.finish()),
        Arc::new(min_timestamp.finish()),
        Arc::new(max_timestamp.finish()),
        Arc::new(p25_ms.finish()),
        Arc::new(p50_ms.finish()),
        Arc::new(p90_ms.finish()),
        Arc::new(p95_ms.finish()),
        Arc::new(p99_ms.finish()),
        Arc::new(percentiles_estimated.finish()),
        Arc::new(slo_breaches.finish()),
        Arc::new(latency_buckets.finish()),
        Arc::new(complexity_score.finish()),
        Arc::new(complexity_class.finish()),
        Arc::new(operation.finish()),
        Arc::new(workload_type.finish()),
        Arc::new(regression_status.finish()),
        Arc::new(plan_assessment.finish()),
        Arc::new(total_findings.finish()),
        Arc::new(critical_findings.finish()),
        Arc::new(high_findings.finish()),
        Arc::new(complexity_json.finish()),
        Arc::new(metadata_json.finish()),
        Arc::new(plan_analysis_json.finish()),
        Arc::new(regression_analysis_json.finish()),
        Arc::new(plan_timestamp.finish()),
    ];

    Ok(RecordBatch::try_new(schema, columns)?)
}

fn write_histograms_parquet(
    path: &Path,
    rows: &[HistogramRecord],
    zstd_level: ZstdLevel,
) -> Result<()> {
    let schema = histograms_schema();
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(zstd_level))
        .set_max_row_group_row_count(Some(HISTOGRAMS_ROW_GROUP_ROWS))
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_column_bloom_filter_enabled(ColumnPath::from("fingerprint"), true)
        .set_column_bloom_filter_fpp(ColumnPath::from("fingerprint"), 0.01)
        .build();

    let file = File::create(path)?;
    let mut writer = ArrowWriter::try_new(file, schema.clone(), Some(props))?;

    for chunk in rows.chunks(HISTOGRAMS_ROW_GROUP_ROWS) {
        let n = chunk.len();
        let mut fingerprint = StringBuilder::with_capacity(n, n * 16);
        let mut database = StringDictionaryBuilder::<Int32Type>::new();
        let mut bucket_start = TimestampMicrosecondBuilder::with_capacity(n).with_timezone("UTC");
        let mut count = UInt64Builder::with_capacity(n);
        let mut total_duration_ms = Float64Builder::with_capacity(n);
        let mut min_duration_ms = Float64Builder::with_capacity(n);
        let mut max_duration_ms = Float64Builder::with_capacity(n);
        let mut mean_duration_ms = Float64Builder::with_capacity(n);

        for r in chunk {
            fingerprint.append_value(&r.fingerprint);
            database.append_option(r.database.as_deref());
            bucket_start.append_value(r.bucket_start.timestamp_micros());
            count.append_value(r.count);
            total_duration_ms.append_value(r.total_duration_ms);
            min_duration_ms.append_value(r.min_duration_ms);
            max_duration_ms.append_value(r.max_duration_ms);
            mean_duration_ms.append_value(r.mean_duration_ms);
        }

        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(fingerprint.finish()),
                Arc::new(database.finish()),
                Arc::new(bucket_start.finish()),
                Arc::new(count.finish()),
                Arc::new(total_duration_ms.finish()),
                Arc::new(min_duration_ms.finish()),
                Arc::new(max_duration_ms.finish()),
                Arc::new(mean_duration_ms.finish()),
            ],
        )?;
        writer.write(&batch)?;
    }

    let file = writer.into_inner()?;
    file.sync_all()?;
    Ok(())
}

fn write_executions_parquet(
    path: &Path,
    rows: &[ExecutionRow],
    zstd_level: ZstdLevel,
) -> Result<()> {
    let schema = executions_schema();
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(zstd_level))
        .set_max_row_group_row_count(Some(EXECUTIONS_ROW_GROUP_ROWS))
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_column_bloom_filter_enabled(ColumnPath::from("fingerprint"), true)
        .set_column_bloom_filter_fpp(ColumnPath::from("fingerprint"), 0.01)
        .build();

    let file = File::create(path)?;
    let mut writer = ArrowWriter::try_new(file, schema.clone(), Some(props))?;

    for chunk in rows.chunks(EXECUTIONS_ROW_GROUP_ROWS) {
        let n = chunk.len();
        let mut fingerprint = StringBuilder::with_capacity(n, n * 16);
        let mut database = StringDictionaryBuilder::<Int32Type>::new();
        let mut executed_at = TimestampMicrosecondBuilder::with_capacity(n).with_timezone("UTC");
        let mut duration_ms = Float64Builder::with_capacity(n);

        for r in chunk {
            fingerprint.append_value(&r.fingerprint);
            database.append_option(r.database.as_deref());
            executed_at.append_value(r.executed_at.timestamp_micros());
            duration_ms.append_value(r.duration_ms);
        }

        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(fingerprint.finish()),
                Arc::new(database.finish()),
                Arc::new(executed_at.finish()),
                Arc::new(duration_ms.finish()),
            ],
        )?;
        writer.write(&batch)?;
    }

    let file = writer.into_inner()?;
    file.sync_all()?;
    Ok(())
}

fn write_plan_nodes_parquet(
    path: &Path,
    rows: &[FlattenedPlanNode],
    zstd_level: ZstdLevel,
) -> Result<()> {
    let schema = plan_nodes_schema();
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(zstd_level))
        .set_max_row_group_row_count(Some(PLAN_NODES_ROW_GROUP_ROWS))
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_column_bloom_filter_enabled(ColumnPath::from("fingerprint"), true)
        .set_column_bloom_filter_fpp(ColumnPath::from("fingerprint"), 0.01)
        .set_column_statistics_enabled(ColumnPath::from("properties_json"), EnabledStatistics::None)
        .build();

    let file = File::create(path)?;
    let mut writer = ArrowWriter::try_new(file, schema.clone(), Some(props))?;

    for chunk in rows.chunks(PLAN_NODES_ROW_GROUP_ROWS) {
        let n = chunk.len();
        let mut fingerprint = StringBuilder::with_capacity(n, n * 16);
        let mut database = StringDictionaryBuilder::<Int32Type>::new();
        let mut node_ordinal = UInt32Builder::with_capacity(n);
        let mut parent_ordinal = UInt32Builder::with_capacity(n);
        let mut depth = UInt16Builder::with_capacity(n);
        let mut node_type = StringDictionaryBuilder::<Int32Type>::new();
        let mut relation_name = StringDictionaryBuilder::<Int32Type>::new();
        let mut index_name = StringDictionaryBuilder::<Int32Type>::new();
        let mut startup_cost = Float64Builder::with_capacity(n);
        let mut min_total_cost = Float64Builder::with_capacity(n);
        let mut max_total_cost = Float64Builder::with_capacity(n);
        let mut estimated_rows = UInt64Builder::with_capacity(n);
        let mut estimated_width = UInt32Builder::with_capacity(n);
        let mut actual_time_ms = Float64Builder::with_capacity(n);
        let mut actual_rows = UInt64Builder::with_capacity(n);
        let mut actual_loops = UInt32Builder::with_capacity(n);
        let mut properties_json = StringBuilder::new();

        for r in chunk {
            fingerprint.append_value(&r.fingerprint);
            database.append_option(r.database.as_deref());
            node_ordinal.append_value(r.node_ordinal);
            parent_ordinal.append_option(r.parent_ordinal);
            depth.append_value(r.depth);
            node_type.append_value(&r.node_type);
            relation_name.append_option(r.relation_name.as_deref());
            index_name.append_option(r.index_name.as_deref());
            startup_cost.append_value(r.startup_cost);
            min_total_cost.append_value(r.min_total_cost);
            max_total_cost.append_value(r.max_total_cost);
            estimated_rows.append_value(r.estimated_rows);
            estimated_width.append_value(r.estimated_width);
            actual_time_ms.append_option(r.actual_time_ms);
            actual_rows.append_option(r.actual_rows);
            actual_loops.append_option(r.actual_loops);
            properties_json.append_option(r.properties_json.as_deref());
        }

        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(fingerprint.finish()),
                Arc::new(database.finish()),
                Arc::new(node_ordinal.finish()),
                Arc::new(parent_ordinal.finish()),
                Arc::new(depth.finish()),
                Arc::new(node_type.finish()),
                Arc::new(relation_name.finish()),
                Arc::new(index_name.finish()),
                Arc::new(startup_cost.finish()),
                Arc::new(min_total_cost.finish()),
                Arc::new(max_total_cost.finish()),
                Arc::new(estimated_rows.finish()),
                Arc::new(estimated_width.finish()),
                Arc::new(actual_time_ms.finish()),
                Arc::new(actual_rows.finish()),
                Arc::new(actual_loops.finish()),
                Arc::new(properties_json.finish()),
            ],
        )?;
        writer.write(&batch)?;
    }

    let file = writer.into_inner()?;
    file.sync_all()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Parquet decoding helpers (resolve columns by name for schema evolution)
// ---------------------------------------------------------------------------

/// Open a Parquet table, and refuse a column that has another type than `expected`.
/// The helpers below would panic on it. A missing column is accepted here, because
/// older versions wrote fewer columns.
fn open_table(file: File, expected: &Schema) -> Result<ParquetRecordBatchReaderBuilder<File>> {
    open_table_with(file, expected, ArrowReaderOptions::new())
}

fn open_table_with(
    file: File,
    expected: &Schema,
    options: ArrowReaderOptions,
) -> Result<ParquetRecordBatchReaderBuilder<File>> {
    let builder = ParquetRecordBatchReaderBuilder::try_new_with_options(file, options)?;
    for field in expected.fields() {
        if let Some((_, found)) = builder.schema().column_with_name(field.name())
            && !found.data_type().equals_datatype(field.data_type())
        {
            bail!(
                "bundle column {:?} has type {}, expected {}",
                field.name(),
                found.data_type(),
                field.data_type()
            );
        }
    }
    Ok(builder)
}

/// Like [`open_table`] for `executions.parquet`, whose columns are read by position.
fn open_executions(
    file: File,
    options: ArrowReaderOptions,
) -> Result<ParquetRecordBatchReaderBuilder<File>> {
    let expected = executions_schema();
    let builder = open_table_with(file, &expected, options)?;
    let found = builder.schema().fields();
    for (index, field) in expected.fields().iter().enumerate() {
        if found.get(index).map(|f| f.name()) != Some(field.name()) {
            bail!("bundle column {:?} is missing or misplaced", field.name());
        }
    }
    Ok(builder)
}

fn opt_str_col(batch: &RecordBatch, name: &str, row: usize) -> Option<String> {
    let col = batch.column_by_name(name)?;
    if col.is_null(row) {
        return None;
    }
    if let Some(s) = col.as_string_opt::<i32>() {
        Some(s.value(row).to_string())
    } else if let Some(d) = col.as_dictionary_opt::<Int32Type>() {
        let vals = d.values().as_string::<i32>();
        Some(vals.value(d.keys().value(row) as usize).to_string())
    } else {
        None
    }
}

fn opt_f64_col(batch: &RecordBatch, name: &str, row: usize) -> Option<f64> {
    let col = batch.column_by_name(name)?;
    if col.is_null(row) {
        return None;
    }
    Some(
        col.as_primitive::<arrow_array::types::Float64Type>()
            .value(row),
    )
}

fn opt_i64_col(batch: &RecordBatch, name: &str, row: usize) -> Option<i64> {
    let col = batch.column_by_name(name)?;
    if col.is_null(row) {
        return None;
    }
    Some(col.as_primitive::<Int64Type>().value(row))
}

fn opt_u64_col(batch: &RecordBatch, name: &str, row: usize) -> Option<u64> {
    let col = batch.column_by_name(name)?;
    if col.is_null(row) {
        return None;
    }
    Some(
        col.as_primitive::<arrow_array::types::UInt64Type>()
            .value(row),
    )
}

fn opt_u32_col(batch: &RecordBatch, name: &str, row: usize) -> Option<u32> {
    let col = batch.column_by_name(name)?;
    if col.is_null(row) {
        return None;
    }
    Some(
        col.as_primitive::<arrow_array::types::UInt32Type>()
            .value(row),
    )
}

fn opt_bool_col(batch: &RecordBatch, name: &str, row: usize) -> Option<bool> {
    let col = batch.column_by_name(name)?;
    if col.is_null(row) {
        return None;
    }
    Some(col.as_boolean().value(row))
}

fn ts_col(batch: &RecordBatch, name: &str, row: usize) -> DateTime<Utc> {
    opt_ts_col(batch, name, row).unwrap_or_else(Utc::now)
}

fn opt_ts_col(batch: &RecordBatch, name: &str, row: usize) -> Option<DateTime<Utc>> {
    let col = batch.column_by_name(name)?;
    if col.is_null(row) {
        return None;
    }
    let micros = col.as_primitive::<TimestampMicrosecondType>().value(row);
    Utc.timestamp_micros(micros).single()
}

fn opt_latency_buckets_col(
    batch: &RecordBatch,
    name: &str,
    row: usize,
) -> Option<[i64; LATENCY_BUCKET_COUNT]> {
    let col = batch.column_by_name(name)?;
    if col.is_null(row) {
        return None;
    }
    let list = col.as_fixed_size_list();
    let arr = list.value(row);
    let prim = arr.as_primitive::<Int64Type>();
    if prim.len() != LATENCY_BUCKET_COUNT {
        return None;
    }
    let mut out = [0i64; LATENCY_BUCKET_COUNT];
    for (dst, idx) in out.iter_mut().zip(0..LATENCY_BUCKET_COUNT) {
        *dst = prim.value(idx);
    }
    Some(out)
}

fn decode_statements_batch(batch: &RecordBatch) -> Result<Vec<StatementRecord>> {
    let mut out = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        out.push(decode_statement_row(batch, row)?);
    }
    Ok(out)
}

fn decode_statement_row(batch: &RecordBatch, row: usize) -> Result<StatementRecord> {
    let fingerprint = opt_str_col(batch, "fingerprint", row)
        .context("missing required 'fingerprint' column in statements.parquet")?;
    Ok(StatementRecord {
        fingerprint,
        database: opt_str_col(batch, "database", row),
        query_id: opt_i64_col(batch, "query_id", row),
        plan_shape_hash: opt_u64_col(batch, "plan_shape_hash", row).unwrap_or(0),
        original_query: opt_str_col(batch, "original_query", row),
        normalized_query: opt_str_col(batch, "normalized_query", row),
        formatted_query: opt_str_col(batch, "formatted_query", row),
        plan: opt_str_col(batch, "plan", row),
        plan_format: opt_str_col(batch, "plan_format", row),
        planning_time_ms: opt_f64_col(batch, "planning_time_ms", row),
        execution_time_ms: opt_f64_col(batch, "execution_time_ms", row),
        count: opt_u64_col(batch, "count", row).unwrap_or(0),
        total_duration_ms: opt_f64_col(batch, "total_duration_ms", row).unwrap_or(0.0),
        sum_sq_duration_ms: opt_f64_col(batch, "sum_sq_duration_ms", row),
        min_duration_ms: opt_f64_col(batch, "min_duration_ms", row).unwrap_or(0.0),
        max_duration_ms: opt_f64_col(batch, "max_duration_ms", row).unwrap_or(0.0),
        mean_duration_ms: opt_f64_col(batch, "mean_duration_ms", row).unwrap_or(0.0),
        std_dev_ms: opt_f64_col(batch, "std_dev_ms", row).unwrap_or(0.0),
        min_timestamp: ts_col(batch, "min_timestamp", row),
        max_timestamp: ts_col(batch, "max_timestamp", row),
        p25_ms: opt_f64_col(batch, "p25_ms", row),
        p50_ms: opt_f64_col(batch, "p50_ms", row),
        p90_ms: opt_f64_col(batch, "p90_ms", row),
        p95_ms: opt_f64_col(batch, "p95_ms", row),
        p99_ms: opt_f64_col(batch, "p99_ms", row),
        percentiles_estimated: opt_bool_col(batch, "percentiles_estimated", row).unwrap_or(false),
        slo_breaches: opt_i64_col(batch, "slo_breaches", row),
        latency_buckets: opt_latency_buckets_col(batch, "latency_buckets", row),
        complexity_score: opt_f64_col(batch, "complexity_score", row),
        complexity_class: opt_str_col(batch, "complexity_class", row),
        operation: opt_str_col(batch, "operation", row),
        workload_type: opt_str_col(batch, "workload_type", row),
        regression_status: opt_str_col(batch, "regression_status", row),
        plan_assessment: opt_str_col(batch, "plan_assessment", row),
        total_findings: opt_u32_col(batch, "total_findings", row),
        critical_findings: opt_u32_col(batch, "critical_findings", row),
        high_findings: opt_u32_col(batch, "high_findings", row),
        complexity_json: opt_str_col(batch, "complexity_json", row),
        metadata_json: opt_str_col(batch, "metadata_json", row),
        plan_analysis_json: opt_str_col(batch, "plan_analysis_json", row),
        regression_analysis_json: opt_str_col(batch, "regression_analysis_json", row),
        plan_timestamp: opt_ts_col(batch, "plan_timestamp", row),
    })
}

fn decode_histograms_batch(batch: &RecordBatch) -> Result<Vec<HistogramRecord>> {
    let mut out = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        out.push(HistogramRecord {
            fingerprint: opt_str_col(batch, "fingerprint", row)
                .context("missing 'fingerprint' in histograms.parquet")?,
            database: opt_str_col(batch, "database", row),
            bucket_start: ts_col(batch, "bucket_start", row),
            count: opt_u64_col(batch, "count", row).unwrap_or(0),
            total_duration_ms: opt_f64_col(batch, "total_duration_ms", row).unwrap_or(0.0),
            min_duration_ms: opt_f64_col(batch, "min_duration_ms", row).unwrap_or(0.0),
            max_duration_ms: opt_f64_col(batch, "max_duration_ms", row).unwrap_or(0.0),
            mean_duration_ms: opt_f64_col(batch, "mean_duration_ms", row).unwrap_or(0.0),
        });
    }
    Ok(out)
}

/// `rows` comes from the manifest and may be wrong, so it is only a hint.
fn initial_capacity(table: &TableManifest) -> usize {
    table.rows.min(64 * 1024) as usize
}

fn file_xxh3_hex(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:016x}", hasher.digest()))
}

/// Detect whether an export target path should use JSON or Parquet bundle format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Parquet,
    Json,
}

impl ExportFormat {
    /// Auto-detect format from file path: `.json` -> JSON v3; everything else -> Parquet bundle.
    pub fn detect_from_path(path: &Path) -> Self {
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("json") => Self::Json,
            _ => Self::Parquet,
        }
    }
}

/// Re-export for callers mapping PG text/JSON plans.
pub fn infer_plan_format(plan: &str) -> ExportedPlanFormat {
    if pg_plansight_core::parsing::format_detection::looks_like_json_start(plan) {
        ExportedPlanFormat::Json
    } else {
        ExportedPlanFormat::Text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATABASES: [Option<&str>; 3] = [None, Some("billing"), Some("shop")];

    fn fingerprint(group: usize) -> String {
        format!(
            "{:016x}",
            (group as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        )
    }

    fn at(second: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_780_000_000 + second, 0).unwrap()
    }

    /// 20 fingerprints, each in three databases, one execution per second.
    fn write_bundle(dir: &Path, rows_per_group: usize) -> BundleReader {
        let mut rows = Vec::new();
        for group in 0..20 {
            for (offset, database) in DATABASES.iter().enumerate() {
                for i in 0..rows_per_group {
                    rows.push(ExecutionRow {
                        fingerprint: fingerprint(group),
                        database: database.map(str::to_string),
                        executed_at: at(i as i64),
                        duration_ms: (group * 1000 + offset * 100 + i % 100) as f64,
                    });
                }
            }
        }
        let path = dir.join("pages.plansight");
        BundleWriter::write_records(
            &path,
            Vec::new(),
            Vec::new(),
            rows,
            Vec::new(),
            &BundleWriteOptions::default(),
        )
        .unwrap();
        BundleReader::open(&path).unwrap()
    }

    fn execution_metadata(bundle: &BundleReader) -> Arc<ParquetMetaData> {
        let file = File::open(bundle.dir().join("executions.parquet")).unwrap();
        ParquetRecordBatchReaderBuilder::try_new_with_options(
            file,
            ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Required),
        )
        .unwrap()
        .metadata()
        .clone()
    }

    fn assert_reads_every_execution(bundle: &BundleReader, rows_per_group: usize) {
        for group in [0, 7, 19] {
            for (offset, database) in DATABASES.iter().enumerate() {
                let base = (group * 1000 + offset * 100) as f64;
                let expected = |i: usize| (at(i as i64), base + (i % 100) as f64);
                let read = |window| -> Vec<_> {
                    bundle
                        .read_executions_for(&fingerprint(group), *database, window)
                        .unwrap()
                        .into_iter()
                        .map(|e| (e.timestamp, e.duration_ms))
                        .collect()
                };
                assert_eq!(
                    read(None),
                    (0..rows_per_group).map(expected).collect::<Vec<_>>()
                );
                assert_eq!(
                    read(Some((at(100), at(200)))),
                    (100..=200).map(expected).collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn executions_are_complete_across_page_and_row_group_borders() {
        let dir = tempfile::tempdir().unwrap();
        // 600,000 rows: two row groups, and groups that do not start on a page border.
        let bundle = write_bundle(dir.path(), 10_000);
        assert_eq!(execution_metadata(&bundle).num_row_groups(), 2);
        assert_reads_every_execution(&bundle, 10_000);
    }

    #[test]
    fn only_pages_that_can_match_are_selected() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = write_bundle(dir.path(), 10_000);
        let meta = execution_metadata(&bundle);

        // 30,000 matching rows of 600,000, plus the rest of the pages they share.
        let (_, selection) = select_execution_pages(&meta, &fingerprint(7), None);
        assert!(selection.row_count() >= 30_000);
        assert!(selection.row_count() < 200_000, "{}", selection.row_count());

        let (row_groups, _) = select_execution_pages(&meta, "zzzz", None);
        assert!(row_groups.is_empty());
        let (row_groups, _) =
            select_execution_pages(&meta, &fingerprint(7), Some((at(-20), at(-10))));
        assert!(row_groups.is_empty());
    }

    #[test]
    fn executions_are_read_from_a_file_without_a_page_index() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = write_bundle(dir.path(), 1_000);
        let path = bundle.dir().join("executions.parquet");

        let batches: Vec<RecordBatch> =
            ParquetRecordBatchReaderBuilder::try_new(File::open(&path).unwrap())
                .unwrap()
                .build()
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
        let props = WriterProperties::builder()
            .set_statistics_enabled(EnabledStatistics::None)
            .set_offset_index_disabled(true)
            .build();
        let mut writer = ArrowWriter::try_new(
            File::create(&path).unwrap(),
            executions_schema(),
            Some(props),
        )
        .unwrap();
        for batch in &batches {
            writer.write(batch).unwrap();
        }
        writer.close().unwrap();

        assert_reads_every_execution(&bundle, 1_000);
    }

    #[test]
    fn executions_are_read_from_a_file_with_a_damaged_page_index() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = write_bundle(dir.path(), 1_000);
        let path = bundle.dir().join("executions.parquet");
        let original = fs::read(&path).unwrap();
        let meta = execution_metadata(&bundle);
        let column = meta.row_group(0).column(EXECUTIONS_FINGERPRINT_COL);

        for range in [column.offset_index_range(), column.column_index_range()] {
            let range = range.unwrap();
            let mut bytes = original.clone();
            bytes[range.start as usize..range.end as usize].fill(0xFF);
            fs::write(&path, bytes).unwrap();

            let with_index = ParquetRecordBatchReaderBuilder::try_new_with_options(
                File::open(&path).unwrap(),
                ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Optional),
            );
            assert!(with_index.is_err(), "the damage must be visible");
            assert_reads_every_execution(&bundle, 1_000);
        }
    }

    #[test]
    fn a_statement_is_read_by_its_locator() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statements.plansight");
        let template = StatementRecord {
            fingerprint: String::new(),
            database: None,
            query_id: None,
            plan_shape_hash: 0,
            original_query: None,
            normalized_query: None,
            formatted_query: None,
            plan: None,
            plan_format: None,
            planning_time_ms: None,
            execution_time_ms: None,
            count: 1,
            total_duration_ms: 1.0,
            sum_sq_duration_ms: None,
            min_duration_ms: 1.0,
            max_duration_ms: 1.0,
            mean_duration_ms: 1.0,
            std_dev_ms: 0.0,
            min_timestamp: at(0),
            max_timestamp: at(0),
            p25_ms: None,
            p50_ms: None,
            p90_ms: None,
            p95_ms: None,
            p99_ms: None,
            percentiles_estimated: false,
            slo_breaches: None,
            latency_buckets: None,
            complexity_score: None,
            complexity_class: None,
            operation: None,
            workload_type: None,
            regression_status: None,
            plan_assessment: None,
            total_findings: None,
            critical_findings: None,
            high_findings: None,
            complexity_json: None,
            metadata_json: None,
            plan_analysis_json: None,
            regression_analysis_json: None,
            plan_timestamp: None,
        };
        let statements = (0..STATEMENTS_ROW_GROUP_ROWS + 10)
            .map(|i| StatementRecord {
                fingerprint: fingerprint(i),
                original_query: Some(format!("SELECT {i}")),
                ..template.clone()
            })
            .collect();
        BundleWriter::write_records(
            &path,
            statements,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &BundleWriteOptions::default(),
        )
        .unwrap();

        let bundle = BundleReader::open(&path).unwrap();
        let all = bundle.read_statements_with_locators().unwrap();
        assert_eq!(all.len(), STATEMENTS_ROW_GROUP_ROWS + 10);
        for (record, row_group, offset) in [&all[0], &all[511], &all[512], &all[521]] {
            let read = bundle.read_statement_at(*row_group, *offset).unwrap();
            assert_eq!(read.fingerprint, record.fingerprint);
            assert_eq!(read.original_query, record.original_query);
        }
        assert!(bundle.read_statement_at(1, 10).is_err());
    }
}
