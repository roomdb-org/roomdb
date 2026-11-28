//! The session through the public API: transaction control, autocommit, savepoints, scripts, and
//! crashes. Each test drives statements through `Session::execute`, which takes parsed statements,
//! so the parser is used only to build them. Write skew and a doomed COMMIT need a second open
//! transaction, which a session cannot hold, so those tests are unit tests in `session_tests.rs`.

mod common;

use roomdb_sim::{CrashMode, SimVfs};
use roomdb_sql::{
    Output, ScriptFailure, Session, SessionError, SessionOutput, SessionResult, Value,
};
use roomdb_storage::BTree;

use common::{one, parse_ok};
use roomdb_sql::ExecError;
use roomdb_sql::ResultSet;
use roomdb_sql::RowError;
use roomdb_sql::ast::Statement;

const PATH: &str = "db";
const CACHE: usize = 16;

/// A session over a fresh database with table `t (id INTEGER PRIMARY KEY, v TEXT)`, created in
/// autocommit.
fn fresh() -> (SimVfs, Session<SimVfs>) {
    let vfs = SimVfs::new();
    let tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let mut session = Session::new(tree);
    run(
        &mut session,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)",
    );
    (vfs, session)
}

/// Runs one statement and returns its output. Panics on error.
fn run(session: &mut Session<SimVfs>, sql: &str) -> SessionOutput {
    try_run(session, sql).unwrap_or_else(|e| panic!("`{sql}` should succeed: {e:?}"))
}

/// Runs one statement and returns its result.
fn try_run(session: &mut Session<SimVfs>, sql: &str) -> SessionResult<SessionOutput> {
    session.execute(&one(sql))
}

/// The ids in `t`, in ascending order.
fn ids(session: &mut Session<SimVfs>) -> Vec<i64> {
    let SessionOutput::Statement(Output::Rows(ResultSet { rows, .. })) =
        run(session, "SELECT id FROM t")
    else {
        panic!("SELECT should return rows");
    };
    let mut ids: Vec<i64> = rows
        .into_iter()
        .map(|row| match row.as_slice() {
            [Value::Integer(id)] => *id,
            other => panic!("unexpected row {other:?}"),
        })
        .collect();
    ids.sort();
    ids
}

/// Drops the session and reopens the database with a new one, as a later process would.
fn reopen(vfs: &SimVfs, session: Session<SimVfs>) -> Session<SimVfs> {
    drop(session);
    Session::new(BTree::open(vfs, PATH, CACHE).unwrap())
}

#[test]
fn commit_is_visible_to_a_later_session() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    run(&mut session, "COMMIT");
    assert!(!session.in_transaction());

    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), vec![1]);
}

#[test]
fn rollback_leaves_nothing_behind() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    assert_eq!(
        ids(&mut session),
        vec![1],
        "the transaction sees its own write"
    );
    assert_eq!(run(&mut session, "ROLLBACK"), SessionOutput::RolledBack);
    assert!(!session.in_transaction());

    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), Vec::<i64>::new());
}

#[test]
fn autocommit_statement_is_durable_without_begin() {
    let (vfs, mut session) = fresh();
    assert_eq!(
        run(&mut session, "INSERT INTO t VALUES (1, 'a'), (2, 'b')"),
        SessionOutput::Statement(Output::Affected(2))
    );
    assert!(!session.in_transaction());

    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), vec![1, 2]);
}

#[test]
fn failed_autocommit_statement_leaves_nothing() {
    let (vfs, mut session) = fresh();
    // The second row repeats the first key, so the statement fails after its first write.
    let error = try_run(&mut session, "INSERT INTO t VALUES (1, 'a'), (1, 'b')").unwrap_err();
    assert!(
        matches!(
            error,
            SessionError::Exec(ExecError::Row(RowError::DuplicatePrimaryKey { .. }))
        ),
        "{error:?}"
    );
    assert!(!error.is_conflict());
    assert!(
        !session.in_transaction(),
        "autocommit ends the transaction on failure"
    );
    assert_eq!(ids(&mut session), Vec::<i64>::new());

    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), Vec::<i64>::new());
}

#[test]
fn failed_statement_inside_begin_leaves_the_transaction_open_and_usable() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    let error = try_run(&mut session, "INSERT INTO t VALUES (1, 'dup')").unwrap_err();
    assert!(
        matches!(
            error,
            SessionError::Exec(ExecError::Row(RowError::DuplicatePrimaryKey { .. }))
        ),
        "{error:?}"
    );
    assert!(session.in_transaction());
    assert_eq!(ids(&mut session), vec![1], "the earlier write is kept");

    run(&mut session, "INSERT INTO t VALUES (2, 'b')");
    run(&mut session, "COMMIT");
    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), vec![1, 2]);
}

#[test]
fn rollback_to_undoes_only_the_writes_after_the_savepoint() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    assert_eq!(run(&mut session, "SAVEPOINT s"), SessionOutput::Savepoint);
    run(&mut session, "INSERT INTO t VALUES (2, 'b')");
    assert_eq!(
        run(&mut session, "ROLLBACK TO s"),
        SessionOutput::RolledBackTo
    );
    assert_eq!(ids(&mut session), vec![1]);

    run(&mut session, "INSERT INTO t VALUES (3, 'c')");
    run(&mut session, "COMMIT");
    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), vec![1, 3]);
}

#[test]
fn release_keeps_the_writes_and_drops_the_name() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "SAVEPOINT s");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    assert_eq!(
        run(&mut session, "RELEASE SAVEPOINT s"),
        SessionOutput::Released
    );
    assert!(matches!(
        try_run(&mut session, "ROLLBACK TO s"),
        Err(SessionError::SavepointNotFound { .. })
    ));
    run(&mut session, "COMMIT");
    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), vec![1]);
}

#[test]
fn rollback_to_an_outer_savepoint_drops_the_inner_ones() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    run(&mut session, "SAVEPOINT outer");
    run(&mut session, "INSERT INTO t VALUES (2, 'b')");
    run(&mut session, "SAVEPOINT inner");
    run(&mut session, "INSERT INTO t VALUES (3, 'c')");

    run(&mut session, "ROLLBACK TO outer");
    assert_eq!(ids(&mut session), vec![1]);
    assert!(
        matches!(
            try_run(&mut session, "ROLLBACK TO inner"),
            Err(SessionError::SavepointNotFound { .. })
        ),
        "the inner savepoint was dropped by the rollback to the outer one"
    );
    assert_eq!(
        ids(&mut session),
        vec![1],
        "the refused rollback changed nothing"
    );

    run(&mut session, "ROLLBACK TO outer");
    run(&mut session, "COMMIT");
    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), vec![1]);
}

#[test]
fn rollback_to_an_unknown_name_is_an_error_and_changes_nothing() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "SAVEPOINT s");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");

    let error = try_run(&mut session, "ROLLBACK TO missing").unwrap_err();
    assert!(
        matches!(&error, SessionError::SavepointNotFound { name } if name == "missing"),
        "{error:?}"
    );
    assert!(session.in_transaction());
    assert_eq!(ids(&mut session), vec![1], "the write is still there");

    run(&mut session, "ROLLBACK TO s");
    assert_eq!(
        ids(&mut session),
        Vec::<i64>::new(),
        "the open savepoint still works"
    );
    run(&mut session, "COMMIT");
    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), Vec::<i64>::new());
}

#[test]
fn a_savepoint_survives_a_failed_statement() {
    let (_vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "SAVEPOINT s");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    try_run(&mut session, "INSERT INTO t VALUES (1, 'dup')").unwrap_err();
    run(&mut session, "ROLLBACK TO s");
    assert_eq!(ids(&mut session), Vec::<i64>::new());
    run(&mut session, "ROLLBACK");
}

#[test]
fn a_repeated_savepoint_name_resolves_to_the_newer_one() {
    let (_vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "SAVEPOINT a");
    run(&mut session, "INSERT INTO t VALUES (1, 'x')");
    run(&mut session, "SAVEPOINT a");
    run(&mut session, "INSERT INTO t VALUES (2, 'y')");
    run(&mut session, "ROLLBACK TO a");
    assert_eq!(ids(&mut session), vec![1]);
    run(&mut session, "ROLLBACK");
}

#[test]
fn savepoint_commands_outside_a_transaction_are_errors() {
    let (_vfs, mut session) = fresh();
    for sql in ["SAVEPOINT s", "RELEASE SAVEPOINT s", "ROLLBACK TO s"] {
        assert!(
            matches!(try_run(&mut session, sql), Err(SessionError::NoTransaction)),
            "`{sql}` outside a transaction"
        );
    }
    assert!(!session.in_transaction());
}

#[test]
fn begin_inside_begin_is_an_error_and_the_transaction_survives() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    assert!(matches!(
        try_run(&mut session, "BEGIN"),
        Err(SessionError::TransactionAlreadyOpen)
    ));
    assert_eq!(
        ids(&mut session),
        vec![1],
        "the open transaction is unchanged"
    );
    run(&mut session, "COMMIT");
    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), vec![1]);
}

#[test]
fn commit_and_rollback_without_a_transaction_are_errors() {
    let (_vfs, mut session) = fresh();
    assert!(matches!(
        try_run(&mut session, "COMMIT"),
        Err(SessionError::NoTransaction)
    ));
    assert!(matches!(
        try_run(&mut session, "ROLLBACK"),
        Err(SessionError::NoTransaction)
    ));
}

#[test]
fn set_transaction_outside_a_transaction_is_refused() {
    let (_vfs, mut session) = fresh();
    for sql in [
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
    ] {
        assert!(
            matches!(try_run(&mut session, sql), Err(SessionError::NoTransaction)),
            "`{sql}`"
        );
        assert!(
            !session.in_transaction(),
            "`{sql}` must not open a transaction"
        );
    }
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    assert_eq!(ids(&mut session), vec![1]);
}

#[test]
fn set_transaction_before_the_first_statement_keeps_the_transaction_open() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    for sql in [
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    ] {
        assert_eq!(
            run(&mut session, sql),
            SessionOutput::TransactionSet,
            "`{sql}`"
        );
        assert!(session.in_transaction());
    }
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    run(&mut session, "COMMIT");
    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), vec![1]);
}

#[test]
fn set_transaction_after_a_statement_is_refused_and_the_transaction_stays_usable() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    assert!(matches!(
        try_run(&mut session, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT"),
        Err(SessionError::SetTransactionTooLate)
    ));
    assert!(session.in_transaction());
    run(&mut session, "INSERT INTO t VALUES (2, 'b')");
    run(&mut session, "COMMIT");
    let mut later = reopen(&vfs, session);
    assert_eq!(ids(&mut later), vec![1, 2]);
}

#[test]
fn set_transaction_after_a_savepoint_is_refused() {
    let (_vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "SAVEPOINT sp");
    let refused = try_run(&mut session, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT").unwrap_err();
    assert!(
        matches!(refused, SessionError::SetTransactionTooLate),
        "{refused:?}"
    );
    assert!(!refused.is_conflict());
    run(&mut session, "INSERT INTO t VALUES (1, 'a')");
    run(&mut session, "ROLLBACK TO sp");
    assert_eq!(run(&mut session, "COMMIT"), SessionOutput::Committed);
    assert!(ids(&mut session).is_empty());
}

#[test]
fn set_transaction_after_a_failed_statement_is_refused() {
    let (_vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    assert!(try_run(&mut session, "SELECT id FROM missing").is_err());
    assert!(matches!(
        try_run(&mut session, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT"),
        Err(SessionError::SetTransactionTooLate)
    ));
    run(&mut session, "ROLLBACK");
}

#[test]
fn set_transaction_is_allowed_again_in_the_next_transaction() {
    let (_vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "SELECT id FROM t");
    run(&mut session, "COMMIT");
    run(&mut session, "BEGIN");
    assert_eq!(
        run(&mut session, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT"),
        SessionOutput::TransactionSet
    );
    run(&mut session, "ROLLBACK");
}

#[test]
fn begin_accepts_each_isolation_level() {
    let (_vfs, mut session) = fresh();
    for sql in [
        "BEGIN",
        "BEGIN TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        "BEGIN TRANSACTION ISOLATION LEVEL SNAPSHOT",
        "BEGIN TRANSACTION ISOLATION LEVEL READ COMMITTED",
    ] {
        assert_eq!(run(&mut session, sql), SessionOutput::Begun, "`{sql}`");
        run(&mut session, "ROLLBACK");
    }
}

#[test]
fn a_crash_after_commit_keeps_the_rows() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    run(&mut session, "COMMIT");
    drop(session);
    vfs.crash(CrashMode::DropUnsynced);

    let mut later = Session::new(BTree::open(&vfs, PATH, CACHE).unwrap());
    assert_eq!(ids(&mut later), vec![1, 2]);
}

#[test]
fn a_crash_before_commit_drops_the_rows() {
    let (vfs, mut session) = fresh();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    drop(session);
    vfs.crash(CrashMode::KeepRandom(7));

    let mut later = Session::new(BTree::open(&vfs, PATH, CACHE).unwrap());
    assert_eq!(ids(&mut later), Vec::<i64>::new());
}

#[test]
fn a_script_stops_at_its_first_error_and_returns_the_outputs_so_far() {
    let (vfs, mut session) = fresh();
    let statements: Vec<Statement> = parse_ok(
        "INSERT INTO t VALUES (1, 'a'); \
         INSERT INTO t VALUES (1, 'dup'); \
         INSERT INTO t VALUES (2, 'b')",
    );
    let failure: ScriptFailure = session.run_script(&statements).unwrap_err();
    assert_eq!(
        failure.outputs,
        vec![SessionOutput::Statement(Output::Affected(1))]
    );
    assert!(
        matches!(
            failure.error,
            SessionError::Exec(ExecError::Row(RowError::DuplicatePrimaryKey { .. }))
        ),
        "{:?}",
        failure.error
    );

    let mut later = reopen(&vfs, session);
    assert_eq!(
        ids(&mut later),
        vec![1],
        "the statement after the failure did not run"
    );
}

#[test]
fn a_script_that_succeeds_returns_every_output_in_order() {
    let (_vfs, mut session) = fresh();
    let statements = parse_ok(
        "BEGIN; INSERT INTO t VALUES (1, 'a'); SAVEPOINT s; \
         INSERT INTO t VALUES (2, 'b'); ROLLBACK TO s; COMMIT",
    );
    let outputs = session.run_script(&statements).unwrap();
    assert_eq!(
        outputs,
        vec![
            SessionOutput::Begun,
            SessionOutput::Statement(Output::Affected(1)),
            SessionOutput::Savepoint,
            SessionOutput::Statement(Output::Affected(1)),
            SessionOutput::RolledBackTo,
            SessionOutput::Committed,
        ]
    );
    assert_eq!(ids(&mut session), vec![1]);
}
