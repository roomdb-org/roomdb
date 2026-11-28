//! Loom model tests for the per-key write locks of `BTree`.
//!
//! The lock table is two private maps inside `BTree` (`locks` and `held`), taken and released by
//! `BTree::put`, `BTree::delete`, `commit` and `rollback`. It has no internal synchronization: it
//! is plain data behind `&mut self`. Thread safety therefore comes from whoever holds the tree.
//! v1 keeps a single mutex around the tree, so these tests model that design: every tree call is
//! made while holding one `loom::sync::Mutex<Shared>`, and loom explores the orders in which
//! three transactions' calls can interleave. The mutex is a test-only stand-in, not library code.
//!
//! The oracle is a map from each key to the transaction that holds it, kept beside the tree under
//! the same mutex. Each result from the tree is checked against it. A key is free or held by the
//! caller, so `put` and `delete` must succeed. A key held by another open transaction must give
//! `Error::Conflict` at once. Commit and rollback must free exactly the ending transaction's keys.
//!
//! Run with `RUSTFLAGS="--cfg loom" LOOM_MAX_PREEMPTIONS=3 cargo test -p roomdb-storage --release
//! --test lock_loom`. Without `--cfg loom` this file compiles to nothing.

#![cfg(loom)]

use std::collections::BTreeMap;

use loom::sync::{Arc, Mutex};
use loom::thread;
use roomdb_common::Error;
use roomdb_sim::SimVfs;
use roomdb_storage::{BTree, Isolation, TxnId};

const PATH: &str = "db";
const PAGE: u32 = 4096;
const CACHE: usize = 16;

/// One key operation in a scripted transaction.
#[derive(Clone, Copy)]
enum Step {
    Put(&'static [u8]),
    Delete(&'static [u8]),
}

use Step::{Delete, Put};

/// The tree under test, and the oracle: which open transaction holds each key.
struct Shared {
    tree: BTree<SimVfs>,
    owner: BTreeMap<Vec<u8>, TxnId>,
}

fn new_shared() -> Arc<Mutex<Shared>> {
    let vfs = SimVfs::new();
    let tree = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
    Arc::new(Mutex::new(Shared {
        tree,
        owner: BTreeMap::new(),
    }))
}

/// Runs one transaction: begin, the scripted steps, then commit or rollback. Each call to the
/// tree is made under the mutex, so a loom context switch can happen between any two of them.
fn transaction(shared: &Mutex<Shared>, script: &[Step], commit: bool) {
    let txn = {
        let mut s = shared.lock().unwrap();
        s.tree.begin_with(Isolation::ReadCommitted).unwrap()
    };
    for step in script {
        let mut s = shared.lock().unwrap();
        let (key, outcome) = match *step {
            Put(key) => (key, s.tree.put(txn, key, b"v")),
            Delete(key) => (key, s.tree.delete(txn, key).map(|_| ())),
        };
        match outcome {
            Ok(()) => {
                // The key was free or already ours. Taking it must not leave another owner.
                if let Some(&owner) = s.owner.get(key) {
                    assert_eq!(owner, txn, "key {key:?} granted while held by {owner}");
                }
                s.owner.insert(key.to_vec(), txn);
            }
            Err(Error::Conflict(_)) => {
                // Refused at once. The key must be held by some other open transaction.
                match s.owner.get(key) {
                    Some(&owner) => assert_ne!(owner, txn, "own key {key:?} refused"),
                    None => panic!("key {key:?} refused while free"),
                }
            }
            Err(other) => panic!("unexpected error on key {key:?}: {other:?}"),
        }
    }
    let mut s = shared.lock().unwrap();
    if commit {
        s.tree.commit(txn).unwrap();
    } else {
        s.tree.rollback(txn).unwrap();
    }
    // Release frees this transaction's keys and no others.
    s.owner.retain(|_, &mut owner| owner != txn);
}

/// After every transaction has ended, no key may still be locked, and a new transaction must be
/// able to take each key. A lost release would show up here as `Conflict`.
fn assert_no_lost_release(shared: &Mutex<Shared>, keys: &[&[u8]]) {
    let mut s = shared.lock().unwrap();
    assert!(
        s.owner.is_empty(),
        "keys still owned after all transactions ended"
    );
    let txn = s.tree.begin_with(Isolation::ReadCommitted).unwrap();
    for key in keys {
        s.tree.put(txn, key, b"final").unwrap();
    }
    s.tree.rollback(txn).unwrap();
}

fn spawn(
    shared: &Arc<Mutex<Shared>>,
    script: &'static [Step],
    commit: bool,
) -> thread::JoinHandle<()> {
    let shared = shared.clone();
    thread::spawn(move || transaction(&shared, script, commit))
}

/// Two transactions contend on keys `a` and `b`. The first commits and the second rolls back.
#[test]
fn two_transactions_contend_on_two_keys() {
    const KEY_A: &[u8] = b"a";
    const KEY_B: &[u8] = b"b";
    const FIRST: &[Step] = &[Put(KEY_A), Put(KEY_B)];
    const SECOND: &[Step] = &[Put(KEY_B), Delete(KEY_A)];
    loom::model(|| {
        let shared = new_shared();
        let t1 = spawn(&shared, FIRST, true);
        let t2 = spawn(&shared, SECOND, false);
        t1.join().unwrap();
        t2.join().unwrap();
        assert_no_lost_release(&shared, &[KEY_A, KEY_B]);
    });
}

/// Three transactions on two keys, with two commits and one rollback. Each conflict resolves
/// when its holder ends, and the third transaction can then take the key.
#[test]
fn three_transactions_mixed_ends() {
    const KEY_A: &[u8] = b"a";
    const KEY_B: &[u8] = b"b";
    const FIRST: &[Step] = &[Put(KEY_A), Put(KEY_B)];
    const SECOND: &[Step] = &[Put(KEY_B), Delete(KEY_A)];
    const THIRD: &[Step] = &[Delete(KEY_B), Put(KEY_A)];
    loom::model(|| {
        let shared = new_shared();
        let t1 = spawn(&shared, FIRST, true);
        let t2 = spawn(&shared, SECOND, false);
        let t3 = spawn(&shared, THIRD, true);
        t1.join().unwrap();
        t2.join().unwrap();
        t3.join().unwrap();
        assert_no_lost_release(&shared, &[KEY_A, KEY_B]);
    });
}
