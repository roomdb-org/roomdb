//! Deep table-list nesting in FROM and JOIN is refused with an error in every build profile.
//!
//! A debug build used to overflow its 2 MB test-thread stack inside sqlparser on these inputs.
//! That is an abort, not a panic, so these tests would crash the whole test binary instead of
//! failing. The parser refuses the nesting before sqlparser sees it, and the tests below cover the
//! boundary, the forms that count, and the expression forms that must not count.

use roomdb_sql::parse;

/// A derived table nested `depth` levels: `SELECT * FROM (SELECT * FROM (... users) AS s) AS s`.
fn derived(depth: usize) -> String {
    format!(
        "SELECT * FROM {}users{}",
        "(SELECT * FROM ".repeat(depth),
        ") AS s".repeat(depth)
    )
}

/// A parenthesized table nested `depth` levels: `SELECT * FROM (((users)))`.
fn parenthesized(depth: usize) -> String {
    format!(
        "SELECT * FROM {}users{}",
        "(".repeat(depth),
        ")".repeat(depth)
    )
}

/// Parenthesized tables after a comma in the FROM list, nested `depth` levels.
fn comma_list(depth: usize) -> String {
    format!(
        "SELECT * FROM users, {}users{}",
        "(".repeat(depth),
        ")".repeat(depth)
    )
}

/// Parenthesized tables after JOIN, nested `depth` levels.
fn joined(depth: usize) -> String {
    format!(
        "SELECT * FROM users JOIN {}users{} ON TRUE",
        "(".repeat(depth),
        ")".repeat(depth)
    )
}

/// Parenthesized tables after a second JOIN, past the ON of the first, nested `depth` levels.
fn joined_after_on(depth: usize) -> String {
    format!(
        "SELECT * FROM users JOIN users AS u ON TRUE JOIN {}users{} ON TRUE",
        "(".repeat(depth),
        ")".repeat(depth)
    )
}

/// A lateral derived table after a comma, nested `depth` levels.
fn lateral(depth: usize) -> String {
    format!(
        "SELECT * FROM users, LATERAL {}users{}",
        "(SELECT * FROM ".repeat(depth),
        ") AS s".repeat(depth)
    )
}

/// A derived table in a scalar subquery, nested `depth` levels.
fn scalar_subquery(depth: usize) -> String {
    format!(
        "SELECT (SELECT * FROM {}users{})",
        "(SELECT * FROM ".repeat(depth),
        ") AS s".repeat(depth)
    )
}

/// The forms whose nesting counts toward the table nesting limit, with a name for failures.
fn counted_forms(depth: usize) -> Vec<(&'static str, String)> {
    vec![
        ("derived table", derived(depth)),
        ("parenthesized table", parenthesized(depth)),
        ("comma-separated table", comma_list(depth)),
        ("joined table", joined(depth)),
        ("joined after ON", joined_after_on(depth)),
        ("lateral table", lateral(depth)),
        ("scalar subquery", scalar_subquery(depth)),
    ]
}

/// The error text for `sql`, which must fail to parse.
fn refusal(sql: &str) -> String {
    match parse(sql) {
        Ok(_) => panic!("`{sql}` should be refused"),
        Err(error) => error.to_string(),
    }
}

/// The deep forms are refused with the nesting message. The depths that aborted a debug build come
/// first, so without the limit this test crashes the binary, which is the failure it guards against.
#[test]
fn deep_table_nesting_is_refused_without_a_crash() {
    for depth in [20, 18, 17, 300, 11] {
        for (form, sql) in counted_forms(depth) {
            let message = refusal(&sql);
            assert!(
                message.contains("nested too deeply"),
                "{form} at depth {depth} should be refused as too deep, got: {message}"
            );
        }
    }
}

/// The limit sits between 10 and 11 levels. At 10 a form gets its ordinary refusal, and at 11 it
/// gets the nesting refusal. The release build refuses depth 10 with the same ordinary message.
#[test]
fn table_nesting_limit_is_ten() {
    for (form, at_limit) in counted_forms(10) {
        let message = refusal(&at_limit);
        assert!(
            !message.contains("nested too deeply"),
            "{form} at depth 10 should keep its ordinary refusal, got: {message}"
        );
    }
    for (form, past_limit) in counted_forms(11) {
        let message = refusal(&past_limit);
        assert!(
            message.contains("nested too deeply"),
            "{form} at depth 11 should be refused as too deep, got: {message}"
        );
    }
}

/// Other statements with a FROM clause or a table target are refused the same way.
#[test]
fn deep_nesting_in_other_statements_is_refused() {
    let depth = 11;
    let parens = "(".repeat(depth);
    let closing = ")".repeat(depth);
    let statements = [
        format!("DELETE FROM {parens}users{closing} WHERE TRUE"),
        format!(
            "SELECT 1 WHERE EXISTS (SELECT * FROM {}users{})",
            "(SELECT * FROM ".repeat(depth),
            ") AS s".repeat(depth)
        ),
    ];
    for sql in statements {
        let message = refusal(&sql);
        assert!(
            message.contains("nested too deeply"),
            "`{sql}` should be refused as too deep, got: {message}"
        );
    }
}

/// Sibling tables do not add up. Twenty derived tables side by side in one JOIN chain are one level
/// deep each, so the statement gets its ordinary refusal, not the nesting one.
#[test]
fn sibling_tables_do_not_add_up() {
    let mut sql = String::from("SELECT * FROM (SELECT 1) AS t0");
    for i in 1..20 {
        sql.push_str(&format!(" JOIN (SELECT 1) AS t{i} ON TRUE"));
    }
    let message = refusal(&sql);
    assert!(
        !message.contains("nested too deeply"),
        "sibling derived tables should not nest, got: {message}"
    );
}

/// Parentheses that are not in a FROM or JOIN list are never counted. Each form below nests
/// parentheses well past the table limit, in a place where the table limit must not apply. The
/// statement may still fail for other reasons, such as an unsupported function. It must not fail
/// with the nesting message.
#[test]
fn expression_parentheses_are_not_counted_as_table_nesting() {
    let depth = 14;
    let open = "(".repeat(depth);
    let close = ")".repeat(depth);
    let statements = [
        format!("SELECT 1, {open}1{close}"),
        format!("SELECT * FROM users GROUP BY id, {open}id{close}"),
        format!("SELECT * FROM users ORDER BY id, {open}id{close}"),
        format!("SELECT * FROM users WHERE id IN {open}1{close}"),
        format!("SELECT * FROM users JOIN users AS u ON {open}TRUE{close}"),
        format!("SELECT * FROM users WHERE id = {open}1{close}"),
        format!("SELECT ABS({open}1{close}) FROM users"),
        format!("SELECT 1 WHERE 1 IS DISTINCT FROM {open}1{close}"),
        format!("SELECT EXTRACT(YEAR FROM {open}1{close}) FROM users"),
        format!("SELECT 1 FROM users WHERE id = 1 OR {open}id = 2{close}"),
    ];
    for sql in statements {
        if let Err(error) = parse(&sql) {
            let message = error.to_string();
            assert!(
                !message.contains("nested too deeply"),
                "`{sql}` should not be refused for nesting, got: {message}"
            );
        }
    }
}

/// Deep expression parentheses still parse, as they did before the table limit existed.
#[test]
fn deep_expression_parentheses_still_parse() {
    let depth = 40;
    let sql = format!("SELECT {}1{}", "(".repeat(depth), ")".repeat(depth));
    let statements = parse(&sql).unwrap_or_else(|e| panic!("`{sql}` should parse: {e}"));
    assert_eq!(statements.len(), 1);
}
