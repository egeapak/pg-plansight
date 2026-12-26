use chrono::{Duration, TimeZone, Utc};
use hashbrown::HashMap;
use pg_plansight_core::{
    ExecutionRecord, HourlyMetrics, NodeType, ParsedPlan, PerformancePercentiles, PlanCost,
    PlanNode, PlanProperties, PlanSource, ProcessedQuery, QueryGroupStatistics, QueryPlan,
    ScanType, TableReference,
};
use pg_plansight_storage::{
    BundleReader, BundleWriteOptions, BundleWriter, DiffQueryStore, DiffStatus, ExportFormat,
    IndexedParquetStore, QueryFilter, QueryStore, SortColumn, SortSpec, is_bundle_dir,
};
use std::collections::HashMap as StdHashMap;
use std::sync::Arc;
use tempfile::TempDir;

fn sample_query(
    db: &str,
    sql: &str,
    norm: &str,
    table: &str,
    mean_ms: f64,
    count: usize,
    base_ts: chrono::DateTime<Utc>,
) -> (String, ProcessedQuery) {
    let raw_plan = format!(
        "Seq Scan on {table}  (cost=0.00..10.00 rows=100 width=32) (actual time=0.100..{mean_ms:.3} rows=100 loops=1)\n  Filter: (email = 'secret@example.com'::text)"
    );
    let root = PlanNode {
        node_type: NodeType::Scan(ScanType::SeqScan {
            table: TableReference {
                schema: None,
                name: table.to_string(),
                alias: None,
            },
        }),
        cost: PlanCost {
            startup_cost: 0.0,
            min_total_cost: 10.0,
            max_total_cost: 10.0,
            estimated_rows: 100,
            estimated_width: 32,
        },
        actuals: None,
        children: Vec::new(),
        properties: PlanProperties::default(),
        original_text: format!("Seq Scan on {table}"),
    };
    let qp = QueryPlan {
        database: Some(Arc::from(db)),
        timestamp: base_ts,
        duration_ms: mean_ms,
        query_text: sql.to_string(),
        normalized_query: norm.to_string(),
        formatted_query: sql.to_string(),
        source: PlanSource::Text {
            raw_text: raw_plan,
            plan_lines: Vec::new(),
        },
        parsed: ParsedPlan {
            root,
            planning_time_ms: Some(0.2),
            execution_time_ms: Some(mean_ms),
        },
    };
    let mut hourly = StdHashMap::new();
    hourly.insert(
        base_ts,
        HourlyMetrics {
            count,
            total_duration_ms: mean_ms * count as f64,
            min_duration_ms: mean_ms * 0.5,
            max_duration_ms: mean_ms * 1.5,
            mean_duration_ms: mean_ms,
        },
    );
    let executions: Vec<ExecutionRecord> = (0..count)
        .map(|i| ExecutionRecord {
            timestamp: base_ts + Duration::seconds(i as i64 * 10),
            duration_ms: mean_ms,
        })
        .collect();
    let pq = ProcessedQuery {
        representative_plan: qp,
        statistics: QueryGroupStatistics {
            count,
            total_duration_ms: mean_ms * count as f64,
            min_duration_ms: mean_ms * 0.5,
            max_duration_ms: mean_ms * 1.5,
            mean_duration_ms: mean_ms,
            std_dev_ms: 1.5,
            min_timestamp: base_ts,
            max_timestamp: base_ts + Duration::seconds(count as i64 * 10),
            percentiles: PerformancePercentiles {
                p25: mean_ms * 0.8,
                p50: mean_ms,
                p90: mean_ms * 1.2,
                p95: mean_ms * 1.3,
                p99: mean_ms * 1.4,
            },
            hourly_histogram: hourly,
            executions,
        },
        complexity_score: None,
        metadata: None,
        regression_analysis: None,
        plan_analysis: None,
        imported_fingerprint: None,
    };
    let key = pg_plansight_core::grouping::group_key(&pq.fingerprint(), db);
    (key, pq)
}

#[test]
fn parquet_bundle_roundtrip_fts_search_and_hydration() {
    let dir = TempDir::new().unwrap();
    let bundle_path = dir.path().join("test.plansight");
    let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();

    let mut map = HashMap::new();
    let (k1, q1) = sample_query(
        "shop",
        "SELECT * FROM orders WHERE email = 'secret@example.com'",
        "SELECT * FROM orders WHERE email = $1",
        "orders",
        42.0,
        5,
        ts,
    );
    let (k2, q2) = sample_query(
        "billing",
        "SELECT * FROM invoices WHERE id = 99",
        "SELECT * FROM invoices WHERE id = $1",
        "invoices",
        120.0,
        3,
        ts + Duration::hours(2),
    );
    map.insert(k1.clone(), q1);
    map.insert(k2.clone(), q2);

    let opts = BundleWriteOptions::default();
    assert!(
        opts.include_executions,
        "executions must be auto-enabled by default"
    );
    let manifest = BundleWriter::write_processed_queries(&bundle_path, &map, &opts).unwrap();
    assert!(is_bundle_dir(&bundle_path));
    assert_eq!(manifest.query_count, 2);
    assert_eq!(manifest.execution_count, 8);
    assert!(manifest.tables.executions.is_some());

    // Open via IndexedParquetStore (auto-builds index.sqlite with FTS5).
    let store = IndexedParquetStore::open(&bundle_path).unwrap();
    let meta = store.metadata();
    assert_eq!(meta.total_queries, 2);
    assert_eq!(meta.distinct_databases, vec!["billing", "shop"]);

    // FTS5 search by table/SQL term
    let filter = QueryFilter::parse_search_bar("orders db:shop mean>10");
    let page = store
        .query_page(&filter, &SortSpec::default(), 0, 50)
        .unwrap();
    assert_eq!(page.total_matches, 1);
    assert_eq!(page.items[0].group_key, k1);

    // Lazy single-row-group hydration restores executions & histograms
    let hydrated = store.hydrate_detail(&k1, None).unwrap();
    assert_eq!(hydrated.statistics.executions.len(), 5);
    assert_eq!(hydrated.statistics.hourly_histogram.len(), 1);
    assert!(hydrated.raw_plan().contains("Seq Scan on orders"));

    // Time-window slicing filters to only the second hour
    let win_filter = QueryFilter {
        time_window: Some((ts + Duration::hours(1), ts + Duration::hours(3))),
        ..Default::default()
    };
    let win_page = store
        .query_page(&win_filter, &SortSpec::default(), 0, 50)
        .unwrap();
    assert_eq!(win_page.total_matches, 1);
    assert_eq!(win_page.items[0].group_key, k2);
}

#[test]
fn parquet_bundle_redaction_drops_all_literals() {
    let dir = TempDir::new().unwrap();
    let bundle_path = dir.path().join("redacted.plansight");
    let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();

    let mut map = HashMap::new();
    let (k1, q1) = sample_query(
        "shop",
        "SELECT * FROM orders WHERE email = 'secret@example.com'",
        "SELECT * FROM orders WHERE email = $1",
        "orders",
        42.0,
        2,
        ts,
    );
    map.insert(k1.clone(), q1);

    let opts = BundleWriteOptions {
        redact: true,
        include_plan_nodes: true,
        ..Default::default()
    };
    let manifest = BundleWriter::write_processed_queries(&bundle_path, &map, &opts).unwrap();
    assert!(manifest.redacted);
    assert!(manifest.tables.plan_nodes.is_none());
    assert!(manifest.metadata.hostname.is_none());

    let reader = BundleReader::open(&bundle_path).unwrap();
    let stmts = reader.read_statements().unwrap();
    assert_eq!(stmts.len(), 1);
    assert!(stmts[0].original_query.is_none());
    assert!(stmts[0].plan.is_none());
    assert!(stmts[0].plan_analysis_json.is_none());
    assert_eq!(
        stmts[0].normalized_query.as_deref(),
        Some("SELECT * FROM orders WHERE email = $1")
    );

    // FTS index must not match redacted literal
    let store = IndexedParquetStore::open(&bundle_path).unwrap();
    let page = store
        .query_page(
            &QueryFilter::parse_search_bar("secret@example.com"),
            &SortSpec::default(),
            0,
            10,
        )
        .unwrap();
    assert_eq!(page.total_matches, 0);
}

#[test]
fn diff_query_store_detects_regressions_and_new_queries() {
    let dir = TempDir::new().unwrap();
    let base_path = dir.path().join("base.plansight");
    let targ_path = dir.path().join("targ.plansight");
    let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();

    let mut base_map = HashMap::new();
    let (k1, q1_base) = sample_query(
        "shop",
        "SELECT * FROM orders WHERE id = 1",
        "SELECT * FROM orders WHERE id = $1",
        "orders",
        10.0,
        5,
        ts,
    );
    base_map.insert(k1.clone(), q1_base);
    BundleWriter::write_processed_queries(&base_path, &base_map, &BundleWriteOptions::default())
        .unwrap();

    let mut targ_map = HashMap::new();
    let (_, q1_targ) = sample_query(
        "shop",
        "SELECT * FROM orders WHERE id = 2",
        "SELECT * FROM orders WHERE id = $1",
        "orders",
        25.0, // +150% regression
        5,
        ts + Duration::hours(1),
    );
    let (k2, q2_targ) = sample_query(
        "shop",
        "SELECT * FROM users WHERE id = 1",
        "SELECT * FROM users WHERE id = $1",
        "users",
        5.0,
        2,
        ts + Duration::hours(1),
    );
    targ_map.insert(k1.clone(), q1_targ);
    targ_map.insert(k2.clone(), q2_targ);
    BundleWriter::write_processed_queries(&targ_path, &targ_map, &BundleWriteOptions::default())
        .unwrap();

    let diff = DiffQueryStore::open(&base_path, &targ_path, 20.0).unwrap();
    let page = diff
        .query_page(
            &QueryFilter::default(),
            &SortSpec {
                column: SortColumn::RegressionDelta,
                ascending: false,
            },
            0,
            10,
        )
        .unwrap();
    assert_eq!(page.total_matches, 2);
    let regressed = page.items.iter().find(|i| i.group_key == k1).unwrap();
    assert_eq!(regressed.diff_status, Some(DiffStatus::Regressed));
    assert!((regressed.diff_delta_mean_pct.unwrap() - 150.0).abs() < 0.01);

    let added = page.items.iter().find(|i| i.group_key == k2).unwrap();
    assert_eq!(added.diff_status, Some(DiffStatus::New));

    assert_eq!(
        ExportFormat::detect_from_path(std::path::Path::new("out.json")),
        ExportFormat::Json
    );
    assert_eq!(
        ExportFormat::detect_from_path(std::path::Path::new("out.plansight")),
        ExportFormat::Parquet
    );
}

#[test]
fn write_records_refuses_to_replace_non_bundle_directory() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("backups");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("keep.txt"), b"important").unwrap();

    let err = BundleWriter::write_records(
        &target,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        &BundleWriteOptions::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("not a .plansight bundle"), "{err}");
    assert!(target.join("keep.txt").is_file());

    // An existing bundle can still be replaced.
    let bundle = tmp.path().join("ok.plansight");
    for _ in 0..2 {
        BundleWriter::write_records(
            &bundle,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &BundleWriteOptions::default(),
        )
        .unwrap();
    }
    assert!(is_bundle_dir(&bundle));
}

#[test]
fn verify_checksums_detects_corrupted_table_file() {
    let tmp = TempDir::new().unwrap();
    let bundle = tmp.path().join("c.plansight");
    BundleWriter::write_records(
        &bundle,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        &BundleWriteOptions::default(),
    )
    .unwrap();
    BundleReader::open(&bundle)
        .unwrap()
        .verify_checksums()
        .unwrap();

    let path = bundle.join("histograms.parquet");
    let mut bytes = std::fs::read(&path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    std::fs::write(&path, bytes).unwrap();

    let err = BundleReader::open(&bundle)
        .unwrap()
        .verify_checksums()
        .unwrap_err();
    assert!(err.to_string().contains("checksum mismatch"), "{err}");
}

/// The bundle keeps query metadata, which held the constants of every join
/// condition, and query text that is only partly normalized.
#[test]
fn redacted_bundle_has_no_literals_in_metadata_or_partly_normalized_text() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("redacted.plansight");
    let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    let sql = "SELECT * FROM a JOIN b ON b.id = a.id AND b.email = 'secret@example.com' \
               WHERE a.d = DATE 'secret' AND a.id = $1";

    let (key, mut query) = sample_query("shop", sql, sql, "a", 42.0, 2, ts);
    query.metadata = pg_plansight_core::sql_analysis::MetadataExtractor::new()
        .extract(sql)
        .ok();
    query.representative_plan.timestamp = ts + Duration::seconds(10);
    // Metadata as version 0.3.0 stored it.
    query.metadata.as_mut().unwrap().table_references[1].join_type =
        Some("Join(On(Value(\"secret\")))".to_string());
    let fingerprint = query.fingerprint();
    let map = HashMap::from_iter([(key.clone(), query)]);
    let options = BundleWriteOptions {
        redact: true,
        ..Default::default()
    };
    BundleWriter::write_processed_queries(&path, &map, &options).unwrap();

    let reader = BundleReader::open(&path).unwrap();
    let records = reader.read_statements().unwrap();
    let dump = format!("{records:?}");
    assert!(!dump.contains("secret"), "{dump}");
    assert!(records[0].metadata_json.is_some(), "metadata itself stays");

    let queries = reader.to_processed_queries().unwrap();
    let restored = queries.values().next().unwrap();
    assert_eq!(restored.fingerprint(), fingerprint);
    assert_eq!(
        restored.representative_plan.timestamp,
        ts + Duration::seconds(10)
    );
}

#[test]
fn manifest_cannot_name_outside_files_or_force_a_huge_allocation() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("shared.plansight");
    let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    let sql = "SELECT * FROM t WHERE id = $1";
    let (key, query) = sample_query("shop", sql, sql, "t", 1.0, 1, ts);
    let map = HashMap::from_iter([(key, query)]);
    BundleWriter::write_processed_queries(&path, &map, &Default::default()).unwrap();

    let manifest_path = path.join("manifest.json");
    let original = std::fs::read_to_string(&manifest_path).unwrap();
    let with = |table: &str, field: &str, value: serde_json::Value| {
        let mut manifest: serde_json::Value = serde_json::from_str(&original).unwrap();
        manifest["tables"][table][field] = value;
        std::fs::write(&manifest_path, manifest.to_string()).unwrap();
        BundleReader::open(&path)
    };

    for table in ["statements", "histograms", "executions"] {
        for name in ["/etc/passwd", "../other.parquet", "a/b.parquet", "..", "."] {
            let error = with(table, "files", serde_json::json!([name])).unwrap_err();
            assert!(error.to_string().contains("outside the bundle"), "{error}");
        }
    }
    for table in ["statements", "histograms"] {
        let reader = with(table, "rows", serde_json::json!(u64::MAX)).unwrap();
        assert_eq!(reader.read_statements().unwrap().len(), 1);
        assert_eq!(reader.read_histograms().unwrap().len(), 1);
    }
}

#[test]
fn redacted_bundle_does_not_name_the_databases() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("redacted.plansight");
    let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    let sql = "SELECT * FROM t WHERE id = $1";
    let map = HashMap::from_iter(
        ["acme_corp", "globex"].map(|db| sample_query(db, sql, sql, "t", 42.0, 2, ts)),
    );
    let options = BundleWriteOptions {
        redact: true,
        compression_level: 1,
        ..Default::default()
    };
    BundleWriter::write_processed_queries(&path, &map, &options).unwrap();
    let store = IndexedParquetStore::open(&path).unwrap();
    assert_eq!(
        store.metadata().distinct_databases,
        ["database_1", "database_2"]
    );

    for file in std::fs::read_dir(&path).unwrap() {
        let file = file.unwrap().path();
        let bytes = std::fs::read(&file).unwrap();
        for name in ["acme", "globex"] {
            assert!(
                !bytes.windows(name.len()).any(|w| w == name.as_bytes()),
                "{name} in {}",
                file.display()
            );
        }
    }

    // Histograms and executions still belong to their query.
    let restored = BundleReader::open(&path)
        .unwrap()
        .to_processed_queries()
        .unwrap();
    assert_eq!(restored.len(), 2);
    for query in restored.values() {
        assert_eq!(query.statistics.executions.len(), 2);
        assert!(!query.statistics.hourly_histogram.is_empty());
    }
}

#[test]
fn redaction_drops_text_whose_strings_have_an_uncertain_end() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("redacted.plansight");
    let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    // One string for a server with `standard_conforming_strings = off`.
    let sql = r"SELECT 'a\' SEKRET24, '' || ' FROM t -- '";
    let normalized = "SELECT $1 AS SEKRET24, $2 || $3";
    let (key, mut query) = sample_query("shop", sql, normalized, "t", 1.0, 1, ts);
    query.metadata = pg_plansight_core::sql_analysis::MetadataExtractor::new()
        .extract(sql)
        .ok();
    let options = BundleWriteOptions {
        redact: true,
        ..Default::default()
    };
    let map = HashMap::from_iter([(key, query)]);
    BundleWriter::write_processed_queries(&path, &map, &options).unwrap();

    let records = BundleReader::open(&path)
        .unwrap()
        .read_statements()
        .unwrap();
    assert_eq!(records[0].normalized_query, None);
    assert!(!format!("{records:?}").contains("SEKRET"), "{records:?}");
}

/// A bundle from another person can have any Parquet schema.
#[test]
fn a_column_of_the_wrong_type_is_an_error() {
    use arrow_array::{Array, ArrayRef, Int8Array, RecordBatch};
    use parquet::arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder};
    use std::fs::File;
    use std::sync::Arc;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("shared.plansight");
    let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    let sql = "SELECT * FROM t WHERE id = $1";
    let (key, query) = sample_query("shop", sql, sql, "t", 1.0, 1, ts);
    let fingerprint = query.fingerprint();
    let map = HashMap::from_iter([(key, query)]);
    BundleWriter::write_processed_queries(&path, &map, &Default::default()).unwrap();
    let reader = BundleReader::open(&path).unwrap();

    for table in ["statements", "histograms", "executions"] {
        let file = path.join(format!("{table}.parquet"));
        let original = std::fs::read(&file).unwrap();
        let batch = ParquetRecordBatchReaderBuilder::try_new(File::open(&file).unwrap())
            .unwrap()
            .build()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let names: Vec<String> = (batch.schema().fields().iter())
            .map(|f| f.name().clone())
            .collect();
        for wrong in 0..names.len() {
            let columns = names.iter().enumerate().map(|(i, name)| {
                let column: ArrayRef = if i == wrong {
                    Arc::new(Int8Array::from(vec![1; batch.num_rows()]))
                } else {
                    batch.column(i).clone()
                };
                (name.as_str(), column.clone(), column.is_nullable())
            });
            let changed = RecordBatch::try_from_iter_with_nullable(columns).unwrap();
            let mut writer =
                ArrowWriter::try_new(File::create(&file).unwrap(), changed.schema(), None).unwrap();
            writer.write(&changed).unwrap();
            writer.close().unwrap();

            let error = reader.to_processed_queries().unwrap_err().to_string();
            assert!(error.contains(&names[wrong]), "{table}: {error}");
            match table {
                "statements" => assert!(reader.read_statement_at(0, 0).is_err()),
                "histograms" => assert!(reader.read_histograms().is_err()),
                _ => assert!(
                    reader
                        .read_executions_for(&fingerprint, Some("shop"), None)
                        .is_err()
                ),
            }
        }
        std::fs::write(&file, original).unwrap();
        reader.to_processed_queries().unwrap();
    }
}
