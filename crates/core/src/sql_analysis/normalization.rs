//! Advanced SQL query normalization using AST parsing
//!
//! This module replaces the simple regex-based normalization with a sophisticated
//! AST-based approach that properly handles all types of literals and expressions.

use crate::analysis::consolidated_config::NormalizationConfig;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlparser::ast::{Expr, InTarget, Statement, Value, visit_expressions_mut};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use std::ops::ControlFlow;
use xxhash_rust::xxh3::xxh3_64;

/// Information about a literal value that was normalized
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiteralInfo {
    /// Position in the parameter list (1-based)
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
    config: NormalizationConfig,
    literals: Vec<LiteralInfo>,
    truncated: bool,
}

impl QueryNormalizer {
    /// Create a new normalizer with the given configuration
    pub fn new(config: NormalizationConfig) -> Self {
        Self {
            parameter_counter: 0,
            config,
            literals: Vec::new(),
            truncated: false,
        }
    }

    /// Normalize a SQL query, returning detailed results
    pub fn normalize(&mut self, sql: &str) -> Result<NormalizationResult> {
        // Reset state for new query
        self.parameter_counter = 0;
        self.literals.clear();
        self.truncated = false;

        let dialect = PostgreSqlDialect {};
        let mut statements = Parser::parse_sql(&dialect, sql)
            .with_context(|| format!("Failed to parse SQL: {}", sql))?;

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

            if let Expr::Value(value_with_span) = expr
                && self.should_normalize_value(&value_with_span.value)
                && let Some(placeholder) = self.add_parameter(&value_with_span.value, "expression")
            {
                value_with_span.value = Value::Placeholder(placeholder);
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
                && list.iter().all(
                    |item| matches!(item, Expr::Value(v) if self.should_normalize_value(&v.value)),
                )
            {
                let span = match &list[0] {
                    Expr::Value(v) => v.span,
                    _ => return ControlFlow::Continue(()),
                };
                // One parameter stands for the whole list, whatever its length.
                if let Some(placeholder) =
                    self.add_parameter(&Value::Number("0".to_string(), false), "in_list")
                {
                    *list = vec![Expr::Value(Value::Placeholder(placeholder).with_span(span))];
                }
            }
            ControlFlow::Continue(())
        });
    }

    /// Check if a value should be normalized
    fn should_normalize_value(&self, value: &Value) -> bool {
        matches!(
            value,
            Value::SingleQuotedString(_)
                | Value::DoubleQuotedString(_)
                | Value::EscapedStringLiteral(_)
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
    fn add_parameter(&mut self, value: &Value, context: &str) -> Option<String> {
        if self.parameter_counter >= self.config.max_parameters {
            // Mark as truncated and stop normalization
            self.truncated = true;
            return None;
        }

        self.parameter_counter += 1;

        let literal_type = match value {
            Value::SingleQuotedString(_)
            | Value::DoubleQuotedString(_)
            | Value::EscapedStringLiteral(_) => LiteralType::String,
            Value::Number(_, _) => LiteralType::Number,
            Value::Boolean(_) => LiteralType::Boolean,
            Value::Null => LiteralType::Null,
            _ => LiteralType::String, // fallback
        };

        let literal_info = LiteralInfo {
            position: self.parameter_counter,
            literal_type,
            original_value: format!("{}", value),
            context: context.to_string(),
        };

        self.literals.push(literal_info);
        Some(format!("${}", self.parameter_counter))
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
