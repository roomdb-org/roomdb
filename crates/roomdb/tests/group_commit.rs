//! Real-thread tests for group commit on the OS backend. Several threads commit at once, so some
//! commits wait for a sync another commit started. The sync is slowed (see `group_commit/`) so
//! that overlap happens reliably, and the count of syncs shows it.
//!
//! Scheduling belongs to the operating system, so the assertions hold under every interleaving:
//! every commit that returned Ok survives a reopen, and the syncs never outnumber the commits. The
//! test does not wait by sleeping.

use std::sync::Barrier;
use std::thread;
use std::time::Duration;

use roomdb::{Connection, Database, Options};
use roomdb_testutil::TempDir;

mod group_commit {
    pub(crate) mod slow_sync;
    pub(crate) mod slow_sync_file;
}

use group_commit::slow_sync::SlowSync;

const THREADS: u64 = 8;
const COMMITS_PER_THREAD: u64 = 40;

fn key(thread: u64, i: u64) -> Vec<u8> {
    format!("t{thread:02}-k{i:04}").into_bytes()
}

fn value(thread: u64, i: u64) -> Vec<u8> {
    format!("v{thread:02}-{i:04}").into_bytes()
}

#[test]
fn commits_from_several_threads_share_log_syncs_and_survive_a_reopen() {
    let dir = TempDir::new().expect("temporary directory");
    let path = dir
        .path()
        .join("group.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned();
    let vfs = SlowSync::new(Duration::from_millis(2));
    let db = Database::create(&vfs, &path, Options::default()).expect("create");
    let before = vfs.syncs();

    let barrier = Barrier::new(THREADS as usize);
    thread::scope(|s| {
        for t in 0..THREADS {
            let (db, barrier) = (&db, &barrier);
            s.spawn(move || {
                barrier.wait();
                for i in 0..COMMITS_PER_THREAD {
                    let tx = db.begin().expect("begin");
                    tx.put(&key(t, i), &value(t, i)).expect("put");
                    tx.commit().expect("commit returned Ok, so it must survive");
                }
            });
        }
    });

    let commits = THREADS * COMMITS_PER_THREAD;
    let syncs = vfs.syncs() - before;
    assert!(
        syncs < commits,
        "{syncs} syncs for {commits} commits: no commit shared a sync"
    );

    drop(db);
    let db = Database::open(&vfs, &path, Options::default()).expect("reopen");
    for t in 0..THREADS {
        for i in 0..COMMITS_PER_THREAD {
            assert_eq!(
                db.get(&key(t, i)).expect("get"),
                Some(value(t, i)),
                "commit of thread {t}, number {i}, lost"
            );
        }
    }
}

const SQL_THREADS: u64 = 8;
const SQL_COMMITS_PER_THREAD: u64 = 30;

/// Commits row `id` through `conn`, in its own transaction when `explicit` is set (BEGIN, INSERT,
/// COMMIT in one call) and in autocommit otherwise. A conflict is retried. Returns once a COMMIT
/// succeeded, so every row is committed exactly once.
fn commit_row(conn: &mut Connection<SlowSync>, id: u64, explicit: bool) {
    let sql = if explicit {
        format!("BEGIN; INSERT INTO t VALUES ({id}, 'v'); COMMIT")
    } else {
        format!("INSERT INTO t VALUES ({id}, 'v')")
    };
    loop {
        match conn.execute(&sql) {
            Ok(_) => return,
            Err(error) => {
                assert!(error.is_conflict(), "row {id}: {error}");
                // A conflict during the statement leaves the transaction open. One during COMMIT
                // has ended it, so this ROLLBACK fails with no transaction, which is ignored.
                let _ = conn.execute("ROLLBACK");
            }
        }
    }
}

/// Several connections on one database commit rows at once, through SQL. Their COMMITs must share
/// log syncs, and every committed row must survive a reopen.
fn sql_commits_from_several_connections_share_log_syncs(explicit: bool) {
    let dir = TempDir::new().expect("temporary directory");
    let path = dir
        .path()
        .join("sql-group.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned();
    let vfs = SlowSync::new(Duration::from_millis(2));
    let db = Database::create(&vfs, &path, Options::default()).expect("create");
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
        .expect("create table");
    let before = vfs.syncs();

    let barrier = Barrier::new(SQL_THREADS as usize);
    thread::scope(|s| {
        for t in 0..SQL_THREADS {
            let (db, barrier) = (&db, &barrier);
            s.spawn(move || {
                let mut conn = db.connect();
                barrier.wait();
                for i in 0..SQL_COMMITS_PER_THREAD {
                    commit_row(&mut conn, t * SQL_COMMITS_PER_THREAD + i, explicit);
                }
            });
        }
    });

    let commits = SQL_THREADS * SQL_COMMITS_PER_THREAD;
    let syncs = vfs.syncs() - before;
    assert!(
        syncs < commits,
        "{syncs} syncs for {commits} SQL commits: no commit shared a sync"
    );

    drop(db);
    let db = Database::open(&vfs, &path, Options::default()).expect("reopen");
    let rows = db
        .query("SELECT id FROM t ORDER BY id")
        .expect("query after reopen");
    let ids: Vec<i64> = rows
        .rows()
        .iter()
        .map(|row| match row.as_slice() {
            [value] => value.as_integer().expect("integer id"),
            other => panic!("expected one column, got {other:?}"),
        })
        .collect();
    let expected: Vec<i64> = (0..commits as i64).collect();
    assert_eq!(ids, expected, "a committed SQL row was lost");
}

#[test]
fn sql_commits_in_explicit_transactions_share_log_syncs_and_survive_a_reopen() {
    sql_commits_from_several_connections_share_log_syncs(true);
}

#[test]
fn sql_autocommit_statements_share_log_syncs_and_survive_a_reopen() {
    sql_commits_from_several_connections_share_log_syncs(false);
}

#[test]
fn a_sql_commit_whose_sync_fails_returns_an_error_and_is_not_visible() {
    let dir = TempDir::new().expect("temporary directory");
    let path = dir
        .path()
        .join("sql-sync-fail.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned();
    let vfs = SlowSync::new(Duration::ZERO);
    let db = Database::create(&vfs, &path, Options::default()).expect("create");
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'v')")
        .expect("committed seed row");

    let mut conn = db.connect();
    conn.execute("BEGIN; INSERT INTO t VALUES (2, 'v')")
        .expect("insert in an open transaction");
    vfs.fail_next_sync();
    conn.execute("COMMIT")
        .expect_err("a COMMIT whose log sync fails must return an error");

    let rows = db
        .query("SELECT id FROM t ORDER BY id")
        .expect("query after the failed commit");
    let ids: Vec<i64> = rows
        .rows()
        .iter()
        .map(|row| match row.as_slice() {
            [value] => value.as_integer().expect("integer id"),
            other => panic!("expected one column, got {other:?}"),
        })
        .collect();
    assert_eq!(ids, vec![1], "the row of the failed COMMIT is visible");
    db.execute("INSERT INTO t VALUES (3, 'v')")
        .expect_err("after a failed sync the database refuses further commits");
}
