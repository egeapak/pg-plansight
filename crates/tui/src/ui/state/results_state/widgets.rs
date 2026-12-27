//! Small widgets that the list view and the detail view share.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph},
};

/// Type alias for hotkey group: (title, color, vec of (key, description) tuples)
pub(super) type HotkeyGroup<'a> = (&'a str, Color, Vec<(&'a str, &'a str)>);

/// Below this width, panes are stacked instead of placed side by side.
pub(super) const SIDE_BY_SIDE_WIDTH: u16 = 120;

/// Below this height, the header has no border and takes one line.
const TALL_HEIGHT: u16 = 30;

pub(super) fn header_height(area: Rect) -> u16 {
    if area.height < TALL_HEIGHT { 1 } else { 3 }
}

/// Build a borrowed view of a cached [`Text`] so it can be handed to a
/// [`Paragraph`] without deep-cloning it. Each span borrows its string data
/// (`Cow::Borrowed`) from `text`, so no owned `String` is allocated on the
/// per-frame cache-hit path — only the lightweight line/span structure is
/// rebuilt. Styles and alignment are preserved, so the rendered output is
/// identical to cloning the `Text`.
pub(super) fn borrow_text<'a>(text: &'a Text<'a>) -> Text<'a> {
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
        if create_hotkey_line(fitting.clone()).width() > width as usize {
            fitting.pop();
        }
    }
    create_hotkey_line(fitting)
}

pub(super) fn render_header_line(f: &mut Frame, area: Rect, line: Line) {
    let mut header = Paragraph::new(line).alignment(ratatui::layout::Alignment::Center);
    if area.height >= 3 {
        header = header.block(Block::default().borders(Borders::ALL));
    }
    f.render_widget(header, area);
}

/// The bottom line of a view: the active notification, or the main keys.
pub(super) fn render_status_bar(
    f: &mut Frame,
    area: Rect,
    notification: Option<(&str, bool)>,
    hotkeys: Vec<HotkeyGroup>,
) {
    let (title, line) = match notification {
        Some((message, is_error)) => {
            let color = if is_error { Color::Red } else { Color::Green };
            let style = Style::default().fg(color).add_modifier(Modifier::BOLD);
            (
                "Status",
                Line::from(Span::styled(message.to_string(), style)),
            )
        }
        None => (
            "Controls",
            fit_hotkeys(hotkeys, area.width.saturating_sub(2)),
        ),
    };
    let status = Paragraph::new(line).block(Block::default().borders(Borders::ALL).title(title));
    f.render_widget(status, area);
}
