//! The analysis tabs of the detail view.

use super::detail::pane_title;
use crate::ui::state::query_detail_view::{
    AnalysisStatus, AnalysisTab, DetailPane, QueryDetailView, SummarySource, SummaryStatus,
};
use pg_plansight_core::ProcessedQuery;
use pg_plansight_core::analysis::Severity;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

pub(super) fn render_analysis_tabs(f: &mut Frame, area: Rect, detail_view: &QueryDetailView) {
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
                .title(pane_title(
                    "Analysis Views",
                    DetailPane::Analysis,
                    detail_view,
                ))
                .border_style(Style::default().fg(Color::Cyan)),
        );
    }
    f.render_widget(tabs_widget, area);
}

pub(super) fn render_selected_analysis(
    f: &mut Frame,
    area: Rect,
    query: &ProcessedQuery,
    detail_view: &mut QueryDetailView,
) {
    match detail_view.selected_tab {
        AnalysisTab::Statistics => render_statistics(f, area, query),
        AnalysisTab::Complexity => render_complexity_analysis(f, area, query, detail_view),
        AnalysisTab::Metadata => render_metadata_analysis(f, area, query, detail_view),
        AnalysisTab::Regression => render_regression_analysis(f, area, query, detail_view),
        AnalysisTab::AnalysisInsights => render_analysis_insights_tab(f, area, query, detail_view),
    }
}

fn render_statistics(f: &mut Frame, area: Rect, query: &ProcessedQuery) {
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

fn render_complexity_analysis(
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

fn render_metadata_analysis(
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

fn render_regression_analysis(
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

pub(super) fn render_analysis_insights_tab(
    f: &mut Frame,
    area: Rect,
    query: &ProcessedQuery,
    detail_view: &mut QueryDetailView,
) {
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
            let generating_tag = if super::llm::loaded_model_has_lora() {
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
                let (sev_label, sev_color) = severity_badge(&finding.severity);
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
                            Span::styled(wrapped.into_owned(), Style::default().fg(Color::Gray)),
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
