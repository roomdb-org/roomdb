//! Storage tests, including the M2 gate: a crash suite that checks committed data
//! survives every crash and uncommitted data never does.

use std::collections::BTreeMap;

use proptest::prelude::*;
use roomdb_common::{Error, Rng};
use roomdb_sim::{CrashMode, SimVfs, SplitMix64};

use crate::BTree;

const PATH: &str = "db";
const PAGE: u32 = 4096;

fn model_entries(model: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<(Vec<u8>, Vec<u8>)> {
    model.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// How a crash treats unsynced writes. Mirrors [`CrashMode`] with a strategy-friendly shape.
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
    Begin,
    Commit,
    Rollback,
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    Get(Vec<u8>),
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

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => Just(Op::Begin),
        3 => Just(Op::Commit),
        1 => Just(Op::Rollback),
        10 => (key(), value()).prop_map(|(k, v)| Op::Put(k, v)),
        3 => key().prop_map(Op::Delete),
        2 => key().prop_map(Op::Get),
        1 => Just(Op::Checkpoint),
        2 => pick().prop_map(Op::Crash),
        1 => Just(Op::Reopen),
        1 => Just(Op::Check),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 300, ..ProptestConfig::default() })]

    /// Model: `committed` is what must survive any crash; `live` is what the tree
    /// shows now, which differs only while a transaction is open.
    #[test]
    fn committed_data_survives_every_crash_and_uncommitted_data_never_does(
        ops in prop::collection::vec(op(), 1..300),
        cache in 2usize..=8,
    ) {
        let vfs = SimVfs::new();
        let mut tree = Some(BTree::create(&vfs, PATH, PAGE, cache).unwrap());
        let mut committed: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut live = committed.clone();
        let mut active = false;

        for op in ops {
            match op {
                Op::Begin => {
                    let r = tree.as_mut().unwrap().begin();
                    if active {
                        prop_assert!(matches!(r, Err(Error::TransactionActive)));
                    } else {
                        r.unwrap();
                        active = true;
                    }
                }
                Op::Commit => {
                    let r = tree.as_mut().unwrap().commit();
                    if active {
                        r.unwrap();
                        committed = live.clone();
                        active = false;
                    } else {
                        prop_assert!(matches!(r, Err(Error::NoTransaction)));
                    }
                }
                Op::Rollback => {
                    let r = tree.as_mut().unwrap().rollback();
                    if active {
                        r.unwrap();
                        live = committed.clone();
                        active = false;
                    } else {
                        prop_assert!(matches!(r, Err(Error::NoTransaction)));
                    }
                }
                Op::Put(k, v) => {
                    let r = tree.as_mut().unwrap().put(&k, &v);
                    if active {
                        r.unwrap();
                        live.insert(k, v);
                    } else {
                        prop_assert!(matches!(r, Err(Error::NoTransaction)));
                    }
                }
                Op::Delete(k) => {
                    let present = live.contains_key(&k);
                    let r = tree.as_mut().unwrap().delete(&k);
                    if active {
                        prop_assert_eq!(r.unwrap(), present);
                        live.remove(&k);
                    } else if present {
                        prop_assert!(matches!(r, Err(Error::NoTransaction)));
                    } else {
                        prop_assert!(!r.unwrap());
                    }
                }
                Op::Get(k) => {
                    prop_assert_eq!(tree.as_mut().unwrap().get(&k).unwrap(), live.get(&k).cloned());
                }
                Op::Checkpoint => {
                    tree.as_mut().unwrap().checkpoint().unwrap();
                }
                Op::Crash(p) => {
                    tree.take();
                    vfs.crash(p.mode());
                    tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                    live = committed.clone();
                    active = false;
                    let t = tree.as_mut().unwrap();
                    t.check().unwrap();
                    prop_assert_eq!(t.entries().unwrap(), model_entries(&committed));
                }
                Op::Reopen => {
                    // A clean close with a transaction still open: its records are in the
                    // log, so recovery must undo them.
                    tree.take();
                    tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                    live = committed.clone();
                    active = false;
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

        let t = tree.as_mut().unwrap();
        t.check().unwrap();
        prop_assert_eq!(t.entries().unwrap(), model_entries(&live));
    }
}

#[test]
fn uncommitted_changes_written_by_a_checkpoint_are_undone_after_a_crash() {
    for seed in 0..20 {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 4).unwrap();
        tree.begin().unwrap();
        tree.put(b"kept", b"1").unwrap();
        tree.commit().unwrap();

        tree.begin().unwrap();
        tree.put(b"lost", b"2").unwrap();
        tree.delete(b"kept").unwrap();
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
            tree.begin().unwrap();
            for i in 0..80u32 {
                let k = (batch * 80 + i).to_be_bytes().to_vec();
                let v = vec![(i % 251) as u8; 200];
                tree.put(&k, &v).unwrap();
                expected.insert(k, v);
            }
            tree.commit().unwrap();
            if batch == 2 {
                tree.checkpoint().unwrap();
            }
        }
        // An unfinished transaction that touches many pages, then a crash.
        tree.begin().unwrap();
        for i in 0..80u32 {
            tree.put(&(i * 3).to_be_bytes(), &[0xEE; 100]).unwrap();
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
        tree.begin().unwrap();
        for &k in chunk {
            tree.put(&k.to_be_bytes(), &[k as u8; 40]).unwrap();
        }
        tree.commit().unwrap();
    }
    tree.check().unwrap();
    tree.checkpoint().unwrap();
    drop(tree);

    let mut tree = BTree::open(&vfs, PATH, 32).unwrap();
    tree.check().unwrap();
    assert_eq!(tree.entries().unwrap().len(), n as usize);
    assert_eq!(
        tree.get(&12_345u32.to_be_bytes()).unwrap(),
        Some(vec![12_345u32 as u8; 40])
    );

    let evens: Vec<u32> = order.iter().copied().filter(|k| k % 2 == 0).collect();
    let odds: Vec<u32> = order.iter().copied().filter(|k| k % 2 == 1).collect();
    for chunk in evens.chunks(1000).chain(odds.chunks(1000)) {
        tree.begin().unwrap();
        for &k in chunk {
            assert!(tree.delete(&k.to_be_bytes()).unwrap());
        }
        tree.commit().unwrap();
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
fn writes_need_a_transaction_and_transactions_do_not_nest() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    assert!(matches!(tree.put(b"k", b"v"), Err(Error::NoTransaction)));
    tree.begin().unwrap();
    assert!(matches!(tree.begin(), Err(Error::TransactionActive)));
    tree.put(b"k", b"v").unwrap();
    tree.commit().unwrap();
    assert_eq!(tree.get(b"k").unwrap(), Some(b"v".to_vec()));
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
    tree.begin().unwrap();
    assert!(matches!(
        tree.put(&[0u8; 513], b"v"),
        Err(Error::KeyTooLarge { len: 513, max: 512 })
    ));
    assert!(matches!(
        tree.put(b"k", &[0u8; 1025]),
        Err(Error::ValueTooLarge {
            len: 1025,
            max: 1024
        })
    ));
    tree.put(&[0u8; 512], &[0u8; 1024]).unwrap();
    tree.commit().unwrap();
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
    fn round_trips_through_the_real_file_system() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.room");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, 8192, 16).unwrap();
            tree.begin().unwrap();
            for i in 0..2000u32 {
                tree.put(&i.to_be_bytes(), &[i as u8; 64]).unwrap();
            }
            tree.commit().unwrap();
            tree.checkpoint().unwrap();
        }
        let mut tree = BTree::open(&vfs, p, 16).unwrap();
        tree.check().unwrap();
        assert_eq!(tree.entries().unwrap().len(), 2000);
        assert_eq!(tree.get(&7u32.to_be_bytes()).unwrap(), Some(vec![7u8; 64]));
    }

    #[test]
    fn committed_work_survives_reopen_without_a_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.room");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, PAGE, 8).unwrap();
            tree.begin().unwrap();
            tree.put(b"k", b"v").unwrap();
            tree.commit().unwrap();
        }
        let mut tree = BTree::open(&vfs, p, 8).unwrap();
        assert_eq!(tree.get(b"k").unwrap(), Some(b"v".to_vec()));
    }

    #[test]
    fn corrupted_page_is_reported_not_returned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.room");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, PAGE, 8).unwrap();
            tree.begin().unwrap();
            tree.put(b"k", b"v").unwrap();
            tree.commit().unwrap();
            tree.checkpoint().unwrap();
        }
        // Page 1 is the root leaf and starts at offset `PAGE`. Flip one bit in its body.
        // The checkpoint is recent, so recovery does not rewrite page 1 from the log.
        let mut bytes = std::fs::read(p).unwrap();
        bytes[PAGE as usize + 40] ^= 0x01;
        std::fs::write(p, bytes).unwrap();

        let mut tree = BTree::open(&vfs, p, 8).unwrap();
        assert!(matches!(tree.get(b"k"), Err(Error::Corrupt(_))));
    }
}
