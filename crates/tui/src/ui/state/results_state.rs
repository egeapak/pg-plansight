//! The results screen: the query list, and the detail view of one query.
//!
//! This file holds the state and what both views use. The views, the background
//! analysis and the summary model are in the submodules.

mod analysis;
mod detail;
mod highlight;
mod histogram;
mod list;
#[cfg(feature = "llm-summary")]
mod llm;
mod tabs;
mod widgets;

use analysis::update_analysis;
use detail::render_detail_view;
use highlight::SqlHighlighter;

use crate::ui::app::{App, AppState, LlmConfig, StateChange};
use crate::ui::clipboard::{ClipboardWriter, CopyOutcome};
use crate::ui::help;
use crate::ui::state::query_detail_view::{
    AnalysisStatus, QueryDetailView, RootCauseSummary, SummaryStatus,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use crossterm::event::{KeyCode, KeyEvent};
use hashbrown::HashMap;
use pg_plansight_core::{ProcessedQuery, UNKNOWN_DATABASE};
use pg_plansight_storage::{
    BundleWriteOptions, ExportFormat, InMemoryQueryStore, QueryFilter, QueryListItem, QueryPage,
    QueryStore, SortColumn, SortSpec, StoreMetadata,
};
use ratatui::{Frame, text::Text, widgets::TableState};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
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

impl SortOrder {
    fn to_sort_column(self) -> SortColumn {
        match self {
            SortOrder::Count => SortColumn::Count,
            SortOrder::Mean => SortColumn::Mean,
            SortOrder::Min => SortColumn::Min,
            SortOrder::Max => SortColumn::Max,
            SortOrder::StdDev => SortColumn::StdDev,
            SortOrder::P99 => SortColumn::P99,
            SortOrder::TotalTime => SortColumn::TotalTime,
            SortOrder::SloBreaches => SortColumn::SloBreaches,
            SortOrder::RegressionDelta => SortColumn::RegressionDelta,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SortState {
    pub order: SortOrder,
    pub ascending: bool,
}

#[derive(Debug, Clone)]
pub enum FocusedPane {
    QueryList,
    QueryDetails,
    ExecutionPlan,
}

pub enum ViewMode {
    List,
    Detail {
        query_fingerprint: String,
        detail_view: Box<QueryDetailView>,
    },
}

const DEFAULT_PAGE_SIZE: usize = 200;
const MAX_DETAIL_CACHE_ENTRIES: usize = 32;

pub struct ResultsState {
    // Storage-backed query engine (InMemoryQueryStore, IndexedParquetStore, or DiffQueryStore)
    store: Box<dyn QueryStore>,
    store_meta: StoreMetadata,
    /// Current viewport page of lightweight list items (never holds full plans/executions).
    current_page: QueryPage,
    window_offset: usize,
    page_size: usize,
    /// Keys of the current page (kept in sync with `current_page.items`).
    sorted_query_fingerprints: Vec<String>,
    /// Bounded cache of lazily hydrated full [`ProcessedQuery`] details.
    detail_cache: HashMap<String, Arc<ProcessedQuery>>,
    /// Cached database column width (computed once from `store_meta`, not per frame).
    cached_database_width: Option<u16>,

    // Search & filter state
    active_filter: QueryFilter,
    search_input: String,
    search_mode: bool,

    // List view state
    selected_query_index: usize,
    /// Scroll offset/selection driver for the query table; without stateful
    /// rendering the table always draws from row 0 and any selection below
    /// the viewport is invisible.
    query_table_state: TableState,
    sort_state: SortState,
    query_scroll: u16,
    plan_scroll: u16,
    plan_horizontal_scroll: u16,
    focused_pane: FocusedPane,
    /// Transient feedback line ("Copied", "Export failed: ...") shown in the
    /// status bar; clipboard/export outcomes were previously discarded.
    /// The bool is `is_error`, driving the styling (green vs red).
    notification: Option<(String, bool, std::time::Instant)>,
    /// Cached compact plan rendering for the selected query, keyed by
    /// fingerprint: re-rendering the tree on every draw is wasted work.
    plan_render_cache: Option<(String, Text<'static>)>,
    clipboard: ClipboardWriter,

    // Shared rendering resources
    highlighter: SqlHighlighter,

    // Date range info
    date_range_start: Option<DateTime<Utc>>,
    date_range_end: Option<DateTime<Utc>>,

    // Workload & LLM summary state
    total_db_time_ms: f64,
    llm_config: LlmConfig,
    summary_cache: HashMap<String, RootCauseSummary>,

    /// Problems of the run that produced this data (unreadable files, a missing
    /// `%d`), shown because an incomplete result otherwise looks complete.
    notices: Vec<String>,
    /// Scroll offset of the `?` popup while it is open.
    help_scroll: Option<u16>,

    // Current view mode
    view_mode: ViewMode,
}

/// The part of a query fingerprint that is safe in a file name. An imported
/// bundle supplies the fingerprint, so it can hold a path such as `/../x`.
fn file_name_part(fingerprint: &str) -> String {
    let part: String = fingerprint
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(64)
        .collect();
    if part.is_empty() {
        "query".to_string()
    } else {
        part
    }
}

/// Remove control characters, such as the escape bytes of a terminal sequence,
/// so that printing a saved file cannot drive the terminal.
fn strip_control(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

impl ResultsState {
    /// Create a [`ResultsState`] backed by any [`QueryStore`] (Parquet+SQLite,
    /// DiffQueryStore, or InMemoryQueryStore).
    /// `llm_config` drives root-cause summary generation in the detail view.
    pub fn from_store_with_llm_config(store: Box<dyn QueryStore>, llm_config: LlmConfig) -> Self {
        let store_meta = store.metadata();
        let total_db_time_ms = store_meta.total_time_ms;
        let cached_database_width = if store_meta.distinct_databases.is_empty() {
            None
        } else {
            let widest = store_meta
                .distinct_databases
                .iter()
                .map(|d| d.chars().count())
                .max()
                .unwrap_or(0)
                .max(UNKNOWN_DATABASE.len())
                .max("Database".len())
                .min(20);
            Some(widest as u16)
        };
        let default_sort = if store_meta.is_diff_mode {
            SortOrder::RegressionDelta
        } else {
            SortOrder::Count
        };
        let date_range_start = store_meta.date_range_start;
        let date_range_end = store_meta.date_range_end;

        let mut instance = Self {
            store,
            store_meta,
            current_page: QueryPage {
                total_matches: 0,
                items: Vec::new(),
            },
            window_offset: 0,
            page_size: DEFAULT_PAGE_SIZE,
            sorted_query_fingerprints: Vec::new(),
            detail_cache: HashMap::new(),
            cached_database_width,
            active_filter: QueryFilter::default(),
            search_input: String::new(),
            search_mode: false,
            selected_query_index: 0,
            query_table_state: TableState::default(),
            sort_state: SortState {
                order: default_sort,
                ascending: false,
            },
            query_scroll: 0,
            plan_scroll: 0,
            plan_horizontal_scroll: 0,
            focused_pane: FocusedPane::QueryList,
            notification: None,
            plan_render_cache: None,
            clipboard: ClipboardWriter::default(),
            help_scroll: None,
            highlighter: SqlHighlighter::new(),
            date_range_start,
            date_range_end,
            total_db_time_ms,
            llm_config,
            summary_cache: HashMap::new(),
            notices: Vec::new(),
            view_mode: ViewMode::List,
        };

        instance.refresh_page();
        instance
    }

    pub fn with_notices(mut self, notices: Vec<String>) -> Self {
        self.notices = notices;
        self
    }

    pub fn new_with_processed_queries_and_llm_config(
        processed_queries: HashMap<String, ProcessedQuery>,
        date_range_start: Option<DateTime<Utc>>,
        date_range_end: Option<DateTime<Utc>>,
        llm_config: LlmConfig,
    ) -> Self {
        let store = InMemoryQueryStore::new(processed_queries, date_range_start, date_range_end);
        Self::from_store_with_llm_config(Box::new(store), llm_config)
    }

    fn sort_processed_queries(&mut self) {
        self.window_offset = 0;
        self.refresh_page();
    }

    fn refresh_page(&mut self) {
        let spec = SortSpec {
            column: self.sort_state.order.to_sort_column(),
            ascending: self.sort_state.ascending,
        };
        match self.store.query_page(
            &self.active_filter,
            &spec,
            self.window_offset,
            self.page_size,
        ) {
            Ok(page) => {
                self.sorted_query_fingerprints =
                    page.items.iter().map(|i| i.group_key.clone()).collect();
                self.current_page = page;
                if self.current_page.total_matches == 0 {
                    self.selected_query_index = 0;
                    self.window_offset = 0;
                } else if self.selected_query_index >= self.current_page.total_matches {
                    self.selected_query_index = self.current_page.total_matches - 1;
                }
            }
            Err(e) => {
                self.notify_error(format!("Query failed: {e}"));
            }
        }
    }

    fn ensure_selection_in_window(&mut self) {
        let total = self.current_page.total_matches;
        if total == 0 {
            self.selected_query_index = 0;
            return;
        }
        if self.selected_query_index >= total {
            self.selected_query_index = total - 1;
        }
        if self.selected_query_index < self.window_offset
            || self.selected_query_index >= self.window_offset + self.current_page.items.len()
        {
            self.window_offset = (self.selected_query_index / self.page_size) * self.page_size;
            self.refresh_page();
        }
    }

    fn selected_item(&self) -> Option<&QueryListItem> {
        let local = self.selected_query_index.checked_sub(self.window_offset)?;
        self.current_page.items.get(local)
    }

    fn selected_group_key(&self) -> Option<String> {
        self.selected_item().map(|i| i.group_key.clone())
    }

    /// Lazily hydrate full [`ProcessedQuery`] details from the backing store
    /// with a bounded cache so list browsing keeps RAM tiny.
    fn hydrate_query(&mut self, group_key: &str) -> Option<Arc<ProcessedQuery>> {
        if let Some(cached) = self.detail_cache.get(group_key) {
            return Some(Arc::clone(cached));
        }
        match self
            .store
            .hydrate_detail(group_key, self.active_filter.time_window)
        {
            Ok(pq) => {
                if self.detail_cache.len() >= MAX_DETAIL_CACHE_ENTRIES {
                    self.detail_cache.clear();
                }
                self.detail_cache
                    .insert(group_key.to_string(), Arc::clone(&pq));
                Some(pq)
            }
            Err(e) => {
                self.notify_error(format!("Failed to load query detail: {e}"));
                None
            }
        }
    }

    fn apply_search_input(&mut self) {
        let prev_window = self.active_filter.time_window;
        let mut parsed = QueryFilter::parse_search_bar(&self.search_input);
        parsed.time_window = prev_window;
        self.active_filter = parsed;
        self.selected_query_index = 0;
        self.window_offset = 0;
        self.query_scroll = 0;
        self.plan_scroll = 0;
        self.plan_horizontal_scroll = 0;
        self.refresh_page();
    }

    fn shift_time_window(&mut self, forward: bool) {
        let (Some(min_ts), Some(max_ts)) = (self.date_range_start, self.date_range_end) else {
            return;
        };
        let step = ChronoDuration::hours(1);
        let new_window = match self.active_filter.time_window {
            None => {
                let end = (min_ts + step).min(max_ts);
                Some((min_ts, end))
            }
            Some((start, end)) => {
                let width = (end - start).max(step);
                if forward {
                    let ne = (end + step).min(max_ts);
                    let ns = (ne - width).max(min_ts);
                    Some((ns, ne))
                } else {
                    let ns = (start - step).max(min_ts);
                    let ne = (ns + width).min(max_ts);
                    Some((ns, ne))
                }
            }
        };
        self.active_filter.time_window = new_window;
        self.detail_cache.clear();
        self.selected_query_index = 0;
        self.window_offset = 0;
        self.refresh_page();
    }

    fn get_unique_query_count(&self) -> usize {
        self.current_page.total_matches
    }

    /// Show a transient success message in the status bar.
    fn notify(&mut self, message: impl Into<String>) {
        self.notification = Some((message.into(), false, std::time::Instant::now()));
    }

    /// Show a transient error message in the status bar (styled red).
    fn notify_error(&mut self, message: impl Into<String>) {
        self.notification = Some((message.into(), true, std::time::Instant::now()));
    }

    /// The active notification (message, is_error), if it has not expired yet.
    fn active_notification(&self) -> Option<(&str, bool)> {
        const NOTIFICATION_TTL: std::time::Duration = std::time::Duration::from_secs(5);
        match &self.notification {
            Some((message, is_error, at)) if at.elapsed() < NOTIFICATION_TTL => {
                Some((message, *is_error))
            }
            _ => None,
        }
    }

    fn copy_with_feedback(&mut self, content: String, what: &str) {
        match self.clipboard.copy(&content) {
            Ok(CopyOutcome::Copied) => self.notify(format!("{what} copied to clipboard")),
            Ok(CopyOutcome::SentToTerminal) => self.notify(format!(
                "{what} sent to terminal clipboard (w: save to file)"
            )),
            Err(e) => self.notify_error(e),
        }
    }

    /// Write the SQL and the plan of one query to a new file in the current
    /// directory, for terminals without a usable clipboard.
    fn save_query(&mut self, group_key: &str) {
        let Some(query) = self.hydrate_query(group_key) else {
            return;
        };
        let plan = &query.representative_plan;
        let fingerprint = self
            .current_page
            .items
            .iter()
            .find(|item| item.group_key == group_key)
            .map_or_else(
                || file_name_part(""),
                |item| file_name_part(&item.fingerprint),
            );
        let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let filename = format!("pg_query_{fingerprint}_{timestamp}.txt");
        let content = format!(
            "{}\n\n-- Plan of the slowest execution ({:.2} ms)\n{}\n",
            strip_control(&plan.formatted_query),
            plan.duration_ms,
            strip_control(plan.raw_plan())
        );
        let result = std::fs::File::create_new(&filename)
            .and_then(|mut file| std::io::Write::write_all(&mut file, content.as_bytes()));
        match result {
            Ok(()) => self.notify(format!("Saved {filename}")),
            Err(e) => self.notify_error(format!("Cannot save {filename}: {e}")),
        }
    }

    fn get_current_sql(&mut self) -> Option<String> {
        let key = self.selected_group_key()?;
        self.hydrate_query(&key)
            .map(|q| q.representative_plan.formatted_query.clone())
    }

    fn get_current_execution_plan(&mut self) -> Option<String> {
        let key = self.selected_group_key()?;
        self.hydrate_query(&key)
            .map(|q| q.representative_plan.raw_plan().to_string())
    }

    fn export_analysis(&self) -> Result<String, String> {
        use chrono::Local;

        // Default interactive export format: compressed Parquet bundle with FTS5 index.
        let timestamp = Local::now().format("%Y%m%d_%H%M%S");
        let filename = format!("pg_analysis_{}.plansight", timestamp);
        let path = std::path::Path::new(&filename);

        self.store
            .export_all(path, ExportFormat::Parquet, &BundleWriteOptions::default())
            .map_err(|e| format!("Failed to export: {}", e))?;

        Ok(filename)
    }

    fn switch_to_detail_view(&mut self) {
        if let Some(selected_fingerprint) = self.selected_group_key() {
            // Cancel any in-flight summary from a previous query before switching.
            if let ViewMode::Detail { detail_view, .. } = &mut self.view_mode {
                detail_view.cancel_summary();
            }

            let mut detail_view = QueryDetailView::new();
            if let Some(cached) = self.summary_cache.get(&selected_fingerprint) {
                detail_view.summary_status = SummaryStatus::Completed(cached.clone());
            }
            if let Some(existing) = self
                .hydrate_query(&selected_fingerprint)
                .and_then(|q| q.plan_analysis.clone())
            {
                detail_view.analysis_result = Some(existing);
                detail_view.analysis_status = AnalysisStatus::Completed;
            } else {
                detail_view.start_analysis_delay();
            }

            self.view_mode = ViewMode::Detail {
                query_fingerprint: selected_fingerprint,
                detail_view: Box::new(detail_view),
            };
        }
    }

    fn switch_to_list_view(&mut self) {
        if let ViewMode::Detail { detail_view, .. } = &mut self.view_mode {
            detail_view.cancel_summary();
        }
        self.view_mode = ViewMode::List;
    }

    fn toggle_sort(&mut self, order: SortOrder) {
        if self.sort_state.order == order {
            self.sort_state.ascending = !self.sort_state.ascending;
        } else {
            self.sort_state.order = order;
            self.sort_state.ascending = false;
        }
        self.sort_processed_queries();
        self.selected_query_index = 0;
        self.query_scroll = 0;
        self.plan_scroll = 0;
        self.plan_horizontal_scroll = 0;
    }

    fn render(&mut self, f: &mut Frame) {
        let area = f.area();
        let detail_fp = match &self.view_mode {
            ViewMode::Detail {
                query_fingerprint, ..
            } => Some(query_fingerprint.clone()),
            ViewMode::List => None,
        };

        if let Some(fp) = detail_fp {
            let hydrated = self.hydrate_query(&fp);
            let notification = self
                .active_notification()
                .map(|(message, is_error)| (message.to_string(), is_error));
            if let Some(query) = hydrated
                && let ViewMode::Detail { detail_view, .. } = &mut self.view_mode
            {
                update_analysis(
                    detail_view,
                    &fp,
                    &query,
                    self.total_db_time_ms,
                    &self.llm_config,
                    &mut self.summary_cache,
                );
                render_detail_view(
                    f,
                    area,
                    &query,
                    detail_view,
                    &mut self.highlighter,
                    notification
                        .as_ref()
                        .map(|(message, is_error)| (message.as_str(), *is_error)),
                );
            }
        } else {
            self.render_results_screen(f, area);
        }
    }
}

#[async_trait]
impl AppState for ResultsState {
    fn ui(&mut self, f: &mut Frame, _app: &App) {
        self.render(f);
        if let Some(scroll) = &mut self.help_scroll {
            help::render(f, f.area(), &self.notices, scroll);
        }
    }

    async fn process_key(&mut self, key_event: KeyEvent, _app: &mut App) -> StateChange {
        if let Some(scroll) = &mut self.help_scroll {
            match key_event.code {
                KeyCode::Up | KeyCode::PageUp => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::PageDown => *scroll = scroll.saturating_add(1),
                KeyCode::Null => {}
                // Any other key closes the popup and does nothing else.
                _ => self.help_scroll = None,
            }
            return StateChange::Keep;
        }

        let detail_fp = match &self.view_mode {
            ViewMode::Detail {
                query_fingerprint, ..
            } => Some(query_fingerprint.clone()),
            ViewMode::List => None,
        };

        if let Some(fp) = detail_fp {
            self.process_detail_key(&fp, key_event)
        } else {
            self.process_list_key(key_event)
        }
    }

    fn is_noninteractive(&self) -> bool {
        if let ViewMode::Detail { detail_view, .. } = &self.view_mode {
            let analysis_in_flight = matches!(
                detail_view.analysis_status,
                AnalysisStatus::Delayed(_) | AnalysisStatus::Running
            );
            let summary_in_flight = matches!(detail_view.summary_status, SummaryStatus::Generating);
            analysis_in_flight || summary_in_flight
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests;
