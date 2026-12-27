//! The detail view of one query: its layout and its keys.

use super::highlight::SqlHighlighter;
use super::histogram::render_histogram;
use super::tabs::{render_analysis_tabs, render_selected_analysis};
use super::widgets::{SIDE_BY_SIDE_WIDTH, header_height, render_header_line, render_status_bar};
use super::{ResultsState, ViewMode};
use crate::ui::app::StateChange;
use crate::ui::state::query_detail_view::{AnalysisTab, DetailPane, QueryDetailView};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pg_plansight_core::ProcessedQuery;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

pub(super) fn render_detail_view(
    f: &mut Frame,
    area: Rect,
    query: &ProcessedQuery,
    detail_view: &mut QueryDetailView,
    highlighter: &mut SqlHighlighter,
    notification: Option<(&str, bool)>,
) {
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

    render_seen_header(f, main_chunks[0], query);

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
            render_query_text(f, chunks[0], query, detail_view, highlighter);
        } else {
            render_ascii_plan_graph(f, chunks[0], query, detail_view);
        }
        render_analysis_tabs(f, chunks[1], detail_view);
        render_selected_analysis(f, chunks[2], query, detail_view);
    } else {
        let content_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(content);

        // Left column: query (top) and statistics (bottom)
        render_left_column(f, content_chunks[0], query, detail_view, highlighter);

        // Right column: plan (top) and histogram (bottom)
        render_right_column(f, content_chunks[1], query, detail_view);
    }

    // Status bar
    let hotkeys = vec![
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
    ];
    render_status_bar(f, main_chunks[2], notification, hotkeys);
}

/// Title of a detail pane, marked when the arrow keys scroll it.
pub(super) fn pane_title(name: &str, pane: DetailPane, detail_view: &QueryDetailView) -> String {
    if detail_view.focused_pane == pane {
        format!("{name} [focus]")
    } else {
        name.to_string()
    }
}

fn render_seen_header(f: &mut Frame, area: Rect, query: &ProcessedQuery) {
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
    render_header_line(f, area, Line::from(Span::styled(header_text, style)));
}

fn render_left_column(
    f: &mut Frame,
    area: Rect,
    query: &ProcessedQuery,
    detail_view: &mut QueryDetailView,
    highlighter: &mut SqlHighlighter,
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
    render_query_text(f, left_chunks[0], query, detail_view, highlighter);

    // Analysis tabs
    render_analysis_tabs(f, left_chunks[1], detail_view);

    // Selected analysis content
    render_selected_analysis(f, left_chunks[2], query, detail_view);
}

fn render_query_text(
    f: &mut Frame,
    area: Rect,
    query: &ProcessedQuery,
    detail_view: &mut QueryDetailView,
    highlighter: &mut SqlHighlighter,
) {
    let highlighted_text = highlighter.highlight(&query.representative_plan.formatted_query);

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
                .title(pane_title("Query Text", DetailPane::Query, detail_view))
                .border_style(Style::default().fg(Color::Blue))
                .title_style(
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD),
                ),
        )
        .style(Style::default().bg(highlighter.background()))
        .wrap(ratatui::widgets::Wrap { trim: false })
        .scroll((detail_view.query_scroll, 0));
    f.render_widget(query_text, area);
}

fn render_right_column(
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
    render_ascii_plan_graph(f, right_chunks[0], query, detail_view);

    // Histogram (bottom half)
    render_histogram(f, right_chunks[1], query);
}

fn render_ascii_plan_graph(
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
                .title(pane_title("Plan Tree", DetailPane::Plan, detail_view))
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

impl ResultsState {
    pub(super) fn process_detail_key(&mut self, fp: &str, key_event: KeyEvent) -> StateChange {
        // Handle Ctrl+S and Ctrl+E for clipboard operations
        if key_event.modifiers.contains(KeyModifiers::CONTROL) {
            match key_event.code {
                KeyCode::Char('s') => {
                    if let Some(query) = self.hydrate_query(fp) {
                        let sql = query.representative_plan.formatted_query.clone();
                        self.copy_with_feedback(sql, "SQL");
                    }
                    return StateChange::Keep;
                }
                KeyCode::Char('e') => {
                    if let Some(query) = self.hydrate_query(fp) {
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
                self.save_query(fp);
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
    }
}
