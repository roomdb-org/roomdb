//! Statement atomicity and statement-end constraint checks, through the public API. Each test runs
//! statements one at a time, so it can keep a transaction open across a failed statement and check
//! what the failure left behind. A failed statement must leave every row and index entry as it was,
//! and the transaction must stay usable. The table-driven cases in `executor.rs` cover the rows
//! that a script shows; these tests cover the states and the transaction around a failure.

use std::ops::Bound;

use roomdb_common::Error as StorageError;
use roomdb_sim::SimVfs;
use roomdb_sql::{ExecError, Output, Value, execute, index_scan, parse};
use roomdb_storage::{BTree, Isolation, TxnId};

const T: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, v TEXT)";

fn int(value: i64) -> Value {
    Value::Integer(value)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn tree() -> (SimVfs, BTree<SimVfs>) {
    let vfs = SimVfs::new();
    let tree = BTree::create(&vfs, "db", 4096, 16).unwrap();
    (vfs, tree)
}

/// Runs one statement of `sql` in `txn`.
fn exec(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Result<Output, ExecError> {
    let statement = parse(sql).unwrap().remove(0);
    execute(tree, txn, &statement)
}

/// The rows that a SELECT of `sql` returns in `txn`.
fn select(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Vec<Vec<Value>> {
    match exec(tree, txn, sql).unwrap() {
        Output::Rows(set) => set.rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

/// Every row of `table` in the order of its index `index`, read through the index.
fn index_rows(tree: &mut BTree<SimVfs>, txn: TxnId, table: &str, index: &str) -> Vec<Vec<Value>> {
    index_scan(tree, txn, table, index, Bound::Unbounded, Bound::Unbounded).unwrap()
}

/// Table `t` with rows (1, 1, 'a'), (2, 2, 'b') and (3, 3, 'c'), a UNIQUE index `uv` on v and an
/// index `ik` on k, all committed.
fn indexed_tree() -> (SimVfs, BTree<SimVfs>) {
    let (vfs, mut tree) = tree();
    let txn = tree.begin().unwrap();
    for sql in [
        T,
        "CREATE UNIQUE INDEX uv ON t (v)",
        "CREATE INDEX ik ON t (k)",
        "INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b'), (3, 3, 'c')",
    ] {
        exec(&mut tree, txn, sql).unwrap();
    }
    tree.commit(txn).unwrap();
    (vfs, tree)
}

/// Table `u` with a UNIQUE index `uk` on k, and rows (1, 1) and (2, 2), committed.
fn unique_column_tree() -> (SimVfs, BTree<SimVfs>) {
    let (vfs, mut tree) = tree();
    let txn = tree.begin().unwrap();
    for sql in [
        "CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER)",
        "CREATE UNIQUE INDEX uk ON u (k)",
        "INSERT INTO u VALUES (1, 1), (2, 2)",
    ] {
        exec(&mut tree, txn, sql).unwrap();
    }
    tree.commit(txn).unwrap();
    (vfs, tree)
}

#[test]
fn shift_up_on_a_primary_key_moves_rows_and_index_entries() {
    let (_vfs, mut tree) = indexed_tree();
    let txn = tree.begin().unwrap();
    assert!(matches!(
        exec(&mut tree, txn, "UPDATE t SET id = id + 1"),
        Ok(Output::Affected(3))
    ));
    let rows = vec![
        vec![int(2), int(1), text("a")],
        vec![int(3), int(2), text("b")],
        vec![int(4), int(3), text("c")],
    ];
    assert_eq!(select(&mut tree, txn, "SELECT id, k, v FROM t"), rows);
    assert_eq!(index_rows(&mut tree, txn, "t", "ik"), rows);
    assert_eq!(index_rows(&mut tree, txn, "t", "uv"), rows);
    tree.commit(txn).unwrap();
}

#[test]
fn shift_down_on_a_primary_key_moves_rows_and_index_entries() {
    let (_vfs, mut tree) = indexed_tree();
    let txn = tree.begin().unwrap();
    assert!(matches!(
        exec(&mut tree, txn, "UPDATE t SET id = id - 1"),
        Ok(Output::Affected(3))
    ));
    let rows = vec![
        vec![int(0), int(1), text("a")],
        vec![int(1), int(2), text("b")],
        vec![int(2), int(3), text("c")],
    ];
    assert_eq!(select(&mut tree, txn, "SELECT id, k, v FROM t"), rows);
    assert_eq!(index_rows(&mut tree, txn, "t", "ik"), rows);
    assert_eq!(index_rows(&mut tree, txn, "t", "uv"), rows);
    tree.commit(txn).unwrap();
}

#[test]
fn shift_up_on_a_unique_column_moves_its_index_entries() {
    let (_vfs, mut tree) = unique_column_tree();
    let txn = tree.begin().unwrap();
    assert!(matches!(
        exec(&mut tree, txn, "UPDATE u SET k = k + 1"),
        Ok(Output::Affected(2))
    ));
    let rows = vec![vec![int(1), int(2)], vec![int(2), int(3)]];
    assert_eq!(index_rows(&mut tree, txn, "u", "uk"), rows);
    tree.commit(txn).unwrap();
}

#[test]
fn shift_down_on_a_unique_column_moves_its_index_entries() {
    let (_vfs, mut tree) = unique_column_tree();
    let txn = tree.begin().unwrap();
    assert!(matches!(
        exec(&mut tree, txn, "UPDATE u SET k = k - 1"),
        Ok(Output::Affected(2))
    ));
    let rows = vec![vec![int(1), int(0)], vec![int(2), int(1)]];
    assert_eq!(index_rows(&mut tree, txn, "u", "uk"), rows);
    tree.commit(txn).unwrap();
}

#[test]
fn two_rows_set_to_one_key_are_refused_and_nothing_is_written() {
    let (_vfs, mut tree) = indexed_tree();
    let txn = tree.begin().unwrap();
    let before = tree.entries().unwrap();
    let primary = exec(&mut tree, txn, "UPDATE t SET id = 9 WHERE id < 3").unwrap_err();
    assert!(primary.to_string().contains("already exists"), "{primary}");
    let unique = exec(&mut tree, txn, "UPDATE t SET v = 'z' WHERE id < 3").unwrap_err();
    assert!(unique.to_string().contains("unique index"), "{unique}");
    assert_eq!(tree.entries().unwrap(), before);
    tree.commit(txn).unwrap();
}

#[test]
fn a_row_set_to_a_key_another_row_keeps_is_refused_and_nothing_is_written() {
    let (_vfs, mut tree) = indexed_tree();
    let txn = tree.begin().unwrap();
    let before = tree.entries().unwrap();
    // Row 3 is not matched, so it keeps its key and its value.
    let primary = exec(&mut tree, txn, "UPDATE t SET id = 3 WHERE id = 1").unwrap_err();
    assert!(primary.to_string().contains("already exists"), "{primary}");
    let unique = exec(&mut tree, txn, "UPDATE t SET v = 'c' WHERE id = 1").unwrap_err();
    assert!(unique.to_string().contains("unique index"), "{unique}");
    assert_eq!(tree.entries().unwrap(), before);
    tree.commit(txn).unwrap();
}

#[test]
fn an_update_that_fails_partway_leaves_every_row_and_index_entry_as_before() {
    let (_vfs, mut tree) = indexed_tree();
    let txn = tree.begin().unwrap();
    let rows = select(&mut tree, txn, "SELECT id, k, v FROM t");
    let by_k = index_rows(&mut tree, txn, "t", "ik");
    let by_v = index_rows(&mut tree, txn, "t", "uv");
    let before = tree.entries().unwrap();

    // Rows 1 and 2 are matched and deleted, then row 1 is written and row 2 duplicates it.
    let err = exec(&mut tree, txn, "UPDATE t SET v = 'same' WHERE id < 3").unwrap_err();
    assert!(err.to_string().contains("unique index"), "{err}");

    assert_eq!(select(&mut tree, txn, "SELECT id, k, v FROM t"), rows);
    assert_eq!(index_rows(&mut tree, txn, "t", "ik"), by_k);
    assert_eq!(index_rows(&mut tree, txn, "t", "uv"), by_v);
    assert_eq!(tree.entries().unwrap(), before);
    tree.commit(txn).unwrap();
}

#[test]
fn an_insert_that_fails_partway_leaves_no_row_or_index_entry() {
    let (_vfs, mut tree) = indexed_tree();
    let txn = tree.begin().unwrap();
    let before = tree.entries().unwrap();
    // The first two rows are written before the third duplicates a row that exists.
    let err = exec(
        &mut tree,
        txn,
        "INSERT INTO t VALUES (4, 4, 'd'), (5, 5, 'e'), (1, 6, 'f')",
    )
    .unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(tree.entries().unwrap(), before);
    // The same for a unique value that duplicates a row written earlier in the statement.
    let err = exec(
        &mut tree,
        txn,
        "INSERT INTO t VALUES (4, 4, 'd'), (5, 5, 'a')",
    )
    .unwrap_err();
    assert!(err.to_string().contains("unique index"), "{err}");
    assert_eq!(tree.entries().unwrap(), before);
    tree.commit(txn).unwrap();
}

#[test]
fn a_ddl_that_fails_partway_leaves_no_index_entry_and_no_catalog_row() {
    let (_vfs, mut tree) = tree();
    let txn = tree.begin().unwrap();
    exec(&mut tree, txn, T).unwrap();
    exec(
        &mut tree,
        txn,
        "INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'a'), (3, 3, 'c')",
    )
    .unwrap();
    let before = tree.entries().unwrap();

    // The catalog row is written, then the fill finds the duplicate 'a'.
    let err = exec(&mut tree, txn, "CREATE UNIQUE INDEX uv ON t (v)").unwrap_err();
    assert!(err.to_string().contains("unique index"), "{err}");
    assert_eq!(tree.entries().unwrap(), before);

    // With the duplicate gone, the same name is free: no catalog row was left behind.
    exec(&mut tree, txn, "DELETE FROM t WHERE id = 2").unwrap();
    assert!(matches!(
        exec(&mut tree, txn, "CREATE UNIQUE INDEX uv ON t (v)"),
        Ok(Output::Ddl)
    ));
    assert_eq!(
        index_rows(&mut tree, txn, "t", "uv"),
        vec![
            vec![int(1), int(1), text("a")],
            vec![int(3), int(3), text("c")]
        ]
    );
    tree.commit(txn).unwrap();
}

#[test]
fn a_transaction_goes_on_after_a_failed_statement_and_its_good_statements_commit() {
    let (_vfs, mut tree) = indexed_tree();
    let txn = tree.begin().unwrap();
    exec(&mut tree, txn, "INSERT INTO t VALUES (4, 4, 'd')").unwrap();
    assert!(
        exec(
            &mut tree,
            txn,
            "INSERT INTO t VALUES (5, 5, 'e'), (1, 6, 'f')"
        )
        .is_err()
    );
    assert!(matches!(
        exec(&mut tree, txn, "UPDATE t SET k = 10 WHERE id = 4"),
        Ok(Output::Affected(1))
    ));
    assert!(matches!(
        exec(&mut tree, txn, "INSERT INTO t VALUES (6, 6, 'f')"),
        Ok(Output::Affected(1))
    ));
    tree.commit(txn).unwrap();

    let reader = tree.begin().unwrap();
    assert_eq!(
        select(&mut tree, reader, "SELECT id, k, v FROM t"),
        vec![
            vec![int(1), int(1), text("a")],
            vec![int(2), int(2), text("b")],
            vec![int(3), int(3), text("c")],
            vec![int(4), int(10), text("d")],
            vec![int(6), int(6), text("f")],
        ]
    );
    tree.commit(reader).unwrap();
}

#[test]
fn a_multi_row_insert_with_a_later_duplicate_writes_nothing_and_the_transaction_goes_on() {
    let (_vfs, mut tree) = tree();
    let txn = tree.begin().unwrap();
    exec(&mut tree, txn, T).unwrap();
    exec(&mut tree, txn, "INSERT INTO t VALUES (5, 5, 'e')").unwrap();
    assert!(
        exec(
            &mut tree,
            txn,
            "INSERT INTO t VALUES (6, 6, 'f'), (5, 7, 'g')"
        )
        .is_err()
    );
    assert_eq!(
        select(&mut tree, txn, "SELECT id FROM t"),
        vec![vec![int(5)]]
    );
    assert!(matches!(
        exec(&mut tree, txn, "INSERT INTO t VALUES (7, 7, 'h')"),
        Ok(Output::Affected(1))
    ));
    tree.commit(txn).unwrap();
}

#[test]
fn an_update_that_conflicts_partway_is_rolled_back_and_its_retry_succeeds() {
    let (_vfs, mut tree) = tree();
    let setup = tree.begin().unwrap();
    exec(
        &mut tree,
        setup,
        "CREATE TABLE s (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)",
    )
    .unwrap();
    exec(
        &mut tree,
        setup,
        "INSERT INTO s VALUES (1, 0, 0), (2, 0, 0)",
    )
    .unwrap();
    tree.commit(setup).unwrap();

    // The holder has written key 3 and not committed it. The shift deletes rows 1 and 2, writes
    // row 2 to key 2 and then needs key 3, which the holder keeps.
    let holder = tree.begin().unwrap();
    exec(&mut tree, holder, "INSERT INTO s VALUES (3, 0, 0)").unwrap();
    let before = tree.entries().unwrap();

    let shifter = tree.begin().unwrap();
    let err = exec(&mut tree, shifter, "UPDATE s SET id = id + 1 WHERE id < 3").unwrap_err();
    assert!(err.is_conflict(), "{err:?}");
    assert_eq!(tree.entries().unwrap(), before);

    tree.rollback(holder).unwrap();
    assert!(matches!(
        exec(&mut tree, shifter, "UPDATE s SET id = id + 1 WHERE id < 3"),
        Ok(Output::Affected(2))
    ));
    tree.commit(shifter).unwrap();

    let reader = tree.begin().unwrap();
    assert_eq!(
        select(&mut tree, reader, "SELECT id FROM s"),
        vec![vec![int(2)], vec![int(3)]]
    );
    tree.commit(reader).unwrap();
}

#[test]
fn an_insert_that_conflicts_partway_writes_nothing() {
    let (_vfs, mut tree) = tree();
    let setup = tree.begin().unwrap();
    exec(&mut tree, setup, T).unwrap();
    tree.commit(setup).unwrap();

    let holder = tree.begin().unwrap();
    exec(&mut tree, holder, "INSERT INTO t VALUES (6, 6, 'f')").unwrap();

    let second = tree.begin().unwrap();
    let err = exec(
        &mut tree,
        second,
        "INSERT INTO t VALUES (7, 7, 'g'), (6, 8, 'h')",
    )
    .unwrap_err();
    assert!(err.is_conflict(), "{err:?}");
    // Row 7 was written before the conflict, and the rollback removed it.
    assert_eq!(
        select(&mut tree, second, "SELECT id FROM t"),
        Vec::<Vec<Value>>::new()
    );
    tree.commit(second).unwrap();
    tree.rollback(holder).unwrap();
}

#[test]
fn a_doomed_transaction_refuses_later_writes_and_its_commit_but_still_reads() {
    let (_vfs, mut tree) = tree();
    let setup = tree.begin().unwrap();
    exec(&mut tree, setup, T).unwrap();
    exec(
        &mut tree,
        setup,
        "INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b')",
    )
    .unwrap();
    tree.commit(setup).unwrap();

    let snapshot = tree.begin_with(Isolation::Snapshot).unwrap();
    let writer = tree.begin().unwrap();
    exec(&mut tree, writer, "UPDATE t SET k = 100 WHERE id = 2").unwrap();
    tree.commit(writer).unwrap();

    // Row 1 is deleted and then row 2 is refused, because the writer changed it after the snapshot
    // began. The rollback puts row 1 back, and the transaction is doomed.
    let err = exec(&mut tree, snapshot, "UPDATE t SET k = k + 10").unwrap_err();
    assert!(err.is_conflict(), "{err:?}");

    // The doom refuses every later statement, reads included, with a conflict.
    let err = exec(&mut tree, snapshot, "SELECT id, k FROM t").unwrap_err();
    assert!(err.is_conflict(), "{err:?}");
    let err = exec(&mut tree, snapshot, "INSERT INTO t VALUES (9, 9, 'z')").unwrap_err();
    assert!(err.is_conflict(), "{err:?}");

    // The commit fails with a conflict too, and that ends the transaction.
    let err = tree.commit(snapshot).unwrap_err();
    assert!(matches!(err, StorageError::Conflict(_)), "{err:?}");

    let reader = tree.begin().unwrap();
    assert_eq!(
        select(&mut tree, reader, "SELECT id, k FROM t"),
        vec![vec![int(1), int(1)], vec![int(2), int(100)]]
    );
    tree.commit(reader).unwrap();
}

#[test]
fn a_write_in_a_read_only_transaction_is_refused_even_when_it_would_match_no_row() {
    // The statement takes its mark before it runs, and a read-only transaction has no mark. So a
    // write is refused up front, where a zero-row UPDATE used to return Ok(0). This is the
    // behaviour change that the statement mark brings.
    let (_vfs, mut tree) = indexed_tree();
    let snapshot = tree.begin_snapshot().unwrap();
    let err = exec(&mut tree, snapshot, "UPDATE t SET k = 0 WHERE id = 99").unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
    let err = exec(&mut tree, snapshot, "DELETE FROM t WHERE id = 99").unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
    tree.rollback(snapshot).unwrap();
}
