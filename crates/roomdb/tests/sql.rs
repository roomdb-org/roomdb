//! SQL through the public API: transactions, autocommit, snapshots and read-only handles. Every
//! test drives the database through `roomdb` alone, on a simulated file system.

use roomdb::{Database, Isolation, Options, Output, OutputKind, ResultSet, SqlErrorKind, Value};
use roomdb_sim::{CrashMode, SimVfs};

const SCHEMA: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)";

fn create(vfs: &SimVfs) -> Database<SimVfs> {
    Database::create(vfs, "db", Options::default()).unwrap()
}

/// The ids in `t`, in order, read with `query` on the latest committed data.
fn ids(db: &Database<SimVfs>) -> Vec<i64> {
    int_column(db.query("SELECT id FROM t ORDER BY id").unwrap().rows())
}

fn int_column(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|row| match row.as_slice() {
            [id] => id
                .as_integer()
                .unwrap_or_else(|| panic!("expected an integer, got {id:?}")),
            other => panic!("expected one integer, got {other:?}"),
        })
        .collect()
}

/// Each row of `set` as one line of SQL text: its values separated by ", ", NULL as NULL and text
/// in quotes. Lets a test compare whole rows.
fn rows_text(set: &ResultSet) -> Vec<String> {
    set.rows()
        .iter()
        .map(|row| row.iter().map(cell_text).collect::<Vec<_>>().join(", "))
        .collect()
}

fn cell_text(value: &Value) -> String {
    if value.is_null() {
        "NULL".to_owned()
    } else if let Some(text) = value.as_text() {
        format!("'{text}'")
    } else if let Some(integer) = value.as_integer() {
        integer.to_string()
    } else {
        format!("{:?}", value.data_type())
    }
}

#[test]
fn ddl_and_dml_run_inside_a_transaction_and_commit() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    let tx = db.begin().unwrap();
    let outputs = tx
        .execute(&format!(
            "{SCHEMA}; INSERT INTO t VALUES (1, 'a'), (2, 'b'); UPDATE t SET name = 'c' WHERE id = 2"
        ))
        .unwrap();
    let kinds: Vec<OutputKind> = outputs.iter().map(Output::kind).collect();
    assert_eq!(
        kinds,
        vec![OutputKind::Ddl, OutputKind::Affected, OutputKind::Affected]
    );
    let counts: Vec<Option<u64>> = outputs.iter().map(Output::affected).collect();
    assert_eq!(counts, vec![None, Some(2), Some(1)]);
    let rows = tx.query("SELECT id, name FROM t ORDER BY id").unwrap();
    assert_eq!(rows.columns(), &["id".to_owned(), "name".to_owned()]);
    assert_eq!(rows_text(&rows), ["1, 'a'", "2, 'c'"]);
    // Not committed yet: a snapshot does not see the table.
    let err = db.query("SELECT id FROM t").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::Bind, "{err}");
    tx.commit().unwrap();
    assert_eq!(ids(&db), vec![1, 2]);
}

#[test]
fn rollback_and_drop_discard_sql_changes() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    let tx = db.begin().unwrap();
    tx.execute(&format!("{SCHEMA}; INSERT INTO t VALUES (1, 'a')"))
        .unwrap();
    tx.rollback().unwrap();
    let err = db.query("SELECT id FROM t").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::Bind, "the table was rolled back");

    db.execute(SCHEMA).unwrap();
    let tx = db.begin().unwrap();
    tx.execute("INSERT INTO t VALUES (5, 'e')").unwrap();
    drop(tx);
    assert_eq!(
        ids(&db),
        Vec::<i64>::new(),
        "a dropped transaction rolls back"
    );
}

#[test]
fn a_failed_statement_leaves_the_transaction_usable() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(&format!("{SCHEMA}; INSERT INTO t VALUES (1, 'a')"))
        .unwrap();
    let tx = db.begin().unwrap();
    let err = tx
        .execute("INSERT INTO t VALUES (2, 'b'); INSERT INTO t VALUES (3, 'c'), (1, 'dup')")
        .unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::Constraint, "{err}");
    assert_eq!(err.statement_index(), Some(1));
    assert!(!err.is_conflict());
    // The first statement kept its row, the failed one left nothing, and the transaction goes on.
    tx.execute("INSERT INTO t VALUES (4, 'd')").unwrap();
    assert_eq!(
        int_column(tx.query("SELECT id FROM t ORDER BY id").unwrap().rows()),
        vec![1, 2, 4]
    );
    tx.commit().unwrap();
    assert_eq!(ids(&db), vec![1, 2, 4]);
}

#[test]
fn autocommit_runs_a_script_as_one_transaction() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    assert_eq!(db.execute("").unwrap(), Vec::<Output>::new());
    db.execute(&format!("{SCHEMA}; INSERT INTO t VALUES (1, 'a')"))
        .unwrap();
    let err = db
        .execute("INSERT INTO t VALUES (2, 'b'); INSERT INTO t VALUES (1, 'dup')")
        .unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::Constraint, "{err}");
    assert_eq!(err.statement_index(), Some(1));
    assert_eq!(ids(&db), vec![1], "the whole failed script is rolled back");
    // The handle is not left locked or with a transaction open.
    db.execute("DELETE FROM t WHERE id = 1").unwrap();
    assert_eq!(ids(&db), Vec::<i64>::new());
}

#[test]
fn syntax_errors_and_transaction_control_are_refused() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    let err = db.execute("SELEC 1").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::Syntax);
    assert_eq!(err.statement_index(), None);

    db.execute(SCHEMA).unwrap();
    let err = db.execute("BEGIN").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionControl);
    let tx = db.begin().unwrap();
    tx.execute("INSERT INTO t VALUES (1, 'a')").unwrap();
    let err = tx.execute("COMMIT").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionControl);
    let err = tx.query("INSERT INTO t VALUES (2, 'b')").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::NotAQuery);
    assert_eq!(
        int_column(tx.query("SELECT id FROM t").unwrap().rows()),
        vec![1],
        "a refused query runs nothing"
    );
    tx.rollback().unwrap();
}

#[test]
fn a_write_conflict_between_two_transactions_is_retryable() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(SCHEMA).unwrap();
    let first = db.begin().unwrap();
    first.execute("INSERT INTO t VALUES (1, 'a')").unwrap();
    let second = db.begin().unwrap();
    let err = second.execute("INSERT INTO t VALUES (1, 'b')").unwrap_err();
    assert!(err.is_conflict(), "{err}");
    assert_eq!(err.kind(), SqlErrorKind::Conflict);
    assert!(matches!(
        err.storage_error(),
        Some(roomdb::Error::Conflict(_))
    ));
    // Autocommit hits the same lock, and leaves nothing behind.
    let err = db.execute("INSERT INTO t VALUES (1, 'c')").unwrap_err();
    assert!(err.is_conflict(), "{err}");
    second.rollback().unwrap();
    first.commit().unwrap();
    // The retry runs once the holder has ended.
    db.execute("UPDATE t SET name = 'c' WHERE id = 1").unwrap();
    let rows = db.query("SELECT name FROM t").unwrap();
    assert_eq!(rows_text(&rows), ["'c'"]);
}

#[test]
fn a_doomed_snapshot_transaction_refuses_later_statements_and_its_commit() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(&format!("{SCHEMA}; INSERT INTO t VALUES (1, 'a')"))
        .unwrap();
    let tx = db.begin_with(Isolation::Snapshot).unwrap();
    assert_eq!(
        int_column(tx.query("SELECT id FROM t").unwrap().rows()),
        vec![1]
    );
    db.execute("UPDATE t SET name = 'other' WHERE id = 1")
        .unwrap();
    let err = tx
        .execute("UPDATE t SET name = 'mine' WHERE id = 1")
        .unwrap_err();
    assert!(err.is_conflict(), "first committer wins: {err}");
    let err = tx.query("SELECT id FROM t").unwrap_err();
    assert!(err.is_conflict(), "the transaction is doomed: {err}");
    let err = tx.commit().unwrap_err();
    assert!(matches!(err, roomdb::Error::Conflict(_)), "{err}");
    let rows = db.query("SELECT name FROM t").unwrap();
    assert_eq!(rows_text(&rows), ["'other'"]);
}

#[test]
fn read_committed_sees_commits_made_after_it_began() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(SCHEMA).unwrap();
    let committed = db.begin_with(Isolation::ReadCommitted).unwrap();
    let snapshot = db.begin_with(Isolation::Snapshot).unwrap();
    db.execute("INSERT INTO t VALUES (1, 'a')").unwrap();
    assert_eq!(
        int_column(committed.query("SELECT id FROM t").unwrap().rows()),
        vec![1]
    );
    assert_eq!(
        int_column(snapshot.query("SELECT id FROM t").unwrap().rows()),
        Vec::<i64>::new()
    );
}

#[test]
fn a_snapshot_sees_the_rows_and_schema_at_its_start() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(&format!("{SCHEMA}; INSERT INTO t VALUES (1, 'a')"))
        .unwrap();
    let snap = db.snapshot().unwrap();
    db.execute("INSERT INTO t VALUES (2, 'b'); CREATE TABLE u (id INTEGER PRIMARY KEY)")
        .unwrap();
    let outputs = snap
        .execute("SELECT id FROM t; SELECT count(*) FROM t")
        .unwrap();
    assert_eq!(outputs.len(), 2);
    assert_eq!(
        int_column(snap.query("SELECT id FROM t").unwrap().rows()),
        vec![1]
    );
    let err = snap.query("SELECT id FROM u").unwrap_err();
    assert_eq!(
        err.kind(),
        SqlErrorKind::Bind,
        "u was created after the snapshot"
    );
    snap.end().unwrap();
    assert_eq!(ids(&db), vec![1, 2]);
}

#[test]
fn a_snapshot_refuses_writes_before_running_anything() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(&format!("{SCHEMA}; INSERT INTO t VALUES (1, 'a')"))
        .unwrap();
    let snap = db.snapshot().unwrap();
    for sql in [
        "INSERT INTO t VALUES (2, 'b')",
        "SELECT id FROM t; DELETE FROM t",
        "UPDATE t SET name = 'x'",
        "CREATE TABLE u (id INTEGER PRIMARY KEY)",
        "DROP TABLE t",
    ] {
        let err = snap.execute(sql).unwrap_err();
        assert_eq!(err.kind(), SqlErrorKind::ReadOnly, "{sql}: {err}");
    }
    let err = snap.execute("SELECT id FROM t; DELETE FROM t").unwrap_err();
    assert_eq!(err.statement_index(), Some(1));
    let err = snap.execute("COMMIT").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::TransactionControl);
    snap.end().unwrap();
    assert_eq!(ids(&db), vec![1]);
}

#[test]
fn a_read_only_handle_runs_select_beside_the_writer() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(&format!("{SCHEMA}; INSERT INTO t VALUES (1, 'a')"))
        .unwrap();
    // A second handle on the same files stands for another process.
    let reader = Database::open_read_only(&vfs, "db", Options::default()).unwrap();
    let rows = reader.query("SELECT id, name FROM t").unwrap();
    assert_eq!(rows_text(&rows), ["1, 'a'"]);

    let err = reader.execute("INSERT INTO t VALUES (2, 'b')").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::ReadOnly, "{err}");
    let err = reader.execute("DELETE FROM t").unwrap_err();
    assert_eq!(err.kind(), SqlErrorKind::ReadOnly, "{err}");

    // While the writer has a transaction open, the reader cannot take a snapshot.
    let tx = db.begin().unwrap();
    tx.execute("INSERT INTO t VALUES (2, 'b')").unwrap();
    let err = reader.query("SELECT id FROM t").unwrap_err();
    assert!(err.is_conflict(), "{err}");
    tx.commit().unwrap();

    let outputs = reader.execute("SELECT id FROM t ORDER BY id").unwrap();
    let [output] = outputs.as_slice() else {
        panic!("expected one output, got {outputs:?}");
    };
    assert_eq!(output.kind(), OutputKind::Rows);
    let rows = output
        .rows()
        .unwrap_or_else(|| panic!("expected a row set, got {output:?}"));
    assert_eq!(int_column(rows.rows()), vec![1, 2]);
    assert_eq!(ids(&db), vec![1, 2], "the refused writes changed nothing");
}

#[test]
fn committed_sql_rows_survive_a_crash() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(&format!(
        "{SCHEMA}; CREATE INDEX t_name ON t (name); INSERT INTO t VALUES (1, 'a'), (2, 'b')"
    ))
    .unwrap();
    let tx = db.begin().unwrap();
    tx.execute("INSERT INTO t VALUES (3, 'c')").unwrap();
    tx.commit().unwrap();
    drop(db);
    vfs.crash(CrashMode::DropUnsynced);

    let db = Database::open(&vfs, "db", Options::default()).unwrap();
    assert_eq!(ids(&db), vec![1, 2, 3]);
    let rows = db.query("SELECT id FROM t WHERE name = 'b'").unwrap();
    assert_eq!(int_column(rows.rows()), vec![2]);
}
