//! Canonical Arrow schemas for `.plansight` Parquet bundle tables.

use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use pg_plansight_core::LATENCY_BUCKET_COUNT;
use std::sync::Arc;

fn ts_utc() -> DataType {
    DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
}

fn dict_utf8() -> DataType {
    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
}

/// Arrow schema for `statements.parquet`.
pub fn statements_schema() -> SchemaRef {
    let latency_buckets_type = DataType::FixedSizeList(
        Arc::new(Field::new("item", DataType::Int64, true)),
        LATENCY_BUCKET_COUNT as i32,
    );

    Arc::new(Schema::new(vec![
        // Identity
        Field::new("fingerprint", DataType::Utf8, false),
        Field::new("database", dict_utf8(), true),
        Field::new("query_id", DataType::Int64, true),
        Field::new("plan_shape_hash", DataType::UInt64, false),
        // SQL & Plan
        Field::new("original_query", DataType::Utf8, true),
        Field::new("normalized_query", DataType::Utf8, true),
        Field::new("formatted_query", DataType::Utf8, true),
        Field::new("plan", DataType::Utf8, true),
        Field::new("plan_format", dict_utf8(), true),
        Field::new("planning_time_ms", DataType::Float64, true),
        Field::new("execution_time_ms", DataType::Float64, true),
        // Timing & Spread
        Field::new("count", DataType::UInt64, false),
        Field::new("total_duration_ms", DataType::Float64, false),
        Field::new("sum_sq_duration_ms", DataType::Float64, true),
        Field::new("min_duration_ms", DataType::Float64, false),
        Field::new("max_duration_ms", DataType::Float64, false),
        Field::new("mean_duration_ms", DataType::Float64, false),
        Field::new("std_dev_ms", DataType::Float64, false),
        Field::new("min_timestamp", ts_utc(), false),
        Field::new("max_timestamp", ts_utc(), false),
        // Percentiles & SLO
        Field::new("p25_ms", DataType::Float64, true),
        Field::new("p50_ms", DataType::Float64, true),
        Field::new("p90_ms", DataType::Float64, true),
        Field::new("p95_ms", DataType::Float64, true),
        Field::new("p99_ms", DataType::Float64, true),
        Field::new("percentiles_estimated", DataType::Boolean, false),
        Field::new("slo_breaches", DataType::Int64, true),
        Field::new("latency_buckets", latency_buckets_type, true),
        // Promoted scalar analysis facets
        Field::new("complexity_score", DataType::Float64, true),
        Field::new("complexity_class", dict_utf8(), true),
        Field::new("operation", dict_utf8(), true),
        Field::new("workload_type", dict_utf8(), true),
        Field::new("regression_status", dict_utf8(), true),
        Field::new("plan_assessment", dict_utf8(), true),
        Field::new("total_findings", DataType::UInt32, true),
        Field::new("critical_findings", DataType::UInt32, true),
        Field::new("high_findings", DataType::UInt32, true),
        // Full analysis JSON payloads
        Field::new("complexity_json", DataType::Utf8, true),
        Field::new("metadata_json", DataType::Utf8, true),
        Field::new("plan_analysis_json", DataType::Utf8, true),
        Field::new("regression_analysis_json", DataType::Utf8, true),
        Field::new("plan_timestamp", ts_utc(), true),
    ]))
}

/// Arrow schema for `histograms.parquet`.
pub fn histograms_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("fingerprint", DataType::Utf8, false),
        Field::new("database", dict_utf8(), true),
        Field::new("bucket_start", ts_utc(), false),
        Field::new("count", DataType::UInt64, false),
        Field::new("total_duration_ms", DataType::Float64, false),
        Field::new("min_duration_ms", DataType::Float64, false),
        Field::new("max_duration_ms", DataType::Float64, false),
        Field::new("mean_duration_ms", DataType::Float64, false),
    ]))
}

/// Arrow schema for `executions.parquet`.
pub fn executions_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("fingerprint", DataType::Utf8, false),
        Field::new("database", dict_utf8(), true),
        Field::new("executed_at", ts_utc(), false),
        Field::new("duration_ms", DataType::Float64, false),
    ]))
}

/// Arrow schema for `plan_nodes.parquet`.
pub fn plan_nodes_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("fingerprint", DataType::Utf8, false),
        Field::new("database", dict_utf8(), true),
        Field::new("node_ordinal", DataType::UInt32, false),
        Field::new("parent_ordinal", DataType::UInt32, true),
        Field::new("depth", DataType::UInt16, false),
        Field::new("node_type", dict_utf8(), false),
        Field::new("relation_name", dict_utf8(), true),
        Field::new("index_name", dict_utf8(), true),
        Field::new("startup_cost", DataType::Float64, false),
        Field::new("min_total_cost", DataType::Float64, false),
        Field::new("max_total_cost", DataType::Float64, false),
        Field::new("estimated_rows", DataType::UInt64, false),
        Field::new("estimated_width", DataType::UInt32, false),
        Field::new("actual_time_ms", DataType::Float64, true),
        Field::new("actual_rows", DataType::UInt64, true),
        Field::new("actual_loops", DataType::UInt32, true),
        Field::new("properties_json", DataType::Utf8, true),
    ]))
}
