//! SQL connections through the public API: transaction control in SQL text, savepoints, isolation
//! levels, conflicts, drops and a crash. Every test drives the database through `roomdb` alone, on
//! a simulated file system.

use std::time::Duration;

use roomdb::{Connection, Database, Options, Output, SqlErrorKind, Value};
use roomdb_sim::{CrashMode, SimVfs};

const SCHEMA: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)";

fn create(vfs: &SimVfs) -> Database<SimVfs> {
    Database::create(vfs, "db", Options::default()).unwrap()
}

/// A database with table `t` holding rows (1, '1') and (2, '1'), committed.
fn seeded() -> (SimVfs, Database<SimVfs>) {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(&format!(
        "{SCHEMA}; INSERT INTO t VALUES (1, '1'), (2, '1')"
    ))
    .unwrap();
    (vfs, db)
}

fn int_column(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|row| match row.as_slice() {
            [value] => value
                .as_integer()
                .unwrap_or_else(|| panic!("expected an integer, got {value:?}")),
            other => panic!("expected one integer, got {other:?}"),
        })
        .collect()
}

/// The ids in `t`, as the database's latest committed data shows them.
fn committed_ids(db: &Database<SimVfs>) -> Vec<i64> {
    int_column(db.query("SELECT id FROM t ORDER BY id").unwrap().rows())
}

/// The ids in `t`, as the connection's transaction, or its autocommit, shows them.
fn seen_ids(conn: &mut Connection<SimVfs>) -> Vec<i64> {
    int_column(conn.query("SELECT id FROM t ORDER BY id").unwrap().rows())
}

/// The text in `t.v` for each id, in id order, as the connection shows it.
fn seen_values(conn: &mut Connection<SimVfs>) -> Vec<String> {
    conn.query("SELECT v FROM t ORDER BY id")
        .unwrap()
        .rows()
        .iter()
        .map(|row| match row.as_slice() {
            [value] => value
                .as_text()
                .unwrap_or_else(|| panic!("expected text, got {value:?}"))
                .to_owned(),
            other => panic!("expected one text value, got {other:?}"),
        })
        .collect()
}

/// Whether the other transaction's write is refused when the connection runs at `level`. The
/// connection reads both rows and writes row 1. The other transaction reads both rows and writes
/// row 2, which is write skew unless serializable refuses it.
fn write_skew_refused(level: &str) -> bool {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    conn.execute("BEGIN").unwrap();
    conn.execute(&format!("SET TRANSACTION ISOLATION LEVEL {level}"))
        .unwrap();
    conn.query("SELECT id, v FROM t").unwrap();
    let other = db.begin().unwrap();
    other.query("SELECT id, v FROM t").unwrap();
    conn.execute("UPDATE t SET v = '0' WHERE id = 1").unwrap();
    let refused = match other.execute("UPDATE t SET v = '0' WHERE id = 2") {
        Ok(_) => {
            other.commit().unwrap();
            false
        }
        Err(error) => {
            assert!(error.is_conflict(), "{error}");
            other.rollback().unwrap();
            true
        }
    };
    conn.execute("COMMIT").unwrap();
    refused
}

#[test]
fn begin_and_commit_in_sql_text_make_rows_visible_to_other_handles_only_after_commit() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    let outputs = conn
        .execute("BEGIN; INSERT INTO t VALUES (3, 'a')")
        .unwrap();
    assert_eq!(
        outputs.iter().map(Output::affected).collect::<Vec<_>>(),
        vec![Some(1)],
        "BEGIN returns no output"
    );
    assert_eq!(
        seen_ids(&mut conn),
        vec![1, 2, 3],
        "the connection sees its own write"
    );
    assert_eq!(committed_ids(&db), vec![1, 2], "another handle does not");
    conn.execute("COMMIT").unwrap();
    assert_eq!(committed_ids(&db), vec![1, 2, 3]);
}

#[test]
fn rollback_discards_the_transaction_and_the_connection_carries_on() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    let outputs = conn
        .execute("BEGIN; INSERT INTO t VALUES (3, 'a'); ROLLBACK")
        .unwrap();
    assert_eq!(
        outputs.iter().map(Output::affected).collect::<Vec<_>>(),
        vec![Some(1)]
    );
    assert_eq!(committed_ids(&db), vec![1, 2]);
    assert_eq!(seen_ids(&mut conn), vec![1, 2]);
    conn.execute("INSERT INTO t VALUES (4, 'b')").unwrap();
    assert_eq!(
        committed_ids(&db),
        vec![1, 2, 4],
        "autocommit after ROLLBACK"
    );
}

#[test]
fn outside_a_transaction_each_statement_commits_on_its_own() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    let err = conn
        .execute("INSERT INTO t VALUES (3, 'a'); INSERT INTO t VALUES (1, 'dup'); INSERT INTO t VALUES (4, 'b')")
        .unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::Constraint, "{err}");
    assert_eq!(err.statement_index(), Some(1));
    assert_eq!(
        committed_ids(&db),
        vec![1, 2, 3],
        "the statement before the failure stays committed, and the one after does not run"
    );
}

#[test]
fn two_connections_hold_their_own_transactions() {
    let (_vfs, db) = seeded();
    let mut first = db.connect();
    let mut second = db.connect();
    first
        .execute("BEGIN; INSERT INTO t VALUES (3, 'a')")
        .unwrap();
    second
        .execute("BEGIN; INSERT INTO t VALUES (4, 'b')")
        .unwrap();
    second.execute("ROLLBACK").unwrap();
    assert_eq!(
        seen_ids(&mut first),
        vec![1, 2, 3],
        "second's rollback leaves first alone"
    );
    first.execute("COMMIT").unwrap();
    assert_eq!(committed_ids(&db), vec![1, 2, 3]);
}

#[test]
fn savepoint_and_rollback_to_undo_only_the_work_since_the_savepoint() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    conn.execute(
        "BEGIN; INSERT INTO t VALUES (3, 'a'); SAVEPOINT s; INSERT INTO t VALUES (4, 'b')",
    )
    .unwrap();
    conn.execute("ROLLBACK TO s").unwrap();
    assert_eq!(
        seen_ids(&mut conn),
        vec![1, 2, 3],
        "the work before s stays"
    );
    conn.execute("INSERT INTO t VALUES (5, 'c')").unwrap();
    conn.execute("ROLLBACK TO s").unwrap();
    assert_eq!(
        seen_ids(&mut conn),
        vec![1, 2, 3],
        "s stays open after ROLLBACK TO, so it can be rolled back to again"
    );
    conn.execute("COMMIT").unwrap();
    assert_eq!(committed_ids(&db), vec![1, 2, 3]);
}

#[test]
fn a_name_taken_twice_resolves_to_the_newer_savepoint() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    conn.execute(
        "BEGIN; SAVEPOINT s; INSERT INTO t VALUES (3, 'a'); SAVEPOINT s; INSERT INTO t VALUES (4, 'b'); ROLLBACK TO s",
    )
    .unwrap();
    assert_eq!(seen_ids(&mut conn), vec![1, 2, 3]);
    conn.execute("COMMIT").unwrap();
    assert_eq!(committed_ids(&db), vec![1, 2, 3]);
}

#[test]
fn release_keeps_the_work_and_drops_the_savepoint_and_those_after_it() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    conn.execute(
        "BEGIN; INSERT INTO t VALUES (3, 'a'); SAVEPOINT a; INSERT INTO t VALUES (4, 'b'); SAVEPOINT b; INSERT INTO t VALUES (5, 'c')",
    )
    .unwrap();
    conn.execute("RELEASE a").unwrap();
    assert_eq!(
        seen_ids(&mut conn),
        vec![1, 2, 3, 4, 5],
        "RELEASE keeps the work"
    );

    let err = conn.execute("ROLLBACK TO b").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionState, "{err}");
    let err = conn.execute("ROLLBACK TO a").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionState, "{err}");
    let err = conn.execute("RELEASE a").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionState, "{err}");
    assert_eq!(
        seen_ids(&mut conn),
        vec![1, 2, 3, 4, 5],
        "failed savepoint calls change nothing"
    );

    conn.execute("COMMIT").unwrap();
    assert_eq!(committed_ids(&db), vec![1, 2, 3, 4, 5]);
}

#[test]
fn savepoint_statements_outside_a_transaction_are_refused() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    for sql in [
        "SAVEPOINT s",
        "RELEASE s",
        "ROLLBACK TO s",
        "COMMIT",
        "ROLLBACK",
        "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
    ] {
        let err = conn.execute(sql).unwrap_err();
        assert_eq!(err.kind(), SqlErrorKind::TransactionState, "{sql}: {err}");
        assert_eq!(err.statement_index(), Some(0), "{sql}");
    }
    conn.execute("BEGIN").unwrap();
    conn.execute("COMMIT").unwrap();
}

#[test]
fn begin_inside_a_transaction_is_refused_and_changes_nothing() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    conn.execute("BEGIN; INSERT INTO t VALUES (3, 'a')")
        .unwrap();
    let err = conn
        .execute("BEGIN; INSERT INTO t VALUES (4, 'b')")
        .unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionState, "{err}");
    assert_eq!(err.statement_index(), Some(0));
    assert_eq!(
        seen_ids(&mut conn),
        vec![1, 2, 3],
        "the open transaction is unchanged"
    );
    conn.execute("COMMIT").unwrap();
    assert_eq!(committed_ids(&db), vec![1, 2, 3]);
}

#[test]
fn set_transaction_before_the_first_statement_sets_the_level() {
    assert!(
        write_skew_refused("SERIALIZABLE"),
        "serializable refuses the write skew"
    );
    assert!(
        !write_skew_refused("SNAPSHOT"),
        "snapshot allows the write skew"
    );
}

#[test]
fn set_transaction_read_committed_sees_later_commits_and_serializable_does_not() {
    let (_vfs, db) = seeded();
    let mut read_committed = db.connect();
    read_committed
        .execute("BEGIN; SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .unwrap();
    assert_eq!(seen_ids(&mut read_committed), vec![1, 2]);
    db.execute("INSERT INTO t VALUES (3, 'x')").unwrap();
    assert_eq!(seen_ids(&mut read_committed), vec![1, 2, 3]);
    read_committed.execute("COMMIT").unwrap();

    let mut serializable = db.connect();
    serializable.execute("BEGIN").unwrap();
    assert_eq!(seen_ids(&mut serializable), vec![1, 2, 3]);
    db.execute("INSERT INTO t VALUES (4, 'y')").unwrap();
    assert_eq!(
        seen_ids(&mut serializable),
        vec![1, 2, 3],
        "the snapshot is kept"
    );
    serializable.execute("COMMIT").unwrap();
}

#[test]
fn set_transaction_after_a_statement_is_refused_and_the_transaction_stays_open() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    let err = conn
        .execute("BEGIN; SELECT id FROM t; SET TRANSACTION ISOLATION LEVEL SNAPSHOT")
        .unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionState, "{err}");
    assert_eq!(err.statement_index(), Some(2));
    conn.execute("INSERT INTO t VALUES (3, 'a')").unwrap();
    conn.execute("COMMIT").unwrap();
    assert_eq!(committed_ids(&db), vec![1, 2, 3]);
}

#[test]
fn a_conflict_inside_a_connection_is_retryable() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    conn.execute("BEGIN; UPDATE t SET v = 'c' WHERE id = 1")
        .unwrap();

    // The row is held by the connection's open transaction, so another writer is refused at once.
    let other = db.begin().unwrap();
    let err = other
        .execute("UPDATE t SET v = 'x' WHERE id = 1")
        .unwrap_err();
    assert!(err.is_conflict(), "{err}");
    assert_eq!(err.kind(), SqlErrorKind::Conflict);
    other.rollback().unwrap();
    conn.execute("COMMIT").unwrap();
    db.execute("UPDATE t SET v = 'x' WHERE id = 1").unwrap();
    assert_eq!(seen_values(&mut conn), vec!["x", "1"]);
}

#[test]
fn a_doomed_connection_transaction_fails_with_a_retryable_conflict_and_retries_cleanly() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    conn.execute("BEGIN").unwrap();
    // Another transaction commits a write to row 1 after the connection began, which dooms it.
    db.execute("UPDATE t SET v = 'z' WHERE id = 1").unwrap();

    let err = conn
        .execute("UPDATE t SET v = 'm' WHERE id = 1")
        .unwrap_err();
    assert!(err.is_conflict(), "{err}");
    let err = conn.query("SELECT id FROM t").unwrap_err();
    assert!(
        err.is_conflict(),
        "a doomed transaction refuses reads too: {err}"
    );

    // COMMIT returns the conflict and ends the transaction, so ROLLBACK then has nothing to end.
    let err = conn.execute("COMMIT").unwrap_err();
    assert!(err.is_conflict(), "{err}");
    let err = conn.execute("ROLLBACK").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionState, "{err}");

    // The retry runs in a new transaction.
    conn.execute("BEGIN; UPDATE t SET v = 'm' WHERE id = 1; COMMIT")
        .unwrap();
    assert_eq!(seen_values(&mut conn), vec!["m", "1"]);
}

#[test]
fn dropping_a_connection_releases_the_locks_of_its_open_transaction() {
    let (_vfs, db) = seeded();
    {
        let mut conn = db.connect();
        conn.execute("BEGIN; UPDATE t SET v = 'b' WHERE id = 1")
            .unwrap();
        let err = db.execute("UPDATE t SET v = 'c' WHERE id = 1").unwrap_err();
        assert!(err.is_conflict(), "row 1 is held while open: {err}");
    }
    db.execute("UPDATE t SET v = 'c' WHERE id = 1").unwrap();
    assert_eq!(
        int_column(db.query("SELECT id FROM t WHERE v = 'c'").unwrap().rows()),
        vec![1],
        "the write goes through without reopening the database"
    );
}

#[test]
fn a_dropped_connections_uncommitted_writes_are_not_visible_to_another_handle() {
    let (_vfs, db) = seeded();
    {
        let mut conn = db.connect();
        conn.execute("BEGIN; INSERT INTO t VALUES (3, 'a'); UPDATE t SET v = 'b' WHERE id = 1")
            .unwrap();
        assert_eq!(seen_ids(&mut conn), vec![1, 2, 3]);
    }
    assert_eq!(committed_ids(&db), vec![1, 2], "the insert is discarded");
    assert_eq!(
        int_column(
            db.query("SELECT id FROM t WHERE v = '1' ORDER BY id")
                .unwrap()
                .rows()
        ),
        vec![1, 2],
        "the update is discarded"
    );
    db.execute("INSERT INTO t VALUES (3, 'x')").unwrap();
    assert_eq!(
        committed_ids(&db),
        vec![1, 2, 3],
        "the key the dropped transaction inserted is free"
    );
}

#[test]
fn dropping_a_connection_after_commit_or_with_no_transaction_keeps_the_data() {
    let (vfs, db) = seeded();
    {
        let mut conn = db.connect();
        conn.execute("BEGIN; INSERT INTO t VALUES (3, 'a'); COMMIT")
            .unwrap();
    }
    drop(db.connect());
    assert_eq!(committed_ids(&db), vec![1, 2, 3]);

    drop(db);
    let db = Database::open(&vfs, "db", Options::default()).unwrap();
    assert_eq!(
        committed_ids(&db),
        vec![1, 2, 3],
        "the committed rows survive a reopen"
    );
}

#[test]
fn a_read_only_handle_takes_a_snapshot_once_the_dropped_connection_has_ended_its_transaction() {
    let (vfs, db) = seeded();
    // A second handle on the same files stands for another process.
    let reader = Database::open_read_only(&vfs, "db", Options::default()).unwrap();
    {
        let mut conn = db.connect();
        conn.execute("BEGIN; UPDATE t SET v = 'b' WHERE id = 1")
            .unwrap();
        let err = reader.query("SELECT id FROM t").unwrap_err();
        assert!(
            err.is_conflict(),
            "the open writer refuses the reader: {err}"
        );
    }
    let snapshot = reader.snapshot().unwrap();
    assert_eq!(
        int_column(
            snapshot
                .query("SELECT id FROM t ORDER BY id")
                .unwrap()
                .rows()
        ),
        vec![1, 2]
    );
    snapshot.end().unwrap();
    assert_eq!(
        int_column(reader.query("SELECT id FROM t ORDER BY id").unwrap().rows()),
        vec![1, 2]
    );
}

#[test]
fn dropping_a_connection_after_the_writer_expired_its_transaction_releases_it() {
    let vfs = SimVfs::new();
    let options = Options {
        max_transaction_age: Duration::from_secs(1),
        ..Options::default()
    };
    let db = Database::create(&vfs, "db", options).unwrap();
    db.execute(&format!(
        "{SCHEMA}; INSERT INTO t VALUES (1, '1'), (2, '1')"
    ))
    .unwrap();
    let mut conn = db.connect();
    conn.execute("BEGIN; UPDATE t SET v = 'b' WHERE id = 1")
        .unwrap();

    vfs.advance_clock(2_000_000_000);
    // A write from another handle runs the writer's age check, which expires the transaction.
    db.execute("UPDATE t SET v = 'c' WHERE id = 2").unwrap();
    let err = conn.query("SELECT id FROM t").unwrap_err();
    assert!(
        err.to_string().contains("older than the age limit"),
        "the owner learns of the expiry on its next call: {err}"
    );
    drop(conn);

    assert_eq!(
        int_column(db.query("SELECT id FROM t WHERE v = '1'").unwrap().rows()),
        vec![1],
        "the expired transaction's write is undone"
    );
    db.execute("UPDATE t SET v = 'd' WHERE id = 1").unwrap();
    assert_eq!(
        int_column(db.query("SELECT id FROM t WHERE v = 'd'").unwrap().rows()),
        vec![1]
    );
}

#[test]
fn dropping_a_connection_past_its_transaction_age_without_another_call_releases_it() {
    let vfs = SimVfs::new();
    let options = Options {
        max_transaction_age: Duration::from_secs(1),
        ..Options::default()
    };
    let db = Database::create(&vfs, "db", options).unwrap();
    db.execute(&format!(
        "{SCHEMA}; INSERT INTO t VALUES (1, '1'), (2, '1')"
    ))
    .unwrap();
    {
        let mut conn = db.connect();
        conn.execute("BEGIN; UPDATE t SET v = 'b' WHERE id = 1")
            .unwrap();
        vfs.advance_clock(2_000_000_000);
    }
    db.execute("UPDATE t SET v = 'c' WHERE id = 1").unwrap();
    assert_eq!(
        int_column(db.query("SELECT id FROM t WHERE v = 'c'").unwrap().rows()),
        vec![1],
        "the dropped transaction, past its age, does not block the write"
    );
}

#[test]
fn query_takes_exactly_one_select_and_runs_nothing_else() {
    let (_vfs, db) = seeded();
    let mut conn = db.connect();
    for sql in [
        "BEGIN",
        "INSERT INTO t VALUES (3, 'a')",
        "SELECT id FROM t; SELECT id FROM t",
    ] {
        let err = conn.query(sql).unwrap_err();
        assert_eq!(err.kind(), SqlErrorKind::NotAQuery, "{sql}: {err}");
    }
    assert_eq!(seen_ids(&mut conn), vec![1, 2]);
    conn.execute("BEGIN").unwrap();
    conn.execute("ROLLBACK").unwrap();
}

#[test]
fn other_handles_still_refuse_transaction_control() {
    let (_vfs, db) = seeded();
    let err = db.execute("BEGIN").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionControl);
    let tx = db.begin().unwrap();
    let err = tx.execute("SAVEPOINT s").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionControl);
    tx.rollback().unwrap();
    let snap = db.snapshot().unwrap();
    let err = snap.execute("BEGIN").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionControl);
    snap.end().unwrap();
}

#[test]
fn committed_connection_work_survives_a_crash_and_uncommitted_work_does_not() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(SCHEMA).unwrap();
    let mut conn = db.connect();
    conn.execute("BEGIN; INSERT INTO t VALUES (1, 'a'); COMMIT")
        .unwrap();
    conn.execute("BEGIN; INSERT INTO t VALUES (2, 'b')")
        .unwrap();
    drop(conn);
    drop(db);
    vfs.crash(CrashMode::DropUnsynced);

    let db = Database::open(&vfs, "db", Options::default()).unwrap();
    assert_eq!(committed_ids(&db), vec![1]);
}
