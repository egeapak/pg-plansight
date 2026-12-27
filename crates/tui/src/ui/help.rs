//! The `?` popup: every key of the results screens.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

type Section = (&'static str, &'static [(&'static str, &'static str)]);

const LEFT: &[Section] = &[
    (
        "Query list",
        &[
            ("Up/Down", "select or scroll"),
            ("PgUp/PgDn", "move faster"),
            ("Tab", "next pane"),
            ("Left/Right", "scroll the plan"),
            ("Enter", "open the query"),
            ("/", "search"),
            ("[ ]", "one-hour window"),
            ("r", "reset filters"),
        ],
    ),
    (
        "Open query",
        &[
            ("1-5", "analysis views"),
            ("Tab", "next pane"),
            ("Arrows, PgUp/PgDn", "scroll the pane"),
            ("Esc", "back to the list"),
        ],
    ),
];

const RIGHT: &[Section] = &[
    (
        "Sort (again to reverse)",
        &[
            ("c / t", "count / total time"),
            ("m / p", "mean / p99"),
            ("n / x", "min / max"),
            ("s", "standard deviation"),
            ("b", "SLO breaches"),
            ("d", "change (diff mode)"),
        ],
    ),
    (
        "Copy and save",
        &[
            ("Ctrl+S", "copy the SQL"),
            ("Ctrl+E", "copy the plan"),
            ("w", "save SQL and plan"),
            ("Ctrl+X", "export all (list)"),
        ],
    ),
    ("General", &[("?", "this help"), ("q", "quit")]),
];

const SEARCH: &str = "Search: words, and db: table: idx: node:\"Seq Scan\" sev:high \
                      mean>100 p99>500 calls>10 slo:true changed:true";

/// Draw the popup over `area`. `notices` are the problems of this run; they
/// come first because the header only shows how many there are.
pub fn render(f: &mut Frame, area: Rect, notices: &[String], scroll: &mut u16) {
    let width = area.width.min(78);
    let inner_width = width.saturating_sub(2).max(1) as usize;
    let mut lines: Vec<Line> = Vec::new();
    for notice in notices {
        let text = format!("! {notice}");
        lines.extend(
            textwrap::wrap(&text, inner_width).into_iter().map(|line| {
                Line::from(line.into_owned()).style(Style::default().fg(Color::Yellow))
            }),
        );
    }
    if !lines.is_empty() {
        lines.push(Line::default());
    }

    let (left, right) = (section_lines(LEFT), section_lines(RIGHT));
    let column = inner_width / 2;
    for row in 0..left.len().max(right.len()) {
        let mut spans = left.get(row).cloned().unwrap_or_default().spans;
        let used: usize = spans.iter().map(Span::width).sum();
        spans.push(Span::raw(" ".repeat(column.saturating_sub(used))));
        spans.extend(right.get(row).cloned().unwrap_or_default().spans);
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    for line in textwrap::wrap(SEARCH, inner_width) {
        lines.push(Line::from(line.into_owned()));
    }

    let line_count = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let height = line_count.saturating_add(2).min(area.height);
    let [popup] = Layout::vertical([Constraint::Length(height)])
        .flex(ratatui::layout::Flex::Center)
        .areas(area);
    let [popup] = Layout::horizontal([Constraint::Length(width)])
        .flex(ratatui::layout::Flex::Center)
        .areas(popup);
    let hidden = line_count.saturating_sub(height.saturating_sub(2));
    *scroll = (*scroll).min(hidden);
    let title = if hidden > 0 {
        "Help (Up/Down to scroll, ? or Esc to close)"
    } else {
        "Help (? or Esc to close)"
    };
    let accent = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((*scroll, 0))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(title)
                    .border_style(accent),
            ),
        popup,
    );
}

fn section_lines(sections: &[Section]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, (title, keys)) in sections.iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            *title,
            Style::default().add_modifier(Modifier::BOLD),
        )));
        for (key, action) in *keys {
            lines.push(Line::from(vec![
                Span::styled(format!(" {key:<11}"), Style::default().fg(Color::Cyan)),
                Span::raw(format!(" {action}")),
            ]));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_fits_on_80x24() {
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut scroll = 0;
        terminal
            .draw(|f| render(f, f.area(), &[], &mut scroll))
            .unwrap();
        let screen = terminal.backend().to_string();
        assert!(!screen.contains("to scroll"), "{screen}");
        let keys = LEFT.iter().chain(RIGHT).flat_map(|(_, keys)| *keys);
        for (key, action) in keys {
            assert!(screen.contains(key), "{key}: {screen}");
            assert!(screen.contains(action), "{action}: {screen}");
        }
    }
}
