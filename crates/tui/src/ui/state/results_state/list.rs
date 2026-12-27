//! The query list: the table, the details of the selected query, and the keys.

use super::widgets::{
    SIDE_BY_SIDE_WIDTH, borrow_text, header_height, render_header_line, render_status_bar,
};
use super::{FocusedPane, ResultsState, SortOrder};
use crate::ui::app::StateChange;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pg_plansight_core::UNKNOWN_DATABASE;
use pg_plansight_storage::{QueryFilter, QueryListItem};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};

/// The query text needs about this many columns to tell two queries apart, so
/// less important columns give way until it has them.
const MIN_QUERY_WIDTH: u16 = 30;

/// One numeric column of the query table.
pub(super) struct StatColumn {
    pub(super) title: &'static str,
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
pub(super) fn visible_stat_columns(available: u16, sorted: SortOrder) -> Vec<&'static StatColumn> {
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

impl ResultsState {
    pub(super) fn render_results_screen(&mut self, f: &mut Frame, area: Rect) {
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

    fn render_list_status(&self, f: &mut Frame, area: Rect) {
        render_status_bar(
            f,
            area,
            self.active_notification(),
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
        );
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
        render_header_line(f, area, Line::from(spans));
    }

    pub(super) fn render_queries_table(&mut self, f: &mut Frame, area: Rect) {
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
            let highlighted_text = self.highlighter.highlight(&formatted_query);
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
                .style(Style::default().bg(self.highlighter.background()))
                .wrap(ratatui::widgets::Wrap { trim: false })
                .scroll((self.query_scroll, 0));
            f.render_widget(query_text, chunks[1]);

            // Plan details (show the plan from the slowest execution).
            // Build the paragraph from a borrowed view of the cached plan text
            // rather than deep-cloning the entire `Text` every frame. This must
            // happen after the `&mut self` `highlight` call above so the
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
                .style(Style::default().bg(self.highlighter.background()))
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
    pub(super) fn database_column_width(&self) -> Option<u16> {
        self.cached_database_width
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

    pub(super) fn process_list_key(&mut self, key_event: KeyEvent) -> StateChange {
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
}
