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
    /// `'…'`, where a backslash escapes only in the `E'…'` form.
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
#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct SqlScanner {
    position: usize,
    context: Context,
}

impl SqlScanner {
    /// Whether `sql` ends inside a literal, a quoted identifier or a block
    /// comment. `sql` must start with the text of the previous call, and each
    /// call must end at a line end, so that no token is split.
    pub(super) fn is_open(&mut self, sql: &str) -> bool {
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
        match &mut self.context {
            Context::Code => match rest[0] {
                b'\'' => {
                    let is_escape_prefix = at > 0
                        && matches!(bytes[at - 1], b'e' | b'E')
                        && !is_word_end(bytes, at - 1);
                    self.context = Context::String {
                        backslash: is_escape_prefix,
                    };
                }
                b'"' => self.context = Context::Identifier,
                b'-' if rest.starts_with(b"--") => {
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
                b'\'' => self.context = Context::Code,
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
