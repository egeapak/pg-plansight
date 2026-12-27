use async_trait::async_trait;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hashbrown::HashMap;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Axis, Block, Borders, Cell, Chart, Dataset, GraphType, Paragraph, Row, Table, TableState,
    },
};
use syntect::easy::HighlightLines;
use syntect::highlighting::ThemeSet;
use syntect::parsing::SyntaxSet;

/// Convert one syntect highlighted segment `(style, text)` into a ratatui
/// [`Span`]. This replaces the `syntect-tui` crate, which is pinned to
/// ratatui 0.29 and blocks upgrading ratatui. It maps syntect's RGB foreground
/// and background plus its font style (bold/italic/underline) onto a ratatui
/// [`Style`], matching what `syntect_tui::into_span` produced.
fn syntect_segment_to_span(style: &syntect::highlighting::Style, text: &str) -> Span<'static> {
    use syntect::highlighting::FontStyle;
    // Match syntect-tui's colour translation: a syntect colour with alpha 0
    // means "unset" (transparent), so leave fg/bg untouched in that case rather
    // than forcing an opaque black — otherwise every span would get a solid
    // background block instead of the terminal's background showing through.
    let mut span_style = Style::default();
    let fg = style.foreground;
    if fg.a > 0 {
        span_style = span_style
            .fg(Color::Rgb(fg.r, fg.g, fg.b))
            .underline_color(Color::Rgb(fg.r, fg.g, fg.b));
    }
    let bg = style.background;
    if bg.a > 0 {
        span_style = span_style.bg(Color::Rgb(bg.r, bg.g, bg.b));
    }
    if style.font_style.contains(FontStyle::BOLD) {
        span_style = span_style.add_modifier(Modifier::BOLD);
    }
    if style.font_style.contains(FontStyle::ITALIC) {
        span_style = span_style.add_modifier(Modifier::ITALIC);
    }
    if style.font_style.contains(FontStyle::UNDERLINE) {
        span_style = span_style.add_modifier(Modifier::UNDERLINED);
    }
    Span::styled(text.to_string(), span_style)
}

use crate::ui::app::{App, AppState, LlmConfig, StateChange};
use crate::ui::clipboard::{ClipboardWriter, CopyOutcome};
use crate::ui::help;
use crate::ui::state::query_detail_view::{
    AnalysisStatus, AnalysisTab, DetailPane, QueryDetailView, RootCauseSummary, SummarySource,
    SummaryStatus,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use pg_plansight_core::analysis::{
    AnalysisContext, Severity, WorkloadImpactContext,
    engine::{AnalysisEngineBuilder, EngineResult},
};
use pg_plansight_core::{ProcessedQuery, UNKNOWN_DATABASE};
use pg_plansight_storage::{
    BundleWriteOptions, ExportFormat, InMemoryQueryStore, QueryFilter, QueryListItem, QueryPage,
    QueryStore, SortColumn, SortSpec, StoreMetadata,
};
use std::sync::Arc;

#[cfg(feature = "llm-summary")]
mod llm_runtime {
    use pg_plansight_ml_llm::{BpeTokenizer, LlmModel, decode_psla, decode_pslm};
    use std::path::Path;
    use std::sync::{Arc, OnceLock};

    pub struct LoadedLlm {
        pub model: LlmModel,
        pub tokenizer: BpeTokenizer,
        pub lora_notice: Option<String>,
    }

    static LOADED_MODEL: OnceLock<Result<Arc<LoadedLlm>, String>> = OnceLock::new();
    static LLM_POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();

    /// Run `f` inside a lazily-created bounded Rayon thread pool sized to `num_threads`.
    pub fn run_in_llm_pool<R: Send>(num_threads: usize, f: impl FnOnce() -> R + Send) -> R {
        let pool = LLM_POOL.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(num_threads.max(1))
                .thread_name(|idx| format!("plansight-llm-{idx}"))
                .build()
                .ok()
        });
        if let Some(pool) = pool {
            pool.install(f)
        } else {
            f()
        }
    }

    /// Returns whether the already-loaded base model currently has a LoRA adapter attached.
    pub fn loaded_model_has_lora() -> bool {
        LOADED_MODEL
            .get()
            .and_then(|res| res.as_ref().ok())
            .is_some_and(|loaded| loaded.model.has_lora())
    }

    /// Lazy-load the `.pslm` model (and optional `.psla` LoRA adapter) once on first use
    /// so TUI startup incurs 0 ms overhead.
    pub fn load_model_once(
        path: &Path,
        lora_path: Option<&Path>,
        explicit_lora: bool,
    ) -> Result<Arc<LoadedLlm>, String> {
        LOADED_MODEL
            .get_or_init(|| load_model_from_path(path, lora_path, explicit_lora))
            .clone()
    }

    pub fn load_model_from_path(
        path: &Path,
        lora_path: Option<&Path>,
        explicit_lora: bool,
    ) -> Result<Arc<LoadedLlm>, String> {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("Failed to read model {}: {e}", path.display()))?;
        let pslm = decode_pslm(&bytes)
            .map_err(|e| format!("Failed to decode .pslm {}: {e}", path.display()))?;
        let mut model = LlmModel::from_pslm(&pslm)
            .map_err(|e| format!("Failed to load LlmModel {}: {e}", path.display()))?;
        let lora_notice = attach_lora_if_present(&mut model, lora_path, explicit_lora);
        let tokenizer = BpeTokenizer::byte_level_default();
        Ok(Arc::new(LoadedLlm {
            model,
            tokenizer,
            lora_notice,
        }))
    }

    fn attach_lora_if_present(
        model: &mut LlmModel,
        lora_path: Option<&Path>,
        explicit_lora: bool,
    ) -> Option<String> {
        let path = lora_path?;
        if !path.is_file() {
            return if explicit_lora {
                Some(format!(
                    "Configured --lora-path not found ({}); running base model without LoRA.",
                    path.display()
                ))
            } else {
                None
            };
        }
        let label = if explicit_lora {
            "--lora-path"
        } else {
            "cached LoRA adapter"
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) => {
                return Some(format!(
                    "Failed to read {label} {} ({err}); running base model without LoRA.",
                    path.display()
                ));
            }
        };
        let adapter = match decode_psla(&bytes) {
            Ok(adapter) => adapter,
            Err(err) => {
                return Some(format!(
                    "Failed to decode {label} {} ({err}); running base model without LoRA.",
                    path.display()
                ));
            }
        };
        if let Err(err) = model.set_lora(Some(adapter)) {
            return Some(format!(
                "LoRA adapter {} incompatible with base model ({err}); running base model without LoRA.",
                path.display()
            ));
        }
        None
    }
}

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

/// Type alias for hotkey group: (title, color, vec of (key, description) tuples)
type HotkeyGroup<'a> = (&'a str, Color, Vec<(&'a str, &'a str)>);

/// Build a borrowed view of a cached [`Text`] so it can be handed to a
/// [`Paragraph`] without deep-cloning it. Each span borrows its string data
/// (`Cow::Borrowed`) from `text`, so no owned `String` is allocated on the
/// per-frame cache-hit path — only the lightweight line/span structure is
/// rebuilt. Styles and alignment are preserved, so the rendered output is
/// identical to cloning the `Text`.
fn borrow_text<'a>(text: &'a Text<'a>) -> Text<'a> {
    Text {
        lines: text
            .lines
            .iter()
            .map(|line| Line {
                spans: line
                    .spans
                    .iter()
                    .map(|span| Span::styled(span.content.as_ref(), span.style))
                    .collect(),
                style: line.style,
                alignment: line.alignment,
            })
            .collect(),
        style: text.style,
        alignment: text.alignment,
    }
}

/// Below this width, panes are stacked instead of placed side by side.
const SIDE_BY_SIDE_WIDTH: u16 = 120;
/// Below this height, the header has no border and takes one line.
const TALL_HEIGHT: u16 = 30;
/// The query text needs about this many columns to tell two queries apart, so
/// less important columns give way until it has them.
const MIN_QUERY_WIDTH: u16 = 30;

fn header_height(area: Rect) -> u16 {
    if area.height < TALL_HEIGHT { 1 } else { 3 }
}

/// One numeric column of the query table.
struct StatColumn {
    title: &'static str,
    width: u16,
    order: SortOrder,
    value: fn(&QueryListItem) -> String,
}

const STAT_COLUMNS: [StatColumn; 8] = [
    StatColumn {
        title: "Count",
        width: 7,
        order: SortOrder::Count,
        value: |item| item.count.to_string(),
    },
    StatColumn {
        title: "Mean",
        width: 9,
        order: SortOrder::Mean,
        value: |item| format!("{:.2}", item.mean_ms),
    },
    StatColumn {
        title: "Min",
        width: 9,
        order: SortOrder::Min,
        value: |item| format!("{:.2}", item.min_ms),
    },
    StatColumn {
        title: "Max",
        width: 9,
        order: SortOrder::Max,
        value: |item| format!("{:.2}", item.max_ms),
    },
    StatColumn {
        title: "StdDev",
        width: 9,
        order: SortOrder::StdDev,
        value: |item| format!("{:.2}", item.std_dev_ms),
    },
    StatColumn {
        title: "P99",
        width: 9,
        order: SortOrder::P99,
        value: |item| format!("{:.2}", item.p99_ms),
    },
    StatColumn {
        title: "Total",
        width: 11,
        order: SortOrder::TotalTime,
        value: |item| format!("{:.2}", item.total_ms),
    },
    StatColumn {
        title: "SLO",
        width: 7,
        order: SortOrder::SloBreaches,
        value: |item| item.slo_breaches.to_string(),
    },
];

/// Choose the numeric columns for a table that has `available` columns left
/// after the fixed ones. The sorted column always stays, so that the order of
/// the rows is visible.
fn visible_stat_columns(available: u16, sorted: SortOrder) -> Vec<&'static StatColumn> {
    let on_request = [SortOrder::P99, SortOrder::TotalTime, SortOrder::SloBreaches];
    let mut columns: Vec<_> = STAT_COLUMNS
        .iter()
        .filter(|c| c.order == sorted || !on_request.contains(&c.order))
        .collect();
    for dropped in [SortOrder::StdDev, SortOrder::Min, SortOrder::Max] {
        let used: u16 = columns.iter().map(|c| c.width + 1).sum();
        if available.saturating_sub(used) >= MIN_QUERY_WIDTH {
            break;
        }
        columns.retain(|c| c.order == sorted || c.order != dropped);
    }
    columns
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
    last_selected_query: Option<usize>,
    /// Transient feedback line ("Copied", "Export failed: ...") shown in the
    /// status bar; clipboard/export outcomes were previously discarded.
    /// The bool is `is_error`, driving the styling (green vs red).
    notification: Option<(String, bool, std::time::Instant)>,
    /// Cached compact plan rendering for the selected query, keyed by
    /// fingerprint: re-rendering the tree on every draw is wasted work.
    plan_render_cache: Option<(String, Text<'static>)>,
    clipboard: ClipboardWriter,

    // Shared rendering resources
    syntax_set: SyntaxSet,
    theme_set: ThemeSet,
    highlighted_sql_cache: HashMap<String, Text<'static>>,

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
    /// Helper function to create styled hotkey help text with bold titles and colored keys
    fn create_hotkey_line(groups: Vec<HotkeyGroup>) -> Line<'static> {
        let mut spans = Vec::new();

        for (group_idx, (title, color, hotkeys)) in groups.iter().enumerate() {
            // Add separator between groups
            if group_idx > 0 {
                spans.push(Span::styled(" | ", Style::default().fg(Color::DarkGray)));
            }

            // Add bold title
            spans.push(Span::styled(
                format!("{}: ", title),
                Style::default().add_modifier(Modifier::BOLD),
            ));

            // Add hotkeys with colored keys and normal descriptions
            for (key_idx, (key, description)) in hotkeys.iter().enumerate() {
                if key_idx > 0 {
                    spans.push(Span::raw(" "));
                }

                // Colored key
                spans.push(Span::styled(
                    (*key).to_string(),
                    Style::default().fg(*color),
                ));

                // Normal description in parentheses
                if !description.is_empty() {
                    spans.push(Span::styled(
                        format!("({})", description),
                        Style::default().fg(Color::Gray),
                    ));
                }
            }
        }

        Line::from(spans)
    }

    /// The hotkey groups that fit into `width`, in order. A group that does not
    /// fit is left out completely, because a cut-off hint is not readable; the
    /// help screen lists every key.
    fn fit_hotkeys(groups: Vec<HotkeyGroup<'_>>, width: u16) -> Line<'static> {
        let mut fitting: Vec<HotkeyGroup> = Vec::new();
        for group in groups {
            fitting.push(group);
            if Self::create_hotkey_line(fitting.clone()).width() > width as usize {
                fitting.pop();
            }
        }
        Self::create_hotkey_line(fitting)
    }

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
            last_selected_query: None,
            notification: None,
            plan_render_cache: None,
            clipboard: ClipboardWriter::default(),
            help_scroll: None,
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme_set: ThemeSet::load_defaults(),
            highlighted_sql_cache: HashMap::new(),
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

    /// Create a new ResultsState from imported processed queries
    #[allow(dead_code)]
    pub fn from_imported_data(
        processed_queries: HashMap<String, ProcessedQuery>,
        date_range_start: Option<DateTime<Utc>>,
        date_range_end: Option<DateTime<Utc>>,
    ) -> Self {
        Self::from_imported_data_with_llm_config(
            processed_queries,
            date_range_start,
            date_range_end,
            LlmConfig::default(),
        )
    }

    /// Create a new ResultsState from imported processed queries with an explicit LLM config.
    pub fn from_imported_data_with_llm_config(
        processed_queries: HashMap<String, ProcessedQuery>,
        date_range_start: Option<DateTime<Utc>>,
        date_range_end: Option<DateTime<Utc>>,
        llm_config: LlmConfig,
    ) -> Self {
        Self::new_with_processed_queries_and_llm_config(
            processed_queries,
            date_range_start,
            date_range_end,
            llm_config,
        )
    }

    #[allow(dead_code)]
    pub fn new_with_processed_queries(
        processed_queries: HashMap<String, ProcessedQuery>,
        date_range_start: Option<DateTime<Utc>>,
        date_range_end: Option<DateTime<Utc>>,
    ) -> Self {
        Self::new_with_processed_queries_and_llm_config(
            processed_queries,
            date_range_start,
            date_range_end,
            LlmConfig::default(),
        )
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

    fn render_results_screen(&mut self, f: &mut Frame, area: Rect) {
        // Create vertical layout: header + optional search bar + main content + status
        let show_search = self.search_mode || !self.search_input.is_empty();
        let main_chunks = if show_search {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(header_height(area)),
                    Constraint::Length(3),
                    Constraint::Min(0),
                    Constraint::Length(3),
                ])
                .split(area)
        } else {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(header_height(area)),
                    Constraint::Min(0),
                    Constraint::Length(3),
                ])
                .split(area)
        };

        // Date range + filter summary header
        self.render_date_range_header(f, main_chunks[0]);

        let (content_area, status_area) = if show_search {
            self.render_search_bar(f, main_chunks[1]);
            (main_chunks[2], main_chunks[3])
        } else {
            (main_chunks[1], main_chunks[2])
        };

        if self.store_meta.total_queries == 0 {
            self.render_empty_state(f, content_area);
            self.render_list_status(f, status_area);
            return;
        }

        // Table beside the details, or above them on a narrow terminal.
        let direction = if area.width < SIDE_BY_SIDE_WIDTH {
            Direction::Vertical
        } else {
            Direction::Horizontal
        };
        let content_chunks = Layout::default()
            .direction(direction)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(content_area);

        self.render_queries_table(f, content_chunks[0]);
        self.render_query_details(f, content_chunks[1]);

        self.render_list_status(f, status_area);
    }

    /// Shown in place of the table and details when there is no query at all.
    fn render_empty_state(&self, f: &mut Frame, area: Rect) {
        let mut lines = vec![Line::from(Span::styled(
            "No queries to show.",
            Style::default().add_modifier(Modifier::BOLD),
        ))];
        let general = "Plansight reads auto_explain plans. Usual causes of an empty result: the \
                       log file is not readable for this user, auto_explain is not enabled, or \
                       --log-line-prefix does not match the server's log_line_prefix.";
        let notices = self.notices.iter().map(String::as_str);
        for text in notices.chain(self.notices.is_empty().then_some(general)) {
            lines.push(Line::from(""));
            lines.push(Line::from(text.to_string()));
        }
        let widget = Paragraph::new(lines)
            .wrap(ratatui::widgets::Wrap { trim: true })
            .block(Block::default().borders(Borders::ALL).title("No Results"));
        f.render_widget(widget, area);
    }

    fn render_list_status(&self, f: &mut Frame, status_area: Rect) {
        let status_line = Self::fit_hotkeys(
            vec![
                (
                    "Keys",
                    Color::Yellow,
                    vec![("?", "help"), ("q", "quit"), ("Enter", "open")],
                ),
                (
                    "Filter",
                    Color::LightBlue,
                    vec![("/", "search"), ("r", "reset")],
                ),
                (
                    "Sort",
                    Color::Cyan,
                    vec![("c", "count"), ("m", "mean"), ("p", "p99"), ("t", "total")],
                ),
                (
                    "Copy",
                    Color::Green,
                    vec![("Ctrl+S", "SQL"), ("Ctrl+E", "plan"), ("w", "save")],
                ),
                ("Export", Color::Green, vec![("Ctrl+X", "all")]),
            ],
            status_area.width.saturating_sub(2),
        );

        let status = if let Some((message, is_error)) = self.active_notification() {
            Paragraph::new(Line::from(Span::styled(
                message.to_string(),
                Style::default()
                    .fg(if is_error { Color::Red } else { Color::Green })
                    .add_modifier(Modifier::BOLD),
            )))
            .block(Block::default().borders(Borders::ALL).title("Status"))
        } else {
            Paragraph::new(vec![status_line])
                .block(Block::default().borders(Borders::ALL).title("Controls"))
        };
        f.render_widget(status, status_area);
    }

    fn render_search_bar(&self, f: &mut Frame, area: Rect) {
        let title = if self.search_mode {
            "Search: words db: table: idx: node: sev: mean> p99> (Enter=apply Esc=clear)"
        } else {
            "Active Filter (/ to edit, r to reset)"
        };
        let border_style = if self.search_mode {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Cyan)
        };
        let display = if self.search_mode {
            format!("/ {}_", self.search_input)
        } else {
            format!("/ {}", self.search_input)
        };
        let widget = Paragraph::new(Line::from(Span::styled(
            display,
            Style::default().fg(Color::White),
        )))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(border_style),
        );
        f.render_widget(widget, area);
    }

    fn render_date_range_header(&self, f: &mut Frame, area: Rect) {
        let mut header_text = match (self.date_range_start, self.date_range_end) {
            (Some(start), Some(end)) => {
                if start.date_naive() == end.date_naive() {
                    format!("Log Date: {}", start.format("%Y-%m-%d"))
                } else {
                    format!(
                        "Log Date Range: {} to {}",
                        start.format("%Y-%m-%d"),
                        end.format("%Y-%m-%d")
                    )
                }
            }
            _ => "No date range available".to_string(),
        };

        if let Some((w_start, w_end)) = self.active_filter.time_window {
            header_text.push_str(&format!(
                "  |  Window: {} - {}",
                w_start.format("%H:%M"),
                w_end.format("%H:%M UTC")
            ));
        }

        if !self.active_filter.is_empty() {
            header_text.push_str(&format!(
                "  |  Showing {} / {} queries",
                self.current_page.total_matches, self.store_meta.total_queries
            ));
        }

        if self.store_meta.is_diff_mode {
            header_text.push_str("  |  DIFF MODE");
        }

        let mut spans = vec![Span::styled(
            header_text,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )];
        if !self.notices.is_empty() {
            let count = self.notices.len();
            let noun = if count == 1 { "warning" } else { "warnings" };
            spans.push(Span::styled(
                format!("  |  {count} {noun} (?)"),
                Style::default().fg(Color::Yellow),
            ));
        }
        Self::render_header_line(f, area, Line::from(spans));
    }

    fn render_header_line(f: &mut Frame, area: Rect, line: Line) {
        let mut header = Paragraph::new(line).alignment(ratatui::layout::Alignment::Center);
        if area.height >= 3 {
            header = header.block(Block::default().borders(Borders::ALL));
        }
        f.render_widget(header, area);
    }

    fn render_queries_table(&mut self, f: &mut Frame, area: Rect) {
        self.ensure_selection_in_window();
        let local_selected = self
            .selected_query_index
            .checked_sub(self.window_offset)
            .filter(|&i| i < self.current_page.items.len());
        self.query_table_state.select(local_selected);

        let database_width = self.database_column_width();
        let is_diff = self.store_meta.is_diff_mode;

        let fixed_width = database_width.map_or(0, |w| w + 1) + if is_diff { 11 } else { 0 };
        let columns = visible_stat_columns(
            area.width.saturating_sub(2 + fixed_width),
            self.sort_state.order,
        );

        // Materialize Row structs ONLY for the current page (bounded memory & frame time).
        let rows: Vec<Row> = self
            .current_page
            .items
            .iter()
            .enumerate()
            .map(|(local_idx, item)| {
                let style = if Some(local_idx) == local_selected {
                    Style::default().bg(Color::Blue).fg(Color::White)
                } else {
                    Style::default()
                };

                let mut cells: Vec<Cell> = columns
                    .iter()
                    .map(|column| Cell::from((column.value)(item)))
                    .collect();
                if is_diff {
                    let delta_str = match item.diff_delta_mean_pct {
                        Some(pct) => {
                            let mark = if item.plan_changed { "!" } else { "" };
                            format!("{pct:+.1}%{mark}")
                        }
                        None => "NEW".to_string(),
                    };
                    cells.push(Cell::from(delta_str));
                }
                if database_width.is_some() {
                    cells.push(Cell::from(
                        item.database.as_deref().unwrap_or(UNKNOWN_DATABASE),
                    ));
                }
                cells.push(Cell::from(item.normalized_preview.as_str()));
                Row::new(cells).style(style)
            })
            .collect();

        let mut widths: Vec<Constraint> = columns
            .iter()
            .map(|column| Constraint::Length(column.width))
            .collect();
        let mut header_cells: Vec<Cell> = columns
            .iter()
            .map(|column| {
                Cell::from(self.get_header_text(column.title, &column.order))
                    .style(self.get_header_style(&column.order))
            })
            .collect();
        let bold = Style::default().add_modifier(Modifier::BOLD);
        if is_diff {
            widths.push(Constraint::Length(10));
            header_cells.push(
                Cell::from(self.get_header_text("Δ Mean", &SortOrder::RegressionDelta))
                    .style(self.get_header_style(&SortOrder::RegressionDelta)),
            );
        }
        if let Some(width) = database_width {
            widths.push(Constraint::Length(width));
            header_cells.push(Cell::from("Database").style(bold));
        }
        widths.push(Constraint::Fill(1)); // Query column (takes remaining space)
        header_cells.push(Cell::from("Query").style(bold));

        let table = Table::new(rows, widths)
            .header(Row::new(header_cells))
            .block(if matches!(self.focused_pane, FocusedPane::QueryList) {
                Block::default()
                    .borders(Borders::ALL)
                    .title("Query Statistics")
                    .border_style(
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    )
                    .title_style(
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    )
            } else {
                Block::default()
                    .borders(Borders::ALL)
                    .title("Query Statistics")
                    .border_style(Style::default().fg(Color::Gray))
            })
            .column_spacing(1);

        f.render_stateful_widget(table, area, &mut self.query_table_state);
    }

    fn render_query_details(&mut self, f: &mut Frame, area: Rect) {
        // Check if we need to update highlighting cache
        if self.last_selected_query != Some(self.selected_query_index) {
            self.last_selected_query = Some(self.selected_query_index);
        }

        if let Some(selected_fingerprint) = self.selected_group_key()
            && let Some(selected_processed_query) = self.hydrate_query(&selected_fingerprint)
        {
            use crate::plan_renderer::PlanRenderer;
            let formatted_query = selected_processed_query
                .representative_plan
                .formatted_query
                .clone();
            let stats = &selected_processed_query.statistics;
            let (count, min_ms, mean_ms, max_ms, std_dev_ms) = (
                stats.count,
                stats.min_duration_ms,
                stats.mean_duration_ms,
                stats.max_duration_ms,
                stats.std_dev_ms,
            );
            let (min_timestamp, max_timestamp) = (stats.min_timestamp, stats.max_timestamp);
            if self
                .plan_render_cache
                .as_ref()
                .is_none_or(|(cached_for, _)| cached_for != &selected_fingerprint)
            {
                let renderer = PlanRenderer::new();
                let rendered = renderer
                    .render_plan_compact(selected_processed_query.representative_plan.parsed());
                self.plan_render_cache = Some((selected_fingerprint.clone(), rendered));
            }

            // A narrow terminal has room for one pane at full width: the plan
            // when it has the focus, otherwise the query text.
            let narrow = area.width < SIDE_BY_SIDE_WIDTH / 2 || area.height < 16;
            let plan_focused = matches!(self.focused_pane, FocusedPane::ExecutionPlan);
            let (query_fill, plan_fill) = match (narrow, plan_focused) {
                (true, true) => (Constraint::Length(0), Constraint::Fill(1)),
                (true, false) => (Constraint::Fill(1), Constraint::Length(0)),
                (false, _) => (Constraint::Fill(1), Constraint::Fill(1)),
            };
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    // Statistics (stddev + first/last seen)
                    Constraint::Length(if narrow { 1 } else { 7 }),
                    query_fill,
                    plan_fill,
                ])
                .split(area);

            // Statistics for this query (moved to top)
            let stats_lines = vec![
                Line::from(format!("Executions: {}", count)),
                Line::from(format!(
                    "Min/Mean/Max: {:.2}/{:.2}/{:.2} ms",
                    min_ms, mean_ms, max_ms
                )),
                Line::from(format!("Std Dev: {:.2} ms", std_dev_ms)),
                Line::from(format!(
                    "First seen: {}",
                    min_timestamp.format("%Y-%m-%d %H:%M:%S UTC")
                )),
                Line::from(format!(
                    "Last seen:  {}",
                    max_timestamp.format("%Y-%m-%d %H:%M:%S UTC")
                )),
            ];

            let stats_widget = Paragraph::new(stats_lines).block(
                if matches!(self.focused_pane, FocusedPane::QueryDetails) {
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Statistics")
                        .border_style(
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        )
                } else {
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Statistics")
                        .border_style(Style::default().fg(Color::Gray))
                },
            );
            if narrow {
                let summary = format!(
                    " Runs: {count}, min/mean/max {min_ms:.2}/{mean_ms:.2}/{max_ms:.2} ms, \
                     std dev {std_dev_ms:.2} ms"
                );
                f.render_widget(Paragraph::new(summary), chunks[0]);
            } else {
                f.render_widget(stats_widget, chunks[0]);
            }

            let (query_title, plan_title) = if narrow {
                (
                    "Query Text (Tab: next pane)",
                    "Execution Plan, Slowest (Tab: next pane)",
                )
            } else {
                ("Query Text", "Execution Plan (Slowest)")
            };

            // Query text (formatted and highlighted)
            let highlighted_text = self.highlight_sql(&formatted_query);
            let query_text = Paragraph::new(highlighted_text)
                .block(if matches!(self.focused_pane, FocusedPane::QueryDetails) {
                    Block::default()
                        .borders(Borders::ALL)
                        .title(query_title)
                        .border_style(
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        )
                        .title_style(
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        )
                } else {
                    Block::default()
                        .borders(Borders::ALL)
                        .title(query_title)
                        .border_style(Style::default().fg(Color::Gray))
                })
                .style(Style::default().bg(self.get_syntax_background_color()))
                .wrap(ratatui::widgets::Wrap { trim: false })
                .scroll((self.query_scroll, 0));
            f.render_widget(query_text, chunks[1]);

            // Plan details (show the plan from the slowest execution).
            // Build the paragraph from a borrowed view of the cached plan text
            // rather than deep-cloning the entire `Text` every frame. This must
            // happen after the `&mut self` `highlight_sql` call above so the
            // immutable borrow of `plan_render_cache` does not conflict.
            let cached_plan_text = &self
                .plan_render_cache
                .as_ref()
                .expect("plan render cache populated above")
                .1;
            let plan_paragraph = Paragraph::new(borrow_text(cached_plan_text))
                .block(if matches!(self.focused_pane, FocusedPane::ExecutionPlan) {
                    Block::default()
                        .borders(Borders::ALL)
                        .title(plan_title)
                        .border_style(
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        )
                        .title_style(
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        )
                } else {
                    Block::default()
                        .borders(Borders::ALL)
                        .title(plan_title)
                        .border_style(Style::default().fg(Color::Gray))
                })
                .style(Style::default().bg(self.get_syntax_background_color()))
                .scroll((self.plan_scroll, self.plan_horizontal_scroll));
            f.render_widget(plan_paragraph, chunks[2]);
        } else {
            let no_selection = Paragraph::new("No query selected").block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Query Details"),
            );
            f.render_widget(no_selection, area);
        }
    }

    /// Width of the database column, or `None` when no query carries a
    /// database (the log_line_prefix has no `%d`), so the column would only
    /// ever say "unknown".
    fn database_column_width(&self) -> Option<u16> {
        self.cached_database_width
    }

    fn get_unique_query_count(&self) -> usize {
        self.current_page.total_matches
    }

    fn highlight_sql(&mut self, sql: &str) -> Text<'static> {
        // Check cache first
        if let Some(cached) = self.highlighted_sql_cache.get(sql) {
            return cached.clone();
        }
        let syntax = self
            .syntax_set
            .find_syntax_by_extension("sql")
            .unwrap_or_else(|| self.syntax_set.find_syntax_plain_text());

        let theme = &self.theme_set.themes["base16-ocean.dark"];

        let mut lines = Vec::new();

        for line in sql.lines() {
            // Preserve empty lines
            if line.trim().is_empty() {
                lines.push(Line::from(""));
                continue;
            }

            // Create a fresh highlighter for each line to prevent comment state from persisting
            let mut highlighter = HighlightLines::new(syntax, theme);
            match highlighter.highlight_line(line, &self.syntax_set) {
                Ok(highlighted_line) => {
                    let spans: Vec<Span<'static>> = highlighted_line
                        .iter()
                        .map(|segment| syntect_segment_to_span(&segment.0, segment.1))
                        .collect();
                    lines.push(Line::from(spans));
                }
                Err(_) => {
                    // Fallback: preserve the original line including whitespace
                    lines.push(Line::from(line.to_string()));
                }
            }
        }

        let text = Text::from(lines);

        // Cache the result with limited cache size
        if self.highlighted_sql_cache.len() < 100 {
            self.highlighted_sql_cache
                .insert(sql.to_string(), text.clone());
        }

        text
    }

    fn get_header_text(&self, base_text: &str, column_order: &SortOrder) -> String {
        if self.sort_state.order == *column_order {
            let arrow = if self.sort_state.ascending {
                "↑"
            } else {
                "↓"
            };
            format!("{base_text} {arrow}")
        } else {
            base_text.to_string()
        }
    }

    fn get_header_style(&self, column_order: &SortOrder) -> Style {
        if self.sort_state.order == *column_order {
            Style::default().add_modifier(Modifier::BOLD).fg(Color::Red)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        }
    }

    fn get_syntax_background_color(&self) -> Color {
        // Get the background color from the syntax highlighting theme
        let theme = &self.theme_set.themes["base16-ocean.dark"];

        // Convert syntect Color to ratatui Color
        if let Some(bg_color) = theme.settings.background {
            Color::Rgb(bg_color.r, bg_color.g, bg_color.b)
        } else {
            // Fallback to a dark background if theme doesn't specify one
            Color::Rgb(46, 52, 64)
        }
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

    fn process_list_key(&mut self, key_event: KeyEvent) -> StateChange {
        // When typing in the `/` search bar, capture plain text keys directly.
        if self.search_mode {
            match key_event.code {
                KeyCode::Enter => {
                    self.search_mode = false;
                    self.apply_search_input();
                }
                KeyCode::Esc => {
                    self.search_mode = false;
                    self.search_input.clear();
                    self.apply_search_input();
                }
                KeyCode::Backspace => {
                    self.search_input.pop();
                    self.apply_search_input();
                }
                KeyCode::Char(c)
                    if !key_event
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.search_input.push(c);
                    self.apply_search_input();
                }
                _ => {}
            }
            return StateChange::Keep;
        }

        // Handle Ctrl+S, Ctrl+E, and Ctrl+X for clipboard / export operations
        if key_event.modifiers.contains(KeyModifiers::CONTROL) {
            match key_event.code {
                KeyCode::Char('s') => {
                    if let Some(sql) = self.get_current_sql() {
                        self.copy_with_feedback(sql, "SQL");
                    }
                    return StateChange::Keep;
                }
                KeyCode::Char('e') => {
                    if let Some(plan) = self.get_current_execution_plan() {
                        self.copy_with_feedback(plan, "Execution plan");
                    }
                    return StateChange::Keep;
                }
                KeyCode::Char('x') => {
                    match self.export_analysis() {
                        Ok(filename) => self.notify(format!("Exported Parquet bundle: {filename}")),
                        Err(e) => self.notify_error(e),
                    }
                    return StateChange::Keep;
                }
                _ => {}
            }
        }

        match key_event.code {
            KeyCode::Char('q') => StateChange::Exit,
            KeyCode::Char('?') => {
                self.help_scroll = Some(0);
                StateChange::Keep
            }
            KeyCode::Char('w') => {
                if let Some(key) = self.selected_group_key() {
                    self.save_query(&key);
                }
                StateChange::Keep
            }
            KeyCode::Char('/') => {
                self.search_mode = true;
                StateChange::Keep
            }
            KeyCode::Char('r') => {
                self.search_input.clear();
                self.active_filter = QueryFilter::default();
                self.detail_cache.clear();
                self.selected_query_index = 0;
                self.window_offset = 0;
                self.refresh_page();
                self.notify("Filters reset");
                StateChange::Keep
            }
            KeyCode::Char('[') => {
                self.shift_time_window(false);
                StateChange::Keep
            }
            KeyCode::Char(']') => {
                self.shift_time_window(true);
                StateChange::Keep
            }
            KeyCode::Enter => {
                // Switch to detail view
                self.switch_to_detail_view();
                StateChange::Keep
            }
            KeyCode::Tab => {
                self.focused_pane = match self.focused_pane {
                    FocusedPane::QueryList => FocusedPane::QueryDetails,
                    FocusedPane::QueryDetails => FocusedPane::ExecutionPlan,
                    FocusedPane::ExecutionPlan => FocusedPane::QueryList,
                };
                StateChange::Keep
            }
            KeyCode::Char('c') => {
                self.toggle_sort(SortOrder::Count);
                StateChange::Keep
            }
            KeyCode::Char('p') => {
                self.toggle_sort(SortOrder::P99);
                StateChange::Keep
            }
            KeyCode::Char('t') => {
                self.toggle_sort(SortOrder::TotalTime);
                StateChange::Keep
            }
            KeyCode::Char('b') => {
                self.toggle_sort(SortOrder::SloBreaches);
                StateChange::Keep
            }
            KeyCode::Char('d') if self.store_meta.is_diff_mode => {
                self.toggle_sort(SortOrder::RegressionDelta);
                StateChange::Keep
            }
            KeyCode::Char('m') => {
                self.toggle_sort(SortOrder::Mean);
                StateChange::Keep
            }
            KeyCode::Char('n') => {
                self.toggle_sort(SortOrder::Min);
                StateChange::Keep
            }
            KeyCode::Char('x') => {
                self.toggle_sort(SortOrder::Max);
                StateChange::Keep
            }
            KeyCode::Char('s') => {
                self.toggle_sort(SortOrder::StdDev);
                StateChange::Keep
            }
            KeyCode::Up => {
                match self.focused_pane {
                    FocusedPane::QueryList => {
                        if self.selected_query_index > 0 {
                            self.selected_query_index -= 1;
                            self.ensure_selection_in_window();
                            self.query_scroll = 0;
                            self.plan_scroll = 0;
                            self.plan_horizontal_scroll = 0;
                        }
                    }
                    FocusedPane::QueryDetails => {
                        if self.query_scroll > 0 {
                            self.query_scroll -= 1;
                        }
                    }
                    FocusedPane::ExecutionPlan => {
                        if self.plan_scroll > 0 {
                            self.plan_scroll -= 1;
                        }
                    }
                }
                StateChange::Keep
            }
            KeyCode::Down => {
                match self.focused_pane {
                    FocusedPane::QueryList => {
                        let max_index = self.get_unique_query_count().saturating_sub(1);
                        if self.selected_query_index < max_index {
                            self.selected_query_index += 1;
                            self.ensure_selection_in_window();
                            self.query_scroll = 0;
                            self.plan_scroll = 0;
                            self.plan_horizontal_scroll = 0;
                        }
                    }
                    FocusedPane::QueryDetails => {
                        self.query_scroll += 1;
                    }
                    FocusedPane::ExecutionPlan => {
                        self.plan_scroll += 1;
                    }
                }
                StateChange::Keep
            }
            KeyCode::PageUp => {
                match self.focused_pane {
                    FocusedPane::QueryList => {
                        self.selected_query_index = self.selected_query_index.saturating_sub(20);
                        self.ensure_selection_in_window();
                        self.query_scroll = 0;
                        self.plan_scroll = 0;
                        self.plan_horizontal_scroll = 0;
                    }
                    FocusedPane::QueryDetails => {
                        self.query_scroll = self.query_scroll.saturating_sub(5);
                    }
                    FocusedPane::ExecutionPlan => {
                        self.plan_scroll = self.plan_scroll.saturating_sub(5);
                    }
                }
                StateChange::Keep
            }
            KeyCode::PageDown => {
                match self.focused_pane {
                    FocusedPane::QueryList => {
                        let max_index = self.get_unique_query_count().saturating_sub(1);
                        self.selected_query_index = (self.selected_query_index + 20).min(max_index);
                        self.ensure_selection_in_window();
                        self.query_scroll = 0;
                        self.plan_scroll = 0;
                        self.plan_horizontal_scroll = 0;
                    }
                    FocusedPane::QueryDetails => {
                        self.query_scroll += 5;
                    }
                    FocusedPane::ExecutionPlan => {
                        self.plan_scroll += 5;
                    }
                }
                StateChange::Keep
            }
            KeyCode::Left => {
                if matches!(self.focused_pane, FocusedPane::ExecutionPlan) {
                    self.plan_horizontal_scroll = self.plan_horizontal_scroll.saturating_sub(1);
                }
                StateChange::Keep
            }
            KeyCode::Right => {
                if matches!(self.focused_pane, FocusedPane::ExecutionPlan) {
                    self.plan_horizontal_scroll += 1;
                }
                StateChange::Keep
            }
            // Handle null key (used for continuous updates)
            KeyCode::Null => StateChange::Keep,
            _ => StateChange::Keep,
        }
    }

    fn highlight_sql_static(
        sql: &str,
        highlighted_sql_cache: &mut HashMap<String, Text<'static>>,
        syntax_set: &SyntaxSet,
        theme_set: &ThemeSet,
    ) -> Text<'static> {
        // Check cache first
        if let Some(cached) = highlighted_sql_cache.get(sql) {
            return cached.clone();
        }

        let syntax = syntax_set
            .find_syntax_by_extension("sql")
            .unwrap_or_else(|| syntax_set.find_syntax_plain_text());

        let theme = &theme_set.themes["base16-ocean.dark"];

        let mut lines = Vec::new();
        for line in sql.lines() {
            if line.trim().is_empty() {
                lines.push(Line::from(""));
                continue;
            }

            let mut highlighter = HighlightLines::new(syntax, theme);
            match highlighter.highlight_line(line, syntax_set) {
                Ok(highlighted_line) => {
                    let spans: Vec<Span<'static>> = highlighted_line
                        .iter()
                        .map(|segment| syntect_segment_to_span(&segment.0, segment.1))
                        .collect();
                    lines.push(Line::from(spans));
                }
                Err(_) => {
                    lines.push(Line::from(line.to_string()));
                }
            }
        }

        let text = Text::from(lines);

        // Cache the result
        if highlighted_sql_cache.len() < 100 {
            highlighted_sql_cache.insert(sql.to_string(), text.clone());
        }

        text
    }

    #[allow(clippy::too_many_arguments)]
    fn render_detail_view_static(
        f: &mut Frame,
        area: Rect,
        query_fingerprint: &str,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
        highlighted_sql_cache: &mut HashMap<String, Text<'static>>,
        syntax_set: &SyntaxSet,
        theme_set: &ThemeSet,
        total_db_time_ms: f64,
        llm_config: &LlmConfig,
        summary_cache: &mut HashMap<String, RootCauseSummary>,
        notification: Option<(&str, bool)>,
    ) {
        // Update analysis and root-cause summary state
        Self::update_analysis_static(
            detail_view,
            query_fingerprint,
            query,
            total_db_time_ms,
            llm_config,
            summary_cache,
        );

        // Main layout: header + content + status
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(header_height(area)),
                Constraint::Min(0),
                Constraint::Length(3), // Status bar
            ])
            .split(area);
        let content = main_chunks[1];

        Self::render_date_range_header_static(f, main_chunks[0], query);

        if area.width < SIDE_BY_SIDE_WIDTH {
            // Full-width panes: the plan (or the query text when it has the
            // focus) above the analysis. The focused pane gets more lines.
            let focus = detail_view.focused_pane;
            let (upper, lower) = if focus == DetailPane::Analysis {
                (2, 3)
            } else {
                (2, 1)
            };
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Fill(upper),
                    Constraint::Length(1),
                    Constraint::Fill(lower),
                ])
                .split(content);
            if focus == DetailPane::Query {
                Self::render_query_text_static(
                    f,
                    chunks[0],
                    query,
                    detail_view,
                    highlighted_sql_cache,
                    syntax_set,
                    theme_set,
                );
            } else {
                Self::render_ascii_plan_graph_static(f, chunks[0], query, detail_view);
            }
            Self::render_analysis_tabs_static(f, chunks[1], detail_view);
            Self::render_selected_analysis_static(f, chunks[2], query, detail_view);
        } else {
            let content_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(content);

            // Left column: query (top) and statistics (bottom)
            Self::render_left_column_static(
                f,
                content_chunks[0],
                query,
                detail_view,
                highlighted_sql_cache,
                syntax_set,
                theme_set,
            );

            // Right column: plan (top) and histogram (bottom)
            Self::render_right_column_static(f, content_chunks[1], query, detail_view);
        }

        // Status bar
        Self::render_status_bar_static(f, main_chunks[2], notification);
    }

    /// Title of a detail pane, marked when the arrow keys scroll it.
    fn pane_title(name: &str, pane: DetailPane, detail_view: &QueryDetailView) -> String {
        if detail_view.focused_pane == pane {
            format!("{name} [focus]")
        } else {
            name.to_string()
        }
    }

    fn build_workload_context(
        query: &ProcessedQuery,
        total_db_time_ms: f64,
    ) -> WorkloadImpactContext {
        let query_total = query.statistics.total_duration_ms;
        let total_time_share =
            if total_db_time_ms.is_finite() && total_db_time_ms > 0.0 && query_total.is_finite() {
                (query_total / total_db_time_ms).clamp(0.0, 1.0)
            } else {
                0.0
            };
        WorkloadImpactContext {
            execution_count: query.statistics.count as u64,
            mean_duration_ms: query.statistics.mean_duration_ms,
            p95_duration_ms: query.statistics.percentiles.p95,
            total_time_share,
        }
    }

    fn update_analysis_static(
        detail_view: &mut QueryDetailView,
        query_fingerprint: &str,
        query: &ProcessedQuery,
        total_db_time_ms: f64,
        llm_config: &LlmConfig,
        summary_cache: &mut HashMap<String, RootCauseSummary>,
    ) {
        // Check if we need to start analysis
        if let AnalysisStatus::Delayed(start_time) = detail_view.analysis_status
            && start_time.elapsed().as_millis() >= 200
        {
            Self::start_analysis_static(detail_view, query, total_db_time_ms);
        }

        // Check for analysis completion
        if let Some(receiver) = &mut detail_view.analysis_receiver {
            match receiver.try_recv() {
                Ok(Ok(result)) => {
                    detail_view.analysis_result = Some(result);
                    detail_view.analysis_status = AnalysisStatus::Completed;
                    detail_view.analysis_receiver = None;
                }
                Ok(Err(error)) => {
                    detail_view.analysis_status = AnalysisStatus::Failed(error);
                    detail_view.analysis_receiver = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    detail_view.analysis_status =
                        AnalysisStatus::Failed("Analysis task terminated unexpectedly".to_string());
                    detail_view.analysis_receiver = None;
                }
            }
        }

        // Once plan analysis is available, trigger Root-Cause Summary generation if not started.
        if detail_view.summary_status == SummaryStatus::NotStarted {
            let analysis_ref = detail_view
                .analysis_result
                .as_ref()
                .or(query.plan_analysis.as_ref());
            if let Some(plan_analysis) = analysis_ref.cloned() {
                Self::start_summary_static(
                    detail_view,
                    query_fingerprint,
                    query,
                    &plan_analysis,
                    llm_config,
                    summary_cache,
                );
            }
        }

        // Poll in-flight summary generation
        if let Some(receiver) = &mut detail_view.summary_receiver {
            match receiver.try_recv() {
                Ok(Ok(summary)) => {
                    summary_cache.insert(query_fingerprint.to_string(), summary.clone());
                    detail_view.summary_status = SummaryStatus::Completed(summary);
                    detail_view.summary_receiver = None;
                    detail_view.summary_cancel = None;
                }
                Ok(Err(error)) => {
                    detail_view.summary_status = SummaryStatus::Failed(error);
                    detail_view.summary_receiver = None;
                    detail_view.summary_cancel = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    if matches!(detail_view.summary_status, SummaryStatus::Generating) {
                        detail_view.summary_status =
                            SummaryStatus::Failed("Summary generation cancelled".to_string());
                    }
                    detail_view.summary_receiver = None;
                    detail_view.summary_cancel = None;
                }
            }
        }
    }

    fn start_analysis_static(
        detail_view: &mut QueryDetailView,
        query: &ProcessedQuery,
        total_db_time_ms: f64,
    ) {
        // Reuse precomputed plan analysis from post-processing when available.
        if let Some(existing) = &query.plan_analysis {
            detail_view.analysis_result = Some(existing.clone());
            detail_view.analysis_status = AnalysisStatus::Completed;
            return;
        }

        let parsed_plan = query.representative_plan.parsed.clone();
        let duration_ms = query.representative_plan.duration_ms;
        let workload_ctx = Self::build_workload_context(query, total_db_time_ms);

        let run_engine = move || {
            let engine = AnalysisEngineBuilder::new()
                .with_default_analyzers()
                .build();
            let context = AnalysisContext::new()
                .with_query_duration(duration_ms)
                .with_workload_context(workload_ctx);
            engine.analyze(&parsed_plan, &context)
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            detail_view.analysis_receiver = Some(rx);
            detail_view.analysis_status = AnalysisStatus::Running;
            handle.spawn_blocking(move || {
                let result = run_engine();
                let _ = tx.send(Ok(result));
            });
        } else {
            // Synchronous fallback for non-tokio unit tests.
            detail_view.analysis_result = Some(run_engine());
            detail_view.analysis_status = AnalysisStatus::Completed;
        }
    }

    #[cfg(feature = "llm-summary")]
    fn start_summary_static(
        detail_view: &mut QueryDetailView,
        query_fingerprint: &str,
        query: &ProcessedQuery,
        plan_analysis: &EngineResult,
        llm_config: &LlmConfig,
        summary_cache: &mut HashMap<String, RootCauseSummary>,
    ) {
        if let Some(cached) = summary_cache.get(query_fingerprint) {
            detail_view.summary_status = SummaryStatus::Completed(cached.clone());
            return;
        }

        let maybe_model_path = llm_config
            .resolve_model_path()
            .filter(|path| path.is_file());

        let fallback_notice = if !llm_config.no_llm {
            if let Some(missing_model) = llm_config
                .model_path
                .as_ref()
                .filter(|path| !path.is_file())
            {
                Some(format!(
                    "Configured --model-path not found ({}); falling back to causal template.",
                    missing_model.display()
                ))
            } else if maybe_model_path.is_none() {
                llm_config.lora_path.as_ref().map(|lora_path| {
                    format!(
                        "Configured --lora-path ({}) requires a base .pslm model (via --model-path or default cache path); falling back to [Causal Template].",
                        lora_path.display()
                    )
                })
            } else {
                None
            }
        } else {
            None
        };

        if let Some(model_path) = maybe_model_path {
            use std::sync::Arc;
            use std::sync::atomic::AtomicBool;

            let parsed_plan = query.representative_plan.parsed.clone();
            let combined_result = plan_analysis.combined_result.clone();
            let stats = query.statistics.clone();
            let llm_threads = llm_config.llm_threads;
            let has_explicit_path = llm_config.model_path.is_some();
            let resolved_lora_path = llm_config.resolve_lora_path();
            let has_explicit_lora = llm_config.lora_path.is_some();
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_worker = Arc::clone(&cancel);

            let run_llm = move || -> Option<RootCauseSummary> {
                let template_fallback = |notice: Option<String>| RootCauseSummary {
                    text: pg_plansight_ml_llm::template_baseline::summarize_template(
                        &parsed_plan,
                        &combined_result,
                    ),
                    source: SummarySource::CausalTemplate,
                    notice,
                };

                let loaded = match llm_runtime::load_model_once(
                    &model_path,
                    resolved_lora_path.as_deref(),
                    has_explicit_lora,
                ) {
                    Ok(loaded) => loaded,
                    Err(err) => {
                        let notice = if has_explicit_path {
                            Some(format!(
                                "Failed to load --model-path ({err}); falling back to causal template."
                            ))
                        } else if has_explicit_lora {
                            Some(format!(
                                "Failed to load base model for --lora-path ({err}); falling back to [Causal Template]."
                            ))
                        } else {
                            None
                        };
                        return Some(template_fallback(notice));
                    }
                };

                let prompt = pg_plansight_ml_llm::serialize_plan_prompt(
                    &parsed_plan,
                    &combined_result,
                    Some(&stats),
                );
                let prompt_tokens = loaded.tokenizer.encode(&prompt, true);
                let cfg = pg_plansight_ml_llm::GenerateConfig::default();
                let output = llm_runtime::run_in_llm_pool(llm_threads, || {
                    loaded.model.generate(&prompt_tokens, &cfg, &cancel_worker)
                });
                if output.cancelled {
                    return None;
                }

                let decoded = loaded.tokenizer.decode(&output.tokens).trim().to_string();
                if decoded.is_empty() {
                    return Some(template_fallback(loaded.lora_notice.clone()));
                }

                let report = pg_plansight_ml_llm::GroundingVerifier::new().verify(
                    &decoded,
                    &parsed_plan,
                    &combined_result,
                );
                if !report.strict_pass {
                    let grounding_msg =
                        "LLM output failed grounding check; falling back to causal template.";
                    let notice = match &loaded.lora_notice {
                        Some(lora_msg) => format!("{lora_msg} {grounding_msg}"),
                        None => grounding_msg.to_string(),
                    };
                    return Some(template_fallback(Some(notice)));
                }

                let source = if loaded.model.has_lora() {
                    SummarySource::LocalLlmLora
                } else {
                    SummarySource::LocalLlm
                };

                Some(RootCauseSummary {
                    text: decoded,
                    source,
                    notice: loaded.lora_notice.clone(),
                })
            };

            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let (tx, rx) = tokio::sync::oneshot::channel();
                detail_view.summary_cancel = Some(cancel);
                detail_view.summary_receiver = Some(rx);
                detail_view.summary_status = SummaryStatus::Generating;
                handle.spawn_blocking(move || {
                    if let Some(summary) = run_llm() {
                        let _ = tx.send(Ok(summary));
                    }
                });
            } else if let Some(summary) = run_llm() {
                summary_cache.insert(query_fingerprint.to_string(), summary.clone());
                detail_view.summary_status = SummaryStatus::Completed(summary);
            }
            return;
        }

        // No .pslm model present or --no-llm set: deterministic causal-chain template.
        let text = pg_plansight_ml_llm::template_baseline::summarize_template(
            &query.representative_plan.parsed,
            &plan_analysis.combined_result,
        );
        let summary = RootCauseSummary {
            text,
            source: SummarySource::CausalTemplate,
            notice: fallback_notice,
        };
        summary_cache.insert(query_fingerprint.to_string(), summary.clone());
        detail_view.summary_status = SummaryStatus::Completed(summary);
    }

    #[cfg(not(feature = "llm-summary"))]
    fn start_summary_static(
        detail_view: &mut QueryDetailView,
        _query_fingerprint: &str,
        _query: &ProcessedQuery,
        _plan_analysis: &EngineResult,
        _llm_config: &LlmConfig,
        _summary_cache: &mut HashMap<String, RootCauseSummary>,
    ) {
        detail_view.summary_status = SummaryStatus::Failed(
            "Root-cause summary unavailable (built without `llm-summary` feature).".to_string(),
        );
    }

    fn render_date_range_header_static(f: &mut Frame, area: Rect, query: &ProcessedQuery) {
        let stats = &query.statistics;
        let header_text = if stats.min_timestamp.date_naive() == stats.max_timestamp.date_naive() {
            format!(
                "First/Last seen: {} ({} → {})",
                stats.min_timestamp.format("%Y-%m-%d"),
                stats.min_timestamp.format("%H:%M:%S"),
                stats.max_timestamp.format("%H:%M:%S")
            )
        } else {
            format!(
                "First/Last seen: {} → {}",
                stats.min_timestamp.format("%Y-%m-%d %H:%M:%S"),
                stats.max_timestamp.format("%Y-%m-%d %H:%M:%S")
            )
        };
        let header_text = match query.database() {
            Some(database) => format!("Database: {database} · {header_text}"),
            None => header_text,
        };

        let style = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        Self::render_header_line(f, area, Line::from(Span::styled(header_text, style)));
    }

    fn render_left_column_static(
        f: &mut Frame,
        area: Rect,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
        highlighted_sql_cache: &mut HashMap<String, Text<'static>>,
        syntax_set: &SyntaxSet,
        theme_set: &ThemeSet,
    ) {
        let constraints = vec![
            Constraint::Fill(3),    // Query text (expanded)
            Constraint::Length(3),  // Tab selector
            Constraint::Length(15), // Statistics/Analysis content
        ];
        let left_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(area);

        // Query text
        Self::render_query_text_static(
            f,
            left_chunks[0],
            query,
            detail_view,
            highlighted_sql_cache,
            syntax_set,
            theme_set,
        );

        // Analysis tabs
        Self::render_analysis_tabs_static(f, left_chunks[1], detail_view);

        // Selected analysis content
        Self::render_selected_analysis_static(f, left_chunks[2], query, detail_view);
    }

    fn render_query_text_static(
        f: &mut Frame,
        area: Rect,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
        highlighted_sql_cache: &mut HashMap<String, Text<'static>>,
        syntax_set: &SyntaxSet,
        theme_set: &ThemeSet,
    ) {
        let highlighted_text = Self::highlight_sql_static(
            &query.representative_plan.formatted_query,
            highlighted_sql_cache,
            syntax_set,
            theme_set,
        );

        // Wrapped height is an estimate (words do not break at the exact width),
        // so allow scrolling until the last line is at the top.
        let inner_width = area.width.saturating_sub(2).max(1) as usize;
        let wrapped: usize = highlighted_text
            .lines
            .iter()
            .map(|line| line.width().div_ceil(inner_width).max(1))
            .sum();
        detail_view.query_scroll = detail_view
            .query_scroll
            .min(u16::try_from(wrapped.saturating_sub(1)).unwrap_or(u16::MAX));

        let query_text = Paragraph::new(highlighted_text)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Self::pane_title(
                        "Query Text",
                        DetailPane::Query,
                        detail_view,
                    ))
                    .border_style(Style::default().fg(Color::Blue))
                    .title_style(
                        Style::default()
                            .fg(Color::Blue)
                            .add_modifier(Modifier::BOLD),
                    ),
            )
            .style(Style::default().bg(Self::get_syntax_background_color_static(theme_set)))
            .wrap(ratatui::widgets::Wrap { trim: false })
            .scroll((detail_view.query_scroll, 0));
        f.render_widget(query_text, area);
    }

    fn get_syntax_background_color_static(theme_set: &ThemeSet) -> Color {
        // Get the background color from the syntax highlighting theme
        let theme = &theme_set.themes["base16-ocean.dark"];

        // Convert syntect Color to ratatui Color
        if let Some(bg_color) = theme.settings.background {
            Color::Rgb(bg_color.r, bg_color.g, bg_color.b)
        } else {
            // Fallback to a dark background if theme doesn't specify one
            Color::Rgb(46, 52, 64)
        }
    }

    fn render_analysis_tabs_static(f: &mut Frame, area: Rect, detail_view: &QueryDetailView) {
        let tab_names = [
            ("1", "Stats", AnalysisTab::Statistics),
            ("2", "Complex", AnalysisTab::Complexity),
            ("3", "Meta", AnalysisTab::Metadata),
            ("4", "Regress", AnalysisTab::Regression),
            ("5", "Insights", AnalysisTab::AnalysisInsights),
        ];

        let mut tab_spans = vec![];
        for (i, (key, name, tab)) in tab_names.iter().enumerate() {
            if i > 0 {
                tab_spans.push(Span::raw(if area.width < 66 { " " } else { " | " }));
            }

            let style = if *tab == detail_view.selected_tab {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };

            tab_spans.push(Span::styled(format!("[{}] {}", key, name), style));
        }

        let mut tabs_widget =
            Paragraph::new(Line::from(tab_spans)).alignment(ratatui::layout::Alignment::Center);
        if area.height >= 3 {
            tabs_widget = tabs_widget.block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Self::pane_title(
                        "Analysis Views",
                        DetailPane::Analysis,
                        detail_view,
                    ))
                    .border_style(Style::default().fg(Color::Cyan)),
            );
        }
        f.render_widget(tabs_widget, area);
    }

    fn render_selected_analysis_static(
        f: &mut Frame,
        area: Rect,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
    ) {
        match detail_view.selected_tab {
            AnalysisTab::Statistics => Self::render_statistics_static(f, area, query),
            AnalysisTab::Complexity => {
                Self::render_complexity_analysis_static(f, area, query, detail_view)
            }
            AnalysisTab::Metadata => {
                Self::render_metadata_analysis_static(f, area, query, detail_view)
            }
            AnalysisTab::Regression => {
                Self::render_regression_analysis_static(f, area, query, detail_view)
            }
            AnalysisTab::AnalysisInsights => {
                Self::render_analysis_insights_tab_static(f, area, query, detail_view)
            }
        }
    }

    fn render_statistics_static(f: &mut Frame, area: Rect, query: &ProcessedQuery) {
        let stats = &query.statistics;

        // Use fixed-width labels and proper alignment
        let stats_lines = vec![
            Line::from(vec![
                Span::styled(
                    format!("{:<15}", "Count:"),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!("{:>12}", stats.count),
                    Style::default().fg(Color::White),
                ),
            ]),
            Line::from(vec![
                Span::styled(
                    format!("{:<15}", "Min Duration:"),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!("{:>10.2}ms", stats.min_duration_ms),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled(
                    format!("{:<15}", "Mean Duration:"),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!("{:>10.2}ms", stats.mean_duration_ms),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled(
                    format!("{:<15}", "Max Duration:"),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!("{:>10.2}ms", stats.max_duration_ms),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled(
                    format!("{:<15}", "Std Dev:"),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!("{:>10.2}ms", stats.std_dev_ms),
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled(format!("{:<15}", "P25:"), Style::default().fg(Color::White)),
                Span::styled(
                    format!("{:>10.2}ms", stats.percentiles.p25),
                    Style::default().fg(Color::Cyan),
                ),
            ]),
            Line::from(vec![
                Span::styled(
                    format!("{:<15}", "P50 (Median):"),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!("{:>10.2}ms", stats.percentiles.p50),
                    Style::default().fg(Color::Cyan),
                ),
            ]),
            Line::from(vec![
                Span::styled(format!("{:<15}", "P90:"), Style::default().fg(Color::White)),
                Span::styled(
                    format!("{:>10.2}ms", stats.percentiles.p90),
                    Style::default().fg(Color::Cyan),
                ),
            ]),
            Line::from(vec![
                Span::styled(format!("{:<15}", "P95:"), Style::default().fg(Color::White)),
                Span::styled(
                    format!("{:>10.2}ms", stats.percentiles.p95),
                    Style::default().fg(Color::Cyan),
                ),
            ]),
            Line::from(vec![
                Span::styled(format!("{:<15}", "P99:"), Style::default().fg(Color::White)),
                Span::styled(
                    format!("{:>10.2}ms", stats.percentiles.p99),
                    Style::default().fg(Color::Cyan),
                ),
            ]),
        ];

        let stats_widget = Paragraph::new(stats_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title("Performance Statistics")
                .border_style(Style::default().fg(Color::Green))
                .title_style(
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
        );

        f.render_widget(stats_widget, area);
    }

    fn render_right_column_static(
        f: &mut Frame,
        area: Rect,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
    ) {
        let right_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Fill(1), Constraint::Fill(1)])
            .split(area);

        // Plan details (top half)
        Self::render_ascii_plan_graph_static(f, right_chunks[0], query, detail_view);

        // Histogram (bottom half)
        Self::render_histogram_static(f, right_chunks[1], query);
    }

    fn render_ascii_plan_graph_static(
        f: &mut Frame,
        area: Rect,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
    ) {
        let parsed_plan = &query.representative_plan.parsed();
        let ascii_tree = detail_view.plan_renderer.render_plan(parsed_plan);
        let limit = |content: usize, border_and_view: u16| {
            u16::try_from(content.saturating_sub(border_and_view.saturating_sub(2) as usize))
                .unwrap_or(u16::MAX)
        };
        detail_view.ascii_plan_scroll = detail_view
            .ascii_plan_scroll
            .min(limit(ascii_tree.lines.len(), area.height));
        detail_view.plan_horizontal_scroll = detail_view
            .plan_horizontal_scroll
            .min(limit(ascii_tree.width(), area.width));
        let plan_graph = Paragraph::new(ascii_tree)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Self::pane_title("Plan Tree", DetailPane::Plan, detail_view))
                    .border_style(Style::default().fg(Color::Green))
                    .title_style(
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
            )
            .style(Style::default().bg(Color::Rgb(46, 52, 64))) // Dark background
            .scroll((
                detail_view.ascii_plan_scroll,
                detail_view.plan_horizontal_scroll,
            ));
        f.render_widget(plan_graph, area);
    }

    fn render_status_bar_static(f: &mut Frame, area: Rect, notification: Option<(&str, bool)>) {
        if let Some((message, is_error)) = notification {
            let status = Paragraph::new(Line::from(Span::styled(
                message.to_string(),
                Style::default()
                    .fg(if is_error { Color::Red } else { Color::Green })
                    .add_modifier(Modifier::BOLD),
            )))
            .block(Block::default().borders(Borders::ALL).title("Status"));
            f.render_widget(status, area);
            return;
        }
        let status_line = Self::fit_hotkeys(
            vec![
                (
                    "Keys",
                    Color::Yellow,
                    vec![("?", "help"), ("q", "quit"), ("Esc", "back")],
                ),
                (
                    "Panes",
                    Color::Cyan,
                    vec![("Tab", "next"), ("Up/Down", "scroll"), ("1-5", "views")],
                ),
                (
                    "Copy",
                    Color::Green,
                    vec![("Ctrl+S", "SQL"), ("Ctrl+E", "plan"), ("w", "save")],
                ),
            ],
            area.width.saturating_sub(2),
        );

        let status = Paragraph::new(vec![status_line])
            .block(Block::default().borders(Borders::ALL).title("Controls"));
        f.render_widget(status, area);
    }

    // Placeholder methods for the analysis tabs
    fn render_complexity_analysis_static(
        f: &mut Frame,
        area: Rect,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
    ) {
        let content = if let Some(complexity) = &query.complexity_score {
            format!(
                "Complexity Score: {:.2}\nClass: {:?}\nScore: {:.2}",
                complexity.total_score, complexity.classification, complexity.total_score
            )
        } else {
            "No complexity analysis available".to_string()
        };

        let widget = Paragraph::new(content)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Query Complexity Analysis")
                    .border_style(Style::default().fg(Color::Blue)),
            )
            .scroll((detail_view.analysis_scroll, 0));
        f.render_widget(widget, area);
    }

    fn render_metadata_analysis_static(
        f: &mut Frame,
        area: Rect,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
    ) {
        let content = if let Some(metadata) = &query.metadata {
            format!(
                "Operation: {:?}\nTables: {}\nFunctions: {}",
                metadata.operation,
                metadata.table_references.len(),
                metadata.function_references.len()
            )
        } else {
            "No metadata analysis available".to_string()
        };

        let widget = Paragraph::new(content)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Query Metadata Analysis")
                    .border_style(Style::default().fg(Color::Green)),
            )
            .scroll((detail_view.analysis_scroll, 0));
        f.render_widget(widget, area);
    }

    fn render_regression_analysis_static(
        f: &mut Frame,
        area: Rect,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
    ) {
        let content = if let Some(regression) = &query.regression_analysis {
            format!(
                "Status: {:?}\nMetric Regressions: {}\nConfidence: {:?}",
                regression.status,
                regression.metric_regressions.len(),
                regression.confidence_level
            )
        } else {
            "No regression analysis available".to_string()
        };

        let widget = Paragraph::new(content)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Performance Regression Analysis")
                    .border_style(Style::default().fg(Color::Red)),
            )
            .scroll((detail_view.analysis_scroll, 0));
        f.render_widget(widget, area);
    }

    fn severity_badge(severity: &Severity) -> (&'static str, Color) {
        match severity {
            Severity::Critical => ("Critical", Color::Red),
            Severity::High => ("High", Color::LightRed),
            Severity::Medium => ("Medium", Color::Yellow),
            Severity::Low => ("Low", Color::Gray),
        }
    }

    fn render_analysis_insights_tab_static(
        f: &mut Frame,
        area: Rect,
        query: &ProcessedQuery,
        detail_view: &mut QueryDetailView,
    ) {
        use ratatui::text::{Line, Span};

        let wrap_width = area.width.saturating_sub(6).max(1) as usize;
        let mut lines = Vec::new();

        // 1. Root-Cause Summary card at top of Tab 5
        match &detail_view.summary_status {
            SummaryStatus::Completed(summary) => {
                let tag_color = match summary.source {
                    SummarySource::LocalLlm | SummarySource::LocalLlmLora => Color::Cyan,
                    SummarySource::CausalTemplate => Color::Green,
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        "Root-Cause Summary ",
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        summary.source.tag(),
                        Style::default().fg(tag_color).add_modifier(Modifier::BOLD),
                    ),
                ]));
                if let Some(notice) = &summary.notice {
                    for wrapped in textwrap::wrap(notice, wrap_width) {
                        lines.push(Line::from(vec![
                            Span::raw("  "),
                            Span::styled(
                                wrapped.into_owned(),
                                Style::default()
                                    .fg(Color::Yellow)
                                    .add_modifier(Modifier::ITALIC),
                            ),
                        ]));
                    }
                }
                for wrapped in textwrap::wrap(&summary.text, wrap_width) {
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(wrapped.into_owned(), Style::default().fg(Color::White)),
                    ]));
                }
                lines.push(Line::from(""));
            }
            SummaryStatus::Generating => {
                #[cfg(feature = "llm-summary")]
                let generating_tag = if llm_runtime::loaded_model_has_lora() {
                    SummarySource::LocalLlmLora.tag()
                } else {
                    SummarySource::LocalLlm.tag()
                };
                #[cfg(not(feature = "llm-summary"))]
                let generating_tag = SummarySource::LocalLlm.tag();

                lines.push(Line::from(vec![
                    Span::styled(
                        "Root-Cause Summary ",
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        generating_tag,
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        "Generating root-cause summary...",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::ITALIC),
                    ),
                ]));
                lines.push(Line::from(""));
            }
            SummaryStatus::NotStarted => {
                lines.push(Line::from(vec![Span::styled(
                    "Root-Cause Summary",
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )]));
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        "Waiting for plan analysis...",
                        Style::default().fg(Color::Gray),
                    ),
                ]));
                lines.push(Line::from(""));
            }
            SummaryStatus::Failed(err) => {
                lines.push(Line::from(vec![
                    Span::styled(
                        "Root-Cause Summary ",
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("[Unavailable]", Style::default().fg(Color::Red)),
                ]));
                for wrapped in textwrap::wrap(err, wrap_width) {
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(wrapped.into_owned(), Style::default().fg(Color::Gray)),
                    ]));
                }
                lines.push(Line::from(""));
            }
        }

        // 2. Plan Analysis Engine Results (Top 5 Impact-Ranked Issues)
        let effective_analysis = detail_view
            .analysis_result
            .as_ref()
            .or(query.plan_analysis.as_ref());

        if let Some(plan_analysis) = effective_analysis {
            lines.push(Line::from(vec![Span::styled(
                "🔍 Plan Analysis Engine:",
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            )]));
            lines.push(Line::from(format!(
                "   Performance Assessment: {:?} ({} analyzers)",
                plan_analysis.combined_result.summary.performance_assessment,
                plan_analysis.analyzer_results.len()
            )));

            let top_issues = &plan_analysis.combined_result.summary.top_issues;
            if !top_issues.is_empty() {
                lines.push(Line::from("   Top Issues (Impact-Ranked):"));
                let suggestion_width = wrap_width.saturating_sub(4).max(1);
                for (idx, finding) in top_issues.iter().take(5).enumerate() {
                    let rank = finding.impact_rank.unwrap_or((idx + 1) as u32);
                    let impact_badge = match finding.impact_score {
                        Some(score) if score.is_finite() => {
                            format!("[#{rank} Impact: {score:.2}]")
                        }
                        _ => format!("[#{rank}]"),
                    };
                    let (sev_label, sev_color) = Self::severity_badge(&finding.severity);
                    lines.push(Line::from(vec![
                        Span::raw("   "),
                        Span::styled(
                            impact_badge,
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" "),
                        Span::styled(
                            format!("[{sev_label}]"),
                            Style::default().fg(sev_color).add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" "),
                        Span::styled(
                            finding.title.clone(),
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                    let suggestion = finding.suggestion.trim();
                    if !suggestion.is_empty() {
                        for (line_idx, wrapped) in textwrap::wrap(suggestion, suggestion_width)
                            .into_iter()
                            .enumerate()
                        {
                            let prefix = if line_idx == 0 {
                                "     → "
                            } else {
                                "       "
                            };
                            lines.push(Line::from(vec![
                                Span::styled(prefix, Style::default().fg(Color::DarkGray)),
                                Span::styled(
                                    wrapped.into_owned(),
                                    Style::default().fg(Color::Gray),
                                ),
                            ]));
                        }
                    }
                }
            } else {
                lines.push(Line::from("   No performance issues detected."));
            }
            lines.push(Line::from(""));
        } else if matches!(
            detail_view.analysis_status,
            AnalysisStatus::Delayed(_) | AnalysisStatus::Running
        ) {
            lines.push(Line::from(vec![Span::styled(
                "🔍 Running plan analysis...",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::ITALIC),
            )]));
            lines.push(Line::from(""));
        } else if let AnalysisStatus::Failed(ref err) = detail_view.analysis_status {
            lines.push(Line::from(vec![Span::styled(
                format!("🔍 Plan analysis failed: {err}"),
                Style::default().fg(Color::Red),
            )]));
            lines.push(Line::from(""));
        }

        // 3. Complexity Analysis Insights
        if let Some(complexity) = &query.complexity_score {
            lines.push(Line::from(vec![Span::styled(
                "🧮 Complexity Analysis:",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )]));
            lines.push(Line::from(format!(
                "   Total Score: {:.2} ({:?})",
                complexity.total_score, complexity.classification
            )));
            lines.push(Line::from(format!(
                "   Tables: {} | Joins: {} | Functions: {}",
                complexity.breakdown.table_count,
                complexity.breakdown.join_info.total_joins,
                complexity.breakdown.function_info.total_functions
            )));
            lines.push(Line::from(""));
        }

        // 4. Metadata Insights
        if let Some(metadata) = &query.metadata {
            lines.push(Line::from(vec![Span::styled(
                "🏷️ Query Metadata:",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )]));
            lines.push(Line::from(format!(
                "   Operation: {:?} | Classification: {:?}",
                metadata.operation, metadata.classification
            )));
            if !metadata.table_references.is_empty() {
                let table_list: Vec<String> = metadata
                    .table_references
                    .iter()
                    .map(|tr| tr.table.clone())
                    .collect();
                lines.push(Line::from(format!(
                    "   Tables ({}): {}",
                    metadata.table_references.len(),
                    table_list.join(", ")
                )));
            }
            lines.push(Line::from(""));
        }

        // 5. Regression Analysis Insights
        if let Some(regression) = &query.regression_analysis {
            lines.push(Line::from(vec![Span::styled(
                "📉 Performance Analysis:",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )]));
            lines.push(Line::from(format!(
                "   Status: {:?} | Trend: {:?}",
                regression.status, regression.temporal_analysis.trend
            )));

            for metric in &regression.metric_regressions {
                lines.push(Line::from(format!(
                    "   {:?}: {:?}",
                    metric.metric, metric.severity
                )));
            }

            if !regression.recommendations.is_empty() {
                lines.push(Line::from("   Recommendations:"));
                for rec in regression.recommendations.iter().take(3) {
                    lines.push(Line::from(format!(
                        "   • {:?}: {}",
                        rec.recommendation_type, rec.description
                    )));
                }
            }
            lines.push(Line::from(""));
        }

        let inner_height = area.height.saturating_sub(2) as usize;
        let inner_width = area.width.saturating_sub(2) as usize;
        // `Paragraph::line_count` is gated behind ratatui's unstable
        // `rendered-line-info` feature, so compute the wrapped row count
        // directly at `inner_width` using `Line::width()` + `textwrap::wrap`.
        let wrapped_lines: usize = if inner_width == 0 {
            0
        } else {
            lines
                .iter()
                .map(|line| {
                    if line.width() <= inner_width {
                        1
                    } else {
                        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                        textwrap::wrap(&text, inner_width).len().max(1)
                    }
                })
                .sum()
        };
        let max_scroll = wrapped_lines
            .saturating_sub(inner_height)
            .min(u16::MAX as usize) as u16;
        detail_view.analysis_max_scroll = Some(max_scroll);
        detail_view.analysis_scroll = detail_view.analysis_scroll.min(max_scroll);

        let widget = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Automated Analysis Insights")
                    .border_style(Style::default().fg(Color::Magenta))
                    .title_style(
                        Style::default()
                            .fg(Color::Magenta)
                            .add_modifier(Modifier::BOLD),
                    ),
            )
            .wrap(ratatui::widgets::Wrap { trim: false })
            .scroll((detail_view.analysis_scroll, 0));
        f.render_widget(widget, area);
    }

    fn render_histogram_static(f: &mut Frame, area: Rect, query: &ProcessedQuery) {
        let stats = &query.statistics;

        if stats.hourly_histogram.is_empty() {
            // Show a message when there's no histogram data
            let no_data_paragraph = Paragraph::new("No histogram data available")
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Execution Frequency")
                        .border_style(Style::default().fg(Color::Gray))
                        .title_style(Style::default().fg(Color::Gray)),
                )
                .style(Style::default().fg(Color::Gray))
                .alignment(ratatui::layout::Alignment::Center);

            f.render_widget(no_data_paragraph, area);
            return;
        }

        // Calculate available space for data points
        let available_width = area.width.saturating_sub(4) as usize; // Account for borders and padding
        let max_points = available_width / 2; // Rough estimate for chart points

        // Sort by actual datetime and prepare data for chart
        let mut sorted_hours: Vec<_> = stats.hourly_histogram.iter().collect();
        sorted_hours.sort_by_key(|(datetime, _)| *datetime);

        if sorted_hours.is_empty() {
            return;
        }

        // Create a complete timeline including hours with zero executions
        let first_hour = sorted_hours[0].0;
        let last_hour = sorted_hours[sorted_hours.len() - 1].0;

        // Cap the gap-filled timeline span so a log or imported export with
        // extreme timestamps cannot cause unbounded allocation or chrono overflow.
        const MAX_TIMELINE_HOURS: i64 = 10_000;
        let span_hours = (*last_hour - *first_hour).num_hours();

        let complete_timeline = if !(0..=MAX_TIMELINE_HOURS).contains(&span_hours) {
            sorted_hours
                .iter()
                .map(|(dt, metrics)| (**dt, metrics.count))
                .collect()
        } else {
            // Generate all hours between first and last
            let mut timeline = Vec::with_capacity((span_hours + 1) as usize);
            let mut current_hour = *first_hour;

            while current_hour <= *last_hour {
                let count = stats
                    .hourly_histogram
                    .get(&current_hour)
                    .map(|metrics| metrics.count)
                    .unwrap_or(0);
                timeline.push((current_hour, count));

                // Move to next hour
                match current_hour.checked_add_signed(chrono::Duration::hours(1)) {
                    Some(next) => current_hour = next,
                    None => break,
                }
            }
            timeline
        };

        // Determine if we should show date context
        let show_date_context = if complete_timeline.len() > 1 {
            let first_date = complete_timeline[0].0.date_naive();
            let last_date = complete_timeline[complete_timeline.len() - 1]
                .0
                .date_naive();
            first_date != last_date
        } else {
            false
        };

        // Create timeline data with data type classification
        let mut timeline_data = Vec::new();
        let mut chart_labels: Vec<String> = Vec::new();

        if complete_timeline.len() <= max_points {
            // If we have fewer data points than available space, show all
            for (i, (datetime, count)) in complete_timeline.iter().enumerate() {
                let x_pos = if complete_timeline.len() == 1 {
                    // Center single point
                    1.0
                } else {
                    i as f64
                };
                let y_pos = *count as f64;
                let has_data = *count > 0;

                timeline_data.push((x_pos, y_pos, has_data));

                let time_str = if show_date_context {
                    datetime.format("%m/%d %H:%M").to_string()
                } else {
                    datetime.format("%H:%M").to_string()
                };
                chart_labels.push(time_str);
            }
        } else {
            // Group data into buckets - use max_points as the target number of buckets
            let num_buckets = max_points.min(complete_timeline.len()); // Don't exceed available data
            let bucket_size = (complete_timeline.len() as f64 / num_buckets as f64).ceil() as usize;

            for bucket_idx in 0..num_buckets {
                let start_idx = bucket_idx * bucket_size;
                let end_idx = ((bucket_idx + 1) * bucket_size).min(complete_timeline.len());

                if start_idx >= complete_timeline.len() {
                    break;
                }

                // Calculate total count for this bucket (sum, not average)
                let mut total_count = 0;
                let mut bucket_datetimes = Vec::new();

                for item in complete_timeline.iter().take(end_idx).skip(start_idx) {
                    total_count += item.1;
                    bucket_datetimes.push(item.0);
                }

                let x_pos = bucket_idx as f64;
                let y_pos = total_count as f64;
                let has_any_data = total_count > 0;

                timeline_data.push((x_pos, y_pos, has_any_data));

                // Use the middle datetime of the bucket for labeling
                let middle_datetime = bucket_datetimes[bucket_datetimes.len() / 2];
                let time_str = if show_date_context {
                    middle_datetime.format("%m/%d %H:%M").to_string()
                } else {
                    middle_datetime.format("%H:%M").to_string()
                };
                chart_labels.push(time_str);
            }
        }

        // Split timeline into continuous "islands" of data and no-data periods
        let mut data_islands: Vec<Vec<(f64, f64)>> = Vec::new();
        let mut no_data_islands: Vec<Vec<(f64, f64)>> = Vec::new();
        let mut current_data_island: Vec<(f64, f64)> = Vec::new();
        let mut current_no_data_island: Vec<(f64, f64)> = Vec::new();
        let mut last_was_data = None;

        for (x_pos, y_pos, has_data) in timeline_data {
            if has_data && y_pos > 0.0 {
                // We have actual data
                if last_was_data == Some(false) {
                    // Transition from no-data to data - finish no-data island
                    if !current_no_data_island.is_empty() {
                        no_data_islands.push(current_no_data_island.clone());
                        current_no_data_island.clear();
                    }
                }
                current_data_island.push((x_pos, y_pos));
                last_was_data = Some(true);
            } else {
                // We have no data (zero)
                if last_was_data == Some(true) {
                    // Transition from data to no-data - finish data island
                    if !current_data_island.is_empty() {
                        data_islands.push(current_data_island.clone());
                        current_data_island.clear();
                    }
                }
                current_no_data_island.push((x_pos, 0.0));
                last_was_data = Some(false);
            }
        }

        // Don't forget the last island
        if !current_data_island.is_empty() {
            data_islands.push(current_data_island);
        }
        if !current_no_data_island.is_empty() {
            no_data_islands.push(current_no_data_island);
        }

        // Create a descriptive title with time range
        let title = if chart_labels.is_empty() {
            "Execution Timeline".to_string()
        } else if chart_labels.len() == 1 {
            format!("Executions at {}", chart_labels[0])
        } else {
            let start_time = &chart_labels[0];
            let end_time = &chart_labels[chart_labels.len() - 1];
            format!("Execution Timeline: {start_time} to {end_time}")
        };

        // Calculate bounds for the chart
        let all_points: Vec<(f64, f64)> = data_islands
            .iter()
            .flat_map(|island| island.iter())
            .chain(no_data_islands.iter().flat_map(|island| island.iter()))
            .cloned()
            .collect();
        let max_value = all_points.iter().map(|(_, y)| *y).fold(0.0, f64::max);

        // Ensure proper x-axis bounds even for single data points
        let max_x = if chart_labels.is_empty() {
            0.0
        } else if chart_labels.len() == 1 {
            // For single point, give it some space to be visible
            2.0
        } else {
            chart_labels.len() as f64 - 1.0
        };

        // Create X-axis labels (selective) - ensure we have the right count
        let mut x_labels = Vec::new();
        if chart_labels.len() <= 3 {
            // Show all labels if we have few data points
            for label in chart_labels.iter() {
                x_labels.push(label.clone());
            }
        } else {
            // Show only first, middle, and last labels
            let indices = vec![0, chart_labels.len() / 2, chart_labels.len() - 1];
            for &i in &indices {
                x_labels.push(chart_labels[i].clone());
            }
        }

        // Create datasets from islands with proper drawing order: gray (no-data) first, then blue (data) on top
        let mut datasets = Vec::new();

        // Add no-data islands first (background/gray lines)
        for (island_idx, island) in no_data_islands.iter().enumerate() {
            if !island.is_empty() {
                let name = if island_idx == 0 { "No Data" } else { "" }; // Only label the first island
                datasets.push(
                    Dataset::default()
                        .name(name)
                        .marker(ratatui::symbols::Marker::Dot)
                        .graph_type(GraphType::Line)
                        .style(Style::default().fg(Color::DarkGray))
                        .data(island),
                );
            }
        }

        // Add data islands second (foreground/blue lines)
        for (island_idx, island) in data_islands.iter().enumerate() {
            if !island.is_empty() {
                let name = if island_idx == 0 { "Executions" } else { "" }; // Only label the first island
                datasets.push(
                    Dataset::default()
                        .name(name)
                        .marker(ratatui::symbols::Marker::Dot)
                        .graph_type(GraphType::Line)
                        .style(Style::default().fg(Color::Blue))
                        .data(island),
                );
            }
        }

        // Create string references for x-axis labels
        let x_label_refs: Vec<&str> = x_labels.iter().map(|s| s.as_str()).collect();
        let max_value_str = format!("{:.0}", max_value);

        let chart = Chart::new(datasets)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(title)
                    .border_style(Style::default().fg(Color::Magenta))
                    .title_style(
                        Style::default()
                            .fg(Color::Magenta)
                            .add_modifier(Modifier::BOLD),
                    ),
            )
            .x_axis(
                Axis::default()
                    .title("Time")
                    .style(Style::default().fg(Color::White))
                    .bounds([0.0, max_x])
                    .labels(x_label_refs),
            )
            .y_axis(
                Axis::default()
                    .title("Count")
                    .style(Style::default().fg(Color::White))
                    .bounds([0.0, max_value * 1.1])
                    .labels(vec!["0", &max_value_str]),
            );

        f.render_widget(chart, area);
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
                Self::render_detail_view_static(
                    f,
                    area,
                    &fp,
                    &query,
                    detail_view,
                    &mut self.highlighted_sql_cache,
                    &self.syntax_set,
                    &self.theme_set,
                    self.total_db_time_ms,
                    &self.llm_config,
                    &mut self.summary_cache,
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
            // Handle Ctrl+S and Ctrl+E for clipboard operations
            if key_event.modifiers.contains(KeyModifiers::CONTROL) {
                match key_event.code {
                    KeyCode::Char('s') => {
                        if let Some(query) = self.hydrate_query(&fp) {
                            let sql = query.representative_plan.formatted_query.clone();
                            self.copy_with_feedback(sql, "SQL");
                        }
                        return StateChange::Keep;
                    }
                    KeyCode::Char('e') => {
                        if let Some(query) = self.hydrate_query(&fp) {
                            let plan = query.representative_plan.raw_plan().to_string();
                            self.copy_with_feedback(plan, "Execution plan");
                        }
                        return StateChange::Keep;
                    }
                    _ => {}
                }
            }

            match key_event.code {
                KeyCode::Char('q') => StateChange::Exit,
                KeyCode::Esc | KeyCode::Backspace => {
                    // Return to list view
                    self.switch_to_list_view();
                    StateChange::Keep
                }
                KeyCode::Char('?') => {
                    self.help_scroll = Some(0);
                    StateChange::Keep
                }
                KeyCode::Char('w') => {
                    self.save_query(&fp);
                    StateChange::Keep
                }
                KeyCode::Tab => {
                    if let ViewMode::Detail { detail_view, .. } = &mut self.view_mode {
                        detail_view.focus_next_pane();
                    }
                    StateChange::Keep
                }
                // Tab navigation
                KeyCode::Char('1') => {
                    if let ViewMode::Detail { detail_view, .. } = &mut self.view_mode {
                        detail_view.selected_tab = AnalysisTab::Statistics;
                        detail_view.analysis_scroll = 0;
                        detail_view.analysis_max_scroll = None;
                    }
                    StateChange::Keep
                }
                KeyCode::Char('2') => {
                    if let ViewMode::Detail { detail_view, .. } = &mut self.view_mode {
                        detail_view.selected_tab = AnalysisTab::Complexity;
                        detail_view.analysis_scroll = 0;
                        detail_view.analysis_max_scroll = None;
                    }
                    StateChange::Keep
                }
                KeyCode::Char('3') => {
                    if let ViewMode::Detail { detail_view, .. } = &mut self.view_mode {
                        detail_view.selected_tab = AnalysisTab::Metadata;
                        detail_view.analysis_scroll = 0;
                        detail_view.analysis_max_scroll = None;
                    }
                    StateChange::Keep
                }
                KeyCode::Char('4') => {
                    if let ViewMode::Detail { detail_view, .. } = &mut self.view_mode {
                        detail_view.selected_tab = AnalysisTab::Regression;
                        detail_view.analysis_scroll = 0;
                        detail_view.analysis_max_scroll = None;
                    }
                    StateChange::Keep
                }
                KeyCode::Char('5') => {
                    if let ViewMode::Detail { detail_view, .. } = &mut self.view_mode {
                        detail_view.selected_tab = AnalysisTab::AnalysisInsights;
                        detail_view.analysis_scroll = 0;
                        detail_view.analysis_max_scroll = None;
                    }
                    StateChange::Keep
                }
                // Scrolling
                code => {
                    if let ViewMode::Detail { detail_view, .. } = &mut self.view_mode {
                        match code {
                            KeyCode::Up => detail_view.scroll_by(-1),
                            KeyCode::Down => detail_view.scroll_by(1),
                            KeyCode::PageUp => detail_view.scroll_by(-10),
                            KeyCode::PageDown => detail_view.scroll_by(10),
                            KeyCode::Left if detail_view.focused_pane == DetailPane::Plan => {
                                detail_view.plan_horizontal_scroll =
                                    detail_view.plan_horizontal_scroll.saturating_sub(4);
                            }
                            KeyCode::Right if detail_view.focused_pane == DetailPane::Plan => {
                                detail_view.plan_horizontal_scroll =
                                    detail_view.plan_horizontal_scroll.saturating_add(4);
                            }
                            _ => {}
                        }
                    }
                    StateChange::Keep
                }
            }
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
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone, Utc};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use pg_plansight_core::{
        ExecutionRecord, NodeType, ParsedPlan, PerformancePercentiles, PlanCost, PlanNode,
        PlanSource, ProcessedQuery, QueryGroupStatistics, QueryPlan, ScanType, TableReference,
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

    #[test]
    fn syntect_segment_to_span_maps_style_and_gates_alpha() {
        use syntect::highlighting::{Color as SynColor, FontStyle, Style as SynStyle};

        // Opaque foreground, transparent background (alpha 0), bold + italic.
        let style = SynStyle {
            foreground: SynColor {
                r: 200,
                g: 100,
                b: 50,
                a: 255,
            },
            background: SynColor {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            },
            font_style: FontStyle::BOLD | FontStyle::ITALIC,
        };
        let span = syntect_segment_to_span(&style, "SELECT");
        assert_eq!(span.content.as_ref(), "SELECT");
        assert_eq!(span.style.fg, Some(Color::Rgb(200, 100, 50)));
        // A transparent (alpha 0) background must stay unset — not become an
        // opaque black block, which is the regression this test guards against.
        assert_eq!(span.style.bg, None);
        assert!(span.style.add_modifier.contains(Modifier::BOLD));
        assert!(span.style.add_modifier.contains(Modifier::ITALIC));

        // An opaque background IS applied.
        let with_bg = SynStyle {
            foreground: SynColor {
                r: 1,
                g: 2,
                b: 3,
                a: 255,
            },
            background: SynColor {
                r: 10,
                g: 20,
                b: 30,
                a: 255,
            },
            font_style: FontStyle::empty(),
        };
        let span2 = syntect_segment_to_span(&with_bg, "x");
        assert_eq!(span2.style.bg, Some(Color::Rgb(10, 20, 30)));
        assert!(span2.style.add_modifier.is_empty());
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
                plan_lines: vec![],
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
        ResultsState::from_imported_data(queries, Some(ts), Some(ts))
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn render_table_text(state: &mut ResultsState) -> String {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 10))
            .expect("test terminal");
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
        let mut state = ResultsState::from_imported_data(queries, Some(ts), Some(ts));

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
        let mut state = ResultsState::from_imported_data(HashMap::new(), None, None);
        assert!(state.get_current_sql().is_none());
    }

    #[test]
    fn test_get_current_execution_plan_empty_state_returns_none() {
        let mut state = ResultsState::from_imported_data(HashMap::new(), None, None);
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
    fn test_load_model_from_path_attaches_lora_and_surfaces_mismatch_notice() {
        use pg_plansight_ml_llm::{LlmModel, LoraAdapter, ModelConfig, encode_psla};

        let dir = tempfile::tempdir().unwrap();
        let cfg = ModelConfig {
            vocab_size: 260,
            dim: 64,
            hidden_dim: 128,
            n_layers: 2,
            n_heads: 4,
            n_kv_heads: 2,
            max_seq_len: 128,
            rope_theta_bits: 10_000.0f32.to_bits(),
            rms_norm_eps_bits: 1e-5f32.to_bits(),
            bos_token_id: 1,
            eos_token_id: 2,
        };
        let model = LlmModel::new_synthetic(cfg.clone(), 7).unwrap();
        let pslm_path = dir.path().join("tiny.pslm");
        std::fs::write(&pslm_path, model.to_pslm().unwrap().as_slice()).unwrap();

        let adapter = LoraAdapter::new_for_model(&cfg, 4, 8.0, 1).unwrap();
        let psla_path = dir.path().join("adapter.psla");
        std::fs::write(&psla_path, encode_psla(&adapter)).unwrap();

        let loaded = llm_runtime::load_model_from_path(&pslm_path, Some(&psla_path), true).unwrap();
        assert!(loaded.model.has_lora());
        assert!(loaded.lora_notice.is_none());
        assert_eq!(SummarySource::LocalLlmLora.tag(), "[Local 52M LLM + LoRA]");

        // Mismatched adapter with explicit --lora-path surfaces a clear notice and keeps base model.
        let mut wrong_cfg = cfg;
        wrong_cfg.n_layers = 4;
        let wrong_adapter = LoraAdapter::new_for_model(&wrong_cfg, 4, 8.0, 2).unwrap();
        let wrong_psla_path = dir.path().join("wrong.psla");
        std::fs::write(&wrong_psla_path, encode_psla(&wrong_adapter)).unwrap();

        let loaded_wrong =
            llm_runtime::load_model_from_path(&pslm_path, Some(&wrong_psla_path), true).unwrap();
        assert!(!loaded_wrong.model.has_lora());
        let notice = loaded_wrong
            .lora_notice
            .as_deref()
            .expect("explicit mismatched --lora-path must surface a notice");
        assert!(
            notice.contains("incompatible"),
            "unexpected notice: {notice}"
        );

        // Auto-discovered missing default adapter stays silent.
        let missing_psla = dir.path().join("does-not-exist.psla");
        let loaded_missing =
            llm_runtime::load_model_from_path(&pslm_path, Some(&missing_psla), false).unwrap();
        assert!(!loaded_missing.model.has_lora());
        assert!(loaded_missing.lora_notice.is_none());

        // Auto-discovered corrupt or incompatible adapter surfaces a notice.
        let corrupt_psla = dir.path().join("corrupt.psla");
        std::fs::write(&corrupt_psla, b"not-a-valid-psla").unwrap();
        let loaded_corrupt =
            llm_runtime::load_model_from_path(&pslm_path, Some(&corrupt_psla), false).unwrap();
        assert!(!loaded_corrupt.model.has_lora());
        let corrupt_notice = loaded_corrupt
            .lora_notice
            .as_deref()
            .expect("corrupt auto-discovered .psla must surface a notice");
        assert!(
            corrupt_notice.contains("cached LoRA adapter"),
            "unexpected notice: {corrupt_notice}"
        );

        let loaded_auto_wrong =
            llm_runtime::load_model_from_path(&pslm_path, Some(&wrong_psla_path), false).unwrap();
        assert!(!loaded_auto_wrong.model.has_lora());
        let auto_wrong_notice = loaded_auto_wrong
            .lora_notice
            .as_deref()
            .expect("incompatible auto-discovered .psla must surface a notice");
        assert!(
            auto_wrong_notice.contains("incompatible"),
            "unexpected notice: {auto_wrong_notice}"
        );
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

        let mut state = ResultsState::from_imported_data_with_llm_config(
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
            ResultsState::start_analysis_static(detail_view, query, state.total_db_time_ms);
            ResultsState::update_analysis_static(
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
                .draw(|f| {
                    ResultsState::render_analysis_insights_tab_static(
                        f,
                        f.area(),
                        query,
                        detail_view,
                    )
                })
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
        let mut state = ResultsState::from_imported_data_with_llm_config(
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
            ResultsState::start_analysis_static(detail_view, query, state.total_db_time_ms);
            ResultsState::update_analysis_static(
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
                .draw(|f| {
                    ResultsState::render_analysis_insights_tab_static(
                        f,
                        f.area(),
                        query,
                        detail_view,
                    )
                })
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
        ResultsState::start_analysis_static(&mut detail_view, query, state.total_db_time_ms);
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
}
