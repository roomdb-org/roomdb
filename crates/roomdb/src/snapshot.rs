use crate::lock;
use roomdb_common::{Result, Vfs};
use roomdb_storage::BTree;
use roomdb_storage::TxnId;
use std::sync::{Arc, Mutex};

/// A read-only snapshot. It has no write methods, so writes cannot be attempted in it.
pub struct Snapshot<V: Vfs> {
    pub(crate) tree: Arc<Mutex<BTree<V>>>,
    pub(crate) id: TxnId,
    pub(crate) finished: bool,
}

impl<V: Vfs> std::fmt::Debug for Snapshot<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<V: Vfs> Snapshot<V> {
    /// Returns the value `key` had when the snapshot began.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        lock(&self.tree).get(self.id, key)
    }

    /// Streams the value `key` had when the snapshot began to `visit`, one chunk at a time. Returns
    /// whether the key had a value. The chunks are those of [`Snapshot::get`]'s value, in order. If
    /// `visit` returns an error, the stream stops and that error is returned. `visit` runs while the
    /// database is locked, so it must not call into the same database.
    pub fn get_chunks(&self, key: &[u8], visit: impl FnMut(&[u8]) -> Result<()>) -> Result<bool> {
        lock(&self.tree).get_chunks(self.id, key, visit)
    }

    /// Ends the snapshot. Dropping it has the same effect.
    pub fn end(mut self) -> Result<()> {
        self.finished = true;
        lock(&self.tree).commit(self.id)
    }
}

impl<V: Vfs> Drop for Snapshot<V> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = lock(&self.tree).commit(self.id);
        }
    }
}
