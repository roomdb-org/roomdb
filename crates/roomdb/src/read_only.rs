use crate::Snapshot;
use crate::lock;
use crate::sql_error::SqlError;
use crate::sql_script;
use roomdb_common::{Result, Vfs};
use roomdb_sql::{Output, ResultSet};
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

    /// Streams the latest committed value for `key` to `visit`, one chunk at a time, read in its
    /// own snapshot. Returns whether the key has a value; an absent key passes no chunk. Fails
    /// with [`Error::Conflict`] while a write transaction is open, as [`ReadOnly::snapshot`] does.
    /// If `visit` returns an error, the stream stops and that error is returned. `visit` runs
    /// while the handle is locked, so it must not call into the same database: that call would
    /// wait on the lock it runs under and never return.
    pub fn get_chunks(&self, key: &[u8], visit: impl FnMut(&[u8]) -> Result<()>) -> Result<bool> {
        self.snapshot()?.get_chunks(key, visit)
    }

    /// Runs a script of SELECT statements in its own snapshot of the latest committed data, and
    /// returns one output per statement. Every statement of the script reads the same snapshot.
    ///
    /// # Errors
    ///
    /// A [`SqlError`]. A statement that writes is refused with [`crate::SqlErrorKind::ReadOnly`],
    /// and transaction control with [`crate::SqlErrorKind::TransactionControl`], before a snapshot
    /// is taken. While a write transaction is open in any process the snapshot cannot be taken, and
    /// the call fails with a conflict ([`SqlError::is_conflict`]); retry after it ends.
    pub fn execute(&self, sql: &str) -> std::result::Result<Vec<Output>, SqlError> {
        let statements = sql_script::parse(sql)?;
        sql_script::check_read_only(&statements)?;
        self.execute_parsed(&statements)
    }

    /// Runs exactly one SELECT in its own snapshot of the latest committed data, and returns its
    /// rows.
    ///
    /// # Errors
    ///
    /// [`crate::SqlErrorKind::NotAQuery`] for anything but one SELECT, and otherwise as
    /// [`ReadOnly::execute`].
    pub fn query(&self, sql: &str) -> std::result::Result<ResultSet, SqlError> {
        let statements = sql_script::parse(sql)?;
        sql_script::check_query(&statements)?;
        Ok(sql_script::into_rows(self.execute_parsed(&statements)?))
    }

    fn execute_parsed(
        &self,
        statements: &[roomdb_sql::ast::Statement],
    ) -> std::result::Result<Vec<Output>, SqlError> {
        let snapshot = self.snapshot().map_err(SqlError::storage)?;
        let outputs = snapshot.run_read_only(statements)?;
        snapshot.end().map_err(SqlError::storage)?;
        Ok(outputs)
    }

    /// Bytes held by undo pages, as the snapshot this handle reads sees them: the newest open
    /// snapshot's, or a snapshot taken for the purpose when none is open. Fails with
    /// [`Error::Conflict`] while a write transaction is open, as [`ReadOnly::snapshot`] does.
    pub fn undo_bytes(&self) -> Result<u64> {
        lock(&self.tree).undo_bytes()
    }
}
