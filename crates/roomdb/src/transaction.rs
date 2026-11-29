use crate::sql_error::SqlError;
use crate::sql_script;
use crate::user_key::{check_user_key_len, max_user_key_len, stored_key};
use crate::{Output, ResultSet};
use crate::{commit_txn, lock};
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
        lock(&self.tree).get(self.id, &stored_key(key))
    }

    /// Streams the value for `key`, as [`Transaction::get`] sees it, to `visit` one chunk at a time.
    /// Returns whether the key has a value. A large value arrives one page at a time, so it is never
    /// held whole. A corrupt value fails before `visit` is called. If `visit` returns an error, the
    /// stream stops and that error is returned. `visit` runs while the database is locked, so it
    /// must not call into the same database.
    pub fn get_chunks(&self, key: &[u8], visit: impl FnMut(&[u8]) -> Result<()>) -> Result<bool> {
        lock(&self.tree).get_chunks(self.id, &stored_key(key), visit)
    }

    /// Inserts or replaces `key`. Locks the key until the transaction ends.
    ///
    /// # Errors
    ///
    /// [`roomdb_common::Error::KeyTooLarge`] when `key` is longer than
    /// [`Database::max_key_len`](crate::Database::max_key_len), with no change made.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let mut tree = lock(&self.tree);
        check_user_key_len(key, max_user_key_len(tree.max_key_len()))?;
        tree.put(self.id, &stored_key(key), value)
    }

    /// Removes `key`. Returns whether it was present. Locks the key until the transaction ends.
    pub fn delete(&self, key: &[u8]) -> Result<bool> {
        lock(&self.tree).delete(self.id, &stored_key(key))
    }

    /// Runs a script of `;`-separated SQL statements in this transaction, in order, and returns
    /// one output per statement. The script stops at the first statement that fails.
    ///
    /// Each statement is atomic: one that fails leaves nothing written, and the transaction stays
    /// open. The script is not atomic: the statements before a failing one keep their effects, so
    /// roll back to discard them. DDL is transactional and is seen by the later statements of the
    /// transaction. The database is locked while the script runs.
    ///
    /// A conflict ([`SqlError::is_conflict`]) can doom the transaction. Then every later statement
    /// fails with a conflict and the commit is refused, so roll back and retry the transaction.
    ///
    /// # Errors
    ///
    /// A [`SqlError`]. BEGIN, COMMIT, ROLLBACK, savepoints and SET TRANSACTION are refused with
    /// [`crate::SqlErrorKind::TransactionControl`]: use [`Transaction::commit`] and
    /// [`Transaction::rollback`].
    pub fn execute(&self, sql: &str) -> std::result::Result<Vec<Output>, SqlError> {
        let statements = sql_script::parse(sql)?;
        sql_script::run(&mut lock(&self.tree), self.id, &statements)
    }

    /// Runs exactly one SELECT in this transaction and returns its rows. It sees the transaction's
    /// own changes.
    ///
    /// # Errors
    ///
    /// [`crate::SqlErrorKind::NotAQuery`] for anything but one SELECT, and otherwise as
    /// [`Transaction::execute`].
    pub fn query(&self, sql: &str) -> std::result::Result<ResultSet, SqlError> {
        let statements = sql_script::parse(sql)?;
        sql_script::check_query(&statements)?;
        let outputs = sql_script::run(&mut lock(&self.tree), self.id, &statements)?;
        Ok(sql_script::into_rows(outputs))
    }

    /// Makes the transaction's changes durable. Returns once they are in the log on disk.
    pub fn commit(mut self) -> Result<()> {
        self.finished = true;
        commit_txn(&self.tree, self.id).map_err(roomdb_sql::CommitFailure::into_error)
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
