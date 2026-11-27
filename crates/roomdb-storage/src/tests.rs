//! Storage tests, including the crash suite: committed data survives every crash,
//! uncommitted data never does, and interleaved transactions never disturb each other.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use roomdb_common::{Error, LockMode, Rng, Vfs, VfsFile};
use roomdb_sim::{CrashMode, SimVfs, SplitMix64};

use crate::tuple::TupleHeader;
use crate::{BTree, TxnId};

const PATH: &str = "db";
const PAGE: u32 = 4096;
const SLOTS: usize = 3;
/// Stands in for a transaction id that is not open. The engine must reject it.
const DEAD: TxnId = u64::MAX;

fn model_entries(model: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<(Vec<u8>, Vec<u8>)> {
    model.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// How a crash treats unsynced writes.
#[derive(Debug, Clone, Copy)]
enum Pick {
    Drop,
    Keep(u64),
    Torn(u64),
}

impl Pick {
    fn mode(self) -> CrashMode {
        match self {
            Pick::Drop => CrashMode::DropUnsynced,
            Pick::Keep(s) => CrashMode::KeepRandom(s),
            Pick::Torn(s) => CrashMode::Torn(s),
        }
    }
}

#[derive(Debug, Clone)]
enum Op {
    /// Starts a transaction in a slot. Ignored if the slot is busy.
    Begin(usize),
    Commit(usize),
    Rollback(usize),
    Put(usize, Vec<u8>, Vec<u8>),
    Delete(usize, Vec<u8>),
    Get(usize, Vec<u8>),
    Checkpoint,
    Crash(Pick),
    Reopen,
    Check,
}

fn key() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        9 => prop::collection::vec(prop::sample::select(vec![b'a', b'b', b'c', 0u8, 0xFFu8]), 0..=12),
        1 => prop::collection::vec(any::<u8>(), 0..=512),
    ]
}

fn value() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 0..=1024)
}

fn pick() -> impl Strategy<Value = Pick> {
    prop_oneof![
        Just(Pick::Drop),
        any::<u64>().prop_map(Pick::Keep),
        any::<u64>().prop_map(Pick::Torn),
    ]
}

fn slot() -> impl Strategy<Value = usize> {
    0..SLOTS
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => slot().prop_map(Op::Begin),
        3 => slot().prop_map(Op::Commit),
        2 => slot().prop_map(Op::Rollback),
        10 => (slot(), key(), value()).prop_map(|(s, k, v)| Op::Put(s, k, v)),
        3 => (slot(), key()).prop_map(|(s, k)| Op::Delete(s, k)),
        2 => (slot(), key()).prop_map(|(s, k)| Op::Get(s, k)),
        1 => Just(Op::Checkpoint),
        2 => pick().prop_map(Op::Crash),
        1 => Just(Op::Reopen),
        1 => Just(Op::Check),
    ]
}

/// Model state for one open transaction. `touched` is every key it has written, which it
/// locks. `snapshot` is the committed state when it began, which it reads for other keys.
#[derive(Debug, Default)]
struct SlotModel {
    id: Option<TxnId>,
    touched: BTreeSet<Vec<u8>>,
    snapshot: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// Forgets a transaction the tree has rolled back, and reverts the keys it wrote to their
/// committed values. Used on rollback and on any conflict the lock model does not predict.
fn revert_slot(
    slot: &mut SlotModel,
    committed: &BTreeMap<Vec<u8>, Vec<u8>>,
    live: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    locks: &mut BTreeMap<Vec<u8>, usize>,
) {
    for k in std::mem::take(&mut slot.touched) {
        match committed.get(&k) {
            Some(v) => {
                live.insert(k.clone(), v.clone());
            }
            None => {
                live.remove(&k);
            }
        }
        locks.remove(&k);
    }
    slot.id = None;
    slot.snapshot.clear();
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 300, ..ProptestConfig::default() })]

    /// Model. `committed` is what must survive any crash. `live` is what the tree
    /// shows now. Each key is locked by one open transaction, so a key's live value
    /// is either the committed value or the value written by its lock holder.
    #[test]
    fn interleaved_transactions_are_isolated_and_durable(
        ops in prop::collection::vec(op(), 1..300),
        cache in 2usize..=8,
    ) {
        let vfs = SimVfs::new();
        let mut tree = Some(BTree::create(&vfs, PATH, PAGE, cache).unwrap());
        let mut committed: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut live = committed.clone();
        let mut slots: Vec<SlotModel> = (0..SLOTS).map(|_| SlotModel::default()).collect();
        let mut locks: BTreeMap<Vec<u8>, usize> = BTreeMap::new();

        for op in ops {
            match op {
                Op::Begin(s) => {
                    if slots[s].id.is_none() {
                        slots[s].id = Some(tree.as_mut().unwrap().begin().unwrap());
                        slots[s].snapshot = committed.clone();
                    }
                }
                Op::Commit(s) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(tree.as_mut().unwrap().commit(DEAD), Err(Error::NoTransaction)));
                        continue;
                    };
                    match tree.as_mut().unwrap().commit(id) {
                        Ok(()) => {
                            for k in std::mem::take(&mut slots[s].touched) {
                                match live.get(&k) {
                                    Some(v) => { committed.insert(k.clone(), v.clone()); }
                                    None => { committed.remove(&k); }
                                }
                                locks.remove(&k);
                            }
                            slots[s].id = None;
                            slots[s].snapshot.clear();
                        }
                        // Refused by the serializability check, which already rolled it back.
                        Err(Error::Conflict(_)) => revert_slot(&mut slots[s], &committed, &mut live, &mut locks),
                        Err(e) => panic!("commit failed: {e}"),
                    }
                }
                Op::Rollback(s) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(tree.as_mut().unwrap().rollback(DEAD), Err(Error::NoTransaction)));
                        continue;
                    };
                    tree.as_mut().unwrap().rollback(id).unwrap();
                    revert_slot(&mut slots[s], &committed, &mut live, &mut locks);
                }
                Op::Put(s, k, v) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(tree.as_mut().unwrap().put(DEAD, &k, &v), Err(Error::NoTransaction)));
                        continue;
                    };
                    let blocked = locks.get(&k).is_some_and(|&owner| owner != s);
                    match tree.as_mut().unwrap().put(id, &k, &v) {
                        Ok(()) if !blocked => {
                            live.insert(k.clone(), v);
                            locks.insert(k.clone(), s);
                            slots[s].touched.insert(k);
                        }
                        Err(Error::Conflict(_)) if blocked => {}
                        // Not a lock: first committer or the serializability check refused it.
                        // The transaction is doomed, and the owner rolls it back.
                        Err(Error::Conflict(_)) => {
                            slots[s].touched.insert(k);
                            tree.as_mut().unwrap().rollback(id).unwrap();
                            revert_slot(&mut slots[s], &committed, &mut live, &mut locks);
                        }
                        other => panic!("put: unexpected {other:?} (blocked by another owner: {blocked})"),
                    }
                }
                Op::Delete(s, k) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(tree.as_mut().unwrap().delete(DEAD, &k), Err(Error::NoTransaction)));
                        continue;
                    };
                    let blocked = locks.get(&k).is_some_and(|&owner| owner != s);
                    match tree.as_mut().unwrap().delete(id, &k) {
                        Err(Error::Conflict(_)) if blocked => {}
                        Ok(present) if !blocked => {
                            let view = if slots[s].touched.contains(&k) {
                                live.contains_key(&k)
                            } else {
                                slots[s].snapshot.contains_key(&k)
                            };
                            prop_assert_eq!(present, view);
                            if present {
                                live.remove(&k);
                            }
                            locks.insert(k.clone(), s);
                            slots[s].touched.insert(k);
                        }
                        Err(Error::Conflict(_)) => {
                            slots[s].touched.insert(k);
                            tree.as_mut().unwrap().rollback(id).unwrap();
                            revert_slot(&mut slots[s], &committed, &mut live, &mut locks);
                        }
                        other => panic!("delete: unexpected {other:?} (blocked by another owner: {blocked})"),
                    }
                }
                Op::Get(s, k) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(tree.as_mut().unwrap().get(DEAD, &k), Err(Error::NoTransaction)));
                        continue;
                    };
                    match tree.as_mut().unwrap().get(id, &k) {
                        Ok(got) => {
                            // Reads see the transaction's own writes, and otherwise its snapshot.
                            let expected = if slots[s].touched.contains(&k) {
                                live.get(&k)
                            } else {
                                slots[s].snapshot.get(&k)
                            };
                            prop_assert_eq!(got, expected.cloned());
                        }
                        Err(Error::Conflict(_)) => {
                            tree.as_mut().unwrap().rollback(id).unwrap();
                            revert_slot(&mut slots[s], &committed, &mut live, &mut locks);
                        }
                        Err(e) => panic!("get failed: {e}"),
                    }
                }
                Op::Checkpoint => {
                    tree.as_mut().unwrap().checkpoint().unwrap();
                }
                Op::Crash(p) => {
                    tree.take();
                    vfs.crash(p.mode());
                    tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                    live = committed.clone();
                    slots = (0..SLOTS).map(|_| SlotModel::default()).collect();
                    locks.clear();
                    let t = tree.as_mut().unwrap();
                    t.check().unwrap();
                    prop_assert_eq!(t.entries().unwrap(), model_entries(&committed));
                }
                Op::Reopen => {
                    // A clean close with transactions still open: their records are in
                    // the log, so recovery must undo them.
                    tree.take();
                    tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                    live = committed.clone();
                    slots = (0..SLOTS).map(|_| SlotModel::default()).collect();
                    locks.clear();
                    let t = tree.as_mut().unwrap();
                    t.check().unwrap();
                    prop_assert_eq!(t.entries().unwrap(), model_entries(&committed));
                }
                Op::Check => {
                    let t = tree.as_mut().unwrap();
                    t.check().unwrap();
                    prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
                }
            }
        }

        // Finish: the tree must show exactly the live state, and a crash must keep the committed state.
        let t = tree.as_mut().unwrap();
        t.check().unwrap();
        prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
    }
}

#[test]
fn rollback_of_one_transaction_leaves_neighbours_in_the_same_pages_intact() {
    // Keys share leaves, so byte-level undo would corrupt the neighbour. Logical undo must not.
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let a = tree.begin().unwrap();
    let b = tree.begin().unwrap();
    for i in 0..60u32 {
        if i % 2 == 0 {
            tree.put(a, &i.to_be_bytes(), &[1u8; 30]).unwrap();
        } else {
            tree.put(b, &i.to_be_bytes(), &[2u8; 30]).unwrap();
        }
    }
    tree.rollback(a).unwrap();
    tree.commit(b).unwrap();
    tree.check().unwrap();
    let entries = tree.entries().unwrap();
    let expected: Vec<(Vec<u8>, Vec<u8>)> = (0..60u32)
        .filter(|i| i % 2 == 1)
        .map(|i| (i.to_be_bytes().to_vec(), vec![2u8; 30]))
        .collect();
    assert_eq!(entries, expected);
}

#[test]
fn writes_lock_keys_and_reads_see_the_snapshot() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let a = tree.begin().unwrap();
    let b = tree.begin().unwrap();
    tree.put(a, b"k", b"1").unwrap();
    // Reads take no lock: b sees the state it began with, not a's uncommitted write.
    assert_eq!(tree.get(b, b"k").unwrap(), None);
    // Writes do take the lock.
    assert!(matches!(tree.put(b, b"k", b"2"), Err(Error::Conflict(_))));
    tree.commit(a).unwrap();
    // b began before a committed, so it still does not see the write.
    assert_eq!(tree.get(b, b"k").unwrap(), None);
    tree.commit(b).unwrap();
    let c = tree.begin().unwrap();
    assert_eq!(tree.get(c, b"k").unwrap(), Some(b"1".to_vec()));
    tree.commit(c).unwrap();
}

/// Serializable snapshot isolation: the anomalies it must refuse, and the ones it must allow.
mod serializable {
    use crate::btree::BTree;
    use roomdb_common::Error;
    use roomdb_sim::SimVfs;

    const PAGE: u32 = 4096;

    /// Write skew: each transaction reads both keys, then writes one of them. Under plain
    /// snapshot isolation both would commit, and no serial order gives that result.
    #[test]
    fn write_skew_is_refused() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        let setup = tree.begin().unwrap();
        tree.put(setup, b"a", b"1").unwrap();
        tree.put(setup, b"b", b"1").unwrap();
        tree.commit(setup).unwrap();

        let t1 = tree.begin().unwrap();
        let t2 = tree.begin().unwrap();
        for t in [t1, t2] {
            assert_eq!(tree.get(t, b"a").unwrap(), Some(b"1".to_vec()));
            assert_eq!(tree.get(t, b"b").unwrap(), Some(b"1".to_vec()));
        }
        tree.put(t1, b"a", b"0").unwrap();
        assert!(
            matches!(tree.put(t2, b"b", b"0"), Err(Error::Conflict(_))),
            "the second writer must be refused"
        );
        tree.rollback(t2).unwrap();
        tree.commit(t1).unwrap();

        let check = tree.begin_snapshot().unwrap();
        assert_eq!(tree.get(check, b"a").unwrap(), Some(b"0".to_vec()));
        assert_eq!(tree.get(check, b"b").unwrap(), Some(b"1".to_vec()));
        tree.commit(check).unwrap();
    }

    /// Transactions that touch disjoint keys have no dependency between them, so both commit.
    #[test]
    fn disjoint_transactions_both_commit() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        let t1 = tree.begin().unwrap();
        let t2 = tree.begin().unwrap();
        assert_eq!(tree.get(t1, b"a").unwrap(), None);
        assert_eq!(tree.get(t2, b"c").unwrap(), None);
        tree.put(t1, b"b", b"1").unwrap();
        tree.put(t2, b"d", b"2").unwrap();
        tree.commit(t1).unwrap();
        tree.commit(t2).unwrap();
    }

    /// First committer wins: a write to a key that changed after the transaction began is refused.
    #[test]
    fn first_committer_wins() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        let t1 = tree.begin().unwrap();
        let t2 = tree.begin().unwrap();
        tree.put(t2, b"k", b"second").unwrap();
        tree.commit(t2).unwrap();
        assert!(matches!(
            tree.put(t1, b"k", b"first"),
            Err(Error::Conflict(_))
        ));
        tree.rollback(t1).unwrap();
        let check = tree.begin().unwrap();
        assert_eq!(tree.get(check, b"k").unwrap(), Some(b"second".to_vec()));
        tree.commit(check).unwrap();
    }

    /// A read that skips a version written before the read began is a dependency too. Here
    /// `r` reads `x` at its old value after `w` wrote and committed it, then writes `y`, which
    /// `w` read. Each must serialize before the other, so `r`'s write is refused.
    #[test]
    fn reading_an_overwritten_version_is_a_dependency() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        let setup = tree.begin().unwrap();
        tree.put(setup, b"x", b"0").unwrap();
        tree.put(setup, b"y", b"0").unwrap();
        tree.commit(setup).unwrap();

        let w = tree.begin().unwrap();
        assert_eq!(tree.get(w, b"y").unwrap(), Some(b"0".to_vec()));
        let r = tree.begin().unwrap();
        tree.put(w, b"x", b"1").unwrap();
        tree.commit(w).unwrap();
        assert_eq!(tree.get(r, b"x").unwrap(), Some(b"0".to_vec()));
        assert!(
            matches!(tree.put(r, b"y", b"1"), Err(Error::Conflict(_))),
            "the reader's write must be refused"
        );
        tree.rollback(r).unwrap();
    }

    /// Committed transactions that nothing overlaps are forgotten, so tracking stays small.
    #[test]
    fn dependency_tracking_is_pruned_after_commits() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        for i in 0..500u32 {
            let t = tree.begin().unwrap();
            assert_eq!(tree.get(t, &i.to_be_bytes()).unwrap(), None);
            tree.put(t, &i.to_be_bytes(), b"v").unwrap();
            tree.commit(t).unwrap();
        }
        assert!(
            tree.ssi_tracked() <= 2,
            "tracking holds {} transactions",
            tree.ssi_tracked()
        );
    }
}

#[test]
fn uncommitted_changes_written_by_a_checkpoint_are_undone_after_a_crash() {
    for seed in 0..20 {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 4).unwrap();
        let t = tree.begin().unwrap();
        tree.put(t, b"kept", b"1").unwrap();
        tree.commit(t).unwrap();

        let t = tree.begin().unwrap();
        tree.put(t, b"lost", b"2").unwrap();
        tree.delete(t, b"kept").unwrap();
        // Checkpoint writes the open transaction's changes into the data file.
        tree.checkpoint().unwrap();
        drop(tree);
        vfs.crash(CrashMode::Torn(seed));

        let mut tree = BTree::open(&vfs, PATH, 4).unwrap();
        tree.check().unwrap();
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"kept".to_vec(), b"1".to_vec())],
            "seed {seed}"
        );
    }
}

#[test]
fn committed_data_survives_torn_page_writes() {
    // Small cache, so eviction writes pages without syncing them. A crash then tears
    // some of those writes. Full page images in the log must repair them.
    for seed in 0..50 {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 2).unwrap();
        let mut expected = BTreeMap::new();
        for batch in 0..6u32 {
            let t = tree.begin().unwrap();
            for i in 0..80u32 {
                let k = (batch * 80 + i).to_be_bytes().to_vec();
                let v = vec![(i % 251) as u8; 200];
                tree.put(t, &k, &v).unwrap();
                expected.insert(k, v);
            }
            tree.commit(t).unwrap();
            if batch == 2 {
                tree.checkpoint().unwrap();
            }
        }
        // An unfinished transaction that touches many pages, then a crash.
        let t = tree.begin().unwrap();
        for i in 0..80u32 {
            tree.put(t, &(i * 3).to_be_bytes(), &[0xEE; 100]).unwrap();
        }
        drop(tree);
        vfs.crash(CrashMode::Torn(seed));

        let mut tree = BTree::open(&vfs, PATH, 2).unwrap();
        tree.check().unwrap();
        assert_eq!(
            tree.entries().unwrap(),
            model_entries(&expected),
            "seed {seed}"
        );
    }
}

#[test]
fn thirty_thousand_keys_split_delete_and_survive_crash() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 32).unwrap();
    let n = 30_000u32;

    let mut order: Vec<u32> = (0..n).collect();
    let mut rng = SplitMix64::new(42);
    for i in (1..order.len()).rev() {
        let j = (rng.next_u64() % (i as u64 + 1)) as usize;
        order.swap(i, j);
    }

    for chunk in order.chunks(1000) {
        let t = tree.begin().unwrap();
        for &k in chunk {
            tree.put(t, &k.to_be_bytes(), &[k as u8; 40]).unwrap();
        }
        tree.commit(t).unwrap();
    }
    tree.check().unwrap();
    tree.checkpoint().unwrap();
    drop(tree);

    let mut tree = BTree::open(&vfs, PATH, 32).unwrap();
    tree.check().unwrap();
    assert_eq!(tree.entries().unwrap().len(), n as usize);
    let t = tree.begin().unwrap();
    assert_eq!(
        tree.get(t, &12_345u32.to_be_bytes()).unwrap(),
        Some(vec![12_345u32 as u8; 40])
    );
    tree.commit(t).unwrap();

    let evens: Vec<u32> = order.iter().copied().filter(|k| k % 2 == 0).collect();
    let odds: Vec<u32> = order.iter().copied().filter(|k| k % 2 == 1).collect();
    for chunk in evens.chunks(1000).chain(odds.chunks(1000)) {
        let t = tree.begin().unwrap();
        for &k in chunk {
            assert!(tree.delete(t, &k.to_be_bytes()).unwrap());
        }
        tree.commit(t).unwrap();
    }
    tree.check().unwrap();
    assert!(tree.entries().unwrap().is_empty());

    drop(tree);
    vfs.crash(CrashMode::Torn(7));
    let mut tree = BTree::open(&vfs, PATH, 32).unwrap();
    tree.check().unwrap();
    assert!(tree.entries().unwrap().is_empty());
}

#[test]
fn writes_need_a_transaction_and_ids_are_checked() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    assert!(matches!(
        tree.put(DEAD, b"k", b"v"),
        Err(Error::NoTransaction)
    ));
    let t = tree.begin().unwrap();
    let u = tree.begin().unwrap();
    assert_ne!(t, u, "transaction ids must be unique");
    tree.put(t, b"k", b"v").unwrap();
    tree.commit(t).unwrap();
    assert!(matches!(tree.commit(t), Err(Error::NoTransaction)));
    tree.rollback(u).unwrap();
    let reader = tree.begin().unwrap();
    assert_eq!(tree.get(reader, b"k").unwrap(), Some(b"v".to_vec()));
}

#[test]
fn limits_and_page_sizes_are_enforced() {
    let vfs = SimVfs::new();
    assert!(matches!(
        BTree::create(&vfs, "a", 3000, 8),
        Err(Error::BadPageSize(3000))
    ));
    assert!(matches!(
        BTree::create(&vfs, "b", 1 << 17, 8),
        Err(Error::BadPageSize(_))
    ));

    let mut tree = BTree::create(&vfs, "c", PAGE, 8).unwrap();
    assert_eq!(tree.max_key_len(), 512);
    assert_eq!(tree.max_value_len(), 1024);
    let t = tree.begin().unwrap();
    assert!(matches!(
        tree.put(t, &[0u8; 513], b"v"),
        Err(Error::KeyTooLarge { len: 513, max: 512 })
    ));
    assert!(matches!(
        tree.put(t, b"k", &[0u8; 1025]),
        Err(Error::ValueTooLarge {
            len: 1025,
            max: 1024
        })
    ));
    tree.put(t, &[0u8; 512], &[0u8; 1024]).unwrap();
    tree.commit(t).unwrap();
    tree.check().unwrap();
}

#[test]
fn creating_over_an_existing_file_fails() {
    let vfs = SimVfs::new();
    BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    assert!(BTree::create(&vfs, PATH, PAGE, 8).is_err());
}

#[allow(clippy::disallowed_methods)]
mod os_backend {
    use super::*;
    use crate::os::OsVfs;

    #[test]
    fn monotonic_clock_is_shared_and_never_goes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clock.room");
        std::fs::write(&path, b"x").unwrap();
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        let a = vfs.open(p).unwrap();
        let b = vfs.open(p).unwrap();
        let first = a.monotonic_nanos();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let second = b.monotonic_nanos();
        assert!(
            second >= first + 4_000_000,
            "clock did not advance: {first} -> {second}"
        );
    }

    #[test]
    fn coordination_is_shared_between_open_handles() {
        use crate::coord::Coord;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.room");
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

    #[test]
    fn round_trips_through_the_real_file_system() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.room");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, 8192, 16).unwrap();
            let t = tree.begin().unwrap();
            for i in 0..2000u32 {
                tree.put(t, &i.to_be_bytes(), &[i as u8; 64]).unwrap();
            }
            tree.commit(t).unwrap();
            tree.checkpoint().unwrap();
        }
        let mut tree = BTree::open(&vfs, p, 16).unwrap();
        tree.check().unwrap();
        assert_eq!(tree.entries().unwrap().len(), 2000);
        let t = tree.begin().unwrap();
        assert_eq!(
            tree.get(t, &7u32.to_be_bytes()).unwrap(),
            Some(vec![7u8; 64])
        );
        tree.commit(t).unwrap();
    }

    #[test]
    fn committed_work_survives_reopen_without_a_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.room");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, PAGE, 8).unwrap();
            let t = tree.begin().unwrap();
            tree.put(t, b"k", b"v").unwrap();
            tree.commit(t).unwrap();
        }
        let mut tree = BTree::open(&vfs, p, 8).unwrap();
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"k".to_vec(), b"v".to_vec())]
        );
    }

    #[test]
    fn corrupted_page_is_reported_not_returned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.room");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, PAGE, 8).unwrap();
            let t = tree.begin().unwrap();
            tree.put(t, b"k", b"v").unwrap();
            tree.commit(t).unwrap();
            tree.checkpoint().unwrap();
        }
        // Page 1 is the root leaf and starts at offset `PAGE`. Flip one bit in its body.
        // The checkpoint is recent, so recovery does not rewrite page 1 from the log.
        let mut bytes = std::fs::read(p).unwrap();
        bytes[PAGE as usize + 40] ^= 0x01;
        std::fs::write(p, bytes).unwrap();

        let mut tree = BTree::open(&vfs, p, 8).unwrap();
        let t = tree.begin().unwrap();
        assert!(matches!(tree.get(t, b"k"), Err(Error::Corrupt(_))));
    }
}

mod tuple_headers {
    use super::*;

    #[test]
    fn each_write_records_its_transaction_and_reads_return_payloads() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let a = tree.begin().unwrap();
        tree.put(a, b"k", b"first").unwrap();
        tree.commit(a).unwrap();
        assert_eq!(tree.writer_of(b"k").unwrap(), Some(a));

        let b = tree.begin().unwrap();
        tree.put(b, b"k", b"second").unwrap();
        assert_eq!(tree.writer_of(b"k").unwrap(), Some(b));
        tree.commit(b).unwrap();
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"k".to_vec(), b"second".to_vec())]
        );
        assert_eq!(tree.writer_of(b"absent").unwrap(), None);
    }

    #[test]
    fn largest_entries_still_split_into_pages() {
        // Header adds 17 bytes per entry. Two largest entries (key 512, value 1024,
        // header 17) must still fit one page after a split, so inserts keep working.
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 4).unwrap();
        let t = tree.begin().unwrap();
        for i in 0..60u32 {
            let mut k = vec![0u8; 512];
            k[..4].copy_from_slice(&i.to_be_bytes());
            tree.put(t, &k, &[i as u8; 1024]).unwrap();
        }
        tree.commit(t).unwrap();
        tree.check().unwrap();
        assert_eq!(tree.entries().unwrap().len(), 60);
    }
}

mod version_store {
    use super::*;

    fn payloads(chain: &[(TupleHeader, Vec<u8>)]) -> Vec<(TxnId, bool, Vec<u8>)> {
        chain
            .iter()
            .map(|(h, p)| (h.writer, h.tombstone, p.clone()))
            .collect()
    }

    #[test]
    fn updates_and_deletes_keep_older_versions_reachable() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t1 = tree.begin().unwrap();
        tree.put(t1, b"k", b"v1").unwrap();
        tree.commit(t1).unwrap();
        let t2 = tree.begin().unwrap();
        tree.put(t2, b"k", b"v2").unwrap();
        tree.commit(t2).unwrap();
        let t3 = tree.begin().unwrap();
        assert!(tree.delete(t3, b"k").unwrap());
        tree.commit(t3).unwrap();

        // A tombstone is the newest version; the key reads as absent.
        assert_eq!(tree.entries().unwrap(), vec![]);
        let chain = tree.version_chain(b"k").unwrap();
        assert_eq!(
            payloads(&chain),
            vec![
                (t3, true, vec![]),
                (t2, false, b"v2".to_vec()),
                (t1, false, b"v1".to_vec()),
            ]
        );
        assert_eq!(
            chain.last().unwrap().0.undo,
            0,
            "oldest version ends the chain"
        );
    }

    #[test]
    fn rolling_back_a_delete_restores_the_exact_version() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t1 = tree.begin().unwrap();
        tree.put(t1, b"k", b"v1").unwrap();
        tree.commit(t1).unwrap();
        let before = tree.version_chain(b"k").unwrap();

        let t2 = tree.begin().unwrap();
        assert!(tree.delete(t2, b"k").unwrap());
        tree.rollback(t2).unwrap();

        assert_eq!(tree.version_chain(b"k").unwrap(), before);
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"k".to_vec(), b"v1".to_vec())]
        );
    }

    #[test]
    fn deleting_twice_or_an_absent_key_writes_nothing() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        assert!(!tree.delete(t, b"never").unwrap());
        tree.put(t, b"k", b"v").unwrap();
        assert!(tree.delete(t, b"k").unwrap());
        assert!(!tree.delete(t, b"k").unwrap());
        tree.commit(t).unwrap();
        assert_eq!(tree.version_chain(b"k").unwrap().len(), 2);
    }

    #[test]
    fn long_histories_span_many_undo_pages_and_survive_a_crash() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        for round in 0..200u32 {
            let t = tree.begin().unwrap();
            tree.put(t, b"hot", &vec![(round % 251) as u8; 900])
                .unwrap();
            tree.commit(t).unwrap();
        }
        let chain = tree.version_chain(b"hot").unwrap();
        assert_eq!(chain.len(), 200, "every update kept its predecessor");
        assert_eq!(chain[0].1, vec![199u8; 900]);
        assert_eq!(chain[199].1, vec![0u8; 900]);
        tree.check().unwrap();

        drop(tree);
        vfs.crash(CrashMode::Torn(11));
        let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
        tree.check().unwrap();
        assert_eq!(tree.version_chain(b"hot").unwrap().len(), 200);
    }
}

#[test]
fn regression_rollback_interrupted_by_a_torn_crash_keeps_the_free_list_sound() {
    // Found by the interleaved model. The rollback's header change was torn off the
    // log, so recovery undid it and then re-ran the inverse, which must see the
    // restored header rather than its own stale copy.
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let a = tree.begin().unwrap();
    let b = tree.begin().unwrap();
    tree.put(b, &[b'a'; 12], &vec![7u8; 925]).unwrap();
    tree.commit(a).unwrap();
    tree.rollback(b).unwrap();
    drop(tree);
    vfs.crash(CrashMode::Torn(4664057492497843698));
    let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
    tree.check().unwrap();
    assert!(tree.entries().unwrap().is_empty());
}

mod snapshot_oracle {
    use super::*;

    const WRITERS: usize = 2;
    const READERS: usize = 2;

    #[derive(Debug, Clone)]
    enum SOp {
        WBegin(usize),
        WPut(usize, Vec<u8>, Vec<u8>),
        WDelete(usize, Vec<u8>),
        WCommit(usize),
        WRollback(usize),
        RBegin(usize),
        RGet(usize, Vec<u8>),
        RPut(usize, Vec<u8>, Vec<u8>),
        RCommit(usize),
        Checkpoint,
        Purge,
        Crash(Pick),
        Reopen,
    }

    /// Every key the generator can produce.
    fn all_keys() -> Vec<Vec<u8>> {
        let alphabet = *b"abc";
        let mut keys = Vec::new();
        for len in 1..=3usize {
            for n in 0..alphabet.len().pow(len as u32) {
                keys.push(
                    (0..len)
                        .map(|i| alphabet[(n / alphabet.len().pow(i as u32)) % alphabet.len()])
                        .collect(),
                );
            }
        }
        keys
    }

    fn skey() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(prop::sample::select(vec![b'a', b'b', b'c']), 1..=3)
    }

    fn sop() -> impl Strategy<Value = SOp> {
        let w = 0..WRITERS;
        let r = 0..READERS;
        prop_oneof![
            2 => w.clone().prop_map(SOp::WBegin),
            6 => (w.clone(), skey(), prop::collection::vec(any::<u8>(), 0..=40))
                .prop_map(|(i, k, v)| SOp::WPut(i, k, v)),
            2 => (w.clone(), skey()).prop_map(|(i, k)| SOp::WDelete(i, k)),
            3 => w.clone().prop_map(SOp::WCommit),
            1 => w.prop_map(SOp::WRollback),
            2 => r.clone().prop_map(SOp::RBegin),
            4 => (r.clone(), skey()).prop_map(|(i, k)| SOp::RGet(i, k)),
            1 => (r.clone(), skey(), Just(vec![1u8])).prop_map(|(i, k, v)| SOp::RPut(i, k, v)),
            2 => r.prop_map(SOp::RCommit),
            1 => Just(SOp::Checkpoint),
            2 => Just(SOp::Purge),
            1 => pick().prop_map(SOp::Crash),
            1 => Just(SOp::Reopen),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 300, ..ProptestConfig::default() })]

        /// Model. Writers behave as in the interleaved model. A snapshot reader must
        /// see the committed state as it was when it began, whatever happens after.
        #[test]
        fn snapshot_readers_see_exactly_the_state_committed_when_they_began(
            ops in prop::collection::vec(sop(), 1..250),
            cache in 2usize..=6,
        ) {
            let vfs = SimVfs::new();
            let mut tree = Some(BTree::create(&vfs, PATH, PAGE, cache).unwrap());
            let mut committed: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            let mut live = committed.clone();
            let mut writers: Vec<SlotModel> = (0..WRITERS).map(|_| SlotModel::default()).collect();
            let mut locks: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
            type Snapshot = BTreeMap<Vec<u8>, Vec<u8>>;
            let mut readers: Vec<Option<(TxnId, Snapshot)>> = (0..READERS).map(|_| None).collect();

            for op in ops {
                match op {
                    SOp::WBegin(w) => {
                        if writers[w].id.is_none() {
                            writers[w].id = Some(tree.as_mut().unwrap().begin().unwrap());
                            writers[w].snapshot = committed.clone();
                        }
                    }
                    SOp::WPut(w, k, v) => {
                        let Some(id) = writers[w].id else {
                            prop_assert!(matches!(tree.as_mut().unwrap().put(DEAD, &k, &v), Err(Error::NoTransaction)));
                            continue;
                        };
                        let blocked = locks.get(&k).is_some_and(|&o| o != w);
                        match tree.as_mut().unwrap().put(id, &k, &v) {
                            Ok(()) if !blocked => {
                                live.insert(k.clone(), v);
                                locks.insert(k.clone(), w);
                                writers[w].touched.insert(k);
                            }
                            Err(Error::Conflict(_)) if blocked => {}
                            Err(Error::Conflict(_)) => {
                                writers[w].touched.insert(k);
                                tree.as_mut().unwrap().rollback(id).unwrap();
                                revert_slot(&mut writers[w], &committed, &mut live, &mut locks);
                            }
                            other => panic!("writer put: unexpected {other:?} (blocked: {blocked})"),
                        }
                    }
                    SOp::WDelete(w, k) => {
                        let Some(id) = writers[w].id else {
                            prop_assert!(matches!(tree.as_mut().unwrap().delete(DEAD, &k), Err(Error::NoTransaction)));
                            continue;
                        };
                        let blocked = locks.get(&k).is_some_and(|&o| o != w);
                        match tree.as_mut().unwrap().delete(id, &k) {
                            Err(Error::Conflict(_)) if blocked => {}
                            Ok(present) if !blocked => {
                                let view = if writers[w].touched.contains(&k) {
                                    live.contains_key(&k)
                                } else {
                                    writers[w].snapshot.contains_key(&k)
                                };
                                prop_assert_eq!(present, view);
                                if present {
                                    live.remove(&k);
                                }
                                locks.insert(k.clone(), w);
                                writers[w].touched.insert(k);
                            }
                            Err(Error::Conflict(_)) => {
                                writers[w].touched.insert(k);
                                tree.as_mut().unwrap().rollback(id).unwrap();
                                revert_slot(&mut writers[w], &committed, &mut live, &mut locks);
                            }
                            other => panic!("writer delete: unexpected {other:?} (blocked: {blocked})"),
                        }
                    }
                    SOp::WCommit(w) => {
                        let Some(id) = writers[w].id else {
                            prop_assert!(matches!(tree.as_mut().unwrap().commit(DEAD), Err(Error::NoTransaction)));
                            continue;
                        };
                        match tree.as_mut().unwrap().commit(id) {
                            Ok(()) => {
                                for k in std::mem::take(&mut writers[w].touched) {
                                    match live.get(&k) {
                                        Some(v) => { committed.insert(k.clone(), v.clone()); }
                                        None => { committed.remove(&k); }
                                    }
                                    locks.remove(&k);
                                }
                                writers[w].id = None;
                                writers[w].snapshot.clear();
                            }
                            Err(Error::Conflict(_)) => revert_slot(&mut writers[w], &committed, &mut live, &mut locks),
                            Err(e) => panic!("writer commit failed: {e}"),
                        }
                    }
                    SOp::WRollback(w) => {
                        let Some(id) = writers[w].id else {
                            prop_assert!(matches!(tree.as_mut().unwrap().rollback(DEAD), Err(Error::NoTransaction)));
                            continue;
                        };
                        tree.as_mut().unwrap().rollback(id).unwrap();
                        revert_slot(&mut writers[w], &committed, &mut live, &mut locks);
                    }
                    SOp::RBegin(r) => {
                        if readers[r].is_none() {
                            let id = tree.as_mut().unwrap().begin_snapshot().unwrap();
                            readers[r] = Some((id, committed.clone()));
                        }
                    }
                    SOp::RGet(r, k) => {
                        match readers[r].clone() {
                            None => {
                                prop_assert!(matches!(tree.as_mut().unwrap().get(DEAD, &k), Err(Error::NoTransaction)));
                            }
                            Some((id, snap)) => match tree.as_mut().unwrap().get(id, &k) {
                                Ok(got) => prop_assert_eq!(got, snap.get(&k).cloned()),
                                // A snapshot can be refused too, when it completes a dependency
                                // cycle. It is rolled back, and the reader is gone.
                                Err(Error::Conflict(_)) => {
                                    tree.as_mut().unwrap().rollback(id).unwrap();
                                    readers[r] = None;
                                }
                                Err(e) => panic!("reader get failed: {e}"),
                            },
                        }
                    }
                    SOp::RPut(r, k, v) => {
                        let id = readers[r].as_ref().map_or(DEAD, |(id, _)| *id);
                        let res = tree.as_mut().unwrap().put(id, &k, &v);
                        if readers[r].is_some() {
                            prop_assert!(matches!(res, Err(Error::ReadOnlyTransaction)));
                        } else {
                            prop_assert!(matches!(res, Err(Error::NoTransaction)));
                        }
                    }
                    SOp::RCommit(r) => {
                        let id = readers[r].as_ref().map_or(DEAD, |(id, _)| *id);
                        let res = tree.as_mut().unwrap().commit(id);
                        if readers[r].take().is_some() {
                            match res {
                                Ok(()) | Err(Error::Conflict(_)) => {}
                                Err(e) => panic!("reader commit failed: {e}"),
                            }
                        } else {
                            prop_assert!(matches!(res, Err(Error::NoTransaction)));
                        }
                    }
                    SOp::Checkpoint => {
                        tree.as_mut().unwrap().checkpoint().unwrap();
                    }
                    SOp::Purge => {
                        // Purge must not change what any open reader sees. Check every key
                        // in the key space for every reader, not just the ones generated.
                        tree.as_mut().unwrap().purge().unwrap();
                        tree.as_mut().unwrap().check().unwrap();
                        for reader in readers.iter_mut() {
                            let Some((id, snap)) = reader.clone() else { continue };
                            for key in all_keys() {
                                match tree.as_mut().unwrap().get(id, &key) {
                                    Ok(got) => prop_assert_eq!(got, snap.get(&key).cloned()),
                                    Err(Error::Conflict(_)) => {
                                        tree.as_mut().unwrap().rollback(id).unwrap();
                                        *reader = None;
                                        break;
                                    }
                                    Err(e) => panic!("reader get after purge failed: {e}"),
                                }
                            }
                        }
                    }
                    SOp::Crash(p) => {
                        tree.take();
                        vfs.crash(p.mode());
                        tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                        live = committed.clone();
                        writers = (0..WRITERS).map(|_| SlotModel::default()).collect();
                        readers = (0..READERS).map(|_| None).collect();
                        locks.clear();
                        let t = tree.as_mut().unwrap();
                        t.check().unwrap();
                        prop_assert_eq!(t.entries().unwrap(), model_entries(&committed));
                    }
                    SOp::Reopen => {
                        tree.take();
                        tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                        live = committed.clone();
                        writers = (0..WRITERS).map(|_| SlotModel::default()).collect();
                        readers = (0..READERS).map(|_| None).collect();
                        locks.clear();
                        let t = tree.as_mut().unwrap();
                        t.check().unwrap();
                        prop_assert_eq!(t.entries().unwrap(), model_entries(&committed));
                    }
                }
            }
            let t = tree.as_mut().unwrap();
            t.check().unwrap();
            prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
        }
    }

    #[test]
    fn a_snapshot_keeps_its_view_while_a_writer_commits_over_it() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 4).unwrap();
        let w = tree.begin().unwrap();
        tree.put(w, b"k", b"old").unwrap();
        tree.commit(w).unwrap();

        let reader = tree.begin_snapshot().unwrap();
        let w2 = tree.begin().unwrap();
        tree.put(w2, b"k", b"new").unwrap();
        // The reader is not blocked by the writer's lock, and sees the old value.
        assert_eq!(tree.get(reader, b"k").unwrap(), Some(b"old".to_vec()));
        tree.commit(w2).unwrap();
        assert_eq!(tree.get(reader, b"k").unwrap(), Some(b"old".to_vec()));
        tree.commit(reader).unwrap();

        let later = tree.begin_snapshot().unwrap();
        assert_eq!(tree.get(later, b"k").unwrap(), Some(b"new".to_vec()));
        tree.commit(later).unwrap();
    }

    #[test]
    fn uncommitted_writes_are_invisible_to_snapshots_and_survive_a_crash_correctly() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 4).unwrap();
        let w = tree.begin().unwrap();
        tree.put(w, b"k", b"draft").unwrap();
        let reader = tree.begin_snapshot().unwrap();
        assert_eq!(tree.get(reader, b"k").unwrap(), None);
        tree.checkpoint().unwrap();
        drop(tree);
        vfs.crash(CrashMode::Torn(3));
        let mut tree = BTree::open(&vfs, PATH, 4).unwrap();
        tree.check().unwrap();
        assert!(tree.entries().unwrap().is_empty());
        let r = tree.begin_snapshot().unwrap();
        assert_eq!(tree.get(r, b"k").unwrap(), None);
    }
}

mod purge {
    use super::*;
    use crate::tuple::TupleHeader;

    fn chain_len(tree: &mut BTree<SimVfs>, key: &[u8]) -> usize {
        tree.version_chain(key).unwrap().len()
    }

    #[test]
    fn purge_reclaims_superseded_versions_and_their_undo_pages() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        for round in 0..200u32 {
            let t = tree.begin().unwrap();
            tree.put(t, b"hot", &vec![(round % 251) as u8; 900])
                .unwrap();
            tree.commit(t).unwrap();
        }
        assert_eq!(chain_len(&mut tree, b"hot"), 200);
        let stats = tree.purge().unwrap();
        assert_eq!(stats.versions_cut, 199);
        assert!(stats.undo_pages_freed > 0);
        assert_eq!(chain_len(&mut tree, b"hot"), 1);
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"hot".to_vec(), vec![199u8; 900])]
        );
        tree.check().unwrap();

        // Purge is durable: after a torn crash the state is the same.
        tree.checkpoint().unwrap();
        drop(tree);
        vfs.crash(CrashMode::Torn(5));
        let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
        tree.check().unwrap();
        assert_eq!(chain_len(&mut tree, b"hot"), 1);
        // Purging again finds no versions to reclaim. Reopening rebuilt the commit
        // table from the whole log, so this purge forgets those entries.
        let again = tree.purge().unwrap();
        assert_eq!(
            (
                again.versions_cut,
                again.keys_removed,
                again.undo_pages_freed
            ),
            (0, 0, 0)
        );
        assert_eq!(tree.commit_table_len(), 0);
    }

    #[test]
    fn purge_keeps_the_versions_an_open_snapshot_needs() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        tree.put(t, b"k", b"v1").unwrap();
        tree.commit(t).unwrap();
        let snapshot = tree.begin_snapshot().unwrap();
        for v in ["v2", "v3", "v4", "v5"] {
            let t = tree.begin().unwrap();
            tree.put(t, b"k", v.as_bytes()).unwrap();
            tree.commit(t).unwrap();
        }
        tree.purge().unwrap();
        assert_eq!(tree.get(snapshot, b"k").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(chain_len(&mut tree, b"k"), 2, "v1 and v5 remain");
        tree.check().unwrap();

        tree.commit(snapshot).unwrap();
        tree.purge().unwrap();
        assert_eq!(chain_len(&mut tree, b"k"), 1);
        tree.check().unwrap();
    }

    #[test]
    fn tombstones_go_once_everyone_sees_the_delete_and_wait_for_older_snapshots() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        tree.put(t, b"k", b"v1").unwrap();
        tree.commit(t).unwrap();

        let snapshot = tree.begin_snapshot().unwrap();
        let t = tree.begin().unwrap();
        tree.delete(t, b"k").unwrap();
        tree.commit(t).unwrap();
        assert_eq!(
            tree.purge().unwrap().keys_removed,
            0,
            "snapshot still needs v1"
        );
        assert_eq!(tree.get(snapshot, b"k").unwrap(), Some(b"v1".to_vec()));

        tree.commit(snapshot).unwrap();
        let stats = tree.purge().unwrap();
        assert_eq!(stats.keys_removed, 1);
        assert!(tree.version_chain(b"k").unwrap().is_empty());
        assert!(tree.entries().unwrap().is_empty());
        tree.check().unwrap();
    }

    #[test]
    fn keys_locked_by_an_open_transaction_keep_their_chains_so_it_can_roll_back() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        for v in ["a", "b", "c"] {
            let t = tree.begin().unwrap();
            tree.put(t, b"k", v.as_bytes()).unwrap();
            tree.commit(t).unwrap();
        }
        let writer = tree.begin().unwrap();
        tree.put(writer, b"k", b"draft").unwrap();
        let before: Vec<(TupleHeader, Vec<u8>)> = tree.version_chain(b"k").unwrap();
        let stats = tree.purge().unwrap();
        assert_eq!(stats.versions_cut, 0);
        assert_eq!(tree.version_chain(b"k").unwrap(), before);

        tree.rollback(writer).unwrap();
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"k".to_vec(), b"c".to_vec())]
        );
        tree.check().unwrap();
    }
}

mod commit_table {
    use super::*;

    #[test]
    fn purge_forgets_commits_that_no_version_refers_to() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        for i in 0..200u32 {
            let t = tree.begin().unwrap();
            tree.put(t, &i.to_be_bytes(), b"v").unwrap();
            tree.commit(t).unwrap();
        }
        assert!(tree.commit_table_len() >= 200);
        let stats = tree.purge().unwrap();
        assert!(stats.commits_forgotten >= 200);
        assert_eq!(
            tree.commit_table_len(),
            0,
            "every value is frozen, so no writer is needed"
        );
        assert_eq!(tree.entries().unwrap().len(), 200);
        tree.check().unwrap();
    }

    #[test]
    fn writers_of_keys_still_locked_stay_in_the_table() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        tree.put(t, b"k", b"committed").unwrap();
        tree.commit(t).unwrap();
        let writer = tree.begin().unwrap();
        tree.put(writer, b"k", b"draft").unwrap();
        tree.purge().unwrap();
        // The locked key keeps its chain, so the committed writer it refers to must stay known.
        assert_eq!(tree.commit_table_len(), 1);
        tree.rollback(writer).unwrap();
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"k".to_vec(), b"committed".to_vec())]
        );
        tree.check().unwrap();
    }

    #[test]
    fn reopening_rebuilds_commits_and_purge_trims_them_again() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        for i in 0..50u32 {
            let t = tree.begin().unwrap();
            tree.put(t, &i.to_be_bytes(), b"v").unwrap();
            tree.commit(t).unwrap();
        }
        tree.purge().unwrap();
        drop(tree);
        let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
        assert!(tree.commit_table_len() > 0, "rebuilt from the log");
        tree.purge().unwrap();
        assert_eq!(tree.commit_table_len(), 0);
        assert_eq!(tree.entries().unwrap().len(), 50);
        tree.check().unwrap();
    }
}

mod write_lease {
    use super::*;

    #[test]
    fn a_second_writer_is_refused_until_the_first_lets_go() {
        let vfs = SimVfs::new();
        let first = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        assert!(matches!(BTree::open(&vfs, PATH, 8), Err(Error::Locked)));
        drop(first);
        let second = BTree::open(&vfs, PATH, 8);
        assert!(second.is_ok());
    }

    #[test]
    fn a_crashed_writer_releases_the_lease() {
        let vfs = SimVfs::new();
        let mut first = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = first.begin().unwrap();
        first.put(t, b"k", b"v").unwrap();
        first.commit(t).unwrap();
        // The process dies without closing anything: keep the handle, then crash.
        std::mem::forget(first);
        vfs.crash(CrashMode::DropUnsynced);
        let mut second = BTree::open(&vfs, PATH, 8).unwrap();
        assert_eq!(
            second.entries().unwrap(),
            vec![(b"k".to_vec(), b"v".to_vec())]
        );
    }

    #[test]
    fn the_lease_is_taken_before_recovery_touches_the_files() {
        // A refused open must not change the database, even one with work to recover.
        let vfs = SimVfs::new();
        let mut first = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = first.begin().unwrap();
        first.put(t, b"pending", b"v").unwrap();
        std::mem::forget(first);
        vfs.crash(CrashMode::DropUnsynced);
        // A stale writer holds the lease, so the second open must not recover.
        let holder = vfs.open(&format!("{PATH}-lock")).unwrap();
        let mut holder = holder;
        holder.lock(LockMode::Exclusive).unwrap();
        assert!(matches!(BTree::open(&vfs, PATH, 8), Err(Error::Locked)));
        holder.unlock().unwrap();
        drop(holder);
        let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
        assert!(tree.entries().unwrap().is_empty());
    }

    #[allow(clippy::disallowed_methods)]
    #[test]
    fn two_real_handles_on_one_lock_file_conflict_then_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.room");
        let p = path.to_str().unwrap();
        let vfs = crate::os::OsVfs;
        let first = BTree::create(&vfs, p, PAGE, 8).unwrap();
        assert!(matches!(BTree::open(&vfs, p, 8), Err(Error::Locked)));
        drop(first);
        assert!(BTree::open(&vfs, p, 8).is_ok());
    }
}

/// A read-only handle beside a writer, on one simulated disk. Each handle is a process.
mod reader {
    use std::collections::BTreeMap;

    use crate::btree::BTree;
    use roomdb_common::Error;
    use roomdb_sim::SimVfs;

    const PAGE: u32 = 4096;
    const CACHE: usize = 16;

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

    #[test]
    fn reader_sees_committed_data_and_nothing_later() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"a", b"1").unwrap();
        w.commit(t).unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"a").unwrap(), Some(b"1".to_vec()));

        let t = w.begin().unwrap();
        w.put(t, b"b", b"2").unwrap();
        w.commit(t).unwrap();
        assert_eq!(
            r.get(s, b"b").unwrap(),
            None,
            "later commit leaked into snapshot"
        );
        r.commit(s).unwrap();

        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"b").unwrap(), Some(b"2".to_vec()));
        r.commit(s).unwrap();
    }

    #[test]
    fn uncommitted_writes_are_invisible_to_readers() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"x", b"in flight").unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"x").unwrap(), None);
        r.commit(s).unwrap();

        w.commit(t).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"x").unwrap(), Some(b"in flight".to_vec()));
        r.commit(s).unwrap();
    }

    #[test]
    fn snapshot_stays_exact_while_the_writer_rewrites_and_checkpoints() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        const N: u32 = 1500;
        let t = w.begin().unwrap();
        for i in 0..N {
            w.put(t, &key(i), &value(i, 1)).unwrap();
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let before = read_all(&mut r, s, N);
        assert_eq!(before.len(), N as usize);

        // Big enough to force checkpoints between operations while the reader is pinned.
        let t = w.begin().unwrap();
        for i in 0..N {
            if i % 3 == 0 {
                assert!(w.delete(t, &key(i)).unwrap());
            } else {
                w.put(t, &key(i), &value(i, 2)).unwrap();
            }
        }
        for i in N..N + 500 {
            w.put(t, &key(i), &value(i, 2)).unwrap();
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();

        assert_eq!(
            read_all(&mut r, s, N + 500),
            before,
            "pinned snapshot changed under the writer"
        );
        r.commit(s).unwrap();

        // With no reader older than the checkpoint, the new state is what readers see.
        w.checkpoint().unwrap();
        let s = r.begin_snapshot().unwrap();
        let after = read_all(&mut r, s, N + 500);
        let expected: BTreeMap<Vec<u8>, Vec<u8>> = (0..N + 500)
            .filter(|i| *i >= N || i % 3 != 0)
            .map(|i| (key(i), value(i, 2)))
            .collect();
        assert_eq!(after, expected);
        r.commit(s).unwrap();
        w.check().unwrap();
    }

    #[test]
    fn purge_keeps_the_versions_a_pinned_reader_needs() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        const N: u32 = 400;
        let t = w.begin().unwrap();
        for i in 0..N {
            w.put(t, &key(i), &value(i, 1)).unwrap();
        }
        w.commit(t).unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let before = read_all(&mut r, s, N);

        let t = w.begin().unwrap();
        for i in 0..N {
            w.put(t, &key(i), &value(i, 2)).unwrap();
        }
        w.commit(t).unwrap();
        w.purge().unwrap();

        assert_eq!(
            read_all(&mut r, s, N),
            before,
            "purge removed a version in use"
        );
        r.commit(s).unwrap();
        w.purge().unwrap();
        w.check().unwrap();
    }

    #[test]
    fn two_readers_each_see_their_own_snapshot() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"k", b"A").unwrap();
        w.commit(t).unwrap();

        let mut r1 = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s1 = r1.begin_snapshot().unwrap();

        let t = w.begin().unwrap();
        w.put(t, b"k", b"B").unwrap();
        w.commit(t).unwrap();

        let mut r2 = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s2 = r2.begin_snapshot().unwrap();
        assert_eq!(r1.get(s1, b"k").unwrap(), Some(b"A".to_vec()));
        assert_eq!(r2.get(s2, b"k").unwrap(), Some(b"B".to_vec()));
        r1.commit(s1).unwrap();
        r2.commit(s2).unwrap();
    }

    #[test]
    fn read_only_handle_refuses_every_write() {
        let vfs = SimVfs::new();
        let _w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        assert!(r.is_read_only());
        assert!(matches!(r.begin(), Err(Error::ReadOnlyDatabase)));
        assert!(matches!(r.checkpoint(), Err(Error::ReadOnlyDatabase)));
        assert!(matches!(r.purge(), Err(Error::ReadOnlyDatabase)));
        let s = r.begin_snapshot().unwrap();
        assert!(matches!(r.put(s, b"k", b"v"), Err(Error::ReadOnlyDatabase)));
        assert!(matches!(r.delete(s, b"k"), Err(Error::ReadOnlyDatabase)));
        assert!(matches!(r.begin_snapshot(), Err(Error::TransactionActive)));
        r.commit(s).unwrap();
    }

    #[test]
    fn reader_cannot_open_a_missing_database() {
        let vfs = SimVfs::new();
        assert!(BTree::open_read_only(&vfs, "missing", CACHE).is_err());
    }

    #[test]
    fn reader_follows_a_writer_that_reopens() {
        let vfs = SimVfs::new();
        {
            let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
            let t = w.begin().unwrap();
            w.put(t, b"first", b"1").unwrap();
            w.commit(t).unwrap();
        }
        let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"second", b"2").unwrap();
        w.commit(t).unwrap();
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"first").unwrap(), Some(b"1".to_vec()));
        assert_eq!(r.get(s, b"second").unwrap(), Some(b"2".to_vec()));
        r.commit(s).unwrap();
    }

    /// The age limit these tests use: one simulated second.
    const AGE: u64 = 1_000_000_000;

    #[test]
    fn expired_snapshot_ends_and_the_checkpoint_it_blocked_proceeds() {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, "db", PAGE, CACHE, AGE).unwrap();
        let t = w.begin().unwrap();
        for i in 0..200 {
            w.put(t, &key(i), &value(i, 1)).unwrap();
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, &key(0)).unwrap(), Some(value(0, 1)));

        vfs.advance_clock(AGE + 1);
        let t = w.begin().unwrap();
        for i in 0..200 {
            w.put(t, &key(i), &value(i, 2)).unwrap();
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();

        // The writer expired the pin, so the old snapshot cannot read any more.
        assert!(matches!(r.get(s, &key(0)), Err(Error::SnapshotTooOld)));
        // The expired snapshot has ended, so a new one reads the current state.
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, &key(0)).unwrap(), Some(value(0, 2)));
        r.commit(s).unwrap();
    }

    #[test]
    fn snapshot_within_the_limit_still_blocks_the_checkpoint() {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, "db", PAGE, CACHE, AGE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"k", &value(1, 1)).unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        vfs.advance_clock(AGE / 2);
        let t = w.begin().unwrap();
        w.put(t, b"k", &value(1, 2)).unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        assert_eq!(r.get(s, b"k").unwrap(), Some(value(1, 1)));
        r.commit(s).unwrap();
    }

    #[test]
    fn reader_age_limit_is_stored_in_the_database() {
        let vfs = SimVfs::new();
        {
            let w =
                BTree::create_with_max_transaction_age(&vfs, "db", PAGE, CACHE, 12_345).unwrap();
            assert_eq!(w.max_transaction_age_nanos(), 12_345);
        }
        let w = BTree::open(&vfs, "db", CACHE).unwrap();
        assert_eq!(w.max_transaction_age_nanos(), 12_345);
    }

    #[test]
    fn default_create_uses_ten_minutes() {
        let vfs = SimVfs::new();
        let w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        assert_eq!(w.max_transaction_age_nanos(), 10 * 60 * 1_000_000_000);
    }
}

/// The transaction age limit, for writers: their transactions and snapshots.
mod transaction_age {
    use crate::btree::BTree;
    use roomdb_common::Error;
    use roomdb_sim::SimVfs;

    const PAGE: u32 = 4096;
    const CACHE: usize = 16;
    const AGE: u64 = 1_000_000_000;

    #[test]
    fn expired_transaction_is_rolled_back_and_frees_its_keys() {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, "db", PAGE, CACHE, AGE).unwrap();
        let t1 = w.begin().unwrap();
        w.put(t1, b"a", b"lost").unwrap();

        vfs.advance_clock(AGE + 1);
        // Starting another transaction sweeps the stale one.
        let t2 = w.begin().unwrap();
        assert!(matches!(
            w.put(t1, b"b", b"x"),
            Err(Error::TransactionTooOld)
        ));
        assert!(matches!(w.commit(t1), Err(Error::TransactionTooOld)));

        // Its change to `a` was undone and its lock released, so t2 can take the key.
        w.put(t2, b"a", b"kept").unwrap();
        w.commit(t2).unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"a").unwrap(), Some(b"kept".to_vec()));
        assert_eq!(r.get(s, b"b").unwrap(), None);
        r.commit(s).unwrap();
        w.check().unwrap();
    }

    #[test]
    fn transaction_exactly_at_the_limit_still_commits() {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, "db", PAGE, CACHE, AGE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"k", b"v").unwrap();
        vfs.advance_clock(AGE);
        w.commit(t).unwrap();
    }

    #[test]
    fn rolling_back_an_expired_transaction_is_harmless() {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, "db", PAGE, CACHE, AGE).unwrap();
        let t = w.begin().unwrap();
        vfs.advance_clock(AGE + 1);
        let _next = w.begin().unwrap();
        w.rollback(t).unwrap();
    }

    #[test]
    fn expired_in_process_snapshot_stops_reading() {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, "db", PAGE, CACHE, AGE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"k", b"v").unwrap();
        w.commit(t).unwrap();

        let s = w.begin_snapshot().unwrap();
        vfs.advance_clock(AGE + 1);
        let _next = w.begin().unwrap();
        assert!(matches!(w.get(s, b"k"), Err(Error::TransactionTooOld)));
    }
}

/// Truncating the log at checkpoints: what is cut, and what must still work after it.
mod log_truncation {
    use crate::btree::BTree;
    use roomdb_sim::{CrashMode, SimVfs};

    const PAGE: u32 = 4096;
    const CACHE: usize = 16;

    #[test]
    fn checkpoint_truncates_the_log_and_recovery_still_works() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let base_before = w.log_base();
        for round in 0..20u32 {
            let t = w.begin().unwrap();
            for i in 0..50u32 {
                w.put(t, &(round * 50 + i).to_be_bytes(), &[round as u8; 32])
                    .unwrap();
            }
            w.commit(t).unwrap();
            w.checkpoint().unwrap();
        }
        assert!(
            w.log_base() > base_before,
            "checkpoints did not truncate the log"
        );
        let expected = w.entries().unwrap();
        drop(w);
        vfs.crash(CrashMode::DropUnsynced);
        let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), expected);
    }

    #[test]
    fn transaction_open_across_a_truncation_is_rolled_back_after_a_crash() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"loser", b"gone").unwrap();
        // The checkpoint truncates the log, but must keep the open transaction's records.
        w.checkpoint().unwrap();
        for i in 0..200u32 {
            let c = w.begin().unwrap();
            w.put(c, &i.to_be_bytes(), b"kept").unwrap();
            w.commit(c).unwrap();
        }
        w.checkpoint().unwrap();
        drop(w);
        vfs.crash(CrashMode::DropUnsynced);
        let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
        w.check().unwrap();
        assert_eq!(w.entries().unwrap().len(), 200);
    }

    #[test]
    fn reader_follows_the_log_across_a_truncation() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"before", b"1").unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"after", b"2").unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        // The commit of `before` is now below the log's base, so the reader must take its
        // status from the checkpoint.
        assert!(w.log_base() > 1);

        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"before").unwrap(), Some(b"1".to_vec()));
        assert_eq!(r.get(s, b"after").unwrap(), Some(b"2".to_vec()));
        r.commit(s).unwrap();
    }

    /// A checkpoint that fails after copying the log, before naming the copy, loses nothing:
    /// the old log is still the active one, whatever the crash does to the copy.
    #[test]
    fn crash_between_the_log_copy_and_the_control_write_loses_nothing() {
        for seed in 0..25u64 {
            let vfs = SimVfs::new();
            let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
            for round in 0..3u32 {
                let t = w.begin().unwrap();
                for i in 0..20u32 {
                    w.put(t, &(round * 20 + i).to_be_bytes(), &[round as u8; 40])
                        .unwrap();
                }
                w.commit(t).unwrap();
            }
            w.checkpoint().unwrap();
            let t = w.begin().unwrap();
            w.put(t, b"late", b"x").unwrap();
            w.commit(t).unwrap();
            let expected = w.entries().unwrap();

            w.fail_next_checkpoint_after_copy();
            assert!(w.checkpoint().is_err(), "the copy did not happen");
            drop(w);
            vfs.crash(CrashMode::Torn(seed));

            let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
            w.check().unwrap();
            assert_eq!(w.entries().unwrap(), expected, "seed {seed}");
            w.checkpoint().unwrap();
        }
    }

    /// The same failure without a crash: the writer carries on, and the next checkpoint
    /// copies the log again and names the copy.
    #[test]
    fn failed_checkpoint_is_retried_by_the_next_one() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"a", b"1").unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"b", b"2").unwrap();
        w.commit(t).unwrap();

        w.fail_next_checkpoint_after_copy();
        assert!(w.checkpoint().is_err());
        w.checkpoint().unwrap();
        let base = w.log_base();
        drop(w);
        let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
        // Opening checkpoints again, so the base can only have moved up.
        assert!(w.log_base() >= base);
        let s = w.begin_snapshot().unwrap();
        assert_eq!(w.get(s, b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(w.get(s, b"b").unwrap(), Some(b"2".to_vec()));
        w.commit(s).unwrap();
    }

    /// Truncation copies the live tail. Over a long run, the copies never exceed the bytes
    /// written: each copy costs no more than the span it cuts away, and those spans add up
    /// to the log's growth.
    #[test]
    fn log_copies_stay_within_the_bytes_written() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let start = w.log_end();
        let copied_before = crate::wal::copied_bytes();
        for round in 0..300u32 {
            let a = w.begin().unwrap();
            for i in 0..5u32 {
                w.put(a, &(round * 5 + i).to_be_bytes(), &[round as u8; 60])
                    .unwrap();
            }
            // Open across the checkpoint, so it holds the cut back.
            let b = w.begin().unwrap();
            w.commit(a).unwrap();
            w.checkpoint().unwrap();
            w.commit(b).unwrap();
        }
        let written = w.log_end() - start;
        let copied = crate::wal::copied_bytes() - copied_before;
        assert!(
            copied <= written,
            "copied {copied} bytes after writing {written}"
        );
    }

    /// The commit table would otherwise grow with every writer. Checkpoints purge once it is
    /// large, so the table, and the checkpoint records that carry it, stay small.
    #[test]
    fn commit_table_stays_bounded_across_checkpoints() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        for i in 0..6000u32 {
            let t = w.begin().unwrap();
            w.put(t, &i.to_be_bytes(), b"v").unwrap();
            w.commit(t).unwrap();
        }
        w.checkpoint().unwrap();
        // Without purge the table would hold all 6000. Purge runs once it passes the limit.
        assert!(
            w.commit_table_len() <= 4096,
            "commit table holds {}",
            w.commit_table_len()
        );
        assert_eq!(w.entries().unwrap().len(), 6000);
    }

    /// A transaction open from the start pins the cut at its first record. Checkpoints
    /// then have nothing to cut and copy nothing; the cost shows up as log growth instead,
    /// which the transaction age limit bounds.
    #[test]
    fn long_open_transaction_stops_copies_and_the_log_grows() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let held = w.begin().unwrap();
        let start = w.log_end();
        let copied_before = crate::wal::copied_bytes();
        for round in 0..100u32 {
            let t = w.begin().unwrap();
            for i in 0..5u32 {
                w.put(t, &(round * 5 + i).to_be_bytes(), &[round as u8; 60])
                    .unwrap();
            }
            w.commit(t).unwrap();
            w.checkpoint().unwrap();
        }
        assert_eq!(
            crate::wal::copied_bytes(),
            copied_before,
            "checkpoints copied the tail"
        );
        assert!(
            w.log_end() > start + 10_000,
            "the log should grow while the transaction is open"
        );
        w.rollback(held).unwrap();
        w.checkpoint().unwrap();
        assert!(
            w.log_base() > start,
            "the log is cut once the transaction ends"
        );
    }
}
