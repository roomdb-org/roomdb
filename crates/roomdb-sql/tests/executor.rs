//! The statement executor through the public API. Each case is a script: its statements run in one
//! transaction, in order, and each statement's result is compared with the expected one. Statements
//! after an error still run, and the executor has already rolled a failed statement back, so the
//! rows after the error show what the failed statement left, which is nothing. The harness commits
//! the transaction when every statement succeeded and rolls it back otherwise, to end the case.

use roomdb_sim::SimVfs;
use roomdb_sql::{ExecError, Output, Value, execute, parse};
use roomdb_storage::{BTree, Isolation};

/// What one statement must return. `Error` takes a fragment of the error message.
#[derive(Debug)]
enum Want {
    Rows(&'static [&'static str], Vec<Vec<Value>>),
    Affected(u64),
    Ddl,
    Error(&'static str),
}

fn int(value: i64) -> Value {
    Value::Integer(value)
}

fn real(value: f64) -> Value {
    Value::Real(value)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn boolean(value: bool) -> Value {
    Value::Boolean(value)
}

fn null() -> Value {
    Value::Null
}

fn tree() -> (SimVfs, BTree<SimVfs>) {
    let vfs = SimVfs::new();
    let tree = BTree::create(&vfs, "db", 4096, 16).unwrap();
    (vfs, tree)
}

/// Runs every statement of `script` in one transaction and compares each result with `expected`.
fn check(name: &str, script: &str, expected: &[Want]) {
    let (_vfs, mut tree) = tree();
    let txn = tree.begin().unwrap();
    let results: Vec<_> = parse(script)
        .unwrap_or_else(|e| panic!("{name}: script should parse: {e}"))
        .iter()
        .map(|statement| execute(&mut tree, txn, statement))
        .collect();
    if results.iter().all(Result::is_ok) {
        tree.commit(txn).unwrap();
    } else {
        tree.rollback(txn).unwrap();
    }

    assert_eq!(
        results.len(),
        expected.len(),
        "{name}: number of statements (results: {results:?})"
    );
    for (index, (want, result)) in expected.iter().zip(&results).enumerate() {
        match (want, result) {
            (Want::Rows(columns, rows), Ok(Output::Rows(set))) => {
                let got_columns: Vec<&str> = set.columns.iter().map(String::as_str).collect();
                assert_eq!(got_columns, *columns, "{name}: statement {index} columns");
                assert_eq!(&set.rows, rows, "{name}: statement {index} rows");
            }
            (Want::Affected(count), Ok(Output::Affected(got))) => {
                assert_eq!(got, count, "{name}: statement {index} affected rows");
            }
            (Want::Ddl, Ok(Output::Ddl)) => {}
            (Want::Error(fragment), Err(error)) => {
                let message = error.to_string();
                assert!(
                    message.contains(fragment),
                    "{name}: statement {index}: error `{message}` should contain `{fragment}`"
                );
            }
            _ => panic!("{name}: statement {index}: expected {want:?}, got {result:?}"),
        }
    }
}

const T: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, v TEXT)";
const S: &str = "CREATE TABLE s (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)";

fn cases() -> Vec<(&'static str, String, Vec<Want>)> {
    let t = || T.to_owned();
    vec![
        // Tables and indexes
        (
            "create_then_drop_table",
            format!("{}; DROP TABLE t", t()),
            vec![Want::Ddl, Want::Ddl],
        ),
        (
            "create_if_not_exists_keeps_the_first_definition",
            format!("{}; CREATE TABLE IF NOT EXISTS t (x TEXT); SELECT id FROM t", t()),
            vec![Want::Ddl, Want::Ddl, Want::Rows(&["id"], vec![])],
        ),
        (
            "create_existing_table_is_an_error",
            format!("{}; {}", t(), t()),
            vec![Want::Ddl, Want::Error("already exists")],
        ),
        (
            "drop_if_exists_on_a_missing_table_is_a_no_op",
            "DROP TABLE IF EXISTS nope".to_owned(),
            vec![Want::Ddl],
        ),
        (
            "drop_missing_table_is_an_error",
            "DROP TABLE nope".to_owned(),
            vec![Want::Error("unknown table")],
        ),
        (
            "recreated_table_starts_empty",
            format!(
                "{}; INSERT INTO t VALUES (1, 1, 'a'); DROP TABLE t; {}; SELECT id, v FROM t",
                t(),
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Ddl,
                Want::Ddl,
                Want::Rows(&["id", "v"], vec![]),
            ],
        ),
        (
            "dropped_table_releases_its_unique_values",
            format!(
                "{}; CREATE UNIQUE INDEX uv ON t (v); INSERT INTO t VALUES (1, 1, 'a'); DROP TABLE t; {}; CREATE UNIQUE INDEX uv ON t (v); INSERT INTO t VALUES (2, 2, 'a')",
                t(),
                t()
            ),
            vec![
                Want::Ddl,
                Want::Ddl,
                Want::Affected(1),
                Want::Ddl,
                Want::Ddl,
                Want::Ddl,
                Want::Affected(1),
            ],
        ),
        (
            "create_index_if_not_exists_and_duplicate_name",
            format!(
                "{}; CREATE INDEX ik ON t (k); CREATE INDEX IF NOT EXISTS ik ON t (k); CREATE INDEX ik ON t (k)",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Ddl,
                Want::Ddl,
                Want::Error("already exists"),
            ],
        ),
        (
            "unique_index_over_existing_duplicates_is_refused",
            format!(
                "{}; INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'a'); CREATE UNIQUE INDEX uv ON t (v)",
                t()
            ),
            vec![Want::Ddl, Want::Affected(2), Want::Error("unique index")],
        ),
        (
            "drop_index_if_exists_and_missing_index",
            "DROP INDEX IF EXISTS nope; DROP INDEX nope".to_owned(),
            vec![Want::Ddl, Want::Error("unknown index")],
        ),
        (
            "unique_constraint_in_create_table_is_enforced_by_its_index",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT UNIQUE); INSERT INTO t VALUES (1, 'a'); INSERT INTO t VALUES (2, 'a')".to_owned(),
            vec![Want::Ddl, Want::Affected(1), Want::Error("unique index")],
        ),
        (
            "check_constraint_is_enforced_on_insert",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER CHECK (k > 0)); INSERT INTO t VALUES (1, -5); SELECT k FROM t".to_owned(),
            vec![Want::Ddl, Want::Error("CHECK constraint"), Want::Rows(&["k"], vec![])],
        ),
        (
            "join_is_refused",
            "CREATE TABLE a (id INTEGER PRIMARY KEY); CREATE TABLE b (id INTEGER PRIMARY KEY); SELECT a.id FROM a JOIN b ON a.id = b.id".to_owned(),
            vec![Want::Ddl, Want::Ddl, Want::Error("JOIN")],
        ),
        (
            "transaction_control_is_refused",
            "BEGIN".to_owned(),
            vec![Want::Error("transaction control")],
        ),
        (
            "table_without_primary_key_cannot_be_written",
            "CREATE TABLE p (a INTEGER); INSERT INTO p VALUES (1)".to_owned(),
            vec![Want::Ddl, Want::Error("PRIMARY KEY")],
        ),
        // INSERT
        (
            "insert_all_columns_several_rows",
            format!(
                "{}; INSERT INTO t VALUES (1, 10, 'a'), (2, 20, 'b'); SELECT id, k, v FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Rows(
                    &["id", "k", "v"],
                    vec![vec![int(1), int(10), text("a")], vec![int(2), int(20), text("b")]],
                ),
            ],
        ),
        (
            "insert_with_column_list_fills_the_rest_with_null",
            format!(
                "{}; INSERT INTO t (v, id) VALUES ('x', 3); SELECT id, k, v FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Rows(&["id", "k", "v"], vec![vec![int(3), null(), text("x")]]),
            ],
        ),
        (
            "insert_null_into_a_nullable_column",
            format!("{}; INSERT INTO t VALUES (1, NULL, NULL); SELECT k, v FROM t", t()),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Rows(&["k", "v"], vec![vec![null(), null()]]),
            ],
        ),
        (
            "insert_null_primary_key_is_refused",
            format!("{}; INSERT INTO t (id) VALUES (NULL)", t()),
            vec![Want::Ddl, Want::Error("NOT NULL")],
        ),
        (
            "insert_null_into_not_null_column_is_refused",
            "CREATE TABLE n (id INTEGER PRIMARY KEY, x TEXT NOT NULL); INSERT INTO n VALUES (1, NULL); SELECT id FROM n".to_owned(),
            vec![Want::Ddl, Want::Error("NOT NULL"), Want::Rows(&["id"], vec![])],
        ),
        (
            "insert_integer_widens_into_a_real_column",
            "CREATE TABLE r (id INTEGER PRIMARY KEY, x REAL); INSERT INTO r VALUES (1, 2); SELECT x FROM r".to_owned(),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Rows(&["x"], vec![vec![real(2.0)]]),
            ],
        ),
        (
            "insert_duplicate_key_writes_nothing",
            format!(
                "{}; INSERT INTO t VALUES (1, 1, 'a'); INSERT INTO t VALUES (1, 2, 'b'); SELECT id, v FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Error("already exists"),
                Want::Rows(&["id", "v"], vec![vec![int(1), text("a")]]),
            ],
        ),
        (
            "multi_row_insert_with_a_later_duplicate_writes_nothing",
            format!(
                "{}; INSERT INTO t VALUES (5, 5, 'e'); INSERT INTO t VALUES (6, 6, 'f'), (5, 7, 'g'); SELECT id FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Error("already exists"),
                Want::Rows(&["id"], vec![vec![int(5)]]),
            ],
        ),
        (
            "insert_run_time_error_in_a_later_row_writes_nothing",
            format!(
                "{}; INSERT INTO t VALUES (7, 1, 'a'), (8, 9223372036854775807 + 1, 'b'); SELECT id FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Error("integer overflow"),
                Want::Rows(&["id"], vec![]),
            ],
        ),
        (
            "insert_type_mismatch_refuses_the_whole_statement",
            format!(
                "{}; INSERT INTO t VALUES (1, 1, 'a'), (2, 'x', 'b'); SELECT id FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Error("type mismatch"),
                Want::Rows(&["id"], vec![]),
            ],
        ),
        (
            "insert_wrong_value_count",
            format!("{}; INSERT INTO t VALUES (1, 2)", t()),
            vec![Want::Ddl, Want::Error("expected 3 values per row")],
        ),
        (
            "insert_unknown_column",
            format!("{}; INSERT INTO t (nope) VALUES (1)", t()),
            vec![Want::Ddl, Want::Error("unknown column")],
        ),
        (
            "insert_into_missing_table",
            "INSERT INTO nope VALUES (1)".to_owned(),
            vec![Want::Error("unknown table")],
        ),
        // UPDATE
        (
            "update_with_where_counts_matches",
            format!(
                "{}; INSERT INTO t VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c'); UPDATE t SET v = 'z' WHERE k >= 20; SELECT id, v FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(3),
                Want::Affected(2),
                Want::Rows(
                    &["id", "v"],
                    vec![
                        vec![int(1), text("a")],
                        vec![int(2), text("z")],
                        vec![int(3), text("z")],
                    ],
                ),
            ],
        ),
        (
            "update_changes_the_primary_key",
            format!(
                "{}; INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b'); UPDATE t SET id = 7 WHERE id = 1; SELECT id FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Affected(1),
                Want::Rows(&["id"], vec![vec![int(2)], vec![int(7)]]),
            ],
        ),
        (
            "update_primary_key_onto_an_existing_one_is_refused",
            format!(
                "{}; INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b'); UPDATE t SET id = 2 WHERE id = 1",
                t()
            ),
            vec![Want::Ddl, Want::Affected(2), Want::Error("already exists")],
        ),
        (
            "update_unique_column_onto_a_duplicate_is_refused",
            format!(
                "{}; CREATE UNIQUE INDEX uv ON t (v); INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b'); UPDATE t SET v = 'a' WHERE id = 2",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Ddl,
                Want::Affected(2),
                Want::Error("unique index"),
            ],
        ),
        (
            "update_set_reads_the_old_row_not_earlier_sets",
            format!(
                "{}; INSERT INTO s VALUES (1, 5, 0); UPDATE s SET a = a + 1, b = a; SELECT id, a, b FROM s",
                S
            ),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Affected(1),
                Want::Rows(&["id", "a", "b"], vec![vec![int(1), int(6), int(5)]]),
            ],
        ),
        (
            "update_where_reads_the_column_it_sets",
            format!(
                "{}; INSERT INTO s VALUES (1, 10, 0), (2, 20, 0); UPDATE s SET a = a + 1 WHERE a = 10; SELECT id, a FROM s",
                S
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Affected(1),
                Want::Rows(&["id", "a"], vec![vec![int(1), int(11)], vec![int(2), int(20)]]),
            ],
        ),
        (
            "update_with_no_match_changes_nothing",
            format!("{}; INSERT INTO t VALUES (1, 1, 'a'); UPDATE t SET v = 'q' WHERE id = 99", t()),
            vec![Want::Ddl, Want::Affected(1), Want::Affected(0)],
        ),
        (
            "update_null_into_not_null_column_is_refused_and_writes_nothing",
            "CREATE TABLE n (id INTEGER PRIMARY KEY, x TEXT NOT NULL); INSERT INTO n VALUES (1, 'a'); UPDATE n SET x = NULL; SELECT x FROM n".to_owned(),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Error("NOT NULL"),
                Want::Rows(&["x"], vec![vec![text("a")]]),
            ],
        ),
        (
            "update_run_time_error_on_a_later_row_writes_nothing",
            format!(
                "{}; INSERT INTO s VALUES (1, 5, 0), (2, 9223372036854775807, 0); UPDATE s SET a = a + 1; SELECT id, a FROM s",
                S
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Error("integer overflow"),
                Want::Rows(
                    &["id", "a"],
                    vec![vec![int(1), int(5)], vec![int(2), int(i64::MAX)]],
                ),
            ],
        ),
        // DELETE
        (
            "delete_with_where_counts_removed_rows",
            format!(
                "{}; INSERT INTO t VALUES (1, 1, 'a'), (2, 20, 'b'), (3, 30, 'c'); DELETE FROM t WHERE k > 10; SELECT id FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(3),
                Want::Affected(2),
                Want::Rows(&["id"], vec![vec![int(1)]]),
            ],
        ),
        (
            "delete_without_where_removes_every_row",
            format!("{}; INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b'); DELETE FROM t; SELECT id FROM t", t()),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Affected(2),
                Want::Rows(&["id"], vec![]),
            ],
        ),
        (
            "delete_where_null_keeps_the_row",
            format!(
                "{}; INSERT INTO t VALUES (1, NULL, 'a'), (2, 5, 'b'); DELETE FROM t WHERE k > 0; SELECT id FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Affected(1),
                Want::Rows(&["id"], vec![vec![int(1)]]),
            ],
        ),
        (
            "delete_where_not_of_null_keeps_the_row",
            format!(
                "{}; INSERT INTO t VALUES (1, NULL, 'a'), (2, -1, 'b'); DELETE FROM t WHERE NOT (k > 0); SELECT id FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Affected(1),
                Want::Rows(&["id"], vec![vec![int(1)]]),
            ],
        ),
        // SELECT
        (
            "select_projection_with_expressions_and_names",
            format!(
                "{}; INSERT INTO t VALUES (1, 10, 'a'); SELECT id + 1 AS next, k * 2, v FROM t",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Rows(&["next", "?column?", "v"], vec![vec![int(2), int(20), text("a")]]),
            ],
        ),
        (
            "select_where_with_null_keeps_only_true",
            format!(
                "{}; INSERT INTO t VALUES (1, NULL, 'a'), (2, 3, 'b'); SELECT id FROM t WHERE k > 0; SELECT id FROM t WHERE NOT k > 0",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Rows(&["id"], vec![vec![int(2)]]),
                Want::Rows(&["id"], vec![]),
            ],
        ),
        (
            "select_is_null_and_is_not_null",
            format!(
                "{}; INSERT INTO t VALUES (1, NULL, 'a'), (2, 0, 'b'); SELECT id FROM t WHERE k IS NULL; SELECT id FROM t WHERE k IS NOT NULL",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Rows(&["id"], vec![vec![int(1)]]),
                Want::Rows(&["id"], vec![vec![int(2)]]),
            ],
        ),
        (
            "select_or_with_null_and_true",
            format!(
                "{}; INSERT INTO t VALUES (1, NULL, 'a'), (2, 0, 'b'); SELECT id FROM t WHERE k IS NULL OR k = 0",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Rows(&["id"], vec![vec![int(1)], vec![int(2)]]),
            ],
        ),
        (
            "order_by_ascending_puts_null_first",
            format!(
                "{}; INSERT INTO t VALUES (1, 30, 'a'), (2, NULL, 'b'), (3, 10, 'c'); SELECT id FROM t ORDER BY k",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(3),
                Want::Rows(&["id"], vec![vec![int(2)], vec![int(3)], vec![int(1)]]),
            ],
        ),
        (
            "order_by_descending_puts_null_last",
            format!(
                "{}; INSERT INTO t VALUES (1, 30, 'a'), (2, NULL, 'b'), (3, 10, 'c'); SELECT id FROM t ORDER BY k DESC",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(3),
                Want::Rows(&["id"], vec![vec![int(1)], vec![int(3)], vec![int(2)]]),
            ],
        ),
        (
            "order_by_ties_keep_primary_key_order",
            format!(
                "{}; INSERT INTO t VALUES (1, 5, 'a'), (2, 5, 'b'), (3, 1, 'c'); SELECT id FROM t ORDER BY k",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(3),
                Want::Rows(&["id"], vec![vec![int(3)], vec![int(1)], vec![int(2)]]),
            ],
        ),
        (
            "order_by_two_keys_with_mixed_directions",
            format!(
                "{}; INSERT INTO t VALUES (1, 5, 'a'), (2, 5, 'b'), (3, 1, 'c'); SELECT id FROM t ORDER BY k DESC, id DESC",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(3),
                Want::Rows(&["id"], vec![vec![int(2)], vec![int(1)], vec![int(3)]]),
            ],
        ),
        (
            "order_by_an_expression_not_in_the_select_list",
            format!(
                "{}; INSERT INTO t VALUES (1, 3, 'a'), (2, 1, 'b'), (3, 2, 'c'); SELECT v FROM t ORDER BY k * -1",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(3),
                Want::Rows(&["v"], vec![vec![text("a")], vec![text("c")], vec![text("b")]]),
            ],
        ),
        (
            "limit_zero_returns_no_rows",
            format!("{}; INSERT INTO t VALUES (1, 1, 'a'); SELECT id FROM t LIMIT 0", t()),
            vec![Want::Ddl, Want::Affected(1), Want::Rows(&["id"], vec![])],
        ),
        (
            "limit_larger_than_the_table_returns_every_row",
            format!("{}; INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b'); SELECT id FROM t LIMIT 100", t()),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Rows(&["id"], vec![vec![int(1)], vec![int(2)]]),
            ],
        ),
        (
            "limit_cuts_after_the_sort",
            format!(
                "{}; INSERT INTO t VALUES (1, 1, 'a'), (2, 3, 'b'), (3, 2, 'c'); SELECT id FROM t ORDER BY k DESC LIMIT 2",
                t()
            ),
            vec![
                Want::Ddl,
                Want::Affected(3),
                Want::Rows(&["id"], vec![vec![int(2)], vec![int(3)]]),
            ],
        ),
        (
            "without_order_by_rows_come_in_primary_key_order",
            format!("{}; INSERT INTO t VALUES (3, 1, 'a'), (1, 1, 'b'), (2, 1, 'c'); SELECT id FROM t", t()),
            vec![
                Want::Ddl,
                Want::Affected(3),
                Want::Rows(&["id"], vec![vec![int(1)], vec![int(2)], vec![int(3)]]),
            ],
        ),
        (
            "select_without_from_evaluates_once",
            "SELECT 1 + 2 AS three, 'x'".to_owned(),
            vec![Want::Rows(&["three", "?column?"], vec![vec![int(3), text("x")]])],
        ),
        (
            "select_without_from_respects_where",
            "SELECT 1 WHERE 1 < 2; SELECT 1 WHERE 2 < 1".to_owned(),
            vec![
                Want::Rows(&["?column?"], vec![vec![int(1)]]),
                Want::Rows(&["?column?"], vec![]),
            ],
        ),
        (
            "select_null_arithmetic_is_null",
            "SELECT NULL + 1".to_owned(),
            vec![Want::Rows(&["?column?"], vec![vec![null()]])],
        ),
        (
            "integer_division_truncates_and_real_division_does_not",
            "SELECT 7 / 2, 7.0 / 2, -7 / 2".to_owned(),
            vec![Want::Rows(
                &["?column?", "?column?", "?column?"],
                vec![vec![int(3), real(3.5), int(-3)]],
            )],
        ),
        (
            "division_by_zero_is_an_error",
            "SELECT 1 / 0".to_owned(),
            vec![Want::Error("division by zero")],
        ),
        (
            "integer_overflow_in_a_select_is_an_error",
            "SELECT 9223372036854775807 + 1".to_owned(),
            vec![Want::Error("integer overflow")],
        ),
        (
            "error_in_the_select_list_fails_the_statement",
            format!(
                "{}; INSERT INTO t VALUES (1, 9223372036854775807, 'a'); SELECT k + 1 FROM t",
                t()
            ),
            vec![Want::Ddl, Want::Affected(1), Want::Error("integer overflow")],
        ),
        (
            "comparisons_across_types",
            "SELECT 1 = 1.0, 2 < 2.5, 'B' < 'a', TRUE > FALSE".to_owned(),
            vec![Want::Rows(
                &["?column?", "?column?", "?column?", "?column?"],
                vec![vec![boolean(true), boolean(true), boolean(true), boolean(true)]],
            )],
        ),
    ]
}

/// Cases for star projection, unique entries that move, and keys that shift within one statement.
#[test]
fn projection_and_update_cases() {
    let cases: Vec<(&str, String, Vec<Want>)> = vec![
        (
            "select_star_and_qualified_star",
            format!(
                "{}; INSERT INTO t VALUES (1, 10, 'a'); SELECT * FROM t; SELECT t.* FROM t",
                T
            ),
            vec![
                Want::Ddl,
                Want::Affected(1),
                Want::Rows(&["id", "k", "v"], vec![vec![int(1), int(10), text("a")]]),
                Want::Rows(&["id", "k", "v"], vec![vec![int(1), int(10), text("a")]]),
            ],
        ),
        (
            "update_of_a_unique_column_moves_its_entry",
            format!(
                "{}; CREATE UNIQUE INDEX uv ON t (v); INSERT INTO t VALUES (1, 1, 'a'); UPDATE t SET v = 'c' WHERE id = 1; INSERT INTO t VALUES (2, 2, 'a'); INSERT INTO t VALUES (3, 3, 'c')",
                T
            ),
            vec![
                Want::Ddl,
                Want::Ddl,
                Want::Affected(1),
                Want::Affected(1),
                Want::Affected(1),
                Want::Error("unique index"),
            ],
        ),
        (
            "update_shifting_primary_keys_up_succeeds",
            format!(
                "{}; INSERT INTO s VALUES (1, 0, 0), (2, 0, 0); UPDATE s SET id = id + 1; SELECT id FROM s",
                S
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Affected(2),
                Want::Rows(&["id"], vec![vec![int(2)], vec![int(3)]]),
            ],
        ),
        (
            "update_shifting_primary_keys_down_succeeds",
            format!(
                "{}; INSERT INTO s VALUES (1, 0, 0), (2, 0, 0); UPDATE s SET id = id - 1; SELECT id FROM s",
                S
            ),
            vec![
                Want::Ddl,
                Want::Affected(2),
                Want::Affected(2),
                Want::Rows(&["id"], vec![vec![int(0)], vec![int(1)]]),
            ],
        ),
        (
            "update_shifting_a_unique_value_up_succeeds",
            "CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER); CREATE UNIQUE INDEX uk ON u (k); INSERT INTO u VALUES (1, 1), (2, 2); UPDATE u SET k = k + 1; SELECT k FROM u".to_owned(),
            vec![
                Want::Ddl,
                Want::Ddl,
                Want::Affected(2),
                Want::Affected(2),
                Want::Rows(&["k"], vec![vec![int(2)], vec![int(3)]]),
            ],
        ),
        (
            "update_shifting_a_unique_value_down_succeeds",
            "CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER); CREATE UNIQUE INDEX uk ON u (k); INSERT INTO u VALUES (1, 1), (2, 2); UPDATE u SET k = k - 1; SELECT k FROM u".to_owned(),
            vec![
                Want::Ddl,
                Want::Ddl,
                Want::Affected(2),
                Want::Affected(2),
                Want::Rows(&["k"], vec![vec![int(0)], vec![int(1)]]),
            ],
        ),
        (
            "create_if_not_exists_on_an_existing_table_ignores_its_unique_clause",
            format!(
                "{}; CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, v TEXT UNIQUE)",
                T
            ),
            vec![Want::Ddl, Want::Ddl],
        ),
    ];
    for (name, script, expected) in &cases {
        check(name, script, expected);
    }
}

#[test]
fn script_cases() {
    let cases = cases();
    assert!(
        cases.len() >= 40,
        "the suite should hold at least 40 cases, has {}",
        cases.len()
    );
    for (name, script, expected) in &cases {
        check(name, script, expected);
    }
}

#[test]
fn a_conflict_with_another_open_transaction_is_reported_as_one() {
    let (_vfs, mut tree) = tree();
    let setup = tree.begin().unwrap();
    execute(&mut tree, setup, &parse(T).unwrap()[0]).unwrap();
    tree.commit(setup).unwrap();

    let first = tree.begin().unwrap();
    let insert = &parse("INSERT INTO t VALUES (5, 5, 'a')").unwrap()[0];
    execute(&mut tree, first, insert).unwrap();

    let second = tree.begin().unwrap();
    let err = execute(&mut tree, second, insert).unwrap_err();
    assert!(err.is_conflict(), "{err:?}");
    tree.rollback(second).unwrap();
    tree.rollback(first).unwrap();
}

#[test]
fn a_committed_write_is_seen_by_a_later_transaction() {
    let (_vfs, mut tree) = tree();
    let setup = tree.begin().unwrap();
    execute(&mut tree, setup, &parse(T).unwrap()[0]).unwrap();
    tree.commit(setup).unwrap();

    let writer = tree.begin().unwrap();
    execute(
        &mut tree,
        writer,
        &parse("INSERT INTO t VALUES (1, 1, 'a')").unwrap()[0],
    )
    .unwrap();
    tree.commit(writer).unwrap();

    let reader = tree.begin().unwrap();
    let rows = match execute(&mut tree, reader, &parse("SELECT id, v FROM t").unwrap()[0]).unwrap()
    {
        Output::Rows(set) => set.rows,
        other => panic!("expected rows, got {other:?}"),
    };
    assert_eq!(rows, vec![vec![int(1), text("a")]]);
    tree.commit(reader).unwrap();
}

#[test]
fn a_snapshot_taken_before_a_write_does_not_see_it() {
    let (_vfs, mut tree) = tree();
    let setup = tree.begin().unwrap();
    execute(&mut tree, setup, &parse(T).unwrap()[0]).unwrap();
    tree.commit(setup).unwrap();

    let snapshot = tree.begin_with(Isolation::Snapshot).unwrap();
    let writer = tree.begin().unwrap();
    execute(
        &mut tree,
        writer,
        &parse("INSERT INTO t VALUES (1, 1, 'a')").unwrap()[0],
    )
    .unwrap();
    tree.commit(writer).unwrap();

    let select = &parse("SELECT id FROM t").unwrap()[0];
    match execute(&mut tree, snapshot, select).unwrap() {
        Output::Rows(set) => assert!(set.rows.is_empty(), "{:?}", set.rows),
        other => panic!("expected rows, got {other:?}"),
    }
    tree.commit(snapshot).unwrap();
}

#[test]
fn a_rolled_back_statement_leaves_no_rows() {
    let (_vfs, mut tree) = tree();
    let setup = tree.begin().unwrap();
    execute(&mut tree, setup, &parse(T).unwrap()[0]).unwrap();
    tree.commit(setup).unwrap();

    let txn = tree.begin().unwrap();
    execute(
        &mut tree,
        txn,
        &parse("INSERT INTO t VALUES (1, 1, 'a')").unwrap()[0],
    )
    .unwrap();
    tree.rollback(txn).unwrap();

    let reader = tree.begin().unwrap();
    let rows = match execute(&mut tree, reader, &parse("SELECT id FROM t").unwrap()[0]).unwrap() {
        Output::Rows(set) => set.rows,
        other => panic!("expected rows, got {other:?}"),
    };
    assert!(rows.is_empty());
    tree.commit(reader).unwrap();
}

/// The error type is the one a caller matches on.
#[test]
fn an_unknown_column_is_a_bind_error() {
    let (_vfs, mut tree) = tree();
    let txn = tree.begin().unwrap();
    let err = execute(
        &mut tree,
        txn,
        &parse("SELECT nope FROM nothing").unwrap()[0],
    )
    .unwrap_err();
    assert!(matches!(err, ExecError::Bind(_)), "{err:?}");
    tree.rollback(txn).unwrap();
}
