use crate::Snapshot;
use crate::lock;
use roomdb_common::{Result, Vfs};
use roomdb_storage::BTree;
use std::sync::{Arc, Mutex};

/// A database opened read-only, beside a writer that may be running in another process.
///
/// It reads through snapshots only, so it has no write methods. It takes no write lease,
/// runs no recovery and writes nothing.
///
/// A snapshot is taken only at a safe point: when no read-write transaction is open in any
/// process. While one is open, [`ReadOnly::snapshot`] fails with [`Error::Conflict`], and the
/// caller retries once it ends. This keeps a snapshot from seeing a transaction that is still
/// running, which the writer cannot otherwise check in another process. Several snapshots may be
/// open at once. The writer holds checkpoints back for the oldest of them, and expires them all
/// after the database's age limit, and then reads on them fail with [`Error::SnapshotTooOld`].
pub struct ReadOnly<V: Vfs> {
    pub(crate) tree: Arc<Mutex<BTree<V>>>,
}

impl<V: Vfs> std::fmt::Debug for ReadOnly<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadOnly").finish_non_exhaustive()
    }
}

impl<V: Vfs> ReadOnly<V> {
    /// Starts a snapshot of the latest committed data. Fails with [`Error::Conflict`] while a
    /// write transaction is open in any process; retry after it ends.
    pub fn snapshot(&self) -> Result<Snapshot<V>> {
        let id = lock(&self.tree).begin_snapshot()?;
        Ok(Snapshot {
            tree: Arc::clone(&self.tree),
            id,
            finished: false,
        })
    }

    /// Returns the latest committed value for `key`, read in its own snapshot. Fails with
    /// [`Error::Conflict`] while a write transaction is open, as [`ReadOnly::snapshot`] does.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.snapshot()?.get(key)
    }

    /// Bytes held by undo pages, as the snapshot this handle reads sees them: the newest open
    /// snapshot's, or a snapshot taken for the purpose when none is open. Fails with
    /// [`Error::Conflict`] while a write transaction is open, as [`ReadOnly::snapshot`] does.
    pub fn undo_bytes(&self) -> Result<u64> {
        lock(&self.tree).undo_bytes()
    }
}
