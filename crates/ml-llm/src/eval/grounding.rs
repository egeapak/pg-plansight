//! Deterministic grounding verifier checking emitted summaries against the
//! ground-truth [`ParsedPlan`] and [`CombinedAnalysisResult`].
//!
//! Catches three classes of hallucination:
//! 1. **Table / index hallucination**: referencing a relation or index name not
//!    present in the plan tree or finding metadata.
//! 2. **Operator hallucination**: claiming a PostgreSQL plan operator occurred
//!    when that operator does not appear in the plan tree.
//! 3. **Numeric mismatch**: citing a quantitative figure that is not within
//!    ±5% of any ground-truth metric in the plan or findings.

use crate::prompt::canonical_operator_name;
use hashbrown::HashSet;
use pg_plansight_core::{CombinedAnalysisResult, NodeType, ParsedPlan, PlanNode, ScanType};

/// Structured output of [`GroundingVerifier::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroundingReport {
    pub table_violations: Vec<String>,
    pub operator_violations: Vec<String>,
    pub numeric_violations: Vec<String>,
    pub strict_pass: bool,
}

/// Deterministic verifier that validates LLM or template summaries against a
/// [`ParsedPlan`] and [`CombinedAnalysisResult`].
#[derive(Debug, Clone)]
pub struct GroundingVerifier {
    /// Relative tolerance for numeric checks (default `0.05` = ±5%).
    pub numeric_tolerance: f64,
}

impl Default for GroundingVerifier {
    fn default() -> Self {
        Self {
            numeric_tolerance: 0.05,
        }
    }
}

impl GroundingVerifier {
    pub fn new() -> Self {
        Self::default()
    }

    /// Verify `summary` against `plan` and `analysis`.
    pub fn verify(
        &self,
        summary: &str,
        plan: &ParsedPlan,
        analysis: &CombinedAnalysisResult,
    ) -> GroundingReport {
        let gt = GroundTruth::extract(plan, analysis);
        let diagnostic = split_diagnostic_section(summary);

        let table_violations = check_tables_and_indexes(diagnostic, &gt.relations);
        let operator_violations = check_operators(diagnostic, &gt.operators);
        let numeric_violations = check_numbers(diagnostic, &gt.numbers, self.numeric_tolerance);

        let strict_pass = table_violations.is_empty()
            && operator_violations.is_empty()
            && numeric_violations.is_empty();

        GroundingReport {
            table_violations,
            operator_violations,
            numeric_violations,
            strict_pass,
        }
    }
}

struct GroundTruth {
    relations: HashSet<String>,
    operators: HashSet<&'static str>,
    numbers: Vec<f64>,
}

impl GroundTruth {
    fn extract(plan: &ParsedPlan, analysis: &CombinedAnalysisResult) -> Self {
        let mut relations = HashSet::new();
        let mut operators = HashSet::new();
        let mut numbers = Vec::new();

        if let Some(ms) = plan.planning_time_ms {
            numbers.push(ms);
        }
        if let Some(ms) = plan.execution_time_ms {
            numbers.push(ms);
        }

        collect_node_truth(&plan.root, &mut relations, &mut operators, &mut numbers);

        numbers.push(analysis.summary.total_findings as f64);
        for finding in analysis.all_findings() {
            for &val in finding.evidence.values() {
                if val.is_finite() {
                    numbers.push(val);
                }
            }
            for (k, v) in &finding.metadata {
                let kl = k.to_lowercase();
                if kl.contains("table")
                    || kl.contains("index")
                    || kl.contains("relation")
                    || kl.contains("column")
                {
                    let cleaned = clean_ident(v);
                    if !cleaned.is_empty() {
                        relations.insert(cleaned);
                    }
                }
            }
        }

        Self {
            relations,
            operators,
            numbers,
        }
    }
}

fn collect_node_truth(
    node: &PlanNode,
    relations: &mut HashSet<String>,
    operators: &mut HashSet<&'static str>,
    numbers: &mut Vec<f64>,
) {
    let op = canonical_operator_name(&node.node_type);
    operators.insert(op);
    if op == "Nested Loop Left Join" {
        operators.insert("Nested Loop");
    }

    match &node.node_type {
        NodeType::Scan(ScanType::SeqScan { table })
        | NodeType::Scan(ScanType::BitmapHeapScan { table, .. })
        | NodeType::Scan(ScanType::ParallelBitmapHeapScan { table, .. }) => {
            insert_table_ref(table, relations);
        }
        NodeType::Scan(ScanType::IndexScan { table, index, .. }) => {
            insert_table_ref(table, relations);
            if let Some(idx) = index {
                relations.insert(clean_ident(&idx.name));
            }
        }
        NodeType::Scan(ScanType::BitmapIndexScan { index: Some(idx) }) => {
            relations.insert(clean_ident(&idx.name));
        }
        _ => {}
    }

    for prop_key in ["Relation Name", "Index Name", "Alias"] {
        if let Some(val) = node.get_property(prop_key) {
            let cleaned = clean_ident(&val);
            if !cleaned.is_empty() {
                relations.insert(cleaned);
            }
        }
    }

    numbers.push(node.cost.startup_cost);
    numbers.push(node.cost.min_total_cost);
    numbers.push(node.cost.max_total_cost);
    numbers.push(node.cost.estimated_rows as f64);
    numbers.push(node.cost.estimated_width as f64);

    if let Some(act) = &node.actuals {
        if let Some(ms) = act.actual_time_ms {
            numbers.push(ms);
        }
        if let Some(rows) = act.actual_rows {
            numbers.push(rows as f64);
            let est = node.cost.estimated_rows.max(1) as f64;
            let act_f = rows.max(1) as f64;
            numbers.push(act_f / est);
            numbers.push(est / act_f);
            if let Some(loops) = act.actual_loops {
                numbers.push(loops as f64);
                numbers.push((rows as f64) * (loops as f64));
            }
        } else if let Some(loops) = act.actual_loops {
            numbers.push(loops as f64);
        }
    }

    for child in &node.children {
        collect_node_truth(child, relations, operators, numbers);
    }
}

fn insert_table_ref(table: &pg_plansight_core::TableReference, relations: &mut HashSet<String>) {
    let name = clean_ident(&table.name);
    if !name.is_empty() {
        relations.insert(name.clone());
    }
    if let Some(schema) = &table.schema {
        let s = clean_ident(schema);
        if !s.is_empty() {
            relations.insert(s.clone());
            relations.insert(format!("{s}.{name}"));
        }
    }
    if let Some(alias) = &table.alias {
        let a = clean_ident(alias);
        if !a.is_empty() {
            relations.insert(a);
        }
    }
}

fn split_diagnostic_section(summary: &str) -> &str {
    ["Fix:", "Recommendation:", "Suggestion:"]
        .iter()
        .filter_map(|marker| summary.find(marker))
        .min()
        .map_or(summary, |idx| &summary[..idx])
}

const STOPWORDS: &[&str] = &[
    "a",
    "an",
    "and",
    "are",
    "as",
    "at",
    "be",
    "btree",
    "by",
    "column",
    "columns",
    "consider",
    "cost",
    "create",
    "creation",
    "disk",
    "during",
    "estimated",
    "filter",
    "for",
    "from",
    "gin",
    "gist",
    "hash",
    "in",
    "index",
    "indexes",
    "indexing",
    "into",
    "is",
    "it",
    "join",
    "joins",
    "key",
    "keys",
    "large",
    "loop",
    "loops",
    "memory",
    "merge",
    "missing",
    "nested",
    "node",
    "of",
    "on",
    "only",
    "or",
    "plan",
    "predicate",
    "predicates",
    "query",
    "row",
    "rows",
    "scan",
    "scans",
    "selectivity",
    "seq",
    "sequential",
    "sort",
    "spill",
    "statistics",
    "table",
    "tables",
    "that",
    "the",
    "this",
    "to",
    "usage",
    "using",
    "where",
    "with",
    "work_mem",
];

fn is_stopword(token: &str) -> bool {
    STOPWORDS.binary_search(&token).is_ok()
}

fn clean_ident(raw: &str) -> String {
    raw.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ',' | '.' | ';' | ':' | '(' | ')')
    })
    .to_lowercase()
}

fn check_tables_and_indexes(summary: &str, known: &HashSet<String>) -> Vec<String> {
    let mut violations = Vec::new();
    let tokens: Vec<&str> = summary.split_whitespace().collect();

    for i in 0..tokens.len() {
        let cur = clean_ident(tokens[i]);

        // Check backticked identifiers anywhere in the summary.
        let trimmed_tok =
            tokens[i].trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ':' | '(' | ')'));
        if trimmed_tok.starts_with('`') && trimmed_tok.ends_with('`') && trimmed_tok.len() > 2 {
            let ident = clean_ident(trimmed_tok);
            let base = ident.split('(').next().unwrap_or(&ident);
            if !base.is_empty()
                && !is_stopword(base)
                && !known.contains(base)
                && !violations.contains(&base.to_string())
            {
                violations.push(base.to_string());
            }
        }

        // Check "<trigger> <identifier>" pairs: "on <rel>", "table <rel>",
        // "using <idx>", "index <idx>".
        if matches!(cur.as_str(), "on" | "table" | "using" | "index")
            && let Some(next_raw) = tokens.get(i + 1)
        {
            // Skip "on <table(col)>" by taking the relation prefix before '('.
            let next_clean = clean_ident(next_raw);
            let candidate = next_clean.split('(').next().unwrap_or(&next_clean);
            if candidate.is_empty()
                || candidate.chars().all(|c| c.is_ascii_digit() || c == '.')
                || is_stopword(candidate)
            {
                continue;
            }
            // Also check unqualified table name if schema-qualified ("public.orders").
            let unqualified = candidate.rsplit('.').next().unwrap_or(candidate);
            if !known.contains(candidate)
                && !known.contains(unqualified)
                && !violations.contains(&candidate.to_string())
            {
                violations.push(candidate.to_string());
            }
        }
    }

    violations
}

/// Canonical operators ordered longest-match-first so sub-phrases do not
/// falsely trigger when a more specific operator is mentioned.
const CANONICAL_OPERATORS: &[&str] = &[
    "Parallel Bitmap Heap Scan",
    "Nested Loop Left Join",
    "Bitmap Heap Scan",
    "Bitmap Index Scan",
    "Index Only Scan",
    "Group Aggregate",
    "Hash Aggregate",
    "Gather Merge",
    "Nested Loop",
    "Index Scan",
    "Merge Join",
    "Hash Join",
    "Seq Scan",
    "Materialize",
    "Memoize",
];

fn check_operators(diagnostic: &str, known_ops: &HashSet<&'static str>) -> Vec<String> {
    let lower = diagnostic.to_lowercase();
    let mut masked = lower.clone();
    let mut violations = Vec::new();

    for &op in CANONICAL_OPERATORS {
        let needle = op.to_lowercase();
        let mut search_from = 0usize;
        let mut found = false;

        while let Some(rel_idx) = masked[search_from..].find(&needle) {
            let start = search_from + rel_idx;
            let end = start + needle.len();
            let left_ok = start == 0 || !masked.as_bytes()[start - 1].is_ascii_alphanumeric();
            let right_ok = end == masked.len() || !masked.as_bytes()[end].is_ascii_alphanumeric();
            if left_ok && right_ok {
                found = true;
                // Mask matched span so shorter operator names (e.g. "Index Scan"
                // inside "Index Only Scan") do not match the same bytes.
                let replacement = " ".repeat(needle.len());
                masked.replace_range(start..end, &replacement);
            }
            search_from = end;
        }

        if found && !known_ops.contains(op) {
            violations.push(op.to_string());
        }
    }

    violations
}

fn check_numbers(diagnostic: &str, known_numbers: &[f64], tolerance: f64) -> Vec<String> {
    let mut violations = Vec::new();
    let bytes = diagnostic.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            // Skip digits embedded in identifiers like `n0`, `f1`, `orders_2025`.
            if i > 0 && (bytes[i - 1].is_ascii_alphabetic() || bytes[i - 1] == b'_') {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                continue;
            }

            let start = i;
            let mut has_dot = false;
            while i < bytes.len() {
                let b = bytes[i];
                if b.is_ascii_digit() || b == b',' {
                    i += 1;
                } else if b == b'.'
                    && !has_dot
                    && i + 1 < bytes.len()
                    && bytes[i + 1].is_ascii_digit()
                {
                    has_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            let num_end = i;

            // Optional magnitude suffix (`k`, `K`, `M`, `B`).
            let mut mult = 1.0f64;
            if i < bytes.len() {
                match bytes[i] {
                    b'k' | b'K' => {
                        let next_alpha = i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic();
                        if !next_alpha {
                            mult = 1_000.0;
                            i += 1;
                        }
                    }
                    b'M' => {
                        let next_alpha = i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic();
                        if !next_alpha {
                            mult = 1_000_000.0;
                            i += 1;
                        }
                    }
                    b'B' => {
                        let next_alpha = i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic();
                        if !next_alpha {
                            mult = 1_000_000_000.0;
                            i += 1;
                        }
                    }
                    _ => {}
                }
            }

            let raw = &diagnostic[start..i];
            let cleaned: String = diagnostic[start..num_end]
                .chars()
                .filter(|&c| c != ',')
                .collect();
            if let Ok(val) = cleaned.parse::<f64>() {
                let scaled = val * mult;
                let matched = known_numbers.iter().any(|&gt| {
                    let allowed = (gt.abs() * tolerance).max(0.01);
                    (scaled - gt).abs() <= allowed
                });
                if !matched {
                    violations.push(raw.to_string());
                }
            }
        } else {
            i += 1;
        }
    }

    violations
}
