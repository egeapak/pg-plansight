//! SQL syntax highlighting.

use hashbrown::HashMap;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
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

pub(super) struct SqlHighlighter {
    syntax_set: SyntaxSet,
    theme_set: ThemeSet,
    cache: HashMap<String, Text<'static>>,
}

impl SqlHighlighter {
    pub(super) fn new() -> Self {
        Self {
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme_set: ThemeSet::load_defaults(),
            cache: HashMap::new(),
        }
    }

    /// Highlighted SQL, colored once per query text.
    pub(super) fn highlight(&mut self, sql: &str) -> Text<'static> {
        // Check cache first
        if let Some(cached) = self.cache.get(sql) {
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
        if self.cache.len() < 100 {
            self.cache.insert(sql.to_string(), text.clone());
        }

        text
    }

    /// The background color of the highlighting theme.
    pub(super) fn background(&self) -> Color {
        let theme = &self.theme_set.themes["base16-ocean.dark"];

        // Convert syntect Color to ratatui Color
        if let Some(bg_color) = theme.settings.background {
            Color::Rgb(bg_color.r, bg_color.g, bg_color.b)
        } else {
            // Fallback to a dark background if theme doesn't specify one
            Color::Rgb(46, 52, 64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
