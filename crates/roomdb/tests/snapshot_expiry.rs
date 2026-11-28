//! Snapshot age expiry on a simulated file system, so the clock is exact. The age limit applies
//! to snapshots read by another process: the writer expires them when it computes its horizon, in
//! a purge or a checkpoint, and they fail with `SnapshotTooOld`. An in-process snapshot is a
//! transaction, so the writer aborts it with `TransactionTooOld` once it is past the age limit.

use std::time::Duration;

use roomdb::{Database, Error, Options};
use roomdb_sim::SimVfs;

const AGE: Duration = Duration::from_secs(1);

fn options() -> Options {
    Options {
        max_transaction_age: AGE,
        ..Options::default()
    }
}

fn create(vfs: &SimVfs) -> Database<SimVfs> {
    let db = Database::create(vfs, "db", options()).unwrap();
    db.put(b"key", b"v1").unwrap();
    db
}

#[test]
fn a_read_only_snapshot_within_its_age_limit_reads_its_view() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    let reader = Database::open_read_only(&vfs, "db", options()).unwrap();
    let snapshot = reader.snapshot().unwrap();

    vfs.advance_clock(AGE.as_nanos() as u64 / 2);
    db.purge().unwrap();
    assert_eq!(snapshot.get(b"key").unwrap(), Some(b"v1".to_vec()));
}

#[test]
fn a_read_only_snapshot_past_its_age_limit_is_refused_with_snapshot_too_old() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    let reader = Database::open_read_only(&vfs, "db", options()).unwrap();
    let snapshot = reader.snapshot().unwrap();

    // Twice the age limit has passed. The writer expires old readers in its purge.
    vfs.advance_clock(2 * AGE.as_nanos() as u64);
    db.purge().unwrap();
    assert!(
        matches!(snapshot.get(b"key"), Err(Error::SnapshotTooOld)),
        "a read-only snapshot past its age limit must fail with SnapshotTooOld"
    );
}

#[test]
fn an_in_process_snapshot_past_its_age_limit_is_aborted_with_transaction_too_old() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    let snapshot = db.snapshot().unwrap();

    vfs.advance_clock(2 * AGE.as_nanos() as u64);
    db.put(b"key", b"v2").unwrap();
    db.purge().unwrap();
    assert!(
        matches!(snapshot.get(b"key"), Err(Error::TransactionTooOld)),
        "an in-process snapshot past its age limit must be aborted"
    );
}
