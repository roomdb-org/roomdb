//! A session on a bare tree (`Session::execute`, the direct path), whose COMMIT's log sync fails.
//! The fault is armed with `SimVfs::fail_next_sync`. The session must give the same results as the
//! connection path: an explicit transaction ends in storage, and ROLLBACK clears the session
//! without a storage call. An autocommit statement leaves nothing behind.

mod common;

use roomdb_common::Error as StorageError;
use roomdb_sim::SimVfs;
use roomdb_sql::{Session, SessionError, SessionOutput};
use roomdb_storage::BTree;

use common::one;

const PATH: &str = "db";
const CACHE: usize = 16;

/// A session over a fresh database with table `t`.
fn fresh() -> (SimVfs, Session<SimVfs>) {
    let vfs = SimVfs::new();
    let tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let mut session = Session::new(tree);
    session
        .execute(&one("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)"))
        .unwrap();
    (vfs, session)
}

fn sql(session: &mut Session<SimVfs>, text: &str) -> Result<SessionOutput, SessionError> {
    session.execute(&one(text))
}

/// The injected storage error inside a session error, if it is one.
fn is_injected_sync_failure(error: &SessionError) -> bool {
    match error {
        SessionError::Storage(StorageError::Io(io)) => io.to_string().contains("injected fault"),
        _ => false,
    }
}

#[test]
fn failed_sync_on_an_explicit_commit_is_cleared_by_rollback() {
    let (vfs, mut session) = fresh();
    sql(&mut session, "BEGIN").unwrap();
    sql(&mut session, "INSERT INTO t VALUES (1, 'a')").unwrap();
    vfs.fail_next_sync();
    let error = sql(&mut session, "COMMIT").unwrap_err();
    assert!(is_injected_sync_failure(&error), "{error:?}");
    // ROLLBACK succeeds and clears the session, so a second ROLLBACK finds no transaction.
    assert!(matches!(
        sql(&mut session, "ROLLBACK"),
        Ok(SessionOutput::RolledBack)
    ));
    assert!(matches!(
        sql(&mut session, "ROLLBACK"),
        Err(SessionError::NoTransaction)
    ));
}

#[test]
fn failed_sync_on_an_explicit_commit_refuses_statements_until_rollback() {
    let (vfs, mut session) = fresh();
    sql(&mut session, "BEGIN").unwrap();
    sql(&mut session, "INSERT INTO t VALUES (1, 'a')").unwrap();
    vfs.fail_next_sync();
    sql(&mut session, "COMMIT").unwrap_err();
    assert!(matches!(
        sql(&mut session, "INSERT INTO t VALUES (2, 'b')"),
        Err(SessionError::TransactionAborted)
    ));
    assert!(matches!(
        sql(&mut session, "COMMIT"),
        Err(SessionError::TransactionAborted)
    ));
    assert!(matches!(
        sql(&mut session, "ROLLBACK"),
        Ok(SessionOutput::RolledBack)
    ));
}

#[test]
fn failed_sync_on_an_autocommit_statement_leaves_no_transaction() {
    let (vfs, mut session) = fresh();
    vfs.fail_next_sync();
    let error = sql(&mut session, "INSERT INTO t VALUES (1, 'a')").unwrap_err();
    assert!(is_injected_sync_failure(&error), "{error:?}");
    // No BEGIN was run, so there is nothing to ROLLBACK.
    assert!(matches!(
        sql(&mut session, "ROLLBACK"),
        Err(SessionError::NoTransaction)
    ));
}
