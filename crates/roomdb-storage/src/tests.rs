//! M1 gate tests: the B+tree against a `BTreeMap` model, through syncs, crashes and reopens.
//!
//! Crashes here use `CrashMode::DropUnsynced`. Without a WAL, a crash that keeps
//! only some unsynced writes can leave the tree torn. That is what the WAL fixes
//! in M2, so partial-persistence crashes are not part of this gate.

use std::collections::BTreeMap;

use proptest::prelude::*;
use roomdb_common::Error;
use roomdb_common::Rng;
use roomdb_sim::{CrashMode, SimVfs, SplitMix64};

use crate::BTree;

const PATH: &str = "db";
const PAGE: u32 = 4096;

#[derive(Debug, Clone)]
enum Op {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    Get(Vec<u8>),
    Sync,
    Crash,
    Reopen,
    Check,
}

fn key() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        9 => prop::collection::vec(prop::sample::select(vec![b'a', b'b', b'c', 0u8, 0xFFu8]), 0..=12),
        1 => prop::collection::vec(any::<u8>(), 0..=512),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        10 => (key(), prop::collection::vec(any::<u8>(), 0..=1024)).prop_map(|(k, v)| Op::Put(k, v)),
        3 => key().prop_map(Op::Delete),
        2 => key().prop_map(Op::Get),
        2 => Just(Op::Sync),
        1 => Just(Op::Crash),
        1 => Just(Op::Reopen),
        1 => Just(Op::Check),
    ]
}

fn model_entries(model: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<(Vec<u8>, Vec<u8>)> {
    model.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    #[test]
    fn tree_matches_model_across_syncs_crashes_and_reopens(
        ops in prop::collection::vec(op(), 1..250),
        cache in 2usize..=8,
    ) {
        let vfs = SimVfs::new();
        let mut tree = Some(BTree::create(&vfs, PATH, PAGE, cache).unwrap());
        let mut live: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut committed = live.clone();

        for op in ops {
            match op {
                Op::Put(k, v) => {
                    tree.as_mut().unwrap().put(&k, &v).unwrap();
                    live.insert(k, v);
                }
                Op::Delete(k) => {
                    let found = tree.as_mut().unwrap().delete(&k).unwrap();
                    prop_assert_eq!(found, live.remove(&k).is_some());
                }
                Op::Get(k) => {
                    prop_assert_eq!(tree.as_mut().unwrap().get(&k).unwrap(), live.get(&k).cloned());
                }
                Op::Sync => {
                    tree.as_mut().unwrap().sync().unwrap();
                    committed = live.clone();
                }
                Op::Crash => {
                    tree.take();
                    vfs.crash(CrashMode::DropUnsynced);
                    live = committed.clone();
                    tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
                }
                Op::Reopen => {
                    tree.as_mut().unwrap().sync().unwrap();
                    committed = live.clone();
                    tree.take();
                    tree = Some(BTree::open(&vfs, PATH, cache).unwrap());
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

    for &k in &order {
        tree.put(&k.to_be_bytes(), &[k as u8; 40]).unwrap();
    }
    tree.check().unwrap();
    tree.sync().unwrap();
    drop(tree);

    let mut tree = BTree::open(&vfs, PATH, 32).unwrap();
    tree.check().unwrap();
    assert_eq!(tree.entries().unwrap().len(), n as usize);
    assert_eq!(
        tree.get(&12_345u32.to_be_bytes()).unwrap(),
        Some(vec![12_345u32 as u8; 40])
    );

    for &k in order.iter().filter(|k| *k % 2 == 0) {
        assert!(tree.delete(&k.to_be_bytes()).unwrap());
    }
    tree.check().unwrap();
    for &k in order.iter().filter(|k| *k % 2 == 1) {
        assert!(tree.delete(&k.to_be_bytes()).unwrap());
    }
    tree.check().unwrap();
    assert!(tree.entries().unwrap().is_empty());

    tree.sync().unwrap();
    drop(tree);
    vfs.crash(CrashMode::DropUnsynced);
    let mut tree = BTree::open(&vfs, PATH, 32).unwrap();
    tree.check().unwrap();
    assert!(tree.entries().unwrap().is_empty());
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
    tree.check().unwrap();
}

#[test]
fn creating_over_an_existing_file_fails() {
    let vfs = SimVfs::new();
    BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    assert!(BTree::create(&vfs, PATH, PAGE, 8).is_err());
}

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
            for i in 0..2000u32 {
                tree.put(&i.to_be_bytes(), &[i as u8; 64]).unwrap();
            }
            tree.sync().unwrap();
        }
        let mut tree = BTree::open(&vfs, p, 16).unwrap();
        tree.check().unwrap();
        assert_eq!(tree.entries().unwrap().len(), 2000);
        assert_eq!(tree.get(&7u32.to_be_bytes()).unwrap(), Some(vec![7u8; 64]));
    }

    #[test]
    fn corrupted_page_is_reported_not_returned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.room");
        let p = path.to_str().unwrap();
        let vfs = OsVfs;
        {
            let mut tree = BTree::create(&vfs, p, PAGE, 8).unwrap();
            tree.put(b"k", b"v").unwrap();
            tree.sync().unwrap();
        }
        // Page 1 is the root leaf and starts at offset `PAGE`. Flip one bit in its body.
        let mut bytes = std::fs::read(p).unwrap();
        bytes[PAGE as usize + 40] ^= 0x01;
        std::fs::write(p, bytes).unwrap();

        let mut tree = BTree::open(&vfs, p, 8).unwrap();
        assert!(matches!(tree.get(b"k"), Err(Error::Corrupt(_))));
    }
}
