//! Serializable snapshot isolation: read-write dependencies between in-process transactions.
//!
//! Every transaction reads a snapshot taken when it began, and takes no read locks. Two kinds
//! of dependency are recorded between concurrent transactions, both as edges `from -> to`
//! meaning "`from` must serialize before `to`":
//!
//! - `from` read a version of a key that `to` then overwrote, or skipped a version `to` wrote
//!   after `from` began. The read happened before the write, so `from` precedes `to`.
//! - `to` wrote a key that `from` had read. Same order, found from the write side.
//!
//! A transaction with an incoming and an outgoing edge is a pivot. Every non-serializable
//! history under snapshot isolation has a pivot (Fekete et al.), so refusing to let a pivot
//! commit keeps histories serializable. The rule here is more conservative than the theory:
//! any pivot is refused, which can abort transactions that would have been safe.
//!
//! A serializable transaction can also scan a key range, recorded with [`Ssi::read_range`] before
//! the scan's first read. A write to a key inside a concurrent transaction's range creates the
//! same edge as a point read, so a key inserted into a range another transaction already scanned
//! (a phantom) is a dependency too. Snapshot and read-committed scans record no range.
//!
//! Only transactions in this process are tracked. Readers in other processes have no entries,
//! and their reads cannot create edges; that is a known gap for read-only transactions.
//!
//! Only serializable transactions record reads and writes (see `Isolation` in `btree`). Snapshot
//! and read-committed transactions are still registered with [`Ssi::begin`], so they count as
//! active and their commits are pruned like any other, and they can be the target of an edge
//! when a serializable transaction skips a version they wrote. They never gain an outgoing edge,
//! because edges start only at a serializable reader. So they are never pivots, and a pivot check
//! never dooms or refuses them. An edge into one of them can make the serializable reader a pivot,
//! which refuses that reader. That is the conservative outcome described above, not a failure of
//! the non-serializable transaction.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use crate::range_read::RangeRead;
use crate::span::Span;
use crate::wal::TxnId;

/// Whether two transactions were both running at some point, so one may have seen the other's
/// effects or been overtaken by them.
fn overlaps(a: Span, b: Span) -> bool {
    a.commit.is_none_or(|c| c > b.begin) && b.commit.is_none_or(|c| c > a.begin)
}

/// Why a transaction may no longer commit. The reason decides the error its owner sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doom {
    /// A key it wrote changed after it began (first committer wins). Snapshot and serializable
    /// transactions can be doomed this way.
    FirstCommitter,
    /// It became, or was found to be part of, a pivot: a dependency cycle through it.
    Pivot,
}

/// Read-write dependencies between the in-process transactions that are still relevant.
#[derive(Debug, Default)]
pub(crate) struct Ssi {
    tracked: BTreeMap<TxnId, Span>,
    /// Tracked transactions that read each key since they began.
    readers: BTreeMap<Vec<u8>, BTreeSet<TxnId>>,
    /// Key intervals each tracked transaction scanned since it began. One entry per scan;
    /// identical scans are stored once.
    ranges: BTreeMap<TxnId, BTreeSet<RangeRead>>,
    /// `out[t]`: transactions that must serialize after `t`.
    out: BTreeMap<TxnId, BTreeSet<TxnId>>,
    /// `inn[t]`: transactions that must serialize before `t`.
    inn: BTreeMap<TxnId, BTreeSet<TxnId>>,
    /// Transactions that may no longer commit, with the first reason each was doomed for.
    doomed: BTreeMap<TxnId, Doom>,
    /// Transactions whose `Commit` record is appended and whose commit is not yet published. They
    /// stay open here, so a reader that begins meanwhile is concurrent with them. They cannot be
    /// doomed either, since the record is already in the log. See [`Ssi::mark_committing`].
    committing: BTreeSet<TxnId>,
}

impl Ssi {
    /// Starts tracking a transaction. Its id is its begin position.
    pub(crate) fn begin(&mut self, txn: TxnId) {
        self.tracked.insert(
            txn,
            Span {
                begin: txn,
                commit: None,
            },
        );
    }

    /// Records that `txn` read `key`. Untracked transactions are ignored.
    pub(crate) fn read(&mut self, txn: TxnId, key: &[u8]) {
        if self.tracked.contains_key(&txn) {
            self.readers.entry(key.to_vec()).or_default().insert(txn);
        }
    }

    /// Records that `txn` scanned the keys between `lo` and `hi`. Untracked transactions are
    /// ignored. A caller records the scan before it reads, so a write that lands in the range
    /// after this call creates an edge. Only serializable scans call this.
    pub(crate) fn read_range(&mut self, txn: TxnId, lo: Bound<&[u8]>, hi: Bound<&[u8]>) {
        if self.tracked.contains_key(&txn) {
            self.ranges
                .entry(txn)
                .or_default()
                .insert(RangeRead::new(lo, hi));
        }
    }

    /// Records that `txn` read versions written by `writers` that it cannot see. Returns
    /// the pivots that creates, for [`Ssi::resolve`].
    pub(crate) fn overwritten(&mut self, txn: TxnId, writers: &[TxnId]) -> Vec<TxnId> {
        let mut pivots = Vec::new();
        for &writer in writers {
            if writer != txn {
                pivots.extend(self.edge(txn, writer));
            }
        }
        pivots
    }

    /// Records that `txn` wrote `key`: every concurrent transaction that read it, or scanned a
    /// range containing it, must serialize before `txn`. Returns the pivots that creates, for
    /// [`Ssi::resolve`].
    pub(crate) fn wrote(&mut self, txn: TxnId, key: &[u8]) -> Vec<TxnId> {
        let mut pivots = Vec::new();
        let Some(&me) = self.tracked.get(&txn) else {
            return pivots;
        };
        // A transaction that both read the key and scanned a range over it gets one edge.
        let mut readers: BTreeSet<TxnId> = self.readers.get(key).cloned().unwrap_or_default();
        for (&reader, scans) in &self.ranges {
            if scans.iter().any(|range| range.contains(key)) {
                readers.insert(reader);
            }
        }
        for reader in readers {
            if reader == txn {
                continue;
            }
            let concurrent = self
                .tracked
                .get(&reader)
                .is_some_and(|&span| overlaps(span, me));
            if concurrent {
                pivots.extend(self.edge(reader, txn));
            }
        }
        pivots
    }

    /// Adds `from -> to`, and returns each end that is now a pivot.
    fn edge(&mut self, from: TxnId, to: TxnId) -> Vec<TxnId> {
        if from == to || !self.tracked.contains_key(&from) || !self.tracked.contains_key(&to) {
            return Vec::new();
        }
        self.out.entry(from).or_default().insert(to);
        self.inn.entry(to).or_default().insert(from);
        [from, to]
            .into_iter()
            .filter(|&t| self.is_pivot(t))
            .collect()
    }

    /// Decides what the pivots found by the current operation cost. A running pivot is doomed,
    /// so the cycle breaks and the current transaction keeps going. A committed pivot cannot
    /// be doomed, so the current transaction must fail. Returns whether it must.
    pub(crate) fn resolve(&mut self, current: TxnId, pivots: &[TxnId]) -> bool {
        // Pivots are endpoints of the edge just added, so refusing the current transaction
        // removes that edge and breaks every cycle through it. Nothing else need fail.
        let must_fail = pivots.iter().any(|&p| {
            p == current
                || self.committing.contains(&p)
                || self.tracked.get(&p).is_some_and(|s| s.commit.is_some())
        });
        if must_fail {
            return true;
        }
        for &pivot in pivots {
            self.doom(pivot, Doom::Pivot);
        }
        false
    }

    /// Whether `txn` has both an incoming and an outgoing dependency.
    pub(crate) fn is_pivot(&self, txn: TxnId) -> bool {
        self.out.get(&txn).is_some_and(|s| !s.is_empty())
            && self.inn.get(&txn).is_some_and(|s| !s.is_empty())
    }

    /// Marks `txn` as unable to commit. The first reason it is doomed for is kept.
    pub(crate) fn doom(&mut self, txn: TxnId, reason: Doom) {
        self.doomed.entry(txn).or_insert(reason);
    }

    /// Why `txn` was doomed, if it was. A doomed transaction must roll back.
    pub(crate) fn doom_reason(&self, txn: TxnId) -> Option<Doom> {
        self.doomed.get(&txn).copied()
    }

    /// Records that `txn`'s commit is now published, at log position `lsn`, then forgets the
    /// transactions no longer concurrent with any running one. `lsn` must be at or past every
    /// reader that began before the publication, so those readers still count as concurrent.
    pub(crate) fn committed(&mut self, txn: TxnId, lsn: u64) {
        self.committing.remove(&txn);
        if let Some(span) = self.tracked.get_mut(&txn) {
            span.commit = Some(lsn);
        }
        // A committed transaction is forgotten only when no other tracked transaction overlaps
        // it. Active transactions count, and so do committed ones that are still tracked: one of
        // them may later gain a dependency that makes a forgotten transaction a pivot.
        let spans: Vec<(TxnId, Span)> = self.tracked.iter().map(|(&t, &s)| (t, s)).collect();
        let done: Vec<TxnId> = spans
            .iter()
            .filter(|(t, s)| {
                s.commit.is_some() && spans.iter().all(|(u, v)| u == t || !overlaps(*s, *v))
            })
            .map(|(t, _)| *t)
            .collect();
        for t in done {
            self.forget(t);
        }
    }

    /// Marks `txn` as committing: its `Commit` record is in the log but its commit is not yet
    /// published. A pivot that involves it then refuses the current transaction, as for a
    /// committed one, and the committing transaction is not doomed.
    pub(crate) fn mark_committing(&mut self, txn: TxnId) {
        self.committing.insert(txn);
    }

    /// Stops tracking `txn` and drops every dependency that involves it. Used when it
    /// rolls back, and when it is pruned after committing.
    pub(crate) fn forget(&mut self, txn: TxnId) {
        self.committing.remove(&txn);
        self.tracked.remove(&txn);
        self.doomed.remove(&txn);
        self.ranges.remove(&txn);
        for set in self.readers.values_mut() {
            set.remove(&txn);
        }
        self.readers.retain(|_, set| !set.is_empty());
        for set in self.out.values_mut() {
            set.remove(&txn);
        }
        for set in self.inn.values_mut() {
            set.remove(&txn);
        }
        self.out.remove(&txn);
        self.inn.remove(&txn);
        self.out.retain(|_, s| !s.is_empty());
        self.inn.retain(|_, s| !s.is_empty());
    }

    /// Transactions that have not committed, oldest first.
    pub(crate) fn active(&self) -> Vec<TxnId> {
        let mut active: Vec<(u64, TxnId)> = self
            .tracked
            .iter()
            .filter(|(_, s)| s.commit.is_none())
            .map(|(&t, s)| (s.begin, t))
            .collect();
        active.sort();
        active.into_iter().map(|(_, t)| t).collect()
    }

    /// Oldest transaction that has not committed.
    pub(crate) fn oldest_active(&self) -> Option<TxnId> {
        self.active().first().copied()
    }

    /// Number of transactions still tracked. Tests check that pruning keeps it small.
    #[cfg(test)]
    pub(crate) fn tracked_len(&self) -> usize {
        self.tracked.len()
    }

    /// Number of transactions that still hold a recorded range scan. Tests check that
    /// pruning drops them with the transaction.
    #[cfg(test)]
    pub(crate) fn ranges_len(&self) -> usize {
        self.ranges.len()
    }
}

#[cfg(test)]
#[path = "ssi_tests.rs"]
mod tests;
