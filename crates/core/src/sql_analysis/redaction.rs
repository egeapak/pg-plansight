//! Remove literal values from SQL text that leaves the machine.

use super::guarded_parse::parse_statements;
use super::metadata::QueryMetadata;
use crate::UNKNOWN_DATABASE;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer, Whitespace};
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

/// Return `sql` with every literal value removed, or `None` when that cannot be
/// guaranteed.
///
/// The input is normalized text, so most literals are `$n` placeholders already.
/// Some are not: the normalizer stops at a parameter limit, keeps function bodies
/// and column numbers (`ORDER BY 2`), and returns raw SQL when the statement does
/// not parse. This function therefore does not trust the text. It looks at every
/// token, replaces each remaining string with `'?'` and each number with `0`, and
/// drops comments.
///
/// Column numbers become `0` too, so two query groups can have the same redacted
/// text. Their fingerprints still differ.
///
/// SQL that does not parse returns `None`. So does SQL in which a PostgreSQL server
/// can find a string or a comment where the parser reads names and operators. This
/// depends on `standard_conforming_strings` (see [`redact_normalized_sql`]), and the
/// parser also misses a comment right after some operators (`||--`).
///
/// Redacting text that is already redacted returns it unchanged.
pub fn redact_sql(sql: &str) -> Option<String> {
    if parse_statements(sql).ok()?.is_empty() {
        return None;
    }
    if may_print_a_literal(sql) {
        return None;
    }
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize().ok()?;

    let mut out = String::with_capacity(sql.len());
    for token in &tokens {
        match token {
            Token::Number(..) => out.push('0'),
            token if is_string(token) => out.push_str("'?'"),
            Token::Whitespace(
                Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_),
            ) => out.push(' '),
            Token::Placeholder(name) if !is_numbered_placeholder(name) => return None,
            Token::CopyData { .. } | Token::Char(_) => return None,
            // Identifiers, keywords, operators and punctuation.
            other => out.push_str(&other.to_string()),
        }
    }
    Some(out)
}

/// Like [`redact_sql`], but also checks the statement that `normalized` was made
/// from.
///
/// With `standard_conforming_strings = off`, a backslash escapes a quote, and the
/// parser does not know the setting. It then reads the text after the quote as SQL,
/// so a part of the string can become an alias in the normalized text, where it no
/// longer looks like a literal. The original text still shows this.
///
/// Pass an empty `original` when it is not known: then only `normalized` is checked.
pub fn redact_normalized_sql(normalized: &str, original: &str) -> Option<String> {
    if may_print_a_literal(original) {
        return None;
    }
    redact_sql(normalized)
}

/// The extension cuts captured SQL at 1024 bytes, or up to 3 bytes earlier to keep
/// whole characters. A text this long may have lost its last quote.
const MAY_BE_CUT_BYTES: usize = 1021;

/// Whether a name or an operator that `sqlparser` finds in `sql` is, for a PostgreSQL
/// server, part of a string or a comment.
///
/// The two do not always agree. `sqlparser` reads `||--` as one operator, drops the
/// character after `&>`, and does not know `standard_conforming_strings`. So this
/// compares its tokens with [`literals`], which follows the rules of PostgreSQL.
fn may_print_a_literal(sql: &str) -> bool {
    let Ok(tokens) = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location() else {
        return true;
    };
    let Some(printed) = printed_ranges(sql, &tokens) else {
        return true;
    };
    let standard = literals(sql, false);
    if !standard.complete || overlap(&printed, &standard.ranges) {
        return true;
    }
    if !sql.contains('\\') {
        return false;
    }
    // Most statements with a backslash before a quote have only one reading.
    // `LIKE 'a\_' ESCAPE '\'` has an open string at the end when a backslash escapes
    // the quote, so no server ran it that way.
    let escaped = literals(sql, true);
    (escaped.complete || sql.len() >= MAY_BE_CUT_BYTES) && overlap(&printed, &escaped.ranges)
}

/// The places in `sql` of the tokens that [`redact_sql`] prints as they are, or `None`
/// when the locations of the tokens do not fit the text.
fn printed_ranges(sql: &str, tokens: &[TokenWithSpan]) -> Option<Vec<Range<usize>>> {
    // `sqlparser` counts lines and characters, not bytes.
    let mut chars = sql.char_indices();
    let (mut line, mut column) = (1, 1);
    let mut starts = Vec::with_capacity(tokens.len() + 1);
    for token in tokens {
        let start = token.span.start;
        while (line, column) < (start.line, start.column) {
            if chars.next()?.1 == '\n' {
                (line, column) = (line + 1, 1);
            } else {
                column += 1;
            }
        }
        starts.push(chars.offset());
    }
    starts.push(sql.len());

    let mut ranges = Vec::new();
    for (token, place) in tokens.iter().zip(starts.windows(2)) {
        let range = place[0]..place[1];
        match &token.token {
            Token::Whitespace(_) | Token::Number(..) => continue,
            token if is_string(token) => continue,
            Token::Word(word) if word.quote_style.is_none() && sql[range.clone()] != word.value => {
                return None;
            }
            _ => ranges.push(range),
        }
    }
    Some(ranges)
}

/// Whether a range of `a` has a byte in common with one of `b`. Both are in order.
fn overlap(a: &[Range<usize>], b: &[Range<usize>]) -> bool {
    let mut b = b.iter().peekable();
    a.iter().any(|a| {
        while b.next_if(|b| b.end <= a.start).is_some() {}
        b.peek().is_some_and(|b| b.start < a.end)
    })
}

struct Literals {
    /// The strings and comments, in order.
    ranges: Vec<Range<usize>>,
    /// Whether each of them has an end, and each quoted name too.
    complete: bool,
}

/// Find the strings and comments of `sql` as PostgreSQL does. With `escapes`, a
/// backslash escapes the next character in every string
/// (`standard_conforming_strings = off`), otherwise only in `E'...'`.
fn literals(sql: &str, escapes: bool) -> Literals {
    let bytes = sql.as_bytes();
    let mut ranges = Vec::new();
    let mut at = 0;
    // Start of the name or keyword that ends at `at`.
    let mut name: Option<usize> = None;
    while at < bytes.len() {
        let rest = &bytes[at..];
        let prefix = name.take().map(|start| &bytes[start..at]);
        let length = match rest[0] {
            b'\'' => match prefix {
                // Bit strings have no escapes and no doubled quotes: `x'1F'`.
                Some(b"x" | b"X" | b"b" | b"B") => find(&rest[1..], b"'").map(|end| end + 2),
                Some(b"e" | b"E") => string_length(rest, true),
                _ => string_length(rest, escapes),
            },
            // `""` in a name reads as two names, which end at the same place.
            b'"' => match find(&rest[1..], b"\"") {
                Some(end) => {
                    at += end + 2;
                    continue;
                }
                None => None,
            },
            b'-' if rest.starts_with(b"--") => Some(line_length(rest)),
            b'/' if rest.starts_with(b"/*") => comment_length(rest),
            // A `$` in a name, as in `a$b$c`, does not start a string.
            b'$' if prefix.is_none() && dollar_tag(rest).is_some() => dollar_tag(rest)
                .and_then(|tag| find(&rest[tag.len()..], tag).map(|end| end + 2 * tag.len())),
            b => {
                let continues = prefix.is_some() && (b == b'$' || b.is_ascii_digit());
                // A number is not a name: `1$a$` is a number and the start of a string.
                if continues || (is_name_byte(b) && !b.is_ascii_digit()) {
                    name = Some(at - prefix.map_or(0, <[u8]>::len));
                }
                at += 1;
                continue;
            }
        };
        ranges.push(at..length.map_or(bytes.len(), |length| at + length));
        match length {
            Some(length) => at += length,
            None => {
                return Literals {
                    ranges,
                    complete: false,
                };
            }
        }
    }
    Literals {
        ranges,
        complete: true,
    }
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

fn find(text: &[u8], end: &[u8]) -> Option<usize> {
    text.windows(end.len()).position(|w| w == end)
}

/// Length of the string at the start of `text`. A doubled quote reads as two strings,
/// which end at the same place.
fn string_length(text: &[u8], escapes: bool) -> Option<usize> {
    let mut at = 1;
    loop {
        match text.get(at)? {
            b'\\' if escapes => at += 2,
            b'\'' => {
                at += 1;
                match next_part(&text[at..]) {
                    Some(gap) => at += gap + 1,
                    None => return Some(at),
                }
            }
            _ => at += 1,
        }
    }
}

/// Distance to the next part of a string, which is the next quote or follows on another
/// line. All parts read a backslash in the same way: `E'a'\n'b\'c'` is one string.
fn next_part(text: &[u8]) -> Option<usize> {
    let mut at = 0;
    let mut new_line = false;
    loop {
        match text.get(at)? {
            b'\'' => return (at == 0 || new_line).then_some(at),
            b'\n' | b'\r' => new_line = true,
            b' ' | b'\t' | 0x0b | 0x0c => {}
            b'-' if text[at..].starts_with(b"--") => {
                at += line_length(&text[at..]);
                continue;
            }
            _ => return None,
        }
        at += 1;
    }
}

/// Length of `text` up to the end of its first line.
fn line_length(text: &[u8]) -> usize {
    text.iter()
        .position(|b| matches!(b, b'\n' | b'\r'))
        .unwrap_or(text.len())
}

/// Length of the comment at the start of `text`. PostgreSQL nests comments.
fn comment_length(text: &[u8]) -> Option<usize> {
    let mut depth = 0;
    let mut at = 0;
    loop {
        match text.get(at..at + 2)? {
            b"/*" => {
                depth += 1;
                at += 2;
            }
            b"*/" => {
                depth -= 1;
                at += 2;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => at += 1,
        }
    }
}

/// `$$` or `$tag$` at the start of `text`.
fn dollar_tag(text: &[u8]) -> Option<&[u8]> {
    let end = 1 + text[1..].iter().position(|&b| !is_name_byte(b))?;
    (text[end] == b'$' && !text[1].is_ascii_digit()).then(|| &text[..=end])
}

fn is_string(token: &Token) -> bool {
    matches!(
        token,
        Token::SingleQuotedString(_)
            | Token::DoubleQuotedString(_)
            | Token::TripleSingleQuotedString(_)
            | Token::TripleDoubleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::DoubleQuotedByteStringLiteral(_)
            | Token::TripleSingleQuotedByteStringLiteral(_)
            | Token::TripleDoubleQuotedByteStringLiteral(_)
            | Token::SingleQuotedRawStringLiteral(_)
            | Token::DoubleQuotedRawStringLiteral(_)
            | Token::TripleSingleQuotedRawStringLiteral(_)
            | Token::TripleDoubleQuotedRawStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::QuoteDelimitedStringLiteral(_)
            | Token::NationalQuoteDelimitedStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_)
    )
}

/// Neutral names for the databases of a redacted file: `database_1`, `database_2`
/// and so on, in the order of the real names. The names must stay different,
/// because the same statement in two databases is two query groups.
///
/// [`UNKNOWN_DATABASE`] and the empty name say nothing about the server and are
/// kept. Renaming the result again gives the same names.
pub fn database_aliases<'a>(names: impl IntoIterator<Item = &'a str>) -> HashMap<String, String> {
    // By length first, so that `database_10` comes after `database_2`.
    let names: BTreeSet<(usize, &str)> = names
        .into_iter()
        .filter(|name| !name.is_empty() && *name != UNKNOWN_DATABASE)
        .map(|name| (name.len(), name))
        .collect();
    names
        .into_iter()
        .enumerate()
        .map(|(index, (_, name))| (name.to_string(), format!("database_{}", index + 1)))
        .collect()
}

fn is_numbered_placeholder(name: &str) -> bool {
    name.strip_prefix('$')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Remove literal values from query metadata.
///
/// Metadata holds identifiers and counts, except for `join_type`. Versions up to
/// 0.3.0 stored the debug form of the whole join there, with the constants of its
/// `ON` clause, and stored metadata still has that form.
pub fn redact_metadata(metadata: &mut QueryMetadata) {
    for table in &mut metadata.table_references {
        if let Some(join_type) = &mut table.join_type {
            *join_type = join_type_name(join_type).to_string();
        }
    }
}

/// `LeftOuter(On(...))` -> `LeftOuter`.
pub(super) fn join_type_name(debug: &str) -> &str {
    let end = debug
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(debug.len());
    &debug[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql_analysis::{MetadataExtractor, normalize_query_enhanced};

    #[test]
    fn every_literal_form_is_removed() {
        let sql = "SELECT * FROM t WHERE a = 'secret1' AND b = DATE 'secret2' \
                   AND c = $tag$secret3$tag$ AND d = X'5EC4' AND e = E'secret5\\n' \
                   AND f = 987654 AND g = -98.7654 AND h = B'10101' AND i = N'secret6' \
                   AND j = U&'secret7' AND k = INTERVAL 'secret8' AND l = $1 \
                   AND m::numeric(98, 76) IS NOT NULL /* secret9 */ -- secret10";
        for text in [
            sql.to_string(),
            normalize_query_enhanced(sql).unwrap().normalized_sql,
        ] {
            let redacted = redact_sql(&text).expect("parses");
            for literal in ["secret", "5EC4", "987", "98", "76", "10101"] {
                assert!(!redacted.contains(literal), "{literal} left in: {redacted}");
            }
            assert!(redacted.contains("$1"), "{redacted}");
        }
    }

    #[test]
    fn text_without_literals_is_unchanged() {
        for sql in [
            "SELECT now()",
            "SELECT \"Weird Name\", t.b::text FROM s.t WHERE a = $1 AND j @> $2 AND k ->> $3 = $4",
        ] {
            assert_eq!(redact_sql(sql).as_deref(), Some(sql));
        }
    }

    #[test]
    fn redaction_is_idempotent() {
        let once = redact_sql("SELECT * FROM t WHERE d > DATE '2024-01-01' LIMIT 5").unwrap();
        assert_eq!(redact_sql(&once).as_deref(), Some(once.as_str()));
    }

    #[test]
    fn sql_that_does_not_parse_is_dropped() {
        for sql in [
            "",
            "SELECT * FROM users WHERE id = $1 AND email = 'a@b.c' FOR NO KEY UPDATE SKIP LOCKED",
            "SELECT * FROM users WHERE id = $1 AND name = 'it\\'s secret'",
            "SELECT * FROM users WHERE id = $1\nQuery Parameters: $1 = 'secret'",
        ] {
            assert_eq!(redact_sql(sql), None, "{sql}");
        }
    }

    #[test]
    fn a_comment_after_an_operator_is_dropped() {
        for original in [
            "SELECT a ||-- '\n b || ' AS SEKRET, c || ' --'",
            "SELECT a ~/* ' */ b || ' AS SEKRET, c || ' --'",
            "SELECT a ||-- SEKRET\n b FROM t",
            "SELECT a ->/* SEKRET */ b FROM t",
            "SELECT a &>'SEKRET' || b -- '",
            "SELECT E'a'\n'b\\', SEKRET, ' -- '",
            "SELECT $1$$1$, X'$$' AS SEKRET -- '",
            "SELECT a'\\'', 1$é$E'SEKRET$é$ -- '')#\r",
        ] {
            assert_eq!(redact_sql(original), None, "{original}");
            assert_eq!(redact_normalized_sql("SELECT $1", original), None);
        }
        for operator in [
            "||", "|/", "||/", "&&", "#-", "#>", "##", "~", "~*", "~~", "~~*", "!~", "%", "&",
            "&<", "&>", "|&>", "?-", "?#", "@?", "<", "<=", "<>", "<<", "<@", "<->", ">", ">=",
            ">>", "@", "@>", "@@", "@-@", "?", "?|", "->", "->>", "=", "+", "-", "*", "/", "^",
        ] {
            for comment in ["-- SEKRET1\n", "/* SEKRET1 */"] {
                let sql = format!("SELECT a {operator}{comment} b FROM t");
                let redacted = redact_sql(&sql).unwrap_or_default();
                assert!(!redacted.contains("SEKRET"), "{sql}: {redacted}");
            }
        }
        // With a space, it is a comment for both.
        let sql = "SELECT a || -- SEKRET1\n b FROM t";
        assert_eq!(redact_sql(sql).as_deref(), Some("SELECT a ||  \n b FROM t"));
    }

    /// With `standard_conforming_strings = off`, this is one string
    /// `a' SEKRET24, '`, and then a second one.
    #[test]
    fn a_string_with_an_uncertain_end_is_dropped() {
        let original = r"SELECT 'a\' SEKRET24, '' || ' FROM t -- '";
        let normalized = normalize_query_enhanced(original).unwrap().normalized_sql;
        assert!(normalized.contains("SEKRET24"), "{normalized}");
        assert_eq!(redact_normalized_sql(&normalized, original), None);
        assert_eq!(redact_sql(original), None);
        assert_eq!(redact_sql(r"SELECT 'a\', ' OR b --'"), None);
        // The first string starts after a character of two bytes and a new line.
        assert_eq!(redact_sql("SELECT 'é',\n 'é', 'a\\', ' OR b --'"), None);
        // Two such strings, and a comment that balances the quotes.
        for sql in [
            r"SELECT 'a\' || SEKRET -- ', 'it\'s' FROM t",
            r"SELECT 'a\' || SEKRET /* ', 'it\'s' /* */ */ FROM t",
            r"SELECT 'a\' || SEKRET, $x$', 'it\'s', $x$ $x$",
            r"SELECT x'\', 'it\'s'",
        ] {
            assert_eq!(redact_sql(sql), None, "{sql}");
        }
        // The end may be cut off.
        let long = format!("SELECT 'a\\', '{}'", "x".repeat(MAY_BE_CUT_BYTES));
        assert_eq!(redact_sql(&long), None);

        // With escapes, the last string of these has no end.
        for sql in [
            r"SELECT * FROM t WHERE a = 'c:\dir\'",
            r"SELECT * FROM t WHERE a LIKE 'x\_%' ESCAPE '\'",
            r"SELECT 'a\''b'",
            "SELECT 'é',\n 'c:\\', 'x'",
        ] {
            let redacted = redact_sql(sql).expect(sql);
            assert!(!redacted.contains('\\'), "{redacted}");
        }

        // These end at the same place with both settings.
        for sql in [
            r"SELECT 'C:\\'",
            r"SELECT 'a\d+'",
            r"SELECT E'a\'b'",
            "SELECT 'it''s'",
        ] {
            assert_eq!(redact_sql(sql).as_deref(), Some("SELECT '?'"), "{sql}");
            assert!(redact_normalized_sql("SELECT $1", sql).is_some(), "{sql}");
        }
        assert!(redact_normalized_sql("SELECT $1", "").is_some());
        // A text that has no end in the standard reading proves nothing.
        assert_eq!(redact_normalized_sql("SELECT $1", r"SELECT 'it\'s'"), None);
    }

    #[test]
    fn database_aliases_are_distinct_and_stable() {
        let names: Vec<String> = (0..12).map(|i| format!("customer{i}")).collect();
        let once = database_aliases(names.iter().map(String::as_str).chain(["unknown", ""]));
        assert_eq!(once.len(), 12);
        assert_eq!(once.values().collect::<BTreeSet<_>>().len(), 12);
        let twice = database_aliases(once.values().map(String::as_str));
        assert!(twice.iter().all(|(from, to)| from == to), "{twice:?}");
    }

    #[test]
    fn metadata_does_not_carry_join_constants() {
        let sql = "SELECT * FROM a LEFT JOIN b ON b.id = a.id AND b.email = 'secret@example.com'";
        let mut metadata = MetadataExtractor::new().extract(sql).unwrap();
        assert!(!serde_json::to_string(&metadata).unwrap().contains("secret"));

        // The form that 0.3.0 stored.
        metadata.table_references[1].join_type =
            Some("Left(On(BinaryOp { right: Value(\"secret\") }))".to_string());
        redact_metadata(&mut metadata);
        assert_eq!(
            metadata.table_references[1].join_type.as_deref(),
            Some("Left")
        );
    }
}
