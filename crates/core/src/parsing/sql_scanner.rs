//! Tells whether a piece of SQL ends inside a literal, a quoted identifier or a
//! block comment.
//!
//! The log format gives no other way to separate the query from the section
//! after it: every continuation line starts with the same single tab.

use std::ops::Range;

/// What the scanner is inside of.
#[derive(Debug, Clone, PartialEq, Default)]
enum Context {
    #[default]
    Code,
    /// `'…'`, and whether a backslash escapes the next character.
    String { backslash: bool },
    /// `"…"`
    Identifier,
    /// `$tag$…$tag$`, with the position of the opening tag in the text.
    DollarString(Range<usize>),
    /// `/* … */`, which nests in PostgreSQL.
    BlockComment { depth: usize },
}

/// A scanner over text that only grows. It continues where it stopped, so that
/// repeated questions about a long query stay linear in total.
///
/// The log does not tell whether the server ran the query with
/// `standard_conforming_strings` on or off, and the two settings read `'\'` in
/// different ways. So the scanner reads the text both ways.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct SqlScanner {
    standard: Reading,
    legacy: Reading,
}

impl Default for SqlScanner {
    fn default() -> Self {
        Self {
            standard: Reading::default(),
            legacy: Reading {
                backslash_in_plain_strings: true,
                ..Reading::default()
            },
        }
    }
}

impl SqlScanner {
    /// Whether `sql` ends inside a literal, a quoted identifier or a block
    /// comment, whatever the value of `standard_conforming_strings` is. A
    /// complete statement is never open.
    ///
    /// `sql` must start with the text of the previous call, and each call must
    /// end at a line end, so that no token is split.
    pub(super) fn is_open(&mut self, sql: &str) -> bool {
        self.standard.is_open(sql) && self.legacy.is_open(sql)
    }
}

/// A closed string, which a further `'…'` part can continue. PostgreSQL allows
/// this when only whitespace and line comments with at least one line break are
/// between the parts.
#[derive(Debug, Clone, PartialEq)]
struct ClosedString {
    backslash: bool,
    line_break: bool,
}

/// The scanner state for one value of `standard_conforming_strings`.
#[derive(Debug, Clone, PartialEq, Default)]
struct Reading {
    position: usize,
    context: Context,
    closed_string: Option<ClosedString>,
    /// `standard_conforming_strings = off`
    backslash_in_plain_strings: bool,
}

impl Reading {
    fn is_open(&mut self, sql: &str) -> bool {
        let bytes = sql.as_bytes();
        let mut at = self.position.min(bytes.len());
        while at < bytes.len() {
            at = self.step(bytes, at);
        }
        self.position = bytes.len();
        self.context != Context::Code
    }

    /// Consume one token at `at` and return the position after it.
    fn step(&mut self, bytes: &[u8], at: usize) -> usize {
        let rest = &bytes[at..];
        let closed_string = self.closed_string.take();
        match &mut self.context {
            Context::Code => match rest[0] {
                b if b.is_ascii_whitespace() => {
                    self.closed_string = closed_string.map(|string| ClosedString {
                        line_break: string.line_break || matches!(b, b'\n' | b'\r'),
                        ..string
                    });
                }
                b'\'' => {
                    let continued = closed_string.filter(|string| string.line_break);
                    let is_escape_prefix = at > 0
                        && matches!(bytes[at - 1], b'e' | b'E')
                        && !is_word_end(bytes, at - 1);
                    self.context = Context::String {
                        // A continued string keeps the type of its first part.
                        backslash: continued.map_or(
                            is_escape_prefix || self.backslash_in_plain_strings,
                            |string| string.backslash,
                        ),
                    };
                }
                b'"' => self.context = Context::Identifier,
                b'-' if rest.starts_with(b"--") => {
                    self.closed_string = closed_string;
                    return rest
                        .iter()
                        .position(|&b| b == b'\n')
                        .map_or(bytes.len(), |end| at + end);
                }
                b'/' if rest.starts_with(b"/*") => {
                    self.context = Context::BlockComment { depth: 1 };
                    return at + 2;
                }
                b'$' if !is_word_end(bytes, at) => {
                    if let Some(len) = dollar_tag_len(rest) {
                        self.context = Context::DollarString(at..at + len);
                        return at + len;
                    }
                }
                _ => {}
            },
            Context::String { backslash } => match rest[0] {
                b'\\' if *backslash => return at + 2,
                b'\'' if rest.starts_with(b"''") => return at + 2,
                b'\'' => {
                    self.closed_string = Some(ClosedString {
                        backslash: *backslash,
                        line_break: false,
                    });
                    self.context = Context::Code;
                }
                _ => {}
            },
            // A doubled quote closes and reopens the identifier.
            Context::Identifier => {
                if rest[0] == b'"' {
                    self.context = Context::Code;
                }
            }
            Context::DollarString(tag) => {
                let len = tag.len();
                if rest[0] == b'$' && rest.starts_with(&bytes[tag.clone()]) {
                    self.context = Context::Code;
                    return at + len;
                }
            }
            Context::BlockComment { depth } => {
                if rest.starts_with(b"/*") {
                    *depth += 1;
                    return at + 2;
                }
                if rest.starts_with(b"*/") {
                    *depth -= 1;
                    if *depth == 0 {
                        self.context = Context::Code;
                    }
                    return at + 2;
                }
            }
        }
        at + 1
    }
}

/// Whether the byte before `at` belongs to a word, as in `a$b$` or `type'x'`.
fn is_word_end(bytes: &[u8], at: usize) -> bool {
    at > 0 && is_word_byte(bytes[at - 1])
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii()
}

/// Length of a `$$` or `$tag$` opener. `$1` is a parameter, not a tag.
fn dollar_tag_len(rest: &[u8]) -> Option<usize> {
    let end = 1 + rest[1..].iter().position(|&b| b == b'$')?;
    let tag = &rest[1..end];
    let valid =
        tag.first().is_none_or(|b| !b.is_ascii_digit()) && tag.iter().all(|&b| is_word_byte(b));
    valid.then_some(end + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_and_closed_sql() {
        for (sql, open) in [
            ("SELECT 1", false),
            ("SELECT '", true),
            ("SELECT 'it''s", true),
            ("SELECT 'it''s'", false),
            (r"SELECT 'a\'", false),
            // Closed when standard_conforming_strings is off.
            (r"SELECT 'a\'b'", false),
            (r"SELECT 'a\\'", false),
            (r"SELECT 'a\\b", true),
            // A continued string keeps the escapes of its first part.
            ("SELECT E'a'\n'b\\'", true),
            ("SELECT E'a'\n'b\\'c'", false),
            ("SELECT E'a' -- it's\n  -- x\n\t'b\\'c'", false),
            ("SELECT E'a'\n'b'\n'c\\'", true),
            ("SELECT E'a'\n, 'b\\'", false),
            ("SELECT E'a' /* x\n */ 'b\\'", false),
            (r"SELECT E'a\'", true),
            (r"SELECT E'a\' ''b'", false),
            ("SELECT DATE'2024-01-01'", false),
            (r"SELECT 1 AS type'\'", false),
            ("SELECT \"a'b\"", false),
            ("SELECT \"a", true),
            ("SELECT 1 -- it's", false),
            ("SELECT 1 -- it's\n, '", true),
            ("SELECT /* it's */ 1", false),
            ("SELECT /* a /* b */", true),
            ("SELECT /* a /* b */ */ 1", false),
            ("SELECT $$ it's", true),
            ("SELECT $$ it's $$", false),
            ("SELECT $q$ $$ $x$", true),
            ("SELECT $q$ $$ $q$", false),
            ("SELECT $1, $2", false),
            ("SELECT a$b$ FROM t", false),
            ("SELECT 'é' || $é$ ' $é$", false),
        ] {
            assert_eq!(SqlScanner::default().is_open(sql), open, "{sql}");

            // Scanning line by line gives the same answer.
            let mut scanner = SqlScanner::default();
            let ends = sql.match_indices('\n').map(|(i, _)| i).chain([sql.len()]);
            let answers: Vec<bool> = ends.map(|end| scanner.is_open(&sql[..end])).collect();
            assert_eq!(answers.last(), Some(&open), "{sql}");
        }
    }
}
