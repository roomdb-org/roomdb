//! The new expression forms inside a grouped SELECT: CASE, CAST, IN and BETWEEN over aggregates and
//! group keys, which the group rewrite must reach.

mod common;

use common::run::{boolean, int, null, query, text};
use roomdb_sql::Value;

/// Rows with id 1 to 6. k is 10, NULL, 10, NULL, 20, 10.
const T: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER); \
     INSERT INTO t VALUES (1, 10), (2, NULL), (3, 10), (4, NULL), (5, 20), (6, 10)";

fn rows(select: &str) -> Vec<Vec<Value>> {
    query(&format!("{T}; {select}"))
}

#[test]
fn case_cast_and_in_over_aggregates_and_keys_read_the_group_row() {
    assert_eq!(
        rows(
            "SELECT k, CASE WHEN COUNT(*) > 2 THEN 'many' ELSE 'few' END, \
             CAST(COUNT(*) AS TEXT), COUNT(*) IN (1, 3) FROM t GROUP BY k"
        ),
        vec![
            vec![null(), text("few"), text("2"), boolean(false)],
            vec![int(10), text("many"), text("3"), boolean(true)],
            vec![int(20), text("few"), text("1"), boolean(true)],
        ]
    );
}

#[test]
fn having_with_between_over_an_aggregate() {
    assert_eq!(
        rows("SELECT k FROM t GROUP BY k HAVING COUNT(*) BETWEEN 2 AND 3"),
        vec![vec![null()], vec![int(10)]]
    );
}

#[test]
fn having_with_in_over_a_key_and_an_aggregate() {
    assert_eq!(
        rows("SELECT k, SUM(id) FROM t GROUP BY k HAVING k IN (20, NULL) OR COUNT(*) NOT IN (2)"),
        vec![vec![int(10), int(10)], vec![int(20), int(5)]]
    );
}

#[test]
fn order_by_a_case_over_an_aggregate() {
    assert_eq!(
        rows("SELECT k FROM t GROUP BY k ORDER BY CASE WHEN COUNT(*) = 1 THEN 0 ELSE 1 END, k"),
        vec![vec![int(20)], vec![null()], vec![int(10)]]
    );
}
