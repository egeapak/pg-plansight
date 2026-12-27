//! Plan node classification shared by the text and JSON plan parsers.
//!
//! PostgreSQL describes the same node in two ways. Text output packs everything
//! into one line (`Parallel Hash Left Join`, `Index Scan using i on t x`), and
//! JSON output spreads it over fields (`"Node Type": "Hash Join"`,
//! `"Join Type": "Left"`). Both forms are reduced to a [`NodeHeader`] here, so
//! that one [`NodeHeader::classify`] decides the [`NodeType`] and the two
//! formats cannot disagree.
//!
//! Only the operator name takes part in classification. Relation and index
//! names are cut off first: `Insert on sort_queue` is not a sort.

use crate::plan_parser::{
    AggregateType, IndexReference, JoinType, NodeType, ScanType, SubPlanReference, TableReference,
    UtilityType,
};
use std::borrow::Cow;

/// The parts of a plan node's first line that identify the node.
#[derive(Debug)]
pub(crate) struct NodeHeader<'a> {
    /// Operator name without the `Parallel`/`Partial`/`Finalize` prefixes,
    /// spelled as in text output: `Hash Left Join`, `GroupAggregate`, `Insert`.
    operator: Cow<'a, str>,
    /// Whether the node is parallel-aware (`Parallel Seq Scan`).
    parallel: bool,
    /// `Partial` or `Finalize`, for a split aggregate.
    partial_mode: Option<&'a str>,
    table: Option<TableReference>,
    index: Option<IndexReference>,
}

impl<'a> NodeHeader<'a> {
    /// Read a text plan line such as
    /// `->  Parallel Seq Scan on public.orders o  (cost=0.00..1.00 rows=1 width=4)`.
    pub(crate) fn from_text(line: &'a str) -> Self {
        let mut rest = line.trim();
        for arrow in ["->", "├──", "└──"] {
            if let Some(stripped) = rest.strip_prefix(arrow) {
                rest = stripped.trim_start();
                break;
            }
        }
        for stats in ["(cost=", "(actual "] {
            if let Some(end) = rest.find(stats) {
                rest = &rest[..end];
            }
        }

        let (name, target) = split_operator(rest.trim());
        let mut header = Self::from_operator(name);

        let mut target = target;
        if let Some(after) = strip_keyword(target, "using") {
            let (index, tail) = read_identifier(after);
            header.index = index.map(|name| IndexReference { name });
            target = tail;
        }
        if let Some(after) = strip_keyword(target, "on") {
            if header.operator.eq_ignore_ascii_case("bitmap index scan") {
                // This is the one node whose `on` names an index.
                header.index = read_identifier(after).0.map(|name| IndexReference { name });
            } else {
                header.table = read_table(after);
            }
        }
        header
    }

    /// Read the equivalent fields of a JSON plan node.
    pub(crate) fn from_json(node: &'a crate::JsonPlanNode) -> Self {
        let field = |key: &str| node.properties.get(key).and_then(|v| v.as_str());

        let mut header = Self::from_operator(&node.node_type);
        header.parallel |= node
            .properties
            .get("Parallel Aware")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        header.partial_mode = header
            .partial_mode
            .or_else(|| field("Partial Mode").filter(|mode| *mode != "Simple"));

        let base = header.operator.as_ref();
        let operator = match base {
            "Hash Join" | "Merge Join" | "Nested Loop" => field("Join Type")
                .filter(|kind| *kind != "Inner")
                .map(|kind| format!("{} {kind} Join", base.trim_end_matches(" Join"))),
            "Aggregate" => match field("Strategy") {
                Some("Sorted") => Some("GroupAggregate".to_string()),
                Some("Hashed") => Some("HashAggregate".to_string()),
                Some("Mixed") => Some("MixedAggregate".to_string()),
                _ => None,
            },
            "Index Scan" | "Index Only Scan" => {
                (field("Scan Direction") == Some("Backward")).then(|| format!("{base} Backward"))
            }
            // Text output names the command: `Insert on t`.
            "ModifyTable" => field("Operation").map(str::to_string),
            // postgres_fdw can run the whole command remotely. JSON still calls this a
            // `Foreign Scan`, and text output a `Foreign Update`.
            "Foreign Scan" => field("Operation")
                .filter(|operation| *operation != "Select")
                .map(|operation| format!("Foreign {operation}")),
            "SetOp" => {
                let method = if field("Strategy") == Some("Hashed") {
                    "HashSetOp"
                } else {
                    "SetOp"
                };
                Some(match field("Command") {
                    Some(command) => format!("{method} {command}"),
                    None => method.to_string(),
                })
            }
            _ => None,
        };
        if let Some(operator) = operator {
            header.operator = Cow::Owned(operator);
        }

        // Scans of something other than a relation name it under their own key.
        // `Values Scan` and `Subquery Scan` have only an alias.
        let target = node
            .relation_name
            .as_deref()
            .or_else(|| field("CTE Name"))
            .or_else(|| field("Function Name"))
            .or_else(|| field("Table Function Name"))
            .or_else(|| field("Tuplestore Name"))
            .or(node.alias.as_deref());
        header.table = target.map(|name| TableReference {
            schema: node.schema.clone(),
            name: name.to_string(),
            // JSON always prints an alias. Text output leaves it out when the
            // query did not give one.
            alias: node.alias.clone().filter(|alias| alias != name),
        });
        header.index = field("Index Name").map(|name| IndexReference {
            name: name.to_string(),
        });
        header
    }

    /// Strip the parallelism prefixes from an operator name.
    fn from_operator(name: &'a str) -> Self {
        let mut operator = name.trim();
        let mut parallel = false;
        let mut partial_mode = None;
        loop {
            if let Some(rest) = operator.strip_prefix("Parallel ") {
                parallel = true;
                operator = rest;
            } else if let Some(rest) = operator.strip_prefix("Async ") {
                operator = rest;
            } else if let Some(rest) = operator.strip_prefix("Partial ") {
                partial_mode = Some("Partial");
                operator = rest;
            } else if let Some(rest) = operator.strip_prefix("Finalize ") {
                partial_mode = Some("Finalize");
                operator = rest;
            } else {
                break;
            }
        }
        Self {
            operator: Cow::Borrowed(operator),
            parallel,
            partial_mode,
            table: None,
            index: None,
        }
    }

    /// Decide the node type from the operator name.
    pub(crate) fn classify(&self) -> NodeType {
        let lower = self.operator.to_ascii_lowercase();

        if let Some(join) = classify_join(&lower) {
            return NodeType::Join(join);
        }
        if lower.ends_with(" scan") || lower.contains(" scan ") {
            return match self.classify_scan(&lower) {
                Some(scan) => NodeType::Scan(scan),
                None => NodeType::Unknown(format!("UNKNOWN_SCAN: {}", self.scan_name())),
            };
        }

        match lower.as_str() {
            "aggregate" => NodeType::Aggregate(AggregateType::Aggregate {
                functions: Vec::new(),
            }),
            "groupaggregate" | "group aggregate" => {
                NodeType::Aggregate(AggregateType::GroupAggregate {
                    group_keys: Vec::new(),
                    functions: Vec::new(),
                })
            }
            // MixedAggregate hashes some grouping sets and sorts the others. It
            // has the memory behaviour of a hash aggregate.
            "hashaggregate" | "hash aggregate" | "mixedaggregate" => {
                NodeType::Aggregate(AggregateType::HashAggregate {
                    group_keys: Vec::new(),
                    functions: Vec::new(),
                    hash_batches: None,
                })
            }
            "sort" | "incremental sort" => NodeType::Utility(UtilityType::Sort {
                sort_keys: Vec::new(),
                sort_method: None,
            }),
            "limit" => NodeType::Utility(UtilityType::Limit {
                limit_count: None,
                offset_count: None,
            }),
            "gather" => NodeType::Utility(UtilityType::Gather {
                workers_planned: None,
                workers_launched: None,
            }),
            "gather merge" => NodeType::Utility(UtilityType::GatherMerge {
                workers_planned: None,
                workers_launched: None,
            }),
            "materialize" => NodeType::Utility(UtilityType::Materialize),
            "memoize" => NodeType::Utility(UtilityType::Memoize {
                cache_key: None,
                cache_mode: None,
            }),
            "bitmapand" => NodeType::Utility(UtilityType::BitmapAnd),
            "bitmapor" => NodeType::Utility(UtilityType::BitmapOr),
            _ if lower == "subplan" || lower.starts_with("subplan ") => {
                NodeType::Utility(UtilityType::SubPlan {
                    subplan: SubPlanReference {
                        name: self
                            .operator
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("Unknown")
                            .to_string(),
                        subplan_type: None,
                    },
                })
            }
            "" => NodeType::Unknown("Unknown".to_string()),
            _ => NodeType::Unknown(self.operator.to_string()),
        }
    }

    fn classify_scan(&self, lower: &str) -> Option<ScanType> {
        if lower == "bitmap index scan" {
            return Some(ScanType::BitmapIndexScan {
                index: self.index.clone(),
            });
        }
        let table = self.table.clone()?;
        Some(match lower {
            "seq scan" => ScanType::SeqScan { table },
            "bitmap heap scan" if self.parallel => ScanType::ParallelBitmapHeapScan {
                table,
                workers_planned: None,
            },
            "bitmap heap scan" => ScanType::BitmapHeapScan {
                table,
                recheck_condition: None,
            },
            "index scan"
            | "index scan backward"
            | "index only scan"
            | "index only scan backward" => ScanType::IndexScan {
                table,
                index: self.index.clone(),
                backward: lower.ends_with("backward"),
                only: lower.starts_with("index only"),
            },
            _ => return None,
        })
    }

    /// The join kind with PostgreSQL's JSON spelling (`Inner`, `Left`, `Right
    /// Anti`, …), or `None` when the node is not a join.
    pub(crate) fn join_kind(&self) -> Option<&str> {
        let (_, kind) = split_join(&self.operator)?;
        Some(if kind.is_empty() { "Inner" } else { kind })
    }

    /// The node as text output prints it, without cost and actuals.
    pub(crate) fn label(&self) -> String {
        let mut label = String::new();
        if let Some(mode) = self.partial_mode {
            label.push_str(mode);
            label.push(' ');
        }
        if self.parallel {
            label.push_str("Parallel ");
        }
        label.push_str(&self.operator);
        if let Some(index) = &self.index {
            let is_bitmap = self.operator == "Bitmap Index Scan";
            label.push_str(if is_bitmap { " on " } else { " using " });
            label.push_str(&quote_identifier(&index.name));
        }
        if let Some(table) = &self.table {
            label.push_str(" on ");
            if let Some(schema) = &table.schema {
                label.push_str(&quote_identifier(schema));
                label.push('.');
            }
            label.push_str(&quote_identifier(&table.name));
            if let Some(alias) = &table.alias {
                label.push(' ');
                label.push_str(&quote_identifier(alias));
            }
        }
        label
    }

    /// The words before `Scan`: `Tid Range` for a `Tid Range Scan`.
    fn scan_name(&self) -> String {
        let words: Vec<&str> = self
            .operator
            .split_whitespace()
            .take_while(|word| !word.eq_ignore_ascii_case("scan"))
            .collect();
        words.join(" ")
    }
}

/// Split a join operator into its method and kind: `Hash Left Join` gives
/// `("Hash", "Left")`, `Merge Join` gives `("Merge", "")`.
fn split_join(operator: &str) -> Option<(&str, &str)> {
    for method in ["Nested Loop", "Hash", "Merge"] {
        let Some(head) = operator.get(..method.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(method) {
            continue;
        }
        let rest = &operator[method.len()..];
        if rest.is_empty() && method == "Nested Loop" {
            return Some((head, ""));
        }
        let kind_end = rest.len().checked_sub(" join".len())?;
        if !rest.get(kind_end..)?.eq_ignore_ascii_case(" join") {
            return None;
        }
        let kind = rest[..kind_end].trim();
        let known = [
            "",
            "Inner",
            "Left",
            "Right",
            "Full",
            "Semi",
            "Anti",
            "Right Semi",
            "Right Anti",
        ];
        return known
            .iter()
            .any(|k| kind.eq_ignore_ascii_case(k))
            .then_some((head, kind));
    }
    None
}

fn classify_join(lower: &str) -> Option<JoinType> {
    let (method, kind) = split_join(lower)?;
    Some(match (method, kind) {
        ("nested loop", "left") => JoinType::NestedLoopLeftJoin {
            inner_unique: false,
        },
        ("nested loop", _) => JoinType::NestedLoop {
            inner_unique: false,
        },
        ("hash", _) => JoinType::HashJoin {
            hash_condition: None,
            hash_buckets: None,
        },
        _ => JoinType::MergeJoin {
            merge_condition: None,
        },
    })
}

/// Split `Index Scan using i on t` into `Index Scan` and `using i on t`.
/// No PostgreSQL operator name contains the word `on` or `using`.
fn split_operator(text: &str) -> (&str, &str) {
    let start = [" using ", " on "]
        .iter()
        .filter_map(|keyword| text.find(keyword))
        .min();
    match start {
        Some(at) => (text[..at].trim_end(), text[at..].trim_start()),
        None => (text, ""),
    }
}

/// Strip a leading keyword and the whitespace after it.
fn strip_keyword<'t>(text: &'t str, keyword: &str) -> Option<&'t str> {
    let rest = text.trim_start().strip_prefix(keyword)?;
    rest.starts_with(char::is_whitespace)
        .then(|| rest.trim_start())
}

/// Read one SQL identifier. A quoted one may contain spaces, dots and doubled
/// quotes; a bare one ends at whitespace or a dot. Returns the unquoted name
/// and the remaining text.
fn read_identifier(text: &str) -> (Option<String>, &str) {
    let Some(quoted) = text.strip_prefix('"') else {
        let end = text
            .find(|c: char| c.is_whitespace() || c == '.')
            .unwrap_or(text.len());
        let name = (end > 0).then(|| text[..end].to_string());
        return (name, &text[end..]);
    };

    let mut name = String::new();
    let mut chars = quoted.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if c != '"' {
            name.push(c);
        } else if chars.next_if(|(_, next)| *next == '"').is_some() {
            name.push('"');
        } else {
            return (Some(name), &quoted[at + 1..]);
        }
    }
    // The closing quote is missing, so this is not an identifier.
    (None, "")
}

/// Quote a name the way text output does. Reserved words stay bare.
fn quote_identifier(name: &str) -> Cow<'_, str> {
    let bare = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if bare {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("\"{}\"", name.replace('"', "\"\"")))
    }
}

/// Read `schema.table alias`, where the schema and the alias are optional.
fn read_table(text: &str) -> Option<TableReference> {
    let (first, mut rest) = read_identifier(text);
    let mut table = TableReference::new(first?);
    if let Some(after_dot) = rest.strip_prefix('.') {
        let (name, tail) = read_identifier(after_dot);
        table = TableReference::with_schema(table.name, name?);
        rest = tail;
    }
    table.alias = read_identifier(rest.trim_start()).0;
    Some(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &str) -> NodeType {
        NodeHeader::from_text(line).classify()
    }

    fn json(doc: serde_json::Value) -> crate::JsonPlanNode {
        let mut doc = doc;
        for key in ["Startup Cost", "Total Cost", "Plan Rows", "Plan Width"] {
            doc[key] = serde_json::json!(1);
        }
        serde_json::from_value(doc).expect("valid node")
    }

    #[test]
    fn every_join_variant_is_a_join() {
        for prefix in ["", "Parallel ", "->  "] {
            for kind in [
                "",
                "Left ",
                "Right ",
                "Full ",
                "Semi ",
                "Anti ",
                "Right Semi ",
                "Right Anti ",
            ] {
                let kind_name = if kind.is_empty() {
                    "Inner"
                } else {
                    kind.trim()
                };

                let line = format!("{prefix}Hash {kind}Join  (cost=1.00..2.00 rows=1 width=4)");
                let header = NodeHeader::from_text(&line);
                assert!(
                    matches!(header.classify(), NodeType::Join(JoinType::HashJoin { .. })),
                    "{line}"
                );
                assert_eq!(header.join_kind(), Some(kind_name));

                let line = format!("{prefix}Merge {kind}Join  (cost=1.00..2.00 rows=1 width=4)");
                let header = NodeHeader::from_text(&line);
                assert!(
                    matches!(
                        header.classify(),
                        NodeType::Join(JoinType::MergeJoin { .. })
                    ),
                    "{line}"
                );
                assert_eq!(header.join_kind(), Some(kind_name));
            }
        }
        assert!(matches!(
            text("Nested Loop Left Join"),
            NodeType::Join(JoinType::NestedLoopLeftJoin { .. })
        ));
        for line in [
            "Nested Loop",
            "Nested Loop Semi Join",
            "Nested Loop Anti Join",
        ] {
            assert!(
                matches!(text(line), NodeType::Join(JoinType::NestedLoop { .. })),
                "{line}"
            );
        }
    }

    #[test]
    fn aggregates_use_postgresql_spelling() {
        assert!(matches!(
            text("Partial HashAggregate  (cost=1.00..2.00 rows=1 width=4)"),
            NodeType::Aggregate(AggregateType::HashAggregate { .. })
        ));
        assert!(matches!(
            text("Finalize GroupAggregate  (cost=1.00..2.00 rows=1 width=4)"),
            NodeType::Aggregate(AggregateType::GroupAggregate { .. })
        ));
        assert!(matches!(
            text("MixedAggregate"),
            NodeType::Aggregate(AggregateType::HashAggregate { .. })
        ));
        assert!(matches!(
            text("Finalize Aggregate"),
            NodeType::Aggregate(AggregateType::Aggregate { .. })
        ));
    }

    #[test]
    fn relation_names_do_not_leak_into_the_type() {
        for (line, expected) in [
            ("Insert on sort_queue", "Insert"),
            ("Update on user_limits", "Update"),
            ("Delete on audit_join_log", "Delete"),
            ("Merge on \"nested loop\" m", "Merge"),
            ("Merge Append", "Merge Append"),
        ] {
            assert_eq!(text(line), NodeType::Unknown(expected.to_string()));
        }
        assert_eq!(
            text("CTE Scan on hash_join"),
            NodeType::Unknown("UNKNOWN_SCAN: CTE".to_string())
        );
    }

    #[test]
    fn identifiers_are_read_exactly() {
        assert_eq!(
            text(
                r#"Index Only Scan Backward using "my on idx" on "S.x"."T ""q""" "a b"  (cost=0.1..2 rows=1 width=1)"#
            ),
            NodeType::Scan(ScanType::IndexScan {
                table: TableReference::with_schema("S.x".into(), "T \"q\"".into())
                    .with_alias("a b".into()),
                index: Some(IndexReference {
                    name: "my on idx".into()
                }),
                backward: true,
                only: true,
            })
        );
        // An index whose name ends in `on` must not be read as the keyword.
        assert_eq!(
            text("Index Scan using by_region_on on sales"),
            NodeType::Scan(ScanType::IndexScan {
                table: TableReference::new("sales".into()),
                index: Some(IndexReference {
                    name: "by_region_on".into()
                }),
                backward: false,
                only: false,
            })
        );
        // Malformed input must not panic.
        for line in [
            "",
            "->",
            "Seq Scan on ",
            "Seq Scan on \"",
            "Index Scan using  on",
            "é on é",
        ] {
            text(line);
        }
    }

    #[test]
    fn different_operators_have_different_names() {
        let names: std::collections::BTreeSet<String> = [
            "Tid Scan on t",
            "Tid Range Scan on t",
            "Foreign Scan on t",
            "Foreign Insert on t",
            "Foreign Update on t",
            "Foreign Delete on t",
            "Custom Scan (ColumnarScan) on t",
        ]
        .into_iter()
        .map(|line| match text(line) {
            NodeType::Unknown(name) => name,
            other => panic!("{line}: {other:?}"),
        })
        .collect();
        assert_eq!(names.len(), 7, "{names:?}");
        assert!(names.contains("UNKNOWN_SCAN: Tid Range"), "{names:?}");
        assert!(names.contains("UNKNOWN_SCAN: Custom"), "{names:?}");
    }

    #[test]
    fn json_fields_give_the_same_header_as_text() {
        use serde_json::json;
        for (line, doc) in [
            (
                "Parallel Hash Left Join",
                json!({"Node Type": "Hash Join", "Join Type": "Left", "Parallel Aware": true}),
            ),
            (
                "Nested Loop Left Join",
                json!({"Node Type": "Nested Loop", "Join Type": "Left"}),
            ),
            (
                "Merge Join",
                json!({"Node Type": "Merge Join", "Join Type": "Inner"}),
            ),
            (
                "Partial HashAggregate",
                json!({"Node Type": "Aggregate", "Strategy": "Hashed", "Partial Mode": "Partial"}),
            ),
            (
                "Aggregate",
                json!({"Node Type": "Aggregate", "Strategy": "Plain", "Partial Mode": "Simple"}),
            ),
            (
                "Index Scan Backward using i on t x",
                json!({"Node Type": "Index Scan", "Scan Direction": "Backward",
                       "Index Name": "i", "Relation Name": "t", "Alias": "x"}),
            ),
            (
                "Bitmap Index Scan on i",
                json!({"Node Type": "Bitmap Index Scan", "Index Name": "i"}),
            ),
            (
                "Parallel Bitmap Heap Scan on t",
                json!({"Node Type": "Bitmap Heap Scan", "Parallel Aware": true,
                       "Relation Name": "t", "Alias": "t"}),
            ),
            (
                "Insert on t",
                json!({"Node Type": "ModifyTable", "Operation": "Insert",
                       "Relation Name": "t", "Alias": "t"}),
            ),
            (
                "HashSetOp Except All",
                json!({"Node Type": "SetOp", "Strategy": "Hashed", "Command": "Except All"}),
            ),
            (
                "Foreign Update on t",
                json!({"Node Type": "Foreign Scan", "Operation": "Update",
                       "Relation Name": "t", "Alias": "t"}),
            ),
            (
                "Foreign Scan on t",
                json!({"Node Type": "Foreign Scan", "Operation": "Select",
                       "Relation Name": "t", "Alias": "t"}),
            ),
            ("Gather", json!({"Node Type": "Gather"})),
        ] {
            let node = json(doc);
            let from_json = NodeHeader::from_json(&node);
            let from_text = NodeHeader::from_text(line);
            assert_eq!(from_json.label(), line);
            assert_eq!(from_json.classify(), from_text.classify(), "{line}");
            assert_eq!(from_json.join_kind(), from_text.join_kind(), "{line}");
        }
    }
}
