//! The part of an auto_explain entry between `Query Text:` and the plan.

use pg_plansight_core::{PostgreSQLLogParser, TimezoneResolver, calculate_query_fingerprint};

const HEADER: &str = "2025-06-15 10:00:00.000 UTC [1] app@shop LOG:  duration: 5.000 ms  plan:\n";
const PLAN: &str = "\tSeq Scan on t  (cost=0.00..1.00 rows=10 width=8)\n\t  Filter: (a = 1)\n";

/// Parse entries that each have the given body, and return the query texts.
fn queries(bodies: &[&str]) -> Vec<String> {
    let log: String = bodies
        .iter()
        .map(|body| format!("{HEADER}{body}"))
        .collect();

    PostgreSQLLogParser::new()
        .parse_string_with_progress(&log, |_, _| {})
        .expect("log parses")
        .iter()
        .map(|plan| plan.query_text().to_string())
        .collect()
}

#[test]
fn parameters_are_not_query_text() {
    let sql = "SELECT * FROM t WHERE a = $1 AND b = $2";
    let entry = |params: &str| format!("\tQuery Text: {sql}\n{params}{PLAN}");
    let found = queries(&[
        &entry("\tQuery Parameters: $1 = '42', $2 = NULL\n"),
        &entry("\tQuery Parameters: $1 = '43', $2 = 'x'\n"),
        // A value can span lines and can look like JSON.
        &entry("\tQuery Parameters: $1 = '1', $2 = 'first\n\t{\"a\": [\n\tlast'\n"),
        &entry(""),
    ]);
    assert_eq!(found, vec![sql; 4]);
}

#[test]
fn postgresql_16_prepared_statement_is_one_query() {
    let plans = PostgreSQLLogParser::new()
        .parse_string_with_progress(
            include_str!("fixtures/pg16_query_parameters.log"),
            |_, _| {},
        )
        .expect("fixture parses");
    // Three runs of one statement, logged as text and as JSON.
    assert_eq!(plans.len(), 6);
    let mut fingerprints: Vec<_> = plans
        .iter()
        .map(|p| calculate_query_fingerprint(p.query_text()).expect("fingerprint"))
        .collect();
    fingerprints.dedup();
    assert_eq!(fingerprints.len(), 1);
}

#[test]
fn query_text_may_mention_parameters() {
    let found = queries(&[&format!(
        "\tQuery Text: SELECT 1 -- see\n\tQuery Parameters: none\n{PLAN}"
    )]);
    assert_eq!(found, ["SELECT 1 -- see\nQuery Parameters: none"]);
}

/// The log gives this line the same single tab as a real parameter line, so
/// only the open literal or comment before it tells them apart.
#[test]
fn parameter_line_inside_a_literal_or_comment_is_query_text() {
    let sql = [
        "SELECT a FROM t WHERE b = '\nQuery Parameters: $1 = fake' AND a = 12;",
        "SELECT a /*\nQuery Parameters: $1 = '9' */ FROM t",
        "SELECT $q$ it's\nQuery Parameters: $1 = '9'\n$q$ FROM t",
        // The bracket sends the parser through JSON detection first.
        "SELECT a FROM t WHERE b = '\n[1,\nQuery Parameters: $1 = fake' AND a = 12;",
    ];
    for params in ["", "\tQuery Parameters: $1 = 'real'\n"] {
        let bodies: Vec<String> = sql
            .iter()
            .map(|sql| {
                format!(
                    "\tQuery Text: {}\n{params}{PLAN}",
                    sql.replace('\n', "\n\t")
                )
            })
            .collect();
        let bodies: Vec<&str> = bodies.iter().map(String::as_str).collect();
        assert_eq!(queries(&bodies), sql);
    }
}

/// The parameter values must stay out of the query text, and no entry may be
/// lost.
#[test]
fn unusual_string_forms_neither_leak_values_nor_lose_the_entry() {
    let sql = [
        // The second line continues the E string and inherits its escapes.
        "SELECT a, E'a'\n'b\\'c' FROM t WHERE a = $1 AND b <> $2",
        "SELECT E'a'\n'b\\'c\nQuery Parameters: $1 = NULL\n' FROM t WHERE a = $1 AND b <> $2",
        // standard_conforming_strings = off
        "SELECT 'x\\'y' FROM t WHERE a = $1 AND b <> $2",
        "SELECT 'x\\'y\nQuery Parameters: $1 = z' FROM t WHERE a = $1 AND b <> $2",
    ];
    for params in [
        "\tQuery Parameters: $1 = '17', $2 = 'secret17'\n",
        "\tQuery Parameters: $1 = NULL, $2 = 'it''s\n\tQuery Parameters: $1 = ''fake'''\n",
        // Comment and quote characters in a value do not matter.
        "\tQuery Parameters: $1 = '-- /* $$', $2 = '\n\t[1'\n",
        // A value can hold a line that looks like a plan.
        "\tQuery Parameters: $1 = '17', $2 = 'x\n\tSeq Scan on t  (cost=0.00..1.00 rows=1 width=4)\n\tend'\n",
    ] {
        let bodies: Vec<String> = sql
            .iter()
            .map(|sql| {
                format!(
                    "\tQuery Text: {}\n{params}{PLAN}",
                    sql.replace('\n', "\n\t")
                )
            })
            .collect();
        let bodies: Vec<&str> = bodies.iter().map(String::as_str).collect();
        assert_eq!(queries(&bodies), sql, "{params}");
    }
}

/// Valid queries can end with a line in the form of a parameter list. The
/// server printed no parameters here.
#[test]
fn query_that_ends_like_a_parameter_list_stays_complete() {
    let sql = [
        "SELECT a FROM t WHERE a = 17 /*\nQuery Parameters: $1 = '*/ -- '",
        "SELECT a FROM t WHERE a = 17 AND b <> 'x\nQuery Parameters: $1 = ' -- ', $2 = 'b'",
    ];
    let bodies = sql.map(|sql| format!("\tQuery Text: {}\n{PLAN}", sql.replace('\n', "\n\t")));
    assert_eq!(queries(&bodies.each_ref().map(String::as_str)), sql);
}

#[test]
fn plan_line_inside_a_parameter_value_is_not_the_plan() {
    let log = format!(
        "{HEADER}\tQuery Text: SELECT $1\n\tQuery Parameters: $1 = 'it''s\n\
         \tSeq Scan on evil  (cost=0.00..9.99 rows=7 width=7)\n\tx', $2 = NULL\n{PLAN}"
    );
    let plans = PostgreSQLLogParser::new()
        .parse_string_with_progress(&log, |_, _| {})
        .expect("log parses");
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].parsed().root.extract_table_name(), "t");
}

#[test]
fn unbalanced_bracket_in_a_literal_keeps_the_plan() {
    let found = queries(&[
        &format!("\tQuery Text: SELECT a FROM t WHERE note = '\n\t[1,2'\n{PLAN}"),
        &format!("\tQuery Text: SELECT a FROM t WHERE note = '\n\t{{\"a\": '\n{PLAN}"),
        &format!(
            "\tQuery Text: SELECT a FROM t WHERE note = '\n\t[1,2' AND b = $1\n\
             \tQuery Parameters: $1 = '7'\n{PLAN}"
        ),
        &format!("\tQuery Text: SELECT 2\n{PLAN}"),
    ]);
    assert_eq!(
        found,
        [
            "SELECT a FROM t WHERE note = '\n[1,2'",
            "SELECT a FROM t WHERE note = '\n{\"a\": '",
            "SELECT a FROM t WHERE note = '\n[1,2' AND b = $1",
            "SELECT 2",
        ]
    );
}

#[test]
fn json_plan_that_mentions_a_cost_is_still_json() {
    let found = queries(&["\tQuery Text: SELECT 1\n\t[\n\t  {\n\t    \"Plan\": {\n\
         \t      \"Node Type\": \"Result\",\n\
         \t      \"Filter\": \"(x = '(cost=0.00..1.00 rows=10 width=8)')\",\n\
         \t      \"Startup Cost\": 0.0, \"Total Cost\": 1.0, \"Plan Rows\": 1, \"Plan Width\": 4\n\
         \t    }\n\t  }\n\t]\n"]);
    assert_eq!(found, ["SELECT 1"]);
}

#[test]
fn only_the_tab_of_the_log_format_is_removed() {
    let found = queries(&[
        &format!("\tQuery Text: SELECT '\n\t\tindented\n\t  spaced\n\tflush'\n{PLAN}"),
        // The bracket sends these lines through JSON detection first.
        &format!("\tQuery Text: SELECT '\n\t  {{\"a\":\n\t    1}}'\n{PLAN}"),
    ]);
    assert_eq!(
        found,
        [
            "SELECT '\n\tindented\n  spaced\nflush'",
            "SELECT '\n  {\"a\":\n    1}'",
        ]
    );
}

/// A known limit. The log does not tell whether `standard_conforming_strings` was on. With
/// a backslash before a closing quote, the two settings disagree about where the literal
/// ends, so a line in a later literal that looks like a parameter list is taken for one.
/// The entry is lost, but the entries around it are not, and no text moves between them.
#[test]
fn an_ambiguous_backslash_loses_at_most_its_own_entry() {
    let before = format!("\tQuery Text: SELECT 1\n{PLAN}");
    let after = format!("\tQuery Text: SELECT 2\n{PLAN}");
    let ambiguous =
        "SELECT * FROM t WHERE a = 'c:\\' AND b = '\n\tQuery Parameters: $1 = NULL\n\t' AND c = 1";
    let found = queries(&[
        &before,
        &format!("\tQuery Text: {ambiguous}\n{PLAN}"),
        &after,
    ]);
    assert_eq!(found, ["SELECT 1", "SELECT 2"]);

    // Without the backslash, the same query is read in full.
    let clear = ambiguous.replace('\\', "");
    let found = queries(&[&before, &format!("\tQuery Text: {clear}\n{PLAN}"), &after]);
    assert_eq!(
        found,
        ["SELECT 1", &clear.replace("\n\t", "\n"), "SELECT 2"]
    );
}

#[test]
fn the_parser_uses_the_given_time_zone() {
    let timezone: TimezoneResolver = "CST=+08:00".parse().unwrap();
    let log = format!("{HEADER}\tQuery Text: SELECT * FROM t WHERE a = 1\n{PLAN}")
        .replace(" UTC ", " CST ");
    let plans = PostgreSQLLogParser::new()
        .with_timezone_override(timezone)
        .parse_string_with_progress(&log, |_, _| {})
        .expect("log parses");
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].timestamp.to_rfc3339(), "2025-06-15T02:00:00+00:00");
}
