//! Helpers for the key spaces that table rows and index entries live in: id prefixes, prefix ranges,
//! and collecting the entries of a range before any of them is changed.
//!
//! The cursor from [`BTree::range`] borrows the tree, so every helper here collects its entries
//! into a vector and drops the cursor before it returns. A caller can then write to the tree.

use std::ops::Bound;

use roomdb_common::{Result, Vfs};
use roomdb_storage::{BTree, TxnId};

/// The 4-byte key prefix of a table or index id.
pub(crate) fn id_prefix(id: u32) -> Vec<u8> {
    id.to_be_bytes().to_vec()
}

/// The smallest byte string greater than every string that starts with `prefix`. `None` when no
/// such string exists, which happens only when the prefix is all `0xFF` bytes.
pub(crate) fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.pop() {
        if last != 0xFF {
            out.push(last + 1);
            return Some(out);
        }
    }
    None
}

/// Every entry of `tree` between `lo` and `hi` that `txn` sees, in key order. The cursor is
/// collected before this returns.
pub(crate) fn entries_in_range<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    lo: Bound<&[u8]>,
    hi: Bound<&[u8]>,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    tree.range(txn, lo, hi)?.collect()
}

/// Every entry whose key starts with `prefix`, in key order, as `txn` sees them.
pub(crate) fn entries_with_prefix<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    prefix: &[u8],
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    match prefix_successor(prefix) {
        Some(end) => entries_in_range(
            tree,
            txn,
            Bound::Included(prefix),
            Bound::Excluded(end.as_slice()),
        ),
        None => entries_in_range(tree, txn, Bound::Included(prefix), Bound::Unbounded),
    }
}

#[cfg(test)]
#[path = "key_space_tests.rs"]
mod tests;
