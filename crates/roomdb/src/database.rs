use crate::Connection;
use crate::ReadOnly;
use crate::Snapshot;
use crate::Transaction;
use crate::lock;
use crate::options::Options;
use crate::sql_error::SqlError;
use crate::sql_script;
use crate::user_key::max_user_key_len;
use crate::{Output, ResultSet};
use roomdb_common::{Result, Vfs};
use roomdb_storage::BTree;
use roomdb_storage::{Isolation, PurgeStats, VacuumStats};
use std::sync::{Arc, Mutex};

/// A shared handle to an ordered, transactional key-value database.
///
/// A database is three files: the data file at `path`, and its log, control file
/// and lock file beside it (`path-wal`, `path-ctl`, `path-lock`). Copy or remove
/// all of them together. Only one process may hold a database open at a time.
pub struct Database<V: Vfs> {
    pub(crate) tree: Arc<Mutex<BTree<V>>>,
}

impl<V: Vfs> Clone for Database<V> {
    /// Another handle to the same open database.
    fn clone(&self) -> Self {
        Self {
            tree: Arc::clone(&self.tree),
        }
    }
}

impl<V: Vfs> std::fmt::Debug for Database<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database").finish_non_exhaustive()
    }
}

impl<V: Vfs> Database<V> {
    /// Creates a new database. Fails if any of its files already exist.
    pub fn create(vfs: &V, path: &str, options: Options) -> Result<Self> {
        let max_age = u64::try_from(options.max_transaction_age.as_nanos()).unwrap_or(u64::MAX);
        let tree = BTree::create_with_undo_limits(
            vfs,
            path,
            options.page_size,
            options.cache_pages,
            max_age,
            options.undo_alert_bytes,
            options.undo_purge_bytes,
        )?;
        Ok(Self {
            tree: Arc::new(Mutex::new(tree)),
        })
    }

    /// Opens a database read-only, beside a writer that may be running in another process.
    /// Nothing is recovered or written, and no write lease is taken. The page size and
    /// cache come from the file and `options.cache_pages`. Fails if the database does not
    /// exist, or if its writer has not yet initialized the coordination file.
    pub fn open_read_only(vfs: &V, path: &str, options: Options) -> Result<ReadOnly<V>> {
        let tree = BTree::open_read_only(vfs, path, options.cache_pages)?;
        Ok(ReadOnly {
            tree: Arc::new(Mutex::new(tree)),
        })
    }

    /// Opens a database, recovering it first if the last run did not shut down cleanly.
    /// Fails with [`Error::Locked`] if another process has it open for writing.
    /// The page size is read from the file; `options.page_size` is ignored.
    pub fn open(vfs: &V, path: &str, options: Options) -> Result<Self> {
        let tree = BTree::open(vfs, path, options.cache_pages)?;
        Ok(Self {
            tree: Arc::new(Mutex::new(tree)),
        })
    }

    /// Starts a serializable read-write transaction. Several may be open at once.
    /// Dropping it without committing rolls it back. Same as
    /// `begin_with(Isolation::Serializable)`.
    pub fn begin(&self) -> Result<Transaction<V>> {
        self.begin_with(Isolation::Serializable)
    }

    /// Starts a read-write transaction at `level`. Several may be open at once, at any mix of
    /// levels. Dropping it without committing rolls it back. See the crate docs for what each
    /// level guarantees.
    pub fn begin_with(&self, level: Isolation) -> Result<Transaction<V>> {
        let id = lock(&self.tree).begin_with(level)?;
        Ok(Transaction {
            tree: Arc::clone(&self.tree),
            id,
            finished: false,
        })
    }

    /// Starts a read-only snapshot. It sees the data committed before this call,
    /// whatever writers do afterwards, and it never waits for or conflicts with them.
    pub fn snapshot(&self) -> Result<Snapshot<V>> {
        let id = lock(&self.tree).begin_snapshot()?;
        Ok(Snapshot {
            tree: Arc::clone(&self.tree),
            id,
            finished: false,
        })
    }

    /// Returns the latest committed value for `key`, read in its own short transaction.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let snapshot = self.snapshot()?;
        snapshot.get(key)
    }

    /// Streams the latest committed value for `key` to `visit`, one chunk at a time, read in its
    /// own snapshot. Returns whether the key has a value; an absent key passes no chunk. If
    /// `visit` returns an error, the stream stops and that error is returned. `visit` runs while
    /// the database is locked, so it must not call into the same database: that call would wait
    /// on the lock it runs under and never return.
    pub fn get_chunks(&self, key: &[u8], visit: impl FnMut(&[u8]) -> Result<()>) -> Result<bool> {
        let snapshot = self.snapshot()?;
        snapshot.get_chunks(key, visit)
    }

    /// Inserts or replaces `key` in its own transaction.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let tx = self.begin()?;
        tx.put(key, value)?;
        tx.commit()
    }

    /// Removes `key` in its own transaction. Returns whether it was present.
    pub fn delete(&self, key: &[u8]) -> Result<bool> {
        let tx = self.begin()?;
        let removed = tx.delete(key)?;
        tx.commit()?;
        Ok(removed)
    }

    /// Runs a script of `;`-separated SQL statements in autocommit: one serializable transaction
    /// for the whole script, which commits when every statement succeeds. If a statement fails,
    /// or the commit is refused, the whole script is rolled back and leaves nothing behind. An
    /// empty script begins no transaction. Returns one output per statement.
    ///
    /// For another isolation level, or to mix SQL with key-value calls in one transaction, use
    /// [`Database::begin_with`] and [`Transaction::execute`].
    ///
    /// # Errors
    ///
    /// A [`SqlError`]. A conflict ([`SqlError::is_conflict`]), from a statement or from the
    /// commit, is retryable: run the script again. Transaction control in the text is refused with
    /// [`crate::SqlErrorKind::TransactionControl`].
    pub fn execute(&self, sql: &str) -> std::result::Result<Vec<Output>, SqlError> {
        let statements = sql_script::parse(sql)?;
        if statements.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.begin().map_err(SqlError::storage)?;
        // The lock is released before `tx` is committed, or dropped and so rolled back.
        let run = {
            let mut tree = lock(&self.tree);
            sql_script::run(&mut tree, tx.id, &statements)
        };
        let outputs = run?;
        tx.commit().map_err(SqlError::storage)?;
        Ok(outputs)
    }

    /// Opens a connection for one caller. A connection runs SQL with transaction control in the
    /// text (BEGIN, COMMIT, ROLLBACK, SAVEPOINT, RELEASE and SET TRANSACTION). See [`Connection`].
    pub fn connect(&self) -> Connection<V> {
        Connection::new(Arc::clone(&self.tree))
    }

    /// Runs exactly one SELECT in its own snapshot of the latest committed data, and returns its
    /// rows. It never conflicts with a writer.
    ///
    /// # Errors
    ///
    /// [`crate::SqlErrorKind::NotAQuery`] for anything but one SELECT, and otherwise as
    /// [`Snapshot::query`].
    pub fn query(&self, sql: &str) -> std::result::Result<ResultSet, SqlError> {
        self.snapshot().map_err(SqlError::storage)?.query(sql)
    }

    /// Writes a checkpoint. This bounds how much log recovery must replay after a crash.
    pub fn checkpoint(&self) -> Result<()> {
        lock(&self.tree).checkpoint()
    }

    /// Reclaims old versions that no open snapshot can read. See [`PurgeStats`].
    /// The writer also purges on its own once undo passes [`Options::undo_purge_bytes`].
    pub fn purge(&self) -> Result<PurgeStats> {
        lock(&self.tree).purge()
    }

    /// Moves in-use pages from the end of the file into free holes below them, rewrites every
    /// reference to a moved page, and cuts the file to the pages in use. See [`VacuumStats`].
    ///
    /// Refused with `Error::Conflict` while a transaction is open in this process, or while a
    /// reader in another process is older than the vacuum. The file is cut by a checkpoint, which
    /// a reader in another process older than that checkpoint holds back.
    pub fn vacuum(&self) -> Result<VacuumStats> {
        lock(&self.tree).vacuum()
    }

    /// Bytes held by undo pages, which keep superseded versions for readers and rollback.
    /// Purge lowers it, but freed pages are not returned to the operating system.
    pub fn undo_bytes(&self) -> Result<u64> {
        lock(&self.tree).undo_bytes()
    }

    /// Whether undo has passed the alert threshold, [`Options::undo_alert_bytes`]. This is the
    /// alert: it is a query, not a callback. Writes are not refused or delayed while it is true,
    /// so a caller that polls this decides what to do, such as ending a long-running snapshot.
    pub fn undo_over_alert(&self) -> Result<bool> {
        lock(&self.tree).undo_over_alert()
    }

    /// Largest user key accepted, in bytes. The stored key adds one byte for the user-key prefix,
    /// so this is one less than the tree's own limit.
    pub fn max_key_len(&self) -> usize {
        max_user_key_len(lock(&self.tree).max_key_len())
    }

    /// Largest value accepted, in bytes.
    pub fn max_value_len(&self) -> usize {
        lock(&self.tree).max_value_len()
    }
}

#[cfg(test)]
#[path = "database_tests.rs"]
mod tests;
