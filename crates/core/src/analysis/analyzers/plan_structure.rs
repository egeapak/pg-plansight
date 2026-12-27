//! Questions about plan structure that several analyzers ask.

use crate::{JoinType, NodeType, PlanNode, ScanType};
use regex::Regex;
use std::sync::LazyLock;

/// A string literal, which may contain text that looks like a column.
static STRING_LITERAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"'(?:[^']|'')*'").unwrap());

/// A qualified name: `u.id`, `"Users"."Id"`. Schemas qualify types, functions
/// and collations in the same way, so the pattern also captures what tells them
/// apart: the `::` or `COLLATE` before the name, or the `(` after it. The last
/// alternative skips a quoted column without a qualifier, such as `"my.col"`.
static QUALIFIED_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?P<before>::|\bCOLLATE )?(?:"(?P<quoted>(?:[^"]|"")+)"|\b(?P<plain>[A-Za-z_][\w$]*))\.(?:"(?:[^"]|"")+"|[A-Za-z_][\w$]*)(?P<call>\()?|"(?:[^"]|"")+""#,
    )
    .unwrap()
});

/// The relation names that qualify the columns in a condition.
fn column_qualifiers(condition: &str) -> Vec<String> {
    let condition = STRING_LITERAL.replace_all(condition, "''");
    QUALIFIED_NAME
        .captures_iter(&condition)
        .filter(|name| name.name("before").is_none() && name.name("call").is_none())
        .filter_map(|name| name.name("quoted").or(name.name("plain")))
        .map(|qualifier| qualifier.as_str().to_string())
        .collect()
}

/// Properties that can hold a reference to another relation.
const CONDITION_PROPERTIES: [&str; 9] = [
    "Index Cond",
    "Recheck Cond",
    "Filter",
    "Join Filter",
    "Hash Cond",
    "Merge Cond",
    "Cache Key",
    "TID Cond",
    "Function Call",
];

/// The positions of the outer and inner inputs of a join among its children.
///
/// InitPlans and SubPlans are children too. JSON plans label each child. Text
/// plans do not, so this returns `None` unless there are exactly two children.
pub(super) fn join_input_indices(node: &PlanNode) -> Option<(usize, usize)> {
    let position = |relationship: &str| {
        node.children.iter().position(|child| {
            child.get_property("Parent Relationship").as_deref() == Some(relationship)
        })
    };
    match (position("Outer"), position("Inner")) {
        (Some(outer), Some(inner)) => Some((outer, inner)),
        _ if node.children.len() == 2 => Some((0, 1)),
        _ => None,
    }
}

pub(super) fn is_nested_loop(node: &PlanNode) -> bool {
    matches!(
        node.node_type,
        NodeType::Join(JoinType::NestedLoop { .. } | JoinType::NestedLoopLeftJoin { .. })
    )
}

/// True when a condition below `inner` refers to a relation outside of it.
///
/// This is how a nested loop passes its join condition to the inner side, for
/// example `Index Cond: (user_id = u.id)`. A relation that cannot be resolved
/// counts as outside, so the answer leans towards "there is a join condition".
pub(super) fn refers_to_outer_relation(inner: &PlanNode) -> bool {
    let mut nodes = vec![inner];
    let mut next = 0;
    while next < nodes.len() {
        nodes.extend(&nodes[next].children);
        next += 1;
    }

    let mut own_names: Vec<String> = Vec::new();
    for node in &nodes {
        own_names.extend(node.get_property("Alias"));
        if let NodeType::Scan(
            ScanType::SeqScan { table }
            | ScanType::IndexScan { table, .. }
            | ScanType::BitmapHeapScan { table, .. }
            | ScanType::ParallelBitmapHeapScan { table, .. },
        ) = &node.node_type
        {
            own_names.push(table.name.clone());
            own_names.extend(table.alias.clone());
        }
    }

    nodes.iter().any(|node| {
        CONDITION_PROPERTIES
            .iter()
            .filter_map(|key| node.get_property(key))
            .flat_map(|condition| column_qualifiers(&condition))
            .any(|qualifier| {
                !own_names
                    .iter()
                    .any(|name| name.trim_matches('"') == qualifier)
            })
    })
}

/// True when the node reads its whole input before it returns the first row, so
/// a `Limit` above it does not cut its input short.
pub(super) fn reads_all_input_first(node: &PlanNode) -> bool {
    let name = node.original_text.trim_start_matches([' ', '-', '>']);
    let name = name.split("  (").next().unwrap_or(name).trim();
    let name = ["Parallel ", "Partial ", "Finalize "]
        .iter()
        .fold(name, |name, prefix| {
            name.strip_prefix(prefix).unwrap_or(name)
        });

    match name {
        // JSON plans call every aggregate "Aggregate" and add the strategy.
        "Aggregate" => node.get_property("Strategy").as_deref() != Some("Sorted"),
        "Sort" | "Hash" | "HashAggregate" => true,
        _ => name.starts_with("Bitmap Heap Scan"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlanCost, TableReference};

    fn scan(alias: Option<&str>, properties: &[(&str, &str)]) -> PlanNode {
        let mut node = PlanNode::new(
            NodeType::Scan(ScanType::SeqScan {
                table: TableReference {
                    schema: None,
                    name: "orders".to_string(),
                    alias: alias.map(str::to_string),
                },
            }),
            PlanCost {
                startup_cost: 0.0,
                min_total_cost: 0.0,
                max_total_cost: 1.0,
                estimated_rows: 1,
                estimated_width: 1,
            },
            "Seq Scan on orders".to_string(),
        );
        for (key, value) in properties {
            node.set_property(key.to_string(), value.to_string());
        }
        node
    }

    #[test]
    fn test_references_to_outer_relation() {
        for condition in [
            "(user_id = u.id)",
            "(o.user_id = u.id)",
            r#"(o.user_id = "Users"."Id")"#,
            "(app.g(u.id) = user_id)",
            r#"("my.col" = u."my.col")"#,
            "((u.mood)::app.mood = m)",
        ] {
            let node = scan(Some("o"), &[("Index Cond", condition)]);
            assert!(refers_to_outer_relation(&node), "{condition}");
        }
    }

    #[test]
    fn test_conditions_on_own_relation_only() {
        for condition in [
            "(user_id = 5)",
            "(o.total > 1.5)",
            "(orders.total > '0'::numeric)",
            "(note = 'see u.id, it''s there'::text)",
            "(m <> 'b'::app.mood)",
            "(m = ANY ('{a,b}'::app.mood[]))",
            r#"(m <> 'b'::"App"."Mood")"#,
            "(app.g(v) >= 0)",
            r#"("App"."G"(v) >= 0)"#,
            r#"("my.col" > 0)"#,
            "(name > 'x'::text COLLATE app.german)",
        ] {
            let node = scan(Some("o"), &[("Filter", condition)]);
            assert!(!refers_to_outer_relation(&node), "{condition}");
        }
    }

    #[test]
    fn test_reference_below_the_inner_node_is_found() {
        let mut parent = scan(Some("o"), &[]);
        parent.add_child(scan(Some("i"), &[("Index Cond", "(order_id = u.id)")]));
        assert!(refers_to_outer_relation(&parent));
    }

    #[test]
    fn test_join_inputs_skip_init_plans() {
        let child = |relationship| scan(None, &[("Parent Relationship", relationship)]);
        let mut join = scan(None, &[]);
        for relationship in ["InitPlan", "Outer", "Inner"] {
            join.add_child(child(relationship));
        }
        assert_eq!(join_input_indices(&join), Some((1, 2)));

        // Without labels, three children are ambiguous.
        let mut unlabelled = scan(None, &[]);
        for _ in 0..3 {
            unlabelled.add_child(scan(None, &[]));
        }
        assert_eq!(join_input_indices(&unlabelled), None);
    }
}
