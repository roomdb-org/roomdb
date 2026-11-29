use std::io::{BufRead, BufReader};
use std::panic::{self, AssertUnwindSafe};
use std::process::{Command, Stdio};

use super::*;
use crate::os_vfs::OsVfs;
use roomdb_common::{Error, Vfs, VfsFile};
use roomdb_sim::{CrashMode, SimVfs};

/// The age limit the tests use: 100 simulated nanoseconds.
const AGE: u64 = 100;

fn attach(vfs: &SimVfs) -> Result<Coord<SimVfs>> {
    Coord::attach(vfs, "db", AGE)
}

fn attach_reader(vfs: &SimVfs) -> Result<Coord<SimVfs>> {
    Coord::attach_reader(vfs, "db")
}

#[test]
fn attaching_processes_get_distinct_slots() {
    let vfs = SimVfs::new();
    let a = attach(&vfs).unwrap();
    let b = attach(&vfs).unwrap();
    assert_eq!(a.slot, 0);
    assert_eq!(b.slot, 1);
}

#[test]
fn slots_run_out_after_max_processes() {
    let vfs = SimVfs::new();
    let held: Vec<_> = (0..MAX_SLOTS).map(|_| attach(&vfs).unwrap()).collect();
    assert!(matches!(attach(&vfs), Err(Error::TooManyProcesses)));
    drop(held);
    assert!(attach(&vfs).is_ok());
}

#[test]
fn dropped_process_frees_its_slot() {
    let vfs = SimVfs::new();
    let a = attach(&vfs).unwrap();
    drop(a);
    let b = attach(&vfs).unwrap();
    assert_eq!(b.slot, 0);
}

#[test]
fn horizon_is_the_stable_lsn_without_snapshots() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    w.set_stable(100);
    assert_eq!(w.purge_horizon().unwrap(), 100);
    assert_eq!(w.read_horizon().unwrap(), 100);
}

#[test]
fn live_snapshot_holds_the_horizon_back() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach(&vfs).unwrap();
    w.set_stable(100);
    r.publish_snapshot(100);
    w.set_stable(200);
    assert_eq!(w.purge_horizon().unwrap(), 100);
    r.clear_snapshot();
    assert_eq!(w.purge_horizon().unwrap(), 200);
}

#[test]
fn horizon_is_the_oldest_of_several_snapshots() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let a = attach(&vfs).unwrap();
    let b = attach(&vfs).unwrap();
    w.set_stable(300);
    a.publish_snapshot(150);
    b.publish_snapshot(120);
    assert_eq!(w.purge_horizon().unwrap(), 120);
    b.clear_snapshot();
    assert_eq!(w.purge_horizon().unwrap(), 150);
}

#[test]
fn in_process_snapshots_do_not_hold_the_read_horizon() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let a = attach(&vfs).unwrap();
    w.set_stable(100);
    a.publish_snapshot(40);
    assert_eq!(w.read_horizon().unwrap(), 100);
    assert_eq!(w.purge_horizon().unwrap(), 40);
}

/// The read word this process publishes, as the writer's sweeps see it.
fn read_word(c: &Coord<SimVfs>) -> u64 {
    c.region.word(slot_word(c.slot, READ_WORD)).load(SeqCst)
}

#[test]
fn pinned_reader_holds_both_horizons() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(100);
    w.set_safe(100);
    assert_eq!(r.pin_safe(None, r.now()).unwrap(), 100);
    w.set_stable(200);
    assert_eq!(w.read_horizon().unwrap(), 100);
    assert_eq!(w.purge_horizon().unwrap(), 100);
    r.clear_snapshot();
    assert_eq!(w.read_horizon().unwrap(), 200);
}

#[test]
fn dead_process_does_not_hold_the_horizon_back() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach(&vfs).unwrap();
    w.set_stable(100);
    r.publish_snapshot(100);
    // Every process dies in a crash: the reader's lock goes, its word stays.
    vfs.crash(CrashMode::DropUnsynced);
    w.set_stable(200);
    assert_eq!(w.purge_horizon().unwrap(), 200);
    std::mem::forget(r);
}

#[test]
fn region_reads_as_fresh_after_a_crash() {
    let vfs = SimVfs::new();
    let w = attach(&vfs).unwrap();
    w.set_stable(50);
    drop(w);
    vfs.crash(CrashMode::DropUnsynced);
    let mut again = attach(&vfs).unwrap();
    assert_eq!(again.purge_horizon().unwrap(), 0);
    assert_eq!(again.read_horizon().unwrap(), 0);
}

#[test]
fn reader_cannot_attach_before_a_writer_initializes_the_region() {
    let vfs = SimVfs::new();
    let mut f = vfs.create("db-shm").unwrap();
    f.write_at(&[0u8; 8], 0).unwrap();
    assert!(matches!(attach_reader(&vfs), Err(Error::Corrupt(_))));
}

#[test]
fn reader_older_than_the_limit_stops_holding_the_horizons() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(50);
    w.set_safe(50);
    assert_eq!(r.pin_safe(None, r.now()).unwrap(), 50);
    vfs.advance_clock(AGE + 1);
    w.set_stable(200);
    assert_eq!(w.read_horizon().unwrap(), 200);
    assert_eq!(w.purge_horizon().unwrap(), 200);
    assert!(!r.pin_valid(50), "the reader must see its pin is gone");
}

#[test]
fn reader_within_the_limit_still_holds_the_horizons() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(50);
    w.set_safe(50);
    r.pin_safe(None, r.now()).unwrap();
    vfs.advance_clock(AGE);
    w.set_stable(200);
    assert_eq!(w.read_horizon().unwrap(), 50);
    assert!(r.pin_valid(50));
}

#[test]
fn expired_reader_can_pin_again() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(50);
    w.set_safe(50);
    r.pin_safe(None, r.now()).unwrap();
    vfs.advance_clock(AGE + 1);
    w.set_stable(200);
    w.set_safe(200);
    w.read_horizon().unwrap();
    assert_eq!(r.pin_safe(None, r.now()).unwrap(), 200);
    assert!(r.pin_valid(200));
    assert_eq!(w.read_horizon().unwrap(), 200);
}

#[test]
fn pin_without_a_safe_lsn_is_refused_and_publishes_nothing() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(100);
    // A fresh writer publishes no safe LSN until it says so.
    assert!(matches!(r.pin_safe(None, r.now()), Err(Error::Conflict(_))));
    assert_eq!(read_word(&r), NONE);
    assert_eq!(w.read_horizon().unwrap(), 100);
}

#[test]
fn pin_is_refused_when_a_horizon_is_above_the_safe_lsn() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(200);
    w.set_safe(100);
    // Nothing holds a snapshot, so the purge horizon moves up to the stable LSN.
    assert_eq!(w.purge_horizon().unwrap(), 200);
    assert!(matches!(r.pin_safe(None, r.now()), Err(Error::Conflict(_))));
    assert_eq!(
        read_word(&r),
        NONE,
        "a refused pin must leave the words as they were"
    );
}

#[test]
fn held_pin_does_not_move_when_a_newer_safe_lsn_is_taken() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(100);
    w.set_safe(100);
    let first = r.pin_safe(None, r.now()).unwrap();
    w.set_stable(200);
    w.set_safe(200);
    assert_eq!(r.pin_safe(Some(first), r.now()).unwrap(), 200);
    assert_eq!(
        read_word(&r),
        100,
        "the pin stays at the oldest snapshot held"
    );
    assert_eq!(w.read_horizon().unwrap(), 100);
}

/// The held path of `pin_safe`: a process that already holds a pin takes a snapshot at the
/// safe LSN without touching its words, and refuses a safe LSN that is below the pin it holds.
#[test]
fn held_pin_accepts_a_safe_lsn_equal_to_the_pin() {
    let vfs = SimVfs::new();
    let w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(100);
    w.set_safe(100);
    let held = r.pin_safe(None, r.now()).unwrap();
    assert_eq!(r.pin_safe(Some(held), r.now()).unwrap(), 100);
    assert_eq!(read_word(&r), 100, "the held pin must stay where it was");
}

#[test]
fn held_pin_refuses_a_safe_lsn_below_the_pin_and_keeps_the_pin() {
    let vfs = SimVfs::new();
    let w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(100);
    w.set_safe(100);
    let held = r.pin_safe(None, r.now()).unwrap();
    // No writer moves the safe LSN below a durable snapshot in a normal run, so the safe LSN is
    // set below the pin directly to reach the guard.
    w.set_safe(50);
    assert!(matches!(
        r.pin_safe(Some(held), r.now()),
        Err(Error::Conflict(_))
    ));
    assert_eq!(read_word(&r), 100, "a refused held pin must keep the pin");
    assert!(r.pin_valid(100));
}

#[test]
fn held_pin_is_not_revived_once_the_writer_expires_it() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(50);
    w.set_safe(50);
    let held = r.pin_safe(None, r.now()).unwrap();
    vfs.advance_clock(AGE + 1);
    w.read_horizon().unwrap();
    assert_eq!(read_word(&r), EXPIRED);
    // The held path returns the safe LSN, and its caller checks the pin before it uses it. The
    // path itself must not publish the pin again.
    let _ = r.pin_safe(Some(held), r.now());
    assert_eq!(
        read_word(&r),
        EXPIRED,
        "the held path revived a pin the writer expired"
    );
    assert!(!r.pin_valid(held));
}

#[test]
fn move_pin_refuses_a_pin_the_writer_expired() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(50);
    w.set_safe(50);
    r.pin_safe(None, r.now()).unwrap();
    vfs.advance_clock(AGE + 1);
    w.read_horizon().unwrap();
    assert!(
        !r.move_pin(50, 60, r.now()),
        "an expired pin must not be revived"
    );
    assert_eq!(read_word(&r), EXPIRED);
}

#[test]
fn horizon_never_passes_the_stable_lsn() {
    let vfs = SimVfs::new();
    let mut w = attach(&vfs).unwrap();
    let r = attach(&vfs).unwrap();
    w.set_stable(10);
    // A snapshot begun after the last commit is above the stable LSN; the horizon
    // stays at the stable LSN, which is equivalent because nothing commits in between.
    r.publish_snapshot(20);
    assert_eq!(w.purge_horizon().unwrap(), 10);
}

/// Snapshots on read-only handles that are taken only at a safe point, and several snapshots
/// on one handle. Each handle is a process: they share one simulated disk.
mod safe_snapshots {
    use std::collections::BTreeMap;

    use crate::btree::BTree;
    use roomdb_common::{Error, Vfs, VfsFile};
    use roomdb_sim::SimVfs;

    const PAGE: u32 = 4096;
    const CACHE: usize = 16;
    /// Keys in the multi-snapshot test: enough to split the root.
    const N: u32 = 400;
    /// The age limit the expiry test uses: one simulated second.
    const AGE: u64 = 1_000_000_000;

    fn key(i: u32) -> Vec<u8> {
        i.to_be_bytes().to_vec()
    }

    fn value(i: u32, generation: u8) -> Vec<u8> {
        vec![generation; 24 + (i as usize % 40)]
    }

    /// Every key below `keys` that the snapshot `s` reads, with its value.
    fn read_all(r: &mut BTree<SimVfs>, s: u64, keys: u32) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let mut out = BTreeMap::new();
        for i in 0..keys {
            if let Some(v) = r.get(s, &key(i)).unwrap() {
                out.insert(key(i), v);
            }
        }
        out
    }

    /// The whole data file, as it lies on the simulated disk.
    fn data_file(vfs: &SimVfs) -> Vec<u8> {
        let file = vfs.open("db").unwrap();
        let mut bytes = vec![0u8; file.size().unwrap() as usize];
        file.read_at(&mut bytes, 0).unwrap();
        bytes
    }

    /// Writer and reader on one disk, with `x` and `y` both 0 and committed.
    fn writer_with_x_and_y(vfs: &SimVfs) -> BTree<SimVfs> {
        let mut w = BTree::create(vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"x", b"0").unwrap();
        w.put(t, b"y", b"0").unwrap();
        w.commit(t).unwrap();
        w
    }

    /// Fekete's read-only anomaly. T2 reads x and writes y and stays open. T3 writes x and
    /// commits. A reader that snapshotted now would see x = 1 and y = 0, which no serial order
    /// of T2 and T3 produces: T2 read the old x, so T2 precedes T3, yet the reader sees T3 and
    /// not T2. The snapshot is refused while T2 is open, and after T2 ends it is serializable.
    #[test]
    fn fekete_anomaly_is_refused_while_the_writer_is_open() {
        let vfs = SimVfs::new();
        let mut w = writer_with_x_and_y(&vfs);
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();

        let t2 = w.begin().unwrap();
        assert_eq!(w.get(t2, b"x").unwrap(), Some(b"0".to_vec()));
        w.put(t2, b"y", b"1").unwrap();
        let t3 = w.begin().unwrap();
        w.put(t3, b"x", b"1").unwrap();
        w.commit(t3).unwrap();

        assert!(matches!(r.begin_snapshot(), Err(Error::Conflict(_))));

        w.rollback(t2).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"x").unwrap(), Some(b"1".to_vec()));
        assert_eq!(r.get(s, b"y").unwrap(), Some(b"0".to_vec()));
        r.commit(s).unwrap();
    }

    /// The same schedule with T2 committing instead of rolling back. Once T2 has ended, the
    /// reader sees both writers' changes.
    #[test]
    fn after_the_writer_commits_the_reader_sees_both_writes() {
        let vfs = SimVfs::new();
        let mut w = writer_with_x_and_y(&vfs);
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();

        let t2 = w.begin().unwrap();
        assert_eq!(w.get(t2, b"x").unwrap(), Some(b"0".to_vec()));
        w.put(t2, b"y", b"1").unwrap();
        let t3 = w.begin().unwrap();
        w.put(t3, b"x", b"1").unwrap();
        w.commit(t3).unwrap();
        assert!(matches!(r.begin_snapshot(), Err(Error::Conflict(_))));

        w.commit(t2).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"x").unwrap(), Some(b"1".to_vec()));
        assert_eq!(r.get(s, b"y").unwrap(), Some(b"1".to_vec()));
        r.commit(s).unwrap();
    }

    /// A snapshot is taken only when no write transaction is open. The writer's rolled-back
    /// change is never visible.
    #[test]
    fn a_snapshot_needs_a_moment_with_no_write_transaction() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();

        let t = w.begin().unwrap();
        w.put(t, b"a", b"1").unwrap();
        assert!(matches!(r.begin_snapshot(), Err(Error::Conflict(_))));
        w.commit(t).unwrap();

        let t = w.begin().unwrap();
        w.put(t, b"a", b"2").unwrap();
        assert!(matches!(r.begin_snapshot(), Err(Error::Conflict(_))));
        w.rollback(t).unwrap();

        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"a").unwrap(), Some(b"1".to_vec()));
        r.commit(s).unwrap();
    }

    /// Snapshots the writer process takes for itself are read-only and do not hold readers back.
    #[test]
    fn writer_side_snapshots_do_not_block_readers() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"a", b"1").unwrap();
        w.commit(t).unwrap();

        let ws = w.begin_snapshot().unwrap();
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"a").unwrap(), Some(b"1".to_vec()));
        r.commit(s).unwrap();
        w.commit(ws).unwrap();
    }

    /// A writer that exits with a transaction open leaves no safe snapshot until the next open,
    /// which recovers the database and publishes one.
    #[test]
    fn a_writer_that_exits_mid_transaction_blocks_snapshots_until_the_next_open() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"k", b"v").unwrap();
        drop(w);

        assert!(matches!(r.begin_snapshot(), Err(Error::Conflict(_))));
        let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"k").unwrap(), None);
        r.commit(s).unwrap();
        w.check().unwrap();
    }

    /// Two snapshots open on one handle, with a root split between them. Each keeps its own
    /// state. Ending the newer one leaves the older readable, and so does ending one of two
    /// snapshots at the same LSN.
    #[test]
    fn several_snapshots_on_one_handle_each_keep_their_own_state() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        for i in 0..5 {
            w.put(t, &key(i), &value(i, 1)).unwrap();
        }
        w.commit(t).unwrap();
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s1 = r.begin_snapshot().unwrap();

        let t = w.begin().unwrap();
        for i in 0..5 {
            w.put(t, &key(i), &value(i, 2)).unwrap();
        }
        for i in 5..N {
            w.put(t, &key(i), &value(i, 2)).unwrap();
        }
        w.commit(t).unwrap();
        let s2 = r.begin_snapshot().unwrap();
        assert_ne!(s1, s2);
        // Nothing was written after s2 began, so this checkpoint's position is s2's LSN. The
        // older snapshot must hold it back.
        w.checkpoint().unwrap();

        let old: BTreeMap<Vec<u8>, Vec<u8>> = (0..5).map(|i| (key(i), value(i, 1))).collect();
        let new: BTreeMap<Vec<u8>, Vec<u8>> = (0..N).map(|i| (key(i), value(i, 2))).collect();
        assert_eq!(read_all(&mut r, s1, N), old);
        assert_eq!(read_all(&mut r, s2, N), new);
        assert_eq!(read_all(&mut r, s1, N), old);

        // The writer changes the tree again while both snapshots are open. The batch rewrites
        // the first five keys and adds keys past N, which splits the tree further. Then a
        // checkpoint runs, which the older snapshot holds back.
        let t = w.begin().unwrap();
        for i in 0..5 {
            w.put(t, &key(i), &value(i, 3)).unwrap();
        }
        for i in N..N + 150 {
            w.put(t, &key(i), &value(i, 3)).unwrap();
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        assert_eq!(
            read_all(&mut r, s1, N + 150),
            old,
            "a later write showed in the older snapshot"
        );
        assert_eq!(
            read_all(&mut r, s2, N + 150),
            new,
            "a later write showed in the newer snapshot"
        );

        r.commit(s2).unwrap();
        assert_eq!(
            read_all(&mut r, s1, N),
            old,
            "ending the newer snapshot disturbed the older"
        );

        // Taken after the batch, so these see the writer's latest state: keys 0..5 and the keys
        // past N at generation 3, and the rest at generation 2.
        let latest: BTreeMap<Vec<u8>, Vec<u8>> = (0..N + 150)
            .map(|i| {
                let generation = if !(5..N).contains(&i) { 3 } else { 2 };
                (key(i), value(i, generation))
            })
            .collect();
        let a = r.begin_snapshot().unwrap();
        let b = r.begin_snapshot().unwrap();
        assert_eq!(a, b, "snapshots at one LSN share an id");
        r.commit(a).unwrap();
        assert_eq!(read_all(&mut r, b, N + 150), latest);
        assert_eq!(read_all(&mut r, s1, N + 150), old);
        r.commit(b).unwrap();
        r.commit(s1).unwrap();
        w.check().unwrap();
    }

    /// A checkpoint writes no data page while an older snapshot is open, and the snapshot still
    /// reads its old values. Once it ends, the next checkpoint writes the new data.
    #[test]
    fn checkpoint_is_held_back_by_an_older_snapshot_and_proceeds_after_it() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        const K: u32 = 200;
        let t = w.begin().unwrap();
        for i in 0..K {
            w.put(t, &key(i), &value(i, 1)).unwrap();
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let t = w.begin().unwrap();
        for i in 0..K {
            w.put(t, &key(i), &value(i, 2)).unwrap();
        }
        w.commit(t).unwrap();
        let before = data_file(&vfs);

        w.checkpoint().unwrap();
        assert!(
            data_file(&vfs) == before,
            "a checkpoint wrote data pages while an older snapshot was open"
        );
        let old: BTreeMap<Vec<u8>, Vec<u8>> = (0..K).map(|i| (key(i), value(i, 1))).collect();
        assert_eq!(read_all(&mut r, s, K), old);
        r.commit(s).unwrap();

        w.checkpoint().unwrap();
        assert!(
            data_file(&vfs) != before,
            "the checkpoint did not proceed after the snapshot ended"
        );
        let s = r.begin_snapshot().unwrap();
        let new: BTreeMap<Vec<u8>, Vec<u8>> = (0..K).map(|i| (key(i), value(i, 2))).collect();
        assert_eq!(read_all(&mut r, s, K), new);
        r.commit(s).unwrap();
    }

    /// Purge with a cross-process reader pinned. The purge horizon must be the reader's
    /// snapshot while it is pinned, and the stable LSN after it ends. Reading the values alone
    /// would not show the horizon: the reader rebuilds its pages from the log below its LSN, so
    /// purge's later records are invisible to it either way.
    #[test]
    fn purge_horizon_is_the_pinned_readers_snapshot() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        for i in 0..100 {
            w.put(t, &key(i), &value(i, 1)).unwrap();
        }
        w.commit(t).unwrap();
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let before = read_all(&mut r, s, 100);

        let t = w.begin().unwrap();
        for i in 0..100 {
            w.put(t, &key(i), &value(i, 2)).unwrap();
        }
        w.commit(t).unwrap();
        let stable = w.log_end();

        assert_eq!(w.purge_horizon().unwrap(), s);
        w.purge().unwrap();
        assert_eq!(w.purge_horizon().unwrap(), s);
        assert_eq!(
            read_all(&mut r, s, 100),
            before,
            "purge changed what the pinned reader sees"
        );

        r.commit(s).unwrap();
        assert_eq!(w.purge_horizon().unwrap(), stable);
        w.check().unwrap();
    }

    /// The writer expires the handle's shared pin. Every snapshot the handle holds then fails
    /// with `SnapshotTooOld`, until each holder ends. A new snapshot cannot reuse an LSN that
    /// an expired holder still has open.
    #[test]
    fn expiry_ends_every_snapshot_the_handle_holds() {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, "db", PAGE, CACHE, AGE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, &key(0), &value(0, 1)).unwrap();
        w.commit(t).unwrap();
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s1 = r.begin_snapshot().unwrap();

        let t = w.begin().unwrap();
        w.put(t, &key(0), &value(0, 2)).unwrap();
        w.commit(t).unwrap();
        let s2 = r.begin_snapshot().unwrap();

        vfs.advance_clock(AGE + 1);
        w.checkpoint().unwrap();

        assert!(matches!(r.get(s1, &key(0)), Err(Error::SnapshotTooOld)));
        assert!(matches!(r.get(s2, &key(0)), Err(Error::SnapshotTooOld)));
        // Nothing was committed after s2, so a new snapshot would reuse its LSN. Refused.
        assert!(matches!(r.begin_snapshot(), Err(Error::SnapshotTooOld)));
        assert!(matches!(r.commit(s1), Err(Error::SnapshotTooOld)));
        r.rollback(s2).unwrap();

        let s3 = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s3, &key(0)).unwrap(), Some(value(0, 2)));
        r.commit(s3).unwrap();
    }
}

/// Names the database a child process holds a slot on. Set only in the child.
const CHILD_PATH_VAR: &str = "ROOMDB_COORD_CHILD_PATH";

/// The child side of `killed_process_releases_its_slot_to_the_probe_and_claim`. It attaches a
/// reader to the database named by `CHILD_PATH_VAR`, publishes a purge snapshot at LSN 100,
/// prints `READY`, and parks until the parent kills it. Without the variable it does nothing, so
/// an ordinary test run passes it at once.
#[test]
fn child_holds_a_slot_until_killed() {
    let Ok(path) = std::env::var(CHILD_PATH_VAR) else {
        return;
    };
    let coord = Coord::attach_reader(&OsVfs, &path).unwrap();
    coord.publish_snapshot(100);
    println!("READY");
    loop {
        std::thread::park();
    }
}

/// A process that is killed runs no drop code, so its snapshot word stays in the shared region
/// and its slot lock goes with the process. This runs real processes over `OsVfs`. While a child
/// holds a snapshot in its slot, the parent's probe reports the slot live and the snapshot holds
/// the purge horizon back. After the parent kills and reaps the child, the probe reports the slot
/// free, the horizon moves past the dead snapshot, and the next attach claims the same slot.
#[test]
fn killed_process_releases_its_slot_to_the_probe_and_claim() {
    let dir = roomdb_testutil::TempDir::new().unwrap();
    let path = dir.path().join("db.roomdb");
    let p = path.to_str().unwrap();
    let mut w = Coord::attach(&OsVfs, p, crate::btree::DEFAULT_MAX_TRANSACTION_AGE_NANOS).unwrap();
    w.set_stable(100);
    // The parent holds slot 0, so the child claims the next free slot.
    let child_slot = 1;

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "coord::tests::child_holds_a_slot_until_killed",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_PATH_VAR, p)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

    // Run the checks under catch_unwind, so a failed assertion still kills and reaps the child
    // before the panic continues. A parked child would otherwise outlive the test.
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        // libtest may print the test name on the same line as READY.
        loop {
            let line = lines.next().expect("child exited before READY").unwrap();
            if line.contains("READY") {
                break;
            }
        }

        w.set_stable(200);
        assert!(
            w.is_live(child_slot).unwrap(),
            "a running child's slot must probe as live"
        );
        assert_eq!(
            w.purge_horizon().unwrap(),
            100,
            "a live child's snapshot must hold the horizon back"
        );

        child.kill().unwrap();
        child.wait().unwrap();

        assert!(
            !w.is_live(child_slot).unwrap(),
            "a killed child's slot must probe as free"
        );
        assert_eq!(
            w.purge_horizon().unwrap(),
            200,
            "a killed child's snapshot must not hold the horizon back"
        );
        let claimed = Coord::attach_reader(&OsVfs, p).unwrap();
        assert_eq!(
            claimed.slot, child_slot,
            "the next process must claim the slot the killed child freed"
        );
    }));

    let _ = child.kill();
    let _ = child.wait();
    if let Err(panic) = outcome {
        panic::resume_unwind(panic);
    }
}

mod os_backend {
    use crate::os_vfs::OsVfs;

    #[test]
    fn coordination_is_shared_between_open_handles() {
        use crate::coord::Coord;
        let dir = roomdb_testutil::TempDir::new().unwrap();
        let path = dir.path().join("db.roomdb");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        // Two attachments in one process are two open files, so they are two processes
        // as far as flock and the shared mapping are concerned.
        let age = crate::btree::DEFAULT_MAX_TRANSACTION_AGE_NANOS;
        let mut writer = Coord::attach(&vfs, p, age).unwrap();
        let reader = Coord::attach(&vfs, p, age).unwrap();
        writer.set_stable(100);
        reader.publish_snapshot(100);
        writer.set_stable(200);
        assert_eq!(writer.purge_horizon().unwrap(), 100);
        reader.clear_snapshot();
        assert_eq!(writer.purge_horizon().unwrap(), 200);
    }
}

#[test]
fn data_written_above_the_safe_lsn_refuses_a_pin_until_the_safe_lsn_moves() {
    let vfs = SimVfs::new();
    let w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(100);
    w.set_safe(100);
    // A checkpoint has flushed pages up to log position 200 while the safe LSN is still 100.
    w.note_data_written(200);
    assert!(matches!(r.pin_safe(None, r.now()), Err(Error::Conflict(_))));
    // A refused pin publishes nothing.
    assert_eq!(read_word(&r), NONE);
    // The writer's next quiescent point publishes a safe LSN at or above the data written.
    w.set_stable(200);
    w.set_safe(200);
    assert_eq!(r.pin_safe(None, r.now()).unwrap(), 200);
}

#[test]
fn data_written_never_moves_down() {
    let vfs = SimVfs::new();
    let w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(150);
    w.set_safe(150);
    w.note_data_written(200);
    w.note_data_written(100);
    assert!(matches!(r.pin_safe(None, r.now()), Err(Error::Conflict(_))));
}

#[test]
fn data_written_survives_a_writer_restart() {
    let vfs = SimVfs::new();
    let w = attach(&vfs).unwrap();
    w.note_data_written(200);
    drop(w);
    // A new writer attaches to the same region. Its safe LSN is still below the data written
    // by the old one, which is the case a reader holding an old safe LSN can reach.
    let w = attach(&vfs).unwrap();
    let r = attach_reader(&vfs).unwrap();
    w.set_stable(100);
    w.set_safe(100);
    assert!(matches!(r.pin_safe(None, r.now()), Err(Error::Conflict(_))));
}
