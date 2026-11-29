//! A COMMIT whose log sync fails, through a [`Connection`]. The sync fault is armed with
//! `SimVfs::fail_next_sync`, so only that sync fails. A failed wait ends the transaction in
//! storage, and the connection must clear its own state with ROLLBACK, which then succeeds without
//! a storage call. While the log is failed, the database refuses new transactions and commits, so
//! the tests check state through `committed_ids` on the database.

use roomdb::{Connection, Database, Options, SqlError, SqlErrorKind, Value};
use roomdb_common::Error as StorageError;
use roomdb_sim::SimVfs;

const SCHEMA: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)";

/// A database with table `t` holding rows 1 and 2, committed.
fn seeded() -> (SimVfs, Database<SimVfs>) {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", Options::default()).unwrap();
    db.execute(&format!(
        "{SCHEMA}; INSERT INTO t VALUES (1, '1'), (2, '1')"
    ))
    .unwrap();
    (vfs, db)
}

/// The ids in `t`, as the database's committed data shows them.
fn committed_ids(db: &Database<SimVfs>) -> Vec<i64> {
    ids(db.query("SELECT id FROM t ORDER BY id").unwrap().rows())
}

fn ids(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|row| match row.as_slice() {
            [value] => value.as_integer().expect("an integer"),
            other => panic!("expected one integer, got {other:?}"),
        })
        .collect()
}

/// The message of the I/O error storage returned, or an empty string for any other error.
fn storage_message(error: &SqlError) -> String {
    match error.storage_error() {
        Some(StorageError::Io(io)) => io.to_string(),
        _ => String::new(),
    }
}

#[test]
fn failed_log_sync_ends_an_explicit_commit_and_rollback_clears_the_connection() {
    let (vfs, db) = seeded();
    let mut conn: Connection<SimVfs> = db.connect();
    conn.execute("BEGIN; INSERT INTO t VALUES (3, 'a')")
        .unwrap();
    vfs.fail_next_sync();
    let error = conn.execute("COMMIT").unwrap_err();
    assert_eq!(error.kind(), SqlErrorKind::Storage, "{error}");
    assert!(
        storage_message(&error).contains("injected fault"),
        "{error}"
    );
    conn.execute("ROLLBACK")
        .expect("ROLLBACK after a failed sync succeeds");
    // The connection holds no transaction now, so a second ROLLBACK finds none.
    let again = conn.execute("ROLLBACK").unwrap_err();
    assert_eq!(again.kind(), SqlErrorKind::TransactionState, "{again}");
    assert_eq!(committed_ids(&db), vec![1, 2]);
}

#[test]
fn statements_after_a_failed_log_sync_are_refused_until_rollback() {
    let (vfs, db) = seeded();
    let mut conn = db.connect();
    conn.execute("BEGIN; INSERT INTO t VALUES (3, 'a')")
        .unwrap();
    vfs.fail_next_sync();
    conn.execute("COMMIT").unwrap_err();
    // Storage has ended the transaction, so no statement may run in it.
    let insert = conn.execute("INSERT INTO t VALUES (4, 'b')").unwrap_err();
    assert_eq!(insert.kind(), SqlErrorKind::TransactionState, "{insert}");
    let commit = conn.execute("COMMIT").unwrap_err();
    assert_eq!(commit.kind(), SqlErrorKind::TransactionState, "{commit}");
    conn.execute("ROLLBACK").unwrap();
    assert_eq!(committed_ids(&db), vec![1, 2]);
}

#[test]
fn failed_log_sync_on_an_autocommit_statement_leaves_no_transaction() {
    let (vfs, db) = seeded();
    let mut conn = db.connect();
    vfs.fail_next_sync();
    let error = conn.execute("INSERT INTO t VALUES (3, 'a')").unwrap_err();
    assert_eq!(error.kind(), SqlErrorKind::Storage, "{error}");
    assert!(
        storage_message(&error).contains("injected fault"),
        "{error}"
    );
    // An autocommit statement has no BEGIN, so no transaction is left open for ROLLBACK to find.
    let rollback = conn.execute("ROLLBACK").unwrap_err();
    assert_eq!(
        rollback.kind(),
        SqlErrorKind::TransactionState,
        "{rollback}"
    );
    assert_eq!(committed_ids(&db), vec![1, 2]);
}

#[test]
fn commit_refused_at_begin_after_another_failed_sync_is_not_marked_aborted() {
    let (vfs, db) = seeded();
    let mut open = db.connect();
    open.execute("BEGIN; INSERT INTO t VALUES (3, 'a')")
        .unwrap();
    // A second connection's autocommit commit takes the failed sync, and the database remembers it.
    let mut other = db.connect();
    vfs.fail_next_sync();
    assert!(other.execute("INSERT INTO t VALUES (4, 'b')").is_err());
    // The open transaction's COMMIT is refused at its begin phase, before any wait. Storage has not
    // ended it, so the connection keeps it and does not mark it aborted.
    let refused = open.execute("COMMIT").unwrap_err();
    assert_eq!(refused.kind(), SqlErrorKind::Storage, "{refused}");
    // So ROLLBACK goes to storage. Storage refuses it while the log is failed, and the error is
    // storage's. An aborted mark would return success here instead.
    let rollback = open.execute("ROLLBACK").unwrap_err();
    assert_eq!(rollback.kind(), SqlErrorKind::Storage, "{rollback}");
    assert!(
        storage_message(&rollback).contains("log sync failed earlier"),
        "{rollback}"
    );
    assert_eq!(committed_ids(&db), vec![1, 2]);
}
