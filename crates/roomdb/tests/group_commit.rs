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

use roomdb::{Database, Options};
use tempfile::TempDir;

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
