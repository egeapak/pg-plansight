//! Compressed Parquet/Arrow bundle storage and SQLite FTS5 searchable index
//! for `pg-plansight`.
//!
//! Kept in a dedicated workspace crate so `crates/pg_extension` never pulls in
//! Arrow, Parquet, or SQLite dependencies.

pub mod bundle;
pub mod index;
pub mod manifest;
pub mod plan_shape;
pub mod schema;
pub mod store;

pub use bundle::{
    BundleReader, BundleWriteOptions, BundleWriter, ExecutionRow, ExportFormat, HistogramRecord,
    StatementRecord, deserialize_plan_analysis, infer_plan_format,
};
pub use index::{
    INDEX_SCHEMA_VERSION, build_fts5_match, build_index, ensure_index, parse_severity_rank,
    severity_label, severity_rank,
};
pub use manifest::{
    BUNDLE_FORMAT_NAME, BUNDLE_FORMAT_VERSION, BundleManifest, BundleTables, INDEX_FILENAME,
    MANIFEST_FILENAME, TableManifest, is_bundle_dir,
};
pub use plan_shape::{
    FlattenedPlanNode, PlanFacets, extract_plan_facets, flatten_plan_nodes, node_index_name,
    node_relation_name, node_type_name, plan_shape_hash,
};
pub use store::{
    DiffQueryStore, DiffStatus, ExportOutcome, FacetSummary, InMemoryQueryStore,
    IndexedParquetStore, QueryFilter, QueryListItem, QueryPage, QueryStore, SortColumn, SortSpec,
    StoreMetadata,
};
