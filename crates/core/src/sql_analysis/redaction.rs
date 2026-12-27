//! Remove literal values from SQL text that leaves the machine.

use super::guarded_parse::parse_statements;
use super::metadata::QueryMetadata;
use crate::UNKNOWN_DATABASE;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Location, Token, Tokenizer, Whitespace};
use std::collections::{BTreeSet, HashMap};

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
/// SQL that does not parse returns `None`, and so does SQL with a string whose end
/// depends on `standard_conforming_strings` (see [`redact_normalized_sql`]).
///
/// Redacting text that is already redacted returns it unchanged.
pub fn redact_sql(sql: &str) -> Option<String> {
    if parse_statements(sql).ok()?.is_empty() {
        return None;
    }
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize().ok()?;
    if string_ends_are_uncertain(sql) {
        return None;
    }

    let mut out = String::with_capacity(sql.len());
    for token in &tokens {
        match token {
            Token::Number(..) => out.push('0'),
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
            | Token::HexStringLiteral(_) => out.push_str("'?'"),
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
    if string_ends_are_uncertain(original) {
        return None;
    }
    redact_sql(normalized)
}

/// The extension cuts captured SQL at 1024 bytes, or up to 3 bytes earlier to keep
/// whole characters. A text this long may have lost its last quote.
const MAY_BE_CUT_BYTES: usize = 1021;

/// Whether `sql` can also be read with `standard_conforming_strings = off`, so that
/// a string ends at a different place.
///
/// Most statements have only one reading. `LIKE 'a\_' ESCAPE '\'` has an open string
/// at the end when a backslash escapes the quote, so no server ran it that way.
fn string_ends_are_uncertain(sql: &str) -> bool {
    let mut text = sql.to_string();
    loop {
        let tokens = match Tokenizer::new(&PostgreSqlDialect {}, &text).tokenize_with_location() {
            Ok(tokens) => tokens,
            Err(error) => return !error.message.starts_with("Unterminated"),
        };
        let Some(string) = tokens.iter().find(|t| has_uncertain_end(&t.token)) else {
            // Every string ends, also when a backslash escapes a quote.
            return text != sql;
        };
        if sql.len() >= MAY_BE_CUT_BYTES {
            return true;
        }
        // Read this string again with escapes, and go on behind it.
        let start = byte_offset(&text, string.span.start);
        let Some(quote) = text[start..].find('\'') else {
            return true;
        };
        let start = start + quote + 1;
        let Some(length) = escaped_string_length(&text[start..]) else {
            return false;
        };
        text.replace_range(start..start + length, "");
    }
}

fn byte_offset(text: &str, location: Location) -> usize {
    let line_start: usize = text
        .split_inclusive('\n')
        .take(location.line.saturating_sub(1) as usize)
        .map(str::len)
        .sum();
    let column = location.column.saturating_sub(1) as usize;
    line_start
        + text[line_start..]
            .chars()
            .take(column)
            .map(char::len_utf8)
            .sum::<usize>()
}

/// Bytes before the closing quote of a string in which a backslash escapes the next
/// character. `None` when the string does not end.
fn escaped_string_length(text: &str) -> Option<usize> {
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '\'' if chars.next_if(|(_, next)| *next == '\'').is_none() => return Some(index),
            _ => {}
        }
    }
    None
}

/// Whether a string has a quote after an odd number of backslashes. Such a string
/// ends at a different place when `standard_conforming_strings` is off.
fn has_uncertain_end(token: &Token) -> bool {
    let (Token::SingleQuotedString(text) | Token::NationalStringLiteral(text)) = token else {
        return false;
    };
    let mut escaped = false;
    for c in text.chars() {
        match c {
            '\\' => escaped = !escaped,
            '\'' if escaped => return true,
            _ => escaped = false,
        }
    }
    // The closing quote.
    escaped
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
