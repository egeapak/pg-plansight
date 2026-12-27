//! Manifest metadata for a `.plansight` Parquet bundle directory.

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use pg_plansight_core::{AnalysisPeriod, ExportMetadata, LATENCY_BUCKET_BOUNDS_SECONDS};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Component, Path};

/// Current `.plansight` bundle format version.
///
/// Readers reject bundles with `format_version > BUNDLE_FORMAT_VERSION`.
pub const BUNDLE_FORMAT_VERSION: u32 = 1;

/// Identifier tag stored in `manifest.json` so readers can distinguish a
/// pg-plansight bundle from arbitrary JSON files.
pub const BUNDLE_FORMAT_NAME: &str = "pg-plansight-bundle";

/// Filename of the bundle manifest inside `<name>.plansight/`.
pub const MANIFEST_FILENAME: &str = "manifest.json";

/// Filename of the SQLite FTS5 + B-tree index sidecar inside `<name>.plansight/`.
pub const INDEX_FILENAME: &str = "index.sqlite";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TableManifest {
    pub files: Vec<String>,
    pub rows: u64,
    /// xxh3-64 hex checksum of the concatenated Parquet file bytes, used to
    /// detect when `index.sqlite` needs rebuilding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum_xxh3: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BundleTables {
    pub statements: TableManifest,
    pub histograms: TableManifest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executions: Option<TableManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_nodes: Option<TableManifest>,
}

impl BundleTables {
    /// Reject a manifest that names a file outside the bundle directory.
    pub(crate) fn check_file_names(&self) -> Result<()> {
        let tables = [Some(&self.statements), Some(&self.histograms)]
            .into_iter()
            .chain([self.executions.as_ref(), self.plan_nodes.as_ref()])
            .flatten();
        for name in tables.flat_map(|t| &t.files) {
            let mut components = Path::new(name).components();
            let is_plain = matches!(
                (components.next(), components.next()),
                (Some(Component::Normal(only)), None) if only.to_str() == Some(name)
            );
            if !is_plain {
                bail!("bundle manifest names a file outside the bundle: {name:?}");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleManifest {
    pub format: String,
    pub format_version: u32,
    pub plansight_version: String,
    pub exported_at: DateTime<Utc>,
    pub analysis_period: AnalysisPeriod,
    pub query_count: u64,
    pub execution_count: u64,
    pub redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slo_threshold_ms: Option<f64>,
    #[serde(default = "default_latency_bounds")]
    pub latency_bucket_bounds_seconds: Vec<f64>,
    pub tables: BundleTables,
    pub metadata: ExportMetadata,
}

fn default_latency_bounds() -> Vec<f64> {
    LATENCY_BUCKET_BOUNDS_SECONDS.to_vec()
}

impl BundleManifest {
    pub fn new(
        analysis_period: AnalysisPeriod,
        query_count: u64,
        execution_count: u64,
        redacted: bool,
        slo_threshold_ms: Option<f64>,
        tables: BundleTables,
        source_files: Vec<String>,
    ) -> Self {
        let metadata = if redacted {
            ExportMetadata {
                source_files: Vec::new(),
                hostname: None,
                user: None,
                tags: HashMap::new(),
            }
        } else {
            ExportMetadata {
                source_files,
                hostname: hostname::get().ok().and_then(|h| h.into_string().ok()),
                user: std::env::var("USER").ok(),
                tags: HashMap::new(),
            }
        };

        Self {
            format: BUNDLE_FORMAT_NAME.to_string(),
            format_version: BUNDLE_FORMAT_VERSION,
            plansight_version: env!("CARGO_PKG_VERSION").to_string(),
            exported_at: Utc::now(),
            analysis_period,
            query_count,
            execution_count,
            redacted,
            slo_threshold_ms,
            latency_bucket_bounds_seconds: LATENCY_BUCKET_BOUNDS_SECONDS.to_vec(),
            tables,
            metadata,
        }
    }

    /// Composite fingerprint of the canonical Parquet tables, stored in
    /// `index.sqlite` so stale indexes are detected and rebuilt automatically.
    pub fn content_signature(&self) -> String {
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(&self.format_version.to_le_bytes());
        h.update(&self.query_count.to_le_bytes());
        h.update(&self.execution_count.to_le_bytes());
        h.update(&[u8::from(self.redacted)]);
        if let Some(cs) = &self.tables.statements.checksum_xxh3 {
            h.update(cs.as_bytes());
        }
        if let Some(cs) = &self.tables.histograms.checksum_xxh3 {
            h.update(cs.as_bytes());
        }
        format!("{:016x}", h.digest())
    }
}

/// Return `true` when `path` is a `.plansight` bundle directory containing `manifest.json`.
pub fn is_bundle_dir(path: &Path) -> bool {
    path.is_dir() && path.join(MANIFEST_FILENAME).is_file()
}
