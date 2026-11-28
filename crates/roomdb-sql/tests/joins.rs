//! INNER and LEFT joins through `execute`: ON predicates, NULL padding, several joins, and joins
//! under WHERE, grouping, DISTINCT, ORDER BY, OFFSET and LIMIT. The last tests check that a join
//! under serializable isolation records a read of every table it scans.

mod common;

use common::run::{int, query, query_error, tree};
use roomdb_common::Error as StorageError;
use roomdb_sim::SimVfs;
use roomdb_sql::{ExecError, Value, execute, parse};
use roomdb_storage::{BTree, Isolation, TxnId};

/// `a (id, x, note)`, `b (id, ax, label)` and `c (id, bx)`. Each joined column sits after the
/// first, so a reference read at the wrong offset reads the wrong value.
const SCHEMA: &str = "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER, note TEXT); \
     CREATE TABLE b (id INTEGER PRIMARY KEY, ax INTEGER, label TEXT); \
     CREATE TABLE c (id INTEGER PRIMARY KEY, bx INTEGER); \
     INSERT INTO a VALUES (1, 10, 'one'), (2, 20, 'two'), (3, NULL, 'three'), (4, 40, 'four'); \
     INSERT INTO b VALUES (1, 10, 'p'), (2, 10, 'q'), (3, 20, 'r'), (4, NULL, 's'), (5, 99, 't'); \
     INSERT INTO c VALUES (1, 1), (2, 3), (3, 3)";

fn on_schema(sql: &str) -> Vec<Vec<Value>> {
    query(&format!("{SCHEMA}; {sql}"))
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

#[test]
fn inner_join_keeps_matching_pairs_in_base_then_joined_key_order() {
    let rows = on_schema("SELECT a.id, b.id, b.label FROM a JOIN b ON b.ax = a.x");
    assert_eq!(
        rows,
        vec![
            vec![int(1), int(1), text("p")],
            vec![int(1), int(2), text("q")],
            vec![int(2), int(3), text("r")],
        ]
    );
}

#[test]
fn null_keys_never_match() {
    // a.id 3 has x NULL and b.id 4 has ax NULL. Neither appears.
    let rows = on_schema("SELECT a.id, b.id FROM a INNER JOIN b ON a.x = b.ax ORDER BY a.id, b.id");
    assert_eq!(
        rows,
        vec![
            vec![int(1), int(1)],
            vec![int(1), int(2)],
            vec![int(2), int(3)]
        ]
    );
}

#[test]
fn left_join_pads_unmatched_rows_with_null() {
    let rows = on_schema("SELECT a.id, b.id, b.label FROM a LEFT JOIN b ON b.ax = a.x");
    assert_eq!(
        rows,
        vec![
            vec![int(1), int(1), text("p")],
            vec![int(1), int(2), text("q")],
            vec![int(2), int(3), text("r")],
            vec![int(3), Value::Null, Value::Null],
            vec![int(4), Value::Null, Value::Null],
        ]
    );
}

#[test]
fn left_outer_join_is_left_join() {
    assert_eq!(
        on_schema("SELECT a.id, b.id FROM a LEFT OUTER JOIN b ON b.ax = a.x"),
        on_schema("SELECT a.id, b.id FROM a LEFT JOIN b ON b.ax = a.x")
    );
}

#[test]
fn left_join_with_where_is_null_is_an_anti_join() {
    let rows = on_schema("SELECT a.note FROM a LEFT JOIN b ON b.ax = a.x WHERE b.id IS NULL");
    assert_eq!(rows, vec![vec![text("three")], vec![text("four")]]);
}

#[test]
fn left_join_on_false_pads_every_row() {
    let rows = on_schema("SELECT a.id, b.label FROM a LEFT JOIN b ON FALSE");
    assert_eq!(
        rows,
        (1..=4)
            .map(|id| vec![int(id), Value::Null])
            .collect::<Vec<_>>()
    );
}

#[test]
fn inner_join_on_true_is_the_cross_product() {
    let rows = on_schema("SELECT a.id, c.id FROM a JOIN c ON TRUE");
    assert_eq!(rows.len(), 4 * 3);
    assert_eq!(rows[0], vec![int(1), int(1)]);
    assert_eq!(rows[1], vec![int(1), int(2)]);
    assert_eq!(rows[3], vec![int(2), int(1)]);
}

#[test]
fn on_condition_can_be_any_predicate() {
    let rows = on_schema(
        "SELECT a.id, b.id FROM a JOIN b ON b.ax < a.x AND b.label <> 'q' ORDER BY a.id, b.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![int(2), int(1)],
            vec![int(4), int(1)],
            vec![int(4), int(3)],
        ]
    );
}

#[test]
fn on_predicate_in_left_join_is_not_a_where() {
    // The ON condition limits the matches, but a row of `a` stays, padded.
    let rows = on_schema("SELECT a.id, b.id FROM a LEFT JOIN b ON b.ax = a.x AND b.label = 'q'");
    assert_eq!(
        rows,
        vec![
            vec![int(1), int(2)],
            vec![int(2), Value::Null],
            vec![int(3), Value::Null],
            vec![int(4), Value::Null],
        ]
    );
}

#[test]
fn three_way_join_chains_left_to_right() {
    let rows = on_schema(
        "SELECT a.id, b.id, c.id FROM a JOIN b ON b.ax = a.x JOIN c ON c.bx = b.id ORDER BY c.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![int(1), int(1), int(1)],
            vec![int(2), int(3), int(2)],
            vec![int(2), int(3), int(3)],
        ]
    );
}

#[test]
fn inner_join_after_left_join_drops_padded_rows() {
    let rows =
        on_schema("SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.ax = a.x JOIN c ON c.bx = b.id");
    assert_eq!(
        rows,
        vec![
            vec![int(1), int(1), int(1)],
            vec![int(2), int(3), int(2)],
            vec![int(2), int(3), int(3)],
        ]
    );
}

#[test]
fn left_join_after_left_join_pads_each_level() {
    let rows = on_schema(
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.ax = a.x LEFT JOIN c ON c.bx = b.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![int(1), int(1), int(1)],
            vec![int(1), int(2), Value::Null],
            vec![int(2), int(3), int(2)],
            vec![int(2), int(3), int(3)],
            vec![int(3), Value::Null, Value::Null],
            vec![int(4), Value::Null, Value::Null],
        ]
    );
}

#[test]
fn self_join_with_aliases() {
    let rows = on_schema("SELECT l.id, r.id FROM b AS l JOIN b r ON l.ax = r.ax AND l.id < r.id");
    assert_eq!(rows, vec![vec![int(1), int(2)]]);
}

#[test]
fn unqualified_columns_resolve_across_relations() {
    let rows = on_schema("SELECT note, label FROM a JOIN b ON ax = x WHERE label = 'r'");
    assert_eq!(rows, vec![vec![text("two"), text("r")]]);
}

#[test]
fn star_expands_every_relation_in_order() {
    let rows = on_schema("SELECT * FROM a JOIN c ON c.bx = a.id WHERE c.id = 1");
    assert_eq!(
        rows,
        vec![vec![int(1), int(10), text("one"), int(1), int(1)]]
    );
    let rows = on_schema("SELECT c.*, a.note FROM a JOIN c ON c.bx = a.id WHERE c.id = 1");
    assert_eq!(rows, vec![vec![int(1), int(1), text("one")]]);
}

#[test]
fn where_reads_every_relation() {
    let rows = on_schema(
        "SELECT a.id, b.id FROM a JOIN b ON b.ax = a.x WHERE a.note = 'one' AND b.id > 1",
    );
    assert_eq!(rows, vec![vec![int(1), int(2)]]);
}

#[test]
fn group_by_a_joined_column_with_aggregates_over_both_sides() {
    let rows = on_schema(
        "SELECT b.label, COUNT(*), COUNT(a.id), SUM(a.x) FROM b LEFT JOIN a ON a.x = b.ax \
         GROUP BY b.label HAVING COUNT(*) > 0 ORDER BY b.label DESC",
    );
    assert_eq!(
        rows,
        vec![
            vec![text("t"), int(1), int(0), Value::Null],
            vec![text("s"), int(1), int(0), Value::Null],
            vec![text("r"), int(1), int(1), int(20)],
            vec![text("q"), int(1), int(1), int(10)],
            vec![text("p"), int(1), int(1), int(10)],
        ]
    );
}

#[test]
fn group_by_with_having_over_a_join() {
    let rows = on_schema(
        "SELECT a.note, COUNT(b.id) AS n FROM a LEFT JOIN b ON b.ax = a.x \
         GROUP BY a.note HAVING COUNT(b.id) >= 1 ORDER BY COUNT(b.id) DESC, a.note",
    );
    assert_eq!(
        rows,
        vec![vec![text("one"), int(2)], vec![text("two"), int(1)]]
    );
}

#[test]
fn aggregate_without_group_by_over_a_join() {
    let rows = on_schema("SELECT COUNT(*), MAX(b.label) FROM a JOIN b ON b.ax = a.x");
    assert_eq!(rows, vec![vec![int(3), text("r")]]);
}

#[test]
fn distinct_order_offset_and_limit_over_a_join() {
    let rows = on_schema("SELECT DISTINCT a.note FROM a JOIN b ON b.ax = a.x ORDER BY a.note DESC");
    assert_eq!(rows, vec![vec![text("two")], vec![text("one")]]);
    let rows = on_schema(
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.ax = a.x ORDER BY b.label DESC, a.id \
         LIMIT 2 OFFSET 1",
    );
    assert_eq!(rows, vec![vec![int(1), int(2)], vec![int(1), int(1)]]);
}

#[test]
fn order_by_an_expression_over_both_sides() {
    let rows =
        on_schema("SELECT a.id, b.id FROM a JOIN b ON b.ax = a.x ORDER BY a.x + b.id DESC LIMIT 1");
    assert_eq!(rows, vec![vec![int(2), int(3)]]);
}

#[test]
fn case_in_and_cast_over_joined_columns() {
    let rows = on_schema(
        "SELECT CASE WHEN b.label IN ('p', 'r') THEN CAST(a.x AS TEXT) ELSE b.label END \
         FROM a JOIN b ON b.ax = a.x",
    );
    assert_eq!(
        rows,
        vec![vec![text("10")], vec![text("q")], vec![text("20")]]
    );
}

#[test]
fn join_with_an_empty_side() {
    let script = "CREATE TABLE a (id INTEGER PRIMARY KEY); CREATE TABLE e (id INTEGER PRIMARY KEY); \
                  INSERT INTO a VALUES (1), (2)";
    assert!(
        query(&format!(
            "{script}; SELECT a.id FROM a JOIN e ON e.id = a.id"
        ))
        .is_empty()
    );
    assert_eq!(
        query(&format!(
            "{script}; SELECT a.id, e.id FROM a LEFT JOIN e ON e.id = a.id"
        )),
        vec![vec![int(1), Value::Null], vec![int(2), Value::Null]]
    );
    assert!(query(&format!("{script}; SELECT e.id FROM e LEFT JOIN a ON TRUE")).is_empty());
}

#[test]
fn join_sees_rows_written_earlier_in_the_transaction() {
    let rows = on_schema(
        "INSERT INTO c VALUES (4, 2); DELETE FROM b WHERE id = 1; \
         SELECT b.id, c.id FROM b JOIN c ON c.bx = b.id ORDER BY c.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![int(3), int(2)],
            vec![int(3), int(3)],
            vec![int(2), int(4)]
        ]
    );
}

#[test]
fn an_error_in_on_stops_the_query() {
    let error = query_error(&format!(
        "{SCHEMA}; SELECT a.id FROM a JOIN b ON 1 / (b.id - b.id) = 1"
    ));
    assert!(error.to_string().contains("division by zero"), "{error}");
}

#[test]
fn ambiguous_unqualified_column_is_refused() {
    let error = query_error(&format!("{SCHEMA}; SELECT id FROM a JOIN b ON b.ax = a.x"));
    assert!(error.to_string().contains("ambiguous"), "{error}");
}

#[test]
fn duplicate_qualifier_is_refused() {
    let error = query_error(&format!("{SCHEMA}; SELECT 1 FROM a JOIN a ON TRUE"));
    assert!(error.to_string().to_lowercase().contains("a"), "{error}");
    assert!(matches!(error, ExecError::Bind(_)), "{error:?}");
}

// Serializable reads. Two serializable transactions form a cycle of read-write dependencies when
// each reads what the other writes. T1 joins the tables and writes `log`. T2 reads `log` and writes
// one of the joined tables. If T1's join recorded a read of that table, one of the two is refused;
// otherwise both commit.

fn run_in(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Result<(), ExecError> {
    for statement in parse(sql).unwrap() {
        execute(tree, txn, &statement)?;
    }
    Ok(())
}

fn is_conflict(error: &ExecError) -> bool {
    error.is_conflict()
}

/// Runs the two transactions, interleaved, and returns true when one of them was refused with a
/// conflict. T2 writes `t2_write`.
fn serializable_pair_refused(t1_join: &str, t2_write: &str) -> bool {
    let (_vfs, mut tree) = tree();
    let setup = tree.begin().unwrap();
    run_in(
        &mut tree,
        setup,
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER); \
         CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER); \
         CREATE TABLE c (id INTEGER PRIMARY KEY, x INTEGER); \
         CREATE TABLE log (id INTEGER PRIMARY KEY); \
         CREATE TABLE other (id INTEGER PRIMARY KEY); \
         INSERT INTO a VALUES (1, 1); INSERT INTO b VALUES (1, 1); INSERT INTO c VALUES (1, 1)",
    )
    .unwrap();
    tree.commit(setup).unwrap();

    let t1 = tree.begin_with(Isolation::Serializable).unwrap();
    let t2 = tree.begin_with(Isolation::Serializable).unwrap();
    let mut refused = false;
    let mut t1_open = true;
    let mut t2_open = true;
    let mut step = |tree: &mut BTree<SimVfs>, txn: TxnId, open: &mut bool, sql: &str| {
        if !*open {
            return;
        }
        if let Err(error) = run_in(tree, txn, sql) {
            assert!(is_conflict(&error), "{sql}: {error:?}");
            refused = true;
            *open = false;
            tree.rollback(txn).unwrap();
        }
    };
    step(&mut tree, t1, &mut t1_open, t1_join);
    step(&mut tree, t2, &mut t2_open, "SELECT id FROM log");
    step(&mut tree, t2, &mut t2_open, t2_write);
    step(&mut tree, t1, &mut t1_open, "INSERT INTO log VALUES (1)");
    for (txn, open) in [(t2, t2_open), (t1, t1_open)] {
        if open {
            match tree.commit(txn) {
                Ok(()) => {}
                Err(StorageError::Conflict(_)) => refused = true,
                Err(error) => panic!("commit: {error:?}"),
            }
        }
    }
    refused
}

const THREE_WAY: &str = "SELECT a.id FROM a JOIN b ON b.x = a.x LEFT JOIN c ON c.x = b.x";

#[test]
fn serializable_join_records_a_read_of_the_base_table() {
    assert!(serializable_pair_refused(
        THREE_WAY,
        "INSERT INTO a VALUES (2, 1)"
    ));
}

#[test]
fn serializable_join_records_a_read_of_the_first_joined_table() {
    assert!(serializable_pair_refused(
        THREE_WAY,
        "INSERT INTO b VALUES (2, 1)"
    ));
}

#[test]
fn serializable_join_records_a_read_of_the_last_joined_table() {
    assert!(serializable_pair_refused(
        THREE_WAY,
        "INSERT INTO c VALUES (2, 1)"
    ));
}

#[test]
fn serializable_join_records_a_read_of_a_table_no_row_reaches() {
    // `a` joins nothing in `b`, so no row reaches `c`, but `c` is still read.
    assert!(serializable_pair_refused(
        "SELECT a.id FROM a JOIN b ON FALSE JOIN c ON TRUE",
        "INSERT INTO c VALUES (2, 1)"
    ));
}

#[test]
fn serializable_join_with_an_unrelated_write_commits_both() {
    // The control: T2 writes a table the join does not read, so there is no cycle.
    assert!(!serializable_pair_refused(
        THREE_WAY,
        "INSERT INTO other VALUES (1)"
    ));
}
