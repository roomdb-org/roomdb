//! A seeded random workload on one [`BTree`], recorded into a [`History`]. Test-only.
//!
//! Transactions at random levels run interleaved: each step either begins a transaction, or
//! makes one read, one write, or commits one that has no operations left. Every write stores
//! `"<writer>:<n>"`, so the value names the transaction that wrote it. A refused operation
//! rolls its transaction back, and the history records it as aborted.

use roomdb_common::Rng;
use roomdb_sim::{SimVfs, SplitMix64};

use crate::TxnId;
use crate::btree::{BTree, Isolation};
use crate::history::History;

/// The shape of one run.
#[derive(Debug, Clone)]
pub(crate) struct Workload {
    pub(crate) seed: u64,
    /// Keys are `k0` to `k<keys - 1>`.
    pub(crate) keys: u64,
    /// How many transactions to start.
    pub(crate) transactions: usize,
    /// How many may be open at once.
    pub(crate) concurrent: usize,
    /// Each transaction picks one of these levels.
    pub(crate) levels: Vec<Isolation>,
}

/// A transaction that has started and not yet finished.
struct Open {
    record: usize,
    txn: TxnId,
    ops_left: u32,
    writes: u32,
}

impl Workload {
    /// Runs the workload to completion and returns its history.
    pub(crate) fn run(&self) -> History {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", 4096, 16).unwrap();
        let mut rng = SplitMix64::new(self.seed);
        let mut history = History::default();
        let mut open: Vec<Open> = Vec::new();
        let mut started = 0;
        while started < self.transactions || !open.is_empty() {
            let may_begin = started < self.transactions && open.len() < self.concurrent;
            if may_begin && (open.is_empty() || rng.next_u64().is_multiple_of(3)) {
                let level = self.levels[(rng.next_u64() % self.levels.len() as u64) as usize];
                let txn = tree.begin_with(level).unwrap();
                let record = history.begin(level);
                let ops_left = 1 + (rng.next_u64() % 4) as u32;
                open.push(Open {
                    record,
                    txn,
                    ops_left,
                    writes: 0,
                });
                started += 1;
                continue;
            }
            let i = (rng.next_u64() % open.len() as u64) as usize;
            let (record, txn) = (open[i].record, open[i].txn);
            if open[i].ops_left == 0 {
                match tree.commit(txn) {
                    Ok(()) => history.commit(record),
                    Err(_) => {
                        history.abort(record);
                        let _ = tree.rollback(txn);
                    }
                }
                open.swap_remove(i);
                continue;
            }
            open[i].ops_left -= 1;
            let key = format!("k{}", rng.next_u64() % self.keys).into_bytes();
            if rng.next_u64().is_multiple_of(2) {
                match tree.get(txn, &key) {
                    Ok(value) => {
                        let observed = value.map(|v| writer_of(&v));
                        history.read(record, &key, observed);
                    }
                    Err(_) => {
                        history.abort(record);
                        let _ = tree.rollback(txn);
                        open.swap_remove(i);
                    }
                }
            } else {
                let value = format!("{record}:{}", open[i].writes).into_bytes();
                open[i].writes += 1;
                match tree.put(txn, &key, &value) {
                    Ok(()) => history.write(record, &key),
                    Err(_) => {
                        history.abort(record);
                        let _ = tree.rollback(txn);
                        open.swap_remove(i);
                    }
                }
            }
        }
        history
    }
}

/// The transaction that wrote `value`.
fn writer_of(value: &[u8]) -> usize {
    let text = std::str::from_utf8(value).expect("values are written as text");
    let (writer, _) = text
        .split_once(':')
        .expect("values are written as writer:n");
    writer.parse().expect("the writer is a transaction index")
}

#[cfg(test)]
#[path = "workload_tests.rs"]
mod tests;
