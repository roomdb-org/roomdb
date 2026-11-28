//! Negative tests: constructs outside the v1 subset are refused and named, and malformed SQL is
//! a syntax error that carries a position when sqlparser gives one.

mod common;

use common::error;
use roomdb_sql::{Error, Position, parse};

/// Asserts that `sql` is refused as unsupported, and that the construct names `fragment`.
fn assert_unsupported(sql: &str, fragment: &str) {
    match error(sql) {
        Error::Unsupported { construct } => assert!(
            construct.contains(fragment),
            "`{sql}`: construct `{construct}` should name `{fragment}`"
        ),
        other => panic!("`{sql}` should be unsupported, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// The constructs the spec names
// ---------------------------------------------------------------------------

#[test]
fn refuses_create_view_by_name() {
    assert_unsupported("CREATE VIEW v AS SELECT 1", "CREATE VIEW");
}

#[test]
fn refuses_alter_table_by_name() {
    assert_unsupported("ALTER TABLE t ADD COLUMN c INTEGER", "ALTER TABLE");
}

#[test]
fn refuses_upsert_by_name() {
    assert_unsupported(
        "INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = 2",
        "UPSERT",
    );
    assert_unsupported(
        "INSERT INTO t (a) VALUES (1) ON CONFLICT DO NOTHING",
        "UPSERT",
    );
}

#[test]
fn refuses_window_function_by_name() {
    assert_unsupported("SELECT ROW_NUMBER() OVER () FROM t", "window function");
    assert_unsupported(
        "SELECT SUM(a) OVER (PARTITION BY b) FROM t",
        "window function",
    );
}

#[test]
fn refuses_subquery_in_from_by_name() {
    assert_unsupported("SELECT x FROM (SELECT 1 AS x) AS s", "subquery in FROM");
}

// ---------------------------------------------------------------------------
// Other statements outside the subset
// ---------------------------------------------------------------------------

#[test]
fn refuses_other_statements_and_names_them() {
    let cases = [
        ("TRUNCATE TABLE t", "TRUNCATE"),
        ("DROP VIEW v", "DROP VIEW"),
        ("CREATE SCHEMA s", "CREATE SCHEMA"),
        ("GRANT SELECT ON t TO u", "GRANT"),
        ("CREATE TABLE t AS SELECT 1", "CREATE TABLE ... AS SELECT"),
        ("CREATE TEMPORARY TABLE t (a INTEGER)", "TEMPORARY"),
        ("DROP TABLE t CASCADE", "CASCADE"),
        ("DROP TABLE a, b", "more than one object"),
    ];
    for (sql, fragment) in cases {
        assert_unsupported(sql, fragment);
    }
}

// ---------------------------------------------------------------------------
// Query forms
// ---------------------------------------------------------------------------

#[test]
fn refuses_query_clauses_outside_the_subset() {
    let cases = [
        ("SELECT DISTINCT ON (a) a FROM t", "SELECT DISTINCT ON"),
        ("SELECT 1 UNION SELECT 2", "UNION"),
        (
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "common table expression",
        ),
        ("SELECT a FROM t ORDER BY a NULLS FIRST", "NULLS FIRST"),
        ("SELECT a FROM t FOR UPDATE", "locking clause"),
        ("SELECT a FROM t GROUP BY ROLLUP (a)", "ROLLUP"),
    ];
    for (sql, fragment) in cases {
        assert_unsupported(sql, fragment);
    }
}

#[test]
fn refuses_joins_outside_inner_and_left() {
    let cases = [
        ("SELECT 1 FROM a RIGHT JOIN b ON a.x = b.x", "RIGHT JOIN"),
        ("SELECT 1 FROM a FULL JOIN b ON a.x = b.x", "FULL JOIN"),
        ("SELECT 1 FROM a CROSS JOIN b", "CROSS JOIN"),
        ("SELECT 1 FROM a JOIN b USING (x)", "JOIN ... USING"),
        ("SELECT 1 FROM a NATURAL JOIN b", "NATURAL JOIN"),
        ("SELECT 1 FROM a JOIN b", "JOIN without ON"),
        ("SELECT 1 FROM a, b", "comma-separated"),
    ];
    for (sql, fragment) in cases {
        assert_unsupported(sql, fragment);
    }
}

#[test]
fn refuses_expression_forms_outside_the_subset() {
    let cases = [
        ("SELECT a FROM t WHERE a LIKE 'x%'", "LIKE"),
        ("SELECT CAST(a AS NULL) FROM t", "CAST to NULL"),
        (
            "SELECT CAST(a AS TIMESTAMP WITH TIME ZONE) FROM t",
            "TIMESTAMP WITH TIME ZONE",
        ),
        (
            "SELECT TIMESTAMP WITH TIME ZONE '2020-01-01'",
            "TIMESTAMP WITH TIME ZONE",
        ),
        ("SELECT TRY_CAST(a AS INTEGER) FROM t", "TRY_CAST"),
        ("SELECT a::INTEGER FROM t", "the :: cast operator"),
        (
            "SELECT CAST(a AS INTEGER FORMAT 'x') FROM t",
            "CAST with FORMAT",
        ),
        ("SELECT COUNT(DISTINCT *) FROM t", "COUNT(DISTINCT *)"),
        ("SELECT lower(a) FROM t", "function `lower`"),
        ("SELECT 'a' || 'b'", "operator `||`"),
        ("SELECT (SELECT 1)", "subquery expression"),
        (
            "SELECT a FROM t WHERE EXISTS (SELECT 1)",
            "subquery expression",
        ),
        ("SELECT a FROM t WHERE a IN (SELECT b FROM u)", "IN"),
        ("SELECT s.t.a FROM t", "more than two parts"),
        ("SELECT a FROM s.t", "qualified or computed name"),
        ("SELECT DATE '2020-01-01'", "DATE"),
    ];
    for (sql, fragment) in cases {
        assert_unsupported(sql, fragment);
    }
}

#[test]
fn refuses_aggregates_outside_select_list_and_order_by() {
    let cases = [
        (
            "SELECT a FROM t WHERE SUM(a) > 1",
            "outside a SELECT list or ORDER BY",
        ),
        (
            "SELECT a FROM t GROUP BY SUM(a)",
            "outside a SELECT list or ORDER BY",
        ),
        (
            "INSERT INTO t (a) VALUES (SUM(a))",
            "outside a SELECT list or ORDER BY",
        ),
        (
            "UPDATE t SET a = COUNT(*)",
            "outside a SELECT list or ORDER BY",
        ),
        (
            "CREATE TABLE t (a INTEGER, CHECK (SUM(a) > 0))",
            "outside a SELECT list or ORDER BY",
        ),
        (
            "SELECT SUM(COUNT(a)) FROM t",
            "outside a SELECT list or ORDER BY",
        ),
        ("SELECT SUM(*) FROM t", "SUM(*)"),
        ("SELECT COUNT() FROM t", "no argument"),
        ("SELECT SUM(a, b) FROM t", "more than one argument"),
    ];
    for (sql, fragment) in cases {
        assert_unsupported(sql, fragment);
    }
}

#[test]
fn refuses_limit_offset_comma_count() {
    // `LIMIT a` and `LIMIT 1 + 1` now parse, and the binder checks them.
    assert_unsupported("SELECT a FROM t LIMIT 1, 2", "LIMIT offset, count");
}

#[test]
fn refuses_string_literal_used_as_an_alias() {
    assert_unsupported("SELECT a 'x' FROM t", "string literal");
    assert_unsupported("SELECT a AS 'x' FROM t", "string literal");
    assert_unsupported("SELECT a FROM t 'x'", "string literal");
}

#[test]
fn quoted_identifier_is_accepted_as_an_alias() {
    let select = common::select("SELECT a AS \"Total\" FROM t");
    assert_eq!(
        select.projection,
        vec![roomdb_sql::ast::SelectItem::Expr {
            expr: common::col("a"),
            alias: Some("Total".into()),
        }]
    );
}

// ---------------------------------------------------------------------------
// Types and column options
// ---------------------------------------------------------------------------

#[test]
fn refuses_type_names_outside_the_subset() {
    let cases = [
        "CREATE TABLE t (a INT)",
        "CREATE TABLE t (a BIGINT)",
        "CREATE TABLE t (a VARCHAR(10))",
        "CREATE TABLE t (a BOOL)",
        "CREATE TABLE t (a DOUBLE)",
        "CREATE TABLE t (a INTEGER(4))",
        "CREATE TABLE t (a BLOB(10))",
        "CREATE TABLE t (a DATE)",
    ];
    for sql in cases {
        assert_unsupported(sql, "type `");
    }
}

#[test]
fn refuses_column_options_outside_the_subset() {
    assert_unsupported(
        "CREATE TABLE t (a INTEGER DEFAULT 0 DEFAULT 1)",
        "more than one DEFAULT",
    );
    assert_unsupported(
        "CREATE TABLE t (a INTEGER, CONSTRAINT x FOREIGN KEY (a) REFERENCES p (id) DEFERRABLE INITIALLY DEFERRED)",
        "FOREIGN KEY DEFERRABLE",
    );
    assert_unsupported(
        "CREATE TABLE t (a INTEGER, CHECK (a > 0) NOT ENFORCED)",
        "ENFORCED",
    );
    assert_unsupported(
        "CREATE TABLE t (a INTEGER, PRIMARY KEY (a DESC))",
        "ASC, DESC",
    );
}

// ---------------------------------------------------------------------------
// Index and DDL forms
// ---------------------------------------------------------------------------

#[test]
fn refuses_index_forms_outside_the_subset() {
    assert_unsupported("CREATE INDEX i ON t (a) WHERE a > 0", "partial index");
    assert_unsupported("CREATE INDEX ON t (a)", "without a name");
    assert_unsupported("CREATE INDEX i ON t (a DESC)", "ASC, DESC");
    assert_unsupported("CREATE INDEX i ON t USING btree (a)", "USING");
    assert_unsupported("DROP INDEX i CASCADE", "CASCADE");
}

// ---------------------------------------------------------------------------
// DML forms
// ---------------------------------------------------------------------------

#[test]
fn refuses_dml_forms_outside_the_subset() {
    assert_unsupported("INSERT INTO t (a) SELECT b FROM u", "INSERT ... SELECT");
    assert_unsupported("INSERT INTO t DEFAULT VALUES", "DEFAULT VALUES");
    assert_unsupported("INSERT INTO t (a) VALUES (1) RETURNING a", "RETURNING");
    assert_unsupported(
        "UPDATE t SET a = 1 FROM u WHERE t.a = u.a",
        "UPDATE ... FROM",
    );
    assert_unsupported("UPDATE t SET (a, b) = (1, 2)", "tuple assignment");
    assert_unsupported("UPDATE t AS x SET a = 1", "table alias in UPDATE");
    assert_unsupported("DELETE FROM t USING u WHERE t.a = u.a", "DELETE ... USING");
    assert_unsupported("DELETE FROM t RETURNING a", "RETURNING");
}

// ---------------------------------------------------------------------------
// Transaction forms
// ---------------------------------------------------------------------------

#[test]
fn refuses_isolation_levels_and_modes_outside_the_subset() {
    assert_unsupported("BEGIN ISOLATION LEVEL REPEATABLE READ", "REPEATABLE READ");
    assert_unsupported("BEGIN ISOLATION LEVEL READ UNCOMMITTED", "READ UNCOMMITTED");
    assert_unsupported(
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        "REPEATABLE READ",
    );
    assert_unsupported(
        "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
        "READ UNCOMMITTED",
    );
    assert_unsupported("BEGIN READ ONLY", "READ ONLY");
    assert_unsupported("SET TRANSACTION READ ONLY", "READ ONLY");
    assert_unsupported(
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY",
        "READ ONLY",
    );
    assert_unsupported("SET TRANSACTION", "without an ISOLATION LEVEL");
    assert_unsupported("COMMIT AND CHAIN", "COMMIT AND CHAIN");
}

// ---------------------------------------------------------------------------
// Literals that cannot be represented
// ---------------------------------------------------------------------------

#[test]
fn refuses_literals_that_cannot_be_represented() {
    for sql in [
        "SELECT 9223372036854775808",
        "SELECT 1e400",
        "SELECT X'abc'",
        "SELECT X'zz'",
        "SELECT a FROM t LIMIT 99999999999999999999999",
    ] {
        match error(sql) {
            Error::InvalidLiteral(_) => {}
            other => panic!("`{sql}` should be an invalid literal, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Malformed SQL
// ---------------------------------------------------------------------------

#[test]
fn malformed_sql_is_a_syntax_error() {
    for sql in [
        "SELEC 1",
        "SELECT FROM t",
        "CREATE TABLE (a INTEGER)",
        "SELECT (1",
    ] {
        match error(sql) {
            Error::Syntax { .. } => {}
            other => panic!("`{sql}` should be a syntax error, got {other:?}"),
        }
    }
}

#[test]
fn syntax_error_reports_the_line_and_column_of_the_token() {
    // `TABLE` is at column 8 and `(` at column 14. sqlparser reports the `(`.
    match error("CREATE TABLE (a INTEGER)") {
        Error::Syntax {
            position: Some(position),
            ..
        } => {
            assert_eq!(position.line, 1);
            assert_eq!(position.column, 14);
        }
        other => panic!("expected a positioned syntax error, got {other:?}"),
    }
}

#[test]
fn syntax_error_position_counts_lines_across_a_script() {
    match error("SELECT 1;\nCREATE TABLE (a INTEGER)") {
        Error::Syntax {
            position: Some(position),
            ..
        } => {
            assert_eq!(position.line, 2);
            assert_eq!(position.column, 14);
        }
        other => panic!("expected a positioned syntax error, got {other:?}"),
    }
}

/// sqlparser reports a column that is past the offending word in this message: `FROM` is at
/// column 8, and the report says 13. The position is kept as sqlparser gives it. Only the line
/// and the message are checked as well.
#[test]
fn syntax_error_position_is_kept_as_sqlparser_reports_it() {
    match error("SELECT FROM t") {
        Error::Syntax {
            message,
            position: Some(position),
        } => {
            assert!(message.contains("FROM"), "{message}");
            assert_eq!(position.line, 1);
            assert_eq!(position.column, 13);
        }
        other => panic!("expected a positioned syntax error, got {other:?}"),
    }
}

#[test]
fn syntax_error_at_end_of_input_has_no_position() {
    match error("SELECT (1") {
        Error::Syntax { position, .. } => assert_eq!(position, None),
        other => panic!("expected a syntax error, got {other:?}"),
    }
}

#[test]
fn unterminated_string_is_a_positioned_syntax_error() {
    match error("SELECT 'abc") {
        Error::Syntax {
            position: Some(_), ..
        } => {}
        other => panic!("expected a positioned syntax error, got {other:?}"),
    }
}

#[test]
fn backtick_identifiers_are_not_part_of_the_dialect() {
    assert!(matches!(error("SELECT `a` FROM t"), Error::Syntax { .. }));
}

#[test]
fn deep_nesting_is_a_syntax_error_without_a_position() {
    let sql = format!("SELECT {}1{}", "(".repeat(500), ")".repeat(500));
    match error(&sql) {
        Error::Syntax { position, .. } => assert_eq!(position, None),
        other => panic!("expected a syntax error, got {other:?}"),
    }
}

#[test]
fn empty_script_gives_no_statements() {
    assert!(parse("").unwrap().is_empty());
    assert!(parse("   \n  ").unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Lexical forms
// ---------------------------------------------------------------------------

#[test]
fn refuses_order_by_all_by_name() {
    assert_unsupported("SELECT a FROM t ORDER BY ALL", "ORDER BY ALL");
    assert_unsupported("SELECT a FROM t ORDER BY all DESC", "ORDER BY ALL");
}

#[test]
fn quoted_all_is_a_column_in_order_by() {
    let select = common::select("SELECT a FROM t ORDER BY \"all\"");
    assert_eq!(select.order_by.len(), 1);
    assert_eq!(select.order_by[0].expr, common::col("all"));
    assert!(!select.order_by[0].descending);
}

#[test]
fn refuses_non_decimal_integer_literals_by_name() {
    assert_unsupported("SELECT 0x1F", "0x1F");
    assert_unsupported("SELECT 0o17", "0o17");
    assert_unsupported("SELECT 0b101", "0b101");
}

#[test]
fn refuses_unquoted_name_starting_with_a_digit() {
    for sql in [
        "SELECT 1abc",
        "SELECT a 1abc FROM t",
        "SELECT a AS 1abc FROM t",
    ] {
        match error(sql) {
            Error::Syntax { message, position } => {
                assert!(message.contains("1abc"), "`{sql}`: message `{message}`");
                assert!(position.is_some(), "`{sql}` should carry a position");
            }
            other => panic!("`{sql}` should be a syntax error, got {other:?}"),
        }
    }
    assert_eq!(
        error("SELECT 1abc"),
        Error::Syntax {
            message: "`1abc` starts with a digit; quote it to use it as a name".into(),
            position: Some(Position { line: 1, column: 8 }),
        }
    );
}

#[test]
fn quoted_name_starting_with_a_digit_is_accepted() {
    let select = common::select("SELECT a AS \"1abc\" FROM t");
    assert_eq!(
        select.projection,
        vec![roomdb_sql::ast::SelectItem::Expr {
            expr: common::col("a"),
            alias: Some("1abc".into()),
        }]
    );
}

#[test]
fn number_followed_by_a_space_and_a_word_is_still_an_alias() {
    let select = common::select("SELECT 1 abc FROM t");
    assert_eq!(
        select.projection,
        vec![roomdb_sql::ast::SelectItem::Expr {
            expr: common::expr("1"),
            alias: Some("abc".into()),
        }]
    );
}
