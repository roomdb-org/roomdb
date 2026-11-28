//! A set of key deletes and puts for one row operation, checked as a whole before any of it is
//! applied.
//!
//! Checks run first: every key must pass [`check_user_key`], and every key and value must fit the
//! tree's limits. Only then are the deletes applied, then the puts. A conflict with another open
//! transaction can still stop the apply part way, so the caller must roll back after an error.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::catalog_key::check_user_key;
use crate::row_error::{RowError, RowResult};

/// The deletes and puts of one row operation.
#[derive(Debug, Default)]
pub(crate) struct RowWrites {
    deletes: Vec<Vec<u8>>,
    puts: Vec<(Vec<u8>, Vec<u8>)>,
}

impl RowWrites {
    /// An empty set.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Adds a delete of `key`.
    pub(crate) fn delete(&mut self, key: Vec<u8>) {
        self.deletes.push(key);
    }

    /// Adds a put of `key` with `value`.
    pub(crate) fn put(&mut self, key: Vec<u8>, value: Vec<u8>) {
        self.puts.push((key, value));
    }

    /// Checks every key and value, then applies the deletes and then the puts in `txn`.
    ///
    /// # Errors
    ///
    /// - [`RowError::ReservedKey`] when a key starts with the catalog byte.
    /// - [`RowError::KeyTooLarge`] or [`RowError::ValueTooLarge`] when the tree would refuse one.
    /// - Storage errors from the tree, including a write conflict. These can happen part way
    ///   through the apply, after some writes.
    pub(crate) fn apply<V: Vfs>(self, tree: &mut BTree<V>, txn: TxnId) -> RowResult<()> {
        self.check(tree)?;
        for key in &self.deletes {
            tree.delete(txn, key)?;
        }
        for (key, value) in &self.puts {
            tree.put(txn, key, value)?;
        }
        Ok(())
    }

    fn check<V: Vfs>(&self, tree: &BTree<V>) -> RowResult<()> {
        let max_key = tree.max_key_len();
        let max_value = tree.max_value_len();
        let keys = self
            .deletes
            .iter()
            .chain(self.puts.iter().map(|(key, _)| key));
        for key in keys {
            check_user_key(key)?;
            if key.len() > max_key {
                return Err(RowError::KeyTooLarge {
                    len: key.len(),
                    max: max_key,
                });
            }
        }
        for (_, value) in &self.puts {
            if value.len() > max_value {
                return Err(RowError::ValueTooLarge {
                    len: value.len(),
                    max: max_value,
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "row_writes_tests.rs"]
mod tests;
