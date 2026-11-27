//! Aggregates, GROUP BY, HAVING and ORDER BY on an aggregate, run through the public executor.

mod common;

use common::run::{boolean, int, null, query, query_error, real, text};
use roomdb_sql::{Error, EvalError, ExecError, Value};

/// Rows with id 1 to 6. k is 10, NULL, 10, NULL, 20, 10. v is a, b, a, NULL, b, c.
const T: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, v TEXT); \
     INSERT INTO t VALUES (1, 10, 'a'), (2, NULL, 'b'), (3, 10, 'a'), \
     (4, NULL, NULL), (5, 20, 'b'), (6, 10, 'c')";

fn rows(select: &str) -> Vec<Vec<Value>> {
    query(&format!("{T}; {select}"))
}

fn bind_error(select: &str) -> Error {
    match query_error(&format!("{T}; {select}")) {
        ExecError::Bind(error) => error,
        other => panic!("`{select}` should be a binding error, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Aggregates without GROUP BY
// ---------------------------------------------------------------------------

#[test]
fn aggregates_over_an_empty_table_give_one_row() {
    assert_eq!(
        query(
            "CREATE TABLE e (id INTEGER PRIMARY KEY, x INTEGER); \
             SELECT COUNT(*), COUNT(x), SUM(x), AVG(x), MIN(x), MAX(x) FROM e"
        ),
        vec![vec![int(0), int(0), null(), null(), null(), null()]]
    );
}

#[test]
fn aggregates_over_no_rows_that_pass_where_give_one_row() {
    assert_eq!(
        rows("SELECT COUNT(*), SUM(k) FROM t WHERE id > 100"),
        vec![vec![int(0), null()]]
    );
}

#[test]
fn a_grouped_query_over_an_empty_input_gives_no_rows() {
    assert_eq!(
        rows("SELECT k, COUNT(*) FROM t WHERE id > 100 GROUP BY k"),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn aggregates_skip_nulls_and_count_star_does_not() {
    // k is non-NULL in rows 1, 3, 5 and 6, with values 10, 10, 20 and 10.
    assert_eq!(
        rows("SELECT COUNT(*), COUNT(k), SUM(k), AVG(k), MIN(k), MAX(k), COUNT(v) FROM t"),
        vec![vec![
            int(6),
            int(4),
            int(50),
            real(12.5),
            int(10),
            int(20),
            int(5)
        ]]
    );
}

#[test]
fn sum_over_only_nulls_is_null() {
    assert_eq!(
        rows("SELECT SUM(k), AVG(k) FROM t WHERE k IS NULL"),
        vec![vec![null(), null()]]
    );
}

#[test]
fn avg_is_real_even_over_integers() {
    assert_eq!(
        rows("SELECT AVG(k) FROM t WHERE k = 10"),
        vec![vec![real(10.0)]]
    );
    assert_eq!(rows("SELECT AVG(id) FROM t"), vec![vec![real(3.5)]]);
}

#[test]
fn sum_of_integers_that_overflow_is_a_run_time_error() {
    let error = query_error(
        "CREATE TABLE o (id INTEGER PRIMARY KEY, x INTEGER); \
         INSERT INTO o VALUES (1, 9223372036854775807), (2, 1); \
         SELECT SUM(x) FROM o",
    );
    assert!(
        matches!(
            &error,
            ExecError::Eval(EvalError::IntegerOverflow { operator: "SUM" })
        ),
        "{error:?}"
    );
}

#[test]
fn sum_checks_only_the_final_total_so_an_intermediate_overflow_is_not_an_error() {
    assert_eq!(
        query(
            "CREATE TABLE o (id INTEGER PRIMARY KEY, x INTEGER); \
             INSERT INTO o VALUES (1, 9223372036854775807), (2, 1), (3, -1); \
             SELECT SUM(x) FROM o"
        ),
        vec![vec![int(i64::MAX)]]
    );
}

#[test]
fn distinct_inside_an_aggregate_counts_each_value_once() {
    assert_eq!(
        rows("SELECT COUNT(DISTINCT k), SUM(DISTINCT k), COUNT(DISTINCT v) FROM t"),
        vec![vec![int(2), int(30), int(3)]]
    );
}

#[test]
fn min_and_max_of_text() {
    assert_eq!(
        rows("SELECT MIN(v), MAX(v) FROM t"),
        vec![vec![text("a"), text("c")]]
    );
}

#[test]
fn aggregates_without_from_see_one_empty_row() {
    assert_eq!(
        query("SELECT COUNT(*), SUM(1), AVG(1.5), MIN(2) + 1"),
        vec![vec![int(1), int(1), real(1.5), int(3)]]
    );
}

#[test]
fn an_aggregate_can_sit_inside_an_expression() {
    assert_eq!(
        rows("SELECT COUNT(*) + 1, SUM(k) * 2 FROM t"),
        vec![vec![int(7), int(100)]]
    );
}

#[test]
fn an_aggregate_argument_can_be_an_expression() {
    assert_eq!(
        rows("SELECT SUM(CASE WHEN v = 'a' THEN id ELSE 0 END) FROM t"),
        vec![vec![int(4)]]
    );
}

#[test]
fn sum_and_avg_take_numbers_only() {
    let error = bind_error("SELECT SUM(v) FROM t");
    assert!(
        matches!(&error, Error::TypeMismatch { context, expected, .. } if context == "SUM" && expected == "INTEGER or REAL"),
        "{error:?}"
    );
    assert!(
        matches!(bind_error("SELECT AVG(v) FROM t"), Error::TypeMismatch { context, .. } if context == "AVG")
    );
}

#[test]
fn an_aggregate_in_the_wrong_place_is_refused_at_parse() {
    let error = roomdb_sql::parse("SELECT id FROM t WHERE COUNT(*) > 1").unwrap_err();
    assert!(
        matches!(&error, Error::Unsupported { construct } if construct.contains("outside a SELECT list")),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// GROUP BY
// ---------------------------------------------------------------------------

#[test]
fn group_by_puts_the_null_group_first_and_then_key_order() {
    assert_eq!(
        rows("SELECT k, COUNT(*), SUM(id) FROM t GROUP BY k"),
        vec![
            vec![null(), int(2), int(6)],
            vec![int(10), int(3), int(10)],
            vec![int(20), int(1), int(5)],
        ]
    );
}

#[test]
fn group_by_sums_and_averages_each_group_and_a_null_only_group_is_null() {
    assert_eq!(
        rows("SELECT k, SUM(k), AVG(k), COUNT(k) FROM t GROUP BY k"),
        vec![
            vec![null(), null(), null(), int(0)],
            vec![int(10), int(30), real(10.0), int(3)],
            vec![int(20), int(20), real(20.0), int(1)],
        ]
    );
}

#[test]
fn group_by_with_having_keeps_the_null_group_when_it_passes() {
    assert_eq!(
        rows("SELECT k, COUNT(*) FROM t GROUP BY k HAVING COUNT(*) > 1"),
        vec![vec![null(), int(2)], vec![int(10), int(3)]]
    );
}

#[test]
fn having_on_a_grouped_key_drops_a_group_whose_predicate_is_unknown() {
    // For the NULL group, k > 5 is unknown, so the group is dropped.
    assert_eq!(
        rows("SELECT k, COUNT(*) FROM t GROUP BY k HAVING k > 5"),
        vec![vec![int(10), int(3)], vec![int(20), int(1)]]
    );
}

#[test]
fn order_by_an_aggregate_then_a_key() {
    assert_eq!(
        rows("SELECT k, COUNT(*) FROM t GROUP BY k ORDER BY COUNT(*) DESC, k"),
        vec![
            vec![int(10), int(3)],
            vec![null(), int(2)],
            vec![int(20), int(1)]
        ]
    );
}

#[test]
fn order_by_a_grouped_key_descending_puts_null_last() {
    assert_eq!(
        rows("SELECT k, COUNT(*) FROM t GROUP BY k ORDER BY k DESC"),
        vec![
            vec![int(20), int(1)],
            vec![int(10), int(3)],
            vec![null(), int(2)]
        ]
    );
}

#[test]
fn where_filters_input_rows_before_grouping() {
    assert_eq!(
        rows("SELECT k, COUNT(*) FROM t WHERE id > 1 GROUP BY k"),
        vec![
            vec![null(), int(2)],
            vec![int(10), int(2)],
            vec![int(20), int(1)]
        ]
    );
}

#[test]
fn a_grouped_expression_matches_its_key_in_the_list() {
    assert_eq!(
        rows("SELECT k + 0, COUNT(*) FROM t GROUP BY k + 0"),
        vec![
            vec![null(), int(2)],
            vec![int(10), int(3)],
            vec![int(20), int(1)]
        ]
    );
}

#[test]
fn an_expression_over_keys_and_aggregates_reads_the_group_row() {
    assert_eq!(
        rows("SELECT k * 2 + COUNT(*) FROM t GROUP BY k"),
        vec![vec![null()], vec![int(23)], vec![int(41)]]
    );
}

#[test]
fn group_by_without_an_aggregate_is_a_distinct_over_the_keys() {
    assert_eq!(
        rows("SELECT k FROM t GROUP BY k"),
        vec![vec![null()], vec![int(10)], vec![int(20)]]
    );
}

#[test]
fn group_by_two_keys_orders_by_both() {
    assert_eq!(
        rows("SELECT k, v, COUNT(*) FROM t GROUP BY k, v"),
        vec![
            vec![null(), null(), int(1)],
            vec![null(), text("b"), int(1)],
            vec![int(10), text("a"), int(2)],
            vec![int(10), text("c"), int(1)],
            vec![int(20), text("b"), int(1)],
        ]
    );
}

#[test]
fn min_and_max_per_group() {
    assert_eq!(
        rows("SELECT k, MIN(v), MAX(v) FROM t GROUP BY k"),
        vec![
            vec![null(), text("b"), text("b")],
            vec![int(10), text("a"), text("c")],
            vec![int(20), text("b"), text("b")],
        ]
    );
}

#[test]
fn distinct_over_grouped_rows_keeps_the_first_group_order() {
    assert_eq!(
        rows("SELECT DISTINCT COUNT(*) FROM t GROUP BY k"),
        vec![vec![int(2)], vec![int(3)], vec![int(1)]]
    );
}

#[test]
fn having_without_group_by_makes_one_group() {
    assert_eq!(
        rows("SELECT COUNT(*) FROM t HAVING COUNT(*) > 5"),
        vec![vec![int(6)]]
    );
    assert_eq!(
        rows("SELECT COUNT(*) FROM t HAVING COUNT(*) > 10"),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn having_must_be_boolean() {
    let error = bind_error("SELECT k FROM t GROUP BY k HAVING COUNT(*)");
    assert!(
        matches!(&error, Error::TypeMismatch { context, found, .. } if context == "HAVING" && found == "INTEGER"),
        "{error:?}"
    );
}

#[test]
fn a_bare_column_outside_the_keys_and_aggregates_is_refused_by_name() {
    assert_eq!(
        bind_error("SELECT id, COUNT(*) FROM t GROUP BY k"),
        Error::NotGrouped {
            column: "t.id".to_owned()
        }
    );
    assert_eq!(
        bind_error("SELECT COUNT(*) FROM t GROUP BY k ORDER BY v"),
        Error::NotGrouped {
            column: "t.v".to_owned()
        }
    );
    // The select list is checked before HAVING, so the aggregate in the list passes and HAVING's
    // `id` is the one refused.
    assert_eq!(
        bind_error("SELECT COUNT(*) FROM t HAVING id > 1"),
        Error::NotGrouped {
            column: "t.id".to_owned()
        }
    );
}

#[test]
fn group_by_refuses_an_alias_and_a_position_by_name() {
    assert_eq!(
        bind_error("SELECT k AS kk, COUNT(*) FROM t GROUP BY kk"),
        Error::Unsupported {
            construct: "GROUP BY on a select alias".to_owned()
        }
    );
    assert_eq!(
        bind_error("SELECT k, COUNT(*) FROM t GROUP BY 1"),
        Error::Unsupported {
            construct: "GROUP BY column position".to_owned()
        }
    );
}

#[test]
fn group_by_a_boolean_expression_orders_false_before_true() {
    assert_eq!(
        rows("SELECT k IS NULL, COUNT(*) FROM t GROUP BY k IS NULL"),
        vec![vec![boolean(false), int(4)], vec![boolean(true), int(2)]]
    );
}
