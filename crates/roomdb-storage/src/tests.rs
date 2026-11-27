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

/// The three isolation levels: what each one sees and refuses, and that key locks hold at every level.
mod isolation_levels {
    use crate::{BTree, Isolation, TxnId};
    use roomdb_common::Error;
    use roomdb_sim::{CrashMode, SimVfs};

    use super::{PAGE, PATH};

    const LEVELS: [Isolation; 3] = [
        Isolation::Serializable,
        Isolation::Snapshot,
        Isolation::ReadCommitted,
    ];

    fn new_tree(vfs: &SimVfs) -> BTree<SimVfs> {
        BTree::create(vfs, PATH, PAGE, 8).unwrap()
    }

    /// Commits one transaction that writes each pair.
    fn seed(tree: &mut BTree<SimVfs>, pairs: &[(&str, &str)]) {
        let t = tree.begin().unwrap();
        for (k, v) in pairs {
            tree.put(t, k.as_bytes(), v.as_bytes()).unwrap();
        }
        tree.commit(t).unwrap();
    }

    fn read(tree: &mut BTree<SimVfs>, txn: TxnId, key: &str) -> Option<String> {
        tree.get(txn, key.as_bytes())
            .unwrap()
            .map(|v| String::from_utf8(v).unwrap())
    }

    /// Every live entry, as strings, in key order.
    fn contents(tree: &mut BTree<SimVfs>) -> Vec<(String, String)> {
        tree.entries()
            .unwrap()
            .into_iter()
            .map(|(k, v)| (String::from_utf8(k).unwrap(), String::from_utf8(v).unwrap()))
            .collect()
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Write skew, refused when both transactions are serializable. `begin()` is serializable.
    #[test]
    fn write_skew_is_refused_when_serializable() {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        seed(&mut tree, &[("a", "1"), ("b", "1")]);

        let t1 = tree.begin().unwrap();
        let t2 = tree.begin().unwrap();
        for t in [t1, t2] {
            assert_eq!(read(&mut tree, t, "a"), Some("1".into()));
            assert_eq!(read(&mut tree, t, "b"), Some("1".into()));
        }
        tree.put(t1, b"a", b"0").unwrap();
        assert!(
            matches!(tree.put(t2, b"b", b"0"), Err(Error::Conflict(_))),
            "the second writer must be refused"
        );
        tree.rollback(t2).unwrap();
        tree.commit(t1).unwrap();
        assert_eq!(contents(&mut tree), pairs(&[("a", "0"), ("b", "1")]));
    }

    /// Write skew, allowed under snapshot isolation. Both writers read both keys and each writes
    /// one of them. Both commit, and no serial order gives this result.
    #[test]
    fn write_skew_is_allowed_under_snapshot_isolation() {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        seed(&mut tree, &[("a", "1"), ("b", "1")]);

        let t1 = tree.begin_with(Isolation::Snapshot).unwrap();
        let t2 = tree.begin_with(Isolation::Snapshot).unwrap();
        for t in [t1, t2] {
            assert_eq!(read(&mut tree, t, "a"), Some("1".into()));
            assert_eq!(read(&mut tree, t, "b"), Some("1".into()));
        }
        tree.put(t1, b"a", b"0").unwrap();
        tree.put(t2, b"b", b"0").unwrap();
        tree.commit(t1).unwrap();
        tree.commit(t2).unwrap();
        assert_eq!(contents(&mut tree), pairs(&[("a", "0"), ("b", "0")]));
    }

    /// Lost update: both transactions read `k` as "0", and the first writes "1" and commits.
    /// The second writer's update is refused because `k` changed after it began, at both
    /// serializable and snapshot. The first update survives.
    #[test]
    fn lost_update_is_refused_when_the_key_changed_after_the_transaction_began() {
        for level in [Isolation::Serializable, Isolation::Snapshot] {
            let vfs = SimVfs::new();
            let mut tree = new_tree(&vfs);
            seed(&mut tree, &[("k", "0")]);

            let t1 = tree.begin_with(level).unwrap();
            assert_eq!(read(&mut tree, t1, "k"), Some("0".into()));
            let t2 = tree.begin_with(level).unwrap();
            assert_eq!(read(&mut tree, t2, "k"), Some("0".into()));
            tree.put(t2, b"k", b"1").unwrap();
            tree.commit(t2).unwrap();
            assert!(
                matches!(tree.put(t1, b"k", b"1"), Err(Error::Conflict(_))),
                "{level:?}: the second writer must be refused"
            );
            tree.rollback(t1).unwrap();
            assert_eq!(contents(&mut tree), pairs(&[("k", "1")]), "{level:?}");
        }
    }

    /// The same race under read committed: t1 reads "0", t2 writes "1" and commits, and t1's
    /// write is accepted. Two increments leave "1", where a serial order would leave "2".
    #[test]
    fn lost_update_happens_under_read_committed() {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        seed(&mut tree, &[("k", "0")]);

        let t1 = tree.begin_with(Isolation::ReadCommitted).unwrap();
        assert_eq!(read(&mut tree, t1, "k"), Some("0".into()));
        let t2 = tree.begin_with(Isolation::ReadCommitted).unwrap();
        tree.put(t2, b"k", b"1").unwrap();
        tree.commit(t2).unwrap();
        tree.put(t1, b"k", b"1").unwrap();
        tree.commit(t1).unwrap();
        assert_eq!(contents(&mut tree), pairs(&[("k", "1")]));
    }

    /// Non-repeatable reads. A read-committed transaction sees a later commit on its second read.
    /// Snapshot and serializable transactions see the value from when they began, both times.
    #[test]
    fn non_repeatable_reads_follow_the_level() {
        for (level, second) in [
            (Isolation::Serializable, "0"),
            (Isolation::Snapshot, "0"),
            (Isolation::ReadCommitted, "1"),
        ] {
            let vfs = SimVfs::new();
            let mut tree = new_tree(&vfs);
            seed(&mut tree, &[("k", "0")]);

            let r = tree.begin_with(level).unwrap();
            assert_eq!(read(&mut tree, r, "k"), Some("0".into()), "{level:?}");
            let w = tree.begin().unwrap();
            tree.put(w, b"k", b"1").unwrap();
            tree.commit(w).unwrap();
            assert_eq!(
                read(&mut tree, r, "k"),
                Some(second.into()),
                "{level:?}: second read"
            );
            tree.commit(r).unwrap();
        }
    }

    /// Every level sees its own uncommitted writes. None of them sees another transaction's
    /// uncommitted write, so the other reader still sees "old".
    #[test]
    fn own_writes_are_seen_and_other_uncommitted_writes_are_not() {
        for level in LEVELS {
            let vfs = SimVfs::new();
            let mut tree = new_tree(&vfs);
            seed(&mut tree, &[("k", "old")]);

            let t = tree.begin_with(level).unwrap();
            tree.put(t, b"k", b"mine").unwrap();
            assert_eq!(read(&mut tree, t, "k"), Some("mine".into()), "{level:?}");

            let u = tree.begin_with(level).unwrap();
            assert_eq!(
                read(&mut tree, u, "k"),
                Some("old".into()),
                "{level:?}: the other transaction's write is uncommitted"
            );
            tree.rollback(u).unwrap();
            tree.rollback(t).unwrap();
            assert_eq!(contents(&mut tree), pairs(&[("k", "old")]), "{level:?}");
        }
    }

    /// Key locks hold at every level. A read of a locked key still succeeds, and a write or
    /// delete of it fails with `Conflict`, for each pair of levels.
    #[test]
    fn key_locks_refuse_writes_at_every_level() {
        for holder in LEVELS {
            for other in LEVELS {
                let vfs = SimVfs::new();
                let mut tree = new_tree(&vfs);
                seed(&mut tree, &[("k", "old")]);

                let h = tree.begin_with(holder).unwrap();
                tree.put(h, b"k", b"held").unwrap();
                let o = tree.begin_with(other).unwrap();
                assert_eq!(read(&mut tree, o, "k"), Some("old".into()));
                assert!(
                    matches!(tree.put(o, b"k", b"x"), Err(Error::Conflict(_))),
                    "{holder:?} holds the key, {other:?} writes it"
                );
                assert!(
                    matches!(tree.delete(o, b"k"), Err(Error::Conflict(_))),
                    "{holder:?} holds the key, {other:?} deletes it"
                );
                tree.rollback(o).unwrap();
                tree.commit(h).unwrap();
                assert_eq!(contents(&mut tree), pairs(&[("k", "held")]));
            }
        }
    }

    /// A serializable transaction and a read-committed one on the same keys. The serializable
    /// one keeps its snapshot, and its commit is not refused by the read-committed commit.
    #[test]
    fn serializable_keeps_its_snapshot_beside_a_read_committed_writer() {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        seed(&mut tree, &[("x", "0"), ("y", "0")]);

        let t = tree.begin().unwrap();
        assert_eq!(read(&mut tree, t, "x"), Some("0".into()));
        let r = tree.begin_with(Isolation::ReadCommitted).unwrap();
        tree.put(r, b"x", b"1").unwrap();
        tree.commit(r).unwrap();
        // The read-committed commit is a dependency of t, but t has no incoming one, so it is
        // not a pivot. t still reads its snapshot.
        assert_eq!(read(&mut tree, t, "x"), Some("0".into()));
        tree.put(t, b"y", b"1").unwrap();
        tree.commit(t).unwrap();
        assert_eq!(contents(&mut tree), pairs(&[("x", "1"), ("y", "1")]));
    }

    /// Write skew between a serializable transaction and a read-committed one is NOT refused.
    /// The read-committed transaction records no dependency, so the cycle is not seen. This is
    /// the documented limit of mixing levels: serializable transactions are serializable with one
    /// another only.
    #[test]
    fn write_skew_with_a_read_committed_transaction_is_not_refused() {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        seed(&mut tree, &[("a", "1"), ("b", "1")]);

        let t = tree.begin().unwrap();
        assert_eq!(read(&mut tree, t, "a"), Some("1".into()));
        assert_eq!(read(&mut tree, t, "b"), Some("1".into()));
        let r = tree.begin_with(Isolation::ReadCommitted).unwrap();
        assert_eq!(read(&mut tree, r, "a"), Some("1".into()));
        assert_eq!(read(&mut tree, r, "b"), Some("1".into()));
        tree.put(r, b"a", b"0").unwrap();
        tree.commit(r).unwrap();
        tree.put(t, b"b", b"0").unwrap();
        tree.commit(t).unwrap();
        assert_eq!(contents(&mut tree), pairs(&[("a", "0"), ("b", "0")]));
    }

    /// The same interleaving with both transactions serializable is refused, as in
    /// `write_skew_is_refused_when_serializable`. This is the contrast for the test above.
    #[test]
    fn the_same_interleaving_with_both_serializable_is_refused() {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        seed(&mut tree, &[("a", "1"), ("b", "1")]);

        let t = tree.begin().unwrap();
        assert_eq!(read(&mut tree, t, "a"), Some("1".into()));
        assert_eq!(read(&mut tree, t, "b"), Some("1".into()));
        let r = tree.begin().unwrap();
        assert_eq!(read(&mut tree, r, "a"), Some("1".into()));
        assert_eq!(read(&mut tree, r, "b"), Some("1".into()));
        tree.put(r, b"a", b"0").unwrap();
        assert!(matches!(tree.put(t, b"b", b"0"), Err(Error::Conflict(_))));
        tree.rollback(t).unwrap();
        tree.commit(r).unwrap();
    }

    /// Write skew between a serializable transaction and a snapshot one is not refused either. The
    /// snapshot writer records no dependency, so the cycle is not seen. Both commit.
    #[test]
    fn write_skew_with_a_snapshot_transaction_is_not_refused() {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        seed(&mut tree, &[("a", "1"), ("b", "1")]);

        let t = tree.begin().unwrap();
        assert_eq!(read(&mut tree, t, "a"), Some("1".into()));
        assert_eq!(read(&mut tree, t, "b"), Some("1".into()));
        let s = tree.begin_with(Isolation::Snapshot).unwrap();
        assert_eq!(read(&mut tree, s, "a"), Some("1".into()));
        assert_eq!(read(&mut tree, s, "b"), Some("1".into()));
        tree.put(s, b"a", b"0").unwrap();
        tree.commit(s).unwrap();
        tree.put(t, b"b", b"0").unwrap();
        tree.commit(t).unwrap();
        assert_eq!(contents(&mut tree), pairs(&[("a", "0"), ("b", "0")]));
    }

    /// An edge into a read-committed writer can make a serializable transaction a pivot, which
    /// refuses it. Here x reads k before t writes it (x -> t), and t skips the uncommitted version
    /// of j that r wrote (t -> r). So t has an incoming and an outgoing edge and cannot write k.
    /// The control run has no r, so t has no outgoing edge and its write commits.
    #[test]
    fn an_edge_into_a_read_committed_writer_can_refuse_a_serializable_pivot() {
        for with_writer in [false, true] {
            let vfs = SimVfs::new();
            let mut tree = new_tree(&vfs);
            seed(&mut tree, &[("j", "0"), ("k", "0")]);

            let x = tree.begin().unwrap();
            assert_eq!(read(&mut tree, x, "k"), Some("0".into()));
            let r = if with_writer {
                let r = tree.begin_with(Isolation::ReadCommitted).unwrap();
                tree.put(r, b"j", b"1").unwrap();
                Some(r)
            } else {
                None
            };
            let t = tree.begin().unwrap();
            assert_eq!(read(&mut tree, t, "j"), Some("0".into()));
            let write = tree.put(t, b"k", b"1");
            if let Some(r) = r {
                assert!(
                    matches!(write, Err(Error::Conflict(_))),
                    "t is a pivot: x -> t -> r"
                );
                tree.rollback(t).unwrap();
                tree.commit(r).unwrap();
                tree.commit(x).unwrap();
                assert_eq!(contents(&mut tree), pairs(&[("j", "1"), ("k", "0")]));
            } else {
                write.unwrap();
                tree.commit(t).unwrap();
                tree.commit(x).unwrap();
                assert_eq!(contents(&mut tree), pairs(&[("j", "0"), ("k", "1")]));
            }
        }
    }

    /// A snapshot or read-committed transaction that a serializable reader depends on is not
    /// doomed, refused, or failed by that dependency. It keeps working and commits.
    #[test]
    fn a_dependency_on_a_non_serializable_writer_does_not_refuse_it() {
        for level in [Isolation::Snapshot, Isolation::ReadCommitted] {
            let vfs = SimVfs::new();
            let mut tree = new_tree(&vfs);
            seed(&mut tree, &[("x", "old")]);

            let w = tree.begin_with(level).unwrap();
            tree.put(w, b"x", b"new").unwrap();
            // The serializable reader skips w's uncommitted version: an edge reader -> w.
            let s = tree.begin().unwrap();
            assert_eq!(read(&mut tree, s, "x"), Some("old".into()), "{level:?}");
            assert_eq!(read(&mut tree, w, "x"), Some("new".into()), "{level:?}");
            tree.put(w, b"z", b"1").unwrap();
            tree.commit(w).unwrap();
            tree.commit(s).unwrap();
            assert_eq!(
                contents(&mut tree),
                pairs(&[("x", "new"), ("z", "1")]),
                "{level:?}"
            );
        }
    }

    /// Purge keeps what open read-committed transactions read: the newest committed value, which
    /// is always the head of the chain. A key locked by an open writer keeps its chain.
    #[test]
    fn purge_keeps_what_open_read_committed_transactions_read() {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        seed(&mut tree, &[("k", "1")]);
        seed(&mut tree, &[("k", "2")]);
        seed(&mut tree, &[("k", "3")]);

        let r = tree.begin_with(Isolation::ReadCommitted).unwrap();
        tree.purge().unwrap();
        assert_eq!(read(&mut tree, r, "k"), Some("3".into()));

        let w = tree.begin_with(Isolation::ReadCommitted).unwrap();
        tree.put(w, b"k", b"4").unwrap();
        tree.purge().unwrap();
        assert_eq!(read(&mut tree, r, "k"), Some("3".into()), "locked key");
        tree.commit(w).unwrap();
        assert_eq!(read(&mut tree, r, "k"), Some("4".into()));
        tree.commit(r).unwrap();
    }

    /// A read-committed transaction that is rolled back leaves nothing behind, and an open one
    /// is rolled back by recovery. Checked across crashes that tear the last writes.
    #[test]
    fn read_committed_rollback_leaves_nothing_behind_across_a_crash() {
        for seed_value in 0..8 {
            let vfs = SimVfs::new();
            let mut tree = BTree::create(&vfs, PATH, PAGE, 4).unwrap();
            seed(&mut tree, &[("kept", "1")]);

            let t = tree.begin_with(Isolation::ReadCommitted).unwrap();
            tree.put(t, b"gone", b"x").unwrap();
            tree.put(t, b"kept", b"2").unwrap();
            assert_eq!(read(&mut tree, t, "kept"), Some("2".into()));
            tree.rollback(t).unwrap();

            let c = tree.begin_with(Isolation::ReadCommitted).unwrap();
            tree.put(c, b"after", b"3").unwrap();
            tree.commit(c).unwrap();

            // Still open at the crash: its changes are written by the checkpoint, then undone.
            let open = tree.begin_with(Isolation::ReadCommitted).unwrap();
            tree.put(open, b"open", b"y").unwrap();
            tree.checkpoint().unwrap();
            drop(tree);
            vfs.crash(CrashMode::Torn(seed_value));

            let mut tree = BTree::open(&vfs, PATH, 4).unwrap();
            tree.check().unwrap();
            assert_eq!(
                contents(&mut tree),
                pairs(&[("after", "3"), ("kept", "1")]),
                "seed {seed_value}"
            );
        }
    }

    /// A first-committer refusal dooms the transaction. Every later call says why: the key changed
    /// after it began. It never blames a dependency cycle, which only a pivot causes.
    #[test]
    fn first_committer_doom_says_the_key_changed_on_every_later_call() {
        for level in [Isolation::Serializable, Isolation::Snapshot] {
            let vfs = SimVfs::new();
            let mut tree = new_tree(&vfs);
            seed(&mut tree, &[("k", "0"), ("j", "0")]);

            let t1 = tree.begin_with(level).unwrap();
            let t2 = tree.begin_with(level).unwrap();
            tree.put(t2, b"k", b"1").unwrap();
            tree.commit(t2).unwrap();

            let Err(Error::Conflict(first)) = tree.put(t1, b"k", b"x") else {
                panic!("{level:?}: the first committer check must refuse the write");
            };
            assert!(
                first.contains("changed after it began"),
                "{level:?}: {first}"
            );

            let Err(Error::Conflict(put)) = tree.put(t1, b"j", b"y") else {
                panic!("{level:?}: a doomed transaction must refuse a write");
            };
            let Err(Error::Conflict(get)) = tree.get(t1, b"j") else {
                panic!("{level:?}: a doomed transaction must refuse a read");
            };
            let Err(Error::Conflict(commit)) = tree.commit(t1) else {
                panic!("{level:?}: a doomed transaction must not commit");
            };
            for message in [&put, &get, &commit] {
                assert!(
                    message.contains("changed after it began"),
                    "{level:?}: {message}"
                );
                assert!(
                    !message.contains("dependency cycle"),
                    "{level:?}: {message}"
                );
            }
            assert_eq!(
                contents(&mut tree),
                pairs(&[("j", "0"), ("k", "1")]),
                "{level:?}"
            );
        }
    }

    /// A pivot refusal names the dependency cycle, on the refused call and on the next one.
    #[test]
    fn pivot_refusal_names_the_dependency_cycle_on_later_calls() {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        seed(&mut tree, &[("a", "1"), ("b", "1")]);

        let t1 = tree.begin().unwrap();
        let t2 = tree.begin().unwrap();
        for t in [t1, t2] {
            assert_eq!(read(&mut tree, t, "a"), Some("1".into()));
            assert_eq!(read(&mut tree, t, "b"), Some("1".into()));
        }
        tree.put(t1, b"a", b"0").unwrap();
        let Err(Error::Conflict(refused)) = tree.put(t2, b"b", b"0") else {
            panic!("the pivot write must be refused");
        };
        assert!(refused.contains("dependency cycle"), "{refused}");
        let Err(Error::Conflict(later)) = tree.get(t2, b"a") else {
            panic!("the refused pivot must refuse its next read");
        };
        assert!(later.contains("dependency cycle"), "{later}");
        assert!(!later.contains("changed after it began"), "{later}");
        tree.rollback(t2).unwrap();
        tree.commit(t1).unwrap();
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
        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        // The snapshot is taken before the writer's transaction begins, so no writer is open.
        let s = r.begin_snapshot().unwrap();

        let t = w.begin().unwrap();
        w.put(t, b"x", b"in flight").unwrap();
        assert_eq!(r.get(s, b"x").unwrap(), None);
        // While `t` is open no safe snapshot exists, so a new snapshot is refused.
        assert!(matches!(r.begin_snapshot(), Err(Error::Conflict(_))));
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
        // A second snapshot on the same handle is allowed. Both sit at the same LSN, so they
        // share one id and the snapshot closes only when its last holder ends.
        let s2 = r.begin_snapshot().unwrap();
        assert_eq!(s2, s);
        r.commit(s).unwrap();
        assert_eq!(r.get(s2, b"k").unwrap(), None);
        r.commit(s2).unwrap();
        assert!(matches!(r.commit(s2), Err(Error::NoTransaction)));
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

    /// The copy-cost rule: a checkpoint copies the live tail only when the span it cuts away is at
    /// least as long as the tail. Four transactions stay open and roll forward one at a time, so
    /// the cut moves a little each round while the tail stays about four rounds long. Copying at
    /// every checkpoint would copy that tail each round, about four times the bytes written. With
    /// the rule, each copy is paid for by the span it cuts away, and the total stays within the
    /// bytes written.
    #[test]
    fn copy_rule_stops_a_slowly_moving_cut_from_recopying_the_tail() {
        const OPEN: usize = 4;
        let vfs = SimVfs::new();
        // A large cache keeps automatic checkpoints out of the run, so only the explicit ones copy.
        let mut w = BTree::create(&vfs, "db", PAGE, 1024).unwrap();
        let start = w.log_end();
        let copied_before = crate::wal::copied_bytes();
        let mut open = std::collections::VecDeque::new();
        let mut copies = 0usize;
        for round in 0..200u32 {
            let t = w.begin().unwrap();
            w.put(t, &round.to_be_bytes(), &[round as u8; 900]).unwrap();
            w.commit(t).unwrap();
            open.push_back(w.begin().unwrap());
            if open.len() > OPEN {
                let oldest = open.pop_front().unwrap();
                w.commit(oldest).unwrap();
            }
            let base = w.log_base();
            let before = crate::wal::copied_bytes();
            w.checkpoint().unwrap();
            let copied = crate::wal::copied_bytes() - before;
            if copied > 0 {
                copies += 1;
                let cut_away = w.log_base() - base;
                assert!(
                    copied <= cut_away,
                    "round {round}: copied {copied} bytes to cut away {cut_away}"
                );
            }
        }
        let written = w.log_end() - start;
        let copied = crate::wal::copied_bytes() - copied_before;
        assert!(
            copies > 0,
            "the rule should allow some copies once the cut has moved far enough"
        );
        assert!(
            copied <= written,
            "copied {copied} bytes after writing {written}"
        );
        for id in open {
            w.commit(id).unwrap();
        }
        w.checkpoint().unwrap();
        assert_eq!(w.entries().unwrap().len(), 200);
    }
}

/// Undo size, its alert and the automatic purge. Pages are 4 KiB. Each update of a 900-byte
/// value leaves one superseded version of about 900 bytes, so a page holds four of them.
mod undo_retention {
    use super::*;
    use crate::btree::DEFAULT_MAX_TRANSACTION_AGE_NANOS;

    const PAGE_BYTES: u64 = PAGE as u64;
    /// A threshold no test reaches, so only an explicit purge runs.
    const NEVER: u64 = 1 << 40;

    fn create(vfs: &SimVfs, alert: u64, purge: u64) -> BTree<SimVfs> {
        BTree::create_with_undo_limits(
            vfs,
            PATH,
            PAGE,
            8,
            DEFAULT_MAX_TRANSACTION_AGE_NANOS,
            alert,
            purge,
        )
        .unwrap()
    }

    fn value(round: u32) -> Vec<u8> {
        vec![(round % 251) as u8; 900]
    }

    /// Sets `key` in a transaction of its own.
    fn update(tree: &mut BTree<SimVfs>, key: &[u8], round: u32) {
        let t = tree.begin().unwrap();
        tree.put(t, key, &value(round)).unwrap();
        tree.commit(t).unwrap();
    }

    #[test]
    fn undo_bytes_grow_with_updates_and_shrink_after_purge() {
        let vfs = SimVfs::new();
        let mut tree = create(&vfs, NEVER, NEVER);
        assert_eq!(tree.undo_bytes().unwrap(), 0);
        let mut previous = 0;
        for round in 0..40 {
            update(&mut tree, b"hot", round);
            let now = tree.undo_bytes().unwrap();
            assert!(now >= previous, "undo shrank without a purge");
            previous = now;
        }
        assert!(
            previous > 4 * PAGE_BYTES,
            "40 updates left only {previous} bytes of undo"
        );
        let stats = tree.purge().unwrap();
        assert!(stats.undo_pages_freed > 0);
        // Nothing in the chain is reachable any more, the tail page included, so none remains.
        assert_eq!(tree.undo_bytes().unwrap(), 0);
        assert_eq!(tree.entries().unwrap(), vec![(b"hot".to_vec(), value(39))]);
        tree.check().unwrap();
    }

    #[test]
    fn alert_fires_above_the_threshold_and_not_at_or_below_it() {
        let vfs = SimVfs::new();
        let mut tree = create(&vfs, PAGE_BYTES, NEVER);
        update(&mut tree, b"hot", 0);
        assert_eq!(tree.undo_bytes().unwrap(), 0);
        assert!(!tree.undo_over_alert().unwrap());
        // The first superseded version fills exactly one page: at the threshold, not over it.
        update(&mut tree, b"hot", 1);
        assert_eq!(tree.undo_bytes().unwrap(), PAGE_BYTES);
        assert!(
            !tree.undo_over_alert().unwrap(),
            "at the threshold is not over it"
        );
        // Every step must agree with the byte count, and the alert must rise on the step that passes it.
        let mut round = 2;
        while tree.undo_bytes().unwrap() <= PAGE_BYTES {
            update(&mut tree, b"hot", round);
            round += 1;
            let over = tree.undo_over_alert().unwrap();
            assert_eq!(over, tree.undo_bytes().unwrap() > PAGE_BYTES);
        }
        assert!(tree.undo_over_alert().unwrap());
        assert!(tree.undo_bytes().unwrap() <= 2 * PAGE_BYTES);
    }

    #[test]
    fn automatic_purge_keeps_undo_bounded_under_a_long_run_of_updates_with_no_reader() {
        let vfs = SimVfs::new();
        let purge_at = 3 * PAGE_BYTES;
        let mut tree = create(&vfs, NEVER, purge_at);
        let keys: [&[u8]; 3] = [b"a", b"b", b"c"];
        let mut peak = 0;
        for round in 0..3000u32 {
            let key = keys[(round % 3) as usize];
            let t = tree.begin().unwrap();
            tree.put(t, key, &value(round)).unwrap();
            let during = tree.undo_bytes().unwrap();
            tree.commit(t).unwrap();
            let after = tree.undo_bytes().unwrap();
            // A write cannot reclaim the versions of the keys it holds, and one update adds at
            // most one page, so during the write undo may be one page over the threshold. Once
            // the write commits, it must be back under the threshold.
            assert!(
                during <= purge_at + PAGE_BYTES && after <= purge_at,
                "update {round}: undo {during} bytes during the write, {after} after commit"
            );
            peak = peak.max(during);
        }
        assert!(
            peak > PAGE_BYTES,
            "undo never grew past one page, so purge did no work"
        );
        assert_eq!(tree.entries().unwrap().len(), 3);
        tree.check().unwrap();
    }

    #[test]
    fn automatic_purge_keeps_the_version_an_open_snapshot_needs() {
        let vfs = SimVfs::new();
        let purge_at = 3 * PAGE_BYTES;
        let mut tree = create(&vfs, NEVER, purge_at);
        update(&mut tree, b"hot", 0);
        let snapshot = tree.begin_snapshot().unwrap();
        for round in 1..=400 {
            update(&mut tree, b"hot", round);
            let bytes = tree.undo_bytes().unwrap();
            assert!(bytes <= purge_at, "round {round}: undo is {bytes} bytes");
            if round % 50 == 0 {
                assert_eq!(
                    tree.get(snapshot, b"hot").unwrap(),
                    Some(value(0)),
                    "round {round}"
                );
            }
        }
        assert_eq!(
            tree.get(snapshot, b"hot").unwrap(),
            Some(value(0)),
            "an automatic purge removed the version the snapshot reads"
        );
        tree.purge().unwrap();
        assert_eq!(
            tree.version_chain(b"hot").unwrap().len(),
            2,
            "the head and the snapshot's version remain"
        );
        tree.commit(snapshot).unwrap();
        tree.purge().unwrap();
        assert_eq!(tree.version_chain(b"hot").unwrap().len(), 1);
        tree.check().unwrap();
    }

    #[test]
    fn zero_undo_thresholds_are_refused_before_any_file_is_made() {
        let vfs = SimVfs::new();
        for (alert, purge) in [(0, PAGE_BYTES), (PAGE_BYTES, 0)] {
            let refused = BTree::create_with_undo_limits(
                &vfs,
                PATH,
                PAGE,
                8,
                DEFAULT_MAX_TRANSACTION_AGE_NANOS,
                alert,
                purge,
            );
            assert!(matches!(refused, Err(Error::BadUndoThreshold)));
        }
        assert!(
            BTree::create(&vfs, PATH, PAGE, 8).is_ok(),
            "a refused create must leave no files behind"
        );
    }

    #[test]
    fn undo_size_and_the_alert_are_stored_in_the_file() {
        let vfs = SimVfs::new();
        let alert = 2 * PAGE_BYTES;
        let mut tree = create(&vfs, alert, NEVER);
        for round in 0..30 {
            update(&mut tree, b"hot", round);
        }
        let before = tree.undo_bytes().unwrap();
        assert!(before > alert);
        tree.checkpoint().unwrap();
        drop(tree);
        // Open takes no thresholds, so the alert stored at creation is the one in force.
        let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
        assert_eq!(tree.undo_bytes().unwrap(), before);
        assert!(tree.undo_over_alert().unwrap());
    }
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

/// A crash during recovery. Recovery writes (it rolls back losers and checkpoints), so a crash
/// in the middle of it must leave a database that the next open recovers exactly.
mod crash_during_recovery {
    use roomdb_sim::{CrashMode, SimVfs};

    use super::{PAGE, PATH, model_entries};
    use crate::BTree;

    const CACHE: usize = 16;

    /// Committed state: what every recovery must end with.
    type Model = std::collections::BTreeMap<Vec<u8>, Vec<u8>>;

    /// Builds a disk that recovery has real work on, then crashes it with `mode`. Returns the
    /// disk, the committed state, and the id of the loser transaction that was left open.
    ///
    /// The loser overwrites committed keys and adds new ones. A checkpoint runs while it is open,
    /// so its changes reach the data file and the log, which recovery must undo. Committed work
    /// after the checkpoint gives recovery commits to redo.
    fn crashed_disk(mode: CrashMode) -> (SimVfs, Model, u64) {
        let vfs = SimVfs::new();
        let mut model = Model::new();
        let mut w = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        for i in 0..40u32 {
            let key = format!("a{i:03}").into_bytes();
            let value = vec![b'A'; 40 + i as usize];
            w.put(t, &key, &value).unwrap();
            model.insert(key, value);
        }
        w.commit(t).unwrap();

        let loser = w.begin().unwrap();
        for i in 0..5u32 {
            w.put(loser, format!("a{i:03}").as_bytes(), b"loser overwrite")
                .unwrap();
        }
        for i in 0..30u32 {
            w.put(loser, format!("l{i:03}").as_bytes(), &[b'L'; 60])
                .unwrap();
        }
        w.checkpoint().unwrap();

        let t = w.begin().unwrap();
        for i in 0..40u32 {
            let key = format!("b{i:03}").into_bytes();
            let value = vec![b'B'; 30];
            w.put(t, &key, &value).unwrap();
            model.insert(key, value);
        }
        w.commit(t).unwrap();
        drop(w);
        vfs.crash(mode);
        (vfs, model, loser)
    }

    /// Reopens with no fault armed. The database must check out, hold exactly the committed
    /// state, and show no trace of the loser, then accept a new commit.
    fn assert_recovers(vfs: &SimVfs, model: &Model, loser: u64, context: &str) {
        let mut w = BTree::open(vfs, PATH, CACHE)
            .unwrap_or_else(|e| panic!("{context}: reopen failed: {e:?}"));
        w.check()
            .unwrap_or_else(|e| panic!("{context}: check failed: {e:?}"));
        assert_eq!(
            w.entries().unwrap(),
            model_entries(model),
            "{context}: committed state"
        );
        for key in model.keys() {
            assert_ne!(
                w.writer_of(key).unwrap(),
                Some(loser),
                "{context}: loser write still visible under {key:?}"
            );
        }
        let t = w.begin().unwrap();
        w.put(t, b"after recovery", b"ok").unwrap();
        w.commit(t).unwrap();
        w.check().unwrap();
    }

    /// Interrupts recovery at every operation it takes. For each k, the fault is armed after k
    /// operations, so the (k+1)th and every later one fail. The open must fail. Then the process
    /// crashes again and the database must recover on a reopen with no fault. Returns how many
    /// operations recovery takes on this disk.
    fn interrupt_recovery_everywhere(mode: CrashMode, second: impl Fn(u64) -> CrashMode) -> u64 {
        // Counting run: the operations of one uninterrupted recovery.
        let (vfs, model, loser) = crashed_disk(mode);
        let before = vfs.mutating_ops();
        let w = BTree::open(&vfs, PATH, CACHE).unwrap();
        let total = vfs.mutating_ops() - before;
        drop(w);
        assert!(total > 0, "recovery did nothing on {mode:?}");
        assert_recovers(&vfs, &model, loser, &format!("{mode:?}, no interruption"));

        // Exactly `total` operations are enough, and one fewer is not.
        let (vfs, model, loser) = crashed_disk(mode);
        vfs.fail_after(total);
        BTree::open(&vfs, PATH, CACHE).expect("exactly the counted operations must suffice");
        vfs.clear_fault();
        assert_recovers(&vfs, &model, loser, &format!("{mode:?}, budget {total}"));

        for k in 0..total {
            let (vfs, model, loser) = crashed_disk(mode);
            vfs.fail_after(k);
            let attempt = BTree::open(&vfs, PATH, CACHE);
            assert!(
                attempt.is_err(),
                "{mode:?}, k={k}: an injected fault during recovery was swallowed"
            );
            drop(attempt);
            vfs.crash(second(k));
            assert_recovers(
                &vfs,
                &model,
                loser,
                &format!("{mode:?}, interrupted at k={k}"),
            );
        }
        total
    }

    #[test]
    fn recovery_interrupted_at_every_operation_recovers_drop_unsynced() {
        let total =
            interrupt_recovery_everywhere(CrashMode::DropUnsynced, |_| CrashMode::DropUnsynced);
        assert!(total >= 10, "recovery took only {total} operations");
    }

    #[test]
    fn recovery_interrupted_at_every_operation_recovers_after_torn_crashes() {
        for seed in 0..8u64 {
            interrupt_recovery_everywhere(CrashMode::Torn(seed), |k| {
                CrashMode::Torn(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k))
            });
        }
    }
}

/// Mid-read expiry. A reader on a read-only handle checks its shared pin before and after each
/// read. A writer that expires the pin inside a read must make that read fail, not return a value.
mod read_expiry {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use roomdb_common::Error;
    use roomdb_sim::SimVfs;

    use super::{PAGE, PATH};
    use crate::BTree;
    use crate::btree::{ReadPoint, set_read_hook};

    const CACHE: usize = 16;

    /// The snapshot age limit, in nanoseconds.
    const LIMIT: u64 = 1_000_000;

    /// Sets up a database with `k = old`, a reader holding a snapshot of it, and a writer that
    /// will commit `k = new`. Returns the parts the test needs.
    fn setup() -> (SimVfs, BTree<SimVfs>, BTree<SimVfs>, u64) {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, PATH, PAGE, CACHE, LIMIT).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"k", b"old").unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        let r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        (vfs, w, r, LIMIT)
    }

    /// Runs one read by the reader at `point`, with the writer expiring the reader's snapshot
    /// there: the writer commits `k = new`, moves the clock past the limit, and checkpoints.
    /// Returns the read's result. Asserts that the hook ran and that the checkpoint really wrote.
    fn read_with_expiry_at(point: ReadPoint) -> Result<Option<Vec<u8>>, Error> {
        let (vfs, w, mut r, limit) = setup();
        let s = r.begin_snapshot().unwrap();
        let writer = Rc::new(RefCell::new(w));
        let ran = Rc::new(Cell::new(false));
        let log_base = Rc::new(Cell::new((0u64, 0u64)));
        {
            let writer = Rc::clone(&writer);
            let ran = Rc::clone(&ran);
            let log_base = Rc::clone(&log_base);
            let vfs = vfs.clone();
            set_read_hook(
                point,
                Box::new(move || {
                    let mut w = writer.borrow_mut();
                    let t = w.begin().unwrap();
                    w.put(t, b"k", b"new").unwrap();
                    w.commit(t).unwrap();
                    let before = w.log_base();
                    vfs.advance_clock(2 * limit);
                    w.checkpoint().unwrap();
                    log_base.set((before, w.log_base()));
                    ran.set(true);
                }),
            );
        }
        let result = r.get(s, b"k");
        assert!(ran.get(), "the hook did not run at {point:?}");
        let (before, after) = log_base.get();
        assert!(
            after > before,
            "the checkpoint did not advance the log at {point:?}, so the expiry proves nothing"
        );
        // The snapshot has ended, and the handle still works through a new one.
        assert!(matches!(r.get(s, b"k"), Err(Error::SnapshotTooOld)));
        r.rollback(s).unwrap();
        let s2 = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s2, b"k").unwrap(), Some(b"new".to_vec()));
        r.commit(s2).unwrap();
        drop(writer);
        result
    }

    /// Control: with no expiry, the snapshot keeps reading the old value across the writer's
    /// commit and checkpoint, so the checkpoint really was held back by the pin.
    #[test]
    fn snapshot_reads_old_value_when_nothing_expires() {
        let (_vfs, mut w, mut r, _) = setup();
        let s = r.begin_snapshot().unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"k", b"new").unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        assert_eq!(r.get(s, b"k").unwrap(), Some(b"old".to_vec()));
        r.commit(s).unwrap();
    }

    /// The writer expires the snapshot after the pre-check, before the read.
    #[test]
    fn expiry_between_the_pre_check_and_the_read_is_snapshot_too_old() {
        let result = read_with_expiry_at(ReadPoint::BeforeRead);
        assert!(
            matches!(result, Err(Error::SnapshotTooOld)),
            "got {result:?}, expected SnapshotTooOld"
        );
    }

    /// The writer expires the snapshot after the read completes, before the post-check. The read
    /// has already produced the old value, and the post-check must still refuse it.
    #[test]
    fn expiry_after_the_read_and_before_the_post_check_is_snapshot_too_old() {
        let result = read_with_expiry_at(ReadPoint::AfterRead);
        assert!(
            matches!(result, Err(Error::SnapshotTooOld)),
            "got {result:?}, expected SnapshotTooOld"
        );
    }
}

/// Reclaiming free pages at the end of the file. A checkpoint that runs with no reader holding
/// it back cuts the file to the last page in use, and the file grows again when pages are needed.
mod reclaim {
    use std::collections::BTreeMap;

    use roomdb_common::{Vfs, VfsFile};
    use roomdb_sim::{CrashMode, SimVfs};

    use super::{PAGE, PATH, model_entries};
    use crate::BTree;

    /// Cache for the writer in these tests. It is large enough that no checkpoint runs on its
    /// own, so each test decides when the checkpoint happens.
    const BIG: usize = 1 << 14;
    /// Cache for readers and for reopened trees.
    const CACHE: usize = 16;
    /// Keys loaded by each test.
    const N: u32 = 1200;

    type Model = BTreeMap<Vec<u8>, Vec<u8>>;

    fn key(i: u32) -> Vec<u8> {
        format!("k{i:06}").into_bytes()
    }

    fn value(i: u32) -> Vec<u8> {
        vec![b'v'; 60 + (i as usize % 40)]
    }

    fn file_len(vfs: &SimVfs) -> u64 {
        vfs.open(PATH).unwrap().size().unwrap()
    }

    /// Every key below `N` that the snapshot `s` reads, with its value.
    fn read_all(r: &mut BTree<SimVfs>, s: u64) -> Model {
        let mut out = Model::new();
        for i in 0..N {
            if let Some(v) = r.get(s, &key(i)).unwrap() {
                out.insert(key(i), v);
            }
        }
        out
    }

    /// The keys that stay after `delete_the_tail_keys` on `n` loaded keys.
    fn kept_keys(n: u32) -> Model {
        (0..n / 10).map(|i| (key(i), value(i))).collect()
    }

    /// Loads `n` keys, commits them and checkpoints.
    fn loaded(vfs: &SimVfs, n: u32) -> BTree<SimVfs> {
        let mut w = BTree::create(vfs, PATH, PAGE, BIG).unwrap();
        let t = w.begin().unwrap();
        for i in 0..n {
            w.put(t, &key(i), &value(i)).unwrap();
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        w
    }

    /// Deletes every key from the last nine tenths of the `n` loaded keys and commits. Those keys
    /// were inserted last, so their pages sit at the end of the file. The caller purges, which
    /// frees the pages, and then decides when to checkpoint.
    fn delete_the_tail_keys(w: &mut BTree<SimVfs>, n: u32) {
        let t = w.begin().unwrap();
        for i in n / 10..n {
            assert!(w.delete(t, &key(i)).unwrap());
        }
        w.commit(t).unwrap();
    }

    #[test]
    fn freed_pages_at_the_end_are_returned_to_the_file_at_a_checkpoint() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        delete_the_tail_keys(&mut w, N);
        w.purge().unwrap();
        let before_len = file_len(&vfs);
        let before_pages = w.page_count();

        w.checkpoint().unwrap();
        let pages = w.page_count();
        assert!(
            pages < before_pages,
            "no page was reclaimed: {pages} pages before and after"
        );
        assert!(file_len(&vfs) < before_len, "the file did not shrink");
        assert_eq!(file_len(&vfs), pages * PAGE as u64);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&kept_keys(N)));
    }

    #[test]
    fn keys_inserted_after_the_shrink_reuse_the_pages_and_the_file_grows_again() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        delete_the_tail_keys(&mut w, N);
        w.purge().unwrap();
        w.checkpoint().unwrap();
        let shrunk_len = file_len(&vfs);
        let shrunk_pages = w.page_count();

        let mut expected = kept_keys(N);
        let t = w.begin().unwrap();
        for i in N..N + 1500 {
            w.put(t, &key(i), &value(i)).unwrap();
            expected.insert(key(i), value(i));
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        assert!(
            w.page_count() > shrunk_pages,
            "no page was added after the shrink"
        );
        assert!(file_len(&vfs) > shrunk_len, "the file did not grow again");
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&expected));

        // The grown file reopens with the same contents.
        drop(w);
        let mut w = BTree::open(&vfs, PATH, CACHE).unwrap();
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&expected));
    }

    /// The tail deletes are checkpointed before the reader pins its snapshot, so the leaves
    /// that the purge frees hold their last state in the data file alone. The reader still
    /// needs those leaves, since its snapshot predates the purge. The checkpoint must wait,
    /// the file keeps its length while the snapshot is open, and the snapshot keeps reading.
    /// After the snapshot ends, the next checkpoint cuts the file.
    #[test]
    fn a_pinned_reader_blocks_the_truncation_until_it_ends() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        delete_the_tail_keys(&mut w, N);
        w.checkpoint().unwrap();
        let kept = kept_keys(N);

        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(read_all(&mut r, s), kept);

        // The purge frees the tail leaves after the snapshot, and nothing is flushed yet.
        w.purge().unwrap();
        let before_len = file_len(&vfs);
        let before_pages = w.page_count();
        w.checkpoint().unwrap();
        assert_eq!(
            file_len(&vfs),
            before_len,
            "the file changed while a reader held an old snapshot"
        );
        assert_eq!(w.page_count(), before_pages);
        assert_eq!(read_all(&mut r, s), kept, "the pinned snapshot changed");

        r.commit(s).unwrap();
        w.checkpoint().unwrap();
        assert!(
            w.page_count() < before_pages,
            "no page was reclaimed after the reader ended"
        );
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&kept));
        let s = r.begin_snapshot().unwrap();
        assert_eq!(read_all(&mut r, s), kept);
        r.commit(s).unwrap();
    }

    /// No checkpoint trims while a transaction is open in this process, because undoing that
    /// transaction could need the pages the trim removes. The next checkpoint after it ends does.
    #[test]
    fn an_open_transaction_postpones_the_trim_to_the_next_checkpoint() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        delete_the_tail_keys(&mut w, N);
        w.purge().unwrap();
        let pages = w.page_count();

        let open = w.begin().unwrap();
        w.checkpoint().unwrap();
        assert_eq!(w.page_count(), pages, "a trim ran with a transaction open");
        w.commit(open).unwrap();

        w.checkpoint().unwrap();
        assert!(w.page_count() < pages);
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&kept_keys(N)));
    }

    /// Undo pages are pages too. Live undo pages are in use, so the trim never removes them and
    /// the chain still checks after a reopen.
    #[test]
    fn undo_pages_are_never_reclaimed() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        for round in 1..=4u8 {
            let t = w.begin().unwrap();
            for i in 0..300 {
                w.put(t, &key(i), &[b'0' + round; 80]).unwrap();
            }
            w.commit(t).unwrap();
        }
        w.checkpoint().unwrap();
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        w.check().unwrap();
        drop(w);

        let mut w = BTree::open(&vfs, PATH, CACHE).unwrap();
        w.check().unwrap();
        let entries = w.entries().unwrap();
        assert_eq!(entries.len(), N as usize);
        assert!(entries[..300].iter().all(|(_, v)| v == &vec![b'4'; 80]));
    }

    /// Keys for the crash sweep. Each run rebuilds the disk, so this stays small.
    const CRASH_N: u32 = 300;

    /// Runs one trimming checkpoint with a fault at every operation of it. After each, the
    /// disk crashes with `mode(k)`. The reopened tree must check out, hold the committed keys,
    /// and never be shorter than its header claims.
    fn crash_at_every_operation_of_a_trimming_checkpoint(mode: impl Fn(u64) -> CrashMode) {
        // A fresh disk with the tail freed and no checkpoint since.
        let build = || {
            let vfs = SimVfs::new();
            let mut w = loaded(&vfs, CRASH_N);
            delete_the_tail_keys(&mut w, CRASH_N);
            w.purge().unwrap();
            (vfs, w)
        };
        let kept = kept_keys(CRASH_N);

        // Counting run: how many operations the trimming checkpoint takes.
        let (vfs, mut w) = build();
        let before_pages = w.page_count();
        let start = vfs.mutating_ops();
        w.checkpoint().unwrap();
        let total = vfs.mutating_ops() - start;
        assert!(
            w.page_count() < before_pages,
            "the counted checkpoint must trim"
        );
        assert!(total > 0);
        drop(w);

        for k in 0..total {
            let (vfs, mut w) = build();
            vfs.fail_after(k);
            let attempt = w.checkpoint();
            assert!(attempt.is_err(), "k={k}: an injected fault was swallowed");
            drop(w);
            vfs.crash(mode(k));
            let context = format!("{:?} interrupted at k={k} of {total}", mode(k));
            let mut w = BTree::open(&vfs, PATH, CACHE)
                .unwrap_or_else(|e| panic!("{context}: reopen failed: {e:?}"));
            w.check()
                .unwrap_or_else(|e| panic!("{context}: check failed: {e:?}"));
            assert_eq!(
                w.entries().unwrap(),
                model_entries(&kept),
                "{context}: entries"
            );
            assert!(
                file_len(&vfs) >= w.page_count() * PAGE as u64,
                "{context}: the file is shorter than the header claims"
            );
        }
    }

    #[test]
    fn crash_at_every_operation_of_a_trimming_checkpoint_recovers() {
        crash_at_every_operation_of_a_trimming_checkpoint(|_| CrashMode::DropUnsynced);
    }

    #[test]
    fn crash_during_a_trimming_checkpoint_recovers_after_random_survival() {
        for seed in 0..3u64 {
            crash_at_every_operation_of_a_trimming_checkpoint(move |k| {
                CrashMode::KeepRandom(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k))
            });
        }
    }

    #[test]
    fn crash_during_a_trimming_checkpoint_recovers_after_torn_writes() {
        for seed in 0..3u64 {
            crash_at_every_operation_of_a_trimming_checkpoint(move |k| {
                CrashMode::Torn(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k))
            });
        }
    }
}

/// Snapshot and read-committed transactions, modelled exactly. Both take key locks, so a write to a
/// key another open transaction holds is refused. A snapshot transaction is also refused a write to
/// a key that a commit changed after it began (first committer wins), and that refusal dooms it.
/// Neither level records dependencies, so the serializability check never refuses either one, and
/// the model expects no such refusal.
///
/// The model keeps its own bookkeeping: the committed map, a commit sequence number per key, and the
/// sequence number at each transaction's begin. It does not read the version chains, so a bug in
/// visibility or in the first-committer rule shows up as a mismatch.
mod weak_levels_oracle {
    use super::*;
    use crate::Isolation;

    const SLOTS: usize = 3;
    type Map = BTreeMap<Vec<u8>, Vec<u8>>;

    #[derive(Debug, Clone)]
    enum WOp {
        Begin(usize, Isolation),
        Put(usize, Vec<u8>, Vec<u8>),
        Delete(usize, Vec<u8>),
        Get(usize, Vec<u8>),
        Commit(usize),
        Rollback(usize),
        Purge,
        Checkpoint,
        Crash(Pick),
        Reopen,
        Check,
    }

    /// Short keys over a small alphabet, so transactions collide often.
    fn wkey() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(prop::sample::select(vec![b'a', b'b', b'c']), 1..=2)
    }

    /// Every key `wkey` can produce.
    fn wkeys() -> Vec<Vec<u8>> {
        let mut keys = Vec::new();
        let alphabet = *b"abc";
        for a in alphabet {
            keys.push(vec![a]);
            for b in alphabet {
                keys.push(vec![a, b]);
            }
        }
        keys
    }

    fn wop() -> impl Strategy<Value = WOp> {
        let s = 0..SLOTS;
        let level = prop_oneof![Just(Isolation::Snapshot), Just(Isolation::ReadCommitted)];
        prop_oneof![
            3 => (s.clone(), level).prop_map(|(s, l)| WOp::Begin(s, l)),
            3 => s.clone().prop_map(WOp::Commit),
            2 => s.clone().prop_map(WOp::Rollback),
            8 => (s.clone(), wkey(), value()).prop_map(|(s, k, v)| WOp::Put(s, k, v)),
            3 => (s.clone(), wkey()).prop_map(|(s, k)| WOp::Delete(s, k)),
            4 => (s, wkey()).prop_map(|(s, k)| WOp::Get(s, k)),
            2 => Just(WOp::Purge),
            1 => Just(WOp::Checkpoint),
            2 => pick().prop_map(WOp::Crash),
            1 => Just(WOp::Reopen),
            1 => Just(WOp::Check),
        ]
    }

    /// One open transaction. `touched` is every key it holds the lock on. `wrote` is the subset
    /// whose current version it replaced, which its commit makes committed. `snapshot` is the
    /// committed state when it began, used by a snapshot transaction for keys it has not touched.
    #[derive(Debug, Default)]
    struct WSlot {
        id: Option<TxnId>,
        level: Isolation,
        begin_seq: u64,
        snapshot: Map,
        touched: BTreeSet<Vec<u8>>,
        wrote: BTreeSet<Vec<u8>>,
        doomed: bool,
    }

    /// What the transaction in `slot` must see for `key`: its own write if it has one, otherwise the
    /// snapshot for a snapshot transaction, or the newest committed value for read committed.
    fn view(slot: &WSlot, committed: &Map, live: &Map, key: &[u8]) -> Option<Vec<u8>> {
        if slot.touched.contains(key) {
            live.get(key).cloned()
        } else if slot.level == Isolation::Snapshot {
            slot.snapshot.get(key).cloned()
        } else {
            committed.get(key).cloned()
        }
    }

    /// Whether a write to `key` by this transaction must be refused as first committer: it is a
    /// snapshot transaction, it does not already hold the key, and a commit changed the key after
    /// it began. Only meaningful for a write the lock check has let through.
    fn first_committer_refuses(
        slot: &WSlot,
        changed_at: &BTreeMap<Vec<u8>, u64>,
        key: &[u8],
    ) -> bool {
        slot.level == Isolation::Snapshot
            && !slot.touched.contains(key)
            && changed_at.get(key).is_some_and(|&seq| seq > slot.begin_seq)
    }

    /// Ends a transaction the tree has rolled back: its keys revert to their committed values.
    fn end_slot(
        slot: &mut WSlot,
        committed: &Map,
        live: &mut Map,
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
        *slot = WSlot::default();
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

        /// Model. A snapshot transaction reads the committed state from when it began, and a
        /// read-committed one reads the newest committed state at each read. Both see their own
        /// writes. A write to a locked key is refused at both levels, and a snapshot write to a key
        /// that changed after it began is refused and dooms it. Nothing else is refused, so every
        /// other operation must succeed, and a doomed transaction fails until it ends.
        #[test]
        fn snapshot_and_read_committed_transactions_match_the_model(
            ops in prop::collection::vec(wop(), 1..250),
            cache in 2usize..=6,
        ) {
            let vfs = SimVfs::new();
            let mut tree = Some(BTree::create(&vfs, PATH, PAGE, cache).unwrap());
            let mut committed: Map = BTreeMap::new();
            let mut live: Map = BTreeMap::new();
            // The commit sequence that last changed each key's current version.
            let mut changed_at: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
            let mut seq: u64 = 0;
            let mut slots: Vec<WSlot> = (0..SLOTS).map(|_| WSlot::default()).collect();
            let mut locks: BTreeMap<Vec<u8>, usize> = BTreeMap::new();

            for op in ops {
                match op {
                    WOp::Begin(s, level) => {
                        if slots[s].id.is_none() {
                            slots[s].id = Some(tree.as_mut().unwrap().begin_with(level).unwrap());
                            slots[s].level = level;
                            slots[s].begin_seq = seq;
                            slots[s].snapshot = committed.clone();
                        }
                    }
                    WOp::Put(s, k, v) => {
                        let Some(id) = slots[s].id else {
                            prop_assert!(matches!(tree.as_mut().unwrap().put(DEAD, &k, &v), Err(Error::NoTransaction)));
                            continue;
                        };
                        let doomed = slots[s].doomed;
                        let blocked = locks.get(&k).is_some_and(|&o| o != s);
                        let refused = !doomed && !blocked && first_committer_refuses(&slots[s], &changed_at, &k);
                        match tree.as_mut().unwrap().put(id, &k, &v) {
                            Err(Error::Conflict(_)) if doomed || blocked => {}
                            Ok(()) if !doomed && !blocked && !refused => {
                                live.insert(k.clone(), v);
                                locks.insert(k.clone(), s);
                                slots[s].touched.insert(k.clone());
                                slots[s].wrote.insert(k);
                            }
                            // The lock is taken before the first committer check, and the check dooms.
                            Err(Error::Conflict(_)) if refused => {
                                locks.insert(k.clone(), s);
                                slots[s].touched.insert(k);
                                slots[s].doomed = true;
                            }
                            other => panic!("put: {other:?} (doomed {doomed}, blocked {blocked}, refused {refused})"),
                        }
                    }
                    WOp::Delete(s, k) => {
                        let Some(id) = slots[s].id else {
                            prop_assert!(matches!(tree.as_mut().unwrap().delete(DEAD, &k), Err(Error::NoTransaction)));
                            continue;
                        };
                        let doomed = slots[s].doomed;
                        let blocked = locks.get(&k).is_some_and(|&o| o != s);
                        let refused = !doomed && !blocked && first_committer_refuses(&slots[s], &changed_at, &k);
                        match tree.as_mut().unwrap().delete(id, &k) {
                            Err(Error::Conflict(_)) if doomed || blocked => {}
                            Ok(present) if !doomed && !blocked && !refused => {
                                let expected = view(&slots[s], &committed, &live, &k).is_some();
                                prop_assert_eq!(present, expected);
                                if present {
                                    live.remove(&k);
                                    slots[s].wrote.insert(k.clone());
                                }
                                locks.insert(k.clone(), s);
                                slots[s].touched.insert(k);
                            }
                            Err(Error::Conflict(_)) if refused => {
                                locks.insert(k.clone(), s);
                                slots[s].touched.insert(k);
                                slots[s].doomed = true;
                            }
                            other => panic!("delete: {other:?} (doomed {doomed}, blocked {blocked}, refused {refused})"),
                        }
                    }
                    WOp::Get(s, k) => {
                        let Some(id) = slots[s].id else {
                            prop_assert!(matches!(tree.as_mut().unwrap().get(DEAD, &k), Err(Error::NoTransaction)));
                            continue;
                        };
                        let doomed = slots[s].doomed;
                        match (doomed, tree.as_mut().unwrap().get(id, &k)) {
                            (true, Err(Error::Conflict(_))) => {}
                            (false, Ok(got)) => {
                                prop_assert_eq!(got, view(&slots[s], &committed, &live, &k));
                            }
                            (doomed, other) => panic!("get: {other:?} (doomed {doomed})"),
                        }
                    }
                    WOp::Commit(s) => {
                        let Some(id) = slots[s].id else {
                            prop_assert!(matches!(tree.as_mut().unwrap().commit(DEAD), Err(Error::NoTransaction)));
                            continue;
                        };
                        let doomed = slots[s].doomed;
                        match tree.as_mut().unwrap().commit(id) {
                            Ok(()) if !doomed => {
                                seq += 1;
                                for k in std::mem::take(&mut slots[s].wrote) {
                                    changed_at.insert(k, seq);
                                }
                                for k in std::mem::take(&mut slots[s].touched) {
                                    match live.get(&k) {
                                        Some(v) => {
                                            committed.insert(k.clone(), v.clone());
                                        }
                                        None => {
                                            committed.remove(&k);
                                        }
                                    }
                                    locks.remove(&k);
                                }
                                slots[s] = WSlot::default();
                            }
                            // A doomed transaction cannot commit, and the tree rolls it back.
                            Err(Error::Conflict(_)) if doomed => {
                                end_slot(&mut slots[s], &committed, &mut live, &mut locks);
                            }
                            other => panic!("commit: {other:?} (doomed {doomed})"),
                        }
                    }
                    WOp::Rollback(s) => {
                        let Some(id) = slots[s].id else {
                            prop_assert!(matches!(tree.as_mut().unwrap().rollback(DEAD), Err(Error::NoTransaction)));
                            continue;
                        };
                        tree.as_mut().unwrap().rollback(id).unwrap();
                        end_slot(&mut slots[s], &committed, &mut live, &mut locks);
                    }
                    WOp::Checkpoint => {
                        tree.as_mut().unwrap().checkpoint().unwrap();
                    }
                    WOp::Purge => {
                        // Purge must not change what any open transaction sees, for every key.
                        let t = tree.as_mut().unwrap();
                        t.purge().unwrap();
                        t.check().unwrap();
                        prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
                        for slot in slots.iter().filter(|slot| slot.id.is_some() && !slot.doomed) {
                            let id = slot.id.unwrap();
                            for key in wkeys() {
                                let got = t.get(id, &key).unwrap();
                                prop_assert_eq!(got, view(slot, &committed, &live, &key));
                            }
                        }
                    }
                    WOp::Crash(p) => {
                        tree.take();
                        vfs.crash(p.mode());
                        tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                        live = committed.clone();
                        slots = (0..SLOTS).map(|_| WSlot::default()).collect();
                        locks.clear();
                        let t = tree.as_mut().unwrap();
                        t.check().unwrap();
                        prop_assert_eq!(t.entries().unwrap(), model_entries(&committed));
                    }
                    WOp::Reopen => {
                        // A clean close with transactions open: recovery must roll them back.
                        tree.take();
                        tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                        live = committed.clone();
                        slots = (0..SLOTS).map(|_| WSlot::default()).collect();
                        locks.clear();
                        let t = tree.as_mut().unwrap();
                        t.check().unwrap();
                        prop_assert_eq!(t.entries().unwrap(), model_entries(&committed));
                    }
                    WOp::Check => {
                        let t = tree.as_mut().unwrap();
                        t.check().unwrap();
                        prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
                    }
                }
            }
            let t = tree.as_mut().unwrap();
            t.check().unwrap();
            prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
        }
    }
}

/// Serializable, snapshot and read-committed transactions together, on one small key set.
///
/// Expectations, by level:
/// - A write to a key another open transaction holds is refused with `Conflict`, at every level.
///   Reads take no locks.
/// - Serializable and snapshot reads see the committed state from when the transaction began,
///   plus its own writes. Read committed sees the newest committed state, plus its own writes.
/// - A serializable or snapshot write to a key whose committed value changed after the
///   transaction began is refused (first committer), and dooms it. A read-committed write is never
///   refused that way.
/// - The dependency tracker refuses serializable transactions only. The model does not predict
///   those refusals. It accepts one only from a serializable transaction that was open at the same
///   time as another serializable one (`peer`). Every dependency the tracker records has a
///   serializable reader as its source, and its two ends overlapped, so a pivot needs such a peer.
///   Any other tracker refusal is a failure. A serializable transaction with no serializable peer
///   (for example one writing skew against a snapshot transaction) must therefore commit.
mod mixed_levels_oracle {
    use super::*;
    use crate::Isolation;

    const SLOTS: usize = 3;
    type Map = BTreeMap<Vec<u8>, Vec<u8>>;
    /// The tracker's refusal text, the only fact taken from the implementation.
    const CYCLE: &str = "dependency cycle";
    /// The first-committer refusal text, which the model predicts exactly.
    const CHANGED: &str = "changed after it began";

    #[derive(Debug, Clone)]
    enum MOp {
        Begin(usize, Isolation),
        Put(usize, Vec<u8>, Vec<u8>),
        Delete(usize, Vec<u8>),
        Get(usize, Vec<u8>),
        Commit(usize),
        Rollback(usize),
        Purge,
        Checkpoint,
        Crash(Pick),
        Reopen,
        Check,
    }

    /// Short keys over two letters, so transactions collide often.
    fn mkey() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(prop::sample::select(vec![b'a', b'b']), 1..=2)
    }

    /// Every key `mkey` can produce.
    fn mkeys() -> Vec<Vec<u8>> {
        ["a", "b", "aa", "ab", "ba", "bb"]
            .iter()
            .map(|k| k.as_bytes().to_vec())
            .collect()
    }

    fn mlevel() -> impl Strategy<Value = Isolation> {
        prop_oneof![
            2 => Just(Isolation::Serializable),
            1 => Just(Isolation::Snapshot),
            1 => Just(Isolation::ReadCommitted),
        ]
    }

    fn mop() -> impl Strategy<Value = MOp> {
        let s = 0..SLOTS;
        prop_oneof![
            4 => (s.clone(), mlevel()).prop_map(|(s, l)| MOp::Begin(s, l)),
            3 => s.clone().prop_map(MOp::Commit),
            1 => s.clone().prop_map(MOp::Rollback),
            8 => (s.clone(), mkey(), value()).prop_map(|(s, k, v)| MOp::Put(s, k, v)),
            3 => (s.clone(), mkey()).prop_map(|(s, k)| MOp::Delete(s, k)),
            4 => (s, mkey()).prop_map(|(s, k)| MOp::Get(s, k)),
            1 => Just(MOp::Purge),
            1 => Just(MOp::Checkpoint),
            1 => pick().prop_map(MOp::Crash),
            1 => Just(MOp::Reopen),
            1 => Just(MOp::Check),
        ]
    }

    /// One open transaction. `touched` is every key it holds the lock on, and `wrote` is the subset
    /// it changed, which its commit makes committed. `snapshot` is the committed state when it
    /// began. `doomed` means a first-committer refusal, which the model predicts. `peer` means
    /// another serializable transaction was open at the same time (see the module comment).
    #[derive(Debug, Default)]
    struct MSlot {
        id: Option<TxnId>,
        level: Isolation,
        begin_seq: u64,
        snapshot: Map,
        touched: BTreeSet<Vec<u8>>,
        wrote: BTreeSet<Vec<u8>>,
        doomed: bool,
        peer: bool,
    }

    /// What the transaction in `slot` must see for `key`: its own write if it has one, otherwise
    /// the snapshot for a serializable or snapshot transaction, or the newest commit for read
    /// committed.
    fn view(slot: &MSlot, committed: &Map, live: &Map, key: &[u8]) -> Option<Vec<u8>> {
        if slot.touched.contains(key) {
            live.get(key).cloned()
        } else if slot.level == Isolation::ReadCommitted {
            committed.get(key).cloned()
        } else {
            slot.snapshot.get(key).cloned()
        }
    }

    /// Whether a write to `key` must be refused as first committer: the transaction is not read
    /// committed, it does not already hold the key, and a commit changed the key after it began.
    /// Only meaningful for a write the lock check has let through.
    fn first_committer_refuses(
        slot: &MSlot,
        changed_at: &BTreeMap<Vec<u8>, u64>,
        key: &[u8],
    ) -> bool {
        slot.level != Isolation::ReadCommitted
            && !slot.touched.contains(key)
            && changed_at.get(key).is_some_and(|&seq| seq > slot.begin_seq)
    }

    /// Ends a transaction the tree has rolled back or refused: its keys revert to their committed
    /// values, and its locks go.
    fn end_slot(
        slot: &mut MSlot,
        committed: &Map,
        live: &mut Map,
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
        *slot = MSlot::default();
    }

    /// Whether a tracker refusal text is the dependency-cycle one.
    fn is_cycle(msg: &str) -> bool {
        msg.contains(CYCLE)
    }

    /// Accepts a tracker refusal of `slot`, or fails. Only a serializable transaction can be
    /// refused, and only one with a serializable peer.
    fn accept_cycle(slot: &MSlot) -> Result<(), TestCaseError> {
        prop_assert_eq!(slot.level, Isolation::Serializable);
        prop_assert!(
            slot.peer,
            "the tracker refused a transaction with no serializable transaction open alongside it"
        );
        Ok(())
    }

    /// Runs `ops` against the tree and the model. Returns how many tracker refusals happened. The
    /// model accepts each one and rolls the transaction back on both sides, but does not predict it.
    fn run(ops: &[MOp], cache: usize) -> Result<usize, TestCaseError> {
        let vfs = SimVfs::new();
        let mut tree = Some(BTree::create(&vfs, PATH, PAGE, cache).unwrap());
        let mut committed: Map = BTreeMap::new();
        let mut live: Map = BTreeMap::new();
        // The commit sequence that last changed each key's committed value.
        let mut changed_at: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        let mut seq: u64 = 0;
        let mut slots: Vec<MSlot> = (0..SLOTS).map(|_| MSlot::default()).collect();
        let mut locks: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        let mut refusals = 0usize;

        for op in ops.iter().cloned() {
            match op {
                MOp::Begin(s, level) => {
                    if slots[s].id.is_none() {
                        let id = tree.as_mut().unwrap().begin_with(level).unwrap();
                        let peers: Vec<usize> = if level == Isolation::Serializable {
                            (0..SLOTS)
                                .filter(|&o| {
                                    o != s
                                        && slots[o].id.is_some()
                                        && slots[o].level == Isolation::Serializable
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        for &o in &peers {
                            slots[o].peer = true;
                        }
                        slots[s] = MSlot {
                            id: Some(id),
                            level,
                            begin_seq: seq,
                            snapshot: committed.clone(),
                            peer: !peers.is_empty(),
                            ..MSlot::default()
                        };
                    }
                }
                MOp::Put(s, k, v) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(
                            tree.as_mut().unwrap().put(DEAD, &k, &v),
                            Err(Error::NoTransaction)
                        ));
                        continue;
                    };
                    let doomed = slots[s].doomed;
                    let blocked = locks.get(&k).is_some_and(|&o| o != s);
                    let refused =
                        !doomed && !blocked && first_committer_refuses(&slots[s], &changed_at, &k);
                    match tree.as_mut().unwrap().put(id, &k, &v) {
                        Err(Error::Conflict(msg)) if is_cycle(&msg) => {
                            // The tracker refuses before the lock when the transaction is already
                            // doomed, and after it otherwise, so the key is held only if it was
                            // not blocked by another transaction.
                            if !blocked {
                                slots[s].touched.insert(k);
                            }
                            accept_cycle(&slots[s])?;
                            tree.as_mut().unwrap().rollback(id).unwrap();
                            end_slot(&mut slots[s], &committed, &mut live, &mut locks);
                            refusals += 1;
                        }
                        Err(Error::Conflict(_)) if doomed || blocked => {}
                        Err(Error::Conflict(msg)) if refused => {
                            prop_assert!(
                                msg.contains(CHANGED),
                                "first-committer refusal said: {msg}"
                            );
                            locks.insert(k.clone(), s);
                            slots[s].touched.insert(k);
                            slots[s].doomed = true;
                        }
                        Ok(()) if !doomed && !blocked && !refused => {
                            live.insert(k.clone(), v);
                            locks.insert(k.clone(), s);
                            slots[s].touched.insert(k.clone());
                            slots[s].wrote.insert(k);
                        }
                        other => {
                            prop_assert!(
                                false,
                                "put: {other:?} (doomed {doomed}, blocked {blocked}, refused {refused})"
                            );
                        }
                    }
                }
                MOp::Delete(s, k) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(
                            tree.as_mut().unwrap().delete(DEAD, &k),
                            Err(Error::NoTransaction)
                        ));
                        continue;
                    };
                    let doomed = slots[s].doomed;
                    let blocked = locks.get(&k).is_some_and(|&o| o != s);
                    let refused =
                        !doomed && !blocked && first_committer_refuses(&slots[s], &changed_at, &k);
                    match tree.as_mut().unwrap().delete(id, &k) {
                        Err(Error::Conflict(msg)) if is_cycle(&msg) => {
                            if !blocked {
                                slots[s].touched.insert(k);
                            }
                            accept_cycle(&slots[s])?;
                            tree.as_mut().unwrap().rollback(id).unwrap();
                            end_slot(&mut slots[s], &committed, &mut live, &mut locks);
                            refusals += 1;
                        }
                        Err(Error::Conflict(_)) if doomed || blocked => {}
                        Err(Error::Conflict(msg)) if refused => {
                            prop_assert!(
                                msg.contains(CHANGED),
                                "first-committer refusal said: {msg}"
                            );
                            locks.insert(k.clone(), s);
                            slots[s].touched.insert(k);
                            slots[s].doomed = true;
                        }
                        Ok(present) if !doomed && !blocked && !refused => {
                            let expected = view(&slots[s], &committed, &live, &k).is_some();
                            prop_assert_eq!(present, expected);
                            if present {
                                live.remove(&k);
                                slots[s].wrote.insert(k.clone());
                            }
                            locks.insert(k.clone(), s);
                            slots[s].touched.insert(k);
                        }
                        other => {
                            prop_assert!(
                                false,
                                "delete: {other:?} (doomed {doomed}, blocked {blocked}, refused {refused})"
                            );
                        }
                    }
                }
                MOp::Get(s, k) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(
                            tree.as_mut().unwrap().get(DEAD, &k),
                            Err(Error::NoTransaction)
                        ));
                        continue;
                    };
                    let doomed = slots[s].doomed;
                    match (doomed, tree.as_mut().unwrap().get(id, &k)) {
                        (true, Err(Error::Conflict(_))) => {}
                        (false, Ok(got)) => {
                            prop_assert_eq!(got, view(&slots[s], &committed, &live, &k));
                        }
                        (false, Err(Error::Conflict(msg))) if is_cycle(&msg) => {
                            accept_cycle(&slots[s])?;
                            tree.as_mut().unwrap().rollback(id).unwrap();
                            end_slot(&mut slots[s], &committed, &mut live, &mut locks);
                            refusals += 1;
                        }
                        (doomed, other) => {
                            prop_assert!(false, "get: {other:?} (doomed {doomed})");
                        }
                    }
                }
                MOp::Commit(s) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(
                            tree.as_mut().unwrap().commit(DEAD),
                            Err(Error::NoTransaction)
                        ));
                        continue;
                    };
                    let doomed = slots[s].doomed;
                    match (doomed, tree.as_mut().unwrap().commit(id)) {
                        (false, Ok(())) => {
                            seq += 1;
                            for k in std::mem::take(&mut slots[s].wrote) {
                                changed_at.insert(k, seq);
                            }
                            for k in std::mem::take(&mut slots[s].touched) {
                                match live.get(&k) {
                                    Some(v) => {
                                        committed.insert(k.clone(), v.clone());
                                    }
                                    None => {
                                        committed.remove(&k);
                                    }
                                }
                                locks.remove(&k);
                            }
                            slots[s] = MSlot::default();
                        }
                        // A doomed transaction cannot commit, and the tree has rolled it back.
                        (true, Err(Error::Conflict(_))) => {
                            end_slot(&mut slots[s], &committed, &mut live, &mut locks);
                        }
                        // The tree rolls the transaction back itself when it refuses a commit.
                        (false, Err(Error::Conflict(msg))) if is_cycle(&msg) => {
                            accept_cycle(&slots[s])?;
                            end_slot(&mut slots[s], &committed, &mut live, &mut locks);
                            refusals += 1;
                        }
                        (doomed, other) => {
                            prop_assert!(false, "commit: {other:?} (doomed {doomed})");
                        }
                    }
                }
                MOp::Rollback(s) => {
                    let Some(id) = slots[s].id else {
                        prop_assert!(matches!(
                            tree.as_mut().unwrap().rollback(DEAD),
                            Err(Error::NoTransaction)
                        ));
                        continue;
                    };
                    tree.as_mut().unwrap().rollback(id).unwrap();
                    end_slot(&mut slots[s], &committed, &mut live, &mut locks);
                }
                MOp::Checkpoint => {
                    tree.as_mut().unwrap().checkpoint().unwrap();
                }
                MOp::Purge => {
                    // Purge must not change what any open transaction sees, for any key.
                    let t = tree.as_mut().unwrap();
                    t.purge().unwrap();
                    t.check().unwrap();
                    prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
                    for slot in slots.iter_mut() {
                        let Some(id) = slot.id.filter(|_| !slot.doomed) else {
                            continue;
                        };
                        for key in mkeys() {
                            match tree.as_mut().unwrap().get(id, &key) {
                                Ok(got) => {
                                    prop_assert_eq!(got, view(slot, &committed, &live, &key));
                                }
                                // The sweep's reads are dependencies too, so the tracker may refuse
                                // the reader here.
                                Err(Error::Conflict(msg)) if is_cycle(&msg) => {
                                    accept_cycle(slot)?;
                                    tree.as_mut().unwrap().rollback(id).unwrap();
                                    end_slot(slot, &committed, &mut live, &mut locks);
                                    refusals += 1;
                                    break;
                                }
                                Err(e) => {
                                    prop_assert!(false, "sweep get failed: {e}");
                                }
                            }
                        }
                    }
                }
                MOp::Crash(p) => {
                    tree.take();
                    vfs.crash(p.mode());
                    tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                    live = committed.clone();
                    slots = (0..SLOTS).map(|_| MSlot::default()).collect();
                    locks.clear();
                    let t = tree.as_mut().unwrap();
                    t.check().unwrap();
                    prop_assert_eq!(t.entries().unwrap(), model_entries(&committed));
                }
                MOp::Reopen => {
                    // A clean close with transactions open: recovery must roll them back.
                    tree.take();
                    tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                    live = committed.clone();
                    slots = (0..SLOTS).map(|_| MSlot::default()).collect();
                    locks.clear();
                    let t = tree.as_mut().unwrap();
                    t.check().unwrap();
                    prop_assert_eq!(t.entries().unwrap(), model_entries(&committed));
                }
                MOp::Check => {
                    let t = tree.as_mut().unwrap();
                    t.check().unwrap();
                    prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
                }
            }
        }
        let t = tree.as_mut().unwrap();
        t.check().unwrap();
        prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
        Ok(refusals)
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

        /// Model. See the module comment for the expectations at each level.
        #[test]
        fn serializable_snapshot_and_read_committed_transactions_match_the_model(
            ops in prop::collection::vec(mop(), 1..300),
            cache in 2usize..=6,
        ) {
            run(&ops, cache)?;
        }
    }

    fn put(s: usize, k: &str, v: &str) -> MOp {
        MOp::Put(s, k.as_bytes().to_vec(), v.as_bytes().to_vec())
    }

    fn get(s: usize, k: &str) -> MOp {
        MOp::Get(s, k.as_bytes().to_vec())
    }

    /// Commits `a = v0` from a setup transaction, so later transactions begin on it.
    fn seed_a() -> Vec<MOp> {
        vec![
            MOp::Begin(0, Isolation::Snapshot),
            put(0, "a", "v0"),
            MOp::Commit(0),
        ]
    }

    #[test]
    fn serializable_reader_keeps_its_snapshot_beside_a_snapshot_writer() {
        let mut ops = seed_a();
        ops.extend([
            MOp::Begin(1, Isolation::Serializable),
            get(1, "a"),
            MOp::Begin(2, Isolation::Snapshot),
            put(2, "a", "v1"),
            MOp::Commit(2),
            get(1, "a"),
            put(1, "b", "x"),
            MOp::Commit(1),
            MOp::Check,
        ]);
        assert_eq!(run(&ops, 4).unwrap(), 0);
    }

    /// A reader's write to a key that a snapshot writer committed over is refused by first committer,
    /// at both snapshot-based levels. Every later call on the reader then fails until it ends.
    #[test]
    fn first_committer_refuses_the_reader_of_a_snapshot_writer() {
        for reader in [Isolation::Serializable, Isolation::Snapshot] {
            let mut ops = seed_a();
            ops.extend([
                MOp::Begin(1, reader),
                get(1, "a"),
                MOp::Begin(2, Isolation::Snapshot),
                put(2, "a", "v1"),
                MOp::Commit(2),
                get(1, "a"),
                put(1, "a", "z"),
                get(1, "a"),
                MOp::Commit(1),
                MOp::Check,
            ]);
            assert_eq!(run(&ops, 4).unwrap(), 0, "{reader:?}");
        }
    }

    /// A read-committed writer commits over a serializable transaction's read. The reader keeps
    /// its snapshot and commits, because the read-committed write adds no dependency. A later write
    /// by the reader to that key is refused as first committer.
    #[test]
    fn read_committed_writer_over_a_serializable_read_commits_and_later_writes_are_refused() {
        let mut base = seed_a();
        base.extend([
            MOp::Begin(1, Isolation::Serializable),
            get(1, "a"),
            MOp::Begin(2, Isolation::ReadCommitted),
            put(2, "a", "v1"),
            MOp::Commit(2),
            get(1, "a"),
        ]);

        let mut commits = base.clone();
        commits.extend([MOp::Commit(1), MOp::Check]);
        assert_eq!(run(&commits, 4).unwrap(), 0);

        let mut refused = base;
        refused.extend([put(1, "a", "z"), MOp::Commit(1), MOp::Check]);
        assert_eq!(run(&refused, 4).unwrap(), 0);
    }

    /// Each level sees the newest commit or its snapshot, as its rule says. Only read committed is
    /// free of the first-committer rule, so its later write to the changed key succeeds.
    #[test]
    fn read_committed_sees_the_newest_commit_and_the_others_do_not() {
        for level in [
            Isolation::Serializable,
            Isolation::Snapshot,
            Isolation::ReadCommitted,
        ] {
            let mut ops = seed_a();
            ops.extend([
                MOp::Begin(1, level),
                get(1, "a"),
                MOp::Begin(2, Isolation::Snapshot),
                put(2, "a", "v1"),
                MOp::Commit(2),
                get(1, "a"),
                put(1, "a", "z"),
                MOp::Commit(1),
                MOp::Check,
            ]);
            assert_eq!(run(&ops, 4).unwrap(), 0, "{level:?}");
        }
    }

    /// Serializable write skew against a snapshot transaction. The snapshot side records no
    /// dependency and no serializable peer exists, so no pivot forms and both commit.
    #[test]
    fn serializable_write_skew_against_a_snapshot_transaction_commits_on_both_sides() {
        let ops = [
            MOp::Begin(0, Isolation::Snapshot),
            put(0, "a", "a0"),
            put(0, "b", "b0"),
            MOp::Commit(0),
            MOp::Begin(1, Isolation::Serializable),
            MOp::Begin(2, Isolation::Snapshot),
            get(1, "a"),
            get(2, "b"),
            put(1, "b", "b1"),
            put(2, "a", "a1"),
            MOp::Commit(1),
            MOp::Commit(2),
            MOp::Check,
        ];
        assert_eq!(run(&ops, 4).unwrap(), 0);
    }

    /// Serializable write skew between two serializable transactions. The tracker refuses one of
    /// them, which the model accepts. This pins that the accepted refusal path runs at all.
    #[test]
    fn serializable_write_skew_is_refused_once_and_the_model_accepts_it() {
        let ops = [
            MOp::Begin(0, Isolation::Snapshot),
            put(0, "a", "a0"),
            put(0, "b", "b0"),
            MOp::Commit(0),
            MOp::Begin(1, Isolation::Serializable),
            MOp::Begin(2, Isolation::Serializable),
            get(1, "a"),
            get(2, "b"),
            put(1, "b", "b1"),
            put(2, "a", "a1"),
            MOp::Commit(1),
            MOp::Commit(2),
            MOp::Check,
        ];
        assert_eq!(run(&ops, 4).unwrap(), 1);
    }
}
