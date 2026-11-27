//! RoomDB: an embeddable, transactional database.
//!
//! A [`Database`] is a shared handle. Clones refer to the same database in this
//! process, and several transactions and snapshots can be open at once. Write
//! transactions lock the keys they touch; a conflicting access fails at once with
//! [`Error::Conflict`] rather than waiting. A [`Snapshot`] reads the data committed
//! when it began and never conflicts with a writer.
//!
//! # Isolation levels
//!
//! Each read-write transaction has an [`Isolation`] level, chosen with
//! [`Database::begin_with`]. [`Database::begin`] uses [`Isolation::Serializable`]. The level
//! is fixed for the transaction's life.
//!
//! - [`Isolation::Serializable`] (the default). Reads see the snapshot taken when the
//!   transaction began, and each read records a dependency on the transactions it skipped.
//!   A transaction that would close a dependency cycle fails with [`Error::Conflict`], so the
//!   histories of serializable transactions are serializable with one another.
//! - [`Isolation::Snapshot`]. Reads see the snapshot taken when the transaction began. No
//!   dependencies are tracked, so write skew is allowed. A write to a key that changed after
//!   the transaction began still fails with [`Error::Conflict`] (first committer wins), so lost
//!   updates are prevented. That failure also dooms the transaction, so it cannot commit.
//! - [`Isolation::ReadCommitted`]. Each read sees the newest committed value at that moment,
//!   plus the transaction's own writes. Non-repeatable reads and lost updates are allowed.
//!
//! At every level, a write to a key that another open transaction holds fails at once with
//! [`Error::Conflict`]. A cycle through a snapshot or read-committed transaction is not detected,
//! because those levels record no dependencies. [`Snapshot`]s from [`Database::snapshot`] and
//! [`ReadOnly`] reads are serializable.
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
pub use roomdb_storage::{Isolation, PurgeStats, TxnId};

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
    /// Undo size in bytes above which [`Database::undo_over_alert`] reports true. Used only
    /// when creating: stored in the file. Default 1 GiB.
    pub undo_alert_bytes: u64,
    /// Undo size in bytes above which the writer purges on its own, at the end of a write or
    /// transaction. Used only when creating: stored in the file. Default 512 MiB, half the alert:
    /// routine growth is reclaimed before it reaches the alert, and the alert fires only when
    /// purge cannot keep up (a reader or an open transaction holds old versions back).
    pub undo_purge_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            page_size: 8192,
            cache_pages: 1024,
            max_transaction_age: Duration::from_secs(10 * 60),
            undo_alert_bytes: 1 << 30,
            undo_purge_bytes: 1 << 29,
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
    /// The writer also purges on its own once undo passes [`Options::undo_purge_bytes`].
    pub fn purge(&self) -> Result<PurgeStats> {
        lock(&self.tree).purge()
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
/// runs no recovery and writes nothing.
///
/// A snapshot is taken only at a safe point: when no read-write transaction is open in any
/// process. While one is open, [`ReadOnly::snapshot`] fails with [`Error::Conflict`], and the
/// caller retries once it ends. This keeps a snapshot from seeing a transaction that is still
/// running, which the writer cannot otherwise check in another process. Several snapshots may be
/// open at once. The writer holds checkpoints back for the oldest of them, and expires them all
/// after the database's age limit, and then reads on them fail with [`Error::SnapshotTooOld`].
pub struct ReadOnly<V: Vfs> {
    tree: Arc<Mutex<BTree<V>>>,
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
    /// Returns the value for `key`, including changes made in this transaction. Takes no lock.
    /// The transaction's level decides which other committed version is visible: the snapshot
    /// taken when it began, or for read committed the newest committed value.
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
    fn read_only_handle_allows_several_snapshots_at_once() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"k", b"1").unwrap();
        let ro = Database::open_read_only(&vfs, "db", small()).unwrap();
        let first = ro.snapshot().unwrap();
        db.put(b"k", b"2").unwrap();
        // The second snapshot is taken after the writer's commit, so it sees the new value,
        // while the first still sees the old one.
        let second = ro.snapshot().unwrap();
        assert_eq!(first.get(b"k").unwrap(), Some(b"1".to_vec()));
        assert_eq!(second.get(b"k").unwrap(), Some(b"2".to_vec()));
        drop(first);
        assert_eq!(second.get(b"k").unwrap(), Some(b"2".to_vec()));
        second.end().unwrap();
        assert_eq!(ro.get(b"k").unwrap(), Some(b"2".to_vec()));
    }

    #[test]
    fn read_only_snapshot_is_refused_while_a_write_transaction_is_open() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"k", b"1").unwrap();
        let ro = Database::open_read_only(&vfs, "db", small()).unwrap();
        let tx = db.begin().unwrap();
        tx.put(b"k", b"2").unwrap();
        assert!(matches!(ro.snapshot(), Err(Error::Conflict(_))));
        assert!(matches!(ro.get(b"k"), Err(Error::Conflict(_))));
        tx.rollback().unwrap();
        assert_eq!(ro.get(b"k").unwrap(), Some(b"1".to_vec()));
    }

    /// A read-only handle reports the undo of the snapshot it reads. That matches the writer's
    /// undo at the same point, and a snapshot taken earlier keeps its own, smaller figure.
    #[test]
    fn read_only_undo_bytes_match_the_writer_at_the_same_point() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"hot", &[0u8; 900]).unwrap();
        // Each update keeps its predecessor in undo, so undo grows with every commit.
        for round in 1..=8u8 {
            db.put(b"hot", &[round; 900]).unwrap();
        }
        let at_first = db.undo_bytes().unwrap();
        assert!(at_first > 0, "updates should leave undo behind");
        db.checkpoint().unwrap();

        let ro = Database::open_read_only(&vfs, "db", small()).unwrap();
        // No snapshot is open, so the handle takes one for the figure and ends it.
        assert_eq!(ro.undo_bytes().unwrap(), at_first);

        let snapshot = ro.snapshot().unwrap();
        for round in 9..=20u8 {
            db.put(b"hot", &[round; 900]).unwrap();
        }
        let at_second = db.undo_bytes().unwrap();
        assert!(at_second > at_first);
        // The open snapshot reports the undo it was taken with, not the writer's current undo.
        assert_eq!(ro.undo_bytes().unwrap(), at_first);
        snapshot.end().unwrap();
        assert_eq!(ro.undo_bytes().unwrap(), at_second);

        // A write transaction open anywhere refuses a new snapshot, so the figure is refused too.
        let tx = db.begin().unwrap();
        tx.put(b"other", b"x").unwrap();
        assert!(matches!(ro.undo_bytes(), Err(Error::Conflict(_))));
        tx.rollback().unwrap();
        assert_eq!(ro.undo_bytes().unwrap(), db.undo_bytes().unwrap());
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

    #[test]
    fn zero_undo_thresholds_are_refused() {
        let vfs = SimVfs::new();
        let purge_zero = Options {
            undo_purge_bytes: 0,
            ..small()
        };
        assert!(matches!(
            Database::create(&vfs, "db", purge_zero),
            Err(Error::BadUndoThreshold)
        ));
        let alert_zero = Options {
            undo_alert_bytes: 0,
            ..small()
        };
        assert!(matches!(
            Database::create(&vfs, "db", alert_zero),
            Err(Error::BadUndoThreshold)
        ));
    }

    #[test]
    fn undo_size_and_alert_are_visible_on_the_facade() {
        let vfs = SimVfs::new();
        let options = Options {
            undo_alert_bytes: 4096,
            undo_purge_bytes: 1 << 40,
            ..small()
        };
        let db = Database::create(&vfs, "db", options).unwrap();
        assert_eq!(db.undo_bytes().unwrap(), 0);
        assert!(!db.undo_over_alert().unwrap());
        for v in 0..10u8 {
            db.put(b"k", &[v; 900]).unwrap();
        }
        assert!(db.undo_bytes().unwrap() > 4096);
        assert!(db.undo_over_alert().unwrap());
        db.purge().unwrap();
        // Nothing in the chain is reachable any more, so purge frees it all.
        assert_eq!(db.undo_bytes().unwrap(), 0);
        assert!(!db.undo_over_alert().unwrap());
    }

    #[test]
    fn write_skew_is_refused_by_default_and_allowed_under_snapshot() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"1").unwrap();

        // `begin` is serializable, so the second writer is refused.
        let t1 = db.begin().unwrap();
        let t2 = db.begin().unwrap();
        for t in [&t1, &t2] {
            assert_eq!(t.get(b"a").unwrap(), Some(b"1".to_vec()));
            assert_eq!(t.get(b"b").unwrap(), Some(b"1".to_vec()));
        }
        t1.put(b"a", b"0").unwrap();
        assert!(matches!(t2.put(b"b", b"0"), Err(Error::Conflict(_))));
        t2.rollback().unwrap();
        t1.commit().unwrap();
        assert_eq!(db.get(b"b").unwrap(), Some(b"1".to_vec()));

        // Under snapshot isolation both writers commit, and the write skew is allowed.
        let s1 = db.begin_with(Isolation::Snapshot).unwrap();
        let s2 = db.begin_with(Isolation::Snapshot).unwrap();
        for t in [&s1, &s2] {
            assert_eq!(t.get(b"a").unwrap(), Some(b"0".to_vec()));
            assert_eq!(t.get(b"b").unwrap(), Some(b"1".to_vec()));
        }
        s1.put(b"a", b"x").unwrap();
        s2.put(b"b", b"x").unwrap();
        s1.commit().unwrap();
        s2.commit().unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"x".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"x".to_vec()));
    }

    #[test]
    fn lost_update_is_refused_under_snapshot_and_happens_under_read_committed() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"k", b"0").unwrap();

        let s1 = db.begin_with(Isolation::Snapshot).unwrap();
        assert_eq!(s1.get(b"k").unwrap(), Some(b"0".to_vec()));
        db.put(b"k", b"1").unwrap();
        assert!(matches!(s1.put(b"k", b"1"), Err(Error::Conflict(_))));
        s1.rollback().unwrap();
        assert_eq!(db.get(b"k").unwrap(), Some(b"1".to_vec()));

        // Read committed: r1 read "1" and computes "2" from it. Another write of "5" commits in
        // between, and r1's write is still accepted, so "5" is lost.
        let r1 = db.begin_with(Isolation::ReadCommitted).unwrap();
        assert_eq!(r1.get(b"k").unwrap(), Some(b"1".to_vec()));
        db.put(b"k", b"5").unwrap();
        r1.put(b"k", b"2").unwrap();
        r1.commit().unwrap();
        assert_eq!(db.get(b"k").unwrap(), Some(b"2".to_vec()));
    }

    #[test]
    fn read_committed_sees_each_commit_and_snapshot_does_not() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"k", b"0").unwrap();
        let rc = db.begin_with(Isolation::ReadCommitted).unwrap();
        let snap = db.begin_with(Isolation::Snapshot).unwrap();
        assert_eq!(rc.get(b"k").unwrap(), Some(b"0".to_vec()));
        assert_eq!(snap.get(b"k").unwrap(), Some(b"0".to_vec()));
        db.put(b"k", b"1").unwrap();
        assert_eq!(rc.get(b"k").unwrap(), Some(b"1".to_vec()));
        assert_eq!(snap.get(b"k").unwrap(), Some(b"0".to_vec()));
        rc.commit().unwrap();
        snap.commit().unwrap();
    }

    #[test]
    fn key_locks_hold_at_every_level_on_the_facade() {
        let vfs = SimVfs::new();
        let db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"k", b"0").unwrap();
        let levels = [
            Isolation::Serializable,
            Isolation::Snapshot,
            Isolation::ReadCommitted,
        ];
        for holder_level in levels {
            for other_level in levels {
                let holder = db.begin_with(holder_level).unwrap();
                holder.put(b"k", b"held").unwrap();
                let other = db.begin_with(other_level).unwrap();
                assert!(
                    matches!(other.put(b"k", b"x"), Err(Error::Conflict(_))),
                    "{holder_level:?} holds the key, {other_level:?} writes it"
                );
                other.rollback().unwrap();
                holder.rollback().unwrap();
            }
        }
        assert_eq!(db.get(b"k").unwrap(), Some(b"0".to_vec()));
    }

    #[test]
    fn read_committed_rollback_survives_a_crash() {
        for seed in 0..4 {
            let vfs = SimVfs::new();
            let db = Database::create(&vfs, "db", small()).unwrap();
            db.put(b"kept", b"1").unwrap();
            let rc = db.begin_with(Isolation::ReadCommitted).unwrap();
            rc.put(b"lost", b"2").unwrap();
            rc.rollback().unwrap();
            db.checkpoint().unwrap();
            drop(db);
            vfs.crash(CrashMode::Torn(seed));

            let db = Database::open(&vfs, "db", small()).unwrap();
            assert_eq!(db.get(b"lost").unwrap(), None, "seed {seed}");
            assert_eq!(db.get(b"kept").unwrap(), Some(b"1".to_vec()), "seed {seed}");
        }
    }
}
