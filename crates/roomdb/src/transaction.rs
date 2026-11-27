use crate::lock;
use roomdb_common::{Result, Vfs};
use roomdb_storage::BTree;
use roomdb_storage::TxnId;
use std::sync::{Arc, Mutex};

/// An open read-write transaction. Commit it to make its changes durable;
/// otherwise it is rolled back when dropped.
pub struct Transaction<V: Vfs> {
    pub(crate) tree: Arc<Mutex<BTree<V>>>,
    pub(crate) id: TxnId,
    pub(crate) finished: bool,
}

impl<V: Vfs> std::fmt::Debug for Transaction<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<V: Vfs> Transaction<V> {
    /// Returns the value for `key`, including changes made in this transaction. Takes no lock.
    /// The transaction's level decides which other committed version is visible: the snapshot
    /// taken when it began, or for read committed the newest committed value.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        lock(&self.tree).get(self.id, key)
    }

    /// Streams the value for `key`, as [`Transaction::get`] sees it, to `visit` one chunk at a time.
    /// Returns whether the key has a value. A large value arrives one page at a time, so it is never
    /// held whole. A corrupt value fails before `visit` is called. If `visit` returns an error, the
    /// stream stops and that error is returned. `visit` runs while the database is locked, so it
    /// must not call into the same database.
    pub fn get_chunks(&self, key: &[u8], visit: impl FnMut(&[u8]) -> Result<()>) -> Result<bool> {
        lock(&self.tree).get_chunks(self.id, key, visit)
    }

    /// Inserts or replaces `key`. Locks the key until the transaction ends.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        lock(&self.tree).put(self.id, key, value)
    }

    /// Removes `key`. Returns whether it was present. Locks the key until the transaction ends.
    pub fn delete(&self, key: &[u8]) -> Result<bool> {
        lock(&self.tree).delete(self.id, key)
    }

    /// Makes the transaction's changes durable. Returns once they are in the log on disk.
    pub fn commit(mut self) -> Result<()> {
        self.finished = true;
        lock(&self.tree).commit(self.id)
    }

    /// Discards the transaction's changes.
    pub fn rollback(mut self) -> Result<()> {
        self.finished = true;
        lock(&self.tree).rollback(self.id)
    }
}

impl<V: Vfs> Drop for Transaction<V> {
    fn drop(&mut self) {
        if !self.finished {
            // Nothing useful to do with an error in drop; recovery rolls back any leftovers.
            let _ = lock(&self.tree).rollback(self.id);
        }
    }
}
