//! RoomDB: an embeddable, transactional database.
//!
//! A [`Database`] is a shared handle. Clones refer to the same database in this
//! process, and several transactions and snapshots can be open at once. Write
//! transactions lock the keys they touch; a conflicting access fails at once with
//! [`Error::Conflict`] rather than waiting. A [`Snapshot`] reads the data committed
//! when it began and never conflicts with a writer.
//!
//! ```
//! use roomdb::{Database, Options, OsVfs, Vfs};
//!
//! # let dir = std::env::temp_dir().join(format!("roomdb-doc-{}", std::process::id()));
//! # std::fs::create_dir_all(&dir).unwrap();
//! # let path = dir.join("doc.room").to_str().unwrap().to_owned();
//! let vfs = OsVfs;
//! let db = Database::create(&vfs, &path, Options::default()).unwrap();
//! let tx = db.begin().unwrap();
//! tx.put(b"greeting", b"hello").unwrap();
//! tx.commit().unwrap();
//! db.checkpoint().unwrap();
//! drop(db);
//!
//! let db = Database::open(&vfs, &path, Options::default()).unwrap();
//! assert_eq!(db.get(b"greeting").unwrap(), Some(b"hello".to_vec()));
//! # for suffix in ["", "-wal", "-wal-b", "-ctl", "-lock", "-shm"] {
//! #     vfs.remove(&format!("{path}{suffix}")).unwrap();
//! # }
//! ```

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub use roomdb_common::{Error, Result, Vfs, VfsFile};
pub use roomdb_storage::os::{OsFile, OsVfs, SystemClock};
pub use roomdb_storage::{PurgeStats, TxnId};

use roomdb_storage::BTree;

/// Settings for creating or opening a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Page size in bytes, used only when creating: a power of two from 4096 to 65536.
    pub page_size: u32,
    /// Pages held in memory. Minimum 2; larger values trade memory for fewer reads.
    pub cache_pages: usize,
    /// How long a snapshot read by another process may stay open before the writer
    /// expires it, so it cannot block checkpoints for longer than this. Used only when
    /// creating: the value is stored in the file. Default ten minutes.
    pub max_transaction_age: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            page_size: 8192,
            cache_pages: 1024,
            max_transaction_age: Duration::from_secs(10 * 60),
        }
    }
}

/// A shared handle to an ordered, transactional key-value database.
///
/// A database is three files: the data file at `path`, and its log, control file
/// and lock file beside it (`path-wal`, `path-ctl`, `path-lock`). Copy or remove
/// all of them together. Only one process may hold a database open at a time.
pub struct Database<V: Vfs> {
    tree: Arc<Mutex<BTree<V>>>,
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

fn lock<V: Vfs>(tree: &Mutex<BTree<V>>) -> MutexGuard<'_, BTree<V>> {
    tree.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<V: Vfs> Database<V> {
    /// Creates a new database. Fails if any of its files already exist.
    pub fn create(vfs: &V, path: &str, options: Options) -> Result<Self> {
        let max_age = u64::try_from(options.max_transaction_age.as_nanos()).unwrap_or(u64::MAX);
        let tree = BTree::create_with_max_transaction_age(
            vfs,
            path,
            options.page_size,
            options.cache_pages,
            max_age,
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

    /// Starts a read-write transaction. Several may be open at once.
    /// Dropping it without committing rolls it back.
    pub fn begin(&self) -> Result<Transaction<V>> {
        let id = lock(&self.tree).begin()?;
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

    /// Writes a checkpoint. This bounds how much log recovery must replay after a crash.
    pub fn checkpoint(&self) -> Result<()> {
        lock(&self.tree).checkpoint()
    }

    /// Reclaims old versions that no open snapshot can read. See [`PurgeStats`].
    pub fn purge(&self) -> Result<PurgeStats> {
        lock(&self.tree).purge()
    }

    /// Largest key accepted, in bytes.
    pub fn max_key_len(&self) -> usize {
        lock(&self.tree).max_key_len()
    }

    /// Largest value accepted, in bytes.
    pub fn max_value_len(&self) -> usize {
        lock(&self.tree).max_value_len()
    }
}

/// A database opened read-only, beside a writer that may be running in another process.
///
/// It reads through snapshots only, so it has no write methods. It takes no write lease,
/// runs no recovery and writes nothing. A snapshot it takes is held against the writer's
/// checkpoints; the writer expires it after the database's age limit, and then reads on
/// it fail with [`Error::SnapshotTooOld`]. Only one snapshot may be open at a time.
pub struct ReadOnly<V: Vfs> {
    tree: Arc<Mutex<BTree<V>>>,
}

impl<V: Vfs> std::fmt::Debug for ReadOnly<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadOnly").finish_non_exhaustive()
    }
}

impl<V: Vfs> ReadOnly<V> {
    /// Starts a snapshot of the latest committed data. Fails with
    /// [`Error::TransactionActive`] if another snapshot of this handle is still open.
    pub fn snapshot(&self) -> Result<Snapshot<V>> {
        let id = lock(&self.tree).begin_snapshot()?;
        Ok(Snapshot {
            tree: Arc::clone(&self.tree),
            id,
            finished: false,
        })
    }

    /// Returns the latest committed value for `key`, read in its own snapshot.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.snapshot()?.get(key)
    }
}

/// An open read-write transaction. Commit it to make its changes durable;
/// otherwise it is rolled back when dropped.
pub struct Transaction<V: Vfs> {
    tree: Arc<Mutex<BTree<V>>>,
    id: TxnId,
    finished: bool,
}

impl<V: Vfs> std::fmt::Debug for Transaction<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<V: Vfs> Transaction<V> {
    /// Returns the value for `key`, including changes made in this transaction.
    /// Locks the key until the transaction ends.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        lock(&self.tree).get(self.id, key)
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

/// A read-only snapshot. It has no write methods, so writes cannot be attempted in it.
pub struct Snapshot<V: Vfs> {
    tree: Arc<Mutex<BTree<V>>>,
    id: TxnId,
    finished: bool,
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

#[cfg(test)]
mod tests {
    use super::*;
    use roomdb_sim::{CrashMode, SimVfs};

    fn small() -> Options {
        Options {
            page_size: 4096,
            cache_pages: 4,
            ..Options::default()
        }
    }

    #[test]
    fn read_only_handle_sees_committed_data_and_nothing_later() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"a", b"1").unwrap();
        db.checkpoint().unwrap();

        let ro = Database::open_read_only(&vfs, "db", small()).unwrap();
        assert_eq!(ro.get(b"a").unwrap(), Some(b"1".to_vec()));

        let snapshot = ro.snapshot().unwrap();
        db.put(b"b", b"2").unwrap();
        assert_eq!(snapshot.get(b"b").unwrap(), None);
        snapshot.end().unwrap();

        assert_eq!(ro.get(b"b").unwrap(), Some(b"2".to_vec()));
    }

    #[test]
    fn read_only_handle_allows_one_snapshot_at_a_time() {
        let vfs = SimVfs::new();
        let _db = Database::create(&vfs, "db", small()).unwrap();
        let ro = Database::open_read_only(&vfs, "db", small()).unwrap();
        let first = ro.snapshot().unwrap();
        assert!(matches!(ro.snapshot(), Err(Error::TransactionActive)));
        drop(first);
        assert!(ro.snapshot().is_ok());
    }

    #[test]
    fn read_only_open_needs_an_existing_database() {
        let vfs = SimVfs::new();
        assert!(Database::open_read_only(&vfs, "missing", small()).is_err());
    }

    #[test]
    fn zero_reader_age_limit_is_refused() {
        let vfs = SimVfs::new();
        let options = Options {
            max_transaction_age: Duration::ZERO,
            ..small()
        };
        assert!(matches!(
            Database::create(&vfs, "db", options),
            Err(Error::BadTransactionAge)
        ));
    }

    #[test]
    fn committed_writes_survive_a_crash_and_uncommitted_ones_do_not() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"kept", b"1").unwrap();
        {
            let tx = db.begin().unwrap();
            tx.put(b"lost", b"2").unwrap();
            // Dropped without commit: rolled back.
        }
        {
            let tx = db.begin().unwrap();
            tx.put(b"also-kept", b"3").unwrap();
            tx.commit().unwrap();
        }
        drop(db);

        vfs.crash(CrashMode::DropUnsynced);
        let db = Database::open(&vfs, "db", Options::default()).unwrap();
        assert_eq!(db.get(b"kept").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"lost").unwrap(), None);
        assert_eq!(db.get(b"also-kept").unwrap(), Some(b"3".to_vec()));
    }

    #[test]
    fn explicit_rollback_discards_changes() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"a", b"1").unwrap();
        let tx = db.begin().unwrap();
        tx.put(b"a", b"2").unwrap();
        tx.rollback().unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    }

    #[test]
    fn several_transactions_are_open_at_once_and_conflict_only_on_writes() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        let t1 = db.begin().unwrap();
        let t2 = db.begin().unwrap();
        t1.put(b"a", b"from t1").unwrap();
        t2.put(b"b", b"from t2").unwrap();
        // Reads take no locks: t2 sees its snapshot, not t1's uncommitted write.
        assert_eq!(t2.get(b"a").unwrap(), None);
        // A write to a key another transaction holds is refused.
        assert!(matches!(t2.put(b"a", b"x"), Err(Error::Conflict(_))));
        t1.commit().unwrap();
        // t2 began before t1 committed, so it still does not see that write.
        assert_eq!(t2.get(b"a").unwrap(), None);
        t2.commit().unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"from t1".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"from t2".to_vec()));
    }

    #[test]
    fn a_snapshot_keeps_its_view_while_writers_commit() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"k", b"old").unwrap();
        let snapshot = db.snapshot().unwrap();
        db.put(b"k", b"new").unwrap();
        assert_eq!(snapshot.get(b"k").unwrap(), Some(b"old".to_vec()));
        assert_eq!(db.get(b"k").unwrap(), Some(b"new".to_vec()));
        snapshot.end().unwrap();
    }

    #[test]
    fn clones_share_one_database_and_a_second_open_is_refused() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        let other = db.clone();
        db.put(b"shared", b"yes").unwrap();
        assert_eq!(other.get(b"shared").unwrap(), Some(b"yes".to_vec()));
        assert!(matches!(
            Database::open(&vfs, "db", small()),
            Err(Error::Locked)
        ));
    }

    #[test]
    fn purge_is_available_on_the_facade() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        for v in [b"1", b"2", b"3"] {
            db.put(b"k", v).unwrap();
        }
        let stats = db.purge().unwrap();
        assert_eq!(stats.versions_cut, 2);
        assert_eq!(db.get(b"k").unwrap(), Some(b"3".to_vec()));
    }
}
