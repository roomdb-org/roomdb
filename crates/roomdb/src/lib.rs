//! RoomDB: an embeddable, transactional database.
//!
//! M2 provides an ordered key-value store with atomic transactions, a write-ahead
//! log, checkpoints and crash recovery. SQL and concurrent transactions arrive in
//! later milestones; see the design doc.
//!
//! ```
//! use roomdb::{Database, Options, OsVfs, Vfs};
//!
//! # let dir = std::env::temp_dir().join(format!("roomdb-doc-{}", std::process::id()));
//! # std::fs::create_dir_all(&dir).unwrap();
//! # let path = dir.join("doc.room").to_str().unwrap().to_owned();
//! let vfs = OsVfs;
//! let mut db = Database::create(&vfs, &path, Options::default()).unwrap();
//! let mut tx = db.begin().unwrap();
//! tx.put(b"greeting", b"hello").unwrap();
//! tx.commit().unwrap();
//! db.checkpoint().unwrap();
//! drop(db);
//!
//! let mut db = Database::open(&vfs, &path, Options::default()).unwrap();
//! assert_eq!(db.get(b"greeting").unwrap(), Some(b"hello".to_vec()));
//! # for suffix in ["", "-wal", "-ctl"] {
//! #     vfs.remove(&format!("{path}{suffix}")).unwrap();
//! # }
//! ```

#![forbid(unsafe_code)]

pub use roomdb_common::{Error, Result, Vfs, VfsFile};
pub use roomdb_storage::os::{OsFile, OsVfs, SystemClock};

use roomdb_storage::BTree;
use roomdb_storage::TxnId;

/// Settings for creating or opening a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Page size in bytes, used only when creating: a power of two from 4096 to 65536.
    pub page_size: u32,
    /// Pages held in memory. Minimum 2; larger values trade memory for fewer reads.
    pub cache_pages: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            page_size: 8192,
            cache_pages: 1024,
        }
    }
}

/// An ordered, transactional key-value database.
///
/// A database is three files: the data file at `path`, and its log and control
/// file beside it (`path-wal`, `path-ctl`). Copy or remove all three together.
#[derive(Debug)]
pub struct Database<V: Vfs> {
    tree: BTree<V>,
}

impl<V: Vfs> Database<V> {
    /// Creates a new database. Fails if any of its files already exist.
    pub fn create(vfs: &V, path: &str, options: Options) -> Result<Self> {
        Ok(Self {
            tree: BTree::create(vfs, path, options.page_size, options.cache_pages)?,
        })
    }

    /// Opens a database, recovering it first if the last run did not shut down cleanly.
    /// The page size is read from the file; `options.page_size` is ignored.
    pub fn open(vfs: &V, path: &str, options: Options) -> Result<Self> {
        Ok(Self {
            tree: BTree::open(vfs, path, options.cache_pages)?,
        })
    }

    /// Starts a transaction. Dropping it without committing rolls it back.
    pub fn begin(&mut self) -> Result<Transaction<'_, V>> {
        let id = self.tree.begin()?;
        Ok(Transaction {
            tree: &mut self.tree,
            id,
            finished: false,
        })
    }

    /// Returns the value for `key`, if present.
    pub fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut tx = self.begin()?;
        let value = tx.get(key)?;
        tx.commit()?;
        Ok(value)
    }

    /// Inserts or replaces `key` in its own transaction.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let mut tx = self.begin()?;
        tx.put(key, value)?;
        tx.commit()
    }

    /// Removes `key` in its own transaction. Returns whether it was present.
    pub fn delete(&mut self, key: &[u8]) -> Result<bool> {
        let mut tx = self.begin()?;
        let removed = tx.delete(key)?;
        tx.commit()?;
        Ok(removed)
    }

    /// Writes a checkpoint. This bounds how much log recovery must replay after a crash.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.tree.checkpoint()
    }

    /// Largest key accepted, in bytes.
    pub fn max_key_len(&self) -> usize {
        self.tree.max_key_len()
    }

    /// Largest value accepted, in bytes.
    pub fn max_value_len(&self) -> usize {
        self.tree.max_value_len()
    }
}

/// An open transaction. Commit it to make its changes durable; otherwise it is rolled back.
///
/// The facade allows one transaction at a time, because it borrows the database.
/// The storage layer already supports several open transactions by id.
#[derive(Debug)]
pub struct Transaction<'a, V: Vfs> {
    tree: &'a mut BTree<V>,
    id: TxnId,
    finished: bool,
}

impl<V: Vfs> Transaction<'_, V> {
    /// Returns the value for `key`, including changes made in this transaction.
    pub fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.tree.get(self.id, key)
    }

    /// Inserts or replaces `key`.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.tree.put(self.id, key, value)
    }

    /// Removes `key`. Returns whether it was present.
    pub fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.tree.delete(self.id, key)
    }

    /// Makes the transaction's changes durable. Returns once they are in the log on disk.
    pub fn commit(mut self) -> Result<()> {
        self.finished = true;
        self.tree.commit(self.id)
    }

    /// Discards the transaction's changes.
    pub fn rollback(mut self) -> Result<()> {
        self.finished = true;
        self.tree.rollback(self.id)
    }
}

impl<V: Vfs> Drop for Transaction<'_, V> {
    fn drop(&mut self) {
        if !self.finished {
            // Nothing useful to do with an error in drop; recovery rolls back any leftovers.
            let _ = self.tree.rollback(self.id);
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
        }
    }

    #[test]
    fn committed_writes_survive_a_crash_and_uncommitted_ones_do_not() {
        let vfs = SimVfs::new();
        let mut db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"kept", b"1").unwrap();
        {
            let mut tx = db.begin().unwrap();
            tx.put(b"lost", b"2").unwrap();
            // Dropped without commit: rolled back.
        }
        {
            let mut tx = db.begin().unwrap();
            tx.put(b"also-kept", b"3").unwrap();
            tx.commit().unwrap();
        }
        drop(db);

        vfs.crash(CrashMode::DropUnsynced);
        let mut db = Database::open(&vfs, "db", Options::default()).unwrap();
        assert_eq!(db.get(b"kept").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"lost").unwrap(), None);
        assert_eq!(db.get(b"also-kept").unwrap(), Some(b"3".to_vec()));
    }

    #[test]
    fn explicit_rollback_discards_changes() {
        let vfs = SimVfs::new();
        let mut db = Database::create(&vfs, "db", small()).unwrap();
        db.put(b"a", b"1").unwrap();
        let mut tx = db.begin().unwrap();
        tx.put(b"a", b"2").unwrap();
        tx.rollback().unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    }
}
