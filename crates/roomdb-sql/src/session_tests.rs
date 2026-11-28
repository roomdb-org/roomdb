//! Unit tests for the session. A session holds one transaction, so a second transaction that
//! overlaps it cannot go through the session's API. These tests run that second transaction on the
//! storage handle the session owns, through `execute`, to test write skew and a doomed commit.

use roomdb_sim::SimVfs;
use roomdb_storage::{BTree, Isolation, TxnId};

use super::*;
use crate::ast::Statement;
use crate::exec_error::ExecResult;
use crate::execute::execute;
use crate::output::Output;
use crate::parse;
use crate::result_set::ResultSet;
use crate::session_error::SessionError;
use crate::value::Value;

fn statement(sql: &str) -> Statement {
    let mut statements = parse(sql).unwrap();
    assert_eq!(statements.len(), 1);
    statements.remove(0)
}

/// A session over a fresh database, holding table `t` with rows (1, '1') and (2, '1'), committed.
fn seeded() -> (SimVfs, Session<SimVfs>) {
    let vfs = SimVfs::new();
    let tree = BTree::create(&vfs, "db", 4096, 16).unwrap();
    let mut session = Session::new(tree);
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)",
        "INSERT INTO t VALUES (1, '1'), (2, '1')",
    ] {
        session.execute(&statement(sql)).unwrap();
    }
    (vfs, session)
}

/// Runs `sql` in `txn` on the storage handle beside the session's own transaction.
fn beside(session: &mut Session<SimVfs>, txn: TxnId, sql: &str) -> ExecResult<Output> {
    execute(&mut session.tree, txn, &statement(sql))
}

/// The rows of `t`, as (id, v) pairs in id order.
fn rows(session: &mut Session<SimVfs>) -> Vec<(i64, String)> {
    let output = session.execute(&statement("SELECT id, v FROM t")).unwrap();
    let SessionOutput::Statement(Output::Rows(ResultSet { rows, .. })) = output else {
        panic!("expected rows, got {output:?}");
    };
    let mut pairs: Vec<(i64, String)> = rows
        .into_iter()
        .map(|row| match row.as_slice() {
            [Value::Integer(id), Value::Text(v)] => (*id, v.clone()),
            other => panic!("unexpected row {other:?}"),
        })
        .collect();
    pairs.sort();
    pairs
}

fn pairs(items: &[(i64, &str)]) -> Vec<(i64, String)> {
    items.iter().map(|(id, v)| (*id, (*v).to_owned())).collect()
}

/// Write skew, refused. The session's transaction and a second serializable transaction each read
/// both rows and write one of them. The second writer's write is refused, as the storage tests show
/// for a pivot, so the session can still commit.
#[test]
fn write_skew_is_refused_under_default_serializable() {
    let (_vfs, mut session) = seeded();
    session.execute(&statement("BEGIN")).unwrap();
    session.execute(&statement("SELECT id, v FROM t")).unwrap();
    let other = session.tree.begin_with(Isolation::Serializable).unwrap();
    beside(&mut session, other, "SELECT id, v FROM t").unwrap();

    session
        .execute(&statement("UPDATE t SET v = '0' WHERE id = 1"))
        .unwrap();
    let refused = beside(&mut session, other, "UPDATE t SET v = '0' WHERE id = 2").unwrap_err();
    assert!(refused.is_conflict(), "{refused:?}");
    session.tree.rollback(other).unwrap();

    session.execute(&statement("COMMIT")).unwrap();
    assert_eq!(rows(&mut session), pairs(&[(1, "0"), (2, "1")]));
}

/// The same shape under `BEGIN ... SNAPSHOT`. No dependency is recorded, so both transactions
/// commit, and the result is write skew, which snapshot isolation allows.
#[test]
fn write_skew_is_allowed_under_snapshot_begin() {
    let (_vfs, mut session) = seeded();
    session
        .execute(&statement("BEGIN TRANSACTION ISOLATION LEVEL SNAPSHOT"))
        .unwrap();
    session
        .execute(&statement("UPDATE t SET v = '0' WHERE id = 1"))
        .unwrap();
    let other = session.tree.begin_with(Isolation::Snapshot).unwrap();
    beside(&mut session, other, "SELECT id, v FROM t").unwrap();
    beside(&mut session, other, "UPDATE t SET v = '0' WHERE id = 2").unwrap();
    session.tree.commit(other).unwrap();

    session.execute(&statement("COMMIT")).unwrap();
    assert_eq!(rows(&mut session), pairs(&[(1, "0"), (2, "0")]));
}

/// A write to a row that another transaction changed after this one began dooms the transaction.
/// The statement fails with a conflict, the transaction refuses later statements, reads included,
/// and only ROLLBACK ends it.
#[test]
fn doomed_transaction_refuses_later_statements_until_rollback() {
    let (_vfs, mut session) = seeded();
    session.execute(&statement("BEGIN")).unwrap();
    let other = session.tree.begin().unwrap();
    beside(&mut session, other, "UPDATE t SET v = 'x' WHERE id = 1").unwrap();
    session.tree.commit(other).unwrap();

    let doomed = session
        .execute(&statement("UPDATE t SET v = 'y' WHERE id = 1"))
        .unwrap_err();
    assert!(doomed.is_conflict(), "{doomed:?}");
    assert!(session.in_transaction());
    let read = session
        .execute(&statement("SELECT id, v FROM t"))
        .unwrap_err();
    assert!(read.is_conflict(), "{read:?}");

    session.execute(&statement("ROLLBACK")).unwrap();
    assert!(!session.in_transaction());
    assert_eq!(rows(&mut session), pairs(&[(1, "x"), (2, "1")]));
}

/// A doomed COMMIT returns the conflict and ends the transaction in storage. The session drops its
/// transaction and its savepoints without a rollback, so ROLLBACK after it fails, a savepoint from
/// the ended transaction is gone, and the session takes autocommit statements again.
#[test]
fn doomed_commit_ends_the_transaction_without_a_rollback() {
    let (_vfs, mut session) = seeded();
    session.execute(&statement("BEGIN")).unwrap();
    session.execute(&statement("SAVEPOINT sp")).unwrap();
    let other = session.tree.begin().unwrap();
    beside(&mut session, other, "UPDATE t SET v = 'x' WHERE id = 1").unwrap();
    session.tree.commit(other).unwrap();
    let doomed = session
        .execute(&statement("UPDATE t SET v = 'y' WHERE id = 1"))
        .unwrap_err();
    assert!(doomed.is_conflict(), "{doomed:?}");

    let refused = session.execute(&statement("COMMIT")).unwrap_err();
    assert!(refused.is_conflict(), "{refused:?}");
    assert!(!session.in_transaction());
    assert!(matches!(
        session.execute(&statement("ROLLBACK")),
        Err(SessionError::NoTransaction)
    ));

    session.execute(&statement("BEGIN")).unwrap();
    assert!(matches!(
        session.execute(&statement("ROLLBACK TO sp")),
        Err(SessionError::SavepointNotFound { .. })
    ));
    session.execute(&statement("ROLLBACK")).unwrap();

    session
        .execute(&statement("INSERT INTO t VALUES (3, 'z')"))
        .unwrap();
    assert_eq!(rows(&mut session), pairs(&[(1, "x"), (2, "1"), (3, "z")]));
}

/// Runs `script` in the session, then commits a third row from another transaction, then reads `t`
/// in the session's transaction and rolls it back. Returns the ids the session saw. A read
/// committed transaction sees the later commit. A snapshot or serializable one, whose snapshot was
/// taken before that commit, does not.
fn ids_seen_after_a_later_commit(session: &mut Session<SimVfs>, script: &[&str]) -> Vec<i64> {
    for sql in script {
        session.execute(&statement(sql)).unwrap();
    }
    let other = session.tree.begin().unwrap();
    beside(session, other, "INSERT INTO t VALUES (3, '1')").unwrap();
    session.tree.commit(other).unwrap();
    let seen = rows(session).into_iter().map(|(id, _)| id).collect();
    session.execute(&statement("ROLLBACK")).unwrap();
    session
        .execute(&statement("DELETE FROM t WHERE id = 3"))
        .unwrap();
    seen
}

const LATER_COMMIT_SEEN: [i64; 3] = [1, 2, 3];
const LATER_COMMIT_UNSEEN: [i64; 2] = [1, 2];

#[test]
fn set_transaction_read_committed_sees_a_later_commit() {
    let (_vfs, mut session) = seeded();
    assert_eq!(
        ids_seen_after_a_later_commit(&mut session, &["BEGIN"]),
        LATER_COMMIT_UNSEEN,
        "the default level does not see the later commit"
    );
    assert_eq!(
        ids_seen_after_a_later_commit(
            &mut session,
            &["BEGIN", "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"]
        ),
        LATER_COMMIT_SEEN
    );
}

#[test]
fn set_transaction_overrides_the_level_named_in_begin() {
    let (_vfs, mut session) = seeded();
    assert_eq!(
        ids_seen_after_a_later_commit(
            &mut session,
            &[
                "BEGIN TRANSACTION ISOLATION LEVEL READ COMMITTED",
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            ]
        ),
        LATER_COMMIT_UNSEEN
    );
    assert_eq!(
        ids_seen_after_a_later_commit(
            &mut session,
            &[
                "BEGIN TRANSACTION ISOLATION LEVEL SNAPSHOT",
                "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
            ]
        ),
        LATER_COMMIT_SEEN
    );
}

#[test]
fn the_last_set_transaction_wins() {
    let (_vfs, mut session) = seeded();
    assert_eq!(
        ids_seen_after_a_later_commit(
            &mut session,
            &[
                "BEGIN",
                "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
                "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
            ]
        ),
        LATER_COMMIT_UNSEEN
    );
    assert_eq!(
        ids_seen_after_a_later_commit(
            &mut session,
            &[
                "BEGIN",
                "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
                "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
            ]
        ),
        LATER_COMMIT_SEEN
    );
}

/// A refused SET TRANSACTION leaves the level as it was: the read committed transaction still sees
/// a later commit after it tried to switch to serializable.
#[test]
fn a_refused_set_transaction_keeps_the_level() {
    let (_vfs, mut session) = seeded();
    session
        .execute(&statement(
            "BEGIN TRANSACTION ISOLATION LEVEL READ COMMITTED",
        ))
        .unwrap();
    session.execute(&statement("SELECT id, v FROM t")).unwrap();
    assert!(matches!(
        session.execute(&statement("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")),
        Err(SessionError::SetTransactionTooLate)
    ));
    assert_eq!(
        ids_seen_after_a_later_commit(&mut session, &[]),
        LATER_COMMIT_SEEN
    );
}

/// The level set by SET TRANSACTION lasts only for its transaction. After COMMIT or ROLLBACK, the
/// next BEGIN uses the level it names, or serializable.
#[test]
fn the_next_begin_uses_its_own_level() {
    let (_vfs, mut session) = seeded();
    for end in ["COMMIT", "ROLLBACK"] {
        for sql in [
            "BEGIN",
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
            "SELECT id, v FROM t",
            end,
        ] {
            session.execute(&statement(sql)).unwrap();
        }
        assert_eq!(
            ids_seen_after_a_later_commit(&mut session, &["BEGIN"]),
            LATER_COMMIT_UNSEEN,
            "after {end}"
        );
    }
    for sql in [
        "BEGIN TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        "COMMIT",
    ] {
        session.execute(&statement(sql)).unwrap();
    }
    assert_eq!(
        ids_seen_after_a_later_commit(
            &mut session,
            &["BEGIN TRANSACTION ISOLATION LEVEL READ COMMITTED"]
        ),
        LATER_COMMIT_SEEN
    );
}

/// Write skew in the shape of `write_skew_is_refused_under_default_serializable`, with the
/// session's level set by SET TRANSACTION. Returns whether the other transaction's write was
/// refused.
fn write_skew_refused(level: &str) -> bool {
    let (_vfs, mut session) = seeded();
    session.execute(&statement("BEGIN")).unwrap();
    session
        .execute(&statement(&format!(
            "SET TRANSACTION ISOLATION LEVEL {level}"
        )))
        .unwrap();
    session.execute(&statement("SELECT id, v FROM t")).unwrap();
    let other = session.tree.begin_with(Isolation::Serializable).unwrap();
    beside(&mut session, other, "SELECT id, v FROM t").unwrap();
    session
        .execute(&statement("UPDATE t SET v = '0' WHERE id = 1"))
        .unwrap();
    let refused = match beside(&mut session, other, "UPDATE t SET v = '0' WHERE id = 2") {
        Ok(_) => {
            session.tree.commit(other).unwrap();
            false
        }
        Err(error) => {
            assert!(error.is_conflict(), "{error:?}");
            session.tree.rollback(other).unwrap();
            true
        }
    };
    session.execute(&statement("COMMIT")).unwrap();
    refused
}

#[test]
fn set_transaction_snapshot_allows_write_skew_that_serializable_refuses() {
    assert!(write_skew_refused("SERIALIZABLE"));
    assert!(!write_skew_refused("SNAPSHOT"));
}

/// The storage transaction BEGIN started is ended by SET TRANSACTION, so storage no longer knows
/// it: rolling it back again is refused. The session's open transaction is a different one.
#[test]
fn set_transaction_ends_the_transaction_begin_started() {
    let (_vfs, mut session) = seeded();
    session.execute(&statement("BEGIN")).unwrap();
    let begun = session.state.txn.unwrap();
    session
        .execute(&statement("SET TRANSACTION ISOLATION LEVEL SNAPSHOT"))
        .unwrap();
    let current = session.state.txn.unwrap();
    assert_ne!(begun, current);
    assert!(session.tree.rollback(begun).is_err());
    session.execute(&statement("ROLLBACK")).unwrap();
}
