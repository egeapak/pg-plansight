//! Remove literal values from SQL text that leaves the machine.

use super::guarded_parse::parse_statements;
use super::metadata::QueryMetadata;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};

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
/// SQL that does not parse returns `None`. Its token boundaries are not reliable:
/// with `standard_conforming_strings = off`, `'it\'s secret'` tokenizes as a
/// string followed by bare words.
///
/// Redacting text that is already redacted returns it unchanged.
pub fn redact_sql(sql: &str) -> Option<String> {
    if parse_statements(sql).ok()?.is_empty() {
        return None;
    }
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize().ok()?;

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
