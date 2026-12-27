//! Advanced SQL query normalization using AST parsing
//!
//! This module replaces the simple regex-based normalization with a sophisticated
//! AST-based approach that properly handles all types of literals and expressions.

use super::guarded_parse::parse_statements;
use crate::analysis::consolidated_config::NormalizationConfig;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlparser::ast::{
    CastKind, CreateFunctionBody, DataType, Distinct, Expr, FunctionArg, FunctionArgExpr,
    FunctionArguments, GroupByExpr, Ident, InTarget, OrderBy, OrderByKind, Select, Statement,
    TypedString, UnaryOperator, Value, ValueWithSpan, VisitMut, VisitorMut, visit_expressions_mut,
};
use std::ops::ControlFlow;
use xxhash_rust::xxh3::xxh3_64;

/// Information about a literal value that was normalized
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiteralInfo {
    /// Number of the placeholder that replaced the literal: 2 for `$2`
    pub position: usize,
    /// Type of the literal that was replaced
    pub literal_type: LiteralType,
    /// Original value as string
    pub original_value: String,
    /// Location context for debugging
    pub context: String,
}

/// Types of literals that can be normalized
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum LiteralType {
    String,
    Number,
    Boolean,
    Date,
    Timestamp,
    Array,
    Null,
}

/// Result of query normalization
#[derive(Debug, Clone)]
pub struct NormalizationResult {
    /// The normalized SQL with parameters
    pub normalized_sql: String,
    /// Number of parameters generated
    pub parameter_count: usize,
    /// Unique fingerprint for query grouping
    pub fingerprint: String,
    /// Information about original literals
    pub original_literals: Vec<LiteralInfo>,
    /// Whether normalization was successful
    pub successful: bool,
    /// Error message if normalization failed
    pub error_message: Option<String>,
    /// Whether normalization was truncated due to parameter limit
    pub truncated: bool,
}

/// Main query normalizer that uses AST parsing
pub struct QueryNormalizer {
    parameter_counter: usize,
    /// Highest `$n` that the statement itself uses. New placeholders start after
    /// it, so that a literal never shares a number with a bind parameter.
    first_free_offset: usize,
    config: NormalizationConfig,
    literals: Vec<LiteralInfo>,
    truncated: bool,
}

impl QueryNormalizer {
    /// Create a new normalizer with the given configuration
    pub fn new(config: NormalizationConfig) -> Self {
        Self {
            parameter_counter: 0,
            first_free_offset: 0,
            config,
            literals: Vec::new(),
            truncated: false,
        }
    }

    /// Normalize a SQL query, returning detailed results
    pub fn normalize(&mut self, sql: &str) -> Result<NormalizationResult> {
        // Reset state for new query
        self.parameter_counter = 0;
        self.first_free_offset = 0;
        self.literals.clear();
        self.truncated = false;

        let mut statements =
            parse_statements(sql).with_context(|| format!("Failed to parse SQL: {}", sql))?;

        if self.config.normalize_literals {
            let mut prepare = Prepare::default();
            let _ = statements.visit(&mut prepare);
            self.first_free_offset = prepare.highest_placeholder;
        }

        // Apply normalization to each statement
        for statement in &mut statements {
            self.normalize_statement(statement)?;
        }

        let normalized_sql = statements
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(";\n");

        let fingerprint = self.calculate_fingerprint(&normalized_sql);

        Ok(NormalizationResult {
            normalized_sql,
            parameter_count: self.parameter_counter,
            fingerprint,
            original_literals: self.literals.clone(),
            successful: !self.truncated,
            error_message: if self.truncated {
                Some(format!(
                    "Normalization truncated: query exceeded maximum parameter limit of {}",
                    self.config.max_parameters
                ))
            } else {
                None
            },
            truncated: self.truncated,
        })
    }

    /// Normalize a single statement by visiting every expression it contains.
    ///
    /// Uses sqlparser's derive-based visitor so that literals are replaced in
    /// every clause — CTEs, JOIN ON, HAVING, ORDER BY, LIMIT/OFFSET, CASE,
    /// function arguments, casts — and in every statement kind (SELECT,
    /// INSERT, UPDATE, DELETE, ...), not just SELECT projection/WHERE.
    /// Visit order is deterministic (pre-order), so parameter numbering and
    /// fingerprints stay stable for a given query shape.
    fn normalize_statement(&mut self, statement: &mut Statement) -> Result<()> {
        if !self.config.normalize_literals {
            return Ok(());
        }
        // Collapse all-literal IN lists FIRST, in their own pass.
        //
        // `visit_expressions_mut` reaches an expression's children before the
        // expression itself, so by the time an `InList` is visited its elements
        // are already placeholders — and the parameter counter (which feeds the
        // fingerprint) has already been advanced once per element. Collapsing
        // has to happen before any of that.
        //
        // Parameterising each element individually made `IN (1,2,3)` and
        // `IN (1,2,3,4)` different fingerprints, so every distinct list length
        // became its own query group. ORM batch loads fragment badly this way,
        // and each spurious group is also an extra Prometheus series and
        // another row competing in the top-N view. pg_stat_statements collapses
        // these the same way.
        self.collapse_in_lists(statement);

        let _ = visit_expressions_mut(statement, |expr: &mut Expr| {
            if self.truncated {
                // Parameter limit reached: leave remaining literals untouched.
                return ControlFlow::<()>::Continue(());
            }

            if self.is_literal(expr)
                && let Some(placeholder) = self.replace_literal(expr, "expression")
            {
                *expr = placeholder;
            }
            ControlFlow::Continue(())
        });
        Ok(())
    }

    /// Replace every all-literal `IN (...)` list with a single placeholder, so
    /// the fingerprint depends on the query shape rather than the list arity.
    ///
    /// Lists containing anything other than a normalisable literal (a column
    /// reference, a subquery) are left alone: those are structural differences,
    /// not arity variations.
    fn collapse_in_lists(&mut self, statement: &mut Statement) {
        let _ = visit_expressions_mut(statement, |expr: &mut Expr| {
            if self.truncated {
                return ControlFlow::<()>::Continue(());
            }
            if let Expr::In {
                target: InTarget::List(list),
                ..
            } = expr
                && list.len() > 1
                && list.iter().all(|item| self.is_literal(item))
                // `(DATE '...', TIMESTAMP '...')` has no single type to keep.
                && list
                    .iter()
                    .all(|item| literal_type_name(item) == literal_type_name(&list[0]))
                // One parameter stands for the whole list, whatever its length.
                && let Some(placeholder) = self.replace_literal(&list[0], "in_list")
            {
                *list = vec![placeholder];
            }
            ControlFlow::Continue(())
        });
    }

    fn is_literal(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Value(v) => self.should_normalize_value(&v.value),
            Expr::TypedString(_) => true,
            _ => false,
        }
    }

    /// The expression that stands for the literal `expr`. A typed literal keeps
    /// its type: `DATE '2024-01-01'` becomes `$1::DATE`, which is still valid SQL.
    fn replace_literal(&mut self, expr: &Expr, context: &str) -> Option<Expr> {
        let (value, data_type) = match expr {
            Expr::Value(value) => (value, None),
            Expr::TypedString(TypedString {
                value, data_type, ..
            }) => (value, Some(data_type)),
            _ => return None,
        };
        let name = self.add_parameter(&value.value, data_type, context)?;
        let placeholder = Expr::Value(Value::Placeholder(name).with_span(value.span));
        Some(match data_type {
            None => placeholder,
            Some(data_type) => Expr::Cast {
                kind: CastKind::DoubleColon,
                expr: Box::new(placeholder),
                data_type: data_type.clone(),
                format: None,
            },
        })
    }

    /// Check if a value should be normalized
    fn should_normalize_value(&self, value: &Value) -> bool {
        matches!(
            value,
            Value::SingleQuotedString(_)
                | Value::DoubleQuotedString(_)
                | Value::EscapedStringLiteral(_)
                | Value::UnicodeStringLiteral(_)
                | Value::NationalStringLiteral(_)
                | Value::DollarQuotedString(_)
                | Value::HexStringLiteral(_)
                // PostgreSQL bit strings: `B'101'`.
                | Value::SingleQuotedByteStringLiteral(_)
                | Value::Number(_, _)
                | Value::Boolean(_)
                | Value::Null
        )
    }

    /// xxh3 of the normalized text, so the id is stable across Rust versions and
    /// platforms; the placeholders already encode the parameter count.
    fn calculate_fingerprint(&self, normalized_sql: &str) -> String {
        format!("{:016x}", xxh3_64(normalized_sql.as_bytes()))
    }

    /// Add a new parameter and return its placeholder
    /// Returns None if parameter limit is exceeded, causing normalization to be truncated
    fn add_parameter(
        &mut self,
        value: &Value,
        data_type: Option<&DataType>,
        context: &str,
    ) -> Option<String> {
        if self.parameter_counter >= self.config.max_parameters {
            // Mark as truncated and stop normalization
            self.truncated = true;
            return None;
        }

        self.parameter_counter += 1;

        let position = self.first_free_offset + self.parameter_counter;

        let literal_type = match (data_type, value) {
            (Some(DataType::Date), _) => LiteralType::Date,
            (Some(DataType::Timestamp(..)), _) => LiteralType::Timestamp,
            (_, Value::Number(_, _)) => LiteralType::Number,
            (_, Value::Boolean(_)) => LiteralType::Boolean,
            (_, Value::Null) => LiteralType::Null,
            _ => LiteralType::String,
        };

        let literal_info = LiteralInfo {
            position,
            literal_type,
            original_value: format!("{}", value),
            context: context.to_string(),
        };

        self.literals.push(literal_info);
        Some(format!("${position}"))
    }
}

/// The type of a typed literal such as `DATE '2024-01-01'`.
fn literal_type_name(expr: &Expr) -> Option<&DataType> {
    match expr {
        Expr::TypedString(typed) => Some(&typed.data_type),
        _ => None,
    }
}

/// Rewrites a statement so that the literal replacement treats equal shapes
/// equally, and finds the highest placeholder that is already in use.
#[derive(Default)]
struct Prepare {
    highest_placeholder: usize,
}

impl Prepare {
    /// Protect a literal from the replacement: it becomes a name, which the
    /// replacement does not touch and which prints the same.
    fn keep(expr: &mut Expr) {
        if let Expr::Value(value) = expr {
            *expr = Expr::Identifier(Ident::with_span(value.span, value.value.to_string()));
        }
    }

    /// `ORDER BY 2` names an output column. It is part of the query shape, not a
    /// value. PostgreSQL ignores parentheses here: `ORDER BY (2)` is the same.
    fn keep_ordinal(expr: &mut Expr) {
        match expr {
            Expr::Value(ValueWithSpan {
                value: Value::Number(number, _),
                ..
            }) if number.bytes().all(|b| b.is_ascii_digit()) => Self::keep(expr),
            Expr::Nested(inner) => Self::keep_ordinal(inner),
            _ => {}
        }
    }

    /// Like [`Self::keep_ordinal`], for the forms that only `GROUP BY` has.
    fn keep_group_ordinals(expr: &mut Expr) {
        match expr {
            Expr::GroupingSets(sets) | Expr::Cube(sets) | Expr::Rollup(sets) => {
                sets.iter_mut()
                    .flatten()
                    .for_each(Self::keep_group_ordinals);
            }
            Expr::Tuple(items) => items.iter_mut().for_each(Self::keep_group_ordinals),
            // sqlparser reads a `ROLLUP` inside `GROUPING SETS` as a function call.
            Expr::Function(function) => {
                let name = function.name.to_string();
                if let FunctionArguments::List(list) = &mut function.args
                    && ["rollup", "cube"]
                        .iter()
                        .any(|n| name.eq_ignore_ascii_case(n))
                {
                    for arg in &mut list.args {
                        if let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = arg {
                            Self::keep_group_ordinals(expr);
                        }
                    }
                }
            }
            expr => Self::keep_ordinal(expr),
        }
    }
}

impl VisitorMut for Prepare {
    type Break = ();

    /// The body of a function is code. Two functions with different bodies are
    /// two statements, and `CREATE FUNCTION ... AS $1` does not parse.
    fn pre_visit_statement(&mut self, statement: &mut Statement) -> ControlFlow<()> {
        if let Statement::CreateFunction(function) = statement
            && let Some(CreateFunctionBody::AsBeforeOptions { body, link_symbol }) =
                &mut function.function_body
        {
            Self::keep(body);
            link_symbol.iter_mut().for_each(Self::keep);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_order_by(&mut self, order_by: &mut OrderBy) -> ControlFlow<()> {
        if let OrderByKind::Expressions(items) = &mut order_by.kind {
            items
                .iter_mut()
                .for_each(|item| Self::keep_ordinal(&mut item.expr));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_group_by(&mut self, group_by: &mut GroupByExpr) -> ControlFlow<()> {
        if let GroupByExpr::Expressions(items, _) = group_by {
            items.iter_mut().for_each(Self::keep_group_ordinals);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        if let Some(Distinct::On(items)) = &mut select.distinct {
            items.iter_mut().for_each(Self::keep_ordinal);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_value(&mut self, value: &mut ValueWithSpan) -> ControlFlow<()> {
        if let Value::Placeholder(name) = &value.value
            && let Some(number) = name.strip_prefix('$').and_then(|n| n.parse::<u16>().ok())
        {
            // PostgreSQL allows at most 65535 parameters.
            self.highest_placeholder = self.highest_placeholder.max(number.into());
        }
        ControlFlow::Continue(())
    }

    /// `-5` is one literal, as in PostgreSQL. Without this, `x > -5` and `x > 5`
    /// are two shapes. `- -5` is `5`; `--5` would print as a comment.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: operand,
        } = expr
            && let Expr::Value(ValueWithSpan {
                value: Value::Number(number, long),
                span,
            }) = operand.as_ref()
        {
            let negated = match number.strip_prefix('-') {
                Some(positive) => positive.to_string(),
                None => format!("-{number}"),
            };
            *expr = Expr::Value(Value::Number(negated, *long).with_span(*span));
        }
        ControlFlow::Continue(())
    }
}

impl Default for QueryNormalizer {
    fn default() -> Self {
        use crate::analysis::consolidated_config::WorkloadContext;
        let workload = WorkloadContext::default();
        let config = NormalizationConfig::for_workload(&workload);
        Self::new(config)
    }
}

/// Enhanced normalization function that replaces the old regex-based approach
pub fn normalize_query_enhanced(sql: &str) -> Result<NormalizationResult> {
    let mut normalizer = QueryNormalizer::default();

    match normalizer.normalize(sql) {
        Ok(result) => Ok(result),
        Err(e) => {
            // Return a failed result with error information
            Ok(NormalizationResult {
                normalized_sql: sql.to_string(),
                parameter_count: 0,
                fingerprint: format!("{:016x}", xxh3_64(sql.as_bytes())),
                original_literals: Vec::new(),
                successful: false,
                error_message: Some(e.to_string()),
                truncated: false,
            })
        }
    }
}

/// Calculate a fingerprint for a SQL query
pub fn calculate_query_fingerprint(sql: &str) -> Result<String> {
    let result = normalize_query_enhanced(sql)?;
    Ok(result.fingerprint)
}

#[cfg(test)]
mod tests {
    /// ORM batch loads (`WHERE id IN (...)`) come in every list length. With
    /// per-element parameterisation each length was its own fingerprint, so one
    /// query shape fragmented into hundreds of groups — each also an extra
    /// Prometheus series and another row competing in the top-N view.
    #[test]
    fn in_lists_of_different_lengths_share_one_fingerprint() {
        let three = normalize_query_enhanced("SELECT * FROM t WHERE id IN (1, 2, 3)").unwrap();
        let five = normalize_query_enhanced("SELECT * FROM t WHERE id IN (4, 5, 6, 7, 8)").unwrap();

        assert_eq!(
            three.fingerprint, five.fingerprint,
            "IN lists differing only in arity must group together\n  3: {}\n  5: {}",
            three.normalized_sql, five.normalized_sql
        );
    }

    #[test]
    fn in_list_collapse_does_not_merge_different_columns() {
        let a = normalize_query_enhanced("SELECT * FROM t WHERE id IN (1, 2, 3)").unwrap();
        let b = normalize_query_enhanced("SELECT * FROM t WHERE name IN (1, 2, 3)").unwrap();
        assert_ne!(
            a.fingerprint, b.fingerprint,
            "collapsing arity must not erase the column being filtered"
        );
    }

    /// A list containing a non-literal (a subquery, a column reference) is not
    /// an arity-only variation and must keep its structure.
    #[test]
    fn in_list_with_non_literal_elements_is_left_alone() {
        let result =
            normalize_query_enhanced("SELECT * FROM t WHERE id IN (1, other_col, 3)").unwrap();
        assert!(
            result.normalized_sql.contains("other_col"),
            "a non-literal element must survive normalisation: {}",
            result.normalized_sql
        );
    }

    fn normalized(sql: &str) -> String {
        let result = normalize_query_enhanced(sql).unwrap();
        assert!(result.successful, "{sql}: {:?}", result.error_message);
        result.normalized_sql
    }

    #[test]
    fn every_literal_form_becomes_a_placeholder() {
        for (sql, expected) in [
            ("SELECT DATE '2024-01-01'", "SELECT $1::DATE"),
            (
                "SELECT TIMESTAMP '2024-01-01 10:00'",
                "SELECT $1::TIMESTAMP",
            ),
            ("SELECT $$text$$", "SELECT $1"),
            ("SELECT $tag$text$tag$", "SELECT $1"),
            ("SELECT B'101'", "SELECT $1"),
            ("SELECT X'1F'", "SELECT $1"),
            ("SELECT N'text'", "SELECT $1"),
            ("SELECT U&'text'", "SELECT $1"),
        ] {
            assert_eq!(normalized(sql), expected, "{sql}");
        }
        assert_eq!(
            normalized("SELECT * FROM t WHERE d IN (DATE '2024-01-01', DATE '2024-01-02')"),
            normalized("SELECT * FROM t WHERE d IN (DATE '2024-01-01')"),
        );
        for (typed, cast) in [
            ("inet '10.0.0.1'", "'10.0.0.1'::inet"),
            ("uuid 'a'", "'a'::uuid"),
            ("json '{}'", "'{}'::json"),
        ] {
            assert_eq!(
                normalized(&format!("SELECT {typed}")),
                normalized(&format!("SELECT {cast}")),
            );
        }
    }

    #[test]
    fn column_ordinals_are_part_of_the_shape() {
        for sql in [
            "SELECT a, b FROM t ORDER BY 1",
            "SELECT a, b FROM t ORDER BY 2 DESC",
            "SELECT a, b FROM t GROUP BY 1, 2",
            "SELECT a, b FROM t GROUP BY ROLLUP (1, 2)",
            "SELECT DISTINCT ON (1) a, b FROM t",
        ] {
            assert_eq!(normalized(sql), sql);
        }
        // Not ordinals: values inside an expression.
        assert_eq!(
            normalized("SELECT a FROM t ORDER BY a + 1 LIMIT 3"),
            "SELECT a FROM t ORDER BY a + $1 LIMIT $2"
        );
    }

    #[test]
    fn new_placeholders_do_not_reuse_a_bind_parameter() {
        assert_eq!(
            normalized("SELECT $1::text FROM t WHERE u = 'lit' AND v = $2"),
            "SELECT $1::TEXT FROM t WHERE u = $3 AND v = $2"
        );
        assert_ne!(
            normalized("SELECT * FROM t WHERE a = $1 AND b = 5"),
            normalized("SELECT * FROM t WHERE a = $1 AND b = $1"),
        );
    }

    #[test]
    fn the_sign_belongs_to_the_number() {
        assert_eq!(
            normalized("SELECT * FROM t WHERE x > -5 AND y IN (1, -2)"),
            normalized("SELECT * FROM t WHERE x > 5 AND y IN (1, 2, 3)"),
        );
        assert_eq!(normalized("SELECT a - 5, -a"), "SELECT a - $1, -a");
        assert_eq!(normalized("SELECT - -5"), "SELECT $1");
    }

    #[test]
    fn ordinals_in_parentheses_and_nested_sets_are_kept() {
        for sql in [
            "SELECT a, b FROM t ORDER BY (2)",
            "SELECT a, b FROM t GROUP BY (1, 2)",
            "SELECT a, b, c FROM t GROUP BY GROUPING SETS (ROLLUP (1, 2), (3))",
        ] {
            let text = normalized(sql);
            assert!(!text.contains('$'), "{sql}: {text}");
        }
    }

    #[test]
    fn a_function_body_is_kept() {
        for body in ["$$ SELECT 1 $$", "'SELECT 1'", "$f$ SELECT 'it''s' $f$"] {
            let sql = format!("CREATE FUNCTION f() RETURNS INT LANGUAGE sql AS {body}");
            let text = normalized(&sql);
            assert!(text.contains(body), "{text}");
            assert_eq!(normalized(&text), text);
            // The text parses again, so redaction can remove the body.
            let redacted = crate::sql_analysis::redact_sql(&text).expect("parses");
            assert!(!redacted.contains("SELECT"), "{redacted}");
        }
    }

    #[test]
    fn a_list_of_different_types_is_not_collapsed() {
        assert_eq!(
            normalized("SELECT * FROM t WHERE d IN (DATE '2024-01-01', TIMESTAMP '2024-01-02')"),
            "SELECT * FROM t WHERE d IN ($1::DATE, $2::TIMESTAMP)"
        );
    }

    /// Exports, bundles and redaction parse the normalized text again.
    #[test]
    fn normalized_text_is_a_fixed_point() {
        for sql in [
            "SELECT DATE '2024-01-01', -5, $1 FROM t GROUP BY 1, 2 ORDER BY 2",
            "SELECT * FROM t WHERE d IN (DATE '2024-01-01', DATE '2024-01-02') AND a = -1",
        ] {
            let once = normalized(sql);
            assert_eq!(normalized(&once), once);
        }
    }

    /// A single-element IN is equivalent to `=` and keeps the ordinary
    /// per-literal treatment.
    #[test]
    fn single_element_in_list_is_parameterised_normally() {
        let a = normalize_query_enhanced("SELECT * FROM t WHERE id IN (1)").unwrap();
        assert!(
            a.normalized_sql.contains('$'),
            "single-element IN should still be parameterised: {}",
            a.normalized_sql
        );
    }

    use super::*;

    #[test]
    fn test_basic_literal_normalization() {
        let sql = "SELECT * FROM users WHERE id = 123 AND name = 'John' AND active = true";
        let result = normalize_query_enhanced(sql).unwrap();

        assert!(result.successful);
        assert!(!result.truncated);
        assert_eq!(result.parameter_count, 3);
        assert!(result.normalized_sql.contains("$1"));
        assert!(result.normalized_sql.contains("$2"));
        assert!(result.normalized_sql.contains("$3"));
        assert_eq!(result.original_literals.len(), 3);

        // Check literal types
        assert!(
            result
                .original_literals
                .iter()
                .any(|l| l.literal_type == LiteralType::Number)
        );
        assert!(
            result
                .original_literals
                .iter()
                .any(|l| l.literal_type == LiteralType::String)
        );
        assert!(
            result
                .original_literals
                .iter()
                .any(|l| l.literal_type == LiteralType::Boolean)
        );
    }

    #[test]
    fn test_fingerprint_consistency() {
        let sql1 = "SELECT * FROM users WHERE id = 123 AND name = 'John'";
        let sql2 = "SELECT * FROM users WHERE id = 456 AND name = 'Jane'";

        let result1 = normalize_query_enhanced(sql1).unwrap();
        let result2 = normalize_query_enhanced(sql2).unwrap();

        // Should have the same fingerprint (same structure, different literals)
        assert_eq!(result1.fingerprint, result2.fingerprint);
    }

    #[test]
    fn fingerprint_is_pinned_to_xxh3_of_the_normalized_text() {
        let result = normalize_query_enhanced("SELECT * FROM users WHERE id = 1").unwrap();
        assert_eq!(
            result.fingerprint,
            format!("{:016x}", xxh3_64(result.normalized_sql.as_bytes()))
        );
        assert_eq!(result.fingerprint, "1c00ca4a990103b5");
    }

    #[test]
    fn test_complex_query_normalization() {
        let sql = r#"
            SELECT u.name, COUNT(*) as order_count
            FROM users u 
            JOIN orders o ON u.id = o.user_id 
            WHERE u.age > 25 
              AND o.total > 100.50 
              AND o.status = 'completed'
            GROUP BY u.name 
            HAVING COUNT(*) > 5
            ORDER BY order_count DESC
            LIMIT 10
        "#;

        let result = normalize_query_enhanced(sql).unwrap();

        eprintln!("Parameter count: {}", result.parameter_count);
        eprintln!("Normalized SQL: {}", result.normalized_sql);
        assert!(result.successful);
        // Note: Parameter counting may vary based on what gets normalized
        assert!(!result.fingerprint.is_empty());
    }

    #[test]
    fn test_in_list_normalization() {
        let sql = "SELECT * FROM users WHERE id IN (1, 2, 3, 4)";
        let result = normalize_query_enhanced(sql).unwrap();

        assert!(result.successful);
        // Deliberate behaviour change: an all-literal IN list collapses to a
        // single placeholder regardless of arity, so `IN (1,2,3)` and
        // `IN (1,2,3,4)` are one query group. Parameterising each element made
        // every distinct list length its own group, which fragments ORM batch
        // loads. This test previously asserted `parameter_count == 4`.
        assert_eq!(result.parameter_count, 1);
        assert!(result.normalized_sql.contains("$1"));
        assert!(
            !result.normalized_sql.contains("$2"),
            "the list should be one placeholder, not one per element: {}",
            result.normalized_sql
        );
    }

    #[test]
    fn test_literals_normalized_in_all_clauses() {
        // Literals outside SELECT/WHERE must also be parameterized so that
        // per-literal variants share one fingerprint.
        let cases = [
            // JOIN ON
            (
                "SELECT u.id FROM users u JOIN orders o ON o.user_id = u.id AND o.region = 'eu'",
                "SELECT u.id FROM users u JOIN orders o ON o.user_id = u.id AND o.region = 'us'",
            ),
            // HAVING
            (
                "SELECT user_id FROM orders GROUP BY user_id HAVING SUM(total) > 100",
                "SELECT user_id FROM orders GROUP BY user_id HAVING SUM(total) > 999",
            ),
            // ORDER BY expression + LIMIT/OFFSET
            (
                "SELECT id FROM t ORDER BY id + 1 LIMIT 10 OFFSET 5",
                "SELECT id FROM t ORDER BY id + 7 LIMIT 20 OFFSET 9",
            ),
            // CTE body
            (
                "WITH r AS (SELECT * FROM logs WHERE level = 'error') SELECT count(*) FROM r",
                "WITH r AS (SELECT * FROM logs WHERE level = 'warn') SELECT count(*) FROM r",
            ),
            // Function arguments and CASE
            (
                "SELECT coalesce(name, 'n/a'), CASE WHEN age > 18 THEN 'adult' ELSE 'minor' END FROM p",
                "SELECT coalesce(name, 'x'), CASE WHEN age > 21 THEN 'a' ELSE 'b' END FROM p",
            ),
            // Parenthesized predicate and cast
            (
                "SELECT * FROM t WHERE (a = 1 OR b = 2) AND c = '3'::int",
                "SELECT * FROM t WHERE (a = 9 OR b = 8) AND c = '7'::int",
            ),
        ];
        for (sql1, sql2) in cases {
            let r1 = normalize_query_enhanced(sql1).unwrap();
            let r2 = normalize_query_enhanced(sql2).unwrap();
            assert!(r1.successful, "normalization failed for: {}", sql1);
            assert!(
                r1.parameter_count > 0,
                "no literals normalized in: {} -> {}",
                sql1,
                r1.normalized_sql
            );
            assert_eq!(
                r1.fingerprint, r2.fingerprint,
                "same shape should share a fingerprint:\n  {}\n  {}\n  normalized: {} vs {}",
                sql1, sql2, r1.normalized_sql, r2.normalized_sql
            );
        }
    }

    #[test]
    fn test_dml_statements_normalized() {
        let pairs = [
            (
                "INSERT INTO users (name, age) VALUES ('John', 30)",
                "INSERT INTO users (name, age) VALUES ('Jane', 25)",
            ),
            (
                "UPDATE users SET name = 'John' WHERE id = 1",
                "UPDATE users SET name = 'Jane' WHERE id = 2",
            ),
            (
                "DELETE FROM users WHERE created_at < '2024-01-01'",
                "DELETE FROM users WHERE created_at < '2025-06-30'",
            ),
        ];
        for (sql1, sql2) in pairs {
            let r1 = normalize_query_enhanced(sql1).unwrap();
            let r2 = normalize_query_enhanced(sql2).unwrap();
            assert!(
                r1.parameter_count > 0,
                "DML literals not normalized in: {} -> {}",
                sql1,
                r1.normalized_sql
            );
            assert_eq!(
                r1.fingerprint, r2.fingerprint,
                "DML variants should share a fingerprint: {} vs {}",
                r1.normalized_sql, r2.normalized_sql
            );
        }
    }

    #[test]
    fn test_malformed_sql_handling() {
        let sql = "SELECT * FROM users WHERE id = 123 AND incomplete";
        let result = normalize_query_enhanced(sql).unwrap();

        // Note: sqlparser may accept this as valid (treating "incomplete" as a column reference)
        // Just verify the function doesn't panic
        if !result.successful {
            assert!(result.error_message.is_some());
            assert_eq!(result.normalized_sql, sql); // Should return original
        }
    }

    #[test]
    fn test_normalization_config() {
        let sql = "SELECT * FROM users WHERE id = 123 AND name = 'John'";

        let workload = crate::analysis::consolidated_config::WorkloadContext::default();
        let mut config = NormalizationConfig::for_workload(&workload);
        config.normalize_literals = false;

        let mut normalizer = QueryNormalizer::new(config);
        let result = normalizer.normalize(sql).unwrap();

        // Should not normalize literals when disabled
        assert_eq!(result.parameter_count, 0);
        assert!(!result.truncated);
        assert!(result.normalized_sql.contains("123"));
        assert!(result.normalized_sql.contains("'John'"));
    }

    #[test]
    fn test_parameter_limit_truncation() {
        // Separate literals rather than an IN list: an all-literal IN list now
        // collapses to a single parameter, so it can no longer be used to
        // exercise the limit.
        let sql = "SELECT * FROM users WHERE a = 1 AND b = 2 AND c = 3 AND d = 4 AND e = 5";

        // Create a config with very low parameter limit
        let workload = crate::analysis::consolidated_config::WorkloadContext::default();
        let mut config = NormalizationConfig::for_workload(&workload);
        config.max_parameters = 3;

        let mut normalizer = QueryNormalizer::new(config);
        let result = normalizer.normalize(sql).unwrap();

        // Should be marked as truncated and unsuccessful
        assert!(result.truncated);
        assert!(!result.successful);
        assert!(result.error_message.is_some());
        assert!(
            result
                .error_message
                .as_ref()
                .unwrap()
                .contains("parameter limit")
        );

        // Should have normalized up to the limit
        assert_eq!(result.parameter_count, 3);
        assert_eq!(result.original_literals.len(), 3);

        // The SQL should still be valid (partially normalized)
        assert!(result.normalized_sql.contains("$1"));
        assert!(result.normalized_sql.contains("$2"));
        assert!(result.normalized_sql.contains("$3"));
    }

    #[test]
    fn test_parameter_limit_boundary() {
        // See `test_parameter_limit_truncation` for why this is not an IN list.
        let sql = "SELECT * FROM users WHERE a = 1 AND b = 2 AND c = 3";

        // Set limit exactly at the number of parameters needed
        let workload = crate::analysis::consolidated_config::WorkloadContext::default();
        let mut config = NormalizationConfig::for_workload(&workload);
        config.max_parameters = 3;

        let mut normalizer = QueryNormalizer::new(config);
        let result = normalizer.normalize(sql).unwrap();

        // Should be successful (exactly at limit)
        assert!(!result.truncated);
        assert!(result.successful);
        assert!(result.error_message.is_none());
        assert_eq!(result.parameter_count, 3);
    }
}
