//! Filters, sorting, paging, index rebuilds and time windows of the query stores.

use chrono::{DateTime, Duration, TimeZone, Utc};
use hashbrown::HashMap;
use pg_plansight_core::{HourlyMetrics, ProcessedQuery};
use pg_plansight_storage::{
    BundleReader, BundleWriteOptions, BundleWriter, DiffQueryStore, DiffStatus, INDEX_FILENAME,
    INDEX_SCHEMA_VERSION, InMemoryQueryStore, IndexedParquetStore, QueryFilter, QueryPage,
    QueryStore, SortColumn, SortSpec, ensure_index,
};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

mod common;
use common::sample_query;

fn noon() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap()
}

/// (database, table, mean in ms, calls)
type Query = (&'static str, &'static str, f64, usize);

const QUERIES: [Query; 5] = [
    ("shop", "orders", 40.0, 5),
    ("shop", "users", 10.0, 50),
    ("billing", "invoices", 120.0, 3),
    ("billing", "orders", 80.0, 20),
    ("audit", "events", 1.0, 200),
];

fn queries(list: &[Query]) -> HashMap<String, ProcessedQuery> {
    list.iter()
        .map(|&(database, table, mean_ms, calls)| {
            let sql = format!("SELECT * FROM {table} WHERE id = $1");
            sample_query(database, &sql, &sql, table, mean_ms, calls, noon())
        })
        .collect()
}

fn write(dir: &TempDir, name: &str, queries: &HashMap<String, ProcessedQuery>) -> PathBuf {
    let path = dir.path().join(name);
    let options = BundleWriteOptions {
        slo_threshold_ms: Some(50.0),
        ..Default::default()
    };
    BundleWriter::write_processed_queries(&path, queries, &options).unwrap();
    path
}

/// `database.table` of each row, in page order.
fn names(page: &QueryPage) -> Vec<String> {
    page.items
        .iter()
        .map(|item| {
            let table = item.normalized_preview.split(' ').nth(3).unwrap();
            format!("{}.{table}", item.database.as_deref().unwrap_or(""))
        })
        .collect()
}

fn sort(column: SortColumn, ascending: bool) -> SortSpec {
    SortSpec { column, ascending }
}

fn sorted_names(store: &dyn QueryStore, filter: &QueryFilter) -> Vec<String> {
    let page = store
        .query_page(filter, &SortSpec::default(), 0, 100)
        .unwrap();
    assert_eq!(page.total_matches, page.items.len());
    names(&page)
}

#[test]
fn search_bar_reads_every_token() {
    let filter = QueryFilter::parse_search_bar(
        r#"db:shop db:billing table:orders idx:orders_pkey index:users_pkey node:"Seq Scan" sev:high mean>1.5 p99>20 calls>7 SLO:true changed:true "two words" plain"#,
    );
    assert_eq!(
        filter,
        QueryFilter {
            fts_terms: vec!["two words".into(), "plain".into()],
            databases: vec!["shop".into(), "billing".into()],
            tables: vec!["orders".into()],
            indexes: vec!["orders_pkey".into(), "users_pkey".into()],
            plan_nodes: vec!["Seq Scan".into()],
            min_severity: Some(4),
            min_mean_ms: Some(1.5),
            min_p99_ms: Some(20.0),
            min_calls: Some(7),
            only_slo_breaches: true,
            only_plan_changed: true,
            min_delta_mean_pct: None,
            time_window: None,
        }
    );
    assert!(!filter.is_empty());
}

#[test]
fn search_bar_ignores_incomplete_and_invalid_tokens() {
    // This is what the search bar holds while the user is still typing.
    for input in [
        "", "   ", "db:", "table:", "idx:", "node:", "sev:", "sev:nope", "mean>", "mean>abc",
        "mean>NaN", "mean>inf", "p99>inf", "calls>", "calls>-1", "\"",
    ] {
        let filter = QueryFilter::parse_search_bar(input);
        assert!(filter.is_empty(), "{input:?} gave {filter:?}");
    }
}

#[test]
fn both_stores_return_the_same_rows_for_each_filter() {
    let dir = TempDir::new().unwrap();
    let queries = queries(&QUERIES);
    let indexed = IndexedParquetStore::open(write(&dir, "a.plansight", &queries)).unwrap();
    let memory = InMemoryQueryStore::new(queries, None, None);

    let cases: [(&str, &[&str]); 12] = [
        (
            "",
            &[
                "billing.invoices",
                "billing.orders",
                "shop.orders",
                "shop.users",
                "audit.events",
            ],
        ),
        ("db:SHOP", &["shop.orders", "shop.users"]),
        (
            "db:shop db:audit",
            &["shop.orders", "shop.users", "audit.events"],
        ),
        ("table:Orders", &["billing.orders", "shop.orders"]),
        ("table:orders db:shop", &["shop.orders"]),
        ("node:\"seq scan\" db:audit", &["audit.events"]),
        ("idx:orders_pkey", &[]),
        (
            "mean>40",
            &["billing.invoices", "billing.orders", "shop.orders"],
        ),
        ("p99>150", &["billing.invoices"]),
        ("calls>50", &["shop.users", "audit.events"]),
        ("invoi", &["billing.invoices"]),
        ("sev:critical", &[]),
    ];
    for (input, expected) in cases {
        let filter = QueryFilter::parse_search_bar(input);
        assert_eq!(
            sorted_names(&indexed, &filter),
            expected,
            "indexed {input:?}"
        );
        assert_eq!(sorted_names(&memory, &filter), expected, "memory {input:?}");
    }
}

#[test]
fn search_text_with_punctuation_is_not_a_syntax_error() {
    let dir = TempDir::new().unwrap();
    let store = IndexedParquetStore::open(write(&dir, "a.plansight", &queries(&QUERIES))).unwrap();
    for text in [
        "(", "*", "a:b", "-x", "NEAR(", "it's", "a\"b", "%", "'; DROP",
    ] {
        let filter = QueryFilter {
            fts_terms: vec![text.to_string()],
            ..Default::default()
        };
        store
            .query_page(&filter, &SortSpec::default(), 0, 10)
            .unwrap_or_else(|e| panic!("{text:?}: {e}"));
    }
}

#[test]
fn slo_filter_uses_the_threshold_of_the_bundle() {
    let dir = TempDir::new().unwrap();
    let store = IndexedParquetStore::open(write(&dir, "a.plansight", &queries(&QUERIES))).unwrap();
    let filter = QueryFilter::parse_search_bar("slo:true");
    let page = store
        .query_page(&filter, &sort(SortColumn::SloBreaches, false), 0, 10)
        .unwrap();
    assert_eq!(names(&page), ["billing.orders", "billing.invoices"]);
    assert_eq!(page.items[0].slo_breaches, 20);
    assert_eq!(page.items[1].slo_breaches, 3);
}

#[test]
fn both_stores_sort_by_each_column_in_both_directions() {
    let dir = TempDir::new().unwrap();
    let queries = queries(&QUERIES);
    let indexed = IndexedParquetStore::open(write(&dir, "a.plansight", &queries)).unwrap();
    let memory = InMemoryQueryStore::new(queries, None, None);

    let by_mean = [
        "audit.events",
        "shop.users",
        "shop.orders",
        "billing.orders",
        "billing.invoices",
    ];
    let by_count = [
        "billing.invoices",
        "shop.orders",
        "billing.orders",
        "shop.users",
        "audit.events",
    ];
    // Total: 200, 200, 360, 500, 1600 ms, so the first two are equal.
    let by_total = ["billing.invoices", "shop.users", "billing.orders"];

    for store in [&indexed as &dyn QueryStore, &memory] {
        let order = |column, ascending| {
            names(
                &store
                    .query_page(&QueryFilter::default(), &sort(column, ascending), 0, 10)
                    .unwrap(),
            )
        };
        for column in [
            SortColumn::Mean,
            SortColumn::Min,
            SortColumn::Max,
            SortColumn::P99,
        ] {
            assert_eq!(order(column, true), by_mean, "{column:?}");
            let reversed: Vec<_> = by_mean.iter().rev().copied().collect();
            assert_eq!(order(column, false), reversed, "{column:?}");
        }
        assert_eq!(order(SortColumn::Count, true), by_count);
        assert_eq!(order(SortColumn::TotalTime, true)[2..], by_total);
    }
}

#[test]
fn pages_cover_each_row_once_and_end_after_the_last() {
    let dir = TempDir::new().unwrap();
    let tables: Vec<String> = (0..25).map(|i| format!("t{i:02}")).collect();
    let queries: HashMap<_, _> = tables
        .iter()
        .map(|table| {
            let sql = format!("SELECT * FROM {table} WHERE id = $1");
            // Equal means: paging needs a stable order for equal sort values.
            sample_query("shop", &sql, &sql, table, 10.0, 2, noon())
        })
        .collect();
    let indexed = IndexedParquetStore::open(write(&dir, "a.plansight", &queries)).unwrap();
    let memory = InMemoryQueryStore::new(queries, None, None);

    for store in [&indexed as &dyn QueryStore, &memory] {
        let mut seen = Vec::new();
        for offset in (0..30).step_by(10) {
            let page = store
                .query_page(&QueryFilter::default(), &SortSpec::default(), offset, 10)
                .unwrap();
            assert_eq!(page.total_matches, 25);
            seen.extend(page.items.into_iter().map(|item| item.group_key));
        }
        assert_eq!(seen.len(), 25);
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 25);
    }
}

/// Two hours of executions: 3 calls of 10 ms at 12:00 and 2 calls of 100 ms at 13:00.
fn two_hour_query() -> (String, ProcessedQuery) {
    let sql = "SELECT * FROM orders WHERE id = $1";
    let (key, mut query) = sample_query("shop", sql, sql, "orders", 10.0, 3, noon());
    let (_, later) = sample_query(
        "shop",
        sql,
        sql,
        "orders",
        100.0,
        2,
        noon() + Duration::hours(1),
    );
    let stats = &mut query.statistics;
    stats.executions.extend(later.statistics.executions);
    stats
        .hourly_histogram
        .extend(later.statistics.hourly_histogram);
    stats.count = 5;
    stats.total_duration_ms = 230.0;
    stats.mean_duration_ms = 46.0;
    stats.max_timestamp = later.statistics.max_timestamp;
    (key, query)
}

#[test]
fn time_window_limits_the_list_and_the_detail() {
    let dir = TempDir::new().unwrap();
    let (key, query) = two_hour_query();
    let queries = HashMap::from_iter([(key.clone(), query)]);
    let indexed = IndexedParquetStore::open(write(&dir, "a.plansight", &queries)).unwrap();
    let memory = InMemoryQueryStore::new(queries, None, None);
    let hour = |n| noon() + Duration::hours(n);
    let end_of = |n| hour(n) + Duration::minutes(59);

    for store in [&indexed as &dyn QueryStore, &memory] {
        let list = |window, mean| {
            let filter = QueryFilter {
                time_window: Some(window),
                min_mean_ms: mean,
                ..Default::default()
            };
            store
                .query_page(&filter, &SortSpec::default(), 0, 10)
                .unwrap()
                .items
        };
        let item = &list((hour(1), end_of(1)), None)[0];
        assert_eq!((item.count, item.total_ms, item.mean_ms), (2, 200.0, 100.0));
        let item = &list((hour(0), end_of(1)), None)[0];
        assert_eq!((item.count, item.total_ms, item.mean_ms), (5, 230.0, 46.0));
        assert!(list((hour(2), hour(3)), None).is_empty());
        // The mean of the window counts, not the mean of the whole bundle.
        assert!(list((hour(0), end_of(0)), Some(20.0)).is_empty());
        assert_eq!(list((hour(1), end_of(1)), Some(90.0)).len(), 1);

        let detail = |window| {
            let query = store.hydrate_detail(&key, window).unwrap();
            let durations: Vec<f64> = query
                .statistics
                .executions
                .iter()
                .map(|e| e.duration_ms)
                .collect();
            let histogram: Vec<HourlyMetrics> = query
                .statistics
                .hourly_histogram
                .values()
                .cloned()
                .collect();
            (durations, histogram.iter().map(|h| h.count).sum::<usize>())
        };
        assert_eq!(detail(None), (vec![10.0, 10.0, 10.0, 100.0, 100.0], 5));
        assert_eq!(detail(Some((hour(1), end_of(1)))), (vec![100.0, 100.0], 2));
        assert_eq!(detail(Some((hour(2), hour(3)))), (vec![], 0));

        assert!(store.hydrate_detail("missing", None).is_err());
    }
}

fn index_names(path: &Path) -> Vec<String> {
    sorted_names(
        &IndexedParquetStore::open(path).unwrap(),
        &QueryFilter::default(),
    )
}

#[test]
fn index_is_kept_when_fresh_and_rebuilt_when_not() {
    let dir = TempDir::new().unwrap();
    let path = write(&dir, "a.plansight", &queries(&QUERIES[..2]));
    let index = path.join(INDEX_FILENAME);
    let expected = ["shop.orders", "shop.users"];
    assert_eq!(index_names(&path), expected);

    // Marks the index, so that a rebuild is visible.
    let mark = || {
        let conn = Connection::open(&index).unwrap();
        conn.execute("UPDATE snapshots SET name = 'marked'", [])
            .unwrap();
    };
    let is_marked = || {
        let conn = Connection::open(&index).unwrap();
        let name: String = conn
            .query_row("SELECT name FROM snapshots", [], |row| row.get(0))
            .unwrap();
        name == "marked"
    };

    mark();
    assert_eq!(index_names(&path), expected);
    assert!(is_marked(), "a fresh index must not be rebuilt");

    ensure_index(&BundleReader::open(&path).unwrap(), true).unwrap();
    assert!(!is_marked(), "a forced rebuild must replace the index");

    mark();
    let version = INDEX_SCHEMA_VERSION + 1;
    Connection::open(&index)
        .unwrap()
        .execute_batch(&format!("PRAGMA user_version = {version}"))
        .unwrap();
    assert_eq!(index_names(&path), expected);
    assert!(!is_marked(), "another schema version needs a rebuild");

    std::fs::write(&index, b"this is not a database").unwrap();
    assert_eq!(index_names(&path), expected);

    // An index that belongs to other data.
    let other = write(&dir, "b.plansight", &queries(&QUERIES[2..]));
    index_names(&other);
    std::fs::copy(other.join(INDEX_FILENAME), &index).unwrap();
    assert_eq!(index_names(&path), expected);

    let leftovers = std::fs::read_dir(&path)
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().contains("tmp")
        })
        .count();
    assert_eq!(leftovers, 0);
}

#[test]
fn diff_reports_each_status_and_the_threshold_applies() {
    let dir = TempDir::new().unwrap();
    let baseline = write(
        &dir,
        "base.plansight",
        &queries(&[
            ("shop", "slower", 10.0, 5),
            ("shop", "faster", 10.0, 5),
            ("shop", "same", 10.0, 5),
            ("shop", "gone", 10.0, 5),
            // The same SQL in another database is another query.
            ("billing", "slower", 10.0, 5),
        ]),
    );
    let mut target_queries = queries(&[
        ("shop", "slower", 15.0, 5),
        ("shop", "faster", 5.0, 5),
        ("shop", "same", 11.0, 5),
        ("shop", "added", 10.0, 5),
        ("billing", "slower", 10.0, 5),
    ]);
    // "same" now runs with another plan.
    let (_, other_plan) = sample_query("shop", "SELECT 1", "SELECT 1", "x", 1.0, 1, noon());
    let same = target_queries
        .values_mut()
        .find(|q| q.normalized_query().contains(" same "))
        .unwrap();
    let old_root = std::mem::replace(
        &mut same.representative_plan.parsed.root,
        other_plan.representative_plan.parsed.root,
    );
    same.representative_plan.parsed.root.children.push(old_root);
    let target = write(&dir, "target.plansight", &target_queries);

    let status = |threshold: f64| {
        let store = DiffQueryStore::open(&baseline, &target, threshold).unwrap();
        let page = store
            .query_page(
                &QueryFilter::default(),
                &sort(SortColumn::RegressionDelta, false),
                0,
                10,
            )
            .unwrap();
        names(&page)
            .into_iter()
            .zip(page.items)
            .map(|(name, item)| (name, item.diff_status.unwrap()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let at_20 = status(20.0);
    assert_eq!(at_20["shop.slower"], DiffStatus::Regressed);
    assert_eq!(at_20["shop.faster"], DiffStatus::Improved);
    assert_eq!(at_20["shop.same"], DiffStatus::Unchanged);
    assert_eq!(at_20["shop.gone"], DiffStatus::Removed);
    assert_eq!(at_20["shop.added"], DiffStatus::New);
    assert_eq!(at_20["billing.slower"], DiffStatus::Unchanged);
    assert_eq!(status(60.0)["shop.slower"], DiffStatus::Unchanged);
    assert_eq!(status(5.0)["shop.same"], DiffStatus::Regressed);

    let store = DiffQueryStore::open(&baseline, &target, 20.0).unwrap();
    let changed = QueryFilter::parse_search_bar("changed:true");
    assert_eq!(sorted_names(&store, &changed), ["shop.same"]);
    let filter = QueryFilter::parse_search_bar("db:shop mean>10.5");
    assert_eq!(sorted_names(&store, &filter), ["shop.slower", "shop.same"]);

    let all = store
        .query_page(&QueryFilter::default(), &SortSpec::default(), 0, 10)
        .unwrap();
    for (name, item) in names(&all).iter().zip(&all.items) {
        let (before, after) = store.hydrate_pair(&item.group_key);
        assert_eq!(before.is_none(), name == "shop.added", "{name}");
        assert_eq!(after.is_none(), name == "shop.gone", "{name}");
        // A removed query still opens, from the baseline.
        store.hydrate_detail(&item.group_key, None).unwrap();
    }
}
