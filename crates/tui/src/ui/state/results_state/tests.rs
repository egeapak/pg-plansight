use super::analysis::{start_analysis, update_analysis};
use super::list::visible_stat_columns;
use super::tabs::render_analysis_insights_tab;
use super::*;
use crate::ui::state::query_detail_view::{AnalysisTab, SummarySource};
use chrono::{DateTime, TimeZone, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pg_plansight_core::{
    ExecutionRecord, NodeType, ParsedPlan, PerformancePercentiles, PlanCost, PlanNode, PlanSource,
    ProcessedQuery, QueryGroupStatistics, QueryPlan, ScanType, TableReference,
};

#[test]
fn a_fingerprint_from_a_bundle_cannot_leave_the_directory() {
    assert_eq!(file_name_part("00ab34ef"), "00ab34ef");
    assert_eq!(file_name_part("/../../x/0a"), "0a");
    assert_eq!(file_name_part("/../../"), "query");
}

#[test]
fn saved_text_has_no_terminal_escapes() {
    assert_eq!(
        strip_control("SELECT 1,\n\t'\u{1b}[31mé\u{9b}2J\r'"),
        "SELECT 1,\n\t'[31mé2J'"
    );
}

// ─── Helpers ──────────────────────────────────────────────────────────────

fn fixed_ts(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(seconds, 0).single().unwrap()
}

fn make_plan_node() -> PlanNode {
    PlanNode::new(
        NodeType::Scan(ScanType::SeqScan {
            table: TableReference {
                schema: None,
                name: "test_table".to_string(),
                alias: None,
            },
        }),
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: 1.0,
            max_total_cost: 10.0,
            estimated_rows: 100,
            estimated_width: 8,
        },
        "Seq Scan on test_table".to_string(),
    )
}

fn make_query_plan(query_text: &str, duration_ms: f64, ts: DateTime<Utc>) -> QueryPlan {
    QueryPlan {
        database: None,
        timestamp: ts,
        duration_ms,
        query_text: query_text.to_string(),
        normalized_query: query_text.to_string(),
        formatted_query: query_text.to_string(),
        source: PlanSource::Text {
            raw_text: "Seq Scan on test_table (cost=0.00..1.00 rows=1 width=8)".to_string(),
        },
        parsed: ParsedPlan::new(make_plan_node()),
    }
}

fn make_processed_query(
    query_text: &str,
    count: usize,
    mean: f64,
    min: f64,
    max: f64,
    std_dev: f64,
    ts: DateTime<Utc>,
) -> ProcessedQuery {
    let executions: Vec<ExecutionRecord> = (0..count)
        .map(|_| ExecutionRecord {
            timestamp: ts,
            duration_ms: mean,
        })
        .collect();
    let statistics = QueryGroupStatistics {
        count,
        total_duration_ms: mean * count as f64,
        min_duration_ms: min,
        max_duration_ms: max,
        mean_duration_ms: mean,
        std_dev_ms: std_dev,
        min_timestamp: ts,
        max_timestamp: ts,
        percentiles: PerformancePercentiles {
            p25: 0.0,
            p50: 0.0,
            p90: 0.0,
            p95: 0.0,
            p99: 0.0,
        },
        hourly_histogram: std::collections::HashMap::new(),
        executions,
    };

    ProcessedQuery {
        representative_plan: make_query_plan(query_text, max, ts),
        statistics,
        complexity_score: None,
        metadata: None,
        regression_analysis: None,
        plan_analysis: None,
        imported_fingerprint: None,
    }
}

fn state_of(queries: HashMap<String, ProcessedQuery>, ts: DateTime<Utc>) -> ResultsState {
    ResultsState::new_with_processed_queries_and_llm_config(
        queries,
        Some(ts),
        Some(ts),
        LlmConfig::default(),
    )
}

/// Build a ResultsState with 3 queries having distinct statistics.
///
/// - fingerprint_a: count=10, mean=100, min=50,  max=200, stddev=20
/// - fingerprint_b: count=5,  mean=300, min=100, max=500, stddev=80
/// - fingerprint_c: count=20, mean=50,  min=10,  max=90,  stddev=5
fn build_three_query_state() -> ResultsState {
    let ts = fixed_ts(1_700_000_000);
    let mut queries: HashMap<String, ProcessedQuery> = HashMap::new();
    queries.insert(
        "fingerprint_a".to_string(),
        make_processed_query(
            "SELECT a FROM t WHERE id = ?",
            10,
            100.0,
            50.0,
            200.0,
            20.0,
            ts,
        ),
    );
    queries.insert(
        "fingerprint_b".to_string(),
        make_processed_query(
            "SELECT b FROM t WHERE id = ?",
            5,
            300.0,
            100.0,
            500.0,
            80.0,
            ts,
        ),
    );
    queries.insert(
        "fingerprint_c".to_string(),
        make_processed_query(
            "SELECT c FROM t WHERE id = ?",
            20,
            50.0,
            10.0,
            90.0,
            5.0,
            ts,
        ),
    );
    state_of(queries, ts)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn render_table_text(state: &mut ResultsState) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10)).expect("test terminal");
    terminal
        .draw(|f| state.render_queries_table(f, f.area()))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    buffer
        .content()
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn database_column_is_hidden_without_databases() {
    let mut state = build_three_query_state();
    assert_eq!(state.database_column_width(), None);
    assert!(!render_table_text(&mut state).contains("Database"));
}

#[test]
fn database_column_shows_each_querys_database() {
    let ts = fixed_ts(1_700_000_000);
    let mut queries: HashMap<String, ProcessedQuery> = HashMap::new();
    for (key, database) in [("in_shop", Some("shop")), ("no_db", None)] {
        let mut query = make_processed_query("SELECT 1", 1, 1.0, 1.0, 1.0, 0.0, ts);
        query.representative_plan.database = database.map(Into::into);
        queries.insert(key.to_string(), query);
    }
    let mut state = state_of(queries, ts);

    let text = render_table_text(&mut state);
    assert!(text.contains("Database"), "{text}");
    assert!(text.contains("shop"), "{text}");
    assert!(text.contains(UNKNOWN_DATABASE), "{text}");
}

// ─── Layout ───────────────────────────────────────────────────────────────

fn render_screen(state: &mut ResultsState, width: u16, height: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|f| state.render(f)).unwrap();
    terminal.backend().to_string()
}

#[test]
fn the_query_column_keeps_its_width_and_the_sorted_column_stays() {
    let titles = |available, sorted| {
        let columns = visible_stat_columns(available, sorted);
        columns.iter().map(|c| c.title).collect::<Vec<_>>()
    };
    assert_eq!(
        titles(100, SortOrder::Count),
        ["Count", "Mean", "Min", "Max", "StdDev"]
    );
    assert_eq!(titles(60, SortOrder::Count), ["Count", "Mean", "Max"]);
    assert_eq!(titles(40, SortOrder::StdDev), ["Count", "Mean", "StdDev"]);
    assert_eq!(titles(70, SortOrder::P99), ["Count", "Mean", "Max", "P99"]);
}

#[test]
fn an_80x24_terminal_shows_query_text_and_the_help_key() {
    let mut state = build_three_query_state();
    let screen = render_screen(&mut state, 80, 24);
    let row = screen.lines().find(|l| l.contains("50.00")).unwrap();
    assert!(row.contains("SELECT"), "{screen}");
    assert!(screen.contains("?(help) q(quit)"), "{screen}");
}

#[tokio::test]
async fn the_help_popup_opens_and_any_key_closes_it() {
    let mut state = build_three_query_state();
    let mut app = App::new();
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    state.process_key(key('?'), &mut app).await;
    assert!(state.help_scroll.is_some());
    // `q` closes the popup instead of the program.
    let change = state.process_key(key('q'), &mut app).await;
    assert!(matches!(change, StateChange::Keep));
    assert!(state.help_scroll.is_none());
}

// ─── Sort Logic ───────────────────────────────────────────────────────────

#[test]
fn test_sort_count_descending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::Count;
    state.sort_state.ascending = false;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // count: c=20, a=10, b=5
    assert_eq!(fps[0], "fingerprint_c");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_b");
}

#[test]
fn test_sort_count_ascending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::Count;
    state.sort_state.ascending = true;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // count: b=5, a=10, c=20
    assert_eq!(fps[0], "fingerprint_b");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_c");
}

#[test]
fn test_sort_mean_descending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::Mean;
    state.sort_state.ascending = false;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // mean: b=300, a=100, c=50
    assert_eq!(fps[0], "fingerprint_b");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_c");
}

#[test]
fn test_sort_mean_ascending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::Mean;
    state.sort_state.ascending = true;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // mean: c=50, a=100, b=300
    assert_eq!(fps[0], "fingerprint_c");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_b");
}

#[test]
fn test_sort_min_descending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::Min;
    state.sort_state.ascending = false;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // min: b=100, a=50, c=10
    assert_eq!(fps[0], "fingerprint_b");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_c");
}

#[test]
fn test_sort_min_ascending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::Min;
    state.sort_state.ascending = true;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // min: c=10, a=50, b=100
    assert_eq!(fps[0], "fingerprint_c");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_b");
}

#[test]
fn test_sort_max_descending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::Max;
    state.sort_state.ascending = false;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // max: b=500, a=200, c=90
    assert_eq!(fps[0], "fingerprint_b");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_c");
}

#[test]
fn test_sort_max_ascending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::Max;
    state.sort_state.ascending = true;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // max: c=90, a=200, b=500
    assert_eq!(fps[0], "fingerprint_c");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_b");
}

#[test]
fn test_sort_stddev_descending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::StdDev;
    state.sort_state.ascending = false;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // stddev: b=80, a=20, c=5
    assert_eq!(fps[0], "fingerprint_b");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_c");
}

#[test]
fn test_sort_stddev_ascending() {
    let mut state = build_three_query_state();
    state.sort_state.order = SortOrder::StdDev;
    state.sort_state.ascending = true;
    state.sort_processed_queries();
    let fps = &state.sorted_query_fingerprints;
    // stddev: c=5, a=20, b=80
    assert_eq!(fps[0], "fingerprint_c");
    assert_eq!(fps[1], "fingerprint_a");
    assert_eq!(fps[2], "fingerprint_b");
}

// ─── Sort Toggle ──────────────────────────────────────────────────────────

#[test]
fn test_sort_toggle_same_key_flips_direction() {
    let mut state = build_three_query_state();
    // Default is Count/descending after from_imported_data
    assert_eq!(state.sort_state.order, SortOrder::Count);
    assert!(!state.sort_state.ascending);

    // Press 'c' → same order → flip to ascending
    let result = state.process_list_key(key(KeyCode::Char('c')));
    assert!(matches!(result, StateChange::Keep));
    assert!(state.sort_state.ascending);

    // Press 'c' again → flip back
    let _ = state.process_list_key(key(KeyCode::Char('c')));
    assert!(!state.sort_state.ascending);
}

#[test]
fn test_sort_toggle_different_key_resets_to_descending() {
    let mut state = build_three_query_state();
    // Force Count to ascending
    let _ = state.process_list_key(key(KeyCode::Char('c')));
    assert!(state.sort_state.ascending);

    // Press 'm' → different key → Mean/descending
    let _ = state.process_list_key(key(KeyCode::Char('m')));
    assert_eq!(state.sort_state.order, SortOrder::Mean);
    assert!(!state.sort_state.ascending);
}

#[test]
fn test_all_sort_keys_set_correct_order() {
    let mut state = build_three_query_state();

    let _ = state.process_list_key(key(KeyCode::Char('n')));
    assert_eq!(state.sort_state.order, SortOrder::Min);

    let _ = state.process_list_key(key(KeyCode::Char('x')));
    assert_eq!(state.sort_state.order, SortOrder::Max);

    let _ = state.process_list_key(key(KeyCode::Char('s')));
    assert_eq!(state.sort_state.order, SortOrder::StdDev);

    let _ = state.process_list_key(key(KeyCode::Char('c')));
    assert_eq!(state.sort_state.order, SortOrder::Count);

    let _ = state.process_list_key(key(KeyCode::Char('m')));
    assert_eq!(state.sort_state.order, SortOrder::Mean);
}

// ─── Key Dispatch ─────────────────────────────────────────────────────────

#[test]
fn test_q_key_exits() {
    let mut state = build_three_query_state();
    let result = state.process_list_key(key(KeyCode::Char('q')));
    assert!(matches!(result, StateChange::Exit));
}

#[test]
fn test_tab_cycles_panes() {
    let mut state = build_three_query_state();
    assert!(matches!(state.focused_pane, FocusedPane::QueryList));

    let _ = state.process_list_key(key(KeyCode::Tab));
    assert!(matches!(state.focused_pane, FocusedPane::QueryDetails));

    let _ = state.process_list_key(key(KeyCode::Tab));
    assert!(matches!(state.focused_pane, FocusedPane::ExecutionPlan));

    let _ = state.process_list_key(key(KeyCode::Tab));
    assert!(matches!(state.focused_pane, FocusedPane::QueryList));
}

#[test]
fn test_up_at_zero_stays_zero() {
    let mut state = build_three_query_state();
    assert_eq!(state.selected_query_index, 0);
    let _ = state.process_list_key(key(KeyCode::Up));
    assert_eq!(state.selected_query_index, 0);
}

#[test]
fn test_down_navigates_and_clamps_at_last() {
    let mut state = build_three_query_state();
    let _ = state.process_list_key(key(KeyCode::Down));
    assert_eq!(state.selected_query_index, 1);

    let _ = state.process_list_key(key(KeyCode::Down));
    assert_eq!(state.selected_query_index, 2);

    // Already at last (2 of 3) — should not move further
    let _ = state.process_list_key(key(KeyCode::Down));
    assert_eq!(state.selected_query_index, 2);
}

#[test]
fn test_up_navigates_from_nonzero() {
    let mut state = build_three_query_state();
    state.selected_query_index = 2;
    let _ = state.process_list_key(key(KeyCode::Up));
    assert_eq!(state.selected_query_index, 1);
    let _ = state.process_list_key(key(KeyCode::Up));
    assert_eq!(state.selected_query_index, 0);
}

#[test]
fn test_unknown_key_returns_keep() {
    let mut state = build_three_query_state();
    let result = state.process_list_key(key(KeyCode::Char('z')));
    assert!(matches!(result, StateChange::Keep));
}

// ─── get_current_sql / get_current_execution_plan ─────────────────────────

#[test]
fn test_get_current_sql_empty_state_returns_none() {
    let mut state = state_of(HashMap::new(), fixed_ts(0));
    assert!(state.get_current_sql().is_none());
}

#[test]
fn test_get_current_execution_plan_empty_state_returns_none() {
    let mut state = state_of(HashMap::new(), fixed_ts(0));
    assert!(state.get_current_execution_plan().is_none());
}

#[test]
fn test_get_current_sql_returns_value_when_queries_present() {
    let mut state = build_three_query_state();
    assert!(state.get_current_sql().is_some());
}

#[test]
fn test_get_current_execution_plan_returns_value_when_queries_present() {
    let mut state = build_three_query_state();
    assert!(state.get_current_execution_plan().is_some());
}

#[test]
fn test_get_current_sql_changes_after_navigation() {
    let mut state = build_three_query_state();
    let sql_at_0 = state.get_current_sql().unwrap().to_string();
    let _ = state.process_list_key(key(KeyCode::Down));
    let sql_at_1 = state.get_current_sql().unwrap().to_string();
    assert_ne!(sql_at_0, sql_at_1);
}

// ─── Ranker & Root-Cause Summary integration ─────────────────────────────

#[test]
fn test_llm_config_resolve_model_path() {
    let explicit = std::path::PathBuf::from("/tmp/custom-model.pslm");
    let explicit_lora = std::path::PathBuf::from("/tmp/custom-adapter.psla");
    let cfg = LlmConfig {
        model_path: Some(explicit.clone()),
        lora_path: Some(explicit_lora.clone()),
        no_llm: false,
        llm_threads: 4,
    };
    assert_eq!(cfg.resolve_model_path(), Some(explicit));
    assert_eq!(cfg.resolve_lora_path(), Some(explicit_lora));

    let disabled = LlmConfig {
        model_path: Some(std::path::PathBuf::from("/tmp/custom-model.pslm")),
        lora_path: Some(std::path::PathBuf::from("/tmp/custom-adapter.psla")),
        no_llm: true,
        llm_threads: 4,
    };
    assert_eq!(disabled.resolve_model_path(), None);
    assert_eq!(disabled.resolve_lora_path(), None);
}

#[cfg(feature = "llm-summary")]
#[test]
fn test_explicit_lora_path_without_base_model_surfaces_notice_banner() {
    let ts = fixed_ts(1_700_000_000);
    let pq = make_processed_query(
        "SELECT * FROM orders WHERE status = ?",
        10,
        250.0,
        200.0,
        300.0,
        20.0,
        ts,
    );
    let mut queries = HashMap::new();
    queries.insert("fp_lora_notice".to_string(), pq);

    let llm_config = LlmConfig {
        model_path: None,
        lora_path: Some(std::path::PathBuf::from("/tmp/custom-workload.psla")),
        no_llm: false,
        llm_threads: 2,
    };
    // Only run the fallback assertion if no default cached .pslm exists on the test host.
    if llm_config.resolve_model_path().is_some_and(|p| p.is_file()) {
        return;
    }

    let mut state = ResultsState::new_with_processed_queries_and_llm_config(
        queries,
        Some(ts),
        Some(ts),
        llm_config,
    );
    state.switch_to_detail_view();

    let hydrated = match &state.view_mode {
        ViewMode::Detail {
            query_fingerprint, ..
        } => query_fingerprint.clone(),
        ViewMode::List => panic!("expected Detail view"),
    };
    let hydrated = state.hydrate_query(&hydrated).expect("query hydrates");
    if let ViewMode::Detail {
        query_fingerprint,
        detail_view,
    } = &mut state.view_mode
    {
        detail_view.selected_tab = AnalysisTab::AnalysisInsights;
        let query = &*hydrated;
        start_analysis(detail_view, query, state.total_db_time_ms);
        update_analysis(
            detail_view,
            query_fingerprint,
            query,
            state.total_db_time_ms,
            &state.llm_config,
            &mut state.summary_cache,
        );

        match &detail_view.summary_status {
            SummaryStatus::Completed(summary) => {
                assert_eq!(summary.source, SummarySource::CausalTemplate);
                let notice = summary
                    .notice
                    .as_deref()
                    .expect("explicit --lora-path without base .pslm must surface a notice");
                assert!(
                    notice.contains("--lora-path") && notice.contains(".pslm"),
                    "unexpected notice: {notice}"
                );
            }
            other => panic!("expected Completed summary with notice, got {other:?}"),
        }

        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30))
            .expect("test terminal");
        terminal
            .draw(|f| render_analysis_insights_tab(f, f.area(), query, detail_view))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let rendered: String = buffer
            .content()
            .chunks(buffer.area.width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("--lora-path"), "{rendered}");
        assert!(rendered.contains("[Causal Template]"), "{rendered}");
    } else {
        panic!("expected Detail view");
    }
}

#[test]
fn test_is_noninteractive_tracks_detail_async_work() {
    let mut state = build_three_query_state();
    assert!(!state.is_noninteractive());

    state.switch_to_detail_view();
    // Immediately after entering detail view, analysis is Delayed -> noninteractive = true
    assert!(state.is_noninteractive());

    if let ViewMode::Detail { detail_view, .. } = &mut state.view_mode {
        detail_view.analysis_status = AnalysisStatus::Running;
    }
    assert!(state.is_noninteractive());

    if let ViewMode::Detail { detail_view, .. } = &mut state.view_mode {
        detail_view.analysis_status = AnalysisStatus::Completed;
        detail_view.summary_status = SummaryStatus::Generating;
    }
    assert!(state.is_noninteractive());

    if let ViewMode::Detail { detail_view, .. } = &mut state.view_mode {
        detail_view.summary_status = SummaryStatus::Completed(RootCauseSummary {
            text: "done".to_string(),
            source: SummarySource::CausalTemplate,
            notice: None,
        });
    }
    assert!(!state.is_noninteractive());

    state.switch_to_list_view();
    assert!(!state.is_noninteractive());
}

#[test]
fn test_switch_to_list_view_cancels_summary() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut state = build_three_query_state();
    state.switch_to_detail_view();
    let cancel = Arc::new(AtomicBool::new(false));
    if let ViewMode::Detail { detail_view, .. } = &mut state.view_mode {
        detail_view.summary_cancel = Some(Arc::clone(&cancel));
        detail_view.summary_status = SummaryStatus::Generating;
    }

    state.switch_to_list_view();
    assert!(cancel.load(Ordering::Relaxed));
}

#[test]
fn test_insights_tab_renders_root_cause_summary_and_ranked_issues() {
    let ts = fixed_ts(1_700_000_000);
    // Build a large SeqScan node that triggers findings from default analyzers
    let mut large_scan = PlanNode::new(
        NodeType::Scan(ScanType::SeqScan {
            table: TableReference {
                schema: None,
                name: "orders".to_string(),
                alias: None,
            },
        }),
        PlanCost {
            startup_cost: 0.0,
            min_total_cost: 12000.0,
            max_total_cost: 12000.0,
            estimated_rows: 500_000,
            estimated_width: 64,
        },
        "Seq Scan on orders (cost=0.00..12000.00 rows=500000 width=64)".to_string(),
    );
    large_scan.actuals = Some(pg_plansight_core::PlanActuals {
        actual_time_ms: Some(450.0),
        actual_rows: Some(500_000),
        actual_loops: Some(1),
    });

    let mut pq = make_processed_query(
        "SELECT * FROM orders WHERE status = ?",
        20,
        450.0,
        400.0,
        500.0,
        25.0,
        ts,
    );
    pq.representative_plan.parsed = ParsedPlan::new(large_scan);
    pq.representative_plan.parsed.execution_time_ms = Some(450.0);

    let mut queries = HashMap::new();
    queries.insert("fp_orders".to_string(), pq);

    let llm_config = LlmConfig {
        model_path: None,
        lora_path: None,
        no_llm: true,
        llm_threads: 4,
    };
    let mut state = ResultsState::new_with_processed_queries_and_llm_config(
        queries,
        Some(ts),
        Some(ts),
        llm_config,
    );
    state.switch_to_detail_view();

    // Trigger analysis synchronously (no tokio runtime) and switch to Tab 5
    let hydrated = match &state.view_mode {
        ViewMode::Detail {
            query_fingerprint, ..
        } => query_fingerprint.clone(),
        ViewMode::List => panic!("expected Detail view"),
    };
    let hydrated = state.hydrate_query(&hydrated).expect("query hydrates");
    if let ViewMode::Detail {
        query_fingerprint,
        detail_view,
    } = &mut state.view_mode
    {
        detail_view.selected_tab = AnalysisTab::AnalysisInsights;
        let query = &*hydrated;
        start_analysis(detail_view, query, state.total_db_time_ms);
        update_analysis(
            detail_view,
            query_fingerprint,
            query,
            state.total_db_time_ms,
            &state.llm_config,
            &mut state.summary_cache,
        );

        assert_eq!(detail_view.analysis_status, AnalysisStatus::Completed);
        let result = detail_view
            .analysis_result
            .as_ref()
            .expect("analysis result populated");
        assert!(
            !result.combined_result.summary.top_issues.is_empty(),
            "expected at least one impact-ranked top issue"
        );

        #[cfg(feature = "llm-summary")]
        {
            assert!(matches!(
                detail_view.summary_status,
                SummaryStatus::Completed(RootCauseSummary {
                    source: SummarySource::CausalTemplate,
                    ..
                })
            ));
            assert!(state.summary_cache.contains_key("fp_orders"));
        }

        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .expect("test terminal");
        terminal
            .draw(|f| render_analysis_insights_tab(f, f.area(), query, detail_view))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let rendered: String = buffer
            .content()
            .chunks(buffer.area.width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(rendered.contains("Root-Cause Summary"), "{rendered}");
        #[cfg(feature = "llm-summary")]
        assert!(rendered.contains("[Causal Template]"), "{rendered}");
        assert!(rendered.contains("[#1 Impact:"), "{rendered}");
    } else {
        panic!("expected Detail view");
    }
}

#[tokio::test]
async fn test_start_analysis_static_runs_async_and_delivers_result() {
    let mut state = build_three_query_state();
    state.switch_to_detail_view();

    let (fp, mut detail_view) = match std::mem::replace(&mut state.view_mode, ViewMode::List) {
        ViewMode::Detail {
            query_fingerprint,
            detail_view,
        } => (query_fingerprint, detail_view),
        ViewMode::List => panic!("expected Detail view"),
    };

    let hydrated = state.hydrate_query(&fp).expect("query hydrates");
    let query = &*hydrated;
    start_analysis(&mut detail_view, query, state.total_db_time_ms);
    assert_eq!(detail_view.analysis_status, AnalysisStatus::Running);
    assert!(detail_view.analysis_receiver.is_some());

    // Await the oneshot receiver directly to verify spawn_blocking delivery
    let rx = detail_view
        .analysis_receiver
        .take()
        .expect("receiver present");
    let delivered = rx.await.expect("channel ok").expect("analysis ok");
    assert!(!delivered.analyzer_results.is_empty());
}
