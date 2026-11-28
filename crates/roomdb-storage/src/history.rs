//! The isolation checker: records a history of concurrent transactions and decides whether it
//! breaks what each isolation level promises. Test-only.
//!
//! Every write stores a value naming its writer, so the checker knows which transaction each
//! read returned a value from. From that it checks two things:
//!
//! - Views. Each read must return the newest value committed before the read's view. A
//!   snapshot or serializable read is viewed at the step the transaction began, and a
//!   read-committed read at its own step. This rules out dirty reads and stale snapshots.
//! - Cycles. Dependencies between committed transactions (write-write, write-read and
//!   read-write) form a serialization graph. Each level forbids a different set of cycles:
//!   - serializable: no cycle at all, among serializable transactions;
//!   - snapshot: no cycle of write-write and write-read edges, and no cycle with exactly one
//!     read-write edge. Write skew, a cycle with two read-write edges, is allowed;
//!   - read committed: no cycle of write-write and write-read edges.
//!
//! A level is checked on the transactions at that level only. Edges that pass through
//! another level are not claimed by either.

use std::collections::{BTreeMap, BTreeSet};

use crate::btree::Isolation;
use crate::dep_graph::{DepGraph, Kind};
use crate::txn_record::{Event, Outcome, TxnRecord};

/// What the checker found wrong with a history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Anomaly {
    /// A read returned a value other than the newest one committed before its view.
    ViewMismatch {
        reader: usize,
        key: Vec<u8>,
        expected: Option<usize>,
        observed: Option<usize>,
    },
    /// Committed transactions at `level` form a cycle that the level forbids.
    Cycle { level: Isolation, txns: Vec<usize> },
    /// A read-write edge closes a cycle with only write-write and write-read edges at `level`.
    SingleAntiDependency {
        level: Isolation,
        from: usize,
        to: usize,
    },
}

/// The transactions of one run, in the order they began, and the step counter they share.
#[derive(Debug, Default)]
pub(crate) struct History {
    txns: Vec<TxnRecord>,
    step: u64,
}

impl History {
    fn tick(&mut self) -> u64 {
        self.step += 1;
        self.step
    }

    /// Starts a transaction at `level` and returns its index.
    pub(crate) fn begin(&mut self, level: Isolation) -> usize {
        let step = self.tick();
        self.txns.push(TxnRecord::new(level, step));
        self.txns.len() - 1
    }

    /// Records that `txn` read `key` and saw the value written by `observed`.
    pub(crate) fn read(&mut self, txn: usize, key: &[u8], observed: Option<usize>) {
        let step = self.tick();
        self.txns[txn].events.push(Event::Read {
            step,
            key: key.to_vec(),
            observed,
        });
    }

    /// Records that `txn` wrote `key`.
    pub(crate) fn write(&mut self, txn: usize, key: &[u8]) {
        let step = self.tick();
        self.txns[txn].events.push(Event::Write {
            step,
            key: key.to_vec(),
        });
    }

    pub(crate) fn commit(&mut self, txn: usize) {
        let step = self.tick();
        self.txns[txn].outcome = Outcome::Committed { step };
    }

    pub(crate) fn abort(&mut self, txn: usize) {
        self.txns[txn].outcome = Outcome::Aborted;
    }

    /// Committed writers of `key`, in commit order.
    fn version_order(&self, key: &[u8]) -> Vec<usize> {
        let mut writers: Vec<(u64, usize)> = self
            .txns
            .iter()
            .enumerate()
            .filter_map(|(i, t)| match t.committed_step() {
                Some(step) if t.wrote(key) => Some((step, i)),
                _ => None,
            })
            .collect();
        writers.sort();
        writers.into_iter().map(|(_, i)| i).collect()
    }

    /// The writer whose value a read at `view` must return: the last one committed before
    /// `view`, other than the reader.
    fn expected_writer(&self, key: &[u8], view: u64, reader: usize) -> Option<usize> {
        self.version_order(key)
            .into_iter()
            .rev()
            .find(|&w| w != reader && self.txns[w].committed_step().is_some_and(|c| c < view))
    }

    /// Every read must return the value its view shows. Reads of the transaction's own writes
    /// are not checked, since they show its own value.
    fn check_views(&self) -> Result<(), Anomaly> {
        for (reader, t) in self.txns.iter().enumerate() {
            for event in &t.events {
                let Event::Read {
                    step,
                    key,
                    observed,
                } = event
                else {
                    continue;
                };
                if *observed == Some(reader) {
                    continue;
                }
                let view = match t.level {
                    Isolation::ReadCommitted => *step,
                    Isolation::Snapshot | Isolation::Serializable => t.begin_step,
                };
                let expected = self.expected_writer(key, view, reader);
                if expected != *observed {
                    return Err(Anomaly::ViewMismatch {
                        reader,
                        key: key.clone(),
                        expected,
                        observed: *observed,
                    });
                }
            }
        }
        Ok(())
    }

    /// The serialization graph over committed transactions.
    fn graph(&self) -> DepGraph {
        let mut graph = DepGraph::default();
        let keys: BTreeSet<Vec<u8>> = self
            .txns
            .iter()
            .filter(|t| t.committed_step().is_some())
            .flat_map(|t| t.events.iter())
            .filter_map(|e| match e {
                Event::Write { key, .. } => Some(key.clone()),
                Event::Read { .. } => None,
            })
            .collect();
        let mut orders: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
        for key in &keys {
            let order = self.version_order(key);
            for pair in order.windows(2) {
                graph.add(pair[0], pair[1], Kind::Ww);
            }
            orders.insert(key.clone(), order);
        }
        for (reader, t) in self.txns.iter().enumerate() {
            if t.committed_step().is_none() {
                continue;
            }
            for event in &t.events {
                let Event::Read { key, observed, .. } = event else {
                    continue;
                };
                if *observed == Some(reader) {
                    continue;
                }
                let Some(order) = orders.get(key) else {
                    continue;
                };
                if let Some(w) = observed {
                    graph.add(*w, reader, Kind::Wr);
                }
                let next = match observed {
                    None => order.first(),
                    Some(w) => order
                        .iter()
                        .position(|x| x == w)
                        .and_then(|at| order.get(at + 1)),
                };
                if let Some(&next) = next {
                    graph.add(reader, next, Kind::Rw);
                }
            }
        }
        graph
    }

    /// Checks the whole history. Returns the first anomaly found, if any.
    pub(crate) fn check(&self) -> Result<(), Anomaly> {
        self.check_views()?;
        let graph = self.graph();
        for level in [
            Isolation::Serializable,
            Isolation::Snapshot,
            Isolation::ReadCommitted,
        ] {
            let nodes: BTreeSet<usize> = self
                .txns
                .iter()
                .enumerate()
                .filter(|(_, t)| t.level == level && t.committed_step().is_some())
                .map(|(i, _)| i)
                .collect();
            let sub = graph.restricted(&nodes);
            match level {
                Isolation::Serializable => {
                    let all = [Kind::Ww, Kind::Wr, Kind::Rw];
                    if let Some(txns) = sub.cycle(&all) {
                        return Err(Anomaly::Cycle { level, txns });
                    }
                }
                Isolation::Snapshot => {
                    if let Some(txns) = sub.cycle(&[Kind::Ww, Kind::Wr]) {
                        return Err(Anomaly::Cycle { level, txns });
                    }
                    if let Some((from, to)) = sub.single_rw_cycle() {
                        return Err(Anomaly::SingleAntiDependency { level, from, to });
                    }
                }
                Isolation::ReadCommitted => {
                    if let Some(txns) = sub.cycle(&[Kind::Ww, Kind::Wr]) {
                        return Err(Anomaly::Cycle { level, txns });
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
