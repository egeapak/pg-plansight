//! The execution frequency chart of the detail view.

use pg_plansight_core::ProcessedQuery;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Axis, Block, Borders, Chart, Dataset, GraphType, Paragraph},
};

pub(super) fn render_histogram(f: &mut Frame, area: Rect, query: &ProcessedQuery) {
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
