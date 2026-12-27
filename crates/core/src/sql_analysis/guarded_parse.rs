//! The only place in this crate that may call `sqlparser`.
//!
//! Query text is untrusted: it comes from server logs, from the executor hook,
//! and from SQL functions that any database role can call. `sqlparser` limits
//! its own recursion, but two shapes get past that limit and overflow the stack,
//! which aborts the process (and, inside a backend, restarts the whole server):
//!
//! - Operator and set-operation chains (`1+1+...`, `a OR b OR ...`,
//!   `SELECT .. UNION SELECT ..`). The parser builds them in a loop, so parsing
//!   succeeds, but the tree is as deep as the chain is long. Walking, printing
//!   or dropping the tree then recurses once per level.
//! - Joins with no condition (`t JOIN t JOIN t ...`). The parser reads each one
//!   as nested inside the previous one and does not count that recursion.
//!
//! [`parse_statements`] checks the token stream for both before it parses.
//! Refused input takes the same path as any SQL that does not parse.

use sqlparser::ast::Statement;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

/// Longest accepted SQL text. The syntax tree needs about 500 times the memory
/// of the text for a list of small literals, so this keeps the peak near 130 MB.
pub(crate) const MAX_SQL_BYTES: usize = 256 * 1024;

/// Upper bound on the depth of any tree the parser can build in a loop.
///
/// The most expensive walker in this crate needs about 350 bytes of stack per
/// level in a release build and 1 KB in a debug build, so this fits in the 2 MiB
/// stack of a Rust thread.
pub(crate) const MAX_CHAIN_TOKENS: usize = 1500;

/// Joins that may wait for their `ON`/`USING` at the same time. Real queries
/// nest a handful at most (`a JOIN b JOIN c ON .. ON ..`).
pub(crate) const MAX_OPEN_JOINS: usize = 16;

/// Total joins in one query level and the levels around it. The open-join count
/// can be fooled, because `on` is also accepted as a column name, so this is the
/// limit that protects the stack. A nested join costs about 7 KB of stack in a
/// release build, so the worst case is about 700 KB.
pub(crate) const MAX_JOINS: usize = 100;

/// Parse `sql` with the PostgreSQL dialect, refusing input whose syntax tree
/// could overflow the stack.
pub(crate) fn parse_statements(sql: &str) -> Result<Vec<Statement>, ParserError> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(refused(format!(
            "query text is {} bytes, limit is {MAX_SQL_BYTES}",
            sql.len()
        )));
    }
    let dialect = PostgreSqlDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize_with_location()?;
    check_depth(&tokens)?;
    Parser::new(&dialect)
        .with_tokens_with_locations(tokens)
        .parse_statements()
}

fn refused(reason: String) -> ParserError {
    ParserError::ParserError(format!("SQL too complex to parse safely: {reason}"))
}

/// Counts for one bracket level.
#[derive(Default, Clone, Copy)]
struct Level {
    /// Tokens since the last comma that could each add a level to an expression.
    chain: usize,
    /// Set operators. A comma does not end a set-operation chain
    /// (`SELECT a, b UNION SELECT a, b`), so these are counted apart.
    set_ops: usize,
    joins: usize,
    open_joins: usize,
}

impl Level {
    fn plus(self, other: Level) -> Level {
        Level {
            chain: self.chain + other.chain,
            set_ops: self.set_ops + other.set_ops,
            joins: self.joins + other.joins,
            open_joins: self.open_joins + other.open_joins,
        }
    }
}

/// Reject token streams that could produce a tree or a parser recursion that is
/// too deep. Every chained node consumes at least one operator, keyword or
/// opening bracket, so counting those gives an upper bound that does not depend
/// on the details of the grammar.
fn check_depth(tokens: &[TokenWithSpan]) -> Result<(), ParserError> {
    // `outer` is the sum of all enclosing levels, which are saved in `stack`.
    let mut stack: Vec<(Level, Level, Before)> = Vec::new();
    let mut outer = Level::default();
    let mut level = Level::default();
    let mut before = Before::default();
    // Inside `NATURAL [LEFT] JOIN`, which has no condition and does not nest.
    let mut natural = false;

    for token in tokens.iter().map(|t| &t.token) {
        match token {
            Token::Whitespace(_) => continue,
            Token::SemiColon => level = Level::default(),
            Token::Comma => level.chain = 0,
            Token::LParen | Token::LBracket | Token::LBrace => {
                level.chain += 1;
                stack.push((outer, level, before));
                outer = outer.plus(level);
                level = Level::default();
            }
            Token::RParen | Token::RBracket | Token::RBrace => {
                if let Some((saved_outer, saved_level, saved_before)) = stack.pop() {
                    outer = saved_outer;
                    level = saved_level;
                    before = Before {
                        operator: keyword(saved_before.last) == Some(Keyword::OPERATOR),
                        ..saved_before
                    };
                }
            }
            Token::Word(word) => match word.keyword {
                Keyword::NoKeyword => {}
                Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT | Keyword::MINUS => {
                    level.set_ops += 1;
                }
                Keyword::JOIN => {
                    level.joins += 1;
                    if !natural && keyword(before.last) != Some(Keyword::CROSS) {
                        level.open_joins += 1;
                    }
                }
                Keyword::ON | Keyword::USING if starts_condition(before) => {
                    level.open_joins = level.open_joins.saturating_sub(1);
                }
                _ => level.chain += 1,
            },
            Token::Period
            | Token::Number(..)
            | Token::Placeholder(_)
            | Token::SingleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::EscapedStringLiteral(_) => {}
            _ => level.chain += 1,
        }
        natural = match keyword(Some(token)) {
            Some(Keyword::NATURAL) => true,
            Some(
                Keyword::INNER | Keyword::LEFT | Keyword::RIGHT | Keyword::FULL | Keyword::OUTER,
            ) => natural,
            _ => false,
        };
        before = Before {
            last: Some(token),
            second_last: before.last,
            in_table: match keyword(Some(token)) {
                Some(Keyword::JOIN) => true,
                Some(Keyword::ON | Keyword::USING) => false,
                _ => before.in_table,
            },
            operator: before.operator && matches!(token, Token::RParen),
        };

        let total = outer.plus(level);
        if total.chain + total.set_ops > MAX_CHAIN_TOKENS {
            return Err(refused(format!(
                "more than {MAX_CHAIN_TOKENS} chained operators"
            )));
        }
        if total.open_joins > MAX_OPEN_JOINS {
            return Err(refused(format!(
                "more than {MAX_OPEN_JOINS} joins without a condition"
            )));
        }
        if total.joins > MAX_JOINS {
            return Err(refused(format!("more than {MAX_JOINS} joins")));
        }
    }
    Ok(())
}

fn keyword(token: Option<&Token>) -> Option<Keyword> {
    match token {
        Some(Token::Word(word)) => Some(word.keyword),
        _ => None,
    }
}

/// What stands before an `ON`/`USING`.
#[derive(Default, Clone, Copy)]
struct Before<'a> {
    last: Option<&'a Token>,
    second_last: Option<&'a Token>,
    /// No `ON`/`USING` since the last `JOIN`, so this is the table, not a condition.
    in_table: bool,
    /// `last` closes `OPERATOR(...)`.
    operator: bool,
}

/// Whether the next `ON`/`USING` is a join condition. The parser also accepts both
/// words as a name (`JOIN on`, `JOIN t AS on`, `a = b AND on`), and those must not
/// close a join.
///
/// A condition starts after a complete table or a complete expression. Most keywords
/// can be a name, so only the words that need an operand or a name behind them mean no.
/// A wrong yes is safe: [`MAX_JOINS`] protects the stack.
fn starts_condition(before: Before) -> bool {
    match before.last {
        Some(Token::RParen) => !before.operator,
        Some(
            Token::RBracket
            | Token::Number(..)
            | Token::Placeholder(_)
            | Token::SingleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::EscapedStringLiteral(_),
        ) => true,
        Some(Token::Word(word)) => match word.keyword {
            Keyword::NoKeyword => true,
            // `t.type`, `x::date`
            _ if matches!(before.second_last, Some(Token::Period | Token::DoubleColon)) => true,
            // An operand or a name must follow these.
            Keyword::ALL
            | Keyword::AND
            | Keyword::ANY
            | Keyword::AS
            | Keyword::BETWEEN
            | Keyword::CASE
            | Keyword::COLLATE
            | Keyword::DISTINCT
            | Keyword::ELSE
            | Keyword::FROM
            | Keyword::ILIKE
            | Keyword::IN
            | Keyword::INTERVAL
            | Keyword::IS
            | Keyword::JOIN
            | Keyword::LATERAL
            | Keyword::LIKE
            | Keyword::NOT
            | Keyword::OFFSET
            | Keyword::ON
            | Keyword::ONLY
            | Keyword::OR
            | Keyword::OVERLAPS
            | Keyword::SOME
            | Keyword::TABLESAMPLE
            | Keyword::THEN
            | Keyword::TO
            | Keyword::USING
            | Keyword::WHEN => false,
            // `AT TIME ZONE on`, but `JOIN zone ON ...`
            Keyword::ZONE => before.in_table || is_name_position(before),
            // Operators, but also names: `JOIN member ON ...`, `a = b.x AND c = match`.
            Keyword::DIV
            | Keyword::MATCH
            | Keyword::MEMBER
            | Keyword::OF
            | Keyword::REGEXP
            | Keyword::RLIKE
            | Keyword::XOR => is_name_position(before),
            // `t SAMPLE on`, but `JOIN sample ON ...`
            Keyword::SAMPLE if before.in_table => is_name_position(before),
            // Any other keyword can name a table or a column, or end an expression.
            _ => keyword(before.second_last) != Some(Keyword::TABLESAMPLE),
        },
        _ => false,
    }
}

/// Whether the last word before the `ON`/`USING` is a table or a value, not an operator.
fn is_name_position(before: Before) -> bool {
    match before.second_last {
        Some(Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq) => true,
        token => match keyword(token) {
            Some(Keyword::JOIN) => true,
            // In a condition, `as` is a column: `ON as xor on`.
            Some(Keyword::AS) => before.in_table,
            _ => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepted(sql: &str) -> bool {
        match parse_statements(sql) {
            Ok(_) => true,
            Err(e) => {
                assert!(
                    e.to_string().contains("too complex"),
                    "should be refused by the guard, not by the grammar: {e}"
                );
                false
            }
        }
    }

    #[test]
    fn chains_are_accepted_up_to_the_limit() {
        let chain = |n: usize| format!("SELECT {}1", "1+".repeat(n));
        // SELECT itself is one counted keyword.
        assert!(accepted(&chain(MAX_CHAIN_TOKENS - 1)));
        assert!(!accepted(&chain(MAX_CHAIN_TOKENS)));
    }

    #[test]
    fn a_comma_does_not_hide_a_union_chain() {
        assert!(!accepted(&format!(
            "SELECT a, b{}",
            " UNION SELECT a, b".repeat(MAX_CHAIN_TOKENS + 1)
        )));
    }

    #[test]
    fn nested_brackets_add_to_the_enclosing_chain() {
        let half = "1+".repeat(MAX_CHAIN_TOKENS / 2);
        assert!(accepted(&format!("SELECT {half}1")));
        assert!(!accepted(&format!("SELECT {half}({half}1)")));
    }

    #[test]
    fn wide_statements_are_not_chains() {
        let rows = "(1, -2, 'x', now() - interval '1 day'), ".repeat(5000);
        assert!(accepted(&format!(
            "INSERT INTO t VALUES {rows}(1, 2, 'x', now())"
        )));
        let ids = "1, ".repeat(50_000);
        assert!(accepted(&format!("SELECT * FROM t WHERE id IN ({ids}1)")));
    }

    #[test]
    fn joins_with_conditions_are_accepted() {
        let on = " LEFT JOIN u ON u.id = t.id".repeat(MAX_JOINS);
        assert!(accepted(&format!("SELECT * FROM t{on}")));
        let using = " JOIN user USING (id)".repeat(MAX_JOINS);
        assert!(accepted(&format!("SELECT * FROM t{using}")));
        let natural = " NATURAL LEFT JOIN u".repeat(MAX_JOINS);
        assert!(accepted(&format!("SELECT * FROM t{natural}")));
        let cross = " CROSS JOIN u".repeat(MAX_JOINS);
        assert!(accepted(&format!("SELECT * FROM t{cross}")));
        assert!(accepted(
            "SELECT * FROM a JOIN b JOIN c ON b.id = c.id ON a.id = b.id"
        ));
    }

    #[test]
    fn unconditioned_joins_are_refused() {
        for join in [
            " JOIN t",
            " LEFT JOIN t",
            " JOIN on",
            " JOIN t AS on",
            " JOIN t.on",
            " JOIN ONLY on",
        ] {
            let sql = format!("SELECT * FROM t{}", join.repeat(MAX_OPEN_JOINS + 1));
            assert!(!accepted(&sql), "must be refused: {join}");
        }
    }

    /// `on` as a column name must not be a way around the open-join limit. The
    /// statement has too few joins for the limit on all joins.
    #[test]
    fn a_column_named_on_does_not_close_a_join() {
        let block = |link: &str| {
            format!(
                "{} ON on{}",
                " JOIN t".repeat(MAX_OPEN_JOINS),
                format!(" {link}").repeat(MAX_OPEN_JOINS - 1)
            )
        };
        for link in [
            "= on",
            "AND NOT on",
            "SIMILAR TO on",
            "AT TIME ZONE on",
            "IS DISTINCT FROM on",
            "IS NOT DISTINCT FROM on",
            "BETWEEN on AND on",
            "= CASE WHEN on THEN on ELSE on END",
            "= INTERVAL on",
            "OPERATOR(+) on",
            "OPERATOR(pg_catalog.+) on",
        ] {
            let sql = format!("SELECT * FROM t{}", block(link).repeat(2));
            let error = parse_statements(&sql).map(drop).expect_err(link);
            assert!(
                error.to_string().contains("joins without a condition"),
                "{link}: {error}"
            );
        }
        for word in ["xor", "regexp", "rlike"] {
            for condition in [
                format!("as {word} on"),
                format!("a = as {word} on"),
                format!("x.as {word} on"),
                format!("t.a = 1 AND as {word} on"),
                format!("as {word} using"),
            ] {
                let joins = format!(" JOIN t JOIN t ON {condition}").repeat(20);
                assert!(!accepted(&format!("SELECT * FROM t{joins}")), "{condition}");
            }
            let sql = format!(
                "SELECT * FROM t{}",
                block(&format!("{word} as {word} on")).repeat(2)
            );
            assert!(!accepted(&sql), "{word}");
        }
        for table in [
            "t TABLESAMPLE on",
            "t TABLESAMPLE BERNOULLI on",
            "t TABLESAMPLE NOT on",
            "UNNEST(a) WITH OFFSET on",
            "t AS a SAMPLE on",
            "t x SAMPLE on",
            "AND on",
            "LIKE on",
        ] {
            let sql = format!("SELECT * FROM t{}", format!(" JOIN {table}").repeat(40));
            assert!(parse_statements(&sql).is_err(), "must be refused: {table}");
        }
        // Every keyword that the parser takes as an operator. At a stray `END` the
        // parser stops, so it never reads the joins behind it.
        for word in sqlparser::keywords::ALL_KEYWORDS {
            if !matches!(*word, "ON" | "USING" | "END" | "END-EXEC") {
                let sql = format!("SELECT * FROM t{}", block(&format!("{word} on")).repeat(2));
                assert!(parse_statements(&sql).is_err(), "must be refused: {word}");
            }
        }
    }

    #[test]
    fn a_table_can_have_a_keyword_as_its_name() {
        for join in [
            " JOIN zone ON zone.a = t.a",
            " JOIN escape ON escape.a = 1",
            " JOIN s.type AS by ON by.type = t.type",
            " JOIN u date ON date.a = $1",
            " JOIN member ON member.a = t.a",
            " JOIN sample ON sample.a = t.a",
            " JOIN u AS match ON match.a = t.a",
        ] {
            let sql = format!("SELECT * FROM t{}", join.repeat(MAX_JOINS));
            assert!(accepted(&sql), "{join}");
        }
        // Nested, so that each `ON` follows the end of an expression.
        for end in [
            "1",
            "'x'",
            "$1",
            "NULL",
            "t.type",
            "t.a::date",
            "(b)",
            "c[1]",
            "CURRENT_DATE",
            "name",
            "value",
            "b::double precision",
            "b::character varying",
            "id",
            "text",
            "level",
            "count",
            "position",
            "start",
            "a - INTERVAL '1' HOUR",
            "b::interval day to second",
            "CURRENT_SCHEMA",
            "zone",
            "member",
            "match",
        ] {
            let sql = format!(
                "SELECT * FROM t{}",
                format!(" JOIN t JOIN t ON t.a = {end} ON t.a = {end}").repeat(MAX_JOINS / 2)
            );
            assert!(accepted(&sql), "{end}");
        }
    }

    #[test]
    fn text_over_the_byte_limit_is_refused() {
        assert!(!accepted(&format!(
            "SELECT '{}'",
            "x".repeat(MAX_SQL_BYTES)
        )));
    }
}
