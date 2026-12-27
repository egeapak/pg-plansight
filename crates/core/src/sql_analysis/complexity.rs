//! Query complexity analysis and scoring
//!
//! This module provides sophisticated analysis of SQL query complexity,
//! including join complexity, subquery depth, function usage, and more.

use super::guarded_parse::parse_statements;
use crate::analysis::consolidated_config::ComplexityAnalysisConfig;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlparser::ast::{
    Expr, FromTable, Function, InTarget, JoinOperator, Query, Select, SelectItem, SetExpr,
    Statement, TableWithJoins, UpdateTableFromKind,
};
use std::collections::BTreeSet;

/// Overall complexity score and breakdown
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComplexityScore {
    /// Overall complexity score (0-100)
    pub total_score: f64,
    /// Individual component scores
    pub components: ComplexityComponents,
    /// Complexity classification
    pub classification: ComplexityClass,
    /// Detailed breakdown for analysis
    pub breakdown: ComplexityBreakdown,
}

/// Individual complexity component scores
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComplexityComponents {
    /// Join complexity (0-25)
    pub join_complexity: f64,
    /// Subquery complexity (0-20)
    pub subquery_complexity: f64,
    /// Function complexity (0-15)
    pub function_complexity: f64,
    /// Condition complexity (0-15)
    pub condition_complexity: f64,
    /// Aggregation complexity (0-10)
    pub aggregation_complexity: f64,
    /// Window function complexity (0-10)
    pub window_complexity: f64,
}

/// Complexity classification levels
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ComplexityClass {
    Simple,      // 0-24
    Moderate,    // 25-49
    Complex,     // 50-74
    VeryComplex, // 75-100
}

/// Detailed breakdown of complexity factors
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComplexityBreakdown {
    /// Number of tables involved
    pub table_count: usize,
    /// Number and types of joins
    pub join_info: JoinInfo,
    /// Subquery information
    pub subquery_info: SubqueryInfo,
    /// Function usage
    pub function_info: FunctionInfo,
    /// Condition complexity details
    pub condition_info: ConditionInfo,
    /// Aggregation details
    pub aggregation_info: AggregationInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinInfo {
    pub total_joins: usize,
    pub inner_joins: usize,
    pub outer_joins: usize,
    pub cross_joins: usize,
    pub self_joins: usize,
    pub max_join_depth: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubqueryInfo {
    pub total_subqueries: usize,
    pub correlated_subqueries: usize,
    pub max_nesting_level: usize,
    pub exists_subqueries: usize,
    pub in_subqueries: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionInfo {
    pub total_functions: usize,
    pub aggregate_functions: usize,
    pub window_functions: usize,
    pub scalar_functions: usize,
    pub unique_functions: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConditionInfo {
    pub where_conditions: usize,
    pub having_conditions: usize,
    pub join_conditions: usize,
    pub complex_expressions: usize,
    pub case_statements: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregationInfo {
    pub group_by_columns: usize,
    pub aggregate_functions: usize,
    pub having_clause: bool,
    pub distinct_aggregates: usize,
}

/// Query complexity analyzer
pub struct ComplexityAnalyzer {
    // Configuration for scoring weights
    join_weight: f64,
    subquery_weight: f64,
    function_weight: f64,
    condition_weight: f64,
    aggregation_weight: f64,
    #[allow(dead_code)]
    window_weight: f64,
    #[allow(dead_code)]
    enable_detailed_breakdown: bool,
}

impl Default for ComplexityAnalyzer {
    fn default() -> Self {
        Self {
            join_weight: 25.0,
            subquery_weight: 20.0,
            function_weight: 15.0,
            condition_weight: 15.0,
            aggregation_weight: 10.0,
            window_weight: 10.0,
            enable_detailed_breakdown: true,
        }
    }
}

impl ComplexityAnalyzer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create analyzer with specific configuration
    pub fn with_config(config: &ComplexityAnalysisConfig) -> Self {
        Self {
            join_weight: config.join_weight,
            subquery_weight: config.subquery_weight,
            function_weight: config.function_weight,
            condition_weight: config.condition_weight,
            aggregation_weight: config.aggregation_weight,
            window_weight: config.window_weight,
            enable_detailed_breakdown: config.enable_detailed_breakdown,
        }
    }

    /// Analyze the complexity of a SQL query
    pub fn analyze(&self, sql: &str) -> Result<ComplexityScore> {
        let statements = parse_statements(sql)
            .with_context(|| format!("Failed to parse SQL for complexity analysis: {}", sql))?;

        if statements.is_empty() {
            return Ok(self.create_simple_score());
        }

        // Analyze the first statement (most common case)
        let breakdown = self.analyze_statement(&statements[0])?;
        let components = self.calculate_component_scores(&breakdown);
        let total_score = self.calculate_total_score(&components);
        let classification = self.classify_complexity(total_score);

        Ok(ComplexityScore {
            total_score,
            components,
            classification,
            breakdown,
        })
    }

    /// Analyze a single SQL statement
    fn analyze_statement(&self, statement: &Statement) -> Result<ComplexityBreakdown> {
        match statement {
            Statement::Query(query) => self.analyze_query(query),
            _ => {
                let mut breakdown = self.create_simple_breakdown();
                self.analyze_modification(statement, &mut breakdown, 1)?;
                Ok(breakdown)
            }
        }
    }

    /// Analyze INSERT, UPDATE and DELETE. The written table counts as a table;
    /// `FROM` and `USING` tables count like those of a SELECT.
    fn analyze_modification(
        &self,
        statement: &Statement,
        breakdown: &mut ComplexityBreakdown,
        depth: usize,
    ) -> Result<()> {
        let filter = match statement {
            Statement::Insert(insert) => {
                breakdown.table_count += 1;
                // `DEFAULT VALUES` has no source that would set the level.
                breakdown.subquery_info.max_nesting_level =
                    breakdown.subquery_info.max_nesting_level.max(depth);
                if let Some(source) = &insert.source {
                    self.analyze_with(source.with.as_ref(), breakdown, depth)?;
                    self.analyze_query_body(&source.body, breakdown, depth)?;
                }
                return Ok(());
            }
            Statement::Update(update) => {
                self.analyze_tables(std::slice::from_ref(&update.table), breakdown)?;
                if let Some(
                    UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
                ) = &update.from
                {
                    self.analyze_tables(from, breakdown)?;
                }
                for assignment in &update.assignments {
                    self.analyze_expression(&assignment.value, breakdown, depth)?;
                }
                &update.selection
            }
            Statement::Delete(delete) => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) =
                    &delete.from;
                self.analyze_tables(from, breakdown)?;
                self.analyze_tables(delete.using.as_deref().unwrap_or_default(), breakdown)?;
                &delete.selection
            }
            _ => return Ok(()),
        };
        breakdown.subquery_info.max_nesting_level =
            breakdown.subquery_info.max_nesting_level.max(depth);
        if let Some(filter) = filter {
            breakdown.condition_info.where_conditions += self.count_conditions(filter);
            self.analyze_expression(filter, breakdown, depth + 1)?;
        }
        Ok(())
    }

    fn analyze_tables(
        &self,
        tables: &[TableWithJoins],
        breakdown: &mut ComplexityBreakdown,
    ) -> Result<()> {
        for table_with_joins in tables {
            breakdown.table_count += 1; // Count the main table
            breakdown.table_count += table_with_joins.joins.len(); // Count joined tables

            // Analyze joins
            self.analyze_table_joins(table_with_joins, breakdown)?;
        }
        Ok(())
    }

    /// Analyze a query for complexity
    fn analyze_query(&self, query: &Query) -> Result<ComplexityBreakdown> {
        let mut breakdown = self.create_simple_breakdown();
        self.analyze_with(query.with.as_ref(), &mut breakdown, 1)?;
        self.analyze_query_body(&query.body, &mut breakdown, 1)?;
        Ok(breakdown)
    }

    /// Analyze CTE bodies. A `WITH` clause holds full queries whose joins,
    /// subqueries, and conditions count toward complexity exactly like the
    /// main body — ORMs and analytics workloads put most of their weight there.
    fn analyze_with(
        &self,
        with: Option<&sqlparser::ast::With>,
        breakdown: &mut ComplexityBreakdown,
        depth: usize,
    ) -> Result<()> {
        if let Some(with) = with {
            for cte in &with.cte_tables {
                breakdown.subquery_info.total_subqueries += 1;
                self.analyze_with(cte.query.with.as_ref(), breakdown, depth + 1)?;
                self.analyze_query_body(&cte.query.body, breakdown, depth + 1)?;
            }
        }
        Ok(())
    }

    /// Analyze query body recursively
    fn analyze_query_body(
        &self,
        body: &SetExpr,
        breakdown: &mut ComplexityBreakdown,
        depth: usize,
    ) -> Result<()> {
        breakdown.subquery_info.max_nesting_level =
            breakdown.subquery_info.max_nesting_level.max(depth);

        match body {
            SetExpr::Select(select) => {
                self.analyze_select(select, breakdown, depth)?;
            }
            SetExpr::Query(query) => {
                self.analyze_with(query.with.as_ref(), breakdown, depth + 1)?;
                self.analyze_query_body(&query.body, breakdown, depth + 1)?;
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.analyze_query_body(left, breakdown, depth)?;
                self.analyze_query_body(right, breakdown, depth)?;
            }
            SetExpr::Insert(statement)
            | SetExpr::Update(statement)
            | SetExpr::Delete(statement) => {
                self.analyze_modification(statement, breakdown, depth)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Analyze SELECT statement
    fn analyze_select(
        &self,
        select: &Select,
        breakdown: &mut ComplexityBreakdown,
        depth: usize,
    ) -> Result<()> {
        // Count tables and analyze joins
        self.analyze_tables(&select.from, breakdown)?;

        // Analyze projections
        for item in &select.projection {
            self.analyze_select_item(item, breakdown, depth)?;
        }

        // Analyze WHERE clause
        if let Some(ref where_expr) = select.selection {
            breakdown.condition_info.where_conditions += self.count_conditions(where_expr);
            self.analyze_expression(where_expr, breakdown, depth + 1)?;
        }

        // Analyze GROUP BY
        breakdown.aggregation_info.group_by_columns = match &select.group_by {
            sqlparser::ast::GroupByExpr::All(_) => 1,
            sqlparser::ast::GroupByExpr::Expressions(exprs, _) => exprs.len(),
        };

        // Analyze HAVING clause
        if let Some(ref having_expr) = select.having {
            breakdown.aggregation_info.having_clause = true;
            breakdown.condition_info.having_conditions += self.count_conditions(having_expr);
            self.analyze_expression(having_expr, breakdown, depth + 1)?;
        }

        Ok(())
    }

    /// Analyze SELECT item (column, expression, etc.)
    fn analyze_select_item(
        &self,
        item: &SelectItem,
        breakdown: &mut ComplexityBreakdown,
        depth: usize,
    ) -> Result<()> {
        match item {
            SelectItem::UnnamedExpr(expr) => {
                self.analyze_expression(expr, breakdown, depth)?;
            }
            SelectItem::ExprWithAlias { expr, .. } => {
                self.analyze_expression(expr, breakdown, depth)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Analyze expression for complexity
    fn analyze_expression(
        &self,
        expr: &Expr,
        breakdown: &mut ComplexityBreakdown,
        depth: usize,
    ) -> Result<()> {
        match expr {
            Expr::Function(func) => {
                self.analyze_function(func, breakdown)?;
            }
            Expr::Subquery(query) => {
                breakdown.subquery_info.total_subqueries += 1;
                self.analyze_query_body(&query.body, breakdown, depth + 1)?;
            }
            Expr::Exists { subquery, .. } => {
                breakdown.subquery_info.exists_subqueries += 1;
                breakdown.subquery_info.total_subqueries += 1;
                self.analyze_query_body(&subquery.body, breakdown, depth + 1)?;
            }
            Expr::In {
                expr,
                target: InTarget::Subquery(subquery),
                ..
            } => {
                breakdown.subquery_info.in_subqueries += 1;
                breakdown.subquery_info.total_subqueries += 1;
                self.analyze_expression(expr, breakdown, depth)?;
                self.analyze_query_body(&subquery.body, breakdown, depth + 1)?;
            }
            Expr::Case {
                conditions,
                else_result,
                ..
            } => {
                breakdown.condition_info.case_statements += 1;
                for case_when in conditions {
                    self.analyze_expression(&case_when.condition, breakdown, depth)?;
                    self.analyze_expression(&case_when.result, breakdown, depth)?;
                }
                if let Some(else_expr) = else_result {
                    self.analyze_expression(else_expr, breakdown, depth)?;
                }
            }
            Expr::BinaryOp { left, right, .. } => {
                self.analyze_expression(left, breakdown, depth)?;
                self.analyze_expression(right, breakdown, depth)?;
            }
            Expr::UnaryOp { expr, .. } => {
                self.analyze_expression(expr, breakdown, depth)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Analyze function for complexity
    fn analyze_function(&self, func: &Function, breakdown: &mut ComplexityBreakdown) -> Result<()> {
        breakdown.function_info.total_functions += 1;

        let func_name = func.name.to_string().to_lowercase();
        breakdown
            .function_info
            .unique_functions
            .insert(func_name.clone());

        // Classify function type
        if self.is_aggregate_function(&func_name) {
            breakdown.function_info.aggregate_functions += 1;
            breakdown.aggregation_info.aggregate_functions += 1;
        } else if self.is_window_function(&func_name) {
            breakdown.function_info.window_functions += 1;
        } else {
            breakdown.function_info.scalar_functions += 1;
        }

        // Analyze function arguments
        if let sqlparser::ast::FunctionArguments::List(args) = &func.args {
            for arg in &args.args {
                match arg {
                    sqlparser::ast::FunctionArg::Unnamed(
                        sqlparser::ast::FunctionArgExpr::Expr(expr),
                    ) => {
                        self.analyze_expression(expr, breakdown, 0)?;
                    }
                    sqlparser::ast::FunctionArg::Named {
                        arg: sqlparser::ast::FunctionArgExpr::Expr(expr),
                        ..
                    } => {
                        self.analyze_expression(expr, breakdown, 0)?;
                    }
                    _ => {}
                }
            }
        }

        Ok(())
    }

    /// Analyze joins in a table with joins
    fn analyze_table_joins(
        &self,
        table_with_joins: &sqlparser::ast::TableWithJoins,
        breakdown: &mut ComplexityBreakdown,
    ) -> Result<()> {
        breakdown.join_info.total_joins += table_with_joins.joins.len();

        for join in &table_with_joins.joins {
            match &join.join_operator {
                JoinOperator::Inner(_) => breakdown.join_info.inner_joins += 1,
                // Note: sqlparser has both short forms (Left/Right) and long forms (LeftOuter/RightOuter/FullOuter)
                JoinOperator::Left(_)
                | JoinOperator::Right(_)
                | JoinOperator::LeftOuter(_)
                | JoinOperator::RightOuter(_)
                | JoinOperator::FullOuter(_) => breakdown.join_info.outer_joins += 1,
                JoinOperator::CrossJoin(_) => breakdown.join_info.cross_joins += 1,
                _ => {}
            }

            // Count join conditions
            if let JoinOperator::Inner(constraint)
            | JoinOperator::Left(constraint)
            | JoinOperator::Right(constraint)
            | JoinOperator::LeftOuter(constraint)
            | JoinOperator::RightOuter(constraint)
            | JoinOperator::FullOuter(constraint) = &join.join_operator
                && let sqlparser::ast::JoinConstraint::On(expr) = constraint
            {
                breakdown.condition_info.join_conditions += self.count_conditions(expr);
            }
        }
        Ok(())
    }

    /// Count conditions in an expression
    #[allow(clippy::only_used_in_recursion)]
    fn count_conditions(&self, expr: &Expr) -> usize {
        match expr {
            Expr::BinaryOp { left, right, op } => {
                let mut count = 1; // This condition itself
                if matches!(
                    op,
                    sqlparser::ast::BinaryOperator::And | sqlparser::ast::BinaryOperator::Or
                ) {
                    count += self.count_conditions(left);
                    count += self.count_conditions(right);
                }
                count
            }
            _ => 1,
        }
    }

    /// Check if function is an aggregate function
    fn is_aggregate_function(&self, func_name: &str) -> bool {
        matches!(
            func_name,
            "count"
                | "sum"
                | "avg"
                | "min"
                | "max"
                | "array_agg"
                | "string_agg"
                | "bool_and"
                | "bool_or"
                | "every"
                | "stddev"
                | "variance"
        )
    }

    /// Check if function is a window function
    fn is_window_function(&self, func_name: &str) -> bool {
        matches!(
            func_name,
            "row_number"
                | "rank"
                | "dense_rank"
                | "lag"
                | "lead"
                | "first_value"
                | "last_value"
                | "nth_value"
                | "percent_rank"
                | "cume_dist"
                | "ntile"
        )
    }

    /// Calculate component scores based on breakdown
    fn calculate_component_scores(&self, breakdown: &ComplexityBreakdown) -> ComplexityComponents {
        ComplexityComponents {
            join_complexity: self.calculate_join_score(&breakdown.join_info),
            subquery_complexity: self.calculate_subquery_score(&breakdown.subquery_info),
            function_complexity: self.calculate_function_score(&breakdown.function_info),
            condition_complexity: self.calculate_condition_score(&breakdown.condition_info),
            aggregation_complexity: self.calculate_aggregation_score(&breakdown.aggregation_info),
            window_complexity: self.calculate_window_score(&breakdown.function_info),
        }
    }

    /// Calculate join complexity score
    fn calculate_join_score(&self, join_info: &JoinInfo) -> f64 {
        let base_score = (join_info.total_joins as f64 * 3.0).min(15.0);
        let outer_join_penalty = join_info.outer_joins as f64 * 2.0;
        let cross_join_penalty = join_info.cross_joins as f64 * 3.0;

        (base_score + outer_join_penalty + cross_join_penalty).min(self.join_weight)
    }

    /// Calculate subquery complexity score
    fn calculate_subquery_score(&self, subquery_info: &SubqueryInfo) -> f64 {
        let base_score = (subquery_info.total_subqueries as f64 * 5.0).min(15.0);
        let nesting_penalty = (subquery_info.max_nesting_level as f64 * 2.0).min(5.0);

        (base_score + nesting_penalty).min(self.subquery_weight)
    }

    /// Calculate function complexity score
    fn calculate_function_score(&self, function_info: &FunctionInfo) -> f64 {
        let base_score = (function_info.total_functions as f64 * 1.5).min(10.0);
        let unique_penalty = (function_info.unique_functions.len() as f64 * 1.0).min(5.0);

        (base_score + unique_penalty).min(self.function_weight)
    }

    /// Calculate condition complexity score
    fn calculate_condition_score(&self, condition_info: &ConditionInfo) -> f64 {
        let total_conditions = condition_info.where_conditions
            + condition_info.having_conditions
            + condition_info.join_conditions;
        let base_score = (total_conditions as f64 * 1.5).min(10.0);
        let case_penalty = (condition_info.case_statements as f64 * 2.0).min(5.0);

        (base_score + case_penalty).min(self.condition_weight)
    }

    /// Calculate aggregation complexity score
    fn calculate_aggregation_score(&self, aggregation_info: &AggregationInfo) -> f64 {
        let base_score = (aggregation_info.group_by_columns as f64 * 2.0).min(6.0);
        let agg_score = (aggregation_info.aggregate_functions as f64 * 1.5).min(4.0);

        (base_score + agg_score).min(self.aggregation_weight)
    }

    /// Calculate window function complexity score
    fn calculate_window_score(&self, function_info: &FunctionInfo) -> f64 {
        (function_info.window_functions as f64 * 3.0).min(self.window_weight)
    }

    /// Calculate total complexity score
    fn calculate_total_score(&self, components: &ComplexityComponents) -> f64 {
        components.join_complexity
            + components.subquery_complexity
            + components.function_complexity
            + components.condition_complexity
            + components.aggregation_complexity
            + components.window_complexity
    }

    /// Classify complexity based on total score
    fn classify_complexity(&self, score: f64) -> ComplexityClass {
        match score {
            s if s < 25.0 => ComplexityClass::Simple,
            s if s < 50.0 => ComplexityClass::Moderate,
            s if s < 75.0 => ComplexityClass::Complex,
            _ => ComplexityClass::VeryComplex,
        }
    }

    /// Create a simple score for empty or invalid queries
    fn create_simple_score(&self) -> ComplexityScore {
        ComplexityScore {
            total_score: 0.0,
            components: ComplexityComponents {
                join_complexity: 0.0,
                subquery_complexity: 0.0,
                function_complexity: 0.0,
                condition_complexity: 0.0,
                aggregation_complexity: 0.0,
                window_complexity: 0.0,
            },
            classification: ComplexityClass::Simple,
            breakdown: self.create_simple_breakdown(),
        }
    }

    /// Create a simple breakdown for empty or invalid queries
    fn create_simple_breakdown(&self) -> ComplexityBreakdown {
        ComplexityBreakdown {
            table_count: 0,
            join_info: JoinInfo {
                total_joins: 0,
                inner_joins: 0,
                outer_joins: 0,
                cross_joins: 0,
                self_joins: 0,
                max_join_depth: 0,
            },
            subquery_info: SubqueryInfo {
                total_subqueries: 0,
                correlated_subqueries: 0,
                max_nesting_level: 0,
                exists_subqueries: 0,
                in_subqueries: 0,
            },
            function_info: FunctionInfo {
                total_functions: 0,
                aggregate_functions: 0,
                window_functions: 0,
                scalar_functions: 0,
                unique_functions: BTreeSet::new(),
            },
            condition_info: ConditionInfo {
                where_conditions: 0,
                having_conditions: 0,
                join_conditions: 0,
                complex_expressions: 0,
                case_statements: 0,
            },
            aggregation_info: AggregationInfo {
                group_by_columns: 0,
                aggregate_functions: 0,
                having_clause: false,
                distinct_aggregates: 0,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simple_query_complexity() {
        let analyzer = ComplexityAnalyzer::new();
        let result = analyzer.analyze("SELECT id, name FROM users").unwrap();

        assert_eq!(result.classification, ComplexityClass::Simple);
        assert!(result.total_score < 10.0);
        assert_eq!(result.breakdown.table_count, 1);
        assert_eq!(result.breakdown.join_info.total_joins, 0);
    }

    #[test]
    fn test_complex_join_query() {
        let analyzer = ComplexityAnalyzer::new();
        let sql = r#"
            SELECT u.name, o.total, p.name as product_name
            FROM users u
            INNER JOIN orders o ON u.id = o.user_id
            LEFT JOIN order_items oi ON o.id = oi.order_id
            LEFT JOIN products p ON oi.product_id = p.id
            WHERE u.active = true
              AND o.status = 'completed'
              AND o.created_at > '2024-01-01'
        "#;
        let result = analyzer.analyze(sql).unwrap();

        // Debug output
        eprintln!("Total score: {}", result.total_score);
        eprintln!("Classification: {:?}", result.classification);
        eprintln!("Components:");
        eprintln!("  join_complexity: {}", result.components.join_complexity);
        eprintln!(
            "  subquery_complexity: {}",
            result.components.subquery_complexity
        );
        eprintln!(
            "  function_complexity: {}",
            result.components.function_complexity
        );
        eprintln!(
            "  condition_complexity: {}",
            result.components.condition_complexity
        );
        eprintln!(
            "  aggregation_complexity: {}",
            result.components.aggregation_complexity
        );
        eprintln!(
            "  window_complexity: {}",
            result.components.window_complexity
        );
        eprintln!("Breakdown:");
        eprintln!("  Total joins: {}", result.breakdown.join_info.total_joins);
        eprintln!("  Inner joins: {}", result.breakdown.join_info.inner_joins);
        eprintln!("  Outer joins: {}", result.breakdown.join_info.outer_joins);
        eprintln!(
            "  Where conditions: {}",
            result.breakdown.condition_info.where_conditions
        );
        eprintln!(
            "  Join conditions: {}",
            result.breakdown.condition_info.join_conditions
        );

        assert!(
            result.classification != ComplexityClass::Simple,
            "Expected non-Simple classification but got {:?} (total score: {})",
            result.classification,
            result.total_score
        );
        assert!(result.components.join_complexity > 5.0);
        assert_eq!(result.breakdown.join_info.total_joins, 3);
        assert_eq!(result.breakdown.join_info.inner_joins, 1);
        assert_eq!(result.breakdown.join_info.outer_joins, 2);
    }

    #[test]
    fn test_cte_body_counts_toward_complexity() {
        let analyzer = ComplexityAnalyzer::new();
        let sql = r#"
            WITH heavy AS (
                SELECT a.x FROM a
                JOIN b ON a.id = b.a_id
                JOIN c ON b.id = c.b_id
                JOIN d ON c.id = d.c_id
                WHERE a.created_at > '2024-01-01'
                  AND EXISTS (SELECT 1 FROM e WHERE e.a_id = a.id)
            )
            SELECT * FROM heavy
        "#;
        let result = analyzer.analyze(sql).unwrap();

        assert_eq!(
            result.breakdown.join_info.total_joins, 3,
            "joins inside the CTE body must be counted"
        );
        assert!(
            result.breakdown.subquery_info.total_subqueries >= 2,
            "the CTE and its EXISTS subquery must be counted, got {}",
            result.breakdown.subquery_info.total_subqueries
        );
        assert_ne!(
            result.classification,
            ComplexityClass::Simple,
            "WITH-heavy query classified Simple (score: {})",
            result.total_score
        );
    }

    #[test]
    fn test_subquery_complexity() {
        let analyzer = ComplexityAnalyzer::new();
        let sql = r#"
            SELECT * FROM users u 
            WHERE EXISTS (
                SELECT 1 FROM orders o 
                WHERE o.user_id = u.id 
                  AND o.total > (SELECT AVG(total) FROM orders)
            )
        "#;
        let result = analyzer.analyze(sql).unwrap();

        assert!(result.components.subquery_complexity > 5.0);
        assert_eq!(result.breakdown.subquery_info.total_subqueries, 2);
        assert_eq!(result.breakdown.subquery_info.exists_subqueries, 1);
        assert!(result.breakdown.subquery_info.max_nesting_level >= 2);
    }

    #[test]
    fn test_function_complexity() {
        let analyzer = ComplexityAnalyzer::new();
        let sql = r#"
            SELECT 
                COUNT(*) as total_orders,
                AVG(total) as avg_total,
                CASE 
                    WHEN total > 1000 THEN 'high'
                    WHEN total > 100 THEN 'medium'
                    ELSE 'low'
                END as category
            FROM orders 
            GROUP BY user_id
            HAVING COUNT(*) > 5
        "#;
        let result = analyzer.analyze(sql).unwrap();

        assert!(result.components.function_complexity > 0.0);
        assert!(result.components.aggregation_complexity > 0.0);
        // COUNT(*) appears twice (SELECT and HAVING) + AVG(total) = 3 total
        assert_eq!(result.breakdown.function_info.aggregate_functions, 3);
        assert_eq!(result.breakdown.condition_info.case_statements, 1);
        assert!(result.breakdown.aggregation_info.having_clause);
    }

    #[test]
    fn test_very_complex_query() {
        let analyzer = ComplexityAnalyzer::new();
        let sql = r#"
            WITH monthly_sales AS (
                SELECT 
                    user_id,
                    DATE_TRUNC('month', created_at) as month,
                    SUM(total) as monthly_total,
                    COUNT(*) as order_count,
                    ROW_NUMBER() OVER (PARTITION BY user_id ORDER BY SUM(total) DESC) as rank
                FROM orders o
                WHERE EXISTS (
                    SELECT 1 FROM order_items oi 
                    JOIN products p ON oi.product_id = p.id
                    WHERE oi.order_id = o.id AND p.category = 'electronics'
                )
                GROUP BY user_id, DATE_TRUNC('month', created_at)
            )
            SELECT 
                u.name,
                ms.monthly_total,
                CASE 
                    WHEN ms.rank = 1 THEN 'top_customer'
                    WHEN ms.rank <= 5 THEN 'high_value'
                    ELSE 'regular'
                END as customer_tier,
                LAG(ms.monthly_total) OVER (PARTITION BY ms.user_id ORDER BY ms.month) as prev_month_total
            FROM monthly_sales ms
            JOIN users u ON ms.user_id = u.id
            WHERE ms.rank <= 10
              AND ms.monthly_total > (
                  SELECT AVG(monthly_total) * 1.5 
                  FROM monthly_sales 
                  WHERE month = ms.month
              )
            ORDER BY ms.monthly_total DESC
        "#;
        let result = analyzer.analyze(sql).unwrap();

        // This query has CTEs, window functions, subqueries, joins - should be at least Moderate
        assert!(
            matches!(
                result.classification,
                ComplexityClass::Moderate | ComplexityClass::Complex | ComplexityClass::VeryComplex
            ),
            "Expected Moderate, Complex or VeryComplex but got {:?} (score: {})",
            result.classification,
            result.total_score
        );
        assert!(
            result.total_score > 25.0,
            "Score should be > 25 for this complex query, got {}",
            result.total_score
        );

        // Should have scores in multiple categories
        assert!(result.components.join_complexity > 0.0);
        assert!(result.components.subquery_complexity > 0.0);
        assert!(result.components.function_complexity > 0.0);
        assert!(result.components.window_complexity > 0.0);
    }

    #[test]
    fn test_deterministic_results() {
        let analyzer = ComplexityAnalyzer::new();
        let sql = r#"
            SELECT 
                COUNT(*) as total,
                AVG(amount) as avg_amount,
                SUM(amount) as sum_amount,
                MIN(created_at) as earliest,
                MAX(created_at) as latest,
                SUBSTRING(name, 1, 10) as short_name,
                UPPER(status) as status_upper,
                COALESCE(description, 'N/A') as desc_clean
            FROM transactions
            WHERE amount > 100
              AND status IN ('active', 'pending', 'completed')
              AND created_at >= '2024-01-01'
            GROUP BY SUBSTRING(name, 1, 10), UPPER(status)
            HAVING COUNT(*) > 5
            ORDER BY avg_amount DESC
        "#;

        // Run analysis multiple times to ensure deterministic results
        let result1 = analyzer.analyze(sql).unwrap();
        let result2 = analyzer.analyze(sql).unwrap();
        let result3 = analyzer.analyze(sql).unwrap();

        // All results should be identical
        assert_eq!(result1.total_score, result2.total_score);
        assert_eq!(result2.total_score, result3.total_score);

        assert_eq!(result1.classification, result2.classification);
        assert_eq!(result2.classification, result3.classification);

        // Breakdown should be identical
        assert_eq!(
            result1.breakdown.function_info.total_functions,
            result2.breakdown.function_info.total_functions
        );
        assert_eq!(
            result2.breakdown.function_info.total_functions,
            result3.breakdown.function_info.total_functions
        );

        // Most importantly, unique_functions set should be deterministic
        assert_eq!(
            result1.breakdown.function_info.unique_functions,
            result2.breakdown.function_info.unique_functions
        );
        assert_eq!(
            result2.breakdown.function_info.unique_functions,
            result3.breakdown.function_info.unique_functions
        );

        // Check that BTreeSet gives us a deterministic ordered collection
        let functions_vec1: Vec<_> = result1
            .breakdown
            .function_info
            .unique_functions
            .iter()
            .collect();
        let functions_vec2: Vec<_> = result2
            .breakdown
            .function_info
            .unique_functions
            .iter()
            .collect();
        let functions_vec3: Vec<_> = result3
            .breakdown
            .function_info
            .unique_functions
            .iter()
            .collect();

        assert_eq!(functions_vec1, functions_vec2);
        assert_eq!(functions_vec2, functions_vec3);

        // Verify that we have a reasonable number of unique functions
        // Note: sqlparser 0.57 may not recognize SUBSTRING as a standard function
        // We get: COUNT, AVG, SUM, MIN, MAX, UPPER, COALESCE = 7 functions
        assert!(
            result1.breakdown.function_info.unique_functions.len() >= 7,
            "Expected >= 7 unique functions but got {}: {:?}",
            result1.breakdown.function_info.unique_functions.len(),
            result1.breakdown.function_info.unique_functions
        );
    }
}
