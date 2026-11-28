//! DISTINCT, OFFSET and LIMIT: where each one sits in the pipeline, the NULL rules of DISTINCT, and
//! the rules for the OFFSET count.

mod common;

use common::run::{int, null, query, query_error, text};
use roomdb_sql::{Error, ExecError, Value};

/// Rows with id 1 to 6. k is 10, NULL, 10, NULL, 20, 10. v is a, b, a, NULL, b, c.
const T: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, v TEXT); \
     INSERT INTO t VALUES (1, 10, 'a'), (2, NULL, 'b'), (3, 10, 'a'), \
     (4, NULL, NULL), (5, 20, 'b'), (6, 10, 'c')";

fn rows(select: &str) -> Vec<Vec<Value>> {
    query(&format!("{T}; {select}"))
}

fn ints(values: &[i64]) -> Vec<Vec<Value>> {
    values.iter().map(|value| vec![int(*value)]).collect()
}

// ---------------------------------------------------------------------------
// DISTINCT
// ---------------------------------------------------------------------------

#[test]
fn distinct_keeps_one_null_and_the_first_occurrence_order() {
    // Rows in key order: 10, NULL, 10, NULL, 20, 10. The first 10, the first NULL and 20 remain.
    assert_eq!(
        rows("SELECT DISTINCT k FROM t"),
        vec![vec![int(10)], vec![null()], vec![int(20)]]
    );
    assert_eq!(
        rows("SELECT DISTINCT v FROM t"),
        vec![
            vec![text("a")],
            vec![text("b")],
            vec![null()],
            vec![text("c")]
        ]
    );
}

#[test]
fn distinct_over_several_columns_compares_the_whole_row() {
    assert_eq!(
        rows("SELECT DISTINCT k, v FROM t"),
        vec![
            vec![int(10), text("a")],
            vec![null(), text("b")],
            vec![null(), null()],
            vec![int(20), text("b")],
            vec![int(10), text("c")],
        ]
    );
}

#[test]
fn distinct_over_a_boolean_expression() {
    assert_eq!(
        rows("SELECT DISTINCT k IS NULL FROM t"),
        vec![vec![Value::Boolean(false)], vec![Value::Boolean(true)]]
    );
}

#[test]
fn distinct_with_order_by_sorts_then_keeps_the_first_of_each_value() {
    // NULL sorts first in ascending order and last in descending order.
    assert_eq!(
        rows("SELECT DISTINCT k FROM t ORDER BY k"),
        vec![vec![null()], vec![int(10)], vec![int(20)]]
    );
    assert_eq!(
        rows("SELECT DISTINCT k FROM t ORDER BY k DESC"),
        vec![vec![int(20)], vec![int(10)], vec![null()]]
    );
}

#[test]
fn distinct_with_order_by_on_an_unselected_column_is_refused_by_name() {
    // The standard refuses this form: rows are compared on their output values, and the sort key
    // is not one of them.
    match query_error(&format!("{T}; SELECT DISTINCT v FROM t ORDER BY id")) {
        ExecError::Bind(Error::Unsupported { construct }) => {
            assert!(construct.contains("DISTINCT"), "{construct}");
        }
        other => panic!("the form should be refused by name, got {other:?}"),
    }
}

#[test]
fn distinct_applies_before_limit_and_offset() {
    assert_eq!(
        rows("SELECT DISTINCT k FROM t ORDER BY k DESC LIMIT 2 OFFSET 1"),
        vec![vec![int(10)], vec![null()]]
    );
    // There are three distinct values, so OFFSET 3 skips all of them. Skipping before DISTINCT would
    // leave the duplicates behind, so this checks the order of the two steps.
    assert_eq!(
        rows("SELECT DISTINCT k FROM t OFFSET 3"),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        rows("SELECT DISTINCT k FROM t OFFSET 2"),
        vec![vec![int(20)]]
    );
}

#[test]
fn distinct_of_no_rows_is_no_rows() {
    assert_eq!(
        query("CREATE TABLE e (id INTEGER PRIMARY KEY, x INTEGER); SELECT DISTINCT x FROM e"),
        Vec::<Vec<Value>>::new()
    );
}

// ---------------------------------------------------------------------------
// OFFSET and LIMIT
// ---------------------------------------------------------------------------

#[test]
fn offset_alone_skips_rows() {
    assert_eq!(rows("SELECT id FROM t OFFSET 2"), ints(&[3, 4, 5, 6]));
    assert_eq!(rows("SELECT id FROM t OFFSET 0"), ints(&[1, 2, 3, 4, 5, 6]));
}

#[test]
fn offset_with_limit_skips_before_the_limit_counts() {
    assert_eq!(rows("SELECT id FROM t LIMIT 2 OFFSET 2"), ints(&[3, 4]));
    assert_eq!(
        rows("SELECT id FROM t ORDER BY id DESC LIMIT 2 OFFSET 1"),
        ints(&[5, 4])
    );
    // Five rows are skipped, so only the last row is left for the limit.
    assert_eq!(rows("SELECT id FROM t LIMIT 2 OFFSET 5"), ints(&[6]));
    assert_eq!(
        rows("SELECT id FROM t LIMIT 0 OFFSET 2"),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn offset_past_the_end_gives_no_rows() {
    assert_eq!(rows("SELECT id FROM t OFFSET 6"), Vec::<Vec<Value>>::new());
    assert_eq!(rows("SELECT id FROM t OFFSET 10"), Vec::<Vec<Value>>::new());
    assert_eq!(
        rows("SELECT id FROM t LIMIT 3 OFFSET 10"),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn offset_is_folded_like_limit() {
    assert_eq!(rows("SELECT id FROM t OFFSET 1 + 1"), ints(&[3, 4, 5, 6]));
    assert_eq!(
        rows("SELECT id FROM t OFFSET 2 * 3 - 5"),
        ints(&[2, 3, 4, 5, 6])
    );
}

#[test]
fn offset_rows_keyword_is_accepted() {
    assert_eq!(rows("SELECT id FROM t OFFSET 4 ROWS"), ints(&[5, 6]));
}

#[test]
fn offset_that_is_negative_is_refused() {
    let error = query_error(&format!("{T}; SELECT id FROM t OFFSET -1"));
    assert!(
        matches!(&error, ExecError::Bind(Error::InvalidOffset { message }) if message == "OFFSET must be a non-negative integer, got -1"),
        "{error:?}"
    );
}

#[test]
fn offset_that_refers_to_a_column_is_refused() {
    let error = query_error(&format!("{T}; SELECT id FROM t OFFSET id"));
    assert!(
        matches!(&error, ExecError::Bind(Error::InvalidOffset { message }) if message == "OFFSET cannot refer to a column"),
        "{error:?}"
    );
}

#[test]
fn offset_of_a_non_integer_is_a_type_mismatch() {
    let error = query_error(&format!("{T}; SELECT id FROM t OFFSET 1.5"));
    assert!(
        matches!(&error, ExecError::Bind(Error::TypeMismatch { context, .. }) if context == "OFFSET"),
        "{error:?}"
    );
    let error = query_error(&format!("{T}; SELECT id FROM t OFFSET NULL"));
    assert!(
        matches!(&error, ExecError::Bind(Error::TypeMismatch { context, found, .. }) if context == "OFFSET" && found == "NULL"),
        "{error:?}"
    );
}

#[test]
fn offset_division_by_zero_is_refused_when_bound() {
    let error = query_error(&format!("{T}; SELECT id FROM t OFFSET 1 / 0"));
    assert!(
        matches!(&error, ExecError::Bind(Error::InvalidOffset { message }) if message == "division by zero in OFFSET"),
        "{error:?}"
    );
}
