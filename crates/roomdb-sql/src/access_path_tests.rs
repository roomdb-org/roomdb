//! Access-path selection through `execute_with`: which path each read takes and how many rows it
//! reads, and a model test that every statement gives the same result with and without key ranges.

use std::ops::Bound;

use proptest::prelude::*;
use roomdb_sim::SimVfs;
use roomdb_storage::BTree;

use super::*;
use crate::eval_error::EvalError;
use crate::exec_error::ExecError;
use crate::execute::execute_with;
use crate::output::Output;
use crate::table_reads::TableReads;

type Log = Vec<(String, AccessPath, usize)>;

fn tree_on(vfs: &SimVfs) -> BTree<SimVfs> {
    BTree::create(vfs, "db", 4096, 64).unwrap()
}

/// Runs `script` in one committed transaction. Every statement must succeed.
fn setup(tree: &mut BTree<SimVfs>, script: &str) {
    let txn = tree.begin().unwrap();
    for statement in crate::parse(script).unwrap() {
        execute_with(tree, txn, &statement, &mut TableReads::new())
            .unwrap_or_else(|e| panic!("setup statement {statement:?}: {e:?}"));
    }
    tree.commit(txn).unwrap();
}

/// `t` has twenty rows, with NULL in `a` for ids 7 and 14 and in `u` for every fourth id. `p` has a
/// two-column primary key.
fn fixture() -> (SimVfs, BTree<SimVfs>) {
    let vfs = SimVfs::new();
    let mut tree = tree_on(&vfs);
    let mut script = String::from(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, r REAL, s TEXT, u INTEGER, \
         ts TIMESTAMP); \
         CREATE INDEX t_a ON t (a); \
         CREATE INDEX t_sr ON t (s, r); \
         CREATE UNIQUE INDEX t_u ON t (u); \
         CREATE INDEX t_ts ON t (ts); \
         CREATE TABLE p (k1 INTEGER, k2 TEXT, v INTEGER, PRIMARY KEY (k1, k2)); \
         INSERT INTO p VALUES (1, 'a', 10), (1, 'b', 11), (1, 'c', 12), (2, 'a', 20), \
         (2, 'b', 21), (3, 'a', 30); ",
    );
    let rows: Vec<String> = (1..=20)
        .map(|id: i64| {
            let a = if id % 7 == 0 {
                "NULL".to_owned()
            } else {
                (id % 5).to_string()
            };
            let u = if id % 4 == 0 {
                "NULL".to_owned()
            } else {
                (id * 10).to_string()
            };
            let s = ["a", "b", "c"][(id % 3) as usize];
            format!(
                "({id}, {a}, {}, '{s}', {u}, TIMESTAMP '2024-01-{id:02}')",
                id as f64 / 2.0
            )
        })
        .collect();
    script.push_str(&format!("INSERT INTO t VALUES {}", rows.join(", ")));
    setup(&mut tree, &script);
    (vfs, tree)
}

/// Runs one statement in a transaction that is rolled back, and returns its result and its reads.
fn traced(tree: &mut BTree<SimVfs>, sql: &str) -> (Result<Output, ExecError>, Log) {
    let statement = crate::parse(sql).unwrap().remove(0);
    let txn = tree.begin().unwrap();
    let mut reads = TableReads::new();
    let result = execute_with(tree, txn, &statement, &mut reads);
    tree.rollback(txn).unwrap();
    (result, reads.log().to_vec())
}

/// The single read of `sql` on the fixture, which must succeed, as its path and the rows it read.
fn single_read(sql: &str) -> (AccessPath, usize) {
    let (_vfs, mut tree) = fixture();
    let (result, mut log) = traced(&mut tree, sql);
    result.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    assert_eq!(log.len(), 1, "{sql}: {log:?}");
    let (_, path, rows) = log.remove(0);
    (path, rows)
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn text(s: &str) -> Value {
    Value::Text(s.to_owned())
}

fn pk(ranges: Vec<KeyRange>) -> AccessPath {
    AccessPath::PrimaryKey { ranges }
}

fn index(name: &str, ranges: Vec<KeyRange>) -> AccessPath {
    AccessPath::Index {
        index: name.to_owned(),
        ranges,
    }
}

fn range(lo: Bound<Vec<Value>>, hi: Bound<Vec<Value>>) -> KeyRange {
    KeyRange { lo, hi }
}

use Bound::{Excluded, Included, Unbounded};

#[test]
fn primary_key_equality_reads_one_row() {
    assert_eq!(
        single_read("SELECT * FROM t WHERE id = 3"),
        (pk(vec![KeyRange::equal(vec![int(3)])]), 1)
    );
    assert_eq!(
        single_read("SELECT * FROM t WHERE 3 = id"),
        (pk(vec![KeyRange::equal(vec![int(3)])]), 1)
    );
}

#[test]
fn a_constant_expression_is_evaluated_once() {
    assert_eq!(
        single_read("SELECT * FROM t WHERE id = 1 + 2"),
        (pk(vec![KeyRange::equal(vec![int(3)])]), 1)
    );
}

#[test]
fn primary_key_bounds_keep_their_inclusion() {
    assert_eq!(
        single_read("SELECT * FROM t WHERE id BETWEEN 3 AND 6"),
        (
            pk(vec![range(Included(vec![int(3)]), Included(vec![int(6)]))]),
            4
        )
    );
    assert_eq!(
        single_read("SELECT * FROM t WHERE id > 3 AND id < 6"),
        (
            pk(vec![range(Excluded(vec![int(3)]), Excluded(vec![int(6)]))]),
            2
        )
    );
    assert_eq!(
        single_read("SELECT * FROM t WHERE 3 < id AND 5 >= id"),
        (
            pk(vec![range(Excluded(vec![int(3)]), Included(vec![int(5)]))]),
            2
        )
    );
    assert_eq!(
        single_read("SELECT * FROM t WHERE id >= 18"),
        (pk(vec![range(Included(vec![int(18)]), Unbounded)]), 3)
    );
    assert_eq!(
        single_read("SELECT * FROM t WHERE id < 3"),
        (
            pk(vec![range(
                Excluded(vec![Value::Null]),
                Excluded(vec![int(3)])
            )]),
            2
        )
    );
}

#[test]
fn the_tightest_bound_of_each_end_is_used() {
    assert_eq!(
        single_read("SELECT * FROM t WHERE id > 2 AND id >= 4 AND id <= 9 AND id < 9"),
        (
            pk(vec![range(Included(vec![int(4)]), Excluded(vec![int(9)]))]),
            5
        )
    );
    assert_eq!(
        single_read("SELECT * FROM t WHERE id >= 4 AND id > 4 AND id <= 6"),
        (
            pk(vec![range(Excluded(vec![int(4)]), Included(vec![int(6)]))]),
            2
        )
    );
}

#[test]
fn in_reads_each_value_once_in_key_order() {
    assert_eq!(
        single_read("SELECT * FROM t WHERE id IN (5, 2, 2, NULL)"),
        (
            pk(vec![
                KeyRange::equal(vec![int(2)]),
                KeyRange::equal(vec![int(5)])
            ]),
            2
        )
    );
}

#[test]
fn a_secondary_index_equality_reads_only_its_rows() {
    // a = 3 for ids 3, 8, 13 and 18.
    assert_eq!(
        single_read("SELECT * FROM t WHERE a = 3"),
        (index("t_a", vec![KeyRange::equal(vec![int(3)])]), 4)
    );
    // An index equality ranks above a primary key range.
    assert_eq!(
        single_read("SELECT * FROM t WHERE id > 5 AND a = 3"),
        (index("t_a", vec![KeyRange::equal(vec![int(3)])]), 4)
    );
}

#[test]
fn is_null_reads_the_null_entries() {
    assert_eq!(
        single_read("SELECT * FROM t WHERE a IS NULL"),
        (index("t_a", vec![KeyRange::equal(vec![Value::Null])]), 2)
    );
    // No primary key value is NULL.
    assert_eq!(
        single_read("SELECT * FROM t WHERE id IS NULL"),
        (pk(vec![KeyRange::equal(vec![Value::Null])]), 0)
    );
}

#[test]
fn an_open_lower_end_skips_null_entries() {
    // a is 0 or 1 for ids 1, 5, 6, 10, 11, 15, 16 and 20. The NULLs of ids 7 and 14 are not read.
    assert_eq!(
        single_read("SELECT * FROM t WHERE a < 2"),
        (
            index(
                "t_a",
                vec![range(Excluded(vec![Value::Null]), Excluded(vec![int(2)]))]
            ),
            8
        )
    );
}

#[test]
fn a_unique_index_equality_ranks_above_other_indexes() {
    assert_eq!(
        single_read("SELECT * FROM t WHERE a = 3 AND u = 30"),
        (index("t_u", vec![KeyRange::equal(vec![int(30)])]), 1)
    );
    // The primary key ranks above it.
    assert_eq!(
        single_read("SELECT * FROM t WHERE u = 30 AND id = 5"),
        (pk(vec![KeyRange::equal(vec![int(5)])]), 1)
    );
}

#[test]
fn an_equality_prefix_then_a_range_on_the_next_column() {
    // s = 'b' for ids 1, 4, 7, 10, 13, 16 and 19, and r > 1.5 drops id 1.
    assert_eq!(
        single_read("SELECT * FROM t WHERE s = 'b' AND r > 1.5"),
        (
            index(
                "t_sr",
                vec![range(
                    Excluded(vec![text("b"), Value::Real(1.5)]),
                    Included(vec![text("b")])
                )]
            ),
            6
        )
    );
    // An INTEGER bound on the REAL column becomes a REAL, and the NULLs of r are skipped.
    assert_eq!(
        single_read("SELECT * FROM t WHERE s = 'c' AND r < 2"),
        (
            index(
                "t_sr",
                vec![range(
                    Excluded(vec![text("c"), Value::Null]),
                    Excluded(vec![text("c"), Value::Real(2.0)])
                )]
            ),
            1
        )
    );
}

/// A TIMESTAMP constant is a CAST of its text. It has one value on every row and evaluates without
/// error, so `can_fail` shows it total, and the gate allows the key range of the index t_ts.
#[test]
fn a_timestamp_range_uses_the_key_range() {
    let day = |text: &str| Value::Timestamp(crate::parse_timestamp(text).unwrap());
    assert_eq!(
        single_read("SELECT * FROM t WHERE ts >= TIMESTAMP '2024-01-15'"),
        (
            index(
                "t_ts",
                vec![range(Included(vec![day("2024-01-15")]), Unbounded)]
            ),
            6
        )
    );
    assert_eq!(
        single_read(
            "SELECT * FROM t WHERE TIMESTAMP '2024-01-05' <= ts AND ts <= CAST('2024-01-08' AS TIMESTAMP)"
        ),
        (
            index(
                "t_ts",
                vec![range(
                    Included(vec![day("2024-01-05")]),
                    Included(vec![day("2024-01-08")])
                )]
            ),
            4
        )
    );
    // The gate covers the whole WHERE, and the index on a is the better path for a = 3.
    assert_eq!(
        single_read("SELECT * FROM t WHERE a = 3 AND ts >= TIMESTAMP '2024-01-15'"),
        (index("t_a", vec![KeyRange::equal(vec![int(3)])]), 4)
    );
}

/// A constant CAST that fails is still fallible, so the statement is a full scan and raises the
/// error a full scan raises. A TIMESTAMP literal that is not a timestamp fails when it is parsed.
#[test]
fn a_failing_timestamp_constant_keeps_its_error_and_its_full_scan() {
    let (_vfs, mut tree) = fixture();
    for (sql, error) in [
        (
            "SELECT * FROM t WHERE ts >= CAST('x' AS TIMESTAMP)",
            "Eval(InvalidCast { message: \"cannot cast \\\"x\\\" to TIMESTAMP\" })",
        ),
        (
            "SELECT * FROM t WHERE a = 3 AND ts >= CAST('x' AS TIMESTAMP)",
            "Eval(InvalidCast { message: \"cannot cast \\\"x\\\" to TIMESTAMP\" })",
        ),
    ] {
        let (result, log) = traced(&mut tree, sql);
        let err = result.expect_err(sql);
        assert_eq!(format!("{err:?}"), error, "{sql}");
        assert_eq!(log.len(), 1, "{sql}: {log:?}");
        assert_eq!(log[0].1, AccessPath::FullScan, "{sql}");
    }
    let parse_error = crate::parse("SELECT * FROM t WHERE ts >= TIMESTAMP 'not a date'")
        .expect_err("a literal that is not a timestamp fails to parse");
    assert_eq!(
        format!("{parse_error:?}"),
        "InvalidLiteral(\"TIMESTAMP \\\"not a date\\\" is not a timestamp in the form YYYY-MM-DD [HH:MM:SS[.ffffff]]\")"
    );
}

/// A CAST of a column does not change: its value differs by row, so it can fail on some row, and
/// the range is refused.
#[test]
fn a_cast_of_a_column_to_timestamp_is_still_a_full_scan() {
    let (_vfs, mut tree) = fixture();
    for sql in [
        "SELECT * FROM t WHERE ts >= CAST(s AS TIMESTAMP)",
        "SELECT * FROM t WHERE id = 3 AND ts >= CAST(s AS TIMESTAMP)",
        "SELECT * FROM t WHERE ts >= TIMESTAMP '2024-01-15' AND CAST(ts AS TEXT) >= '2024-01-15'",
    ] {
        let (_result, log) = traced(&mut tree, sql);
        assert_eq!(log.len(), 1, "{sql}: {log:?}");
        assert_eq!(log[0].1, AccessPath::FullScan, "{sql}");
        assert_eq!(log[0].2, 20, "{sql}");
    }
}

#[test]
fn a_real_constant_for_an_integer_column_is_a_full_scan() {
    for sql in [
        "SELECT * FROM t WHERE id = 3.0",
        "SELECT * FROM t WHERE id < 2.5",
        "SELECT * FROM t WHERE a IN (1.0, 2)",
    ] {
        assert_eq!(single_read(sql), (AccessPath::FullScan, 20), "{sql}");
    }
}

#[test]
fn forms_that_give_no_range_are_full_scans() {
    for sql in [
        "SELECT * FROM t",
        "SELECT * FROM t WHERE id = NULL",
        "SELECT * FROM t WHERE id IN (NULL)",
        "SELECT * FROM t WHERE id <> 3",
        "SELECT * FROM t WHERE NOT id = 3",
        "SELECT * FROM t WHERE id = 3 OR id = 4",
        "SELECT * FROM t WHERE id NOT IN (1)",
        "SELECT * FROM t WHERE a IS NOT NULL",
        "SELECT * FROM t WHERE id = a",
        "SELECT * FROM t WHERE r = 1.0",
        "SELECT * FROM p WHERE k2 = 'a'",
    ] {
        let (_vfs, mut tree) = fixture();
        let (result, log) = traced(&mut tree, sql);
        result.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(log.len(), 1, "{sql}");
        assert_eq!(log[0].1, AccessPath::FullScan, "{sql}");
    }
}

#[test]
fn a_constant_that_fails_is_left_to_the_filter() {
    let (_vfs, mut tree) = fixture();
    let (result, log) = traced(&mut tree, "SELECT * FROM t WHERE id = 1 / 0");
    assert!(matches!(result, Err(ExecError::Eval(_))), "{result:?}");
    assert_eq!(log[0].1, AccessPath::FullScan);
}

#[test]
fn a_composite_primary_key_takes_a_prefix() {
    assert_eq!(
        single_read("SELECT * FROM p WHERE k1 = 1"),
        (pk(vec![KeyRange::equal(vec![int(1)])]), 3)
    );
    assert_eq!(
        single_read("SELECT * FROM p WHERE k2 = 'b' AND k1 = 1"),
        (pk(vec![KeyRange::equal(vec![int(1), text("b")])]), 1)
    );
    assert_eq!(
        single_read("SELECT * FROM p WHERE k1 IN (2, 1) AND k2 > 'a'"),
        (
            pk(vec![
                range(Excluded(vec![int(1), text("a")]), Included(vec![int(1)])),
                range(Excluded(vec![int(2), text("a")]), Included(vec![int(2)])),
            ]),
            3
        )
    );
}

#[test]
fn update_and_delete_use_the_path_of_their_where() {
    let (_vfs, mut tree) = fixture();
    let (result, log) = traced(&mut tree, "UPDATE t SET s = 'z' WHERE id = 4");
    assert_eq!(result.unwrap(), Output::Affected(1));
    assert_eq!(
        log,
        vec![("t".to_owned(), pk(vec![KeyRange::equal(vec![int(4)])]), 1)]
    );
    let (result, log) = traced(&mut tree, "DELETE FROM t WHERE a = 3");
    assert_eq!(result.unwrap(), Output::Affected(4));
    assert_eq!(
        log,
        vec![(
            "t".to_owned(),
            index("t_a", vec![KeyRange::equal(vec![int(3)])]),
            4
        )]
    );
}

#[test]
fn an_index_read_sees_the_transactions_own_writes() {
    let (_vfs, mut tree) = fixture();
    let txn = tree.begin().unwrap();
    let run = |tree: &mut BTree<SimVfs>, sql: &str| {
        let statement = crate::parse(sql).unwrap().remove(0);
        let mut reads = TableReads::new();
        let output = execute_with(tree, txn, &statement, &mut reads).unwrap();
        (output, reads.log().to_vec())
    };
    run(
        &mut tree,
        "INSERT INTO t VALUES (21, 3, 0.5, 'a', 210, NULL)",
    );
    run(&mut tree, "UPDATE t SET a = 4 WHERE id = 3");
    run(&mut tree, "DELETE FROM t WHERE id = 8");
    let (output, log) = run(&mut tree, "SELECT id FROM t WHERE a = 3");
    assert_eq!(log[0].1, index("t_a", vec![KeyRange::equal(vec![int(3)])]));
    let Output::Rows(set) = output else {
        panic!("{output:?}")
    };
    assert_eq!(set.rows, vec![vec![int(13)], vec![int(18)], vec![int(21)]]);
    tree.rollback(txn).unwrap();
}

#[test]
fn join_reads_narrow_the_base_and_inner_joined_tables() {
    let (_vfs, mut tree) = fixture();
    let (result, log) = traced(
        &mut tree,
        "SELECT t.id, p.k2 FROM t JOIN p ON p.k1 = t.a WHERE t.id = 3 AND p.k1 = 3",
    );
    result.unwrap();
    assert_eq!(
        log,
        vec![
            ("t".to_owned(), pk(vec![KeyRange::equal(vec![int(3)])]), 1),
            ("p".to_owned(), pk(vec![KeyRange::equal(vec![int(3)])]), 1),
        ]
    );
    // A constant ON condition of an inner join narrows its table.
    let (result, log) = traced(&mut tree, "SELECT t.id FROM t JOIN p ON p.k1 = 2");
    result.unwrap();
    assert_eq!(log[0].1, AccessPath::FullScan);
    assert_eq!(log[1].1, pk(vec![KeyRange::equal(vec![int(2)])]));
}

#[test]
fn a_left_joined_table_is_narrowed_only_by_its_own_on() {
    let (_vfs, mut tree) = fixture();
    let (result, log) = traced(
        &mut tree,
        "SELECT t.id, p.v FROM t LEFT JOIN p ON p.k1 = t.a AND p.k1 = 1 \
         WHERE t.id < 4 AND p.k1 IS NULL",
    );
    let Output::Rows(set) = result.unwrap() else {
        panic!()
    };
    // Ids 2 and 3 have a = 2 and a = 3, so they match no p row with k1 = 1 and are padded.
    assert_eq!(
        set.rows,
        vec![vec![int(2), Value::Null], vec![int(3), Value::Null]]
    );
    assert_eq!(
        log[0].1,
        pk(vec![range(
            Excluded(vec![Value::Null]),
            Excluded(vec![int(4)])
        )])
    );
    // The ON conjunct p.k1 = 1 narrows p to its three rows. The WHERE conjunct p.k1 IS NULL does
    // not narrow it, since WHERE sees the NULL padding of a LEFT JOIN.
    assert_eq!(
        log[1],
        ("p".to_owned(), pk(vec![KeyRange::equal(vec![int(1)])]), 3)
    );
}

/// A fallible WHERE conjunct stops the read from narrowing, so the row where `100 / (id - 5)`
/// divides by zero is read and its error raised, though the key equality alone reads only id 3.
#[test]
fn a_fallible_where_conjunct_reads_every_row_and_raises_its_error() {
    let (_vfs, mut tree) = fixture();
    let (result, log) = traced(
        &mut tree,
        "SELECT * FROM t WHERE id = 3 AND 100 / (id - 5) > 0",
    );
    assert!(
        matches!(result, Err(ExecError::Eval(EvalError::DivisionByZero))),
        "{result:?}"
    );
    assert_eq!(log, vec![("t".to_owned(), AccessPath::FullScan, 20)]);
    // The same key equality, without the fallible conjunct, still narrows the read.
    let (result, log) = traced(&mut tree, "SELECT * FROM t WHERE id = 3 AND a > 0");
    result.unwrap();
    assert_eq!(log[0].1, pk(vec![KeyRange::equal(vec![int(3)])]));
}

/// A fallible ON conjunct of an INNER join stops the base table from narrowing by the WHERE, since
/// the ON is evaluated on every pair of rows. Narrowing t to id 3 would hide the division by zero
/// on the pairs of t row 5.
#[test]
fn a_fallible_on_conjunct_gives_full_scans_of_every_table() {
    let (_vfs, mut tree) = fixture();
    let (result, log) = traced(
        &mut tree,
        "SELECT t.id FROM t JOIN p ON p.k1 = t.a AND 100 / (t.id - 5) > 0 WHERE t.id = 3",
    );
    assert!(
        matches!(result, Err(ExecError::Eval(EvalError::DivisionByZero))),
        "{result:?}"
    );
    assert_eq!(
        log,
        vec![
            ("t".to_owned(), AccessPath::FullScan, 20),
            ("p".to_owned(), AccessPath::FullScan, 6),
        ]
    );
}

/// A fallible ON conjunct also stops the joined table from narrowing by its own ON. The row of p
/// with v = 20 has k1 = 2, outside the range k1 = 1 that the ON would read.
#[test]
fn a_fallible_on_conjunct_stops_narrowing_the_joined_table() {
    let (_vfs, mut tree) = fixture();
    let (result, log) = traced(
        &mut tree,
        "SELECT p.v FROM t JOIN p ON p.k1 = 1 AND 100 / (p.v - 20) > 0",
    );
    assert!(
        matches!(result, Err(ExecError::Eval(EvalError::DivisionByZero))),
        "{result:?}"
    );
    assert_eq!(log[1].1, AccessPath::FullScan);
    // Without the fallible conjunct, the same ON narrows p to its three rows with k1 = 1.
    let (result, log) = traced(
        &mut tree,
        "SELECT p.v FROM t JOIN p ON p.k1 = 1 AND p.v > 0",
    );
    result.unwrap();
    assert_eq!(
        log[1],
        ("p".to_owned(), pk(vec![KeyRange::equal(vec![int(1)])]), 3)
    );
}

/// UPDATE and DELETE read their rows along the same gate, so a fallible WHERE reads every row and
/// raises the error before the statement writes anything.
#[test]
fn a_fallible_where_conjunct_stops_updates_and_deletes_narrowing() {
    let (_vfs, mut tree) = fixture();
    for sql in [
        "UPDATE t SET s = 'z' WHERE id = 3 AND 100 / (id - 5) > 0",
        "DELETE FROM t WHERE id = 3 AND 100 / (id - 5) > 0",
    ] {
        let (result, log) = traced(&mut tree, sql);
        assert!(
            matches!(result, Err(ExecError::Eval(EvalError::DivisionByZero))),
            "{sql}: {result:?}"
        );
        assert_eq!(
            log,
            vec![("t".to_owned(), AccessPath::FullScan, 20)],
            "{sql}"
        );
    }
}

// The model: every statement runs on two copies of one database, once with access paths and once
// with full scans, and the outputs must be equal, errors included.

const MODEL_SCHEMA: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, r REAL, s TEXT, \
     u INTEGER, f BOOLEAN, ts TIMESTAMP); \
     CREATE INDEX t_a ON t (a); \
     CREATE INDEX t_sr ON t (s, r); \
     CREATE INDEX t_ra ON t (r, a); \
     CREATE UNIQUE INDEX t_u ON t (u); \
     CREATE INDEX t_f ON t (f); \
     CREATE INDEX t_ts ON t (ts); \
     CREATE TABLE p (k1 INTEGER, k2 TEXT, v INTEGER, PRIMARY KEY (k1, k2)); \
     CREATE INDEX p_v ON p (v)";

/// INTEGER values, with the values around 2^53 where `i64 as f64` rounds.
const INTS: &[&str] = &[
    "-2",
    "-1",
    "0",
    "1",
    "2",
    "3",
    "9007199254740992",
    "9007199254740993",
    "-9007199254740993",
];
const REALS: &[&str] = &[
    "-1.5",
    "0.0",
    "-0.0",
    "0.5",
    "1.0",
    "2.0",
    "2.5",
    "9007199254740992.0",
];
const TEXTS: &[&str] = &["''", "'a'", "'ab'", "'b'"];

fn nullable(values: &'static [&'static str]) -> impl Strategy<Value = String> {
    prop_oneof![
        1 => Just("NULL".to_owned()),
        4 => prop::sample::select(values).prop_map(str::to_owned),
    ]
}

fn numeric_constant() -> BoxedStrategy<String> {
    prop_oneof![
        4 => prop::sample::select(INTS).prop_map(str::to_owned),
        3 => prop::sample::select(REALS).prop_map(str::to_owned),
        1 => Just("NULL".to_owned()),
        1 => Just("(1 + 1)".to_owned()),
    ]
    .boxed()
}

fn text_constant() -> BoxedStrategy<String> {
    prop_oneof![
        5 => prop::sample::select(TEXTS).prop_map(str::to_owned),
        1 => Just("NULL".to_owned()),
    ]
    .boxed()
}

fn bool_constant() -> BoxedStrategy<String> {
    prop::sample::select(&["TRUE", "FALSE", "NULL"][..])
        .prop_map(str::to_owned)
        .boxed()
}

/// One atom on a column with constants of the column's kind.
fn atom(column: String, constant: BoxedStrategy<String>) -> BoxedStrategy<String> {
    let op = prop::sample::select(&["=", "<", "<=", ">", ">=", "<>"][..]);
    let c = column.clone();
    let forward = (op.clone(), constant.clone()).prop_map(move |(op, k)| format!("{c} {op} {k}"));
    let c = column.clone();
    let backward = (op, constant.clone()).prop_map(move |(op, k)| format!("{k} {op} {c}"));
    let c = column.clone();
    let between = (constant.clone(), constant.clone())
        .prop_map(move |(lo, hi)| format!("{c} BETWEEN {lo} AND {hi}"));
    let c = column.clone();
    let in_list = (
        prop::collection::vec(constant, 1..4),
        prop::bool::weighted(0.2),
    )
        .prop_map(move |(items, negated)| {
            let not = if negated { "NOT " } else { "" };
            format!("{c} {not}IN ({})", items.join(", "))
        });
    let c = column;
    let is_null = prop::bool::ANY
        .prop_map(move |negated| format!("{c} IS {}NULL", if negated { "NOT " } else { "" }));
    prop_oneof![4 => forward, 2 => backward, 2 => between, 2 => in_list, 1 => is_null].boxed()
}

/// TIMESTAMP constants: literals, CASTs of text that evaluate, and NULL. Each is a day or an hour
/// after the epoch, so they fall inside the range of the model's rows.
fn timestamp_constant() -> BoxedStrategy<String> {
    prop_oneof![
        5 => prop::sample::select(&[
            "TIMESTAMP '1970-01-05'",
            "TIMESTAMP '1969-12-31 12:00:00'",
            "TIMESTAMP '1970-01-10 01:00:00.000001'",
            "CAST('1970-01-03' AS TIMESTAMP)",
            "TIMESTAMP '1970-01-01 02:00:00'",
            "CAST('1970-01-08 00:00:00.5' AS TIMESTAMP)",
        ][..])
        .prop_map(str::to_owned),
        1 => Just("NULL".to_owned()),
    ]
    .boxed()
}

/// A TIMESTAMP that can fail on some row, or a constant CAST that fails: a cast of text that is
/// not a timestamp, or a cast of a column.
fn timestamp_failing_atom() -> BoxedStrategy<String> {
    prop_oneof![
        2 => Just("t.ts >= CAST('x' AS TIMESTAMP)".to_owned()),
        1 => Just("CAST('x' AS TIMESTAMP) <= t.ts".to_owned()),
        2 => Just("t.ts = CAST(t.s AS TIMESTAMP)".to_owned()),
        1 => Just("CAST(t.s AS TIMESTAMP) < TIMESTAMP '1970-01-03'".to_owned()),
    ]
    .boxed()
}

fn atom_on(table: &'static str) -> BoxedStrategy<String> {
    let simple = if table == "t" {
        prop_oneof![
            3 => atom("t.id".to_owned(), numeric_constant()),
            3 => atom("t.a".to_owned(), numeric_constant()),
            3 => atom("t.r".to_owned(), numeric_constant()),
            2 => atom("t.u".to_owned(), numeric_constant()),
            3 => atom("t.s".to_owned(), text_constant()),
            1 => atom("t.f".to_owned(), bool_constant()),
            2 => atom("t.ts".to_owned(), timestamp_constant()),
        ]
        .boxed()
    } else {
        prop_oneof![
            3 => atom("p.k1".to_owned(), numeric_constant()),
            2 => atom("p.k2".to_owned(), text_constant()),
            2 => atom("p.v".to_owned(), numeric_constant()),
        ]
        .boxed()
    };
    let simple_for_or = simple.clone();
    prop_oneof![
        6 => simple,
        1 => (simple_for_or.clone(), simple_for_or)
            .prop_map(|(a, b)| format!("({a} OR {b})")),
    ]
    .boxed()
}

fn predicate(table: &'static str) -> impl Strategy<Value = String> {
    prop::collection::vec(atom_on(table), 1..4).prop_map(|atoms| atoms.join(" AND "))
}

fn statement() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => predicate("t").prop_map(|w| format!("SELECT * FROM t WHERE {w}")),
        2 => predicate("p").prop_map(|w| format!("SELECT * FROM p WHERE {w}")),
        2 => (predicate("t"), predicate("p")).prop_map(|(wt, wp)| format!(
            "SELECT t.id, p.k1, p.k2 FROM t JOIN p ON p.k1 = t.a WHERE {wt} AND {wp}"
        )),
        2 => (predicate("t"), predicate("p")).prop_map(|(wt, wp)| format!(
            "SELECT t.id, p.k1, p.k2 FROM t LEFT JOIN p ON p.k1 = t.a AND {wp} WHERE {wt}"
        )),
        1 => (predicate("t"), predicate("p")).prop_map(|(wt, wp)| format!(
            "SELECT t.id, p.k2 FROM t LEFT JOIN p ON p.k1 = t.a WHERE {wt} AND ({wp} OR p.k1 IS NULL)"
        )),
        2 => (predicate("t"), predicate("p")).prop_map(|(wt, wp)| format!(
            "SELECT t.id, p.k1, p.k2 FROM t LEFT JOIN p ON p.k1 = t.a WHERE {wt} AND {wp}"
        )),
        // An anti-join: the WHERE on the joined table holds only for NULL padding.
        2 => (predicate("t"), prop::sample::select(&["p.k1", "p.v"][..])).prop_map(|(wt, c)| {
            format!("SELECT t.id, p.v FROM t LEFT JOIN p ON p.k1 = t.a WHERE {c} IS NULL AND {wt}")
        }),
        1 => (predicate("p"), predicate("t")).prop_map(|(wp, on)| format!(
            "SELECT t.id, p.k2 FROM p JOIN t ON {on} WHERE {wp}"
        )),
        2 => predicate("t").prop_map(|w| format!("UPDATE t SET a = a + 1, s = 'ab' WHERE {w}")),
        1 => predicate("t").prop_map(|w| format!("UPDATE t SET r = 2.5 WHERE {w}")),
        2 => predicate("t").prop_map(|w| format!("DELETE FROM t WHERE {w}")),
        1 => predicate("p").prop_map(|w| format!("DELETE FROM p WHERE {w}")),
    ]
}

/// The literals of one row of `t`: a, r, s, whether u is set, and f.
type ModelRow = (String, String, String, bool, String);

fn model_row() -> impl Strategy<Value = ModelRow> {
    (
        nullable(INTS),
        prop_oneof![
            nullable(REALS),
            prop::sample::select(INTS).prop_map(str::to_owned)
        ],
        nullable(TEXTS),
        prop::bool::ANY,
        bool_constant(),
    )
}

fn model_setup(
    t: &std::collections::BTreeMap<i64, ModelRow>,
    p: &std::collections::BTreeMap<(i64, usize), String>,
) -> String {
    let mut script = MODEL_SCHEMA.to_owned();
    if !t.is_empty() {
        let rows: Vec<String> = t
            .iter()
            .map(|(id, (a, r, s, has_u, f))| {
                let u = if *has_u {
                    (id * 2).to_string()
                } else {
                    "NULL".to_owned()
                };
                format!("({id}, {a}, {r}, {s}, {u}, {f}, {})", model_timestamp(*id))
            })
            .collect();
        script.push_str(&format!("; INSERT INTO t VALUES {}", rows.join(", ")));
    }
    if !p.is_empty() {
        let rows: Vec<String> = p
            .iter()
            .map(|((k1, k2), v)| format!("({k1}, {}, {v})", TEXTS[*k2]))
            .collect();
        script.push_str(&format!("; INSERT INTO p VALUES {}", rows.join(", ")));
    }
    script
}

/// The TIMESTAMP of row `id` of `t`: a day and up to two hours after the epoch, and NULL for every
/// sixth id.
fn model_timestamp(id: i64) -> String {
    if id.rem_euclid(6) == 5 {
        return "NULL".to_owned();
    }
    let micros = id * 86_400_000_000 + id.rem_euclid(3) * 3_600_000_000;
    format!("TIMESTAMP '{}'", crate::format_timestamp(micros))
}

/// Runs `statements` on a database built from `t` and `p`, once with access paths and once with full
/// scans, and checks that every outcome is the same, errors included.
fn paths_match_scans(
    t: &std::collections::BTreeMap<i64, ModelRow>,
    p: &std::collections::BTreeMap<(i64, usize), String>,
    statements: &[String],
) -> Result<(), TestCaseError> {
    let setup_script = model_setup(t, p);
    let vfs_indexed = SimVfs::new();
    let vfs_scanned = SimVfs::new();
    let mut indexed = tree_on(&vfs_indexed);
    let mut scanned = tree_on(&vfs_scanned);
    setup(&mut indexed, &setup_script);
    setup(&mut scanned, &setup_script);
    let checks = ["SELECT * FROM t".to_owned(), "SELECT * FROM p".to_owned()];
    let txn_indexed = indexed.begin().unwrap();
    let txn_scanned = scanned.begin().unwrap();
    for sql in statements.iter().chain(&checks) {
        let parsed = crate::parse(sql).unwrap().remove(0);
        let with_paths = execute_with(&mut indexed, txn_indexed, &parsed, &mut TableReads::new());
        let with_scans = execute_with(
            &mut scanned,
            txn_scanned,
            &parsed,
            &mut TableReads::full_scans(),
        );
        prop_assert_eq!(
            format!("{with_paths:?}"),
            format!("{with_scans:?}"),
            "statement: {}",
            sql
        );
    }
    indexed.rollback(txn_indexed).unwrap();
    scanned.rollback(txn_scanned).unwrap();
    Ok(())
}

/// A predicate that can fail on some rows of `table`, where a sargable conjunct could otherwise
/// narrow the read past those rows. Each fails on a few values of the rows of the model.
fn fallible_atom(table: &'static str) -> BoxedStrategy<String> {
    if table == "t" {
        prop_oneof![
            3 => prop::sample::select(&["-1", "0", "1", "2", "3"][..])
                .prop_map(|k| format!("100 / (t.a - {k}) > 0")),
            1 => Just("t.id + 9223372036854775807 > 0".to_owned()),
            1 => Just("CAST(t.s AS INTEGER) = 1".to_owned()),
            2 => prop::sample::select(&["0", "2", "3"][..])
                .prop_map(|m| format!("t.u % {m} = 0")),
        ]
        .boxed()
    } else {
        prop_oneof![
            3 => prop::sample::select(&["-1", "0", "1", "2", "3"][..])
                .prop_map(|k| format!("100 / (p.v - {k}) > 0")),
            1 => Just("p.k1 + 9223372036854775807 > 0".to_owned()),
            1 => Just("CAST(p.k2 AS INTEGER) = 1".to_owned()),
        ]
        .boxed()
    }
}

/// A predicate of atoms on `table` with one fallible atom added, before or after the others.
fn fallible_predicate(table: &'static str) -> impl Strategy<Value = String> {
    (predicate(table), fallible_atom(table), prop::bool::ANY).prop_map(|(p, f, first)| {
        if first {
            format!("{f} AND {p}")
        } else {
            format!("{p} AND {f}")
        }
    })
}

fn fallible_statement() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => fallible_predicate("t").prop_map(|w| format!("SELECT * FROM t WHERE {w}")),
        2 => fallible_predicate("p").prop_map(|w| format!("SELECT * FROM p WHERE {w}")),
        // A fallible WHERE on the base table, over a sargable ON on the joined table.
        2 => (predicate("p"), fallible_predicate("t")).prop_map(|(on, wt)| format!(
            "SELECT t.id, p.k2 FROM t JOIN p ON p.k1 = t.a AND {on} WHERE {wt}"
        )),
        // A fallible ON on the joined table, over a sargable WHERE on the base table.
        2 => (predicate("t"), fallible_predicate("p")).prop_map(|(wt, on)| format!(
            "SELECT t.id, p.k2 FROM t JOIN p ON p.k1 = t.a AND {on} WHERE {wt}"
        )),
        2 => (predicate("t"), fallible_predicate("p")).prop_map(|(wt, on)| format!(
            "SELECT t.id, p.k2 FROM t LEFT JOIN p ON p.k1 = t.a AND {on} WHERE {wt}"
        )),
        1 => fallible_predicate("p").prop_map(|on| format!(
            "SELECT t.id, p.k1 FROM p JOIN t ON t.a = p.k1 AND {on}"
        )),
        2 => fallible_predicate("t").prop_map(|w| format!("UPDATE t SET a = a + 1 WHERE {w}")),
        2 => fallible_predicate("t").prop_map(|w| format!("DELETE FROM t WHERE {w}")),
        1 => fallible_predicate("p").prop_map(|w| format!("DELETE FROM p WHERE {w}")),
    ]
}

/// A predicate on `t` with a TIMESTAMP atom, and sometimes a failing atom as well.
fn timestamp_predicate() -> impl Strategy<Value = String> {
    (
        predicate("t"),
        atom("t.ts".to_owned(), timestamp_constant()),
        prop::option::weighted(0.3, timestamp_failing_atom()),
    )
        .prop_map(|(p, ts, failing)| match failing {
            Some(f) => format!("{p} AND {f} AND {ts}"),
            None => format!("{p} AND {ts}"),
        })
}

fn timestamp_statement() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => timestamp_predicate().prop_map(|w| format!("SELECT * FROM t WHERE {w}")),
        1 => (timestamp_predicate(), predicate("p")).prop_map(|(wt, on)| format!(
            "SELECT t.id, p.k2 FROM t JOIN p ON p.k1 = t.a AND {on} WHERE {wt}"
        )),
        2 => timestamp_predicate().prop_map(|w| format!("UPDATE t SET a = a + 1 WHERE {w}")),
        2 => timestamp_predicate().prop_map(|w| format!("DELETE FROM t WHERE {w}")),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn timestamp_ranges_give_the_results_and_errors_of_full_scans(
        t in prop::collection::btree_map(-3i64..20, model_row(), 0..20),
        p in prop::collection::btree_map((-2i64..4, 0usize..4), nullable(INTS), 0..12),
        statements in prop::collection::vec(timestamp_statement(), 1..8),
    ) {
        paths_match_scans(&t, &p, &statements)?;
    }

    #[test]
    fn access_paths_give_the_results_of_full_scans(
        t in prop::collection::btree_map(-3i64..20, model_row(), 0..20),
        p in prop::collection::btree_map((-2i64..4, 0usize..4), nullable(INTS), 0..12),
        statements in prop::collection::vec(statement(), 1..8),
    ) {
        paths_match_scans(&t, &p, &statements)?;
    }

    #[test]
    fn fallible_predicates_give_the_results_and_errors_of_full_scans(
        t in prop::collection::btree_map(-3i64..20, model_row(), 0..20),
        p in prop::collection::btree_map((-2i64..4, 0usize..4), nullable(INTS), 0..12),
        statements in prop::collection::vec(fallible_statement(), 1..8),
    ) {
        paths_match_scans(&t, &p, &statements)?;
    }
}
