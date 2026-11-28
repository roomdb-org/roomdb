//! Reads through key ranges under concurrency: a serializable read through a primary key or index
//! range records that range, so a concurrent write into it is a read-write dependency, and a write
//! outside it is not. Snapshot and read committed reads through an index see what a full scan would.

mod common;

use common::run::{int, tree};
use roomdb_common::Error as StorageError;
use roomdb_sim::SimVfs;
use roomdb_sql::{EvalError, ExecError, Output, Value, execute, parse};
use roomdb_storage::{BTree, Isolation, TxnId};

const SCHEMA: &str = "CREATE TABLE acct (id INTEGER PRIMARY KEY, owner INTEGER, bal INTEGER); \
     CREATE INDEX acct_owner ON acct (owner); \
     CREATE TABLE log (id INTEGER PRIMARY KEY); \
     INSERT INTO acct VALUES (10, 1, 100), (20, 1, 100), (30, 2, 100), (40, 3, 100)";

fn run_in(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Result<Vec<Output>, ExecError> {
    parse(sql)
        .unwrap()
        .iter()
        .map(|statement| execute(tree, txn, statement))
        .collect()
}

fn rows_in(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Vec<Vec<Value>> {
    match run_in(tree, txn, sql).unwrap().pop() {
        Some(Output::Rows(set)) => set.rows,
        other => panic!("{sql}: {other:?}"),
    }
}

fn database() -> (SimVfs, BTree<SimVfs>) {
    let (vfs, mut tree) = tree();
    let setup = tree.begin().unwrap();
    run_in(&mut tree, setup, SCHEMA).unwrap();
    tree.commit(setup).unwrap();
    (vfs, tree)
}

/// Two serializable transactions, interleaved. T1 runs `t1_read`, then T2 reads `log` and runs
/// `t2_write`, then T1 writes `log`. T2 depends on T1 through `log`, so T1 depending on T2 closes a
/// cycle, and that happens exactly when T1's read covered what T2 wrote. Returns whether one of
/// them was refused with a conflict.
fn refused(t1_read: &str, t2_write: &str) -> bool {
    let (_vfs, mut tree) = database();
    let t1 = tree.begin_with(Isolation::Serializable).unwrap();
    let t2 = tree.begin_with(Isolation::Serializable).unwrap();
    let mut refused = false;
    let mut open = [true, true];
    let mut step = |tree: &mut BTree<SimVfs>, which: usize, sql: &str| {
        let txn = [t1, t2][which];
        if !open[which] {
            return;
        }
        if let Err(error) = run_in(tree, txn, sql) {
            assert!(error.is_conflict(), "{sql}: {error:?}");
            refused = true;
            open[which] = false;
            tree.rollback(txn).unwrap();
        }
    };
    step(&mut tree, 0, t1_read);
    step(&mut tree, 1, "SELECT id FROM log");
    step(&mut tree, 1, t2_write);
    step(&mut tree, 0, "INSERT INTO log VALUES (1)");
    for (txn, open) in [(t2, open[1]), (t1, open[0])] {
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

const BY_OWNER: &str = "SELECT id, bal FROM acct WHERE owner = 1";

#[test]
fn a_phantom_insert_into_an_index_range_is_refused() {
    assert!(refused(BY_OWNER, "INSERT INTO acct VALUES (50, 1, 0)"));
}

#[test]
fn an_insert_outside_the_index_range_commits() {
    // A full scan would have recorded the whole table, and refused this.
    assert!(!refused(BY_OWNER, "INSERT INTO acct VALUES (50, 2, 0)"));
}

#[test]
fn an_update_of_an_unindexed_column_of_a_row_read_through_the_index_is_refused() {
    // The index entry does not change, but the row itself was read by its primary key.
    assert!(refused(BY_OWNER, "UPDATE acct SET bal = 0 WHERE id = 10"));
}

#[test]
fn moving_a_row_into_or_out_of_the_index_range_is_refused() {
    assert!(refused(BY_OWNER, "UPDATE acct SET owner = 1 WHERE id = 30"));
    assert!(refused(BY_OWNER, "UPDATE acct SET owner = 3 WHERE id = 20"));
    assert!(refused(BY_OWNER, "DELETE FROM acct WHERE id = 20"));
}

#[test]
fn a_change_to_a_row_outside_the_index_range_commits() {
    assert!(!refused(BY_OWNER, "UPDATE acct SET bal = 0 WHERE id = 30"));
}

#[test]
fn a_primary_key_range_records_only_its_range() {
    let read = "SELECT id FROM acct WHERE id BETWEEN 10 AND 25";
    assert!(refused(read, "INSERT INTO acct VALUES (15, 9, 0)"));
    assert!(!refused(read, "INSERT INTO acct VALUES (35, 9, 0)"));
}

#[test]
fn a_primary_key_lookup_that_finds_nothing_still_records_its_key() {
    let read = "SELECT id FROM acct WHERE id = 15";
    assert!(refused(read, "INSERT INTO acct VALUES (15, 9, 0)"));
    assert!(!refused(read, "INSERT INTO acct VALUES (16, 9, 0)"));
}

#[test]
fn an_update_through_an_index_records_its_range() {
    let write = "UPDATE acct SET bal = bal + 1 WHERE owner = 1";
    assert!(refused(write, "INSERT INTO acct VALUES (50, 1, 0)"));
    assert!(!refused(write, "INSERT INTO acct VALUES (50, 2, 0)"));
}

/// The write skew of two transactions that each read the rows of owner 1 through the index and
/// then change a different one of them. Returns whether both committed.
fn write_skew_commits(level: Isolation) -> bool {
    let (_vfs, mut tree) = database();
    let t1 = tree.begin_with(level).unwrap();
    let t2 = tree.begin_with(level).unwrap();
    let total = "SELECT SUM(bal) FROM acct WHERE owner = 1";
    assert_eq!(rows_in(&mut tree, t1, total), vec![vec![int(200)]]);
    assert_eq!(rows_in(&mut tree, t2, total), vec![vec![int(200)]]);
    let mut both = true;
    for (txn, sql) in [
        (t1, "UPDATE acct SET bal = 0 WHERE id = 10"),
        (t2, "UPDATE acct SET bal = 0 WHERE id = 20"),
    ] {
        if let Err(error) = run_in(&mut tree, txn, sql) {
            assert!(error.is_conflict(), "{error:?}");
            both = false;
            tree.rollback(txn).unwrap();
            continue;
        }
        match tree.commit(txn) {
            Ok(()) => {}
            Err(StorageError::Conflict(_)) => both = false,
            Err(error) => panic!("commit: {error:?}"),
        }
    }
    both
}

#[test]
fn write_skew_through_an_index_is_refused_under_serializable() {
    assert!(!write_skew_commits(Isolation::Serializable));
}

#[test]
fn write_skew_through_an_index_commits_under_snapshot() {
    assert!(write_skew_commits(Isolation::Snapshot));
}

#[test]
fn index_reads_see_the_snapshot_or_the_latest_commit_by_level() {
    let (_vfs, mut tree) = database();
    let snapshot = tree.begin_with(Isolation::Snapshot).unwrap();
    let committed = tree.begin_with(Isolation::ReadCommitted).unwrap();
    // Both start their reads before the writer commits.
    let ids = "SELECT id FROM acct WHERE owner = 1";
    assert_eq!(
        rows_in(&mut tree, snapshot, ids),
        vec![vec![int(10)], vec![int(20)]]
    );
    let writer = tree.begin().unwrap();
    run_in(
        &mut tree,
        writer,
        "INSERT INTO acct VALUES (15, 1, 0); UPDATE acct SET owner = 9 WHERE id = 20",
    )
    .unwrap();
    tree.commit(writer).unwrap();
    assert_eq!(
        rows_in(&mut tree, snapshot, ids),
        vec![vec![int(10)], vec![int(20)]]
    );
    assert_eq!(
        rows_in(&mut tree, committed, ids),
        vec![vec![int(10)], vec![int(15)]]
    );
    tree.commit(snapshot).unwrap();
    tree.commit(committed).unwrap();
}

#[test]
fn a_fallible_on_of_one_join_stops_the_base_table_narrowing_by_its_where() {
    let (_vfs, mut tree) = database();
    let txn = tree.begin().unwrap();
    run_in(&mut tree, txn, "INSERT INTO log VALUES (1), (2)").unwrap();
    // The WHERE alone reads acct id 30. The ON of the join divides by zero on acct id 20, which only
    // a full scan of acct reads.
    let error = run_in(
        &mut tree,
        txn,
        "SELECT acct.id FROM acct JOIN log ON log.id = 1 AND 100 / (acct.id - 20) > 0 WHERE acct.id = 30",
    )
    .unwrap_err();
    assert!(
        matches!(error, ExecError::Eval(EvalError::DivisionByZero)),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
}

// A fallible predicate stops key narrowing for the whole statement, so an error it raises on a row
// outside the key range is still raised, as it is by a full scan.

#[test]
fn a_fallible_where_conjunct_outside_the_key_range_still_raises_its_error() {
    let (_vfs, mut tree) = database();
    let txn = tree.begin().unwrap();
    // id = 30 alone reads one row, where 100 / (id - 20) is 10. The row with id 20 divides by zero.
    let error = run_in(
        &mut tree,
        txn,
        "SELECT id FROM acct WHERE id = 30 AND 100 / (id - 20) > 0",
    )
    .unwrap_err();
    assert!(
        matches!(error, ExecError::Eval(EvalError::DivisionByZero)),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn a_fallible_on_conjunct_outside_the_joined_key_range_still_raises_its_error() {
    let (_vfs, mut tree) = database();
    let txn = tree.begin().unwrap();
    run_in(&mut tree, txn, "INSERT INTO log VALUES (1), (2)").unwrap();
    // log.id = 1 alone reads the row with id 1. The row with id 2 divides by zero in the same ON.
    let error = run_in(
        &mut tree,
        txn,
        "SELECT acct.id FROM acct JOIN log ON log.id = 1 AND 100 / (log.id - 2) > 0",
    )
    .unwrap_err();
    assert!(
        matches!(error, ExecError::Eval(EvalError::DivisionByZero)),
        "{error:?}"
    );
    // Without the fallible conjunct, the ON reads its one row and every acct row pairs with it.
    assert_eq!(
        rows_in(
            &mut tree,
            txn,
            "SELECT acct.id FROM acct JOIN log ON log.id = 1 AND log.id > 0"
        )
        .len(),
        4
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn a_fallible_where_conjunct_stops_an_update_before_it_writes() {
    let (_vfs, mut tree) = database();
    let txn = tree.begin().unwrap();
    let error = run_in(
        &mut tree,
        txn,
        "UPDATE acct SET bal = 0 WHERE id = 30 AND 100 / (id - 20) > 0",
    )
    .unwrap_err();
    assert!(
        matches!(error, ExecError::Eval(EvalError::DivisionByZero)),
        "{error:?}"
    );
    assert_eq!(
        rows_in(&mut tree, txn, "SELECT bal FROM acct WHERE id = 30"),
        vec![vec![int(100)]]
    );
    tree.rollback(txn).unwrap();
}
