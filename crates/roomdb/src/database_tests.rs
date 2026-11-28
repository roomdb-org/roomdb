use crate::*;
use roomdb_sim::{CrashMode, SimVfs};
use std::time::Duration;

fn small() -> Options {
    Options {
        page_size: 4096,
        cache_pages: 4,
        ..Options::default()
    }
}

#[test]
fn read_only_handle_sees_committed_data_and_nothing_later() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"a", b"1").unwrap();
    db.checkpoint().unwrap();

    let ro = Database::open_read_only(&vfs, "db", small()).unwrap();
    assert_eq!(ro.get(b"a").unwrap(), Some(b"1".to_vec()));

    let snapshot = ro.snapshot().unwrap();
    db.put(b"b", b"2").unwrap();
    assert_eq!(snapshot.get(b"b").unwrap(), None);
    snapshot.end().unwrap();

    assert_eq!(ro.get(b"b").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn read_only_handle_allows_several_snapshots_at_once() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"k", b"1").unwrap();
    let ro = Database::open_read_only(&vfs, "db", small()).unwrap();
    let first = ro.snapshot().unwrap();
    db.put(b"k", b"2").unwrap();
    // The second snapshot is taken after the writer's commit, so it sees the new value,
    // while the first still sees the old one.
    let second = ro.snapshot().unwrap();
    assert_eq!(first.get(b"k").unwrap(), Some(b"1".to_vec()));
    assert_eq!(second.get(b"k").unwrap(), Some(b"2".to_vec()));
    drop(first);
    assert_eq!(second.get(b"k").unwrap(), Some(b"2".to_vec()));
    second.end().unwrap();
    assert_eq!(ro.get(b"k").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn read_only_snapshot_is_refused_while_a_write_transaction_is_open() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"k", b"1").unwrap();
    let ro = Database::open_read_only(&vfs, "db", small()).unwrap();
    let tx = db.begin().unwrap();
    tx.put(b"k", b"2").unwrap();
    assert!(matches!(ro.snapshot(), Err(Error::Conflict(_))));
    assert!(matches!(ro.get(b"k"), Err(Error::Conflict(_))));
    tx.rollback().unwrap();
    assert_eq!(ro.get(b"k").unwrap(), Some(b"1".to_vec()));
}

/// A read-only handle reports the undo of the snapshot it reads. That matches the writer's
/// undo at the same point, and a snapshot taken earlier keeps its own, smaller figure.
#[test]
fn read_only_undo_bytes_match_the_writer_at_the_same_point() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"hot", &[0u8; 900]).unwrap();
    // Each update keeps its predecessor in undo, so undo grows with every commit.
    for round in 1..=8u8 {
        db.put(b"hot", &[round; 900]).unwrap();
    }
    let at_first = db.undo_bytes().unwrap();
    assert!(at_first > 0, "updates should leave undo behind");
    db.checkpoint().unwrap();

    let ro = Database::open_read_only(&vfs, "db", small()).unwrap();
    // No snapshot is open, so the handle takes one for the figure and ends it.
    assert_eq!(ro.undo_bytes().unwrap(), at_first);

    let snapshot = ro.snapshot().unwrap();
    for round in 9..=20u8 {
        db.put(b"hot", &[round; 900]).unwrap();
    }
    let at_second = db.undo_bytes().unwrap();
    assert!(at_second > at_first);
    // The open snapshot reports the undo it was taken with, not the writer's current undo.
    assert_eq!(ro.undo_bytes().unwrap(), at_first);
    snapshot.end().unwrap();
    assert_eq!(ro.undo_bytes().unwrap(), at_second);

    // A write transaction open anywhere refuses a new snapshot, so the figure is refused too.
    let tx = db.begin().unwrap();
    tx.put(b"other", b"x").unwrap();
    assert!(matches!(ro.undo_bytes(), Err(Error::Conflict(_))));
    tx.rollback().unwrap();
    assert_eq!(ro.undo_bytes().unwrap(), db.undo_bytes().unwrap());
}

#[test]
fn read_only_open_needs_an_existing_database() {
    let vfs = SimVfs::new();
    assert!(Database::open_read_only(&vfs, "missing", small()).is_err());
}

#[test]
fn zero_reader_age_limit_is_refused() {
    let vfs = SimVfs::new();
    let options = Options {
        max_transaction_age: Duration::ZERO,
        ..small()
    };
    assert!(matches!(
        Database::create(&vfs, "db", options),
        Err(Error::BadTransactionAge)
    ));
}

#[test]
fn committed_writes_survive_a_crash_and_uncommitted_ones_do_not() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"kept", b"1").unwrap();
    {
        let tx = db.begin().unwrap();
        tx.put(b"lost", b"2").unwrap();
        // Dropped without commit: rolled back.
    }
    {
        let tx = db.begin().unwrap();
        tx.put(b"also-kept", b"3").unwrap();
        tx.commit().unwrap();
    }
    drop(db);

    vfs.crash(CrashMode::DropUnsynced);
    let db = Database::open(&vfs, "db", Options::default()).unwrap();
    assert_eq!(db.get(b"kept").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get(b"lost").unwrap(), None);
    assert_eq!(db.get(b"also-kept").unwrap(), Some(b"3".to_vec()));
}

#[test]
fn explicit_rollback_discards_changes() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"a", b"1").unwrap();
    let tx = db.begin().unwrap();
    tx.put(b"a", b"2").unwrap();
    tx.rollback().unwrap();
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
}

#[test]
fn several_transactions_are_open_at_once_and_conflict_only_on_writes() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    let t1 = db.begin().unwrap();
    let t2 = db.begin().unwrap();
    t1.put(b"a", b"from t1").unwrap();
    t2.put(b"b", b"from t2").unwrap();
    // Reads take no locks: t2 sees its snapshot, not t1's uncommitted write.
    assert_eq!(t2.get(b"a").unwrap(), None);
    // A write to a key another transaction holds is refused.
    assert!(matches!(t2.put(b"a", b"x"), Err(Error::Conflict(_))));
    t1.commit().unwrap();
    // t2 began before t1 committed, so it still does not see that write.
    assert_eq!(t2.get(b"a").unwrap(), None);
    t2.commit().unwrap();
    assert_eq!(db.get(b"a").unwrap(), Some(b"from t1".to_vec()));
    assert_eq!(db.get(b"b").unwrap(), Some(b"from t2".to_vec()));
}

#[test]
fn a_snapshot_keeps_its_view_while_writers_commit() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"k", b"old").unwrap();
    let snapshot = db.snapshot().unwrap();
    db.put(b"k", b"new").unwrap();
    assert_eq!(snapshot.get(b"k").unwrap(), Some(b"old".to_vec()));
    assert_eq!(db.get(b"k").unwrap(), Some(b"new".to_vec()));
    snapshot.end().unwrap();
}

#[test]
fn clones_share_one_database_and_a_second_open_is_refused() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    let other = db.clone();
    db.put(b"shared", b"yes").unwrap();
    assert_eq!(other.get(b"shared").unwrap(), Some(b"yes".to_vec()));
    assert!(matches!(
        Database::open(&vfs, "db", small()),
        Err(Error::Locked)
    ));
}

#[test]
fn purge_is_available_on_the_facade() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    for v in [b"1", b"2", b"3"] {
        db.put(b"k", v).unwrap();
    }
    let stats = db.purge().unwrap();
    assert_eq!(stats.versions_cut, 2);
    assert_eq!(db.get(b"k").unwrap(), Some(b"3".to_vec()));
}

#[test]
fn zero_undo_thresholds_are_refused() {
    let vfs = SimVfs::new();
    let purge_zero = Options {
        undo_purge_bytes: 0,
        ..small()
    };
    assert!(matches!(
        Database::create(&vfs, "db", purge_zero),
        Err(Error::BadUndoThreshold)
    ));
    let alert_zero = Options {
        undo_alert_bytes: 0,
        ..small()
    };
    assert!(matches!(
        Database::create(&vfs, "db", alert_zero),
        Err(Error::BadUndoThreshold)
    ));
}

#[test]
fn undo_size_and_alert_are_visible_on_the_facade() {
    let vfs = SimVfs::new();
    let options = Options {
        undo_alert_bytes: 4096,
        undo_purge_bytes: 1 << 40,
        ..small()
    };
    let db = Database::create(&vfs, "db", options).unwrap();
    assert_eq!(db.undo_bytes().unwrap(), 0);
    assert!(!db.undo_over_alert().unwrap());
    for v in 0..10u8 {
        db.put(b"k", &[v; 900]).unwrap();
    }
    assert!(db.undo_bytes().unwrap() > 4096);
    assert!(db.undo_over_alert().unwrap());
    db.purge().unwrap();
    // Nothing in the chain is reachable any more, so purge frees it all.
    assert_eq!(db.undo_bytes().unwrap(), 0);
    assert!(!db.undo_over_alert().unwrap());
}

#[test]
fn write_skew_is_refused_by_default_and_allowed_under_snapshot() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"a", b"1").unwrap();
    db.put(b"b", b"1").unwrap();

    // `begin` is serializable, so the second writer is refused.
    let t1 = db.begin().unwrap();
    let t2 = db.begin().unwrap();
    for t in [&t1, &t2] {
        assert_eq!(t.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(t.get(b"b").unwrap(), Some(b"1".to_vec()));
    }
    t1.put(b"a", b"0").unwrap();
    assert!(matches!(t2.put(b"b", b"0"), Err(Error::Conflict(_))));
    t2.rollback().unwrap();
    t1.commit().unwrap();
    assert_eq!(db.get(b"b").unwrap(), Some(b"1".to_vec()));

    // Under snapshot isolation both writers commit, and the write skew is allowed.
    let s1 = db.begin_with(Isolation::Snapshot).unwrap();
    let s2 = db.begin_with(Isolation::Snapshot).unwrap();
    for t in [&s1, &s2] {
        assert_eq!(t.get(b"a").unwrap(), Some(b"0".to_vec()));
        assert_eq!(t.get(b"b").unwrap(), Some(b"1".to_vec()));
    }
    s1.put(b"a", b"x").unwrap();
    s2.put(b"b", b"x").unwrap();
    s1.commit().unwrap();
    s2.commit().unwrap();
    assert_eq!(db.get(b"a").unwrap(), Some(b"x".to_vec()));
    assert_eq!(db.get(b"b").unwrap(), Some(b"x".to_vec()));
}

#[test]
fn lost_update_is_refused_under_snapshot_and_happens_under_read_committed() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"k", b"0").unwrap();

    let s1 = db.begin_with(Isolation::Snapshot).unwrap();
    assert_eq!(s1.get(b"k").unwrap(), Some(b"0".to_vec()));
    db.put(b"k", b"1").unwrap();
    assert!(matches!(s1.put(b"k", b"1"), Err(Error::Conflict(_))));
    s1.rollback().unwrap();
    assert_eq!(db.get(b"k").unwrap(), Some(b"1".to_vec()));

    // Read committed: r1 read "1" and computes "2" from it. Another write of "5" commits in
    // between, and r1's write is still accepted, so "5" is lost.
    let r1 = db.begin_with(Isolation::ReadCommitted).unwrap();
    assert_eq!(r1.get(b"k").unwrap(), Some(b"1".to_vec()));
    db.put(b"k", b"5").unwrap();
    r1.put(b"k", b"2").unwrap();
    r1.commit().unwrap();
    assert_eq!(db.get(b"k").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn read_committed_sees_each_commit_and_snapshot_does_not() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"k", b"0").unwrap();
    let rc = db.begin_with(Isolation::ReadCommitted).unwrap();
    let snap = db.begin_with(Isolation::Snapshot).unwrap();
    assert_eq!(rc.get(b"k").unwrap(), Some(b"0".to_vec()));
    assert_eq!(snap.get(b"k").unwrap(), Some(b"0".to_vec()));
    db.put(b"k", b"1").unwrap();
    assert_eq!(rc.get(b"k").unwrap(), Some(b"1".to_vec()));
    assert_eq!(snap.get(b"k").unwrap(), Some(b"0".to_vec()));
    rc.commit().unwrap();
    snap.commit().unwrap();
}

#[test]
fn key_locks_hold_at_every_level_on_the_facade() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", small()).unwrap();
    db.put(b"k", b"0").unwrap();
    let levels = [
        Isolation::Serializable,
        Isolation::Snapshot,
        Isolation::ReadCommitted,
    ];
    for holder_level in levels {
        for other_level in levels {
            let holder = db.begin_with(holder_level).unwrap();
            holder.put(b"k", b"held").unwrap();
            let other = db.begin_with(other_level).unwrap();
            assert!(
                matches!(other.put(b"k", b"x"), Err(Error::Conflict(_))),
                "{holder_level:?} holds the key, {other_level:?} writes it"
            );
            other.rollback().unwrap();
            holder.rollback().unwrap();
        }
    }
    assert_eq!(db.get(b"k").unwrap(), Some(b"0".to_vec()));
}

#[test]
fn read_committed_rollback_survives_a_crash() {
    for seed in 0..4 {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"kept", b"1").unwrap();
        let rc = db.begin_with(Isolation::ReadCommitted).unwrap();
        rc.put(b"lost", b"2").unwrap();
        rc.rollback().unwrap();
        db.checkpoint().unwrap();
        drop(db);
        vfs.crash(CrashMode::Torn(seed));

        let db = Database::open(&vfs, "db", small()).unwrap();
        assert_eq!(db.get(b"lost").unwrap(), None, "seed {seed}");
        assert_eq!(db.get(b"kept").unwrap(), Some(b"1".to_vec()), "seed {seed}");
    }
}
