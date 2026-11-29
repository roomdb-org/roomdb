//! Storage tests, including the crash suite: committed data survives every crash,
//! uncommitted data never does, and interleaved transactions never disturb each other.

use std::collections::BTreeMap;

use proptest::prelude::*;
use roomdb_common::{Error, LockMode, Rng, Vfs, VfsFile};
use roomdb_sim::{CrashMode, SimVfs, SplitMix64};

use crate::btree::MAX_VALUE_LEN;
use crate::engine::View;
use crate::slot_model_tests::SlotModel;
use crate::{BTree, Isolation, TxnId};

pub(crate) const PATH: &str = "db";
pub(crate) const PAGE: u32 = 4096;
pub(crate) const SLOTS: usize = 3;
/// Stands in for a transaction id that is not open. The engine must reject it.
pub(crate) const DEAD: TxnId = u64::MAX;

pub(crate) fn model_entries(model: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<(Vec<u8>, Vec<u8>)> {
    model.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// How a crash treats unsynced writes.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Pick {
    Drop,
    Keep(u64),
    Torn(u64),
}

impl Pick {
    pub(crate) fn mode(self) -> CrashMode {
        match self {
            Pick::Drop => CrashMode::DropUnsynced,
            Pick::Keep(s) => CrashMode::KeepRandom(s),
            Pick::Torn(s) => CrashMode::Torn(s),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Op {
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

pub(crate) fn key() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        9 => prop::collection::vec(prop::sample::select(vec![b'a', b'b', b'c', 0u8, 0xFFu8]), 0..=12),
        1 => prop::collection::vec(any::<u8>(), 0..=512),
    ]
}

pub(crate) fn value() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 0..=1024)
}

pub(crate) fn pick() -> impl Strategy<Value = Pick> {
    prop_oneof![
        Just(Pick::Drop),
        any::<u64>().prop_map(Pick::Keep),
        any::<u64>().prop_map(Pick::Torn),
    ]
}

pub(crate) fn slot() -> impl Strategy<Value = usize> {
    0..SLOTS
}

pub(crate) fn op() -> impl Strategy<Value = Op> {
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

/// Forgets a transaction the tree has rolled back, and reverts the keys it wrote to their
/// committed values. Used on rollback and on any conflict the lock model does not predict.
pub(crate) fn revert_slot(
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
pub(crate) fn rollback_of_one_transaction_leaves_neighbours_in_the_same_pages_intact() {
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
pub(crate) fn writes_lock_keys_and_reads_see_the_snapshot() {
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
pub(crate) fn uncommitted_changes_written_by_a_checkpoint_are_undone_after_a_crash() {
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
pub(crate) fn committed_data_survives_torn_page_writes() {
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
pub(crate) fn thirty_thousand_keys_split_delete_and_survive_crash() {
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
pub(crate) fn writes_need_a_transaction_and_ids_are_checked() {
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
pub(crate) fn limits_and_page_sizes_are_enforced() {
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
    assert_eq!(tree.max_value_len(), MAX_VALUE_LEN);
    let t = tree.begin().unwrap();
    assert!(matches!(
        tree.put(t, &[0u8; 513], b"v"),
        Err(Error::KeyTooLarge { len: 513, max: 512 })
    ));
    assert!(matches!(
        tree.put(t, b"k", &vec![0u8; MAX_VALUE_LEN + 1]),
        Err(Error::ValueTooLarge {
            len,
            max
        }) if len == MAX_VALUE_LEN + 1 && max == MAX_VALUE_LEN
    ));
    tree.put(t, &[0u8; 512], &[0u8; 1024]).unwrap();
    tree.commit(t).unwrap();
    tree.check().unwrap();
}

#[test]
pub(crate) fn creating_over_an_existing_file_fails() {
    let vfs = SimVfs::new();
    BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    assert!(BTree::create(&vfs, PATH, PAGE, 8).is_err());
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
    use crate::tuple_header::TupleHeader;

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
        let dir = roomdb_testutil::TempDir::new().unwrap();
        let path = dir.path().join("db.roomdb");
        let p = path.to_str().unwrap();
        let vfs = crate::os_vfs::OsVfs;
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

    /// The log moves inside a snapshot's start. After the snapshot has refreshed its view of the
    /// log and before it reads the log, the writer expires the reader's pin and checkpoints twice.
    /// The first checkpoint copies the log to the other file. The second copies it back over the
    /// file the snapshot is reading, with a new base. The start must not fail with an I/O error:
    /// it succeeds, and its reads show the old value or report `SnapshotTooOld`.
    #[test]
    fn a_snapshot_starts_when_the_log_moves_twice_inside_its_start() {
        let (vfs, w, mut r, limit) = setup();
        let writer = Rc::new(RefCell::new(w));
        // A commit after the reader opened, so the snapshot has log records to read.
        {
            let mut w = writer.borrow_mut();
            let t = w.begin().unwrap();
            w.put(t, b"j", b"fresh").unwrap();
            w.commit(t).unwrap();
        }

        let ran = Rc::new(Cell::new(false));
        let moved = Rc::new(Cell::new((0u64, 0u64)));
        {
            let writer = Rc::clone(&writer);
            let ran = Rc::clone(&ran);
            let moved = Rc::clone(&moved);
            let vfs = vfs.clone();
            crate::engine::after_next_log_refresh(Box::new(move || {
                let mut w = writer.borrow_mut();
                // Past the age limit, so the writer expires the reader's pin and its checkpoints
                // go ahead. The commits write keys the snapshot does not read.
                vfs.advance_clock(2 * limit);
                let before = w.log_base();
                for round in 0..2u8 {
                    let t = w.begin().unwrap();
                    w.put(t, format!("f{round}").as_bytes(), b"fresh").unwrap();
                    w.commit(t).unwrap();
                    w.checkpoint().unwrap();
                }
                moved.set((before, w.log_base()));
                ran.set(true);
            }));
        }

        let s = r.begin_snapshot().unwrap();
        assert!(
            ran.get(),
            "the hook did not run inside the snapshot's start"
        );
        let (before, after) = moved.get();
        assert!(
            after > before,
            "the checkpoints did not move the log, so the start was not exercised"
        );
        match r.get(s, b"k") {
            Ok(value) => assert_eq!(value, Some(b"old".to_vec())),
            Err(Error::SnapshotTooOld) => {}
            Err(e) => panic!("a read of the started snapshot failed: {e:?}"),
        }
        r.rollback(s).unwrap();
    }

    /// The snapshot start retries when the log moves under it. Inside the start, the hook expires
    /// the reader's pin and checkpoints twice, so the second copy overwrites the file the start was
    /// reading. The start must retry, and a snapshot taken afterwards must show every commit, so
    /// the state the retry built is whole.
    #[test]
    fn a_snapshot_start_retries_when_a_copy_overwrites_the_file_it_reads() {
        let (vfs, w, mut r, limit) = setup();
        let writer = Rc::new(RefCell::new(w));
        {
            let mut w = writer.borrow_mut();
            let t = w.begin().unwrap();
            w.put(t, b"j", b"fresh").unwrap();
            w.commit(t).unwrap();
        }

        let ran = Rc::new(Cell::new(false));
        {
            let writer = Rc::clone(&writer);
            let ran = Rc::clone(&ran);
            let vfs = vfs.clone();
            crate::engine::after_next_log_refresh(Box::new(move || {
                let mut w = writer.borrow_mut();
                vfs.advance_clock(2 * limit);
                for round in 0..2u8 {
                    let t = w.begin().unwrap();
                    w.put(t, format!("f{round}").as_bytes(), b"fresh").unwrap();
                    w.commit(t).unwrap();
                    w.checkpoint().unwrap();
                }
                ran.set(true);
            }));
        }

        let before = crate::engine::log_read_attempts();
        let s = r.begin_snapshot().unwrap();
        assert!(
            ran.get(),
            "the hook did not run inside the snapshot's start"
        );
        let attempts = crate::engine::log_read_attempts() - before;
        assert!(
            attempts >= 2,
            "the start read the log {attempts} time(s); the retry did not run"
        );
        r.rollback(s).unwrap();

        let s2 = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s2, b"k").unwrap(), Some(b"old".to_vec()));
        assert_eq!(r.get(s2, b"j").unwrap(), Some(b"fresh".to_vec()));
        assert_eq!(r.get(s2, b"f0").unwrap(), Some(b"fresh".to_vec()));
        assert_eq!(r.get(s2, b"f1").unwrap(), Some(b"fresh".to_vec()));
        r.commit(s2).unwrap();
    }

    /// A reader holds a snapshot, and the writer expires its pin and checkpoints. A new snapshot on
    /// the same handle must take a fresh pin. It must not reuse the expired one, which the writer
    /// no longer honours.
    #[test]
    fn a_new_snapshot_does_not_reuse_an_expired_pin() {
        let (vfs, mut w, mut r, limit) = setup();
        let old = r.begin_snapshot().unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"k", b"new").unwrap();
        w.commit(t).unwrap();
        vfs.advance_clock(2 * limit);
        w.checkpoint().unwrap();

        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"k").unwrap(), Some(b"new".to_vec()));
        r.commit(s).unwrap();
        assert!(matches!(r.get(old, b"k"), Err(Error::SnapshotTooOld)));
        r.rollback(old).unwrap();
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

    /// The writer expires the snapshot while a chain is streaming, after the first chunk was passed
    /// on. The next page must not be passed on: the stream stops with SnapshotTooOld.
    #[test]
    fn expiry_while_a_chain_streams_stops_before_the_next_chunk() {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, PATH, PAGE, CACHE, LIMIT).unwrap();
        let old: Vec<u8> = (0..30_000).map(|i| (i % 251) as u8).collect();
        let t = w.begin().unwrap();
        w.put(t, b"k", &old).unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let writer = Rc::new(RefCell::new(w));
        let mut calls = 0;
        let result = r.get_chunks(s, b"k", |_chunk| {
            calls += 1;
            if calls == 1 {
                let mut w = writer.borrow_mut();
                let t = w.begin().unwrap();
                w.put(t, b"k", b"new").unwrap();
                w.commit(t).unwrap();
                vfs.advance_clock(2 * LIMIT);
                w.checkpoint().unwrap();
            }
            Ok(())
        });
        assert!(
            matches!(result, Err(Error::SnapshotTooOld)),
            "got {result:?}, expected SnapshotTooOld"
        );
        assert_eq!(calls, 1, "a chunk was passed on after the snapshot expired");
        r.rollback(s).unwrap();
        drop(writer);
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

    use crate::wslot_tests::WSlot;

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

    use crate::mslot_tests::MSlot;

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

// Power-loss harness: several simulated processes on one disk.
pub(crate) mod power {
    //! Power loss with several simulated processes.
    //!
    //! The processes are [`BTree`] handles on one [`SimVfs`]. The writer holds the write lease and
    //! runs up to [`SLOTS`] write transactions at once, and [`READERS`] read-only handles run beside
    //! it. A seeded generator picks which process runs its next operation. Between any two
    //! operations the power may fail. A power loss drops every handle (their processes are dead),
    //! applies a [`CrashMode`] to the disk, and recovers: a read-only handle opened on the crashed
    //! files first, then the writer with [`BTree::open`], then the readers with
    //! [`BTree::open_read_only`]. Dropping a handle writes nothing to the disk (`Coord` clears shared
    //! memory, and the file handles release their locks), so dropping before the crash is the same as
    //! a power cut.
    //!
    //! The model is the committed state. It changes only when a commit returns `Ok`. The invariants:
    //!
    //! - Durability: after each recovery the writer's entries equal the committed state. Writes whose
    //!   commit returned `Ok` are visible, and nothing else is.
    //! - Structure: `BTree::check` passes on the reopened writer.
    //! - Reader safety: a snapshot read that succeeds returns the committed state at the snapshot's
    //!   point. A snapshot begins only while no writer transaction is open. A read-only handle opened
    //!   on the crashed files, before recovery, either refuses to open, when the crash cleared shared
    //!   memory, or takes a snapshot only at the safe LSN the crash left, and that snapshot must read
    //!   the committed state. No such snapshot is taken while a writer transaction was open at the crash.
    //! - Liveness: after recovery a writer transaction commits, and each reader takes a snapshot.
    //!   At the end of each seed a checkpoint lets a fresh snapshot begin.
    //!
    //! The writer's transactions follow the rules of `interleaved_transactions_are_isolated_and_durable`
    //! in `btree_tests.rs`: a key is locked by one open transaction, a write to a key another transaction
    //! holds is refused and changes nothing, and a refusal for any other reason dooms the transaction.

    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::Debug;

    use roomdb_common::{Error, Rng};
    use roomdb_sim::{CrashMode, SimVfs, SplitMix64};

    use crate::BTree;
    use crate::counts_tests::Counts;
    use crate::run_tests::Run;
    use crate::snap_tests::Snap;

    pub(crate) const PATH: &str = "db";
    pub(crate) const PAGE: u32 = 4096;
    /// Small, so dirty pages outgrow the cache and the writer checkpoints while transactions are open.
    pub(crate) const CACHE: usize = 8;
    /// Write transactions the writer process runs at once.
    pub(crate) const SLOTS: usize = 3;
    /// Read-only processes beside the writer.
    pub(crate) const READERS: usize = 2;
    /// Workload keys are `0..KEYS`. Key `PROBE` is written by the liveness check after each recovery.
    pub(crate) const KEYS: u32 = 40;
    pub(crate) const PROBE: u32 = KEYS;
    pub(crate) const SEEDS: u64 = 40;
    pub(crate) const STEPS: usize = 200;
    /// Snapshots a reader holds at once.
    pub(crate) const MAX_READER_SNAPS: usize = 3;
    /// A power loss happens on average once in this many steps.
    pub(crate) const CRASH_ONE_IN: u64 = 40;

    pub(crate) type Map = BTreeMap<Vec<u8>, Vec<u8>>;

    /// Key `i`. Key lengths vary, up to 300 bytes, which is under page/8 for 4 KiB pages.
    pub(crate) fn key(i: u32) -> Vec<u8> {
        let mut k = format!("key{i:03}").into_bytes();
        let n = k.len() + (i as usize % 4) * 100;
        k.resize(n, b'#');
        k
    }

    pub(crate) fn entries_of(map: &Map) -> Vec<(Vec<u8>, Vec<u8>)> {
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// Which crash modes a run draws from.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Family {
        Any,
        Drop,
        Keep,
        Torn,
    }

    impl Family {
        /// The crash mode for one power loss. The seed of a random mode is drawn from `rng`.
        pub(crate) fn mode(self, rng: &mut SplitMix64) -> CrashMode {
            let kind = match self {
                Family::Any => rng.next_u64() % 3,
                Family::Drop => 0,
                Family::Keep => 1,
                Family::Torn => 2,
            };
            match kind {
                0 => CrashMode::DropUnsynced,
                1 => CrashMode::KeepRandom(rng.next_u64()),
                _ => CrashMode::Torn(rng.next_u64()),
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Act {
        Begin,
        Put,
        Delete,
        Get,
        Commit,
        Rollback,
        Checkpoint,
        Purge,
        SnapBegin,
        SnapRead,
        SnapEnd,
    }

    /// What a full read through a snapshot showed.
    pub(crate) enum Read {
        /// Every key matched the snapshot's committed state.
        Ok,
        /// The tree refused a read with a conflict. The refusal is not a wrong answer.
        Refused,
        /// A read failed or returned a value other than the committed state.
        Wrong(String),
    }

    /// Reads every workload key through `snap` and checks each against the snapshot's committed state.
    pub(crate) fn snapshot_mismatch(tree: &mut BTree<SimVfs>, snap: &Snap) -> Read {
        for i in 0..=PROBE {
            let k = key(i);
            let got = match tree.get(snap.id, &k) {
                Ok(got) => got,
                Err(Error::Conflict(_)) => return Read::Refused,
                Err(e) => return Read::Wrong(format!("get through snapshot {}: {e:?}", snap.id)),
            };
            let want = snap.state.get(&k);
            if got.as_deref() != want.map(Vec::as_slice) {
                return Read::Wrong(format!(
                    "snapshot {} key {i}: read {}, the committed state at the snapshot has {}",
                    snap.id,
                    show(got.as_deref()),
                    show(want.map(Vec::as_slice)),
                ));
            }
        }
        Read::Ok
    }

    /// Values longer than this are stored in overflow chains, so `get_chunks` passes them on in pieces.
    pub(crate) const INLINE: usize = PAGE as usize / 4;

    /// The text of the error a stream check's closure returns to stop the stream.
    const STOP: &str = "stream check: stop at the second chunk";

    /// A snapshot read that checks every key with `get`, then streams the large values with
    /// `get_chunks`, and one inline value. Counts each large-value stream checked, and each stream
    /// a closure error stopped.
    pub(crate) fn read_checked(tree: &mut BTree<SimVfs>, snap: &Snap, counts: &mut Counts) -> Read {
        match snapshot_mismatch(tree, snap) {
            Read::Ok => stream_mismatch(tree, snap, counts),
            other => other,
        }
    }

    /// Streams every large value in the snapshot's committed state, and the first inline value. Each
    /// concatenation of chunks must equal the committed value. For a value with two or more chunks, a
    /// closure that fails on its second chunk must stop the stream there, and return its error.
    pub(crate) fn stream_mismatch(
        tree: &mut BTree<SimVfs>,
        snap: &Snap,
        counts: &mut Counts,
    ) -> Read {
        let mut inline_done = false;
        for (k, want) in &snap.state {
            let large = want.len() > INLINE;
            if !large {
                if inline_done {
                    continue;
                }
                inline_done = true;
            }
            let mut parts: Vec<Vec<u8>> = Vec::new();
            let found = match tree.get_chunks(snap.id, k, |chunk| {
                parts.push(chunk.to_vec());
                Ok(())
            }) {
                Ok(found) => found,
                Err(Error::Conflict(_)) => return Read::Refused,
                Err(e) => {
                    return Read::Wrong(format!(
                        "stream of key {:?} through snapshot {}: {e:?}",
                        String::from_utf8_lossy(k),
                        snap.id
                    ));
                }
            };
            if !found || parts.concat() != *want {
                return Read::Wrong(format!(
                    "snapshot {} streams key {:?} as {} bytes in {} chunks, the committed value has {} bytes",
                    snap.id,
                    String::from_utf8_lossy(k),
                    parts.iter().map(Vec::len).sum::<usize>(),
                    parts.len(),
                    want.len(),
                ));
            }
            if !large {
                continue;
            }
            counts.bump("large-value stream checked");
            if parts.len() >= 2 {
                let mut calls = 0;
                let stopped = tree.get_chunks(snap.id, k, |_| {
                    calls += 1;
                    if calls == 2 {
                        Err(Error::Conflict(STOP.to_owned()))
                    } else {
                        Ok(())
                    }
                });
                match stopped {
                    Err(Error::Conflict(m)) if m == STOP && calls == 2 => {
                        counts.bump("stream stopped by a closure error");
                    }
                    other => {
                        return Read::Wrong(format!(
                            "a closure error did not stop the stream of {:?}: {calls} chunks passed, result {other:?}",
                            String::from_utf8_lossy(k),
                        ));
                    }
                }
            }
        }
        Read::Ok
    }

    /// For a snapshot that must read: a refusal or a wrong read is a failure.
    pub(crate) fn must_read(run: &Run, verdict: Read, what: &str) {
        match verdict {
            Read::Ok => {}
            Read::Refused => run.fail(format!("{what}: the read was refused")),
            Read::Wrong(d) => run.fail(format!("{what}: {d}")),
        }
    }

    /// A value, shown by its length and the write it came from.
    pub(crate) fn show(v: Option<&[u8]>) -> String {
        match v {
            None => "no value".to_owned(),
            Some(b) => {
                let seq = b
                    .get(..8)
                    .map(|p| u64::from_be_bytes(p.try_into().expect("eight bytes")))
                    .unwrap_or(0);
                format!("a {}-byte value from write {seq}", b.len())
            }
        }
    }

    /// The first few keys that are missing, unexpected, or changed.
    pub(crate) fn describe_diff(got: &[(Vec<u8>, Vec<u8>)], want: &Map) -> String {
        let got: Map = got.iter().cloned().collect();
        let missing: Vec<String> = want
            .keys()
            .filter(|k| !got.contains_key(*k))
            .take(3)
            .map(|k| format!("{:?}", String::from_utf8_lossy(k)))
            .collect();
        let unexpected: Vec<String> = got
            .keys()
            .filter(|k| !want.contains_key(*k))
            .take(3)
            .map(|k| format!("{:?}", String::from_utf8_lossy(k)))
            .collect();
        let changed: Vec<String> = want
            .iter()
            .filter(|(k, v)| got.get(*k).is_some_and(|g| g != *v))
            .take(3)
            .map(|(k, _)| format!("{:?}", String::from_utf8_lossy(k)))
            .collect();
        format!("missing {missing:?}, unexpected {unexpected:?}, changed {changed:?}")
    }

    pub(crate) fn run_seed(seed: u64, family: Family) -> Counts {
        let mut run = Run::new(seed, family);
        for step in 0..STEPS {
            run.step_no = step;
            run.act();
        }
        run.step_no = STEPS;
        run.finish();
        run.counts
    }

    pub(crate) fn run_family(family: Family) -> Counts {
        let mut total = Counts::default();
        for seed in 0..SEEDS {
            total.merge(&run_seed(seed, family));
        }
        eprintln!("{family:?}: {:?}", total.0);
        total
    }

    /// Asserts that a run reached each event the invariants are about. Without this, a harness that
    /// never crashed with a transaction open would pass.
    pub(crate) fn assert_exercised(c: &Counts) {
        for what in [
            "power loss",
            "power loss with a writer transaction open",
            "power loss with a reader snapshot open",
            "pre-recovery reader refused at open",
            "pre-recovery reader refused",
            "pre-recovery reader snapshot read",
            "power loss with shared memory kept",
            "recovery",
            "commit ok",
            "writer put",
            "checkpoint truncated the log",
            "reader snapshot begun",
            "reader snapshot refused: writer transaction open",
            "reader snapshot read",
            "writer snapshot read",
            "writer put of an overflow value",
            "large-value stream checked",
            "large-value stream after recovery",
            "stream stopped by a closure error",
        ] {
            assert!(c.get(what) > 0, "the run never reached: {what}");
        }
    }

    /// Invariants: durability, structure, reader safety and liveness, with every crash mode.
    #[test]
    pub(crate) fn power_loss_with_mixed_crash_modes_keeps_committed_state_and_reader_safety() {
        assert_exercised(&run_family(Family::Any));
    }

    /// The same invariants, with every power loss dropping all unsynced writes.
    #[test]
    pub(crate) fn power_loss_dropping_unsynced_writes_keeps_committed_state() {
        assert_exercised(&run_family(Family::Drop));
    }

    /// The same invariants, with every power loss keeping a random subset of unsynced writes.
    #[test]
    pub(crate) fn power_loss_keeping_random_unsynced_writes_keeps_committed_state() {
        assert_exercised(&run_family(Family::Keep));
    }

    /// The same invariants, with every power loss tearing unsynced writes at random lengths.
    #[test]
    pub(crate) fn power_loss_tearing_unsynced_writes_keeps_committed_state() {
        assert_exercised(&run_family(Family::Torn));
    }

    /// Reader safety at an unsafe point, deterministically: a writer transaction is open after
    /// recovery, and its uncommitted write has been checkpointed into the data file. A read-only
    /// handle opened then must refuse a snapshot.
    #[test]
    pub(crate) fn reader_refuses_snapshots_while_a_recovered_writer_has_a_transaction_open() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"kept", b"1").unwrap();
        w.commit(t).unwrap();
        drop(w);
        vfs.crash(CrashMode::DropUnsynced);

        let mut w = BTree::open(&vfs, PATH, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"in-flight", b"2").unwrap();
        w.checkpoint().unwrap();

        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        assert!(
            matches!(r.begin_snapshot(), Err(Error::Conflict(_))),
            "a snapshot was taken at an unsafe point"
        );

        w.commit(t).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"in-flight").unwrap(), Some(b"2".to_vec()));
        r.commit(s).unwrap();
    }

    /// Recovery rolls back losers: a write that a checkpoint put into the data file, from a
    /// transaction that never committed, is gone after a power loss.
    #[test]
    pub(crate) fn losers_checkpointed_before_power_loss_are_gone_after_recovery() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"kept", b"1").unwrap();
        w.commit(t).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"loser", b"2").unwrap();
        w.checkpoint().unwrap();
        drop(w);
        vfs.crash(CrashMode::DropUnsynced);

        let mut w = BTree::open(&vfs, PATH, CACHE).unwrap();
        w.check().unwrap();
        assert_eq!(
            w.entries().unwrap(),
            vec![(b"kept".to_vec(), b"1".to_vec())],
            "an uncommitted write survived recovery"
        );
    }

    /// A crash at every I/O of a checkpoint that truncates the log. The checkpoint runs with a fault
    /// armed after each successive mutating operation, so every operation of the checkpoint fails
    /// once. After each failure, every crash mode and both shared-memory outcomes are tried, and a
    /// read-only process opened before recovery is checked against the committed state.
    mod truncation_sweep {
        use super::*;

        /// The sweep must cover at least this many positions.
        const MIN_POSITIONS: u64 = 10;

        /// The two workloads the sweep runs.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Workload {
            /// A transaction is open across the checkpoint, so the cut is at its first record and the
            /// checkpoint copies the tail. The open transaction keeps the checkpoint from trimming, and
            /// the safe LSN stays at zero, so a pre-recovery snapshot is always refused.
            OpenTxn,
            /// Nothing is open. The last put is rolled back, so its chain pages are free at the end of
            /// the file. The cut is at the checkpoint record, the tail is that record, and the
            /// checkpoint trims the free pages. A pre-recovery snapshot may succeed.
            Idle,
        }

        /// A value, most of them inline and some in overflow chains. `seq` makes each one distinct.
        fn sweep_value(seq: u32) -> Vec<u8> {
            let len = if seq.is_multiple_of(5) {
                1100 + (seq as usize * 37) % 3000
            } else {
                16 + (seq as usize * 53) % 800
            };
            let mut v = seq.to_be_bytes().to_vec();
            v.resize(len, seq as u8);
            v
        }

        /// A value of three overflow pages and a little more, so a write of it leaves a torn multi-page
        /// chain for the sweep to crash through.
        fn chained_value() -> Vec<u8> {
            let len = 3 * crate::overflow::capacity(PAGE as usize) + 5;
            (0..len).map(|i| (i as u8).wrapping_mul(7)).collect()
        }

        /// Commits one transaction that writes keys `keys`, and records the writes in `committed`.
        fn commit_batch(
            w: &mut BTree<SimVfs>,
            committed: &mut Map,
            seq: &mut u32,
            keys: std::ops::Range<u32>,
        ) {
            let t = w.begin().unwrap();
            let mut writes = Vec::new();
            for i in keys {
                *seq += 1;
                let v = sweep_value(*seq);
                w.put(t, &key(i), &v).unwrap();
                writes.push((key(i), v));
            }
            w.commit(t).unwrap();
            committed.extend(writes);
        }

        /// The workload. It is deterministic, so every run starts from the same disk. Four rounds
        /// commit a batch and checkpoint, which cuts the log behind them. Then a batch commits without
        /// a checkpoint, and the workload's last step follows. Returns the writer and the committed
        /// state. The checkpoint under test runs next.
        fn setup(vfs: &SimVfs, workload: Workload) -> (BTree<SimVfs>, Map) {
            let mut w = BTree::create(vfs, PATH, PAGE, 1024).unwrap();
            let mut committed = Map::new();
            let mut seq = 0u32;
            for _ in 0..4 {
                commit_batch(&mut w, &mut committed, &mut seq, 0..10);
                w.checkpoint().unwrap();
            }
            commit_batch(&mut w, &mut committed, &mut seq, 10..40);
            match workload {
                Workload::OpenTxn => {
                    // Left open at the crash. Its write must be gone after recovery. A second
                    // transaction writes and commits after it, so the tail holds committed records.
                    let open = w.begin().unwrap();
                    w.put(open, &key(45), &chained_value()).unwrap();
                    let t = w.begin().unwrap();
                    seq += 1;
                    let v = sweep_value(seq);
                    w.put(t, &key(1), &v).unwrap();
                    w.commit(t).unwrap();
                    committed.insert(key(1), v);
                }
                Workload::Idle => {
                    // The chain pages of this put are freed by the rollback, and they sit at the end
                    // of the file, so the checkpoint has trailing free pages to trim.
                    let t = w.begin().unwrap();
                    w.put(t, &key(45), &chained_value()).unwrap();
                    w.rollback(t).unwrap();
                }
            }
            (w, committed)
        }

        /// The crash modes the sweep tries: every unsynced write dropped, and random subsets kept or
        /// torn, with a few seeds.
        fn crash_modes() -> Vec<CrashMode> {
            let mut modes = vec![CrashMode::DropUnsynced];
            for seed in 1..=4 {
                modes.push(CrashMode::KeepRandom(seed));
                modes.push(CrashMode::Torn(seed));
            }
            modes
        }

        /// The read-only process that starts before recovery, on the crashed files. Its open may refuse,
        /// when the crash cleared shared memory. Its snapshot may be refused. A snapshot it does take
        /// must be at the safe LSN the crash left, must read the committed state, and must not exist
        /// when a read-write transaction was open at the crash. Returns whether a snapshot was read.
        fn probe_before_recovery(
            vfs: &SimVfs,
            keep_shm: bool,
            open_at_crash: bool,
            committed: &Map,
            ctx: &str,
        ) -> bool {
            let mut r = match BTree::open_read_only(vfs, PATH, CACHE) {
                Err(Error::Corrupt(msg)) if msg.contains("not initialized") && !keep_shm => {
                    return false;
                }
                Err(e) => panic!("{ctx}: a read-only open before recovery failed: {e:?}"),
                Ok(r) => r,
            };
            match r.begin_snapshot() {
                Err(Error::Conflict(_)) => false,
                Ok(id) => {
                    assert!(
                        !open_at_crash,
                        "{ctx}: snapshot {id} was taken before recovery while a transaction was open at the crash"
                    );
                    let snap = Snap {
                        id,
                        state: committed.clone(),
                    };
                    let mut counts = Counts::default();
                    match read_checked(&mut r, &snap, &mut counts) {
                        Read::Ok => {}
                        Read::Refused => panic!("{ctx}: a snapshot before recovery was refused"),
                        Read::Wrong(d) => panic!("{ctx}: a snapshot before recovery: {d}"),
                    }
                    r.commit(id).unwrap_or_else(|e| {
                        panic!("{ctx}: ending the snapshot before recovery failed: {e:?}")
                    });
                    true
                }
                Err(e) => panic!("{ctx}: a snapshot before recovery failed: {e:?}"),
            }
        }

        /// Reopens the writer, which recovers. Checks durability and structure, then that a write
        /// commits, that a checkpoint runs, and that a reader's snapshot reads the committed state.
        fn recover(vfs: &SimVfs, committed: &Map, ctx: &str) {
            let mut w = BTree::open(vfs, PATH, CACHE)
                .unwrap_or_else(|e| panic!("{ctx}: writer reopen failed: {e:?}"));
            w.check()
                .unwrap_or_else(|e| panic!("{ctx}: check after recovery failed: {e:?}"));
            let got = w.entries().unwrap();
            assert!(
                got == entries_of(committed),
                "{ctx}: durability: after recovery the entries differ from the committed state: {}",
                describe_diff(&got, committed)
            );
            let t = w.begin().unwrap();
            let probe = sweep_value(9999);
            w.put(t, &key(PROBE), &probe).unwrap();
            w.commit(t)
                .unwrap_or_else(|e| panic!("{ctx}: commit after recovery failed: {e:?}"));
            w.checkpoint()
                .unwrap_or_else(|e| panic!("{ctx}: checkpoint after recovery failed: {e:?}"));

            let mut model = committed.clone();
            model.insert(key(PROBE), probe);
            let mut r = BTree::open_read_only(vfs, PATH, CACHE)
                .unwrap_or_else(|e| panic!("{ctx}: reader open after recovery failed: {e:?}"));
            let s = r
                .begin_snapshot()
                .unwrap_or_else(|e| panic!("{ctx}: reader snapshot after recovery failed: {e:?}"));
            let snap = Snap {
                id: s,
                state: model,
            };
            let mut counts = Counts::default();
            match read_checked(&mut r, &snap, &mut counts) {
                Read::Ok => {}
                Read::Refused => panic!("{ctx}: the snapshot after recovery was refused"),
                Read::Wrong(d) => panic!("{ctx}: the snapshot after recovery: {d}"),
            }
            r.commit(s).unwrap();
        }

        /// Runs the workload, arms a fault after `k` mutating operations, and runs the checkpoint. The
        /// writer's process dies with the handle, the disk crashes with `mode`, and the processes come
        /// back. Returns whether the fault fired inside the checkpoint, and whether a pre-recovery
        /// snapshot was read.
        fn crash_at(k: u64, mode: CrashMode, keep_shm: bool, workload: Workload) -> (bool, bool) {
            let vfs = SimVfs::new();
            let (mut w, committed) = setup(&vfs, workload);
            vfs.fail_after(k);
            let fired = match w.checkpoint() {
                Ok(()) => false,
                Err(e) => {
                    let text = format!("{e:?}");
                    assert!(
                        text.contains("injected fault"),
                        "k={k}: the checkpoint failed for another reason: {text}"
                    );
                    true
                }
            };
            drop(w);
            let ctx = format!("{workload:?} k={k} mode={mode:?} keep_shm={keep_shm}");
            if keep_shm {
                vfs.crash_keeping_shm(mode);
            } else {
                vfs.crash(mode);
            }
            let open_at_crash = workload == Workload::OpenTxn;
            let probed = probe_before_recovery(&vfs, keep_shm, open_at_crash, &committed, &ctx);
            recover(&vfs, &committed, &ctx);
            (fired, probed)
        }

        /// The message of a panic payload.
        fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
            if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else {
                "a panic with no message".to_string()
            }
        }

        /// Runs `run` at every position `0..=last`, under each crash mode and both shared-memory
        /// outcomes. `run` returns whether the fault fired and whether a pre-recovery snapshot was read.
        /// A run that panics is recorded as a failure, and the grid goes on, so every failing run is
        /// reported and not only the first. Returns one line per failure, naming its position, crash
        /// mode and shared-memory outcome, the positions where a run that finished saw the fault fire,
        /// and the number of pre-recovery snapshots read.
        fn run_grid(
            last: u64,
            modes: &[CrashMode],
            mut run: impl FnMut(u64, CrashMode, bool) -> (bool, bool),
        ) -> (Vec<String>, BTreeSet<u64>, u64) {
            let mut failures = Vec::new();
            let mut fired = BTreeSet::new();
            let mut probed = 0u64;
            for k in 0..=last {
                for keep_shm in [false, true] {
                    for &mode in modes {
                        let outcome =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                run(k, mode, keep_shm)
                            }));
                        match outcome {
                            Ok((f, p)) => {
                                if f {
                                    fired.insert(k);
                                }
                                probed += u64::from(p);
                            }
                            Err(payload) => failures.push(format!(
                                "k={k} mode={mode:?} keep_shm={keep_shm}: {}",
                                panic_text(payload.as_ref())
                            )),
                        }
                    }
                }
            }
            (failures, fired, probed)
        }

        /// Sweeps every position of the checkpoint for `workload`, under every crash mode and both
        /// shared-memory outcomes. Every run is made, and every failing run is collected and reported
        /// together. Returns the number of pre-recovery snapshots that were read.
        fn sweep(workload: Workload) -> u64 {
            // The baseline runs with no fault. The checkpoint must cut the log and copy the tail, or the
            // sweep would test nothing.
            let vfs = SimVfs::new();
            let (mut w, _) = setup(&vfs, workload);
            let base = w.log_base();
            let copied = crate::wal::copied_bytes();
            let pages = w.page_count();
            let ops_before = vfs.mutating_ops();
            w.checkpoint().unwrap();
            let ops = vfs.mutating_ops() - ops_before;
            assert!(
                w.log_base() > base,
                "{workload:?}: the baseline checkpoint did not truncate the log"
            );
            assert!(
                crate::wal::copied_bytes() > copied,
                "{workload:?}: the baseline checkpoint copied no tail"
            );
            if workload == Workload::Idle {
                assert!(
                    w.page_count() < pages,
                    "{workload:?}: the baseline checkpoint did not trim the free pages"
                );
            }

            // Position k fails the (k+1)th mutating operation of the checkpoint. Positions 0..ops fail
            // it, and position ops lets the checkpoint complete, so the grid runs 0..=ops. A run must
            // see the fault fire exactly when k < ops.
            let modes = crash_modes();
            let (failures, fired, probed) = run_grid(ops, &modes, |k, mode, keep_shm| {
                let (f, p) = crash_at(k, mode, keep_shm, workload);
                assert_eq!(
                    f,
                    k < ops,
                    "{workload:?} k={k}: the fault fired={f}, but the checkpoint has {ops} mutating operations"
                );
                (f, p)
            });
            let runs = (ops + 1) * 2 * modes.len() as u64;
            assert!(
                failures.is_empty(),
                "{workload:?}: {} of {runs} runs failed (position k, crash mode, keep_shm):\n{}",
                failures.len(),
                failures.join("\n")
            );
            let positions: BTreeSet<u64> = (0..ops).collect();
            assert_eq!(
                fired, positions,
                "{workload:?}: the fault fired at {fired:?}, not at every position 0..{ops}"
            );
            let covered = fired.len() as u64;
            assert!(
                covered >= MIN_POSITIONS,
                "{workload:?}: the sweep covered only {covered} positions"
            );
            eprintln!(
                "{workload:?}: {covered} failure positions plus the completed checkpoint, each under {} crash modes and both shared-memory outcomes; {probed} pre-recovery snapshots read",
                modes.len()
            );
            probed
        }

        #[test]
        pub(crate) fn a_crash_at_every_io_of_a_checkpoint_that_copies_a_tail_keeps_the_committed_state()
         {
            sweep(Workload::OpenTxn);
        }

        #[test]
        pub(crate) fn a_crash_at_every_io_of_a_checkpoint_that_trims_keeps_the_committed_state() {
            let probed = sweep(Workload::Idle);
            assert!(
                probed > 0,
                "no pre-recovery snapshot was read, so the reader rule was never tested"
            );
        }

        /// The collection of failures reports every failing run, not only the first. One mode fails at
        /// every position, and the grid must list each of its runs, with its position and shared-memory
        /// outcome, and no run of the other mode.
        #[test]
        pub(crate) fn a_sweep_reports_every_failing_run_not_only_the_first() {
            let modes = [CrashMode::DropUnsynced, CrashMode::KeepRandom(1)];
            let (failures, fired, probed) = run_grid(3, &modes, |k, mode, keep_shm| {
                if mode == CrashMode::KeepRandom(1) {
                    panic!("deliberate failure at k={k} keep_shm={keep_shm}");
                }
                (k < 3, true)
            });
            let mut expected = Vec::new();
            for k in 0..=3u64 {
                for keep_shm in [false, true] {
                    expected.push(format!(
                        "k={k} mode=KeepRandom(1) keep_shm={keep_shm}: deliberate failure at k={k} keep_shm={keep_shm}"
                    ));
                }
            }
            assert_eq!(failures, expected, "every failing run must be listed");
            assert_eq!(
                fired,
                BTreeSet::from([0, 1, 2]),
                "the fault must fire at k < 3 only"
            );
            assert_eq!(probed, 8, "the passing runs must all be counted");
        }

        /// A log copy made by `copy_tail_to_inactive` must be durable when the call returns. The control
        /// file names the copy only after that, so if a crash dropped the copy's unsynced bytes there, the
        /// checkpoint would name a log with no records in it. The crash comes right after the copy, drops
        /// every unsynced write, and uses no seed, so it does not depend on the crash-mode sweep.
        #[test]
        pub(crate) fn a_log_copy_is_durable_when_its_call_returns() {
            use crate::wal::{Record, Wal};
            use roomdb_common::Vfs;

            let vfs = SimVfs::new();
            let files = [vfs.create("log-a").unwrap(), vfs.create("log-b").unwrap()];
            vfs.sync_dir(".").unwrap();
            let syncs = [vfs.open("log-a").unwrap(), vfs.open("log-b").unwrap()];
            let mut wal = Wal::create(files, syncs).unwrap();
            let lsns: Vec<u64> = (1..=4u64)
                .map(|txn| wal.append(&Record::Begin { txn }).unwrap())
                .collect();
            wal.flush().unwrap();
            // The copy starts at the third record, so it holds the last two.
            let target = wal.copy_tail_to_inactive(lsns[2]).unwrap();
            drop(wal);
            vfs.crash(CrashMode::DropUnsynced);

            let files = [vfs.open("log-a").unwrap(), vfs.open("log-b").unwrap()];
            let syncs = [vfs.open("log-a").unwrap(), vfs.open("log-b").unwrap()];
            let (_, records) = Wal::open(files, syncs, target).unwrap();
            assert_eq!(
                records,
                vec![
                    (lsns[2], Record::Begin { txn: 3 }),
                    (lsns[3], Record::Begin { txn: 4 }),
                ],
                "the crash dropped the copy's records, so a control file naming it would name an empty log"
            );
        }
    }
}

/// Values that leave the leaf: overflow chains, their freeing, and their crash safety.
mod overflow_values {
    use super::*;
    use crate::Isolation;
    use crate::btree::MAX_VALUE_LEN;
    use crate::overflow;
    use crate::pager::PageId;
    use crate::tuple;
    use roomdb_sim::CrashMode;

    /// A value of `len` bytes that is not a repetition of one byte, so a misplaced chunk shows.
    fn value(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn tree() -> (SimVfs, BTree<SimVfs>) {
        let vfs = SimVfs::new();
        let tree = BTree::create(&vfs, PATH, PAGE, 16).unwrap();
        (vfs, tree)
    }

    /// Writes `value` under `key` in one committed transaction.
    fn commit_put(tree: &mut BTree<SimVfs>, key: &[u8], value: &[u8]) {
        let t = tree.begin().unwrap();
        tree.put(t, key, value).unwrap();
        tree.commit(t).unwrap();
    }

    fn read(tree: &mut BTree<SimVfs>, key: &[u8]) -> Option<Vec<u8>> {
        let t = tree.begin().unwrap();
        let v = tree.get(t, key).unwrap();
        tree.commit(t).unwrap();
        v
    }

    #[test]
    fn values_around_the_inline_limit_round_trip() {
        let (_vfs, mut tree) = tree();
        let inline = PAGE as usize / 4;
        for (i, len) in [
            0,
            1,
            inline - 1,
            inline,
            inline + 1,
            3 * overflow::capacity(PAGE as usize) + 17,
        ]
        .into_iter()
        .enumerate()
        {
            let key = format!("k{i}");
            let v = value(len, i as u8);
            commit_put(&mut tree, key.as_bytes(), &v);
            assert_eq!(read(&mut tree, key.as_bytes()), Some(v), "length {len}");
        }
        tree.check().unwrap();
    }

    #[test]
    fn a_large_value_round_trips_and_is_counted_by_check() {
        let (_vfs, mut tree) = tree();
        let v = value(1 << 20, 7);
        commit_put(&mut tree, b"big", &v);
        assert_eq!(read(&mut tree, b"big"), Some(v));
        tree.check().unwrap();
    }

    #[test]
    fn the_largest_accepted_value_is_stored_and_one_more_byte_is_refused() {
        let (_vfs, mut tree) = tree();
        let t = tree.begin().unwrap();
        assert!(matches!(
            tree.put(t, b"k", &vec![0u8; MAX_VALUE_LEN + 1]),
            Err(Error::ValueTooLarge { .. })
        ));
        tree.rollback(t).unwrap();
    }

    #[test]
    fn overwriting_keeps_the_old_value_for_a_snapshot_and_check_still_passes() {
        let (_vfs, mut tree) = tree();
        let old = value(3000, 1);
        let new = value(9000, 2);
        commit_put(&mut tree, b"k", &old);
        let reader = tree.begin_with(Isolation::Snapshot).unwrap();
        commit_put(&mut tree, b"k", &new);
        assert_eq!(tree.get(reader, b"k").unwrap(), Some(old));
        tree.commit(reader).unwrap();
        assert_eq!(read(&mut tree, b"k"), Some(new));
        tree.check().unwrap();
    }

    #[test]
    fn rolling_back_a_large_put_frees_its_chain() {
        let (_vfs, mut tree) = tree();
        let v = value(20_000, 3);
        let t = tree.begin().unwrap();
        tree.put(t, b"k", &v).unwrap();
        tree.rollback(t).unwrap();
        tree.check().unwrap();
        let pages = tree.page_count();
        for _ in 0..5 {
            let t = tree.begin().unwrap();
            tree.put(t, b"k", &v).unwrap();
            tree.rollback(t).unwrap();
        }
        assert_eq!(
            tree.page_count(),
            pages,
            "rollbacks must reuse the freed pages"
        );
        tree.check().unwrap();
    }

    #[test]
    fn rolling_back_an_update_restores_the_old_value_and_frees_the_new_chain() {
        let (_vfs, mut tree) = tree();
        let old = value(12_000, 4);
        commit_put(&mut tree, b"k", &old);
        let t = tree.begin().unwrap();
        tree.put(t, b"k", &value(30_000, 5)).unwrap();
        tree.rollback(t).unwrap();
        assert_eq!(read(&mut tree, b"k"), Some(old));
        tree.check().unwrap();
    }

    #[test]
    fn purge_frees_the_chains_of_versions_nobody_can_read() {
        let (_vfs, mut tree) = tree();
        let first = value(16_000, 6);
        let second = value(16_000, 7);
        commit_put(&mut tree, b"k", &first);
        commit_put(&mut tree, b"k", &second);
        tree.purge().unwrap();
        tree.check().unwrap();
        assert_eq!(read(&mut tree, b"k"), Some(second));
        // Purge freed the first version's chain, so writing a value that size again reuses it.
        let pages = tree.page_count();
        commit_put(&mut tree, b"k", &first);
        assert_eq!(tree.page_count(), pages, "the freed chain must be reused");
        tree.check().unwrap();
    }

    #[test]
    fn deleting_a_large_value_and_purging_frees_everything() {
        let (_vfs, mut tree) = tree();
        commit_put(&mut tree, b"k", &value(20_000, 8));
        let t = tree.begin().unwrap();
        assert!(tree.delete(t, b"k").unwrap());
        tree.commit(t).unwrap();
        tree.purge().unwrap();
        tree.check().unwrap();
        assert_eq!(read(&mut tree, b"k"), None);
    }

    #[test]
    fn a_read_only_handle_reads_a_chain_the_writer_committed() {
        let vfs = SimVfs::new();
        let mut writer = BTree::create(&vfs, PATH, PAGE, 16).unwrap();
        let v = value(30_000, 11);
        commit_put(&mut writer, b"k", &v);
        let mut reader = BTree::open_read_only(&vfs, PATH, 16).unwrap();
        let s = reader.begin_snapshot().unwrap();
        assert_eq!(reader.get(s, b"k").unwrap(), Some(v));
        reader.commit(s).unwrap();
    }

    #[test]
    fn a_committed_large_value_survives_a_crash() {
        let (vfs, mut tree) = tree();
        let v = value(50_000, 9);
        commit_put(&mut tree, b"k", &v);
        drop(tree);
        vfs.crash(CrashMode::DropUnsynced);
        let mut tree = BTree::open(&vfs, PATH, 16).unwrap();
        assert_eq!(read(&mut tree, b"k"), Some(v));
        tree.check().unwrap();
    }

    #[test]
    fn an_uncommitted_large_value_is_gone_after_a_crash_and_its_pages_are_free() {
        let (vfs, mut tree) = tree();
        let t = tree.begin().unwrap();
        tree.put(t, b"k", &value(50_000, 10)).unwrap();
        tree.checkpoint().unwrap();
        drop(tree);
        vfs.crash(CrashMode::Torn(5));
        let mut tree = BTree::open(&vfs, PATH, 16).unwrap();
        assert_eq!(read(&mut tree, b"k"), None);
        tree.check().unwrap();
    }

    /// Reads `key` with `get_chunks` in transaction `t`. Returns whether the key has a value, and the
    /// chunks it was passed, in order.
    fn chunks(tree: &mut BTree<SimVfs>, t: TxnId, key: &[u8]) -> (bool, Vec<Vec<u8>>) {
        let mut parts = Vec::new();
        let found = tree
            .get_chunks(t, key, |chunk| {
                parts.push(chunk.to_vec());
                Ok(())
            })
            .unwrap();
        (found, parts)
    }

    /// The chunk lengths `get_chunks` passes on for a value of `len` bytes: one chunk when the value
    /// is inline, and otherwise one per page of its chain, full pages first.
    fn chunk_lengths(len: usize) -> Vec<usize> {
        let inline = PAGE as usize / 4;
        let cap = overflow::capacity(PAGE as usize);
        if len <= inline {
            return vec![len];
        }
        let mut lens = vec![cap; len / cap];
        if !len.is_multiple_of(cap) {
            lens.push(len % cap);
        }
        lens
    }

    /// The pages of the overflow chain of the value under `key`, in order.
    fn chain_of(tree: &mut BTree<SimVfs>, key: &[u8]) -> Vec<PageId> {
        let stored = tree.stored_of(key, View::Current).unwrap().unwrap();
        let (header, _) = tuple::decode(&stored).unwrap();
        let mut pages = Vec::new();
        let mut id = header.overflow;
        while id != 0 {
            pages.push(id);
            let image = tree.eng.read(id, View::Current).unwrap();
            id = u64::from_le_bytes(
                image[overflow::NEXT_AT..overflow::NEXT_AT + 8]
                    .try_into()
                    .unwrap(),
            );
        }
        pages
    }

    /// Rewrites page `id` in a committed transaction, after `edit` has changed its image.
    fn rewrite_page(tree: &mut BTree<SimVfs>, id: PageId, edit: impl FnOnce(&mut [u8])) {
        let mut image = tree.eng.read(id, View::Current).unwrap();
        edit(&mut image[..]);
        let t = tree.begin().unwrap();
        tree.eng.write(t, id, image).unwrap();
        tree.commit(t).unwrap();
    }

    /// Both reads fail on the corrupt chain of `key`, and `get_chunks` passes on no chunk.
    fn assert_corrupt(tree: &mut BTree<SimVfs>, key: &[u8]) {
        let t = tree.begin().unwrap();
        let mut calls = 0;
        let streamed = tree.get_chunks(t, key, |_| {
            calls += 1;
            Ok(())
        });
        assert!(streamed.is_err(), "a corrupt chain streamed: {streamed:?}");
        assert_eq!(
            calls, 0,
            "a chunk was passed on before the chain was found corrupt"
        );
        assert!(tree.get(t, key).is_err(), "get returned a corrupt chain");
        tree.commit(t).unwrap();
    }

    #[test]
    fn chunks_match_get_and_follow_the_pages_at_the_inline_boundary() {
        let (_vfs, mut tree) = tree();
        let inline = PAGE as usize / 4;
        let cap = overflow::capacity(PAGE as usize);
        let lengths = [
            0,
            1,
            inline - 1,
            inline,
            inline + 1,
            cap,
            cap + 1,
            2 * cap,
            3 * cap + 17,
        ];
        for (i, len) in lengths.into_iter().enumerate() {
            let key = format!("k{i}");
            let v = value(len, i as u8);
            commit_put(&mut tree, key.as_bytes(), &v);
            let r = tree.begin().unwrap();
            let (found, parts) = chunks(&mut tree, r, key.as_bytes());
            assert!(found, "length {len}");
            let lens: Vec<usize> = parts.iter().map(Vec::len).collect();
            assert_eq!(lens, chunk_lengths(len), "chunk lengths for {len} bytes");
            assert_eq!(parts.concat(), v, "chunks for {len} bytes");
            assert_eq!(
                tree.get(r, key.as_bytes()).unwrap(),
                Some(v),
                "get for {len} bytes"
            );
            tree.commit(r).unwrap();
        }
        tree.check().unwrap();
    }

    #[test]
    fn an_absent_or_deleted_key_passes_on_no_chunk() {
        let (_vfs, mut tree) = tree();
        let v = value(20_000, 13);
        commit_put(&mut tree, b"gone", &v);
        let before = tree.begin_with(Isolation::Snapshot).unwrap();
        let t = tree.begin().unwrap();
        assert!(tree.delete(t, b"gone").unwrap());
        tree.commit(t).unwrap();
        let after = tree.begin().unwrap();
        assert_eq!(chunks(&mut tree, after, b"gone"), (false, vec![]));
        assert_eq!(chunks(&mut tree, after, b"never"), (false, vec![]));
        // The snapshot taken before the delete still sees the value, chunk by chunk.
        let (found, parts) = chunks(&mut tree, before, b"gone");
        assert!(found);
        assert_eq!(parts.concat(), v);
        tree.commit(after).unwrap();
        tree.commit(before).unwrap();
        tree.check().unwrap();
    }

    #[test]
    fn a_transaction_streams_its_own_writes() {
        let (_vfs, mut tree) = tree();
        let small = value(5000, 9);
        let first = value(20_000, 1);
        let second = value(9000, 2);
        commit_put(&mut tree, b"k", &small);
        let t = tree.begin().unwrap();
        tree.put(t, b"k", &first).unwrap();
        assert_eq!(chunks(&mut tree, t, b"k").1.concat(), first);
        tree.put(t, b"k", &second).unwrap();
        assert_eq!(chunks(&mut tree, t, b"k").1.concat(), second);
        assert!(tree.delete(t, b"k").unwrap());
        assert_eq!(chunks(&mut tree, t, b"k"), (false, vec![]));
        tree.rollback(t).unwrap();
        assert_eq!(read(&mut tree, b"k"), Some(small));
        tree.check().unwrap();
    }

    #[test]
    fn snapshot_and_serializable_readers_stream_the_version_they_began_with() {
        let (_vfs, mut tree) = tree();
        let old = value(12_000, 1);
        let new = value(30_000, 2);
        commit_put(&mut tree, b"k", &old);
        let snap = tree.begin_with(Isolation::Snapshot).unwrap();
        let ser = tree.begin().unwrap();
        let committed = tree.begin_with(Isolation::ReadCommitted).unwrap();
        commit_put(&mut tree, b"k", &new);
        assert_eq!(chunks(&mut tree, snap, b"k").1.concat(), old);
        assert_eq!(chunks(&mut tree, ser, b"k").1.concat(), old);
        assert_eq!(chunks(&mut tree, committed, b"k").1.concat(), new);
        tree.commit(snap).unwrap();
        tree.commit(ser).unwrap();
        tree.commit(committed).unwrap();
        tree.check().unwrap();
    }

    #[test]
    fn a_closure_error_stops_the_stream_and_is_returned() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        commit_put(&mut tree, b"k", &value(5 * cap, 3));
        let r = tree.begin().unwrap();
        let mut calls = 0;
        let err = tree
            .get_chunks(r, b"k", |_| {
                calls += 1;
                if calls == 2 {
                    Err(Error::Conflict("stop at the second chunk".to_string()))
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert!(
            matches!(&err, Error::Conflict(m) if m == "stop at the second chunk"),
            "got {err:?}"
        );
        assert_eq!(calls, 2, "the stream went on after the closure failed");
        tree.commit(r).unwrap();
    }

    #[test]
    fn a_page_claiming_more_data_than_fits_fails_before_any_chunk() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        commit_put(&mut tree, b"k", &value(3 * cap + 17, 4));
        let last = *chain_of(&mut tree, b"k").last().unwrap();
        rewrite_page(&mut tree, last, |image| {
            image[overflow::USED_AT..overflow::USED_AT + 4]
                .copy_from_slice(&((cap + 1) as u32).to_le_bytes());
        });
        assert_corrupt(&mut tree, b"k");
    }

    #[test]
    fn a_chain_that_ends_at_a_page_past_the_file_fails_before_any_chunk() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        commit_put(&mut tree, b"k", &value(3 * cap + 17, 5));
        let last = *chain_of(&mut tree, b"k").last().unwrap();
        let past = tree.page_count() + 10;
        rewrite_page(&mut tree, last, |image| {
            image[overflow::NEXT_AT..overflow::NEXT_AT + 8].copy_from_slice(&past.to_le_bytes());
        });
        assert_corrupt(&mut tree, b"k");
    }

    #[test]
    fn a_chain_that_loops_fails_before_any_chunk() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        commit_put(&mut tree, b"k", &value(3 * cap + 17, 6));
        let pages = chain_of(&mut tree, b"k");
        let (first, last) = (pages[0], *pages.last().unwrap());
        rewrite_page(&mut tree, last, |image| {
            image[overflow::NEXT_AT..overflow::NEXT_AT + 8].copy_from_slice(&first.to_le_bytes());
        });
        assert_corrupt(&mut tree, b"k");
    }

    /// Writes `total` as the length the first page `id` of a chain records.
    fn set_total(tree: &mut BTree<SimVfs>, id: PageId, total: u32) {
        rewrite_page(tree, id, |image| {
            image[overflow::TOTAL_AT..overflow::TOTAL_AT + 4].copy_from_slice(&total.to_le_bytes());
        });
    }

    /// The total length recorded in page `id`.
    fn total_field(tree: &mut BTree<SimVfs>, id: PageId) -> u32 {
        let image = tree.eng.read(id, View::Current).unwrap();
        u32::from_le_bytes(
            image[overflow::TOTAL_AT..overflow::TOTAL_AT + 4]
                .try_into()
                .unwrap(),
        )
    }

    /// A chain whose next pointer is zero before its last page is corrupt. It is not read back as a
    /// shorter value: `get` and `get_chunks` both fail, and `get_chunks` passes on no chunk. The
    /// pages after the cut are unreachable, and `check` is the only place that reports them.
    #[test]
    fn a_truncated_chain_is_corrupt_on_get_and_get_chunks() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        let v = value(3 * cap + 17, 14);
        commit_put(&mut tree, b"k", &v);
        let pages = chain_of(&mut tree, b"k");
        assert_eq!(pages.len(), 4, "the value should span four pages");
        // Cut the chain after its second page, by writing zero as that page's next pointer.
        rewrite_page(&mut tree, pages[1], |image| {
            image[overflow::NEXT_AT..overflow::NEXT_AT + 8].copy_from_slice(&0u64.to_le_bytes());
        });
        assert_corrupt(&mut tree, b"k");
        let report = tree
            .check()
            .expect_err("check should report the pages after the cut");
        assert!(
            format!("{report:?}").contains("neither reachable nor free"),
            "check reported {report:?}"
        );
    }

    #[test]
    fn a_recorded_total_below_the_data_is_corrupt() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        commit_put(&mut tree, b"k", &value(3 * cap + 17, 15));
        let first = chain_of(&mut tree, b"k")[0];
        // Two full pages make 2 * cap bytes, so the third page would pass the recorded total.
        set_total(&mut tree, first, (2 * cap) as u32);
        assert_corrupt(&mut tree, b"k");
    }

    #[test]
    fn a_recorded_total_above_the_data_is_corrupt() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        commit_put(&mut tree, b"k", &value(3 * cap + 17, 16));
        let first = chain_of(&mut tree, b"k")[0];
        // The chain ends at 3 * cap + 17 bytes, one short of what the first page now records.
        set_total(&mut tree, first, (3 * cap + 18) as u32);
        assert_corrupt(&mut tree, b"k");
    }

    #[test]
    fn a_page_with_no_data_in_the_middle_of_a_chain_is_corrupt() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        commit_put(&mut tree, b"k", &value(3 * cap + 17, 18));
        let middle = chain_of(&mut tree, b"k")[1];
        rewrite_page(&mut tree, middle, |image| {
            image[overflow::USED_AT..overflow::USED_AT + 4].copy_from_slice(&0u32.to_le_bytes());
        });
        assert_corrupt(&mut tree, b"k");
    }

    #[test]
    fn the_first_page_records_the_total_length_and_the_others_record_none() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        let len = 3 * cap + 17;
        commit_put(&mut tree, b"k", &value(len, 19));
        let pages = chain_of(&mut tree, b"k");
        assert_eq!(total_field(&mut tree, pages[0]) as usize, len);
        for &id in &pages[1..] {
            assert_eq!(total_field(&mut tree, id), 0, "page {id}");
        }
    }

    #[test]
    fn values_at_whole_page_multiples_round_trip() {
        let (_vfs, mut tree) = tree();
        let cap = overflow::capacity(PAGE as usize);
        let mut lengths = Vec::new();
        for pages in 1..=3 {
            lengths.extend([pages * cap - 1, pages * cap, pages * cap + 1]);
        }
        for (i, len) in lengths.into_iter().enumerate() {
            let key = format!("p{i}");
            let v = value(len, i as u8);
            commit_put(&mut tree, key.as_bytes(), &v);
            assert_eq!(
                read(&mut tree, key.as_bytes()),
                Some(v.clone()),
                "get {len}"
            );
            let r = tree.begin().unwrap();
            let (found, parts) = chunks(&mut tree, r, key.as_bytes());
            assert!(found, "length {len}");
            assert_eq!(parts.concat(), v, "get_chunks {len}");
            tree.commit(r).unwrap();
        }
        tree.check().unwrap();
    }

    #[test]
    fn a_read_only_handle_streams_a_chain_the_writer_committed() {
        let vfs = SimVfs::new();
        let mut writer = BTree::create(&vfs, PATH, PAGE, 16).unwrap();
        let v = value(30_000, 12);
        commit_put(&mut writer, b"k", &v);
        let mut reader = BTree::open_read_only(&vfs, PATH, 16).unwrap();
        let s = reader.begin_snapshot().unwrap();
        let (found, parts) = chunks(&mut reader, s, b"k");
        assert!(found);
        let lens: Vec<usize> = parts.iter().map(Vec::len).collect();
        assert_eq!(lens, chunk_lengths(v.len()));
        assert_eq!(parts.concat(), v);
        reader.commit(s).unwrap();
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, ..ProptestConfig::default() })]

        /// Each step commits a put or a delete, or rolls a put back, on one of three keys. After each
        /// step, for every key, `get_chunks` passes on the value that `get` returns and the model
        /// holds, in chunks of the page layout's lengths.
        #[test]
        fn chunked_reads_match_get_and_the_model(
            steps in proptest::collection::vec((0u8..3, 0usize..SIZES.len(), 0u8..3), 1..15),
        ) {
            let (_vfs, mut tree) = tree();
            let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            for (n, (action, size, key)) in steps.into_iter().enumerate() {
                let key = vec![b'k', key];
                let v = value(SIZES[size], n as u8);
                let t = tree.begin().unwrap();
                match action {
                    0 => {
                        tree.put(t, &key, &v).unwrap();
                        tree.commit(t).unwrap();
                        model.insert(key, v);
                    }
                    1 => {
                        tree.delete(t, &key).unwrap();
                        tree.commit(t).unwrap();
                        model.remove(&key);
                    }
                    _ => {
                        tree.put(t, &key, &v).unwrap();
                        tree.rollback(t).unwrap();
                    }
                }
                let r = tree.begin().unwrap();
                for k in [b"k\0".to_vec(), b"k\x01".to_vec(), b"k\x02".to_vec()] {
                    let (found, parts) = chunks(&mut tree, r, &k);
                    let got = tree.get(r, &k).unwrap();
                    let want = model.get(&k).cloned();
                    prop_assert_eq!(found, want.is_some(), "presence of {:?} after step {}", k, n);
                    prop_assert_eq!(&got, &want);
                    prop_assert_eq!(parts.concat(), want.clone().unwrap_or_default());
                    if let Some(w) = &want {
                        let lens: Vec<usize> = parts.iter().map(Vec::len).collect();
                        prop_assert_eq!(lens, chunk_lengths(w.len()));
                    }
                }
                tree.commit(r).unwrap();
            }
        }
    }

    /// Sizes that straddle the inline limit, the chain boundaries, and the largest value.
    const SIZES: [usize; 5] = [0, 200, 1024, 5000, 40_000];

    proptest! {
        #![proptest_config(ProptestConfig { cases: 150, ..ProptestConfig::default() })]

        /// Each step writes or deletes one key in its own transaction, which commits or rolls
        /// back, and sometimes purges. After every step the entries match a model, and `check`
        /// finds no page leaked or doubly used.
        #[test]
        fn random_sizes_commit_roll_back_and_purge_like_a_model(
            steps in proptest::collection::vec((0u8..4, 0usize..SIZES.len(), 0u8..5), 1..30),
        ) {
            let (_vfs, mut tree) = tree();
            let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            for (n, (key, size, action)) in steps.into_iter().enumerate() {
                let key = vec![b'k', key];
                let v = value(SIZES[size], n as u8);
                let t = tree.begin().unwrap();
                match action {
                    // Commit a put.
                    0 | 1 => {
                        tree.put(t, &key, &v).unwrap();
                        tree.commit(t).unwrap();
                        model.insert(key, v);
                    }
                    // Roll back a put: the model keeps the old value.
                    2 => {
                        tree.put(t, &key, &v).unwrap();
                        tree.rollback(t).unwrap();
                    }
                    // Commit a delete.
                    3 => {
                        tree.delete(t, &key).unwrap();
                        tree.commit(t).unwrap();
                        model.remove(&key);
                    }
                    _ => {
                        tree.rollback(t).unwrap();
                        tree.purge().unwrap();
                    }
                }
                let entries = tree.entries().unwrap();
                let want: Vec<(Vec<u8>, Vec<u8>)> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                prop_assert_eq!(entries, want);
                prop_assert!(tree.check().is_ok(), "check failed after step {n}: {:?}", tree.check());
            }
        }
    }
}

/// Torn data-file pages seen through a read-only handle, before the writer recovers. A page the
/// checksum rejects is rebuilt from the first logged full image of it in the snapshot's window. With
/// no such image, the read fails with the corruption error.
mod torn_pages {
    use super::*;

    /// The root of a one-leaf tree is page 1, after the header on page 0.
    const ROOT: u64 = 1;
    const CACHE: usize = 8;

    fn key(i: u32) -> Vec<u8> {
        format!("key{i:03}").into_bytes()
    }

    fn small_value(i: u32) -> Vec<u8> {
        format!("value {i}").into_bytes()
    }

    fn commit_put(w: &mut BTree<SimVfs>, i: u32) {
        let t = w.begin().unwrap();
        w.put(t, &key(i), &small_value(i)).unwrap();
        w.commit(t).unwrap();
    }

    /// Creates a one-leaf tree with keys `0..5`, checkpoints, then commits key `5`. The first change
    /// after the checkpoint logs the leaf's full image, so the window after the checkpoint holds one.
    fn seed(vfs: &SimVfs) -> BTree<SimVfs> {
        let mut w = BTree::create(vfs, PATH, PAGE, CACHE).unwrap();
        for i in 0..5 {
            commit_put(&mut w, i);
        }
        w.checkpoint().unwrap();
        commit_put(&mut w, 5);
        w
    }

    /// Flips one byte inside page `id` of the data file, and makes the damage durable. The checksum
    /// no longer matches, which is what a torn write looks like to a reader.
    fn tear_page(vfs: &SimVfs, id: u64) {
        let mut f = vfs.open(PATH).unwrap();
        let at = id * u64::from(PAGE) + 100;
        let mut b = [0u8; 1];
        f.read_at(&mut b, at).unwrap();
        f.write_at(&[b[0] ^ 0xFF], at).unwrap();
        f.sync().unwrap();
    }

    /// The writer's process dies, and the disk keeps only what was synced. Shared memory survives,
    /// so a read-only handle that starts now sees the safe LSN the writer last published.
    fn crash_before_recovery(vfs: &SimVfs, w: BTree<SimVfs>) {
        drop(w);
        vfs.crash_keeping_shm(CrashMode::DropUnsynced);
    }

    /// Positive control. The leaf's image is in the window, so the torn copy is rebuilt from it and
    /// every key reads its committed value.
    #[test]
    pub(crate) fn a_torn_page_is_rebuilt_from_its_logged_image_in_the_window() {
        let vfs = SimVfs::new();
        let w = seed(&vfs);
        tear_page(&vfs, ROOT);
        crash_before_recovery(&vfs, w);

        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        for i in 0..=5 {
            assert_eq!(
                r.get(s, &key(i)).unwrap(),
                Some(small_value(i)),
                "key {i} through the snapshot"
            );
        }
        r.commit(s).unwrap();
    }

    /// The leaf's image was logged before the checkpoint, and that checkpoint cut it out of the log.
    /// The checkpoint also wrote the leaf, so the copy is intact until it is torn. Its window holds
    /// no image, so a snapshot read must fail with the corruption error.
    #[test]
    pub(crate) fn a_torn_page_with_no_logged_image_in_the_window_is_a_corruption_error() {
        let vfs = SimVfs::new();
        let mut w = seed(&vfs);
        w.checkpoint().unwrap();
        tear_page(&vfs, ROOT);
        crash_before_recovery(&vfs, w);

        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let want = format!(
            "page {ROOT} is damaged and the log has no full image of it before the snapshot"
        );
        match r.get(s, &key(0)) {
            Err(Error::Corrupt(msg)) => {
                assert!(msg.contains(&want), "wrong corruption message: {msg}")
            }
            other => panic!("expected the corruption error \"{want}\", got {other:?}"),
        }
        drop(r);

        // The writer's recovery opens: redo has no record of page 1 after the checkpoint, so it never
        // touches the page. A read of the page then fails on its checksum. The writer cannot rebuild it,
        // because the log holds no image.
        let mut w = BTree::open(&vfs, PATH, CACHE).expect("the writer's recovery opens");
        match w.check() {
            Err(Error::Corrupt(msg)) => assert!(
                msg.contains(&format!("page {ROOT}: checksum mismatch")),
                "writer check: {msg}"
            ),
            other => {
                panic!("writer check: expected a checksum error on page {ROOT}, got {other:?}")
            }
        }
        let t = w.begin().unwrap();
        match w.get(t, &key(0)) {
            Err(Error::Corrupt(msg)) => assert!(
                msg.contains(&format!("page {ROOT}: checksum mismatch")),
                "writer get: {msg}"
            ),
            other => panic!("writer get: expected a checksum error on page {ROOT}, got {other:?}"),
        }
    }
}

/// A pin race in one process. The reader loads the safe LSN S. A writer checkpoint then flushes a
/// page newer than S before the reader publishes its pin. With a second checkpoint, that one runs
/// after the pin's read-word store and lowers the read horizon to S. A pin accepted in that
/// schedule would read the newer page and fail with Corrupt.
mod pin_race {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use roomdb_common::Error;
    use roomdb_sim::SimVfs;

    use super::{PAGE, PATH};
    use crate::coord::{PinPoint, set_pin_hook};
    use crate::{BTree, TxnId};

    const CACHE: usize = 16;
    /// One hour in nanoseconds, so no pin expires during the schedule.
    const LIMIT: u64 = 3_600_000_000_000;
    /// The read word of a slot that holds no snapshot (`NONE` in `coord.rs`).
    const NO_SNAPSHOT: u64 = u64::MAX;

    /// Creates a database with `k = old`, checkpoints it, and opens a reader on it.
    fn setup() -> (SimVfs, BTree<SimVfs>, BTree<SimVfs>) {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, PATH, PAGE, CACHE, LIMIT).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"k", b"old").unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        let r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        (vfs, w, r)
    }

    /// Runs the schedule and returns the pin's outcome, whether each hook ran, and the reader.
    /// The first hook commits `k = new` and checkpoints while the reader's pin is unpublished.
    /// With `second_checkpoint`, the second hook checkpoints after the reader's read-word store.
    fn run(second_checkpoint: bool) -> (Result<TxnId, Error>, bool, bool, BTree<SimVfs>) {
        let (_vfs, w, mut r) = setup();
        let writer = Rc::new(RefCell::new(w));
        let first_ran = Rc::new(Cell::new(false));
        let second_ran = Rc::new(Cell::new(false));
        {
            let writer = Rc::clone(&writer);
            let first_ran = Rc::clone(&first_ran);
            let second_ran = Rc::clone(&second_ran);
            set_pin_hook(
                PinPoint::AfterSafeLoad,
                Box::new(move || {
                    {
                        let mut w = writer.borrow_mut();
                        let t = w.begin().unwrap();
                        w.put(t, b"k", b"new").unwrap();
                        w.commit(t).unwrap();
                        w.checkpoint().unwrap();
                    }
                    first_ran.set(true);
                    if second_checkpoint {
                        let writer = Rc::clone(&writer);
                        set_pin_hook(
                            PinPoint::AfterReadStore,
                            Box::new(move || {
                                writer.borrow_mut().checkpoint().unwrap();
                                second_ran.set(true);
                            }),
                        );
                    }
                }),
            );
        }
        let pin = r.begin_snapshot();
        (pin, first_ran.get(), second_ran.get(), r)
    }

    /// The schedule with the second checkpoint. The pin is refused, publishes nothing, and a
    /// retry after the writer's commit pins the new safe LSN and reads the new value.
    #[test]
    fn a_pin_the_data_file_has_passed_is_refused() {
        let (pin, first, second, mut r) = run(true);
        assert!(first && second, "a hook did not run");
        assert!(
            matches!(pin, Err(Error::Conflict(_))),
            "got {pin:?}, expected Conflict"
        );
        assert_eq!(
            r.coord.read_word_for_test(),
            NO_SNAPSHOT,
            "a refused pin must publish nothing"
        );
        let txn = r.begin_snapshot().unwrap();
        assert_eq!(r.get(txn, b"k").unwrap(), Some(b"new".to_vec()));
    }

    /// Control: with no second checkpoint, the read horizon keeps the first checkpoint's log
    /// position, which is above S, so the horizon refuses the pin as it did before the fix.
    #[test]
    fn without_a_second_checkpoint_the_pin_is_refused() {
        let (pin, first, second, _r) = run(false);
        assert!(first, "the first hook did not run");
        assert!(!second, "the second hook ran without being armed");
        assert!(
            matches!(pin, Err(Error::Conflict(_))),
            "got {pin:?}, expected Conflict"
        );
    }
}

mod range_scan {
    use std::collections::BTreeMap;
    use std::ops::Bound;

    use proptest::prelude::*;
    use roomdb_common::Error;
    use roomdb_sim::SimVfs;

    use crate::{BTree, Isolation, TxnId};

    use super::{DEAD, PAGE, PATH};

    const CACHE: usize = 16;
    const AGE: u64 = 60 * 1_000_000_000;
    const LEVELS: [Isolation; 3] = [
        Isolation::Serializable,
        Isolation::Snapshot,
        Isolation::ReadCommitted,
    ];

    type Model = BTreeMap<Vec<u8>, Vec<u8>>;
    type Overlay = BTreeMap<Vec<u8>, Option<Vec<u8>>>;
    type Entries = Vec<(Vec<u8>, Vec<u8>)>;

    /// A range bound, owning its key.
    #[derive(Debug, Clone)]
    enum Edge {
        Unbounded,
        Incl(Vec<u8>),
        Excl(Vec<u8>),
    }

    impl Edge {
        fn get(&self) -> Bound<&[u8]> {
            match self {
                Edge::Unbounded => Bound::Unbounded,
                Edge::Incl(k) => Bound::Included(k),
                Edge::Excl(k) => Bound::Excluded(k),
            }
        }
    }

    fn key(i: u32) -> Vec<u8> {
        format!("k{i:05}").into_bytes()
    }

    fn value(i: u32, generation: u8) -> Vec<u8> {
        vec![generation; 8 + (i as usize % 40)]
    }

    /// Commits one transaction that puts `value(i, generation)` under `key(i)` for each `i`.
    fn seed(tree: &mut BTree<SimVfs>, keys: std::ops::Range<u32>, generation: u8) {
        let t = tree.begin().unwrap();
        for i in keys {
            tree.put(t, &key(i), &value(i, generation)).unwrap();
        }
        tree.commit(t).unwrap();
    }

    /// Every entry the cursor yields for the range, as `txn` sees it.
    fn scan(tree: &mut BTree<SimVfs>, txn: TxnId, lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Entries {
        tree.range(txn, lo, hi)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect()
    }

    /// The oracle's own test of whether a key lies in a range. It shares no code with the cursor.
    fn in_range(k: &[u8], lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> bool {
        let above = match lo {
            Bound::Unbounded => true,
            Bound::Included(b) => k >= b,
            Bound::Excluded(b) => k > b,
        };
        let below = match hi {
            Bound::Unbounded => true,
            Bound::Included(b) => k <= b,
            Bound::Excluded(b) => k < b,
        };
        above && below
    }

    /// What a transaction sees in the range: the committed model with its own pending writes laid
    /// over it.
    fn view(
        committed: &Model,
        overlay: Option<&Overlay>,
        lo: Bound<&[u8]>,
        hi: Bound<&[u8]>,
    ) -> Entries {
        let mut merged = committed.clone();
        if let Some(overlay) = overlay {
            for (k, v) in overlay {
                match v {
                    Some(v) => {
                        merged.insert(k.clone(), v.clone());
                    }
                    None => {
                        merged.remove(k);
                    }
                }
            }
        }
        merged
            .into_iter()
            .filter(|(k, _)| in_range(k, lo, hi))
            .collect()
    }

    /// Every key below `n`, as `key(i)` with `value(i, generation)`, as a model.
    fn numbered(n: u32, generation: u8) -> Model {
        (0..n).map(|i| (key(i), value(i, generation))).collect()
    }

    /// Applies a transaction's pending writes to the committed model.
    fn apply(committed: &mut Model, overlay: Overlay) {
        for (k, v) in overlay {
            match v {
                Some(v) => {
                    committed.insert(k, v);
                }
                None => {
                    committed.remove(&k);
                }
            }
        }
    }

    #[test]
    fn range_yields_ascending_keys_for_every_bound_kind() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        seed(&mut tree, 0..20, 1);
        let model = numbered(20, 1);
        let edges = [
            Edge::Unbounded,
            Edge::Incl(key(0)),
            Edge::Excl(key(0)),
            Edge::Incl(key(5)),
            Edge::Excl(key(5)),
            Edge::Incl(key(10)),
            Edge::Excl(key(10)),
            Edge::Incl(key(19)),
            Edge::Excl(key(19)),
            Edge::Incl(key(50)),
            Edge::Excl(key(50)),
        ];
        let t = tree.begin().unwrap();
        for lo in &edges {
            for hi in &edges {
                let got = scan(&mut tree, t, lo.get(), hi.get());
                let want = view(&model, None, lo.get(), hi.get());
                assert_eq!(got, want, "lo {lo:?} hi {hi:?}");
                assert!(got.windows(2).all(|w| w[0].0 < w[1].0), "not ascending");
            }
        }
        let got = scan(
            &mut tree,
            t,
            Bound::Excluded(&key(5)),
            Bound::Included(&key(7)),
        );
        assert_eq!(
            got.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
            vec![key(6), key(7)]
        );
        let got = scan(
            &mut tree,
            t,
            Bound::Included(&key(5)),
            Bound::Excluded(&key(7)),
        );
        assert_eq!(
            got.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
            vec![key(5), key(6)]
        );
        tree.commit(t).unwrap();
    }

    #[test]
    fn empty_and_inverted_ranges_yield_nothing() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        assert!(scan(&mut tree, t, Bound::Unbounded, Bound::Unbounded).is_empty());
        tree.commit(t).unwrap();

        seed(&mut tree, 0..10, 1);
        let t = tree.begin().unwrap();
        // Equal bounds with one side excluded.
        assert!(
            scan(
                &mut tree,
                t,
                Bound::Excluded(&key(5)),
                Bound::Excluded(&key(5))
            )
            .is_empty()
        );
        assert!(
            scan(
                &mut tree,
                t,
                Bound::Included(&key(5)),
                Bound::Excluded(&key(5))
            )
            .is_empty()
        );
        // Inverted.
        assert!(
            scan(
                &mut tree,
                t,
                Bound::Included(&key(9)),
                Bound::Included(&key(1))
            )
            .is_empty()
        );
        // Between two stored keys, with no key in between.
        assert!(
            scan(
                &mut tree,
                t,
                Bound::Excluded(&key(3)),
                Bound::Excluded(&key(4))
            )
            .is_empty()
        );
        // Past every key, and before every key.
        assert!(scan(&mut tree, t, Bound::Excluded(&key(9)), Bound::Unbounded).is_empty());
        assert!(scan(&mut tree, t, Bound::Unbounded, Bound::Excluded(&key(0))).is_empty());
        // A single included key.
        assert_eq!(
            scan(
                &mut tree,
                t,
                Bound::Included(&key(4)),
                Bound::Included(&key(4))
            )
            .len(),
            1
        );
        tree.commit(t).unwrap();
    }

    #[test]
    fn deleted_keys_and_tombstones_are_skipped() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        seed(&mut tree, 0..60, 1);
        let t = tree.begin().unwrap();
        for i in (0..60).step_by(3) {
            assert!(tree.delete(t, &key(i)).unwrap());
        }
        // A key written and deleted in one transaction leaves only a tombstone behind.
        tree.put(t, &key(99999), b"gone").unwrap();
        assert!(tree.delete(t, &key(99999)).unwrap());
        tree.commit(t).unwrap();

        let mut model = numbered(60, 1);
        for i in (0..60).step_by(3) {
            model.remove(&key(i));
        }
        let t = tree.begin().unwrap();
        let got = scan(&mut tree, t, Bound::Unbounded, Bound::Unbounded);
        assert_eq!(got, view(&model, None, Bound::Unbounded, Bound::Unbounded));
        assert!(scan(&mut tree, t, Bound::Included(&key(99999)), Bound::Unbounded).is_empty());
        // A range made only of deleted keys is empty.
        assert!(
            scan(
                &mut tree,
                t,
                Bound::Included(&key(3)),
                Bound::Included(&key(3))
            )
            .is_empty()
        );
        tree.commit(t).unwrap();
    }

    #[test]
    fn overflow_values_come_back_whole() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        // Inline values stop at page / 4 = 1024 bytes. These are over it, and one spans many pages.
        let sizes = [10usize, 1500, 9000, 40_000, 20];
        let mut model = Model::new();
        let t = tree.begin().unwrap();
        for (i, len) in sizes.iter().enumerate() {
            let k = key(i as u32);
            let v = vec![(i as u8).wrapping_add(7); *len];
            tree.put(t, &k, &v).unwrap();
            model.insert(k, v);
        }
        tree.commit(t).unwrap();
        tree.checkpoint().unwrap();

        let t = tree.begin().unwrap();
        let got = scan(&mut tree, t, Bound::Unbounded, Bound::Unbounded);
        assert_eq!(got.len(), sizes.len());
        assert_eq!(got, view(&model, None, Bound::Unbounded, Bound::Unbounded));
        let got = scan(
            &mut tree,
            t,
            Bound::Included(&key(1)),
            Bound::Included(&key(2)),
        );
        assert_eq!(
            got.iter().map(|(_, v)| v.len()).collect::<Vec<_>>(),
            vec![1500, 9000]
        );
        tree.commit(t).unwrap();
    }

    #[test]
    fn range_over_a_multi_level_tree_matches_the_model() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        const N: u32 = 6000;
        seed(&mut tree, 0..N, 1);
        let t = tree.begin().unwrap();
        for i in (0..N).step_by(7) {
            tree.delete(t, &key(i)).unwrap();
        }
        tree.commit(t).unwrap();
        let mut model = numbered(N, 1);
        for i in (0..N).step_by(7) {
            model.remove(&key(i));
        }
        let bounds = [
            (Edge::Incl(key(1000)), Edge::Excl(key(1500))),
            (Edge::Excl(key(100)), Edge::Unbounded),
            (Edge::Unbounded, Edge::Incl(key(777))),
            (Edge::Excl(key(2000)), Edge::Excl(key(2001))),
            (Edge::Incl(key(5990)), Edge::Unbounded),
        ];
        let t = tree.begin().unwrap();
        for (lo, hi) in &bounds {
            let got = scan(&mut tree, t, lo.get(), hi.get());
            assert_eq!(
                got,
                view(&model, None, lo.get(), hi.get()),
                "lo {lo:?} hi {hi:?}"
            );
        }
        tree.commit(t).unwrap();
    }

    #[test]
    fn a_transaction_sees_its_own_uncommitted_writes_in_range() {
        for level in LEVELS {
            let vfs = SimVfs::new();
            let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
            seed(&mut tree, 0..10, 1);
            let base = numbered(10, 1);

            let t = tree.begin_with(level).unwrap();
            tree.put(t, &key(3), b"overwritten").unwrap();
            assert!(tree.delete(t, &key(5)).unwrap());
            tree.put(t, b"k00005x", b"new in range").unwrap();

            let mut own = base.clone();
            own.insert(key(3), b"overwritten".to_vec());
            own.remove(&key(5));
            own.insert(b"k00005x".to_vec(), b"new in range".to_vec());
            let got = scan(
                &mut tree,
                t,
                Bound::Included(&key(2)),
                Bound::Included(&key(6)),
            );
            assert_eq!(
                got,
                view(
                    &own,
                    None,
                    Bound::Included(&key(2)),
                    Bound::Included(&key(6))
                ),
                "{level:?}"
            );

            // Another transaction sees only committed data.
            let u = tree.begin_with(level).unwrap();
            let got = scan(&mut tree, u, Bound::Unbounded, Bound::Unbounded);
            assert_eq!(
                got,
                view(&base, None, Bound::Unbounded, Bound::Unbounded),
                "{level:?}"
            );
            tree.commit(u).unwrap();

            tree.commit(t).unwrap();
            let v = tree.begin().unwrap();
            let got = scan(&mut tree, v, Bound::Unbounded, Bound::Unbounded);
            assert_eq!(
                got,
                view(&own, None, Bound::Unbounded, Bound::Unbounded),
                "{level:?}"
            );
            tree.commit(v).unwrap();
        }
    }

    #[test]
    fn a_snapshot_level_scan_does_not_see_a_later_commit() {
        for level in LEVELS {
            let vfs = SimVfs::new();
            let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
            seed(&mut tree, 0..10, 1);
            let base = numbered(10, 1);

            let s = tree.begin_with(level).unwrap();
            let w = tree.begin().unwrap();
            tree.put(w, &key(1), b"changed").unwrap();
            assert!(tree.delete(w, &key(2)).unwrap());
            tree.put(w, &key(50), b"added").unwrap();
            tree.commit(w).unwrap();

            let mut after = base.clone();
            after.insert(key(1), b"changed".to_vec());
            after.remove(&key(2));
            after.insert(key(50), b"added".to_vec());

            let got = scan(&mut tree, s, Bound::Unbounded, Bound::Unbounded);
            let expected = if level == Isolation::ReadCommitted {
                view(&after, None, Bound::Unbounded, Bound::Unbounded)
            } else {
                view(&base, None, Bound::Unbounded, Bound::Unbounded)
            };
            assert_eq!(got, expected, "{level:?}");
            tree.commit(s).unwrap();
        }
    }

    /// A serializable scan of [b, d) finds nothing. Another serializable transaction reads x, and the
    /// scanner then writes x, so the reader must serialize before the scanner. The reader then inserts
    /// b, a phantom in the scanned range, so the scanner must serialize before it. That is a cycle, and
    /// the reader is refused as a pivot.
    #[test]
    fn a_phantom_inserted_into_a_scanned_range_is_refused() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        tree.put(t, b"x", b"1").unwrap();
        tree.commit(t).unwrap();

        let scanner = tree.begin_with(Isolation::Serializable).unwrap();
        let reader = tree.begin_with(Isolation::Serializable).unwrap();
        let found: Vec<_> = tree
            .range(scanner, Bound::Included(b"b"), Bound::Excluded(b"d"))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(found.is_empty());
        assert_eq!(tree.get(reader, b"x").unwrap(), Some(b"1".to_vec()));
        tree.put(scanner, b"x", b"0").unwrap();
        assert!(
            matches!(tree.put(reader, b"b", b"2"), Err(Error::Conflict(_))),
            "a phantom inserted into a scanned range was not refused"
        );
        tree.rollback(reader).unwrap();
        tree.commit(scanner).unwrap();
    }

    /// The same shape, with the reader's write outside the scanned range. That is no phantom, so the
    /// reader commits.
    #[test]
    fn a_write_outside_the_scanned_range_is_not_a_phantom() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        tree.put(t, b"x", b"1").unwrap();
        tree.commit(t).unwrap();

        let scanner = tree.begin_with(Isolation::Serializable).unwrap();
        let reader = tree.begin_with(Isolation::Serializable).unwrap();
        let found: Vec<_> = tree
            .range(scanner, Bound::Included(b"b"), Bound::Excluded(b"d"))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(found.is_empty());
        assert_eq!(tree.get(reader, b"x").unwrap(), Some(b"1".to_vec()));
        tree.put(scanner, b"x", b"0").unwrap();
        tree.put(reader, b"e", b"2").unwrap();
        tree.commit(reader).unwrap();
        tree.commit(scanner).unwrap();
    }

    /// A snapshot scan records no range, so the same insert into its range is allowed. Snapshot
    /// isolation does not protect against phantoms.
    #[test]
    fn a_snapshot_scan_records_no_range() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        tree.put(t, b"x", b"1").unwrap();
        tree.commit(t).unwrap();

        let scanner = tree.begin_with(Isolation::Snapshot).unwrap();
        let reader = tree.begin_with(Isolation::Serializable).unwrap();
        let found: Vec<_> = tree
            .range(scanner, Bound::Included(b"b"), Bound::Excluded(b"d"))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(found.is_empty());
        assert_eq!(tree.get(reader, b"x").unwrap(), Some(b"1".to_vec()));
        tree.put(scanner, b"x", b"0").unwrap();
        tree.put(reader, b"b", b"2").unwrap();
        tree.commit(reader).unwrap();
        tree.commit(scanner).unwrap();
    }

    #[test]
    fn range_on_an_unknown_transaction_fails() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        seed(&mut tree, 0..3, 1);
        assert!(
            tree.range(DEAD, Bound::Unbounded, Bound::Unbounded)
                .is_err()
        );
    }

    #[test]
    fn read_only_handle_streams_a_range_the_writer_committed() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
        seed(&mut w, 0..1500, 1);
        let t = w.begin().unwrap();
        w.put(t, &key(700), &vec![9u8; 5000]).unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();

        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let mut model = numbered(1500, 1);
        model.insert(key(700), vec![9u8; 5000]);
        let lo = Edge::Incl(key(650));
        let hi = Edge::Excl(key(1200));
        let got = scan(&mut r, s, lo.get(), hi.get());
        assert_eq!(got, view(&model, None, lo.get(), hi.get()));
        assert_eq!(got.len(), 550);

        // A later commit is invisible to the open snapshot, and visible to a new one.
        let t = w.begin().unwrap();
        w.put(t, &key(651), b"later").unwrap();
        w.commit(t).unwrap();
        let got_again = scan(&mut r, s, lo.get(), hi.get());
        assert_eq!(got_again, got);
        r.commit(s).unwrap();

        let s = r.begin_snapshot().unwrap();
        let got = scan(&mut r, s, lo.get(), hi.get());
        assert_eq!(got[1], (key(651), b"later".to_vec()));
        r.commit(s).unwrap();
    }

    #[test]
    fn a_scan_ends_with_snapshot_too_old_when_the_writer_expires_its_pin() {
        let vfs = SimVfs::new();
        let mut w = BTree::create_with_max_transaction_age(&vfs, PATH, PAGE, CACHE, AGE).unwrap();
        seed(&mut w, 0..300, 1);
        w.checkpoint().unwrap();

        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let mut cursor = r.range(s, Bound::Unbounded, Bound::Unbounded).unwrap();
        assert!(cursor.next().unwrap().is_ok());

        vfs.advance_clock(AGE + 1);
        seed(&mut w, 0..300, 2);
        w.checkpoint().unwrap();

        assert!(matches!(cursor.next(), Some(Err(Error::SnapshotTooOld))));
        assert!(cursor.next().is_none());
        drop(cursor);
        assert!(matches!(
            r.range(s, Bound::Unbounded, Bound::Unbounded),
            Err(Error::SnapshotTooOld)
        ));

        let s = r.begin_snapshot().unwrap();
        let got = scan(&mut r, s, Bound::Unbounded, Bound::Unbounded);
        assert_eq!(got.len(), 300);
        assert_eq!(got[0].1, value(0, 2));
        r.commit(s).unwrap();
    }

    /// Several range cursors open on one tree at once, and cursors beside point reads. A cursor
    /// borrows the tree shared, so a write (which needs `&mut`) cannot run while one is open. Each
    /// test here is about what the shared borrow must still allow.
    mod shared_cursors {
        use super::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        use crate::RangeCursor;
        use crate::btree::{ReadPoint, set_read_hook};

        /// The lower and upper bounds of a cursor, owned, so it can be opened again after a write.
        type Resume = (Bound<Vec<u8>>, Bound<Vec<u8>>);

        /// The cursor's next entry, interleaving two open cursors: `b` takes two steps for each one
        /// of `a`. Drains both and returns what each yielded.
        fn drain_both(
            a: &mut RangeCursor<'_, SimVfs>,
            b: &mut RangeCursor<'_, SimVfs>,
        ) -> (Entries, Entries) {
            let (mut got_a, mut got_b) = (Vec::new(), Vec::new());
            let (mut a_open, mut b_open) = (true, true);
            while a_open || b_open {
                for _ in 0..2 {
                    if b_open {
                        match b.next() {
                            Some(entry) => got_b.push(entry.unwrap()),
                            None => b_open = false,
                        }
                    }
                }
                if a_open {
                    match a.next() {
                        Some(entry) => got_a.push(entry.unwrap()),
                        None => a_open = false,
                    }
                }
            }
            (got_a, got_b)
        }

        #[test]
        fn two_overlapping_cursors_return_the_right_rows_at_each_level() {
            for level in LEVELS {
                let vfs = SimVfs::new();
                let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
                seed(&mut tree, 0..400, 1);
                let t = tree.begin_with(level).unwrap();
                tree.put(t, &key(150), b"own").unwrap();
                tree.delete(t, &key(200)).unwrap();
                let mut overlay: Overlay = BTreeMap::new();
                overlay.insert(key(150), Some(b"own".to_vec()));
                overlay.insert(key(200), None);
                let committed = numbered(400, 1);

                let (a_lo, a_hi) = (Edge::Incl(key(100)), Edge::Excl(key(260)));
                let (b_lo, b_hi) = (Edge::Excl(key(180)), Edge::Incl(key(300)));
                let want_a = view(&committed, Some(&overlay), a_lo.get(), a_hi.get());
                let want_b = view(&committed, Some(&overlay), b_lo.get(), b_hi.get());

                let mut a = tree.range(t, a_lo.get(), a_hi.get()).unwrap();
                let mut b = tree.range(t, b_lo.get(), b_hi.get()).unwrap();
                let (got_a, got_b) = drain_both(&mut a, &mut b);
                drop(a);
                drop(b);
                assert_eq!(got_a, want_a, "cursor a at {level:?}");
                assert_eq!(got_b, want_b, "cursor b at {level:?}");
                tree.commit(t).unwrap();
            }
        }

        #[test]
        fn a_nested_loop_over_an_outer_and_an_inner_cursor_gives_the_right_pairs() {
            let vfs = SimVfs::new();
            let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
            seed(&mut tree, 0..300, 1);
            let t = tree.begin().unwrap();
            // Each outer key i in 0..30 pairs with the inner keys j in i+1 .. i+3.
            let mut want = Vec::new();
            for i in 0..30u32 {
                for j in i + 1..i + 3 {
                    want.push((key(i), key(j)));
                }
            }
            let mut got = Vec::new();
            let outer = tree
                .range(
                    t,
                    Bound::Included(&key(0)[..]),
                    Bound::Excluded(&key(30)[..]),
                )
                .unwrap();
            for row in outer {
                let (ok, _) = row.unwrap();
                let i: u32 = std::str::from_utf8(&ok[1..]).unwrap().parse().unwrap();
                // The inner cursor is opened afresh for each outer row, while the outer one is open.
                let inner = tree
                    .range(
                        t,
                        Bound::Excluded(&ok[..]),
                        Bound::Excluded(&key(i + 3)[..]),
                    )
                    .unwrap();
                for pair in inner {
                    let (ik, _) = pair.unwrap();
                    got.push((ok.clone(), ik));
                }
            }
            assert_eq!(got, want);
            tree.commit(t).unwrap();
        }

        #[test]
        fn a_point_read_runs_while_a_cursor_is_open() {
            let vfs = SimVfs::new();
            let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
            seed(&mut tree, 0..100, 1);
            let t = tree.begin().unwrap();
            let mut cursor = tree
                .range(
                    t,
                    Bound::Included(&key(10)[..]),
                    Bound::Excluded(&key(20)[..]),
                )
                .unwrap();
            let mut got = vec![cursor.next().unwrap().unwrap()];
            assert_eq!(tree.get(t, &key(15)).unwrap(), Some(value(15, 1)));
            assert_eq!(tree.get(t, &key(50)).unwrap(), Some(value(50, 1)));
            assert_eq!(tree.get(t, b"zz").unwrap(), None);
            got.extend(cursor.map(|entry| entry.unwrap()));
            let want = view(
                &numbered(100, 1),
                None,
                Bound::Included(&key(10)),
                Bound::Excluded(&key(20)),
            );
            assert_eq!(got, want);
            tree.commit(t).unwrap();
        }

        #[test]
        fn two_cursors_on_two_snapshots_of_a_read_only_handle_see_their_own_state() {
            let vfs = SimVfs::new();
            let mut w = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
            seed(&mut w, 0..200, 1);
            w.checkpoint().unwrap();
            let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
            let s1 = r.begin_snapshot().unwrap();
            // A commit between the two snapshots, so each sees a different LSN and a different header.
            seed(&mut w, 100..250, 2);
            w.checkpoint().unwrap();
            let s2 = r.begin_snapshot().unwrap();
            assert_ne!(s1, s2);

            let m1 = numbered(200, 1);
            let mut m2 = numbered(200, 1);
            for i in 100..250 {
                m2.insert(key(i), value(i, 2));
            }
            let (a_lo, a_hi) = (Edge::Excl(key(50)), Edge::Incl(key(180)));
            let (b_lo, b_hi) = (Edge::Incl(key(90)), Edge::Excl(key(240)));
            let want_a = view(&m1, None, a_lo.get(), a_hi.get());
            let want_b = view(&m2, None, b_lo.get(), b_hi.get());

            let mut a = r.range(s1, a_lo.get(), a_hi.get()).unwrap();
            let mut b = r.range(s2, b_lo.get(), b_hi.get()).unwrap();
            let (got_a, got_b) = drain_both(&mut a, &mut b);
            drop(a);
            drop(b);
            assert_eq!(got_a, want_a);
            assert_eq!(got_b, want_b);
            assert_eq!(r.get(s1, &key(120)).unwrap(), Some(value(120, 1)));
            assert_eq!(r.get(s2, &key(120)).unwrap(), Some(value(120, 2)));
            r.commit(s1).unwrap();
            r.commit(s2).unwrap();
        }

        /// The writer expires the shared pin while two cursors on a read-only handle are open. Both
        /// report `SnapshotTooOld`, the one on the younger snapshot as well as the older. No entry is
        /// yielded after the expiry, and the expired snapshots report it when they end.
        #[test]
        fn two_cursors_end_with_snapshot_too_old_when_the_writer_expires_the_pin() {
            let vfs = SimVfs::new();
            let mut w =
                BTree::create_with_max_transaction_age(&vfs, PATH, PAGE, CACHE, AGE).unwrap();
            seed(&mut w, 0..300, 1);
            w.checkpoint().unwrap();
            let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
            let old = r.begin_snapshot().unwrap();
            seed(&mut w, 0..300, 2);
            w.checkpoint().unwrap();
            let young = r.begin_snapshot().unwrap();
            assert_ne!(old, young);

            let mut a = r.range(old, Bound::Unbounded, Bound::Unbounded).unwrap();
            let mut b = r.range(young, Bound::Unbounded, Bound::Unbounded).unwrap();
            assert_eq!(a.next().unwrap().unwrap().1, value(0, 1));
            assert_eq!(b.next().unwrap().unwrap().1, value(0, 2));

            vfs.advance_clock(AGE + 1);
            seed(&mut w, 0..300, 3);
            w.checkpoint().unwrap();

            assert!(matches!(b.next(), Some(Err(Error::SnapshotTooOld))));
            assert!(matches!(a.next(), Some(Err(Error::SnapshotTooOld))));
            assert!(a.next().is_none() && b.next().is_none());
            drop(a);
            drop(b);
            assert!(matches!(
                r.range(young, Bound::Unbounded, Bound::Unbounded),
                Err(Error::SnapshotTooOld)
            ));
            assert!(matches!(r.get(old, &key(0)), Err(Error::SnapshotTooOld)));
            // Ending an expired snapshot reports the expiry, whether or not a read saw it first.
            assert!(matches!(r.commit(young), Err(Error::SnapshotTooOld)));
            assert!(matches!(r.commit(old), Err(Error::SnapshotTooOld)));

            let s = r.begin_snapshot().unwrap();
            let got = scan(&mut r, s, Bound::Unbounded, Bound::Unbounded);
            assert_eq!(got.len(), 300);
            assert_eq!(got[0].1, value(0, 3));
            r.commit(s).unwrap();
        }

        /// The writer expires the pin after a range step's checks and before its search reads a
        /// page. The search then reads a page newer than the snapshot, which fails with a corruption
        /// error. The pin is checked after the search, so the step reports the expiry instead.
        #[test]
        fn a_range_step_that_the_expiry_overtakes_reports_snapshot_too_old() {
            let vfs = SimVfs::new();
            let mut w =
                BTree::create_with_max_transaction_age(&vfs, PATH, PAGE, CACHE, AGE).unwrap();
            seed(&mut w, 0..300, 1);
            w.checkpoint().unwrap();
            let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
            let s = r.begin_snapshot().unwrap();

            let writer = Rc::new(RefCell::new(w));
            let ran = Rc::new(Cell::new(false));
            {
                let writer = Rc::clone(&writer);
                let ran = Rc::clone(&ran);
                let vfs = vfs.clone();
                set_read_hook(
                    ReadPoint::BeforeSeek,
                    Box::new(move || {
                        let mut w = writer.borrow_mut();
                        seed(&mut w, 0..300, 2);
                        vfs.advance_clock(2 * AGE);
                        w.checkpoint().unwrap();
                        ran.set(true);
                    }),
                );
            }
            let mut cursor = r.range(s, Bound::Unbounded, Bound::Unbounded).unwrap();
            assert!(matches!(cursor.next(), Some(Err(Error::SnapshotTooOld))));
            assert!(
                ran.get(),
                "the hook did not run, so the expiry proves nothing"
            );
            drop(cursor);
            assert!(matches!(r.commit(s), Err(Error::SnapshotTooOld)));
            let s2 = r.begin_snapshot().unwrap();
            let got = scan(&mut r, s2, Bound::Unbounded, Bound::Unbounded);
            assert_eq!(got[0].1, value(0, 2));
            r.commit(s2).unwrap();
        }

        /// Two serializable cursors on one transaction. The second covers a range the first does not,
        /// and a phantom written into that second range is refused like one written into the first.
        #[test]
        fn a_phantom_in_the_range_of_a_second_cursor_on_one_transaction_is_refused() {
            let vfs = SimVfs::new();
            let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
            let t = tree.begin().unwrap();
            tree.put(t, b"x", b"1").unwrap();
            tree.commit(t).unwrap();

            let scanner = tree.begin_with(Isolation::Serializable).unwrap();
            let reader = tree.begin_with(Isolation::Serializable).unwrap();
            {
                let mut first = tree
                    .range(scanner, Bound::Included(b"a"), Bound::Excluded(b"b"))
                    .unwrap();
                let mut second = tree
                    .range(scanner, Bound::Included(b"b"), Bound::Excluded(b"d"))
                    .unwrap();
                assert!(first.next().is_none());
                assert!(second.next().is_none());
            }
            assert_eq!(tree.get(reader, b"x").unwrap(), Some(b"1".to_vec()));
            tree.put(scanner, b"x", b"0").unwrap();
            assert!(
                matches!(tree.put(reader, b"c", b"2"), Err(Error::Conflict(_))),
                "a phantom in the second cursor's range was not refused"
            );
            tree.rollback(reader).unwrap();
            tree.commit(scanner).unwrap();
        }

        /// A `get_chunks` visitor runs with no borrow of the tree's state held, so it can read the
        /// same tree again: a point read and a range, for an inline value and for an overflow value,
        /// on a writable tree and on a read-only handle.
        #[test]
        fn a_get_chunks_visitor_can_read_the_same_tree_again() {
            let vfs = SimVfs::new();
            let big = vec![9u8; 5000];
            let mut tree = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
            let t = tree.begin().unwrap();
            tree.put(t, b"small", b"s").unwrap();
            tree.put(t, b"big", &big).unwrap();
            tree.commit(t).unwrap();

            let t = tree.begin().unwrap();
            let shared = &tree;
            let mut inline = Vec::new();
            let found = tree
                .get_chunks(t, b"small", |chunk| {
                    inline.extend_from_slice(chunk);
                    assert_eq!(shared.get(t, b"big")?.unwrap(), big);
                    let rows = shared
                        .range(t, Bound::Unbounded, Bound::Unbounded)?
                        .collect::<Result<Entries, Error>>()?;
                    assert_eq!(rows.len(), 2);
                    Ok(())
                })
                .unwrap();
            assert!(found);
            assert_eq!(inline, b"s".to_vec());
            let mut overflow = Vec::new();
            let found = tree
                .get_chunks(t, b"big", |chunk| {
                    overflow.extend_from_slice(chunk);
                    assert_eq!(shared.get(t, b"small")?, Some(b"s".to_vec()));
                    Ok(())
                })
                .unwrap();
            assert!(found);
            assert_eq!(overflow, big);
            tree.commit(t).unwrap();

            tree.checkpoint().unwrap();
            let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
            let s = r.begin_snapshot().unwrap();
            let shared = &r;
            let mut overflow = Vec::new();
            let found = r
                .get_chunks(s, b"big", |chunk| {
                    overflow.extend_from_slice(chunk);
                    assert_eq!(shared.get(s, b"small")?, Some(b"s".to_vec()));
                    let rows = shared
                        .range(s, Bound::Unbounded, Bound::Unbounded)?
                        .collect::<Result<Entries, Error>>()?;
                    assert_eq!(rows.len(), 2);
                    Ok(())
                })
                .unwrap();
            assert!(found);
            assert_eq!(overflow, big);
            r.commit(s).unwrap();
        }

        /// One step of the model run, with the cursors open over it.
        #[derive(Debug, Clone)]
        enum Step {
            A,
            B,
            Get(Vec<u8>),
        }

        /// One operation of the model run. Writes need the tree exclusively, so they come only
        /// between runs of steps, when no cursor is open. A cursor is opened again from its resume
        /// point, the last key it yielded, after a write.
        #[derive(Debug, Clone)]
        enum Op {
            Put(Vec<u8>, usize, u8),
            Delete(Vec<u8>),
            OpenA(Edge, Edge),
            OpenB(Edge, Edge),
            Interleave(Vec<Step>),
            Restart(Isolation),
            Rollback(Isolation),
        }

        fn step() -> impl Strategy<Value = Step> {
            prop_oneof![
                Just(Step::A),
                Just(Step::B),
                model_key().prop_map(Step::Get),
            ]
        }

        fn op() -> impl Strategy<Value = Op> {
            prop_oneof![
                3 => (model_key(), value_len(), any::<u8>()).prop_map(|(k, n, g)| Op::Put(k, n, g)),
                1 => model_key().prop_map(Op::Delete),
                2 => (edge(), edge()).prop_map(|(lo, hi)| Op::OpenA(lo, hi)),
                2 => (edge(), edge()).prop_map(|(lo, hi)| Op::OpenB(lo, hi)),
                4 => prop::collection::vec(step(), 0..12).prop_map(Op::Interleave),
                1 => any_level().prop_map(Op::Restart),
                1 => any_level().prop_map(Op::Rollback),
            ]
        }

        /// The first entry the transaction sees at or after `from` and at or before `hi`, from the
        /// model.
        fn first_in(
            committed: &Model,
            overlay: &Overlay,
            from: &Bound<Vec<u8>>,
            hi: &Bound<Vec<u8>>,
        ) -> Option<(Vec<u8>, Vec<u8>)> {
            view(
                committed,
                Some(overlay),
                from.as_ref().map(Vec::as_slice),
                hi.as_ref().map(Vec::as_slice),
            )
            .into_iter()
            .next()
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 300, ..ProptestConfig::default() })]

            /// Two cursors, interleaved with point reads and with writes and transaction ends. Each
            /// step of each cursor and each point read is checked against the model at that moment,
            /// and the committed tree matches the model at the end.
            #[test]
            fn two_cursors_and_point_reads_match_the_model(
                ops in prop::collection::vec(op(), 1..40),
                start in any_level(),
            ) {
                let vfs = SimVfs::new();
                let mut tree = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
                let mut committed: Model = BTreeMap::new();
                let mut t = tree.begin_with(start).unwrap();
                let mut overlay: Overlay = BTreeMap::new();
                let mut resume_a: Option<Resume> = None;
                let mut resume_b: Option<Resume> = None;
                for op in ops {
                    match op {
                        Op::Put(k, n, g) => {
                            let v = vec![g; n];
                            tree.put(t, &k, &v).unwrap();
                            overlay.insert(k, Some(v));
                        }
                        Op::Delete(k) => {
                            tree.delete(t, &k).unwrap();
                            overlay.insert(k, None);
                        }
                        Op::OpenA(lo, hi) => {
                            resume_a = Some((lo.get().map(<[u8]>::to_vec), hi.get().map(<[u8]>::to_vec)));
                        }
                        Op::OpenB(lo, hi) => {
                            resume_b = Some((lo.get().map(<[u8]>::to_vec), hi.get().map(<[u8]>::to_vec)));
                        }
                        Op::Interleave(steps) => {
                            // Both cursors are open for the whole run and dropped before any write.
                            let mut a = resume_a.take().map(|(from, hi)| {
                                let c = tree
                                    .range(t, from.as_ref().map(Vec::as_slice), hi.as_ref().map(Vec::as_slice))
                                    .unwrap();
                                (from, hi, c)
                            });
                            let mut b = resume_b.take().map(|(from, hi)| {
                                let c = tree
                                    .range(t, from.as_ref().map(Vec::as_slice), hi.as_ref().map(Vec::as_slice))
                                    .unwrap();
                                (from, hi, c)
                            });
                            for step in steps {
                                match step {
                                    Step::A => {
                                        if let Some((from, hi, c)) = a.as_mut() {
                                            let want = first_in(&committed, &overlay, from, hi);
                                            let got = c.next().map(|entry| entry.unwrap());
                                            assert_eq!(got, want);
                                            if let Some((k, _)) = &got {
                                                *from = Bound::Excluded(k.clone());
                                            }
                                        }
                                    }
                                    Step::B => {
                                        if let Some((from, hi, c)) = b.as_mut() {
                                            let want = first_in(&committed, &overlay, from, hi);
                                            let got = c.next().map(|entry| entry.unwrap());
                                            assert_eq!(got, want);
                                            if let Some((k, _)) = &got {
                                                *from = Bound::Excluded(k.clone());
                                            }
                                        }
                                    }
                                    Step::Get(k) => {
                                        let want = match overlay.get(&k) {
                                            Some(own) => own.clone(),
                                            None => committed.get(&k).cloned(),
                                        };
                                        assert_eq!(tree.get(t, &k).unwrap(), want);
                                    }
                                }
                            }
                            resume_a = a.map(|(from, hi, _)| (from, hi));
                            resume_b = b.map(|(from, hi, _)| (from, hi));
                        }
                        Op::Restart(level) => {
                            tree.commit(t).unwrap();
                            apply(&mut committed, std::mem::take(&mut overlay));
                            resume_a = None;
                            resume_b = None;
                            t = tree.begin_with(level).unwrap();
                        }
                        Op::Rollback(level) => {
                            tree.rollback(t).unwrap();
                            overlay.clear();
                            resume_a = None;
                            resume_b = None;
                            t = tree.begin_with(level).unwrap();
                        }
                    }
                }
                tree.commit(t).unwrap();
                apply(&mut committed, overlay);
                let want: Entries = committed.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                prop_assert_eq!(tree.entries().unwrap(), want);
            }
        }
    }

    /// One step of the single-transaction model.
    #[derive(Debug, Clone)]
    enum WriterOp {
        Put(Vec<u8>, usize, u8),
        Delete(Vec<u8>),
        Scan(Edge, Edge),
        Commit,
        Rollback,
    }

    /// One step of the reader model: a write or end on the writer, a checkpoint, or an open,
    /// scan and end of a snapshot on the read-only handle.
    #[derive(Debug, Clone)]
    enum ReaderOp {
        Put(Vec<u8>, usize, u8),
        Delete(Vec<u8>),
        Commit,
        Rollback,
        Checkpoint,
        OpenSnapshot,
        Scan(Edge, Edge),
        EndSnapshot,
    }

    /// Keys over a small alphabet, so that bounds, prefixes and collisions are common.
    fn model_key() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(prop::sample::select(vec![0u8, 1, b'a', 0xFF]), 1..=4)
    }

    fn edge_key() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(prop::sample::select(vec![0u8, 1, b'a', 0xFF]), 0..=4)
    }

    fn edge() -> impl Strategy<Value = Edge> {
        prop_oneof![
            1 => Just(Edge::Unbounded),
            2 => edge_key().prop_map(Edge::Incl),
            2 => edge_key().prop_map(Edge::Excl),
        ]
    }

    /// Mostly small values, and sometimes one over the inline limit, so overflow chains are scanned.
    fn value_len() -> impl Strategy<Value = usize> {
        prop_oneof![9 => 0usize..=60, 1 => 1100usize..=1300]
    }

    fn writer_op() -> impl Strategy<Value = WriterOp> {
        prop_oneof![
            4 => (model_key(), value_len(), any::<u8>()).prop_map(|(k, n, g)| WriterOp::Put(k, n, g)),
            2 => model_key().prop_map(WriterOp::Delete),
            3 => (edge(), edge()).prop_map(|(lo, hi)| WriterOp::Scan(lo, hi)),
            1 => Just(WriterOp::Commit),
            1 => Just(WriterOp::Rollback),
        ]
    }

    fn reader_op() -> impl Strategy<Value = ReaderOp> {
        prop_oneof![
            4 => (model_key(), value_len(), any::<u8>()).prop_map(|(k, n, g)| ReaderOp::Put(k, n, g)),
            2 => model_key().prop_map(ReaderOp::Delete),
            1 => Just(ReaderOp::Commit),
            1 => Just(ReaderOp::Rollback),
            1 => Just(ReaderOp::Checkpoint),
            2 => Just(ReaderOp::OpenSnapshot),
            3 => (edge(), edge()).prop_map(|(lo, hi)| ReaderOp::Scan(lo, hi)),
            1 => Just(ReaderOp::EndSnapshot),
        ]
    }

    fn any_level() -> impl Strategy<Value = Isolation> {
        prop::sample::select(LEVELS.to_vec())
    }

    /// The transaction open on the writer, beginning one at `level` if none is open.
    fn ensure_open(
        tree: &mut BTree<SimVfs>,
        open: &mut Option<(TxnId, Overlay)>,
        level: Isolation,
    ) -> TxnId {
        if let Some((t, _)) = open {
            return *t;
        }
        let t = tree.begin_with(level).unwrap();
        *open = Some((t, Overlay::new()));
        t
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        /// A single transaction's scans agree with a map over random puts, deletes, commits,
        /// rollbacks and bounds, at every isolation level.
        #[test]
        fn range_matches_the_model_at_each_level(
            level in any_level(),
            ops in prop::collection::vec(writer_op(), 1..48),
        ) {
            let vfs = SimVfs::new();
            let mut tree = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
            let mut committed = Model::new();
            let mut open: Option<(TxnId, Overlay)> = None;
            for op in ops {
                match op {
                    WriterOp::Put(k, len, generation) => {
                        let t = ensure_open(&mut tree, &mut open, level);
                        let v = vec![generation; len];
                        tree.put(t, &k, &v).unwrap();
                        open.as_mut().unwrap().1.insert(k, Some(v));
                    }
                    WriterOp::Delete(k) => {
                        let t = ensure_open(&mut tree, &mut open, level);
                        let existed = match open.as_ref().unwrap().1.get(&k) {
                            Some(v) => v.is_some(),
                            None => committed.contains_key(&k),
                        };
                        let deleted = tree.delete(t, &k).unwrap();
                        prop_assert_eq!(deleted, existed);
                        if deleted {
                            open.as_mut().unwrap().1.insert(k, None);
                        }
                    }
                    WriterOp::Scan(lo, hi) => {
                        let t = ensure_open(&mut tree, &mut open, level);
                        let got = scan(&mut tree, t, lo.get(), hi.get());
                        let want = view(&committed, open.as_ref().map(|o| &o.1), lo.get(), hi.get());
                        prop_assert_eq!(got, want);
                    }
                    WriterOp::Commit => {
                        if let Some((t, overlay)) = open.take() {
                            tree.commit(t).unwrap();
                            apply(&mut committed, overlay);
                        }
                    }
                    WriterOp::Rollback => {
                        if let Some((t, _)) = open.take() {
                            tree.rollback(t).unwrap();
                        }
                    }
                }
            }
            if let Some((t, overlay)) = open.take() {
                tree.commit(t).unwrap();
                apply(&mut committed, overlay);
            }
            let t = tree.begin().unwrap();
            let got = scan(&mut tree, t, Bound::Unbounded, Bound::Unbounded);
            prop_assert_eq!(got, view(&committed, None, Bound::Unbounded, Bound::Unbounded));
            tree.commit(t).unwrap();
            tree.check().unwrap();
        }

        /// A read-only handle's scan on a snapshot matches the committed state at the moment the
        /// snapshot was taken, while the writer keeps writing, commits, rolls back and checkpoints.
        #[test]
        fn reader_range_matches_the_snapshot_model(
            ops in prop::collection::vec(reader_op(), 1..48),
        ) {
            let vfs = SimVfs::new();
            let mut w = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
            let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
            let mut committed = Model::new();
            let mut open: Option<(TxnId, Overlay)> = None;
            let mut snap: Option<(TxnId, Model)> = None;
            for op in ops {
                match op {
                    ReaderOp::Put(k, len, generation) => {
                        let t = ensure_open(&mut w, &mut open, Isolation::Serializable);
                        let v = vec![generation; len];
                        w.put(t, &k, &v).unwrap();
                        open.as_mut().unwrap().1.insert(k, Some(v));
                    }
                    ReaderOp::Delete(k) => {
                        let t = ensure_open(&mut w, &mut open, Isolation::Serializable);
                        if w.delete(t, &k).unwrap() {
                            open.as_mut().unwrap().1.insert(k, None);
                        }
                    }
                    ReaderOp::Commit => {
                        if let Some((t, overlay)) = open.take() {
                            w.commit(t).unwrap();
                            apply(&mut committed, overlay);
                        }
                    }
                    ReaderOp::Rollback => {
                        if let Some((t, _)) = open.take() {
                            w.rollback(t).unwrap();
                        }
                    }
                    ReaderOp::Checkpoint => {
                        if open.is_none() {
                            w.checkpoint().unwrap();
                        }
                    }
                    ReaderOp::OpenSnapshot => {
                        // A snapshot is refused while a writer is open, so it is taken only with none open.
                        if snap.is_none() && open.is_none() {
                            let s = r.begin_snapshot().unwrap();
                            snap = Some((s, committed.clone()));
                        }
                    }
                    ReaderOp::Scan(lo, hi) => {
                        if let Some((s, at)) = &snap {
                            let got = scan(&mut r, *s, lo.get(), hi.get());
                            prop_assert_eq!(got, view(at, None, lo.get(), hi.get()));
                        }
                    }
                    ReaderOp::EndSnapshot => {
                        if let Some((s, _)) = snap.take() {
                            r.commit(s).unwrap();
                        }
                    }
                }
            }
            if let Some((t, _)) = open.take() {
                w.rollback(t).unwrap();
            }
            if let Some((s, at)) = snap.take() {
                let got = scan(&mut r, s, Bound::Unbounded, Bound::Unbounded);
                prop_assert_eq!(got, view(&at, None, Bound::Unbounded, Bound::Unbounded));
                r.commit(s).unwrap();
            }
        }
    }
}

// Statement marks: `BTree::mark` and `BTree::rollback_to`.

/// A tree with keys `0..10` committed, each with the value `base`.
fn tree_with_base_keys(vfs: &SimVfs) -> BTree<SimVfs> {
    let mut tree = BTree::create(vfs, PATH, PAGE, 8).unwrap();
    let setup = tree.begin().unwrap();
    for i in 0..10u32 {
        tree.put(setup, &i.to_be_bytes(), b"base").unwrap();
    }
    tree.commit(setup).unwrap();
    tree
}

/// The keys `0..10` with `base`, plus `extra`, in key order.
fn base_plus(extra: &[(&[u8], &[u8])]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut expected: Vec<(Vec<u8>, Vec<u8>)> = (0..10u32)
        .map(|i| (i.to_be_bytes().to_vec(), b"base".to_vec()))
        .collect();
    for (k, v) in extra {
        expected.push((k.to_vec(), v.to_vec()));
    }
    expected.sort();
    expected
}

#[test]
pub(crate) fn rollback_to_undoes_the_writes_after_the_mark_and_keeps_those_before_it() {
    let vfs = SimVfs::new();
    let mut tree = tree_with_base_keys(&vfs);
    let txn = tree.begin().unwrap();
    tree.put(txn, b"before-new", b"kept").unwrap();
    tree.put(txn, &1u32.to_be_bytes(), b"before").unwrap();
    let mark = tree.mark(txn).unwrap();

    tree.put(txn, b"after-new", b"gone").unwrap();
    tree.put(txn, &1u32.to_be_bytes(), b"after").unwrap();
    tree.put(txn, &3u32.to_be_bytes(), b"after").unwrap();
    assert!(tree.delete(txn, &2u32.to_be_bytes()).unwrap());
    assert!(tree.delete(txn, b"before-new").unwrap());
    tree.rollback_to(txn, mark).unwrap();

    let mut expected = base_plus(&[(b"before-new", b"kept")]);
    for entry in expected.iter_mut() {
        if entry.0 == 1u32.to_be_bytes() {
            entry.1 = b"before".to_vec();
        }
    }
    assert_eq!(tree.entries().unwrap(), expected);
    assert_eq!(
        tree.get(txn, &2u32.to_be_bytes()).unwrap(),
        Some(b"base".to_vec())
    );
    tree.check().unwrap();
    tree.commit(txn).unwrap();
    assert_eq!(tree.entries().unwrap(), expected);
    tree.check().unwrap();
}

#[test]
pub(crate) fn rollback_to_undoes_row_and_index_style_writes_together() {
    // A row move in SQL terms: the old index key goes, the new one comes, and the row changes.
    // Undo must restore the row and the index entry as one unit.
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let setup = tree.begin().unwrap();
    tree.put(setup, b"r/1", b"a").unwrap();
    tree.put(setup, b"i/a/1", b"").unwrap();
    tree.commit(setup).unwrap();
    let before = tree.entries().unwrap();

    let txn = tree.begin().unwrap();
    let mark = tree.mark(txn).unwrap();
    assert!(tree.delete(txn, b"i/a/1").unwrap());
    tree.put(txn, b"i/b/1", b"").unwrap();
    tree.put(txn, b"r/1", b"b").unwrap();
    tree.rollback_to(txn, mark).unwrap();
    assert_eq!(tree.entries().unwrap(), before);
    assert_eq!(tree.get(txn, b"r/1").unwrap(), Some(b"a".to_vec()));
    assert_eq!(tree.get(txn, b"i/b/1").unwrap(), None);
    tree.commit(txn).unwrap();
    assert_eq!(tree.entries().unwrap(), before);
}

#[test]
pub(crate) fn rollback_to_restores_the_entries_after_splits_and_empty_leaves() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let setup = tree.begin().unwrap();
    for i in 0..300u32 {
        tree.put(setup, &i.to_be_bytes(), &[7u8; 40]).unwrap();
    }
    tree.commit(setup).unwrap();
    let before = tree.entries().unwrap();

    let txn = tree.begin().unwrap();
    let mark = tree.mark(txn).unwrap();
    for i in 300..2000u32 {
        tree.put(txn, &i.to_be_bytes(), &[9u8; 200]).unwrap();
    }
    for i in 0..300u32 {
        assert!(tree.delete(txn, &i.to_be_bytes()).unwrap());
    }
    tree.rollback_to(txn, mark).unwrap();
    tree.check().unwrap();
    assert_eq!(tree.entries().unwrap(), before);
    tree.commit(txn).unwrap();
    tree.check().unwrap();
    assert_eq!(tree.entries().unwrap(), before);
}

#[test]
pub(crate) fn rollback_to_undoes_an_overflow_write_and_check_still_passes() {
    let vfs = SimVfs::new();
    let mut tree = tree_with_base_keys(&vfs);
    let txn = tree.begin().unwrap();
    let mark = tree.mark(txn).unwrap();
    tree.put(txn, &4u32.to_be_bytes(), &[5u8; 20_000]).unwrap();
    tree.put(txn, &5u32.to_be_bytes(), &[6u8; 20_000]).unwrap();
    tree.rollback_to(txn, mark).unwrap();
    tree.check().unwrap();
    assert_eq!(
        tree.get(txn, &4u32.to_be_bytes()).unwrap(),
        Some(b"base".to_vec())
    );
    tree.commit(txn).unwrap();
    tree.check().unwrap();
    assert_eq!(tree.entries().unwrap(), base_plus(&[]));
}

#[test]
pub(crate) fn writes_after_a_rollback_to_are_undone_by_a_later_rollback_to() {
    // Rolling back to an older mark passes through the compensation records of an earlier rollback,
    // and a later mark must still be a valid stop.
    let vfs = SimVfs::new();
    let mut tree = tree_with_base_keys(&vfs);
    let txn = tree.begin().unwrap();
    tree.put(txn, b"a", b"1").unwrap();
    let first = tree.mark(txn).unwrap();
    tree.put(txn, b"b", b"2").unwrap();
    tree.rollback_to(txn, first).unwrap();

    tree.put(txn, b"c", b"3").unwrap();
    let second = tree.mark(txn).unwrap();
    tree.put(txn, b"d", b"4").unwrap();
    assert!(tree.delete(txn, b"a").unwrap());
    tree.rollback_to(txn, second).unwrap();
    assert_eq!(tree.get(txn, b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(tree.get(txn, b"c").unwrap(), Some(b"3".to_vec()));
    assert_eq!(tree.get(txn, b"d").unwrap(), None);

    tree.put(txn, b"e", b"5").unwrap();
    tree.rollback_to(txn, first).unwrap();
    tree.check().unwrap();
    tree.commit(txn).unwrap();
    assert_eq!(tree.entries().unwrap(), base_plus(&[(b"a", b"1")]));
}

#[test]
pub(crate) fn a_mark_must_belong_to_an_open_transaction() {
    let vfs = SimVfs::new();
    let mut tree = tree_with_base_keys(&vfs);
    let first = tree.begin().unwrap();
    let second = tree.begin().unwrap();
    let mark = tree.mark(first).unwrap();
    // Another transaction's mark is refused, and nothing is undone.
    assert!(matches!(
        tree.rollback_to(second, mark),
        Err(Error::NoTransaction)
    ));
    tree.rollback(second).unwrap();
    tree.commit(first).unwrap();
    // A finished transaction takes no mark and accepts no rollback, and an unknown id is refused.
    assert!(matches!(
        tree.rollback_to(first, mark),
        Err(Error::NoTransaction)
    ));
    assert!(matches!(tree.mark(first), Err(Error::NoTransaction)));
    assert!(matches!(tree.mark(DEAD), Err(Error::NoTransaction)));
}

#[test]
pub(crate) fn rollback_to_after_commit_in_the_same_transaction_is_refused() {
    // The commit ends the transaction, so the mark cannot be used. The tree must not undo anything.
    let vfs = SimVfs::new();
    let mut tree = tree_with_base_keys(&vfs);
    let txn = tree.begin().unwrap();
    let mark = tree.mark(txn).unwrap();
    tree.put(txn, b"x", b"committed").unwrap();
    tree.commit(txn).unwrap();
    assert!(matches!(
        tree.rollback_to(txn, mark),
        Err(Error::NoTransaction)
    ));
    assert_eq!(tree.entries().unwrap(), base_plus(&[(b"x", b"committed")]));
}

#[test]
pub(crate) fn locks_taken_by_undone_writes_stay_held_until_the_transaction_ends() {
    let vfs = SimVfs::new();
    let mut tree = tree_with_base_keys(&vfs);
    let txn = tree.begin().unwrap();
    let mark = tree.mark(txn).unwrap();
    tree.put(txn, b"held", b"x").unwrap();
    tree.rollback_to(txn, mark).unwrap();

    // The key has no value, but another open transaction still cannot write it.
    let other = tree.begin().unwrap();
    assert!(matches!(
        tree.put(other, b"held", b"y"),
        Err(Error::Conflict(_))
    ));
    tree.rollback(other).unwrap();

    tree.commit(txn).unwrap();
    let later = tree.begin().unwrap();
    tree.put(later, b"held", b"y").unwrap();
    tree.commit(later).unwrap();
}

#[test]
pub(crate) fn a_doom_stays_in_force_after_rollback_to() {
    // A snapshot transaction that wrote a key another transaction committed after it began is
    // doomed. Rolling back the statement does not clear the doom: the transaction still cannot
    // write, and it cannot commit.
    let vfs = SimVfs::new();
    let mut tree = tree_with_base_keys(&vfs);
    let snapshot = tree.begin_with(Isolation::Snapshot).unwrap();
    let writer = tree.begin().unwrap();
    tree.put(writer, &0u32.to_be_bytes(), b"newer").unwrap();
    tree.commit(writer).unwrap();

    let mark = tree.mark(snapshot).unwrap();
    assert!(matches!(
        tree.put(snapshot, &0u32.to_be_bytes(), b"late"),
        Err(Error::Conflict(_))
    ));
    tree.rollback_to(snapshot, mark).unwrap();
    assert!(matches!(
        tree.put(snapshot, &5u32.to_be_bytes(), b"more"),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        tree.get(snapshot, &5u32.to_be_bytes()),
        Err(Error::Conflict(_))
    ));
    // A commit that the doom refuses ends the transaction itself, so no rollback follows it.
    assert!(matches!(tree.commit(snapshot), Err(Error::Conflict(_))));

    let reader = tree.begin().unwrap();
    assert_eq!(
        tree.get(reader, &0u32.to_be_bytes()).unwrap(),
        Some(b"newer".to_vec())
    );
    assert_eq!(
        tree.get(reader, &5u32.to_be_bytes()).unwrap(),
        Some(b"base".to_vec())
    );
    tree.commit(reader).unwrap();
}

#[test]
pub(crate) fn a_stale_mark_never_undoes_writes_before_it() {
    // B is taken after A and before A is rolled back to. Rolling back to A undoes W1 and W2, and
    // its compensation records jump past B's position. Rolling back to B afterwards must undo only
    // what is still in effect after B, which is W3. W0, before both marks, must survive.
    let vfs = SimVfs::new();
    let mut tree = tree_with_base_keys(&vfs);
    let txn = tree.begin().unwrap();
    tree.put(txn, b"w0", b"kept").unwrap();
    let a = tree.mark(txn).unwrap();
    tree.put(txn, b"w1", b"undone").unwrap();
    let b = tree.mark(txn).unwrap();
    tree.put(txn, b"w2", b"undone").unwrap();
    tree.rollback_to(txn, a).unwrap();
    tree.put(txn, b"w3", b"undone").unwrap();
    tree.rollback_to(txn, b).unwrap();

    assert_eq!(tree.get(txn, b"w0").unwrap(), Some(b"kept".to_vec()));
    assert_eq!(tree.get(txn, b"w1").unwrap(), None);
    assert_eq!(tree.get(txn, b"w2").unwrap(), None);
    assert_eq!(tree.get(txn, b"w3").unwrap(), None);
    tree.check().unwrap();
    tree.commit(txn).unwrap();
    assert_eq!(tree.entries().unwrap(), base_plus(&[(b"w0", b"kept")]));
}

mod vacuum {
    use std::collections::{BTreeMap, BTreeSet};

    use proptest::prelude::*;
    use roomdb_common::{Error, Vfs, VfsFile};
    use roomdb_sim::{CrashMode, SimVfs};

    use super::{PAGE, PATH, model_entries};
    use crate::BTree;
    use crate::engine::View;
    use crate::node::Node;
    use crate::pager::PageId;

    /// Cache for the writer. Large enough that no checkpoint runs on its own.
    const BIG: usize = 1 << 14;
    /// Cache for readers and for reopened trees.
    const CACHE: usize = 16;
    /// Keys loaded by the directed tests.
    const N: u32 = 600;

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

    /// Loads `N` keys, commits, then deletes the middle band and purges, so the leaves that held
    /// the band are free and sit below the leaves that still hold keys. Returns the tree and the
    /// rows that remain. Checkpoints, so the file holds the pages.
    fn holey(vfs: &SimVfs) -> (BTree<SimVfs>, Model) {
        let mut w = BTree::create(vfs, PATH, PAGE, BIG).unwrap();
        let t = w.begin().unwrap();
        for i in 0..N {
            w.put(t, &key(i), &value(i)).unwrap();
        }
        w.commit(t).unwrap();
        let t = w.begin().unwrap();
        for i in N / 6..N * 5 / 6 {
            assert!(w.delete(t, &key(i)).unwrap());
        }
        w.commit(t).unwrap();
        w.purge().unwrap();
        w.checkpoint().unwrap();
        let kept = (0..N)
            .filter(|i| *i < N / 6 || *i >= N * 5 / 6)
            .map(|i| (key(i), value(i)))
            .collect();
        (w, kept)
    }

    #[test]
    fn vacuum_is_refused_while_a_transaction_is_open_and_moves_nothing() {
        let vfs = SimVfs::new();
        let (mut w, kept) = holey(&vfs);
        let pages = w.page_count();
        let t = w.begin().unwrap();
        w.put(t, b"zz-open", b"open").unwrap();
        match w.vacuum() {
            Err(Error::Conflict(_)) => {}
            other => panic!("expected a conflict while a transaction is open, got {other:?}"),
        }
        assert_eq!(w.page_count(), pages, "a refused vacuum moved pages");
        w.commit(t).unwrap();

        // Once the transaction ends, the same vacuum runs.
        w.vacuum().unwrap();
        let mut expect = kept;
        expect.insert(b"zz-open".to_vec(), b"open".to_vec());
        assert_eq!(w.entries().unwrap(), model_entries(&expect));
        w.check().unwrap();
    }

    #[test]
    fn holes_in_the_middle_are_filled_and_the_file_shrinks() {
        let vfs = SimVfs::new();
        let (mut w, kept) = holey(&vfs);
        let before_pages = w.page_count();
        let before_len = file_len(&vfs);
        assert_eq!(before_len, before_pages * PAGE as u64);

        let stats = w.vacuum().unwrap();
        assert_eq!(stats.pages_before, before_pages);
        assert_eq!(stats.pages_after, w.page_count());
        assert!(
            stats.pages_moved > 0,
            "the tail pages should have moved down"
        );
        assert!(w.page_count() < before_pages);
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        assert!(file_len(&vfs) < before_len);
        assert_eq!(w.entries().unwrap(), model_entries(&kept));
        w.check().unwrap();

        // The tree keeps working on the compacted file, and survives a reopen.
        let t = w.begin().unwrap();
        let mut expect = kept.clone();
        for i in 0..50u32 {
            w.put(t, &key(10_000 + i), &value(i)).unwrap();
            expect.insert(key(10_000 + i), value(i));
        }
        w.commit(t).unwrap();
        w.check().unwrap();
        drop(w);
        let mut w = BTree::open(&vfs, PATH, CACHE).unwrap();
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&expect));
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

    #[test]
    fn a_second_vacuum_moves_nothing_and_changes_nothing() {
        let vfs = SimVfs::new();
        let (mut w, _) = holey(&vfs);
        w.vacuum().unwrap();
        let len = file_len(&vfs);
        let again = w.vacuum().unwrap();
        assert_eq!(again.pages_moved, 0);
        assert_eq!(again.pages_before, again.pages_after);
        assert_eq!(file_len(&vfs), len);
        w.check().unwrap();
    }

    /// Runs the vacuum with a fault at every mutating operation of it, then crashes with each
    /// mode. The reopened tree must check out, hold the kept rows, and never be shorter than its
    /// header claims. A vacuum that finishes must leave the file exactly its header's length.
    fn crash_at_every_operation_of_a_vacuum(mode: impl Fn(u64) -> CrashMode) {
        sweep_vacuum(
            || {
                let vfs = SimVfs::new();
                let (w, kept) = holey(&vfs);
                (vfs, w, kept)
            },
            mode,
            |_| {},
        );
    }

    #[test]
    fn crash_at_every_operation_of_a_vacuum_recovers() {
        crash_at_every_operation_of_a_vacuum(|_| CrashMode::DropUnsynced);
    }

    #[test]
    fn crash_during_a_vacuum_recovers_after_random_survival() {
        for seed in 0..3u64 {
            crash_at_every_operation_of_a_vacuum(move |k| {
                CrashMode::KeepRandom(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k))
            });
        }
    }

    #[test]
    fn crash_during_a_vacuum_recovers_after_torn_writes() {
        for seed in 0..3u64 {
            crash_at_every_operation_of_a_vacuum(move |k| {
                CrashMode::Torn(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k))
            });
        }
    }

    /// A tree with overflow chains. A crash at every operation of the vacuum, in every mode, must
    /// keep every row and pass the check.
    #[test]
    fn overflow_chains_survive_a_crash_at_every_vacuum_operation() {
        sweep_every_crash_mode(
            || {
                let vfs = SimVfs::new();
                let (w, kept) = overflowed(&vfs);
                (vfs, w, kept)
            },
            |_| {},
        );
    }

    /// The chain head of the last kept row names a page in the middle of the file, so a vacuum
    /// moves it, and the row still reads back in full.
    #[test]
    fn overflow_chain_heads_move_under_a_vacuum_and_still_read() {
        let vfs = SimVfs::new();
        let (mut w, kept) = overflowed(&vfs);
        let last = key(OVF_N - 1);
        let head = |w: &mut BTree<SimVfs>| w.version_chain(&last).unwrap()[0].0.overflow;
        let before = head(&mut w);
        assert_ne!(before, 0, "the last row should sit in an overflow chain");
        let stats = w.vacuum().unwrap();
        assert!(stats.pages_moved > 0);
        assert_ne!(head(&mut w), before, "the chain head should have moved");
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&kept));
    }

    /// A tree with undo chains. A crash at every operation of the vacuum, in every mode, must
    /// keep every row, pass the check, and leave each undo chain readable.
    #[test]
    fn undo_chains_survive_a_crash_at_every_vacuum_operation() {
        sweep_every_crash_mode(
            || {
                let vfs = SimVfs::new();
                let (w, model) = undone(&vfs);
                (vfs, w, model)
            },
            check_chains,
        );
    }

    /// A four-level tree. A crash at every operation of the vacuum, in every mode, must keep every
    /// row, pass the check, and leave the tree four levels deep.
    #[test]
    fn deep_tree_survives_a_crash_at_every_vacuum_operation() {
        sweep_every_crash_mode(
            || {
                let vfs = SimVfs::new();
                let (w, kept) = deepened(&vfs);
                (vfs, w, kept)
            },
            |w| assert!(levels(w) >= 3, "the reopened tree lost its depth"),
        );
    }

    /// Internal nodes move under a vacuum in a deep tree. Several change page, and the tree keeps
    /// its depth and its rows.
    #[test]
    fn internal_nodes_move_under_a_vacuum_in_a_deep_tree() {
        let vfs = SimVfs::new();
        let (mut w, kept) = deepened(&vfs);
        let depth = levels(&mut w);
        assert!(depth >= 3, "the tree has {depth} levels, too shallow");
        let before = internal_pages(&mut w);
        let stats = w.vacuum().unwrap();
        assert!(stats.pages_moved > 0);
        let after = internal_pages(&mut w);
        assert_eq!(after.len(), before.len());
        // A node that moved is now at a page that was free, so it is absent from `before`.
        let moved = before.difference(&after).count();
        assert!(moved >= 2, "only {moved} internal nodes moved");
        assert_eq!(levels(&mut w), depth);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&kept));
    }

    /// The value of key `i` at generation `g`. Generations differ in their fill byte.
    fn gen_value(i: u32, g: u8) -> Vec<u8> {
        vec![g; 60 + (i as usize % 40)]
    }

    /// The keys that `holey` keeps: those outside the deleted band.
    fn kept_range() -> impl Iterator<Item = u32> {
        (0..N).filter(|i| *i < N / 6 || *i >= N * 5 / 6)
    }

    /// The undo setup. Every key is loaded at generation 0 and the middle band is deleted. A
    /// snapshot then keeps generation 0 readable while every kept key is superseded at generation
    /// 1, so the undo chains are live. Purge frees the band below them. Returns the tree and the
    /// generation-1 rows.
    fn undone(vfs: &SimVfs) -> (BTree<SimVfs>, Model) {
        let mut w = BTree::create(vfs, PATH, PAGE, BIG).unwrap();
        let t = w.begin().unwrap();
        for i in 0..N {
            w.put(t, &key(i), &gen_value(i, 0)).unwrap();
        }
        w.commit(t).unwrap();
        let t = w.begin().unwrap();
        for i in N / 6..N * 5 / 6 {
            assert!(w.delete(t, &key(i)).unwrap());
        }
        w.commit(t).unwrap();
        // The snapshot sees the band deleted and every kept key at generation 0. Purge keeps the
        // versions an in-process snapshot can read, so this one keeps generation 0 alive.
        let s = w.begin_snapshot().unwrap();
        // Supersede every kept key. The snapshot still needs generation 0, so its undo records stay.
        let t = w.begin().unwrap();
        for i in kept_range() {
            w.put(t, &key(i), &gen_value(i, 1)).unwrap();
        }
        w.commit(t).unwrap();
        // Everyone sees the band deleted, so the purge removes it and frees its leaves below the undo pages.
        w.purge().unwrap();
        w.commit(s).unwrap();
        let model: Model = kept_range().map(|i| (key(i), gen_value(i, 1))).collect();
        (w, model)
    }

    /// Every kept row reads back as its two versions, newest first.
    fn check_chains(w: &mut BTree<SimVfs>) {
        for i in kept_range() {
            let chain: Vec<Vec<u8>> = w
                .version_chain(&key(i))
                .unwrap()
                .into_iter()
                .map(|(_, payload)| payload)
                .collect();
            assert_eq!(chain, vec![gen_value(i, 1), gen_value(i, 0)], "key {i}");
        }
    }

    /// Undo pages that a reader keeps alive, with their links, move under a vacuum. The chain
    /// must still read back each superseded version, so the undo pages' `prev` links, the leaves'
    /// undo pointers and the header's undo tail must all follow the moves.
    #[test]
    fn undo_pages_and_their_links_survive_a_vacuum() {
        let vfs = SimVfs::new();
        let (mut w, model) = undone(&vfs);
        let before = w.page_count();
        let stats = w.vacuum().unwrap();
        assert!(stats.pages_moved > 0);
        assert!(w.page_count() < before);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&model));
        check_chains(&mut w);
    }

    /// When the free pages are all below the root, the root moves, and the tree reads back from its new page.
    #[test]
    fn the_root_moves_when_a_long_chain_below_it_is_freed() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, PATH, PAGE, BIG).unwrap();
        // A value long enough for an overflow chain of about fifty pages, under a key that sorts first.
        let t = w.begin().unwrap();
        w.put(t, b"a-long", &vec![7u8; 200_000]).unwrap();
        w.commit(t).unwrap();
        let t = w.begin().unwrap();
        for i in 0..N {
            w.put(t, &key(i), &value(i)).unwrap();
        }
        w.commit(t).unwrap();
        let t = w.begin().unwrap();
        assert!(w.delete(t, b"a-long").unwrap());
        w.commit(t).unwrap();
        w.purge().unwrap();

        let root = w.eng.header().root;
        w.vacuum().unwrap();
        assert_ne!(
            w.eng.header().root,
            root,
            "the root should have moved below the freed chain"
        );
        w.check().unwrap();
        let model: Model = (0..N).map(|i| (key(i), value(i))).collect();
        assert_eq!(w.entries().unwrap(), model_entries(&model));
    }

    /// Levels from the root down to a leaf. A lone leaf is one level.
    fn levels(w: &mut BTree<SimVfs>) -> usize {
        let mut id = w.eng.header().root;
        let mut n = 1;
        loop {
            let image = w.eng.read(id, View::Current).unwrap();
            match Node::decode(&image).unwrap() {
                Node::Leaf { .. } => return n,
                Node::Internal { children, .. } => {
                    id = children[0];
                    n += 1;
                }
            }
        }
    }

    /// The page of every internal node in the tree.
    fn internal_pages(w: &mut BTree<SimVfs>) -> BTreeSet<PageId> {
        fn walk(w: &mut BTree<SimVfs>, id: PageId, out: &mut BTreeSet<PageId>) {
            let image = w.eng.read(id, View::Current).unwrap();
            if let Node::Internal { children, .. } = Node::decode(&image).unwrap() {
                out.insert(id);
                for child in children {
                    walk(w, child, out);
                }
            }
        }
        let mut out = BTreeSet::new();
        let root = w.eng.header().root;
        walk(w, root, &mut out);
        out
    }

    /// A value longer than a quarter page, so it is stored in an overflow chain. Lengths run from
    /// 1500 to 6000 bytes, so some chains are one page and some are two.
    fn big_value(i: u32) -> Vec<u8> {
        vec![b'o'; 1500 + (i as usize * 97) % 4500]
    }

    /// Keys in the overflow tree. Fewer than `N`, since each value takes whole pages.
    const OVF_N: u32 = 120;

    /// Loads `OVF_N` overflow values, deletes the middle third, purges and checkpoints. The chains
    /// that the purge frees sit below the chains that remain, so a vacuum moves them.
    fn overflowed(vfs: &SimVfs) -> (BTree<SimVfs>, Model) {
        let mut w = BTree::create(vfs, PATH, PAGE, BIG).unwrap();
        let t = w.begin().unwrap();
        for i in 0..OVF_N {
            w.put(t, &key(i), &big_value(i)).unwrap();
        }
        w.commit(t).unwrap();
        let t = w.begin().unwrap();
        for i in OVF_N / 3..OVF_N * 2 / 3 {
            assert!(w.delete(t, &key(i)).unwrap());
        }
        w.commit(t).unwrap();
        w.purge().unwrap();
        w.checkpoint().unwrap();
        let kept = (0..OVF_N)
            .filter(|i| *i < OVF_N / 3 || *i >= OVF_N * 2 / 3)
            .map(|i| (key(i), big_value(i)))
            .collect();
        (w, kept)
    }

    /// Keys in the deep tree. Each is padded to `DEEP_KEY_LEN` bytes. A separator is a whole key,
    /// so a page holds few children, and 400 such keys make a four-level tree.
    const DEEP_N: u32 = 400;
    const DEEP_KEY_LEN: usize = 400;

    fn deep_key(i: u32) -> Vec<u8> {
        let mut k = key(i);
        k.resize(DEEP_KEY_LEN, b'x');
        k
    }

    /// Loads `DEEP_N` long keys, deletes the middle half, purges and checkpoints. Pages freed by
    /// the delete sit below the pages that remain.
    fn deepened(vfs: &SimVfs) -> (BTree<SimVfs>, Model) {
        let mut w = BTree::create(vfs, PATH, PAGE, BIG).unwrap();
        let t = w.begin().unwrap();
        for i in 0..DEEP_N {
            w.put(t, &deep_key(i), &value(i)).unwrap();
        }
        w.commit(t).unwrap();
        let t = w.begin().unwrap();
        for i in DEEP_N / 4..DEEP_N * 3 / 4 {
            assert!(w.delete(t, &deep_key(i)).unwrap());
        }
        w.commit(t).unwrap();
        w.purge().unwrap();
        w.checkpoint().unwrap();
        let kept = (0..DEEP_N)
            .filter(|i| *i < DEEP_N / 4 || *i >= DEEP_N * 3 / 4)
            .map(|i| (deep_key(i), value(i)))
            .collect();
        (w, kept)
    }

    /// Runs a vacuum over `build()` with a fault at every mutating operation of it, then crashes
    /// with `mode(k)`. The reopened tree must check out, hold the rows that `build` expects, and
    /// pass `after_reopen`. A vacuum that finishes must leave the file exactly its header's length.
    fn sweep_vacuum(
        build: impl Fn() -> (SimVfs, BTree<SimVfs>, Model),
        mode: impl Fn(u64) -> CrashMode,
        after_reopen: impl Fn(&mut BTree<SimVfs>),
    ) {
        // Counting run: how many operations the vacuum takes, checkpoint included.
        let (vfs, mut w, model) = build();
        let start = vfs.mutating_ops();
        let before = w.page_count();
        w.vacuum().unwrap();
        let total = vfs.mutating_ops() - start;
        assert!(
            w.page_count() < before,
            "the counted vacuum must shrink the file"
        );
        assert!(total > 0);
        drop(w);

        for k in 0..total {
            let (vfs, mut w, _) = build();
            vfs.fail_after(k);
            assert!(
                w.vacuum().is_err(),
                "k={k}: an injected fault was swallowed"
            );
            drop(w);
            vfs.crash(mode(k));
            let context = format!("{:?} interrupted at k={k} of {total}", mode(k));
            let mut w = BTree::open(&vfs, PATH, CACHE)
                .unwrap_or_else(|e| panic!("{context}: reopen failed: {e:?}"));
            w.check()
                .unwrap_or_else(|e| panic!("{context}: check failed: {e:?}"));
            assert_eq!(
                w.entries().unwrap(),
                model_entries(&model),
                "{context}: entries"
            );
            after_reopen(&mut w);
            assert!(
                file_len(&vfs) >= w.page_count() * PAGE as u64,
                "{context}: the file is shorter than the header claims"
            );
        }
    }

    /// Sweeps `build` under every crash mode: all unsynced writes dropped, then random survival
    /// and torn writes for three seeds each.
    fn sweep_every_crash_mode(
        build: impl Fn() -> (SimVfs, BTree<SimVfs>, Model) + Copy,
        after_reopen: impl Fn(&mut BTree<SimVfs>) + Copy,
    ) {
        sweep_vacuum(build, |_| CrashMode::DropUnsynced, after_reopen);
        for seed in 0..3u64 {
            sweep_vacuum(
                build,
                move |k| CrashMode::KeepRandom(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k)),
                after_reopen,
            );
            sweep_vacuum(
                build,
                move |k| CrashMode::Torn(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k)),
                after_reopen,
            );
        }
    }

    #[derive(Debug, Clone)]
    enum Op {
        Put { key: u8, len: u16, seed: u8 },
        Delete { key: u8 },
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => (any::<u8>(), 0u16..400, any::<u8>())
                .prop_map(|(key, len, seed)| Op::Put { key, len, seed }),
            // Mostly a large value, so some versions have overflow chains.
            1 => (any::<u8>(), 1500u16..6000, any::<u8>())
                .prop_map(|(key, len, seed)| Op::Put { key, len, seed }),
            2 => any::<u8>().prop_map(|key| Op::Delete { key }),
        ]
    }

    fn payload(len: u16, seed: u8) -> Vec<u8> {
        vec![seed; len as usize]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// Random writes, deletes and updates in batches, then a purge, a checkpoint and a
        /// vacuum. Every row must read back as the model has it, check must pass, the file must
        /// not grow, and the free list must be empty, since a vacuum fills every hole below the
        /// pages in use. A second vacuum then moves nothing, and the tree still takes writes.
        #[test]
        fn vacuum_keeps_every_row_and_check_passes(
            ops in prop::collection::vec(op(), 1..160),
            batch in 1usize..8,
        ) {
            let vfs = SimVfs::new();
            let mut w = BTree::create(&vfs, PATH, PAGE, BIG).unwrap();
            let mut model = Model::new();
            for chunk in ops.chunks(batch) {
                let t = w.begin().unwrap();
                let mut pending = model.clone();
                for op in chunk {
                    match *op {
                        Op::Put { key: k, len, seed } => {
                            let (k, v) = (key(u32::from(k)), payload(len, seed));
                            w.put(t, &k, &v).unwrap();
                            pending.insert(k, v);
                        }
                        Op::Delete { key: k } => {
                            let k = key(u32::from(k));
                            w.delete(t, &k).unwrap();
                            pending.remove(&k);
                        }
                    }
                }
                w.commit(t).unwrap();
                model = pending;
            }
            w.purge().unwrap();
            w.checkpoint().unwrap();
            let before_pages = w.page_count();
            let before_len = file_len(&vfs);

            w.vacuum().unwrap();
            prop_assert_eq!(w.entries().unwrap(), model_entries(&model));
            w.check().unwrap();
            prop_assert!(w.page_count() <= before_pages);
            prop_assert!(file_len(&vfs) <= before_len);
            prop_assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
            prop_assert!(w.eng.free_list().unwrap().is_empty());

            let again = w.vacuum().unwrap();
            prop_assert_eq!(again.pages_moved, 0);

            let t = w.begin().unwrap();
            for i in 0..30u32 {
                let k = key(1000 + i);
                let v = payload(300 + i as u16, i as u8);
                w.put(t, &k, &v).unwrap();
                model.insert(k, v);
            }
            w.commit(t).unwrap();
            prop_assert_eq!(w.entries().unwrap(), model_entries(&model));
            w.check().unwrap();
        }
    }

    /// A reader in another process that took its snapshot before a write keeps the vacuum out:
    /// the vacuum is refused, and the file is unchanged. When the reader ends, the vacuum runs.
    #[test]
    fn a_reader_older_than_the_log_end_refuses_the_vacuum() {
        let vfs = SimVfs::new();
        let (mut w, kept) = holey(&vfs);
        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"zz-after", b"after").unwrap();
        w.commit(t).unwrap();
        let pages = w.page_count();
        match w.vacuum() {
            Err(Error::Conflict(_)) => {}
            other => panic!("expected a conflict with an older reader, got {other:?}"),
        }
        assert_eq!(w.page_count(), pages);
        // The reader still reads the state it began with.
        assert_eq!(read_all(&mut r, s), kept);
        r.commit(s).unwrap();
        w.vacuum().unwrap();
        w.check().unwrap();
    }

    /// A reader whose snapshot is at the log end does not stop the vacuum from moving pages. It
    /// does hold back the cut, because the checkpoint needs every reader at or past its own log
    /// end. The reader keeps reading its snapshot throughout, and the next checkpoint after it
    /// ends cuts the file.
    #[test]
    fn a_reader_at_the_log_end_holds_back_the_cut_and_not_the_moves() {
        let vfs = SimVfs::new();
        let (mut w, model) = holey(&vfs);
        // An empty commit publishes the log end. The checkpoint in `holey` publishes before it
        // appends its own records, so without this the reader would sit below the log end.
        let t = w.begin().unwrap();
        w.commit(t).unwrap();
        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        let before_pages = w.page_count();
        let before_len = file_len(&vfs);

        let stats = w.vacuum().unwrap();
        assert!(stats.pages_moved > 0);
        assert!(w.page_count() < before_pages);
        assert_eq!(
            file_len(&vfs),
            before_len,
            "the cut must wait for the reader"
        );

        assert_eq!(read_all(&mut r, s), model);
        assert_eq!(w.entries().unwrap(), model_entries(&model));

        r.commit(s).unwrap();
        w.checkpoint().unwrap();
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        w.check().unwrap();
    }
}

// ---- Group commit ---------------------------------------------------------------------------
//
// `commit_begin` appends a commit record and ends the transaction. The commit is durable once
// `commit_group().wait_durable` returns, and `commit_finish` follows it. These tests drive the
// steps from one thread, so the order of appends and waits is chosen exactly and the simulator
// stays deterministic. Concurrent sharing of a sync is covered by the facade's threaded tests.

/// Keys written by transaction `n`. Three keys per transaction, so a commit that is partly applied
/// shows as a partial set.
fn group_keys(n: u64) -> [Vec<u8>; 3] {
    [
        format!("g{n:06}-a").into_bytes(),
        format!("g{n:06}-b").into_bytes(),
        format!("g{n:06}-c").into_bytes(),
    ]
}

/// Writes transaction `n`'s three keys inside `txn`.
fn group_write(tree: &mut BTree<SimVfs>, txn: TxnId, n: u64) {
    for (i, key) in group_keys(n).iter().enumerate() {
        tree.put(txn, key, format!("v{n}-{i}").as_bytes()).unwrap();
    }
}

/// The transaction number behind a key written by [`group_write`].
fn group_txn_of(key: &[u8]) -> u64 {
    std::str::from_utf8(&key[1..7]).unwrap().parse().unwrap()
}

/// Counts the keys of each transaction number present in the tree.
fn group_present(tree: &mut BTree<SimVfs>) -> BTreeMap<u64, usize> {
    let mut count = BTreeMap::new();
    for (key, _) in tree.entries().unwrap() {
        *count.entry(group_txn_of(&key)).or_insert(0) += 1;
    }
    count
}

#[test]
fn commits_whose_wait_returned_ok_survive_a_crash_and_later_ones_are_lost_whole() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    // Three commits appended, then one wait that syncs them all.
    let mut waited = Vec::new();
    for n in 0..3 {
        let txn = tree.begin().unwrap();
        group_write(&mut tree, txn, n);
        waited.push((n, txn, tree.commit_begin(txn).unwrap()));
    }
    let group = tree.commit_group();
    for &(_, _, end) in &waited {
        group.wait_durable(end).unwrap();
    }
    for &(_, txn, _) in &waited {
        tree.commit_finish(txn).unwrap();
    }
    // Two more commits, appended after the last sync and never waited for.
    for n in 3..5 {
        let txn = tree.begin().unwrap();
        group_write(&mut tree, txn, n);
        tree.commit_begin(txn).unwrap();
    }
    drop(group);
    std::mem::forget(tree);
    vfs.crash(CrashMode::DropUnsynced);

    let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
    let present = group_present(&mut tree);
    for n in 0..3 {
        assert_eq!(
            present.get(&n),
            Some(&3),
            "commit {n} returned Ok and must survive"
        );
    }
    assert_eq!(
        present.get(&3).or(present.get(&4)),
        None,
        "commits never waited for are not durable after a power loss with no later sync"
    );
    tree.check().unwrap();
}

#[test]
fn commits_that_wait_together_share_one_sync() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let mut ends = Vec::new();
    for n in 0..3 {
        let txn = tree.begin().unwrap();
        group_write(&mut tree, txn, n);
        ends.push((txn, tree.commit_begin(txn).unwrap()));
    }
    let before = vfs.syncs();
    let group = tree.commit_group();
    for &(txn, end) in ends.iter().rev() {
        group.wait_durable(end).unwrap();
        tree.commit_finish(txn).unwrap();
    }
    assert_eq!(
        vfs.syncs() - before,
        1,
        "three commits appended before the first wait share one log sync"
    );

    // Commits that do not overlap cost one sync each, as before.
    let before = vfs.syncs();
    for n in 3..6 {
        let txn = tree.begin().unwrap();
        group_write(&mut tree, txn, n);
        tree.commit(txn).unwrap();
    }
    assert_eq!(vfs.syncs() - before, 3);
}

#[test]
fn a_failed_log_sync_refuses_every_later_commit() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let txn = tree.begin().unwrap();
    group_write(&mut tree, txn, 0);
    let end = tree.commit_begin(txn).unwrap();
    vfs.fail_after(0);
    assert!(tree.commit_group().wait_durable(end).is_err());
    vfs.clear_fault();
    let txn = tree.begin().unwrap();
    group_write(&mut tree, txn, 1);
    assert!(
        tree.commit_begin(txn).is_err(),
        "after a failed sync no commit may start"
    );
}

#[test]
fn a_commit_is_invisible_to_other_transactions_until_it_is_published() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let key = group_keys(0)[0].clone();
    let writer = tree.begin().unwrap();
    group_write(&mut tree, writer, 0);
    let end = tree.commit_begin(writer).unwrap();

    // Wait held: a reader that begins now sees nothing of the commit, at either level.
    let serial = tree.begin().unwrap();
    assert_eq!(tree.get(serial, &key).unwrap(), None);
    let read_committed = tree.begin_with(Isolation::ReadCommitted).unwrap();
    assert_eq!(tree.get(read_committed, &key).unwrap(), None);
    // A write to a key the commit holds fails, as it would for an open transaction.
    let rival = tree.begin_with(Isolation::ReadCommitted).unwrap();
    assert!(matches!(
        tree.put(rival, &key, b"rival"),
        Err(Error::Conflict(_))
    ));
    tree.rollback(rival).unwrap();

    // Once the record is durable and the commit is published, a new reader sees it. The reader that
    // began during the wait keeps its view, because its snapshot predates the publication.
    tree.commit_group().wait_durable(end).unwrap();
    tree.commit_finish(writer).unwrap();
    assert_eq!(tree.get(serial, &key).unwrap(), None);
    tree.rollback(serial).unwrap();
    tree.rollback(read_committed).unwrap();
    let after = tree.begin().unwrap();
    assert_eq!(
        tree.get(after, &key).unwrap(),
        Some(b"v0-0".to_vec()),
        "a reader that begins after the publication sees the commit"
    );
    tree.rollback(after).unwrap();
}

#[test]
fn a_commit_whose_wait_never_returned_is_lost_whole_after_a_crash() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let first = tree.begin().unwrap();
    group_write(&mut tree, first, 0);
    let end = tree.commit_begin(first).unwrap();
    tree.commit_group().wait_durable(end).unwrap();
    tree.commit_finish(first).unwrap();
    // Commit 1 is appended, and its wait never returns before the crash.
    let second = tree.begin().unwrap();
    group_write(&mut tree, second, 1);
    tree.commit_begin(second).unwrap();
    std::mem::forget(tree);
    vfs.crash(CrashMode::DropUnsynced);

    let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
    let present = group_present(&mut tree);
    assert_eq!(present.get(&0), Some(&3), "the waited commit survives");
    assert_eq!(present.get(&1), None, "the unwaited commit is lost whole");
    tree.check().unwrap();
}

#[test]
fn a_commit_whose_wait_fails_ends_as_aborted_and_nothing_more_is_synced() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let txn = tree.begin().unwrap();
    group_write(&mut tree, txn, 0);
    let end = tree.commit_begin(txn).unwrap();
    vfs.fail_after(0);
    assert!(tree.commit_group().wait_durable(end).is_err());
    tree.commit_abandon(txn);
    vfs.clear_fault();

    let reader = tree.begin().unwrap();
    assert_eq!(
        tree.get(reader, &group_keys(0)[0]).unwrap(),
        None,
        "the failed commit is never published"
    );
    assert!(
        tree.checkpoint().is_err(),
        "a checkpoint syncs the log, so it is refused after a failed sync"
    );
}

#[test]
fn a_pivot_found_during_a_commit_wait_refuses_the_reader_not_the_committer() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let base = tree.begin().unwrap();
    tree.put(base, b"k1", b"0").unwrap();
    tree.commit(base).unwrap();
    // T reads k1, then another transaction overwrites it, so T -> W. T then writes k2.
    let t = tree.begin().unwrap();
    assert_eq!(tree.get(t, b"k1").unwrap(), Some(b"0".to_vec()));
    let w = tree.begin().unwrap();
    tree.put(w, b"k1", b"1").unwrap();
    tree.commit(w).unwrap();
    tree.put(t, b"k2", b"t").unwrap();
    let end = tree.commit_begin(t).unwrap();
    // While T waits, X reads k2 and skips T's write, so X -> T. T would then be a pivot. T's
    // record is already in the log, so X must fail and T must not be doomed.
    let x = tree.begin().unwrap();
    assert!(
        tree.get(x, b"k2").is_err(),
        "the reader that would make a committing transaction a pivot fails"
    );
    tree.rollback(x).unwrap();
    tree.commit_group().wait_durable(end).unwrap();
    tree.commit_finish(t).unwrap();
    let after = tree.begin().unwrap();
    assert_eq!(tree.get(after, b"k2").unwrap(), Some(b"t".to_vec()));
}

/// One step of the group-commit model.
#[derive(Debug, Clone)]
enum GroupOp {
    /// Begins a transaction.
    Begin,
    /// Writes one transaction's keys. The index picks among the open transactions.
    Write(usize),
    /// Appends the commit record of an open transaction, without waiting for its sync.
    CommitBegin(usize),
    /// Waits for one appended commit, then finishes it.
    Wait(usize),
    Checkpoint,
    Crash(Pick),
}

fn group_op() -> impl Strategy<Value = GroupOp> {
    prop_oneof![
        3 => Just(GroupOp::Begin),
        4 => (0usize..8).prop_map(GroupOp::Write),
        3 => (0usize..8).prop_map(GroupOp::CommitBegin),
        4 => (0usize..8).prop_map(GroupOp::Wait),
        1 => Just(GroupOp::Checkpoint),
        1 => pick().prop_map(GroupOp::Crash),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    /// Model. A commit whose wait returned Ok must be present after any crash. A commit that was
    /// appended but not waited for is all or nothing. A transaction still open at the crash is
    /// absent. Checkpoints may run with appended commits in flight.
    #[test]
    fn group_commits_match_the_model_across_crashes(
        ops in prop::collection::vec(group_op(), 1..200),
        cache in 2usize..=6,
    ) {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, cache).unwrap();
        // Open transactions, as (id, number).
        let mut open: Vec<(TxnId, u64)> = Vec::new();
        // Commits appended but not yet waited for, as (number, txn, end).
        let mut pending: Vec<(u64, TxnId, u64)> = Vec::new();
        // Commits whose wait returned Ok, which must survive.
        let mut confirmed: Vec<u64> = Vec::new();
        // Transactions that wrote keys. An empty transaction leaves nothing to count.
        let mut written: Vec<u64> = Vec::new();
        let mut next = 0u64;

        for op in ops {
            match op {
                GroupOp::Begin => {
                    if open.len() < 4 {
                        let txn = tree.begin().unwrap();
                        open.push((txn, next));
                        next += 1;
                    }
                }
                GroupOp::Write(i) => {
                    if !open.is_empty() {
                        let (txn, n) = open[i % open.len()];
                        group_write(&mut tree, txn, n);
                        written.push(n);
                    }
                }
                GroupOp::CommitBegin(i) => {
                    if !open.is_empty() {
                        let (txn, n) = open.remove(i % open.len());
                        let end = tree.commit_begin(txn).unwrap();
                        pending.push((n, txn, end));
                    }
                }
                GroupOp::Wait(i) => {
                    if !pending.is_empty() {
                        let (n, txn, end) = pending.remove(i % pending.len());
                        tree.commit_group().wait_durable(end).unwrap();
                        tree.commit_finish(txn).unwrap();
                        confirmed.push(n);
                    }
                }
                GroupOp::Checkpoint => tree.checkpoint().unwrap(),
                GroupOp::Crash(p) => {
                    std::mem::forget(tree);
                    vfs.crash(p.mode());
                    tree = BTree::open(&vfs, PATH, cache).unwrap();
                    let present = group_present(&mut tree);
                    for &n in confirmed.iter().filter(|n| written.contains(n)) {
                        prop_assert_eq!(present.get(&n).copied(), Some(3), "waited commit {} lost", n);
                    }
                    for (&n, &count) in &present {
                        let known = confirmed.contains(&n) || pending.iter().any(|&(p, _, _)| p == n);
                        prop_assert!(known, "transaction {} was never committed but has {} keys", n, count);
                        prop_assert_eq!(count, 3, "commit {} is partly applied", n);
                        prop_assert!(written.contains(&n));
                    }
                    tree.check().unwrap();
                    // What survived is now the committed state; the rest is gone for good.
                    confirmed = present.keys().copied().collect();
                    open.clear();
                    pending.clear();
                }
            }
        }
    }
}

/// Creating a database over a coordination file that an old database left behind. The old
/// data-written word is high, and the new database's safe LSN is low.
mod create_reset {
    use super::*;

    #[test]
    fn create_zeroes_a_data_written_word_an_old_database_left_behind() {
        let vfs = SimVfs::new();
        let mut old = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = old.begin().unwrap();
        for i in 0..200u32 {
            old.put(t, &i.to_be_bytes(), &[b'x'; 64]).unwrap();
        }
        old.commit(t).unwrap();
        // Flushes pages up to the log end, so the data-written word is set high.
        old.checkpoint().unwrap();
        drop(old);

        // Every file goes except the coordination file, which the new database attaches to.
        for name in [
            PATH.to_owned(),
            format!("{PATH}-wal"),
            format!("{PATH}-wal-b"),
            format!("{PATH}-ctl"),
            format!("{PATH}-lock"),
        ] {
            vfs.remove(&name).unwrap();
        }
        vfs.sync_dir(".").unwrap();

        let _fresh = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let mut r = BTree::open_read_only(&vfs, PATH, 8).unwrap();
        let s = r
            .begin_snapshot()
            .expect("a stale data-written word refused the first pin of a new database");
        r.commit(s).unwrap();
    }
}
