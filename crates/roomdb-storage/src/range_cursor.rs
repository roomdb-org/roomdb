//! The cursor of an ordered key-range scan, returned by [`BTree::range`].

use std::fmt;
use std::ops::Bound;

use roomdb_common::{Result, Vfs};

use crate::btree::BTree;
use crate::wal::TxnId;

/// An ordered scan over the keys in a range, as one transaction sees them. It yields
/// `(key, value)` pairs in ascending key order. A key with no visible value is skipped.
///
/// The cursor borrows the tree shared until it is dropped. A write, commit, rollback or `begin`
/// needs `&mut` and so cannot run while the cursor is open, which keeps the scan from mixing two
/// states of the tree. Other cursors and point reads may run beside it. Each step searches again
/// from the last key it yielded, then reads the value with [`BTree::get`], so the visibility rules,
/// the snapshot pin and the overflow handling are the same as for point reads.
///
/// After an error the cursor yields nothing more.
pub struct RangeCursor<'a, V: Vfs> {
    tree: &'a BTree<V>,
    txn: TxnId,
    /// Where the next search starts: the lower bound at first, then just above the last key found.
    from: Bound<Vec<u8>>,
    hi: Bound<Vec<u8>>,
    /// Set once the scan has reached its upper bound or failed.
    done: bool,
}

impl<V: Vfs> fmt::Debug for RangeCursor<'_, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RangeCursor")
            .field("txn", &self.txn)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl<'a, V: Vfs> RangeCursor<'a, V> {
    pub(crate) fn new(
        tree: &'a BTree<V>,
        txn: TxnId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    ) -> Self {
        Self {
            tree,
            txn,
            from: lo,
            hi,
            done: false,
        }
    }

    /// Finds the next key the transaction sees, or `None` once the scan passes its upper bound.
    /// Keys that are tombstoned or have no visible value are passed over.
    fn advance(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        loop {
            let from = self.from.as_ref().map(Vec::as_slice);
            let Some(key) = self.tree.seek_key(self.txn, from)? else {
                return Ok(None);
            };
            if past_upper(&key, self.hi.as_ref().map(Vec::as_slice)) {
                return Ok(None);
            }
            self.from = Bound::Excluded(key.clone());
            if let Some(value) = self.tree.get(self.txn, &key)? {
                return Ok(Some((key, value)));
            }
        }
    }
}

impl<V: Vfs> Iterator for RangeCursor<'_, V> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.advance() {
            Ok(Some(entry)) => Some(Ok(entry)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// Whether `key` lies below the lower bound `lo`, so a scan from `lo` passes over it.
pub(crate) fn below_lower(key: &[u8], lo: Bound<&[u8]>) -> bool {
    match lo {
        Bound::Unbounded => false,
        Bound::Included(b) => key < b,
        Bound::Excluded(b) => key <= b,
    }
}

/// Whether `key` lies past the upper bound `hi`, so the scan ends at it.
pub(crate) fn past_upper(key: &[u8], hi: Bound<&[u8]>) -> bool {
    match hi {
        Bound::Unbounded => false,
        Bound::Included(b) => key > b,
        Bound::Excluded(b) => key >= b,
    }
}
